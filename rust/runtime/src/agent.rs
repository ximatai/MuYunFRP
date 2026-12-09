use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use futures_util::SinkExt;
use muyun_frp_protocol::{AUTHENTICATED, BAD_TOKEN, BAD_VERSION, HELLO};
use tokio::net::TcpStream;
use tokio::time::{Instant, sleep, timeout};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::{TlsConnector, client};
use tokio_tungstenite::tungstenite::{Error as WebSocketError, Message, error::ProtocolError};
use tokio_tungstenite::{WebSocketStream, client_async_with_config};

use crate::{
    Context, DEADLINE, Error, Result, destination, next_binary, session, token, ws_config,
};

const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(4);
const BACKOFF_RESET_AFTER: Duration = Duration::from_secs(10);

enum ConnectionFailure {
    Temporary(Error),
    Permanent(Error),
}

impl ConnectionFailure {
    fn transport(stage: &str, error: impl Into<Error>) -> Self {
        let error = error.into();
        let io_error = match error.downcast_ref::<WebSocketError>() {
            Some(WebSocketError::Io(error)) => Some(error),
            _ => error.downcast_ref::<io::Error>(),
        };
        let interrupted = matches!(
            error.downcast_ref::<WebSocketError>(),
            Some(
                WebSocketError::ConnectionClosed
                    | WebSocketError::Protocol(
                        ProtocolError::HandshakeIncomplete
                            | ProtocolError::ResetWithoutClosingHandshake
                    )
            )
        ) || io_error.is_some_and(|error| {
            matches!(
                error.kind(),
                ErrorKind::ConnectionRefused
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::NotConnected
                    | ErrorKind::BrokenPipe
                    | ErrorKind::UnexpectedEof
                    | ErrorKind::TimedOut
                    | ErrorKind::Interrupted
                    | ErrorKind::NetworkUnreachable
                    | ErrorKind::HostUnreachable
            )
        });
        let error = format!("{stage}: {error}").into();
        if interrupted {
            Self::Temporary(error)
        } else {
            // This includes rustls InvalidData from certificate verification.
            Self::Permanent(error)
        }
    }
}

async fn connect(
    server: SocketAddr,
    name: ServerName<'static>,
    tls: &TlsConnector,
    token: &[u8],
) -> std::result::Result<WebSocketStream<client::TlsStream<TcpStream>>, ConnectionFailure> {
    use ConnectionFailure::{Permanent, Temporary};
    let handshake = async {
        let tcp = TcpStream::connect(server)
            .await
            .map_err(|error| ConnectionFailure::transport("connect Server TCP", error))?;
        tcp.set_nodelay(true)
            .context("configure Server TCP")
            .map_err(Permanent)?;
        let tls = tls
            .connect(name, tcp)
            .await
            .map_err(|error| ConnectionFailure::transport("verify Server TLS", error))?;
        let (mut ws, _) =
            client_async_with_config(format!("wss://{server}/"), tls, Some(ws_config()))
                .await
                .map_err(|error| ConnectionFailure::transport("WebSocket handshake", error))?;
        let mut hello = BytesMut::with_capacity(HELLO.len() + token.len());
        hello.extend_from_slice(HELLO);
        hello.extend_from_slice(token);
        ws.send(Message::Binary(hello.freeze()))
            .await
            .map_err(|error| ConnectionFailure::transport("send Agent hello", error))?;
        match next_binary(&mut ws)
            .await
            .map_err(|error| ConnectionFailure::transport("Agent authentication", error))?
            .as_ref()
        {
            AUTHENTICATED => Ok(ws),
            BAD_VERSION => Err(Permanent(
                "unsupported experimental protocol version".into(),
            )),
            BAD_TOKEN => Err(Permanent("Agent authentication rejected".into())),
            _ => Err(Permanent("unexpected Agent authentication response".into())),
        }
    };
    timeout(DEADLINE, handshake)
        .await
        .context("Server handshake deadline")
        .map_err(Temporary)?
}

pub async fn agent(args: impl Iterator<Item = OsString>) -> Result<()> {
    let mut args = args.peekable();
    let reconnect = args.next_if(|arg| arg == "--reconnect").is_some();
    let [server, tls_name, target, ca]: [_; 4] = args.collect::<Vec<_>>().try_into().map_err(|_| {
        "usage: muyun-frp-agent [--reconnect] <server-address> <tls-name> <tcp-target> <ca-pem>"
    })?;
    let server = destination(&server, "Server address")?;
    let target = destination(&target, "TCP target")?;
    let tls_name = ServerName::try_from(tls_name.into_string().map_err(|_| "invalid TLS name")?)
        .context("TLS name")?;
    let token = token()?;
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(ca).context("open Agent CA file")? {
        roots
            .add(cert.context("read Agent CA file")?)
            .context("add Agent CA")?;
    }
    if roots.is_empty() {
        return Err("Agent CA file contains no certificates".into());
    }
    let tls = TlsConnector::from(Arc::new(
        ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ));

    let mut delay = INITIAL_BACKOFF;
    loop {
        let error = match connect(server, tls_name.clone(), &tls, token.as_encoded_bytes()).await {
            Ok(ws) => {
                eprintln!("Agent authenticated");
                let started = Instant::now();
                let result = session::run(ws, session::Side::Agent(target))
                    .await
                    .context("Server session ended");
                if !reconnect {
                    return result;
                }
                if started.elapsed() >= BACKOFF_RESET_AFTER {
                    delay = INITIAL_BACKOFF;
                }
                result
                    .err()
                    .unwrap_or_else(|| "Server session ended".into())
            }
            Err(ConnectionFailure::Temporary(error)) if reconnect => error,
            Err(ConnectionFailure::Permanent(error) | ConnectionFailure::Temporary(error)) => {
                return Err(error);
            }
        };
        // The handshake and session own all their work. They have already
        // dropped it before this delay or the next connection attempt starts.
        eprintln!("Agent reconnect in {} ms: {error}", delay.as_millis());
        sleep(delay).await;
        delay = (delay * 2).min(MAX_BACKOFF);
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async_with_config;

    use super::*;
    use crate::test_support::tls_pair;

    #[tokio::test]
    async fn explicit_version_rejection_is_permanent() -> Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let (connector, acceptor) = tls_pair()?;
        let server = async {
            let tls = acceptor.accept(listener.accept().await?.0).await?;
            let mut ws = accept_async_with_config(tls, Some(ws_config())).await?;
            let hello = next_binary(&mut ws).await?;
            assert_eq!(hello.strip_prefix(HELLO), Some(b"fixture".as_slice()));
            ws.send(Message::binary(BAD_VERSION)).await?;
            Ok::<_, Error>(())
        };
        let agent = connect(
            listener.local_addr()?,
            ServerName::try_from("localhost")?,
            &connector,
            b"fixture",
        );
        let (server, result) = timeout(DEADLINE, async { tokio::join!(server, agent) }).await?;
        server?;
        let Err(ConnectionFailure::Permanent(error)) = result else {
            panic!("version rejection must stop reconnects");
        };
        assert_eq!(
            error.to_string(),
            "unsupported experimental protocol version"
        );
        Ok(())
    }
}
