//! Single-WSS dynamic opening experiment. All sockets and credentials are local
//! to the test. Control messages below are private to the experiment.

use std::net::SocketAddr;
use std::sync::Arc;

use futures_util::future::{AbortHandle, Abortable, BoxFuture};
use futures_util::stream::FuturesUnordered;

use super::transport_comparison::{TlsLab, Wss};
use super::*;

const TOKEN: &[u8] = b"dynamic-streams-test-token";
const AUTH: u8 = b'T';
const AUTH_OK: u8 = b'K';
const OPEN: u8 = b'O';
const OPENED: u8 = b'Y';
const OPEN_FAILED: u8 = b'N';
const RESET: u8 = b'R';
const OPEN_TIMEOUT: Duration = Duration::from_secs(3);

enum Local {
    Server(Arc<TcpListener>),
    Agent {
        target: SocketAddr,
        gate: Option<DialGate>,
    },
}

impl Local {
    async fn accept(&self) -> io::Result<TcpStream> {
        match self {
            Self::Server(listener) => Ok(listener.accept().await?.0),
            Self::Agent { .. } => pending().await,
        }
    }
}

// The optional gate delays delivery of an already connected socket so tests
// can check cancellation even after the dial has acquired a resource.
struct DialGate {
    stream: u8,
    connected: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

async fn dial(target: SocketAddr, gate: Option<DialGate>) -> Result<TcpStream> {
    let tcp = TcpStream::connect(target).await?;
    tcp.set_nodelay(true)?;
    if let Some(gate) = gate {
        gate.connected
            .send(())
            .map_err(|()| "dial observer closed")?;
        gate.release.await?;
    }
    Ok(tcp)
}

enum Phase {
    Opening(TcpStream, AbortHandle),
    Dialing(AbortHandle),
    Active(Dispatch, AbortHandle),
}

impl Phase {
    fn abort(self) {
        match self {
            Self::Opening(_, handle) | Self::Dialing(handle) | Self::Active(_, handle) => {
                handle.abort();
            }
        }
    }
}

enum Completion {
    OpenTimeout,
    Dialed(Result<TcpStream>),
    Relayed(Result),
}

type Work<'a> = BoxFuture<'a, (StreamId, Option<Completion>)>;

struct Session<'a> {
    local: Local,
    outgoing: &'a mpsc::Sender<Message>,
    stats: &'a watch::Sender<Backlog>,
    direction: usize,
    streams: [Option<(u8, Phase)>; STREAMS],
    last_id: u8,
    work: FuturesUnordered<Work<'a>>,
}

impl<'a> Session<'a> {
    fn free_slot(&self) -> Option<usize> {
        self.streams.iter().position(Option::is_none)
    }

    fn slot_for(&self, wire: u8) -> Option<usize> {
        self.streams
            .iter()
            .position(|stream| stream.as_ref().is_some_and(|(id, _)| *id == wire))
    }

    fn take(&mut self, id: StreamId) -> Phase {
        self.streams[id.slot]
            .take()
            .expect("stream slot occupied")
            .1
    }

    fn run(
        &mut self,
        id: StreamId,
        work: impl Future<Output = Completion> + Send + 'a,
    ) -> AbortHandle {
        let (handle, registration) = AbortHandle::new_pair();
        self.work.push(Box::pin(async move {
            (id, Abortable::new(work, registration).await.ok())
        }));
        handle
    }

    async fn control(&mut self, wire: u8, kind: u8) -> Result {
        self.outgoing.send(control_frame(wire, kind)).await?;
        Ok(())
    }

    async fn open(&mut self, tcp: TcpStream) -> Result {
        let (Some(slot), Some(wire)) = (self.free_slot(), self.last_id.checked_add(1)) else {
            // Closing this accepted socket refuses excess or exhausted opens.
            return Ok(());
        };
        tcp.set_nodelay(true)?;
        self.last_id = wire;
        let id = StreamId { wire, slot };
        let timer = self.run(id, async {
            tokio::time::sleep(OPEN_TIMEOUT).await;
            Completion::OpenTimeout
        });
        self.streams[slot] = Some((wire, Phase::Opening(tcp, timer)));
        self.control(wire, OPEN).await
    }

    async fn start_dial(&mut self, wire: u8) -> Result {
        let Local::Agent { target, gate } = &mut self.local else {
            return Err("only the server can initiate a stream".into());
        };
        if wire <= self.last_id {
            return Err("stream ID did not advance".into());
        }
        self.last_id = wire;
        let Some(slot) = self.streams.iter().position(Option::is_none) else {
            return self.control(wire, OPEN_FAILED).await;
        };

        let target = *target;
        let gate = gate.take_if(|gate| gate.stream == wire);
        let id = StreamId { wire, slot };
        let handle = self.run(id, async move {
            Completion::Dialed(match timeout(OPEN_TIMEOUT, dial(target, gate)).await {
                Ok(result) => result,
                Err(error) => Err(error.into()),
            })
        });
        self.streams[slot] = Some((wire, Phase::Dialing(handle)));
        Ok(())
    }

