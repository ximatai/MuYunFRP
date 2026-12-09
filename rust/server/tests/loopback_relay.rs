//! Experimental loopback relay. Run with:
//! cargo test -p muyun-frp-server --test loopback_relay -- --nocapture
//!
//! Both ends have two pre-wired TCP streams and share one WebSocket. In each
//! direction a stream may spend four frame credits of up to 4 KiB each. A credit
//! is returned only after write_all on the receiving stream's TCP socket. These
//! fixed allocations bound the entire bidirectional tunnel to 64 KiB of
//! unacknowledged payload. This count excludes TCP/kernel buffers, framing and
//! copies. The experimental frames are local to this target.

use std::collections::VecDeque;
use std::error::Error;
use std::future::pending;
use std::io::{self, ErrorKind};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::tcp::{ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{WebSocketStream, accept_async_with_config, client_async_with_config};

#[path = "support/dynamic_streams.rs"]
mod dynamic_streams;
#[path = "support/transport_comparison.rs"]
mod transport_comparison;

type Result<T = ()> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

const ENDPOINTS: usize = 2;
const STREAMS: usize = 2;
const CHUNK_BYTES: usize = 4096;
const WINDOW_FRAMES: usize = 4;
const STREAM_BYTES: usize = WINDOW_FRAMES * CHUNK_BYTES;
const TUNNEL_BYTES: usize = ENDPOINTS * STREAMS * STREAM_BYTES;
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Default)]
struct Backlog {
    frames: [[usize; STREAMS]; ENDPOINTS],
    // Cumulative DATA frames dispatched to the destination's TCP writer,
    // indexed by the sending endpoint, like the outstanding counters.
    received_frames: [[usize; STREAMS]; ENDPOINTS],
    bytes: [[usize; STREAMS]; ENDPOINTS],
    peak_stream_bytes: [[usize; STREAMS]; ENDPOINTS],
    peak_tunnel_bytes: usize,
    rejected_opens: usize,
}

impl Backlog {
    fn tunnel_bytes(&self) -> usize {
        self.bytes.iter().flatten().sum()
    }
}

// Each entry lives in the TCP source's in-flight window until the ordered
// receipt arrives or the session drops the source.
struct InFlight<'a> {
    stats: &'a watch::Sender<Backlog>,
    direction: usize,
    stream: usize,
    bytes: usize,
}

impl<'a> InFlight<'a> {
    fn new(
        stats: &'a watch::Sender<Backlog>,
        direction: usize,
        stream: usize,
        bytes: usize,
    ) -> Self {
        stats.send_modify(|stats| {
            stats.frames[direction][stream] += 1;
            let stream_bytes = &mut stats.bytes[direction][stream];
            *stream_bytes += bytes;
            let peak = &mut stats.peak_stream_bytes[direction][stream];
            *peak = (*peak).max(*stream_bytes);
            stats.peak_tunnel_bytes = stats.peak_tunnel_bytes.max(stats.tunnel_bytes());
        });
        Self {
            stats,
            direction,
            stream,
            bytes,
        }
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.stats.send_modify(|stats| {
            stats.frames[self.direction][self.stream] -= 1;
            stats.bytes[self.direction][self.stream] -= self.bytes;
        });
    }
}

fn data_frame(stream: u8, data: &[u8]) -> Message {
    let mut frame = Vec::with_capacity(data.len() + 2);
    frame.extend_from_slice(&[stream, b'D']);
    frame.extend_from_slice(data);
    Message::binary(frame)
}

fn control_frame(stream: u8, kind: u8) -> Message {
    Message::binary(vec![stream, kind])
}

enum Delivery {
    Data(Message),
    Fin,
}

#[derive(Clone, Copy)]
struct StreamId {
    wire: u8,
    slot: usize,
}

struct Dispatch {
    deliveries: mpsc::Sender<Delivery>,
    receipts: mpsc::Sender<()>,
}

