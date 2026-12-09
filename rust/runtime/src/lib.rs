//! Loopback-only Server and Agent entry points for the experimental tunnel.

mod flow;
mod session;

use std::ffi::{OsStr, OsString};
use std::fmt::Display;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures_util::{SinkExt, Stream, StreamExt};
use muyun_frp_protocol::{AUTHENTICATED, BAD_TOKEN, BAD_VERSION, HELLO, MAX_MESSAGE, MAX_TOKEN};
use subtle::ConstantTimeEq;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject};
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use tokio_tungstenite::{WebSocketStream, accept_async_with_config, client_async_with_config};

use session::{Outgoing, Side};

type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;
const DEADLINE: Duration = Duration::from_secs(10);

trait Context<T> {
    fn context(self, stage: &str) -> Result<T>;
}

impl<T, E: Display> Context<T> for std::result::Result<T, E> {
    fn context(self, stage: &str) -> Result<T> {
        self.map_err(|error| format!("{stage}: {error}").into())
    }
}

fn loopback(value: &OsStr, role: &str) -> Result<SocketAddr> {
    let address: SocketAddr = value
        .to_str()
        .ok_or("address must be valid UTF-8")?
        .parse()
        .context(role)?;
    if !address.ip().is_loopback() {
        return Err(format!("{role} must be an explicit loopback address").into());
    }
    Ok(address)
}

fn destination(value: &OsStr, role: &str) -> Result<SocketAddr> {
    let address = loopback(value, role)?;
    if address.port() == 0 {
        return Err(format!("{role} requires a nonzero port").into());
    }
    Ok(address)
}

fn token() -> Result<OsString> {
    let token = std::env::var_os("MUYUN_FRP_TOKEN").ok_or("set MUYUN_FRP_TOKEN")?;
    if !(1..=MAX_TOKEN).contains(&token.as_encoded_bytes().len()) {
        return Err(format!("MUYUN_FRP_TOKEN must be 1 to {MAX_TOKEN} bytes").into());
    }
    Ok(token)
}

fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(MAX_MESSAGE)
        .write_buffer_size(0)
        .max_write_buffer_size(2 * MAX_MESSAGE)
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE))
}

async fn next_binary<S>(ws: &mut S) -> Result<Bytes>
where
    S: Stream<Item = tokio_tungstenite::tungstenite::Result<Message>> + Unpin,
{
    while let Some(message) = ws.next().await {
        match message? {
            Message::Binary(data) => return Ok(data),
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(_) => break,
            _ => return Err("expected a binary WebSocket message".into()),
        }
    }
    Err("WebSocket closed".into())
}

async fn accept_authenticated(
    listener: &TcpListener,
    tls: &TlsAcceptor,
    token: &[u8],
) -> Result<WebSocketStream<tokio_rustls::server::TlsStream<TcpStream>>> {
    loop {
        let (tcp, _) = listener.accept().await.context("accept Agent TCP")?;
        let handshake = async {
            tcp.set_nodelay(true).context("configure Agent TCP")?;
            let connection = tls.accept(tcp).await.context("TLS handshake")?;
            let mut ws = accept_async_with_config(connection, Some(ws_config()))
                .await
                .context("WebSocket handshake")?;
            let hello = next_binary(&mut ws).await.context("Agent authentication")?;
            let response = match hello.strip_prefix(HELLO) {
                None => BAD_VERSION,
                Some(candidate) if !bool::from(candidate.ct_eq(token)) => BAD_TOKEN,
                Some(_) => AUTHENTICATED,
            };
            ws.send(Message::Binary(Bytes::from_static(response)))
                .await
                .context("Agent authentication response")?;
            match response {
                AUTHENTICATED => Ok::<_, Error>(ws),
                BAD_VERSION => Err("unsupported experimental protocol version".into()),
                _ => Err("Agent authentication rejected".into()),
            }
        };
        match timeout(DEADLINE, handshake).await {
            Ok(Ok(ws)) => return Ok(ws),
            Ok(Err(error)) => eprintln!("Agent connection: {error}"),
            Err(_) => eprintln!("Agent connection: handshake timed out"),
        }
    }
}

