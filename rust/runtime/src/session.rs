use std::collections::HashMap;
use std::future::{Future, pending};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::future::{AbortHandle, Abortable, BoxFuture};
use futures_util::stream::FuturesUnordered;
use futures_util::{SinkExt, StreamExt};
use muyun_frp_protocol::{Frame, MAX_STREAMS, StreamId, WINDOW};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

use crate::server::shutdown;
use crate::{DEADLINE, Result, flow};

pub(crate) enum Side<'a> {
    Server(
        &'a mut Option<Arc<TcpListener>>,
        &'a watch::Receiver<shutdown::Drain>,
        &'a str,
    ),
    Agent(SocketAddr),
}

const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
const PING_INTERVAL: Duration = Duration::from_secs(20);
// One FIFO preserves OPENED before DATA and DATA before FIN. Relay frames
// cannot consume the whole FIFO, and dispatcher control sends never wait.
const RELAY_QUEUE: usize = MAX_STREAMS * (2 * WINDOW + 1);
const CONTROL_RESERVE: usize = 2 * MAX_STREAMS;
const SEND_QUEUE: usize = RELAY_QUEUE + CONTROL_RESERVE;

struct Queued {
    message: Message,
    relay_slot: Option<OwnedSemaphorePermit>,
}

#[derive(Clone)]
pub(crate) struct Outgoing {
    queue: mpsc::Sender<Queued>,
    relay_slots: Arc<Semaphore>,
}

impl Outgoing {
    fn channel(relay_limit: usize, queue_limit: usize) -> (Self, mpsc::Receiver<Queued>) {
        let (queue, receiver) = mpsc::channel(queue_limit);
        let outgoing = Self {
            queue,
            relay_slots: Arc::new(Semaphore::new(relay_limit)),
        };
        (outgoing, receiver)
    }

    pub(crate) async fn relay(&self, id: StreamId, frame: Frame) -> io::Result<()> {
        let slot = self
            .relay_slots
            .clone()
            .acquire_owned()
            .await
            .expect("relay slot semaphore stays open");
        self.queue
            .send(Queued {
                message: Message::Binary(frame.encode(id)),
                relay_slot: Some(slot),
            })
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "WebSocket writer ended"))
    }

    fn control(&self, id: StreamId, frame: Frame) -> Result<()> {
        self.queue
            .try_send(Queued {
                message: Message::Binary(frame.encode(id)),
                relay_slot: None,
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => "WebSocket send queue exhausted",
                mpsc::error::TrySendError::Closed(_) => "WebSocket writer ended",
            })?;
        Ok(())
    }
}

enum Phase {
    Opening(flow::RelaySocket),
    Dialing,
    Active(flow::Dispatch),
}

struct Stream {
    phase: Phase,
    work: AbortHandle,
}

enum Completion {
    OpenTimedOut,
    Dialed(io::Result<TcpStream>),
    Relayed(io::Result<()>),
}

type Work = BoxFuture<'static, (StreamId, Option<Completion>)>;

struct Session<'a> {
    log_prefix: &'a str,
    outgoing: Outgoing,
    streams: HashMap<StreamId, Stream>,
    work: FuturesUnordered<Work>,
    last_id: StreamId,
}

impl<'a> Session<'a> {
    fn new(outgoing: Outgoing, log_prefix: &'a str) -> Self {
        Self {
            log_prefix,
            outgoing,
            streams: HashMap::new(),
            work: FuturesUnordered::new(),
            last_id: 0,
        }
    }

    fn start(
        &mut self,
        id: StreamId,
        phase: Phase,
        work: impl Future<Output = Completion> + Send + 'static,
    ) {
        let (handle, registration) = AbortHandle::new_pair();
        self.work.push(Box::pin(async move {
            (id, Abortable::new(work, registration).await.ok())
        }));
        self.streams.insert(
            id,
            Stream {
                phase,
                work: handle,
            },
        );
    }

