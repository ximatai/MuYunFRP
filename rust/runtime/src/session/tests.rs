use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use futures_util::task::AtomicWaker;
use rcgen::CertifiedKey;
use tokio::io::{AsyncReadExt, DuplexStream, ReadBuf};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_rustls::rustls::pki_types::{PrivatePkcs8KeyDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector, client, server};
use tokio_tungstenite::{accept_async_with_config, client_async_with_config};

use super::*;
use crate::ws_config;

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
    let CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_owned()])?;
    let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der());
    let mut roots = RootCertStore::empty();
    roots.add(cert.der().clone())?;
    let connector = TlsConnector::from(Arc::new(
        ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ));
    let acceptor = TlsAcceptor::from(Arc::new(
        ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], key.into())?,
    ));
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
