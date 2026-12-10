use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::BytesMut;
use futures_util::SinkExt;
use muyun_frp_protocol::{AUTHENTICATED, BAD_TOKEN, BAD_VERSION, HELLO};
use tokio::net::{TcpStream, lookup_host};
use tokio::time::{Instant, sleep, timeout};
use tokio_rustls::rustls::pki_types::{CertificateDer, DnsName, ServerName, pem::PemObject};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::{TlsConnector, client};
use tokio_tungstenite::tungstenite::{
    Error as WebSocketError, Message, error::ProtocolError, http::StatusCode,
};
use tokio_tungstenite::{WebSocketStream, client_async_with_config};

use crate::{
    Context, DEADLINE, Error, Result, destination, next_binary, session, socket_address, token,
    ws_config,
};

const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(4);
const BACKOFF_RESET_AFTER: Duration = Duration::from_secs(10);
const USAGE: &str = "usage: muyun-frp-agent [--reconnect] [--allow-non-loopback-target] <server-address> <tls-name> <tcp-target> <ca-pem>\n       muyun-frp-agent [--reconnect] [--allow-non-loopback-target] --wss <domain[:port]> <tcp-target> <ca-pem>";

enum ServerEndpoint {
    Loopback(SocketAddr, ServerName<'static>),
    Wss(DnsName<'static>, u16),
}

impl ServerEndpoint {
    fn wss(authority: &str) -> Result<Self> {
        let (domain, port) = match authority.split_once(':') {
            Some((domain, port)) => (
                domain,
                port.parse::<u16>()
                    .ok()
                    .filter(|&port| port != 0)
                    .ok_or("WSS port must be between 1 and 65535")?,
            ),
            None => (authority, 443),
        };
        let ServerName::DnsName(domain) =
            ServerName::try_from(domain.to_owned()).context("WSS DNS name")?
        else {
            return Err("WSS endpoint requires a DNS name".into());
        };
        Ok(Self::Wss(domain, port))
    }

    fn handshake_identity(&self) -> (String, ServerName<'static>) {
        match self {
            Self::Loopback(address, name) => (format!("wss://{address}/"), name.clone()),
            Self::Wss(domain, 443) => (
                format!("wss://{}/", domain.as_ref()),
                ServerName::DnsName(domain.clone()),
            ),
            Self::Wss(domain, port) => (
                format!("wss://{}:{port}/", domain.as_ref()),
                ServerName::DnsName(domain.clone()),
            ),
        }
    }

    async fn open_tcp(&self) -> std::result::Result<TcpStream, ConnectionFailure> {
        let result = match self {
            Self::Loopback(address, _) => TcpStream::connect(address).await,
            Self::Wss(domain, port) => {
                // Resolve for every attempt, including reconnects. Host and SNI
                // continue to come from the configured domain.
                let addresses: Vec<_> = lookup_host((domain.as_ref(), *port))
                    .await
                    .context("resolve WSS DNS name")
                    .map_err(ConnectionFailure::Temporary)?
                    .collect();
                if addresses.is_empty() {
                    return Err(ConnectionFailure::Temporary(
                        "WSS DNS name resolved to no addresses".into(),
                    ));
                }
                TcpStream::connect(addresses.as_slice()).await
            }
        };
        result.map_err(|error| ConnectionFailure::transport("connect Server TCP", error))
    }
}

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
        ) || matches!(
            error.downcast_ref::<WebSocketError>(),
            Some(WebSocketError::Http(response))
                if matches!(
                    response.status(),
                    StatusCode::BAD_GATEWAY
                        | StatusCode::SERVICE_UNAVAILABLE
                        | StatusCode::GATEWAY_TIMEOUT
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
    server: &ServerEndpoint,
    tls: &TlsConnector,
    token: &[u8],
) -> std::result::Result<WebSocketStream<client::TlsStream<TcpStream>>, ConnectionFailure> {
    use ConnectionFailure::{Permanent, Temporary};
    let handshake = async {
        let tcp = server.open_tcp().await?;
        tcp.set_nodelay(true)
            .context("configure Server TCP")
            .map_err(Permanent)?;
        let (uri, name) = server.handshake_identity();
        let tls = tls
            .connect(name, tcp)
            .await
            .map_err(|error| ConnectionFailure::transport("verify Server TLS", error))?;
        let (mut ws, _) = client_async_with_config(uri, tls, Some(ws_config()))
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

fn target_address(value: &OsStr, allow_non_loopback: bool) -> Result<SocketAddr> {
    if !allow_non_loopback {
        return destination(value, "TCP target");
    }

    let address = socket_address(value, "TCP target")?;
    let ip = address.ip().to_canonical();
    if ip.is_unspecified() || ip.is_multicast() || matches!(ip, IpAddr::V4(ip) if ip.is_broadcast())
    {
        return Err("TCP target must be a unicast address".into());
    }
    if address.port() == 0 {
        return Err("TCP target requires a nonzero port".into());
    }
    Ok(address)
}

pub async fn agent(args: impl Iterator<Item = OsString>) -> Result<()> {
    let mut args = args.peekable();
    let mut reconnect = false;
    let mut allow_non_loopback = false;
    while let Some(arg) =
        args.next_if(|arg| arg == "--reconnect" || arg == "--allow-non-loopback-target")
    {
        match arg.to_str() {
            Some("--reconnect") if !reconnect => reconnect = true,
            Some("--allow-non-loopback-target") if !allow_non_loopback => allow_non_loopback = true,
            _ => return Err(USAGE.into()),
        }
    }
    let [server, name, target, ca]: [_; 4] =
        args.collect::<Vec<_>>().try_into().map_err(|_| USAGE)?;
    let server = if server == "--wss" {
        ServerEndpoint::wss(name.to_str().ok_or("WSS endpoint must be valid UTF-8")?)?
    } else {
        ServerEndpoint::Loopback(
            destination(&server, "Server address")?,
            ServerName::try_from(name.into_string().map_err(|_| "invalid TLS name")?)
                .context("TLS name")?,
        )
    };
    let target = target_address(&target, allow_non_loopback)?;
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
        let error = match connect(&server, &tls, token.as_encoded_bytes()).await {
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

    #[test]
    fn remote_tcp_targets_require_opt_in_and_unicast() {
        for target in ["192.168.6.203:22", "[fd12::4]:22"] {
            assert!(target_address(OsStr::new(target), false).is_err());
            assert_eq!(
                target_address(OsStr::new(target), true).unwrap(),
                target.parse::<SocketAddr>().unwrap(),
            );
        }
        assert!(target_address(OsStr::new("127.0.0.1:22"), false).is_ok());
        for target in [
            "192.168.6.203:0",
            "0.0.0.0:22",
            "[::]:22",
            "224.0.0.1:22",
            "[ff02::1]:22",
            "255.255.255.255:22",
            "[::ffff:0.0.0.0]:22",
        ] {
            assert!(
                target_address(OsStr::new(target), true).is_err(),
                "{target}"
            );
        }
    }

    #[test]
    fn public_endpoint_uses_dns_identity_and_https_port() -> Result<()> {
        for (authority, expected_port, expected_uri) in [
            ("agent.example.test", 443, "wss://agent.example.test/"),
            (
                "agent.example.test:9443",
                9443,
                "wss://agent.example.test:9443/",
            ),
        ] {
            let endpoint = ServerEndpoint::wss(authority)?;
            let ServerEndpoint::Wss(_, port) = &endpoint else {
                panic!("expected WSS endpoint");
            };
            assert_eq!(*port, expected_port);
            assert_eq!(
                endpoint.handshake_identity(),
                (
                    expected_uri.to_owned(),
                    ServerName::try_from("agent.example.test")?
                )
            );
        }
        for invalid in [
            "agent.example.test:0",
            "agent.example.test:65536",
            "agent.example.test/path",
            "ws://agent.example.test",
            "127.0.0.1:443",
            "[::1]:443",
        ] {
            assert!(ServerEndpoint::wss(invalid).is_err(), "{invalid}");
        }
        Ok(())
    }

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
        let endpoint =
            ServerEndpoint::Loopback(listener.local_addr()?, ServerName::try_from("localhost")?);
        let agent = connect(&endpoint, &connector, b"fixture");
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
