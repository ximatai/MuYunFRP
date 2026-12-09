use std::collections::HashMap;
use std::future::{Future, pending};
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use futures_util::future::{AbortHandle, Abortable, BoxFuture};
use futures_util::stream::FuturesUnordered;
use futures_util::{SinkExt, StreamExt};
use muyun_frp_protocol::{Frame, MAX_STREAMS, StreamId, WINDOW};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

use crate::{DEADLINE, Result, flow, next_binary};

pub(crate) enum Side<'a> {
    Server(&'a TcpListener),
    Agent(SocketAddr),
}

const DIAL_TIMEOUT: Duration = Duration::from_secs(5);
const SEND_QUEUE: usize = MAX_STREAMS * (2 * WINDOW + 3);

#[derive(Clone)]
pub(crate) struct Outgoing(mpsc::Sender<Message>);

impl Outgoing {
    pub(crate) async fn send(&self, id: StreamId, frame: Frame) -> io::Result<()> {
        self.0
            .send(Message::Binary(frame.encode(id)))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "WebSocket writer ended"))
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

    async fn open(&mut self, tcp: TcpStream) -> Result<()> {
        if self.streams.len() == MAX_STREAMS {
            return Ok(());
        }
        let id = self.last_id.checked_add(1).ok_or("stream IDs exhausted")?;
        self.last_id = id;
        self.start(id, Phase::Opening(tcp), async {
            sleep(DEADLINE).await;
            Completion::OpenTimedOut
        });
        self.outgoing.send(id, Frame::Open).await?;
        Ok(())
    }

    async fn dial(&mut self, id: StreamId, target: SocketAddr) -> Result<()> {
        if Some(id) != self.last_id.checked_add(1) {
            return Err("out-of-order stream ID".into());
        }
        self.last_id = id;
        if self.streams.len() == MAX_STREAMS {
            self.outgoing.send(id, Frame::OpenFailed).await?;
            return Ok(());
        }
        self.start(id, Phase::Dialing, async move {
            let tcp = timeout(DIAL_TIMEOUT, TcpStream::connect(target))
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

    async fn receive(&mut self, id: StreamId, frame: Frame, side: &Side<'_>) -> Result<()> {
        if matches!(frame, Frame::Open) {
            let Side::Agent(target) = side else {
                return Err("only Server may open a stream".into());
            };
            return self.dial(id, *target).await;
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
                    self.outgoing.send(id, Frame::Reset).await?;
                }
            }
            _ => return Err("unexpected frame while opening stream".into()),
        }
        Ok(())
    }

    async fn complete(&mut self, id: StreamId, completion: Option<Completion>) -> Result<()> {
        // An aborted opening timer may finish after the same ID begins relay.
        let Some(completion) = completion else {
            return Ok(());
        };
        self.streams.remove(&id);
        match completion {
            Completion::Dialed(Ok(tcp)) => {
                self.outgoing.send(id, Frame::Opened).await?;
                self.relay(id, tcp);
            }
            Completion::Dialed(Err(error)) => {
                eprintln!("stream {id}: target dial: {error}");
                self.outgoing.send(id, Frame::OpenFailed).await?;
            }
            Completion::OpenTimedOut => {
                eprintln!("stream {id}: open timed out");
                self.outgoing.send(id, Frame::Reset).await?;
            }
            Completion::Relayed(Err(error)) => {
                eprintln!("stream {id}: TCP relay: {error}");
                self.outgoing.send(id, Frame::Reset).await?;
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
    let (mut writer, mut reader) = ws.split();
    let (outgoing, mut queue) = mpsc::channel(SEND_QUEUE);
    let mut session = Session {
        outgoing: Outgoing(outgoing),
        streams: HashMap::new(),
        work: FuturesUnordered::new(),
        last_id: 0,
    };

    let write = async {
        while let Some(message) = queue.recv().await {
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
                Some((id, completion)) = session.work.next() => session.complete(id, completion).await?,
                event = async {
                    tokio::select! {
                        tcp = accept(&side) => tcp.map(Event::Accepted).map_err(Into::into),
                        message = next_binary(&mut reader) => message.map(Event::Received),
                    }
                } => match event? {
                    Event::Accepted(tcp) => session.open(tcp).await?,
                    Event::Received(message) => {
                        let (id, frame) = Frame::decode(message)?;
                        session.receive(id, frame, &side).await?;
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