    fn start_relay(&mut self, id: StreamId, tcp: TcpStream) {
        let (dispatch, channels) = Dispatch::channel();
        let outgoing = self.outgoing;
        let stats = self.stats;
        let direction = self.direction;
        let handle = self.run(id, async move {
            let flow = Flow { tcp, gate: None };
            Completion::Relayed(channels.run(flow, outgoing, stats, direction, id).await)
        });
        self.streams[id.slot] = Some((id.wire, Phase::Active(dispatch, handle)));
    }

    async fn receive(&mut self, message: Message) -> Result {
        let Message::Binary(frame) = &message else {
            return Err("expected binary stream message".into());
        };
        let [wire, kind, body @ ..] = frame.as_ref() else {
            return Err("missing stream header".into());
        };
        let (wire, kind, body_len) = (*wire, *kind, body.len());
        if kind == OPEN && body_len == 0 {
            return self.start_dial(wire).await;
        }
        let Some(slot) = self.slot_for(wire) else {
            if wire != 0 && wire <= self.last_id {
                // A reset or a normal finish can cross frames already in flight.
                return Ok(());
            }
            return Err("message for an unallocated stream".into());
        };
        let id = StreamId { wire, slot };
        match kind {
            OPENED if body_len == 0 => {
                let Phase::Opening(tcp, timer) = self.take(id) else {
                    return Err("unexpected dial success".into());
                };
                timer.abort();
                self.start_relay(id, tcp);
                Ok(())
            }
            OPEN_FAILED if body_len == 0 => {
                let Phase::Opening(tcp, timer) = self.take(id) else {
                    return Err("unexpected dial failure".into());
                };
                timer.abort();
                self.stats.send_modify(|stats| stats.rejected_opens += 1);
                drop(tcp);
                Ok(())
            }
            RESET if body_len == 0 => {
                self.take(id).abort();
                Ok(())
            }
            _ => {
                let (_, Phase::Active(dispatch, _)) = self.streams[slot].as_ref().unwrap() else {
                    return Err("relay frame before dial success".into());
                };
                if dispatch
                    .deliver(
                        message,
                        slot,
                        kind,
                        body_len,
                        self.stats,
                        1 - self.direction,
                    )
                    .is_err()
                {
                    self.take(id).abort();
                    self.control(wire, RESET).await?;
                }
                Ok(())
            }
        }
    }

    async fn complete(&mut self, id: StreamId, completion: Completion) -> Result {
        if self.slot_for(id.wire) != Some(id.slot) {
            return Ok(());
        }
        self.take(id);
        match completion {
            Completion::Dialed(Ok(tcp)) => {
                // Queue the success before the relay can read from the target.
                self.control(id.wire, OPENED).await?;
                self.start_relay(id, tcp);
                Ok(())
            }
            Completion::Dialed(Err(_)) => self.control(id.wire, OPEN_FAILED).await,
            Completion::OpenTimeout | Completion::Relayed(Err(_)) => {
                self.control(id.wire, RESET).await
            }
            Completion::Relayed(Ok(())) => Ok(()),
        }
    }
}

async fn relay_session(
    ws: Wss,
    local: Local,
    stats: watch::Sender<Backlog>,
    direction: usize,
) -> Result {
    let (mut writer, mut reader) = ws.split();
    // A data window, receipts, FIN and open/reset control space for each slot.
    // This queue also bounds residual frames from streams that just closed.
    let (outgoing, mut send_queue) = mpsc::channel(STREAMS * (2 * WINDOW_FRAMES + 3));
    let mut session = Session {
        local,
        outgoing: &outgoing,
        stats: &stats,
        direction,
        streams: std::array::from_fn(|_| None),
        last_id: 0,
        work: FuturesUnordered::new(),
    };
    let send = async {
        while let Some(message) = send_queue.recv().await {
            writer.send(message).await?;
        }
        Ok(())
    };
    let drive = async {
        loop {
            tokio::select! {
                biased;
                Some((id, completion)) = session.work.next() => {
                    if let Some(completion) = completion {
                        session.complete(id, completion).await?;
                    }
                }
                message = reader.next() => {
                    let Some(message) = message else { return Ok(()) };
                    let message = message?;
                    if matches!(message, Message::Close(_)) {
                        return Ok(());
                    }
                    session.receive(message).await?;
                }
                tcp = session.local.accept() => session.open(tcp?).await?,
            }
        }
    };
    // Dropping this session drops all unfinished dials and both halves of
    // every attached TCP socket. No work can report into another session.
    tokio::select! {
        result = send => result,
        result = drive => result,
    }
}

