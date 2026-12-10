use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use futures_util::task::AtomicWaker;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::{client, server};
use tokio_tungstenite::{accept_async_with_config, client_async_with_config};

use super::*;
use crate::{next_binary, test_support::tls_pair, ws_config};

#[derive(Default)]
struct WriteGate {
    blocked: AtomicBool,
    waiting: Notify,
    writer: AtomicWaker,
}

impl WriteGate {
    fn block(&self) {
        self.blocked.store(true, Ordering::Relaxed);
    }

    fn unblock(&self) {
        self.blocked.store(false, Ordering::Relaxed);
        self.writer.wake();
    }

    fn poll(&self, cx: &mut Context<'_>) -> Poll<()> {
        self.writer.register(cx.waker());
        if self.blocked.load(Ordering::Relaxed) {
            self.waiting.notify_one();
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    }
}

struct GatedWrite<T> {
    inner: T,
    gate: Arc<WriteGate>,
}

impl<T: AsyncRead + Unpin> AsyncRead for GatedWrite<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for GatedWrite<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        std::task::ready!(self.gate.poll(cx));
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        std::task::ready!(self.gate.poll(cx));
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

type Peer = WebSocketStream<client::TlsStream<DuplexStream>>;
type Transport = WebSocketStream<GatedWrite<server::TlsStream<DuplexStream>>>;

async fn wss_pair() -> Result<(Peer, Transport, Arc<WriteGate>)> {
    let (connector, acceptor) = tls_pair()?;
    let gate = Arc::new(WriteGate::default());
    let (peer, runtime) = tokio::io::duplex(64 * 1024);
    let (peer, runtime) = tokio::try_join!(
        connector.connect(ServerName::try_from("localhost")?, peer),
        acceptor.accept(runtime),
    )?;
    let ((peer, _), runtime) = tokio::try_join!(
        client_async_with_config("wss://localhost/", peer, Some(ws_config())),
        accept_async_with_config(
            GatedWrite {
                inner: runtime,
                gate: gate.clone(),
            },
            Some(ws_config()),
        ),
    )?;
    Ok((peer, runtime, gate))
}

async fn send(peer: &mut Peer, id: StreamId, frame: Frame) -> Result<()> {
    peer.send(Message::Binary(frame.encode(id))).await?;
    Ok(())
}

async fn receive(peer: &mut Peer) -> Result<(StreamId, Frame)> {
    let bytes = next_binary(peer).await?;
    Ok(Frame::decode(bytes)?)
}

async fn agent_session(
    target: &TcpListener,
) -> Result<(Peer, Arc<WriteGate>, JoinHandle<Result<()>>)> {
    let (peer, runtime, gate) = wss_pair().await?;
    let address = target.local_addr()?;
    let task = tokio::spawn(run(runtime, Side::Agent(address)));
    Ok((peer, gate, task))
}

#[tokio::test]
async fn saturated_control_queue_reclaims_live_sockets_before_write_deadline() -> Result<()> {
    timeout(DEADLINE, async {
        let target = TcpListener::bind(("127.0.0.1", 0)).await?;
        let (mut peer, gate, mut task) = agent_session(&target).await?;
        let mut sockets = Vec::new();
        for id in 1..=MAX_STREAMS as StreamId {
            send(&mut peer, id, Frame::Open).await?;
            assert!(matches!(receive(&mut peer).await?, (actual, Frame::Opened) if actual == id));
            sockets.push(target.accept().await?.0);
        }

        gate.block();
        let first = MAX_STREAMS as StreamId + 1;
        send(&mut peer, first, Frame::Open).await?;
        gate.waiting.notified().await;
        // The first rejection is in the blocked writer. Each subsequent
        // OPEN past the stream limit produces one rejection in the FIFO.
        for id in first + 1..=first + SEND_QUEUE as StreamId + 1 {
            send(&mut peer, id, Frame::Open).await?;
        }
        let error = timeout(Duration::from_secs(1), &mut task)
            .await
            .expect("dispatcher waited on the full control queue")
            .expect("runtime task panicked")
            .expect_err("exhausted control queue must end the session");
        assert_eq!(error.to_string(), "WebSocket send queue exhausted");
        for mut socket in sockets {
            assert_eq!(socket.read(&mut [0]).await?, 0);
        }
        Ok(())
    })
    .await?
}

const TEST_RELAY_SLOTS: usize = 2;
const TEST_CONTROL_SLOTS: usize = 4;
const TEST_QUEUE: usize = TEST_RELAY_SLOTS + TEST_CONTROL_SLOTS;

struct ServerSession {
    peer: Peer,
    gate: Arc<WriteGate>,
    task: JoinHandle<Result<()>>,
    address: SocketAddr,
    outgoing: Outgoing,
    stop: watch::Sender<shutdown::Drain>,
}

impl ServerSession {
    async fn start() -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?;
        let (peer, runtime, gate) = wss_pair().await?;
        let (outgoing, queue) = Outgoing::channel(TEST_RELAY_SLOTS, TEST_QUEUE);
        let session = Session::new(outgoing.clone(), "");
        let (stop, stopping) = watch::channel(shutdown::Drain::Accepting);
        let task = tokio::spawn(async move {
            let mut listener = Some(Arc::new(listener));
            drive(
                runtime,
                Side::Server(&mut listener, &stopping, ""),
                session,
                queue,
            )
            .await
        });
        Ok(Self {
            peer,
            gate,
            task,
            address,
            outgoing,
            stop,
        })
    }