fn dispatch(
    message: Message,
    streams: &[Option<Dispatch>; STREAMS],
    stats: &watch::Sender<Backlog>,
    incoming_direction: usize,
) -> Result {
    if let Message::Binary(frame) = &message
        && let [id, kind, body @ ..] = frame.as_ref()
        && let Some(Some(stream)) = streams.get(usize::from(*id))
    {
        let (slot, kind, body_len) = (usize::from(*id), *kind, body.len());
        return stream.deliver(message, slot, kind, body_len, stats, incoming_direction);
    }
    Err("invalid experimental message".into())
}

impl Dispatch {
    fn channel() -> (Self, FlowChannels) {
        let (deliveries, incoming) = mpsc::channel(WINDOW_FRAMES + 1);
        let (receipts, acks) = mpsc::channel(WINDOW_FRAMES);
        (
            Self {
                deliveries,
                receipts,
            },
            FlowChannels { incoming, acks },
        )
    }

    fn deliver(
        &self,
        message: Message,
        slot: usize,
        kind: u8,
        body_len: usize,
        stats: &watch::Sender<Backlog>,
        incoming_direction: usize,
    ) -> Result {
        // A stalled TCP destination only consumes its own queue capacity.
        // The tunnel reader never waits for an individual stream's writer.
        match kind {
            b'D' if (1..=CHUNK_BYTES).contains(&body_len) => {
                self.deliveries.try_send(Delivery::Data(message))?;
                stats.send_modify(|stats| stats.received_frames[incoming_direction][slot] += 1);
            }
            b'F' if body_len == 0 => self.deliveries.try_send(Delivery::Fin)?,
            b'A' if body_len == 0 => self.receipts.try_send(())?,
            _ => return Err("invalid experimental frame".into()),
        }
        Ok(())
    }
}

async fn tcp_source(
    mut tcp: ReadHalf<'_>,
    outgoing: &mpsc::Sender<Message>,
    mut receipts: mpsc::Receiver<()>,
    stats: &watch::Sender<Backlog>,
    direction: usize,
    stream: StreamId,
) -> Result {
    let mut buf = [0; CHUNK_BYTES];
    let mut window = VecDeque::with_capacity(WINDOW_FRAMES);
    let mut eof = false;
    while !eof || !window.is_empty() {
        tokio::select! {
            bytes = tcp.read(&mut buf), if !eof && window.len() < WINDOW_FRAMES => {
                let bytes = bytes?;
                if bytes == 0 {
                    eof = true;
                    outgoing.send(control_frame(stream.wire, b'F')).await?;
                } else {
                    window.push_back(InFlight::new(stats, direction, stream.slot, bytes));
                    outgoing.send(data_frame(stream.wire, &buf[..bytes])).await?;
                }
            }
            receipt = receipts.recv(), if !window.is_empty() => {
                receipt.ok_or("receipt channel closed")?;
                window.pop_front();
            }
        }
    }
    Ok(())
}