struct Server {
    clients: Arc<TcpListener>,
    current: JoinSet<Result>,
}

impl Server {
    async fn bind() -> Result<Self> {
        Ok(Self {
            clients: Arc::new(TcpListener::bind(("127.0.0.1", 0)).await?),
            current: JoinSet::new(),
        })
    }

    async fn connect(&self) -> Result<TcpStream> {
        Ok(TcpStream::connect(self.clients.local_addr()?).await?)
    }

    async fn attach(&mut self, mut ws: Wss, stats: watch::Sender<Backlog>) -> Result<bool> {
        let expected = auth_frame(TOKEN);
        let request = timeout(OPEN_TIMEOUT, ws.next()).await?;
        if request.transpose()? != Some(expected) {
            ws.send(Message::Close(None)).await?;
            return Ok(false);
        }

        // Only an authenticated candidate can replace the active session.
        // Stop the previous accept loop and reclaim its sockets before the
        // new one starts accepting on the same listener.
        self.current.shutdown().await;
        ws.send(control_frame(0, AUTH_OK)).await?;
        self.current.spawn(relay_session(
            ws,
            Local::Server(self.clients.clone()),
            stats,
            0,
        ));
        Ok(true)
    }
}

fn auth_frame(token: &[u8]) -> Message {
    let mut bytes = vec![0, AUTH];
    bytes.extend_from_slice(token);
    Message::binary(bytes)
}

struct Agent {
    running: JoinSet<Result>,
    stats: watch::Receiver<Backlog>,
}

impl Agent {
    async fn attach(
        server: &mut Server,
        lab: &TlsLab,
        target: SocketAddr,
        gate: Option<DialGate>,
    ) -> Result<Self> {
        let [mut agent, candidate] = lab.pair().await?;
        let (stats, snapshots) = watch::channel(Backlog::default());
        agent.send(auth_frame(TOKEN)).await?;
        assert!(server.attach(candidate, stats.clone()).await?);
        assert_eq!(
            agent.next().await.transpose()?,
            Some(control_frame(0, AUTH_OK)),
        );
        let mut running = JoinSet::new();
        running.spawn(relay_session(
            agent,
            Local::Agent { target, gate },
            stats,
            1,
        ));
        Ok(Self {
            running,
            stats: snapshots,
        })
    }

    async fn expect_server_disconnect(mut self) -> Result {
        expect_transport_loss(
            self.running
                .join_next()
                .await
                .ok_or("agent relay missing")??,
        )?;
        self.assert_released();
        Ok(())
    }

    fn assert_released(&self) {
        let stats = self.stats.borrow();
        assert_eq!(stats.frames, [[0; STREAMS]; ENDPOINTS]);
        assert_eq!(stats.tunnel_bytes(), 0);
        assert!(stats.peak_tunnel_bytes <= TUNNEL_BYTES);
    }
}

fn expect_transport_loss(result: Result) -> Result {
    use tokio_tungstenite::tungstenite::{Error, error::ProtocolError};

    let error = result.expect_err("expected abrupt WSS disconnect");
    match error.downcast_ref::<Error>() {
        Some(Error::Protocol(ProtocolError::ResetWithoutClosingHandshake)) => Ok(()),
        Some(Error::Io(io))
            if matches!(
                io.kind(),
                ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset
            ) =>
        {
            Ok(())
        }
        _ => Err(error),
    }
}

async fn expect_closed(mut tcp: TcpStream) -> Result {
    match tcp.read(&mut [0]).await {
        Ok(0) => Ok(()),
        Err(error) if error.kind() == ErrorKind::ConnectionReset => Ok(()),
        other => Err(format!("expected closed TCP socket, got {other:?}").into()),
    }
}

async fn check_bytes(source: &mut TcpStream, sink: &mut TcpStream, bytes: &[u8]) -> Result {
    source.write_all(bytes).await?;
    let mut received = vec![0; bytes.len()];
    sink.read_exact(&mut received).await?;
    assert_eq!(received, bytes);
    Ok(())
}