pub async fn server(args: impl Iterator<Item = OsString>) -> Result<()> {
    let [agent_listen, tcp_listen, cert, key]: [_; 4] = args
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "usage: muyun-frp-server <agent-listen> <tcp-listen> <cert-pem> <key-pem>")?;
    let agent_listen = loopback(&agent_listen, "Agent listen address")?;
    let tcp_listen = loopback(&tcp_listen, "TCP listen address")?;
    let token = token()?;
    let certs = CertificateDer::pem_file_iter(cert)
        .context("open Server certificate chain")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("read Server certificate chain")?;
    let key = PrivateKeyDer::from_pem_file(key).context("read Server private key")?;
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("configure Server TLS")?;
    let tls = TlsAcceptor::from(Arc::new(config));
    let agent = TcpListener::bind(agent_listen)
        .await
        .context("bind Agent listener")?;
    let tcp = TcpListener::bind(tcp_listen)
        .await
        .context("bind TCP listener")?;
    eprintln!("Agent listener: {}", agent.local_addr()?);
    eprintln!("TCP listener: {}", tcp.local_addr()?);

    loop {
        let ws = tokio::select! {
            result = accept_authenticated(&agent, &tls, token.as_encoded_bytes()) => result?,
            result = reject_connections(&tcp) => return result.context("accept TCP without Agent"),
        };
        eprintln!("Agent authenticated");
        let result = tokio::select! {
            result = session::run(ws, Side::Server(&tcp)) => result,
            result = reject_connections(&agent) => return result.context("accept second Agent"),
        };
        if let Err(error) = result {
            eprintln!("Agent session ended: {error}");
        }
    }
}

async fn reject_connections(listener: &TcpListener) -> std::io::Result<()> {
    loop {
        drop(listener.accept().await?);
    }
}

pub async fn agent(args: impl Iterator<Item = OsString>) -> Result<()> {
    let [server_address, tls_name, target, ca]: [_; 4] = args
        .collect::<Vec<_>>()
        .try_into()
        .map_err(|_| "usage: muyun-frp-agent <server-address> <tls-name> <tcp-target> <ca-pem>")?;
    let server_address = destination(&server_address, "Server address")?;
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
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();

    let handshake = async {
        let tcp = TcpStream::connect(server_address)
            .await
            .context("connect Server TCP")?;
        tcp.set_nodelay(true).context("configure Server TCP")?;
        let tls = TlsConnector::from(Arc::new(config))
            .connect(tls_name, tcp)
            .await
            .context("verify Server TLS")?;
        let (mut ws, _) =
            client_async_with_config(format!("wss://{server_address}/"), tls, Some(ws_config()))
                .await
                .context("WebSocket handshake")?;
        let mut hello = BytesMut::with_capacity(HELLO.len() + token.as_encoded_bytes().len());
        hello.extend_from_slice(HELLO);
        hello.extend_from_slice(token.as_encoded_bytes());
        ws.send(Message::Binary(hello.freeze()))
            .await
            .context("send Agent hello")?;
        match next_binary(&mut ws)
            .await
            .context("Agent authentication")?
            .as_ref()
        {
            AUTHENTICATED => Ok::<_, Error>(ws),
            BAD_VERSION => Err("unsupported experimental protocol version".into()),
            BAD_TOKEN => Err("Agent authentication rejected".into()),
            _ => Err("unexpected Agent authentication response".into()),
        }
    };
    let ws = timeout(DEADLINE, handshake)
        .await
        .context("Server handshake deadline")??;
    eprintln!("Agent authenticated");
    session::run(ws, Side::Agent(target))
        .await
        .context("Server session ended")
}