struct WriteGate {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

async fn tcp_sink(
    mut tcp: WriteHalf<'_>,
    outgoing: &mpsc::Sender<Message>,
    mut deliveries: mpsc::Receiver<Delivery>,
    mut gate: Option<WriteGate>,
    stream: u8,
) -> Result {
    while let Some(delivery) = deliveries.recv().await {
        match delivery {
            Delivery::Data(frame) => {
                if let Some(gate) = gate.take() {
                    gate.entered.send(()).map_err(|()| "gate observer closed")?;
                    gate.release.await?;
                }
                tcp.write_all(&frame.into_data()[2..]).await?;
                outgoing.send(control_frame(stream, b'A')).await?;
            }
            Delivery::Fin => {
                tcp.shutdown().await?;
                return Ok(());
            }
        }
    }
    Err("delivery channel closed".into())
}

struct Flow {
    tcp: TcpStream,
    gate: Option<WriteGate>,
}

struct FlowChannels {
    incoming: mpsc::Receiver<Delivery>,
    acks: mpsc::Receiver<()>,
}

impl FlowChannels {
    async fn run(
        self,
        Flow { mut tcp, gate }: Flow,
        outgoing: &mpsc::Sender<Message>,
        stats: &watch::Sender<Backlog>,
        direction: usize,
        stream: StreamId,
    ) -> Result {
        let (read, write) = tcp.split();
        tokio::try_join!(
            tcp_source(read, outgoing, self.acks, stats, direction, stream),
            tcp_sink(write, outgoing, self.incoming, gate, stream.wire),
        )?;
        Ok(())
    }
}

async fn relay<T: AsyncRead + AsyncWrite + Unpin>(
    ws: WebSocketStream<T>,
    flows: [Option<Flow>; STREAMS],
    stats: watch::Sender<Backlog>,
    direction: usize,
    close: oneshot::Receiver<()>,
) -> Result {
    let (mut writer, mut reader) = ws.split();
    // One window of data, one window of receipts, and one FIN per stream.
    let active = flows.iter().flatten().count();
    let (outgoing, mut send_queue) = mpsc::channel(active * (2 * WINDOW_FRAMES + 1));
    let mut streams = std::array::from_fn(|_| None);
    let flow_tasks = flows
        .into_iter()
        .enumerate()
        .filter_map(|(id, flow)| {
            let flow = flow?;
            let (dispatch, channels) = Dispatch::channel();
            streams[id] = Some(dispatch);
            let stream = StreamId {
                wire: u8::try_from(id).expect("experimental stream ID must fit in one byte"),
                slot: id,
            };
            Some(channels.run(flow, &outgoing, &stats, direction, stream))
        })
        .collect::<Vec<_>>();
    let flows = async {
        futures_util::future::try_join_all(flow_tasks).await?;
        // Keep draining any queued FINs/receipts until the test closes the tunnel.
        pending::<Result>().await
    };
    let send = async {
        tokio::pin!(close);
        loop {
            tokio::select! {
                result = &mut close => {
                    result?;
                    writer.send(Message::Close(None)).await?;
                    return Ok(());
                }
                message = send_queue.recv() => {
                    writer.send(message.ok_or("send queue closed")?).await?;
                }
            }
        }
    };
    let receive = async {
        while let Some(message) = reader.next().await {
            let message = message?;
            if matches!(message, Message::Close(_)) {
                return Ok(());
            }
            dispatch(message, &streams, &stats, 1 - direction)?;
        }
        Err("WebSocket ended before Close".into())
    };

    // Ending any of these futures drops the other two, including both TCP
    // streams, queued deliveries and any outstanding credit entries.
    tokio::select! {
        result = receive => result,
        result = send => result,
        result = flows => result,
    }
}

fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_frame_size(Some(CHUNK_BYTES + 2))
        .max_message_size(Some(CHUNK_BYTES + 2))
}

async fn tcp_pair() -> Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let (client, (target, _)) = tokio::try_join!(
        TcpStream::connect(listener.local_addr()?),
        listener.accept()
    )?;
    client.set_nodelay(true)?;
    target.set_nodelay(true)?;
    Ok((client, target))
}

struct Tunnel {
    tasks: JoinSet<Result>,
    stats: watch::Receiver<Backlog>,
    close: [oneshot::Sender<()>; ENDPOINTS],
}

impl Tunnel {
    async fn start(
        tcp: [[TcpStream; STREAMS]; ENDPOINTS],
        gates: [[Option<WriteGate>; STREAMS]; ENDPOINTS],
    ) -> Result<Self> {
        let (client, server) = tcp_pair().await?;
        let request = format!("ws://{}/", server.local_addr()?);
        let config = ws_config();
        let ((client, _), server) = tokio::try_join!(
            client_async_with_config(request, client, Some(config)),
            accept_async_with_config(server, Some(config)),
        )?;
        let (stats, snapshots) = watch::channel(Backlog::default());
        let [(close_a, stop_a), (close_b, stop_b)] = std::array::from_fn(|_| oneshot::channel());
        let mut tasks = JoinSet::new();
        for (direction, (ws, (tcp, (gates, stop)))) in [client, server]
            .into_iter()
            .zip(tcp.into_iter().zip(gates.into_iter().zip([stop_a, stop_b])))
            .enumerate()
        {
            let mut flows = tcp.into_iter().zip(gates);
            let flows = std::array::from_fn(|_| flows.next().map(|(tcp, gate)| Flow { tcp, gate }));
            tasks.spawn(relay(ws, flows, stats.clone(), direction, stop));
        }
        Ok(Self {
            tasks,
            stats: snapshots,
            close: [close_a, close_b],
        })
    }