    fn open(&mut self, tcp: flow::RelaySocket) -> Result<()> {
        if self.streams.len() == MAX_STREAMS {
            return Ok(());
        }
        let id = self.last_id.checked_add(1).ok_or("stream IDs exhausted")?;
        self.last_id = id;
        let deadline = sleep(DEADLINE);
        self.start(id, Phase::Opening(tcp), async {
            deadline.await;
            Completion::OpenTimedOut
        });
        self.outgoing.control(id, Frame::Open)
    }

    fn dial(
        &mut self,
        id: StreamId,
        connect: impl Future<Output = io::Result<TcpStream>> + Send + 'static,
    ) -> Result<()> {
        if Some(id) != self.last_id.checked_add(1) {
            return Err("out-of-order stream ID".into());
        }
        self.last_id = id;
        if self.streams.len() == MAX_STREAMS {
            return self.outgoing.control(id, Frame::OpenFailed);
        }
        self.start(id, Phase::Dialing, async move {
            let tcp = timeout(DIAL_TIMEOUT, connect)
                .await
                .map_err(io::Error::from)
                .and_then(|result| result);
            Completion::Dialed(tcp)
        });
        Ok(())
    }

    fn relay(&mut self, id: StreamId, tcp: flow::RelaySocket) {
        let (dispatch, relay) = flow::channel();
        let outgoing = self.outgoing.clone();
        self.start(id, Phase::Active(dispatch), async move {
            Completion::Relayed(relay.run(tcp, id, outgoing).await)
        });
    }

    fn receive(&mut self, id: StreamId, frame: Frame, side: &Side<'_>) -> Result<()> {
        if matches!(frame, Frame::Open) {
            let Side::Agent(target) = side else {
                return Err("only Server may open a stream".into());
            };
            return self.dial(id, TcpStream::connect(*target));
        }
        let Some(stream) = self.streams.get_mut(&id) else {
            // In-flight frames may cross a close. IDs are never reused.
            return if id <= self.last_id {
                Ok(())
            } else {
                Err("frame for unknown stream".into())
            };
        };
        match (&mut stream.phase, frame) {
            (_, Frame::Reset) => {
                self.streams.remove(&id).unwrap().work.abort();
            }
            (Phase::Opening(_), frame @ (Frame::Opened | Frame::OpenFailed)) => {
                let stream = self.streams.remove(&id).unwrap();
                stream.work.abort();
                if let (Phase::Opening(tcp), Frame::Opened) = (stream.phase, frame) {
                    self.relay(id, tcp);
                } else {
                    eprintln!(
                        "{}stream {id}: Agent rejected target connection",
                        self.log_prefix
                    );
                }
            }
            (Phase::Active(dispatch), frame) => {
                if let Err(error) = dispatch.deliver(frame) {
                    eprintln!("{}stream {id}: {error}", self.log_prefix);
                    self.streams.remove(&id).unwrap().work.abort();
                    self.outgoing.control(id, Frame::Reset)?;
                }
            }
            _ => return Err("unexpected frame while opening stream".into()),
        }
        Ok(())
    }

    fn complete(&mut self, id: StreamId, completion: Option<Completion>) -> Result<()> {
        // An aborted opening timer may finish after the same ID begins relay.
        let Some(completion) = completion else {
            return Ok(());
        };
        self.streams.remove(&id);
        match completion {
            Completion::Dialed(Ok(tcp)) => {
                self.outgoing.control(id, Frame::Opened)?;
                self.relay(id, flow::RelaySocket::new(tcp, None));
            }
            Completion::Dialed(Err(error)) => {
                eprintln!("{}stream {id}: target dial: {error}", self.log_prefix);
                self.outgoing.control(id, Frame::OpenFailed)?;
            }
            Completion::OpenTimedOut => {
                eprintln!("{}stream {id}: open timed out", self.log_prefix);
                self.outgoing.control(id, Frame::Reset)?;
            }
            Completion::Relayed(Err(error)) => {
                eprintln!("{}stream {id}: TCP relay: {error}", self.log_prefix);
                self.outgoing.control(id, Frame::Reset)?;
            }
            Completion::Relayed(Ok(())) => {}
        }
        Ok(())
    }
}