#[tokio::test]
async fn two_clients_open_and_half_close_on_one_wss() -> Result {
    timeout(TEST_TIMEOUT, async {
        let lab = TlsLab::new()?;
        let mut server = Server::bind().await?;
        let target = TcpListener::bind(("127.0.0.1", 0)).await?;
        let agent = Agent::attach(&mut server, &lab, target.local_addr()?, None).await?;
        let first = server.connect().await?;
        let (first_target, _) = target.accept().await?;
        let second = server.connect().await?;
        let (second_target, _) = target.accept().await?;

        tokio::try_join!(
            exchange(first, first_target, 31),
            exchange(second, second_target, 73)
        )?;
        assert!(agent.stats.borrow().peak_tunnel_bytes > 0);
        assert!(agent.stats.borrow().peak_tunnel_bytes <= TUNNEL_BYTES);
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn rejected_sessions_and_failed_dials_leave_healthy_stream_running() -> Result {
    timeout(TEST_TIMEOUT, async {
        let lab = TlsLab::new()?;
        let mut server = Server::bind().await?;
        let target = TcpListener::bind(("127.0.0.1", 0)).await?;
        let agent = Agent::attach(&mut server, &lab, target.local_addr()?, None).await?;
        let mut healthy = server.connect().await?;
        let (mut healthy_target, _) = target.accept().await?;
        check_bytes(&mut healthy, &mut healthy_target, b"before rejection").await?;

        // An unauthenticated OPEN and an invalid credential both receive
        // Close as their first reply, with the original session intact.
        for request in [control_frame(1, OPEN), auth_frame(b"wrong-token")] {
            let [mut candidate, incoming] = lab.pair().await?;
            candidate.send(request).await?;
            assert!(
                !server
                    .attach(incoming, watch::channel(Backlog::default()).0)
                    .await?
            );
            assert!(matches!(
                candidate.next().await.transpose()?,
                Some(Message::Close(_))
            ));
        }

        // Keep the established target connection, while new connects to its
        // configured port now fail at the actual loopback socket.
        drop(target);
        expect_closed(server.connect().await?).await?;
        assert_eq!(agent.stats.borrow().rejected_opens, 1);
        check_bytes(&mut healthy_target, &mut healthy, b"after dial failure").await?;
        exchange(healthy, healthy_target, 113).await
    })
    .await?
}

#[tokio::test]
async fn replacing_session_reclaims_active_and_connected_pending_dial() -> Result {
    timeout(TEST_TIMEOUT, async {
        let lab = TlsLab::new()?;
        let mut server = Server::bind().await?;
        let target = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = target.local_addr()?;
        let (connected, dial_connected) = oneshot::channel();
        let (release, hold) = oneshot::channel();
        let old = Agent::attach(
            &mut server,
            &lab,
            address,
            Some(DialGate {
                stream: 2,
                connected,
                release: hold,
            }),
        )
        .await?;
        let mut old_client = server.connect().await?;
        let (mut old_target, _) = target.accept().await?;
        check_bytes(&mut old_client, &mut old_target, b"old session").await?;
        let mut pending_client = server.connect().await?;
        let (mut pending_target, _) = target.accept().await?;
        dial_connected.await?;
        pending_client.write_all(b"must wait for OPENED").await?;

        assert!(!release.is_closed());
        let _new = Agent::attach(&mut server, &lab, address, None).await?;
        // Reuse the same wire IDs in the replacement session while the
        // previous connected dial is held at the result boundary.
        let new_first = server.connect().await?;
        let (new_first_target, _) = target.accept().await?;
        let new_second = server.connect().await?;
        let (new_second_target, _) = target.accept().await?;

        old.expect_server_disconnect().await?;
        assert!(
            release.send(()).is_err(),
            "old dial still has its result receiver"
        );
        let mut unexpected = Vec::new();
        pending_target.read_to_end(&mut unexpected).await?;
        assert!(
            unexpected.is_empty(),
            "relayed before OPENED: {unexpected:?}"
        );
        tokio::try_join!(
            expect_closed(old_client),
            expect_closed(old_target),
            expect_closed(pending_client),
            exchange(new_first, new_first_target, 151),
            exchange(new_second, new_second_target, 191),
        )?;

        Ok(())
    })
    .await?
}

#[tokio::test]
async fn agent_disconnect_closes_tcp_without_replacement() -> Result {
    timeout(TEST_TIMEOUT, async {
        let lab = TlsLab::new()?;
        let mut server = Server::bind().await?;
        let target = TcpListener::bind(("127.0.0.1", 0)).await?;
        let mut agent = Agent::attach(&mut server, &lab, target.local_addr()?, None).await?;
        let mut client = server.connect().await?;
        let (mut target_peer, _) = target.accept().await?;
        check_bytes(&mut client, &mut target_peer, b"before transport loss").await?;

        agent.running.shutdown().await;
        expect_transport_loss(
            server
                .current
                .join_next()
                .await
                .ok_or("server relay missing")??,
        )?;
        tokio::try_join!(expect_closed(client), expect_closed(target_peer))?;
        agent.assert_released();
        Ok(())
    })
    .await?
}