    async fn wait_for(&mut self, condition: impl Fn(&Backlog) -> bool) -> Result<Backlog> {
        tokio::select! {
            snapshot = self.stats.wait_for(condition) => Ok(*snapshot?),
            result = self.tasks.join_next() => {
                let ended = result.ok_or("relay tasks missing")?;
                ended??;
                Err("relay stopped while waiting for backlog".into())
            }
        }
    }

    async fn stop(mut self) -> Result<Backlog> {
        let [close, peer] = self.close;
        close
            .send(())
            .map_err(|()| "closing endpoint already exited")?;
        while let Some(result) = self.tasks.join_next().await {
            result??;
        }
        drop(peer);
        let stats = *self.stats.borrow();
        assert_eq!(stats.frames, [[0; STREAMS]; ENDPOINTS]);
        assert_eq!(stats.tunnel_bytes(), 0);
        assert!(
            stats
                .peak_stream_bytes
                .iter()
                .flatten()
                .all(|&bytes| bytes <= STREAM_BYTES)
        );
        assert!(stats.peak_tunnel_bytes <= TUNNEL_BYTES);
        Ok(stats)
    }
}

fn write_gate() -> (WriteGate, oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (entered, wait) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    (
        WriteGate {
            entered,
            release: resume,
        },
        wait,
        release,
    )
}

fn payload(bytes: usize, mut state: u32) -> Vec<u8> {
    (0..bytes)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state.to_be_bytes()[0]
        })
        .collect()
}

async fn exchange(client: TcpStream, target: TcpStream, seed: u32) -> Result {
    let request = payload(128 * 1024 + 37, seed);
    let response = payload(80 * 1024 + 13, seed + 1);
    exchange_bytes(client, target, &request, &response).await
}

async fn exchange_bytes(
    mut client: TcpStream,
    mut target: TcpStream,
    request: &[u8],
    response: &[u8],
) -> Result {
    let client = async {
        client.write_all(request).await?;
        client.shutdown().await?;
        let mut received = Vec::new();
        client.read_to_end(&mut received).await?;
        assert_eq!(received, response);
        Ok::<(), io::Error>(())
    };
    let target = async {
        let mut received = Vec::new();
        target.read_to_end(&mut received).await?;
        assert_eq!(received, request);
        target.write_all(response).await?;
        target.shutdown().await
    };
    tokio::try_join!(client, target)?;
    Ok(())
}