async fn accept(side: &Side<'_>) -> io::Result<flow::RelaySocket> {
    match side {
        Side::Server(listener, stopping, _) if let Some(listener) = listener.as_ref() => {
            let (tcp, _) = listener.accept().await?;
            Ok(flow::RelaySocket::new(tcp, Some((*stopping).clone())))
        }
        _ => pending().await,
    }
}

enum Event {
    Accepted(flow::RelaySocket),
    Received(Message),
}

enum Drain {
    Server,
    Agent,
}

struct Probe {
    id: u64,
    flushed: oneshot::Sender<Instant>,
}

#[derive(Clone, Copy, Default)]
struct Pong {
    id: u64,
    received: Option<Instant>,
}

async fn heartbeat(probes: mpsc::Sender<Probe>, pong: &watch::Sender<Pong>) -> Result<()> {
    let mut replies = pong.subscribe();
    let mut next = Instant::now() + PING_INTERVAL;
    for id in 1..=u64::MAX {
        sleep_until(next).await;
        // Arm before handing the Ping to the writer. A fast Pong may be
        // read while the writer is still flushing the Ping.
        pong.send_replace(Pong { id, received: None });
        let (flushed, written) = oneshot::channel();
        let write_deadline = next + DEADLINE;
        let sent = timeout_at(write_deadline, async {
            probes.send(Probe { id, flushed }).await.ok()?;
            written.await.ok()
        })
        .await
        .map_err(|_| "WebSocket Ping send timed out")?
        .ok_or("WebSocket writer ended")?;
        if sent > write_deadline {
            return Err("WebSocket Ping send timed out".into());
        }

        let reply_deadline = sent + DEADLINE;
        let reply = timeout_at(
            reply_deadline,
            replies.wait_for(|pong| pong.received.is_some()),
        )
        .await
        .map_err(|_| "WebSocket Pong timed out")??;
        if reply.received.expect("waited for a Pong timestamp") > reply_deadline {
            return Err("WebSocket Pong timed out".into());
        }
        next = sent + PING_INTERVAL;
    }
    Err("WebSocket Ping IDs exhausted".into())
}

pub(crate) async fn run<T: AsyncRead + AsyncWrite + Unpin>(
    ws: WebSocketStream<T>,
    side: Side<'_>,
) -> Result<()> {
    let (outgoing, queue) = Outgoing::channel(RELAY_QUEUE, SEND_QUEUE);
    let log_prefix = match side {
        Side::Server(_, _, prefix) => prefix,
        Side::Agent(_) => "",
    };
    drive(ws, side, Session::new(outgoing, log_prefix), queue).await
}