    async fn open(&mut self, id: StreamId) -> Result<TcpStream> {
        let client = TcpStream::connect(self.address).await?;
        assert!(matches!(receive(&mut self.peer).await?, (actual, Frame::Open) if actual == id));
        Ok(client)
    }

    async fn wait_for_spare_slots(&self, spare: usize) {
        while self.outgoing.queue.capacity() > spare {
            assert!(!self.task.is_finished());
            tokio::task::yield_now().await;
        }
        assert_eq!(self.outgoing.queue.capacity(), spare);
    }

    async fn fill_relay_slots(&self, client: &mut TcpStream, payload: &[u8]) -> Result<()> {
        self.gate.block();
        client.write_all(payload).await?;
        client.shutdown().await?;
        self.gate.waiting.notified().await;
        self.wait_for_spare_slots(TEST_CONTROL_SLOTS).await;
        assert_eq!(self.outgoing.relay_slots.available_permits(), 0);
        Ok(())
    }
}

async fn advance(by: Duration) {
    // Keep the clock running during actual TCP I/O and jump only for deadlines.
    tokio::time::pause();
    tokio::time::advance(by).await;
    tokio::time::resume();
}

async fn expect_closed(socket: &mut TcpStream) -> Result<()> {
    match socket.read(&mut [0]).await {
        Ok(0) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::ConnectionReset => Ok(()),
        result => Err(format!("expected closed TCP socket, got {result:?}").into()),
    }
}

