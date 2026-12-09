use std::collections::HashMap;
use std::future::{Future, pending};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{AbortHandle, Abortable, BoxFuture};
use futures_util::stream::FuturesUnordered;
use futures_util::{SinkExt, StreamExt};
use muyun_frp_protocol::{Frame, MAX_STREAMS, StreamId, WINDOW};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

use crate::{DEADLINE, Result, flow, next_binary};

pub(crate) enum Side<'a> {
    Server(&'a TcpListener),
    Agent(SocketAddr),
}

const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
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
    Opening(TcpStream),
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

struct Session {
    outgoing: Outgoing,
    streams: HashMap<StreamId, Stream>,
    work: FuturesUnordered<Work>,
    last_id: StreamId,
}

impl Session {
    fn new(outgoing: Outgoing) -> Self {
        Self {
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

    fn open(&mut self, tcp: TcpStream) -> Result<()> {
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

    fn relay(&mut self, id: StreamId, tcp: TcpStream) {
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
                    eprintln!("stream {id}: Agent rejected target connection");
                }
            }
            (Phase::Active(dispatch), frame) => {
                if let Err(error) = dispatch.deliver(frame) {
                    eprintln!("stream {id}: {error}");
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
                self.relay(id, tcp);
            }
            Completion::Dialed(Err(error)) => {
                eprintln!("stream {id}: target dial: {error}");
                self.outgoing.control(id, Frame::OpenFailed)?;
            }
            Completion::OpenTimedOut => {
                eprintln!("stream {id}: open timed out");
                self.outgoing.control(id, Frame::Reset)?;
            }
            Completion::Relayed(Err(error)) => {
                eprintln!("stream {id}: TCP relay: {error}");
                self.outgoing.control(id, Frame::Reset)?;
            }
            Completion::Relayed(Ok(())) => {}
        }
        Ok(())
    }
}

async fn accept(side: &Side<'_>) -> io::Result<TcpStream> {
    match side {
        Side::Server(listener) => Ok(listener.accept().await?.0),
        Side::Agent(_) => pending().await,
    }
}

enum Event {
    Accepted(TcpStream),
    Received(bytes::Bytes),
}

pub(crate) async fn run<T: AsyncRead + AsyncWrite + Unpin>(
    ws: WebSocketStream<T>,
    side: Side<'_>,
) -> Result<()> {
    let (outgoing, queue) = Outgoing::channel(RELAY_QUEUE, SEND_QUEUE);
    run_with_queue(ws, side, outgoing, queue).await
}

async fn run_with_queue<T: AsyncRead + AsyncWrite + Unpin>(
    ws: WebSocketStream<T>,
    side: Side<'_>,
    outgoing: Outgoing,
    mut queue: mpsc::Receiver<Queued>,
) -> Result<()> {
    let (mut writer, mut reader) = ws.split();
    let mut session = Session::new(outgoing);

    let write = async {
        while let Some(Queued {
            message,
            relay_slot,
        }) = queue.recv().await
        {
            // The writer owns one in-flight message beyond the FIFO budget.
            drop(relay_slot);
            timeout(DEADLINE, writer.send(message))
                .await
                .map_err(|_| "WebSocket write timed out")??;
        }
        Ok::<_, crate::Error>(())
    };
    let dispatch = async {
        loop {
            tokio::select! {
                // Reap aborted work before accepting more opens.
                biased;
                Some((id, completion)) = session.work.next() => session.complete(id, completion)?,
                event = async {
                    tokio::select! {
                        tcp = accept(&side) => tcp.map(Event::Accepted).map_err(Into::into),
                        message = next_binary(&mut reader) => message.map(Event::Received),
                    }
                } => match event? {
                    Event::Accepted(tcp) => session.open(tcp)?,
                    Event::Received(message) => {
                        let (id, frame) = Frame::decode(message)?;
                        session.receive(id, frame, &side)?;
                    }
                }
            }
        }
    };
    // The dispatcher owns all TCP sockets and dial/relay futures. Returning
    // from either branch drops the entire session, including in-progress dials.
    tokio::select! {
        result = write => result,
        result = dispatch => result,
    }
}

#[cfg(test)]
mod tests;