async fn drive<T: AsyncRead + AsyncWrite + Unpin>(
    ws: WebSocketStream<T>,
    mut side: Side<'_>,
    mut session: Session<'_>,
    mut queue: mpsc::Receiver<Queued>,
) -> Result<()> {
    let (mut writer, mut reader) = ws.split();

    let (probes, mut pending_probe) = mpsc::channel::<Probe>(1);
    let (pong, _) = watch::channel(Pong::default());
    let stopping = match &side {
        Side::Server(_, stopping, _) => Some(*stopping),
        Side::Agent(_) => None,
    };
    let shutdown = async {
        match stopping {
            Some(stopping) => shutdown::requested(stopping).await,
            None => pending().await,
        }
    };
    let dispatch = async {
        tokio::pin!(shutdown);
        let mut draining = false;
        loop {
            if draining && session.streams.is_empty() {
                return Ok(Drain::Server);
            }
            tokio::select! {
                biased;
                mode = &mut shutdown, if !draining => {
                    let Side::Server(listener, ..) = &mut side else {
                        unreachable!("only Server receives a process drain request");
                    };
                    listener.take();
                    draining = true;
                    let boundary = if mode == shutdown::Drain::Rotate {
                        "Admission paused for credential rotation"
                    } else {
                        "Listeners closed"
                    };
                    eprintln!("{}{boundary}; draining admitted streams", session.log_prefix);
                }
                // Reap aborted work before accepting more opens.
                Some((id, completion)) = session.work.next() => session.complete(id, completion)?,
                event = async {
                    let event: Result<Event> = tokio::select! {
                        tcp = accept(&side) => tcp.map(Event::Accepted).map_err(Into::into),
                        message = reader.next() => Ok(Event::Received(message.transpose()?.ok_or("WebSocket closed")?)),
                    };
                    event
                } => match event? {
                    Event::Accepted(tcp) => session.open(tcp)?,
                    Event::Received(Message::Binary(message)) => {
                        let (id, frame) = Frame::decode(message)?;
                        session.receive(id, frame, &side)?;
                    }
                    Event::Received(Message::Pong(payload)) => {
                        pong.send_if_modified(|pong| {
                            if pong.id != 0 && pong.received.is_none() && payload[..] == pong.id.to_be_bytes() {
                                pong.received = Some(Instant::now());
                                return true;
                            }
                            false
                        });
                    }
                    // Tungstenite queues and flushes the matching Pong while reading.
                    Event::Received(Message::Ping(_)) => {}
                    Event::Received(Message::Close(Some(frame)))
                        if frame.code == CloseCode::Away && matches!(side, Side::Agent(_)) => {
                        return Ok(Drain::Agent);
                    }
                    Event::Received(Message::Close(_)) => return Err("WebSocket closed".into()),
                    Event::Received(_) => return Err("expected a binary WebSocket message".into()),
                }
            }
        }
    };
    let mut agent = {
        let write = async {
            loop {
                tokio::select! {
                    // A Ping can pass queued application frames, but never
                    // interrupts a write or changes the application FIFO order.
                    biased;
                    Some(probe) = pending_probe.recv() => {
                        writer.send(Message::Ping(Bytes::copy_from_slice(&probe.id.to_be_bytes()))).await?;
                        let _ = probe.flushed.send(Instant::now());
                    }
                    queued = queue.recv() => {
                        let Some(Queued { message, relay_slot }) = queued else {
                            return Ok::<_, crate::Error>(());
                        };
                        // The writer owns one in-flight message beyond the FIFO budget.
                        drop(relay_slot);
                        timeout(DEADLINE, writer.send(message))
                            .await
                            .map_err(|_| "WebSocket write timed out")??;
                    }
                }
            }
        };
        tokio::pin!(write);
        let drain: Result<Drain> = tokio::select! {
            result = &mut write => return result,
            result = dispatch => result,
            result = heartbeat(probes, &pong) => return result,
        };
        match drain? {
            Drain::Server => {
                // Release every sender, including aborted relay work, then let
                // the same writer finish its in-flight message and the FIFO.
                drop(session);
                write.await?;
                None
            }
            Drain::Agent => Some(session),
        }
    };
    if let Some(session) = &mut agent {
        // The Server has already received both directions' terminal events on
        // its side. Deliver its buffered tail to target TCP sockets before
        // flushing the Close reply that tungstenite queued while reading.
        timeout(DEADLINE, async {
            while !session.streams.is_empty() {
                tokio::select! {
                    Some((id, completion)) = session.work.next() => session.complete(id, completion)?,
                    // No more application messages can be sent after Close.
                    Some(_) = queue.recv() => {}
                }
            }
            writer.flush().await?;
            Ok::<_, crate::Error>(())
        })
        .await
        .map_err(|_| "WebSocket drain reply timed out")??;
    } else {
        writer
            .send(Message::Close(Some(CloseFrame {
                code: CloseCode::Away,
                reason: "".into(),
            })))
            .await?;
        while let Some(message) = reader.next().await {
            if matches!(message?, Message::Close(_)) {
                return Ok(());
            }
        }
        return Err("WebSocket closed before drain reply".into());
    }
    Err("WebSocket closed by Server for shutdown".into())
}

#[cfg(test)]
mod tests;