#[tokio::test]
async fn slow_open_preserves_bytes_written_before_target_dial() -> Result<()> {
    timeout(DEADLINE, async {
        let target = TcpListener::bind(("127.0.0.1", 0)).await?;
        let (mut agent_peer, _, agent) = agent_session(&target).await?;
        let mut server = ServerSession::start().await?;
        let mut client = server.open(1).await?;

        // Hold the OPEN between the two real runtimes until the client has
        // sent a multipart request and half-closed its socket.
        let body = [
            b"--frp\r\nContent-Disposition: form-data; name=\"file\"; filename=\"test.bin\"\r\n\r\n"
                .as_slice(),
            &[0x16; muyun_frp_protocol::MAX_DATA],
            &[0x42; muyun_frp_protocol::MAX_DATA],
            b"\r\n--frp--\r\n",
        ]
        .concat();
        let header = format!(
            "POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Type: multipart/form-data; boundary=frp\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let expected = [header.as_bytes(), &body].concat();
        client.write_all(header.as_bytes()).await?;
        for chunk in body.chunks(4096) {
            client.write_all(chunk).await?;
        }
        client.shutdown().await?;

        let probe = Bytes::from_static(b"pending open");
        server.peer.send(Message::Ping(probe.clone())).await?;
        assert_eq!(server.peer.next().await.transpose()?, Some(Message::Pong(probe)));

        send(&mut agent_peer, 1, Frame::Open).await?;
        assert!(matches!(receive(&mut agent_peer).await?, (1, Frame::Opened)));
        let (mut upstream, _) = target.accept().await?;
        send(&mut server.peer, 1, Frame::Opened).await?;

        let forward = async {
            loop {
                match receive(&mut server.peer).await? {
                    (1, Frame::Data(data)) => {
                        send(&mut agent_peer, 1, Frame::Data(data)).await?;
                        assert!(matches!(receive(&mut agent_peer).await?, (1, Frame::Credit)));
                        send(&mut server.peer, 1, Frame::Credit).await?;
                    }
                    (1, Frame::Fin) => return send(&mut agent_peer, 1, Frame::Fin).await,
                    frame => panic!("unexpected request frame: {frame:?}"),
                }
            }
        };
        let mut received = Vec::new();
        tokio::try_join!(forward, async {
            upstream.read_to_end(&mut received).await?;
            Ok(())
        })?;
        assert_eq!(received, expected);

        server.peer.close(None).await?;
        agent_peer.close(None).await?;
        assert_eq!(server.task.await?.unwrap_err().to_string(), "WebSocket closed");
        assert_eq!(agent.await?.unwrap_err().to_string(), "WebSocket closed");
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn drain_preserves_a_pending_open_and_flushes_the_last_data_and_fin() -> Result<()> {
    timeout(DEADLINE, async {
        let mut server = ServerSession::start().await?;
        let mut client = server.open(1).await?;
        server.stop.send_replace(shutdown::Drain::Stop);
        server.gate.block();

        // The Agent's dial was still pending at shutdown. Finish it and keep
        // the writer blocked with DATA in flight and the final FIN queued.
        send(&mut server.peer, 1, Frame::Opened).await?;
        send(&mut server.peer, 1, Frame::Fin).await?;
        assert_eq!(client.read(&mut [0]).await?, 0);
        let payload = b"last client data";
        client.write_all(payload).await?;
        client.shutdown().await?;
        server.gate.waiting.notified().await;
        server.wait_for_spare_slots(TEST_QUEUE - 1).await;

        drop(server.outgoing);
        server.gate.unblock();
        let mut received = Vec::new();
        loop {
            match receive(&mut server.peer).await? {
                (1, Frame::Data(data)) => received.extend_from_slice(&data),
                (1, Frame::Fin) => break,
                frame => panic!("unexpected drain frame: {frame:?}"),
            }
        }
        assert_eq!(received, payload);
        assert!(matches!(
            server.peer.next().await.transpose()?,
            Some(Message::Close(Some(frame))) if frame.code == CloseCode::Away
        ));
        assert!(!server.task.is_finished());
        server.peer.flush().await?;
        server.task.await?
    })
    .await?
}

#[tokio::test]
async fn saturated_relay_queue_dispatches_control_and_preserves_order_on_recovery() -> Result<()> {
    timeout(3 * DEADLINE, async {
        let mut session = ServerSession::start().await?;
        let mut healthy = session.open(1).await?;
        send(&mut session.peer, 1, Frame::Opened).await?;
        let mut cancelled = session.open(2).await?;
        send(&mut session.peer, 2, Frame::Opened).await?;

        // Prove the cancelled socket was already relaying.
        let ready = bytes::Bytes::from_static(b"relay attached");
        send(&mut session.peer, 2, Frame::Data(ready.clone())).await?;
        let mut received = vec![0; ready.len()];
        cancelled.read_exact(&mut received).await?;
        assert_eq!(received, ready);
        assert!(matches!(
            receive(&mut session.peer).await?,
            (2, Frame::Credit)
        ));

        let mut expired = session.open(3).await?;
        advance(DEADLINE / 2).await;
        let payload: Vec<_> = (0..3 * muyun_frp_protocol::MAX_DATA + 1)
            .map(|index| (index % 251) as u8)
            .collect();
        session.fill_relay_slots(&mut healthy, &payload).await?;

        send(&mut session.peer, 2, Frame::Reset).await?;
        expect_closed(&mut cancelled).await?;
        let mut new_client = TcpStream::connect(session.address).await?;
        session.wait_for_spare_slots(TEST_CONTROL_SLOTS - 1).await;
        advance(DEADLINE / 2 + Duration::from_secs(1)).await;
        expect_closed(&mut expired).await?;
        session.wait_for_spare_slots(TEST_CONTROL_SLOTS - 2).await;

        let response = bytes::Bytes::from_static(b"reverse traffic while WSS output was blocked");
        send(&mut session.peer, 1, Frame::Data(response.clone())).await?;
        send(&mut session.peer, 1, Frame::Fin).await?;
        let mut received = vec![0; response.len()];
        healthy.read_exact(&mut received).await?;
        assert_eq!(received, response);
        assert!(!session.task.is_finished());
        tokio::select! {
            biased;
            frame = receive(&mut session.peer) => panic!("peer received while blocked: {frame:?}"),
            _ = std::future::ready(()) => {}
        }

        session.gate.unblock();
        let mut bytes = Vec::new();
        let mut fin = false;
        let mut opened = false;
        let mut reset = false;
        let mut credit = false;
        while !(fin && opened && reset && credit) {
            match receive(&mut session.peer).await? {
                (1, Frame::Data(data)) if !fin => {
                    bytes.extend_from_slice(&data);
                    send(&mut session.peer, 1, Frame::Credit).await?;
                }
                (1, Frame::Fin) if !fin => {
                    assert_eq!(bytes, payload);
                    fin = true;
                }
                (1, Frame::Credit) if !credit => credit = true,
                (4, Frame::Open) if !opened => {
                    opened = true;
                    send(&mut session.peer, 4, Frame::OpenFailed).await?;
                }
                (3, Frame::Reset) if opened && !reset => reset = true,
                (id, frame) => panic!("unexpected frame after recovery: {id} {frame:?}"),
            }
        }
        expect_closed(&mut healthy).await?;
        expect_closed(&mut new_client).await?;
        session.peer.close(None).await?;
        assert_eq!(
            session
                .task
                .await?
                .expect_err("expected session close")
                .to_string(),
            "WebSocket closed",
        );
        assert_eq!(
            session.outgoing.relay_slots.available_permits(),
            TEST_RELAY_SLOTS
        );
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn blocked_writer_expires_after_local_open_timeout_and_reclaims_backlog() -> Result<()> {
    timeout(3 * DEADLINE, async {
        let mut session = ServerSession::start().await?;
        let mut active = session.open(1).await?;
        send(&mut session.peer, 1, Frame::Opened).await?;
        let mut expired = session.open(2).await?;
        advance(DEADLINE / 2).await;
        session
            .fill_relay_slots(&mut active, &vec![0; 3 * muyun_frp_protocol::MAX_DATA + 1])
            .await?;
        let mut pending = TcpStream::connect(session.address).await?;
        session.wait_for_spare_slots(TEST_CONTROL_SLOTS - 1).await;

        advance(DEADLINE / 2 + Duration::from_secs(1)).await;
        expect_closed(&mut expired).await?;
        session.wait_for_spare_slots(TEST_CONTROL_SLOTS - 2).await;
        assert!(!session.task.is_finished());

        advance(DEADLINE / 2).await;
        let error = session
            .task
            .await?
            .expect_err("expected stalled session to fail");
        assert_eq!(error.to_string(), "WebSocket write timed out");
        assert!(session.outgoing.queue.is_closed());
        assert_eq!(
            session.outgoing.relay_slots.available_permits(),
            TEST_RELAY_SLOTS
        );
        expect_closed(&mut active).await?;
        expect_closed(&mut pending).await?;
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn reset_reaps_connected_dial_before_it_can_attach() -> Result<()> {
    timeout(DEADLINE, async {
        let target = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = target.local_addr()?;
        let (outgoing, mut queue) = Outgoing::channel(RELAY_QUEUE, SEND_QUEUE);
        let mut session = Session::new(outgoing, "");
        let (established, release) = hold_connected_dial(&mut session, address)?;
        let mut accepted = tokio::select! {
            _ = session.work.next() => panic!("dial completed before release"),
            accepted = async {
                established.await?;
                Ok::<_, crate::Error>(target.accept().await?.0)
            } => accepted?,
        };
        assert!(!release.is_closed());
        assert!(matches!(session.streams[&1].phase, Phase::Dialing));
        assert!(queue.is_empty());

        session.receive(1, Frame::Reset, &Side::Agent(address))?;
        let (id, completion) = session.work.next().await.expect("missing aborted dial");
        assert_eq!(id, 1);
        assert!(completion.is_none());
        session.complete(id, completion)?;
        assert!(release.is_closed());
        assert!(session.streams.is_empty());
        assert!(session.work.is_empty());
        assert!(queue.is_empty(), "cancelled dial queued an open response");
        expect_closed(&mut accepted).await?;

        // Admission remains usable. The successor goes through the normal
        // Open frame path, connects to the same listener and reports success.
        session.receive(2, Frame::Open, &Side::Agent(address))?;
        let (id, completion) = session.work.next().await.expect("missing successor dial");
        session.complete(id, completion)?;
        let Message::Binary(bytes) = queue.try_recv()?.message else {
            panic!("expected a binary open response");
        };
        assert!(matches!(Frame::decode(bytes)?, (2, Frame::Opened)));
        assert!(matches!(session.streams[&2].phase, Phase::Active(_)));
        Ok(())
    })
    .await?
}

fn hold_connected_dial(
    session: &mut Session,
    address: SocketAddr,
) -> Result<(oneshot::Receiver<()>, oneshot::Sender<()>)> {
    let (connected, established) = oneshot::channel();
    let (release, hold) = oneshot::channel();
    // Use the production dial registration, timeout and abort handle.
    // The connect future holds the real socket until the result is released.
    session.dial(1, async move {
        let socket = TcpStream::connect(address).await?;
        connected.send(()).expect("dial observer was dropped");
        hold.await.map_err(io::Error::other)?;
        Ok(socket)
    })?;
    Ok((established, release))
}

#[tokio::test]
async fn websocket_close_reaps_connected_dial_before_next_session_reuses_id() -> Result<()> {
    // Start the guard before registering the dial so its own timeout cannot
    // account for successful cleanup in this test.
    timeout(DIAL_TIMEOUT, async {
        let target = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = target.local_addr()?;
        let (mut old_peer, runtime, _) = wss_pair().await?;
        let (outgoing, queue) = Outgoing::channel(RELAY_QUEUE, SEND_QUEUE);
        let mut session = Session::new(outgoing, "");
        let (established, release) = hold_connected_dial(&mut session, address)?;
        let old = tokio::spawn(drive(runtime, Side::Agent(address), session, queue));

        established.await?;
        let (mut old_target, _) = target.accept().await?;
        assert!(!release.is_closed());
        tokio::select! {
            biased;
            frame = receive(&mut old_peer) => panic!("pending dial produced a frame: {frame:?}"),
            _ = std::future::ready(()) => {}
        }

        old_peer.close(None).await?;
        assert_eq!(
            old.await?.expect_err("expected WSS close").to_string(),
            "WebSocket closed"
        );
        assert!(
            release.send(()).is_err(),
            "old dial result can still be delivered"
        );
        expect_closed(&mut old_target).await?;

        let (mut peer, _, fresh) = agent_session(&target).await?;
        send(&mut peer, 1, Frame::Open).await?;
        assert!(matches!(receive(&mut peer).await?, (1, Frame::Opened)));
        let (mut fresh_target, _) = target.accept().await?;

        let request = bytes::Bytes::from_static(b"request on reused stream ID");
        send(&mut peer, 1, Frame::Data(request.clone())).await?;
        send(&mut peer, 1, Frame::Fin).await?;
        let mut received = Vec::new();
        fresh_target.read_to_end(&mut received).await?;
        assert_eq!(received, request);
        assert!(matches!(receive(&mut peer).await?, (1, Frame::Credit)));

        let response = b"response on reused stream ID";
        fresh_target.write_all(response).await?;
        fresh_target.shutdown().await?;
        received.clear();
        loop {
            match receive(&mut peer).await? {
                (1, Frame::Data(bytes)) => {
                    received.extend_from_slice(&bytes);
                    send(&mut peer, 1, Frame::Credit).await?;
                }
                (1, Frame::Fin) => break,
                frame => panic!("unexpected frame from fresh session: {frame:?}"),
            }
        }
        assert_eq!(received, response);
        peer.close(None).await?;
        assert_eq!(
            fresh.await?.expect_err("expected WSS close").to_string(),
            "WebSocket closed"
        );
        Ok(())
    })
    .await?
}

#[tokio::test(start_paused = true)]
async fn heartbeat_send_deadline_includes_wait_for_writer() -> Result<()> {
    let (probes, mut queue) = mpsc::channel(1);
    let (pong, _) = watch::channel(Pong::default());
    let heartbeat = heartbeat(probes, &pong);
    tokio::pin!(heartbeat);

    // Leave the probe queued until its send deadline.
    tokio::select! {
        result = &mut heartbeat => panic!("unexpected heartbeat result: {result:?}"),
        _ = sleep(PING_INTERVAL + DEADLINE - Duration::from_millis(2)) => {}
    }
    let probe = queue.try_recv().expect("missing Ping request");
    assert_eq!(probe.id, 1);
    let error = heartbeat.await.expect_err("unflushed Ping must expire");
    assert_eq!(error.to_string(), "WebSocket Ping send timed out");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn only_matching_pong_satisfies_probe() -> Result<()> {
    let target = TcpListener::bind(("127.0.0.1", 0)).await?;
    let (mut peer, _, task) = agent_session(&target).await?;
    let ping = peer.next().await.transpose()?.expect("missing first Ping");
    assert_eq!(
        ping,
        Message::Ping(Bytes::copy_from_slice(&1u64.to_be_bytes()))
    );
    peer.flush().await?; // Tungstenite sends the first matching Pong.

    let ping = peer.next().await.transpose()?.expect("missing second Ping");
    assert_eq!(
        ping,
        Message::Ping(Bytes::copy_from_slice(&2u64.to_be_bytes()))
    );
    // Sending a custom Pong before flushing replaces Tungstenite's queued Pong.
    peer.send(Message::Pong(Bytes::copy_from_slice(&1u64.to_be_bytes())))
        .await?;
    sleep(DEADLINE - Duration::from_millis(1)).await;
    assert!(!task.is_finished());
    let error = task.await?.expect_err("stale Pong must not satisfy probe");
    assert_eq!(error.to_string(), "WebSocket Pong timed out");
    Ok(())
}

async fn send_tcp(source: &mut TcpStream, destination: &mut TcpStream) -> Result<()> {
    source.write_all(b"still forwarding").await?;
    let mut buf = [0; b"still forwarding".len()];
    destination.read_exact(&mut buf).await?;
    assert_eq!(&buf, b"still forwarding");
    Ok(())
}

async fn round_trip(client: &mut TcpStream, target: &mut TcpStream) -> Result<()> {
    send_tcp(client, target).await?;
    send_tcp(target, client).await
}

#[tokio::test]
async fn quiet_tcp_proxy_partition_reaps_both_sessions_and_their_streams() -> Result<()> {
    timeout(6 * PING_INTERVAL, async {
        let wss = TcpListener::bind(("127.0.0.1", 0)).await?;
        let tcp = TcpListener::bind(("127.0.0.1", 0)).await?;
        let target = TcpListener::bind(("127.0.0.1", 0)).await?;
        let proxy = TcpListener::bind(("127.0.0.1", 0)).await?;

        let (silence, partition) = oneshot::channel();
        let (silenced, confirmed) = oneshot::channel();
        let (release, hold) = oneshot::channel();
        let wss_address = wss.local_addr()?;
        let proxy_address = proxy.local_addr()?;
        let proxy = tokio::spawn(async move {
            let (mut inbound, _) = proxy.accept().await?;
            let mut outbound = TcpStream::connect(wss_address).await?;
            tokio::select! {
                result = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {
                    panic!("proxy transport ended early: {result:?}");
                }
                result = partition => result?,
            }
            silenced.send(()).expect("partition observer dropped");
            // Both proxy sockets stay open without forwarding any bytes or FIN/RST.
            hold.await?;
            drop((inbound, outbound));
            Ok::<_, crate::Error>(())
        });
        let (connector, acceptor) = tls_pair()?;
        let connect = async {
            let socket = TcpStream::connect(proxy_address).await?;
            let tls = connector
                .connect(ServerName::try_from("localhost")?, socket)
                .await?;
            let (ws, _) =
                client_async_with_config("wss://localhost/", tls, Some(ws_config())).await?;
            Ok::<_, crate::Error>(ws)
        };
        let accept = async {
            let tls = acceptor.accept(wss.accept().await?.0).await?;
            Ok::<_, crate::Error>(accept_async_with_config(tls, Some(ws_config())).await?)
        };
        let (agent_ws, server_ws) = tokio::try_join!(connect, accept)?;
        let address = tcp.local_addr()?;
        let agent_task = tokio::spawn(run(agent_ws, Side::Agent(target.local_addr()?)));
        let server_task = tokio::spawn(async move {
            let mut tcp = Some(Arc::new(tcp));
            let (_stop, stopping) = watch::channel(shutdown::Drain::Accepting);
            run(server_ws, Side::Server(&mut tcp, &stopping, "")).await
        });

        let mut client = TcpStream::connect(address).await?;
        let mut upstream = target.accept().await?.0;
        // Confirm OPENED reached Server before advancing the open timer.
        round_trip(&mut client, &mut upstream).await?;
        // Run multiple heartbeat cycles with the business stream idle.
        for _ in 0..3 {
            advance(PING_INTERVAL + Duration::from_millis(100)).await;
            round_trip(&mut client, &mut upstream).await?;
        }
        let mut flowing = TcpStream::connect(address).await?;
        let mut flowing_target = target.accept().await?.0;
        round_trip(&mut flowing, &mut flowing_target).await?;

        silence.send(()).expect("partition task ended");
        confirmed.await?;
        advance(PING_INTERVAL).await;
        // Leave a small margin around TLS writes and Tokio's timer granularity.
        advance(DEADLINE / 2).await;
        assert!(!server_task.is_finished());
        assert!(!agent_task.is_finished());
        advance(DEADLINE).await;
        for task in [server_task, agent_task] {
            let error = task.await?.expect_err("quiet partition must end session");
            assert_eq!(error.to_string(), "WebSocket Pong timed out");
        }
        for socket in [
            &mut client,
            &mut upstream,
            &mut flowing,
            &mut flowing_target,
        ] {
            expect_closed(socket).await?;
        }
        release.send(()).expect("proxy sockets closed too soon");
        proxy.await??;
        Ok(())
    })
    .await?
}