#[tokio::test]
async fn fast_stream_finishes_with_slow_stream_at_its_credit_limit() -> Result {
    timeout(TEST_TIMEOUT, async {
        let (slow_client, slow_left) = tcp_pair().await?;
        let (slow_right, slow_target) = tcp_pair().await?;
        let (fast_client, fast_left) = tcp_pair().await?;
        let (fast_right, fast_target) = tcp_pair().await?;
        let (gate, entered, release) = write_gate();
        let mut tunnel = Tunnel::start(
            [[slow_left, fast_left], [slow_right, fast_right]],
            [[None, None], [Some(gate), None]],
        )
        .await?;

        let mut slow = std::pin::pin!(exchange(slow_client, slow_target, 17));
        let ready = async {
            entered.await?;
            tunnel
                .wait_for(|stats| {
                    stats.frames[0][0] == WINDOW_FRAMES
                        && stats.received_frames[0][0] == WINDOW_FRAMES
                })
                .await
        };
        let stalled = tokio::select! {
            result = ready => result?,
            _ = &mut slow => return Err("slow stream finished before the gate opened".into()),
        };
        assert!((1..=STREAM_BYTES).contains(&stalled.bytes[0][0]));
        let start = Instant::now();
        tokio::select! {
            result = exchange(fast_client, fast_target, 43) => result?,
            _ = &mut slow => return Err("slow stream finished before the fast stream".into()),
        }
        let elapsed = start.elapsed();
        let after_fast = *tunnel.stats.borrow();
        assert_eq!(after_fast.frames[0][0], WINDOW_FRAMES);
        assert_eq!(after_fast.received_frames[0][0], WINDOW_FRAMES);
        assert_eq!(after_fast.bytes[0][0], stalled.bytes[0][0]);
        assert!(after_fast.peak_stream_bytes[0][1] > 0);
        assert!(after_fast.peak_stream_bytes[1][1] > 0);

        release.send(()).map_err(|()| "slow TCP sink exited")?;
        slow.await?;
        tunnel.wait_for(|stats| stats.tunnel_bytes() == 0).await?;
        let done = tunnel.stop().await?;
        println!(
            "fast exchange took {elapsed:?} with slow backlog {} B ({} frames); peak stream backlog {:?} B, peak tunnel backlog {} B; final backlog {} B",
            stalled.bytes[0][0], stalled.frames[0][0], done.peak_stream_bytes,
            done.peak_tunnel_bytes, done.tunnel_bytes(),
        );
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn websocket_close_releases_both_directions_with_full_windows() -> Result {
    timeout(TEST_TIMEOUT, async {
        let (left_a, relay_left_a) = tcp_pair().await?;
        let (left_b, relay_left_b) = tcp_pair().await?;
        let (right_a, relay_right_a) = tcp_pair().await?;
        let (right_b, relay_right_b) = tcp_pair().await?;
        let (gate_a, entered_a, release_a) = write_gate();
        let (gate_b, entered_b, release_b) = write_gate();
        let (gate_c, entered_c, release_c) = write_gate();
        let (gate_d, entered_d, release_d) = write_gate();
        let mut tunnel = Tunnel::start(
            [[relay_left_a, relay_left_b], [relay_right_a, relay_right_b]],
            [[Some(gate_a), Some(gate_b)], [Some(gate_c), Some(gate_d)]],
        )
        .await?;
        let mut peers = [left_a, left_b, right_a, right_b];
        let data = payload(STREAM_BYTES, 99);
        for peer in &mut peers {
            peer.write_all(&data).await?;
        }
        tokio::try_join!(entered_a, entered_b, entered_c, entered_d)?;
        // Close after every DATA frame has been handed to a blocked writer or
        // its queue, so both relay endpoints have deliveries to clean up.
        let windows = [[WINDOW_FRAMES; STREAMS]; ENDPOINTS];
        let full = tunnel
            .wait_for(|stats| stats.frames == windows && stats.received_frames == windows)
            .await?;
        assert!(full.bytes.iter().flatten().all(|bytes| (1..=STREAM_BYTES).contains(bytes)));
        assert!(full.tunnel_bytes() <= TUNNEL_BYTES);

        let done = tunnel.stop().await?;
        for mut peer in peers {
            // Closing an endpoint with unread TCP data can reset that socket.
            match peer.read(&mut [0; 1]).await {
                Ok(0) => {}
                Err(error) if error.kind() == ErrorKind::ConnectionReset => {}
                other => panic!("expected a closed TCP peer without relayed data, got {other:?}"),
            }
        }
        drop([release_a, release_b, release_c, release_d]);
        println!(
            "close released {:?} B across {} full windows ({} B tunnel backlog, {} B limit); final backlog {} B and all TCP peers closed",
            full.bytes, ENDPOINTS * STREAMS, full.tunnel_bytes(), TUNNEL_BYTES, done.tunnel_bytes(),
        );
        Ok(())
    })
    .await?
}
