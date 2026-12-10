use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use muyun_frp_protocol::{Frame, MAX_DATA, StreamId, WINDOW};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};

use crate::server::shutdown::Drain;
use crate::session::Outgoing;

pub(crate) struct RelaySocket {
    tcp: TcpStream,
    stopping: Option<watch::Receiver<Drain>>,
    forwarded_fin: bool,
}

impl RelaySocket {
    pub(crate) fn new(tcp: TcpStream, stopping: Option<watch::Receiver<Drain>>) -> Self {
        Self {
            tcp,
            stopping,
            forwarded_fin: false,
        }
    }
}

impl Drop for RelaySocket {
    fn drop(&mut self) {
        // Cancellation during Server drain must not manufacture a clean EOF
        // for a response whose DATA and FIN were not delivered to TCP.
        if !self.forwarded_fin
            && self
                .stopping
                .as_ref()
                .is_some_and(|stop| stop.borrow().requested())
            && let Err(error) = self.tcp.set_zero_linger()
        {
            eprintln!("Server: configure abortive TCP close during drain: {error}");
        }
    }
}

pub(crate) struct Dispatch {
    incoming: mpsc::Sender<Incoming>,
    receive_window: Arc<Semaphore>,
    send_window: Arc<SendWindow>,
    received_fin: bool,
}

pub(crate) struct Relay {
    incoming: mpsc::Receiver<Incoming>,
    send_window: Arc<SendWindow>,
}

struct SendWindow {
    available: Semaphore,
    outstanding: AtomicUsize,
}

enum Incoming {
    Data(Bytes, OwnedSemaphorePermit),
    Fin,
}

pub(crate) fn channel() -> (Dispatch, Relay) {
    // FIN has its own queue slot and is ordered after all preceding data.
    let (sender, receiver) = mpsc::channel(WINDOW + 1);
    let send_window = Arc::new(SendWindow {
        available: Semaphore::new(WINDOW),
        outstanding: AtomicUsize::new(0),
    });
    (
        Dispatch {
            incoming: sender,
            receive_window: Arc::new(Semaphore::new(WINDOW)),
            send_window: send_window.clone(),
            received_fin: false,
        },
        Relay {
            incoming: receiver,
            send_window,
        },
    )
}

impl Dispatch {
    pub(crate) fn deliver(&mut self, frame: Frame) -> Result<(), &'static str> {
        let incoming = match frame {
            Frame::Credit => {
                self.send_window
                    .outstanding
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                        count.checked_sub(1)
                    })
                    .map_err(|_| "credit without outstanding data")?;
                self.send_window.available.add_permits(1);
                return Ok(());
            }
            Frame::Data(data) if !self.received_fin => {
                let permit = self
                    .receive_window
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| "receive window exceeded")?;
                Incoming::Data(data, permit)
            }
            Frame::Fin if !self.received_fin => {
                self.received_fin = true;
                Incoming::Fin
            }
            _ => return Err("unexpected stream frame"),
        };
        self.incoming
            .try_send(incoming)
            .map_err(|_| "stream queue unavailable")
    }
}

impl Relay {
    pub(crate) async fn run(
        mut self,
        mut socket: RelaySocket,
        id: StreamId,
        outgoing: Outgoing,
    ) -> io::Result<()> {
        socket.tcp.set_nodelay(true)?;
        // Borrow each half so dropping the writer cannot send an implicit
        // TCP FIN before RelaySocket decides how the connection should close.
        let (mut read, mut write) = socket.tcp.split();
        let send = async {
            let mut buffer = vec![0; MAX_DATA];
            loop {
                let permit = self
                    .send_window
                    .available
                    .acquire()
                    .await
                    .expect("send window lives with relay");
                let len = read.read(&mut buffer).await?;
                if len == 0 {
                    return outgoing.relay(id, Frame::Fin).await;
                }
                permit.forget();
                self.send_window.outstanding.fetch_add(1, Ordering::Relaxed);
                outgoing
                    .relay(id, Frame::Data(Bytes::copy_from_slice(&buffer[..len])))
                    .await?;
            }
        };
        let receive = async {
            while let Some(frame) = self.incoming.recv().await {
                match frame {
                    Incoming::Data(data, permit) => {
                        write.write_all(&data).await?;
                        drop(permit);
                        outgoing.relay(id, Frame::Credit).await?;
                    }
                    Incoming::Fin => {
                        write.shutdown().await?;
                        socket.forwarded_fin = true;
                        return Ok(());
                    }
                }
            }
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stream queue closed",
            ))
        };
        tokio::try_join!(send, receive)?;
        Ok(())
    }
}
