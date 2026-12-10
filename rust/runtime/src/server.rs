mod config;
mod diagnostics;
pub(crate) mod shutdown;

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt, stream::FuturesUnordered};
use muyun_frp_protocol::{AUTHENTICATED, BAD_TOKEN, BAD_VERSION, HELLO};
use subtle::ConstantTimeEq;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::{WebSocketStream, accept_async_with_config};

use crate::{Context, DEADLINE, Error, Result, loopback, next_binary, session, token, ws_config};

async fn accept_authenticated(
    listener: &TcpListener,
    tls: &TlsAcceptor,
    token: &[u8],
    log_prefix: &str,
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
            Ok(Err(error)) => eprintln!("{log_prefix}Agent connection: {error}"),
            Err(_) => eprintln!("{log_prefix}Agent connection: handshake timed out"),
        }
    }
}

const USAGE: &str = "usage: muyun-frp-server <agent-listen> <tcp-listen> <cert-pem> <key-pem>
       muyun-frp-server --config <file.toml>
       muyun-frp-server status --socket <path> [tunnel]
       muyun-frp-server check --socket <path> <tunnel> [--http-path </path> [--http-host <host[:port]>]]";

pub async fn server(args: impl Iterator<Item = OsString>) -> Result<()> {
    launch(&args.collect::<Vec<_>>()).await
}

pub async fn server_command(args: impl Iterator<Item = OsString>) -> u8 {
    let args = args.collect::<Vec<_>>();
    if args
        .first()
        .is_some_and(|arg| arg == "status" || arg == "check")
    {
        return match diagnostics::query(&args).await {
            Ok(code) => code,
            Err(error) => {
                eprintln!("Server: {error}");
                2
            }
        };
    }
    match launch(&args).await {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("Server: {error}");
            1
        }
    }
}

async fn launch(args: &[OsString]) -> Result<()> {
    match args {
        [flag, path] if flag == "--config" => configured(Path::new(path)).await,
        [agent, tcp, cert, key]
            if !matches!(agent.to_str(), Some("--config" | "status" | "check")) =>
        {
            let agent = loopback(agent, "Agent listen address")?;
            let tcp = loopback(tcp, "TCP listen address")?;
            let token = token()?;
            let tls = load_tls(cert, key)?;
            let signal = shutdown::signal()?;
            let listeners = Listeners::bind(agent, tcp).await?;
            let (stop, stopping) = watch::channel(false);
            shutdown::run(
                signal,
                config::Config::DEFAULT_SHUTDOWN_GRACE,
                stop,
                listeners.run(&tls, token.as_encoded_bytes(), "", None, &stopping),
            )
            .await
        }
        _ => Err(USAGE.into()),
    }
}

fn load_tls(cert: impl AsRef<Path>, key: impl AsRef<Path>) -> Result<TlsAcceptor> {
    let certs = CertificateDer::pem_file_iter(cert)
        .context("open Server certificate chain")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("read Server certificate chain")?;
    let key = PrivateKeyDer::from_pem_file(key).context("read Server private key")?;
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("configure Server TLS")?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

async fn configured(path: &Path) -> Result<()> {
    let config = config::Config::read(path)?;
    let directory = path.parent().unwrap_or(Path::new("."));
    let grace = config.shutdown_grace();
    let tls = load_tls(directory.join(config.cert), directory.join(config.key))?;
    let signal = shutdown::signal()?;

    let mut name_counts = HashMap::new();
    for tunnel in &config.tunnels {
        *name_counts.entry(tunnel.name.as_str()).or_insert(0) += 1;
    }
    let mut statuses = BTreeMap::new();
    let mut ready: Vec<ReadyTunnel<'_>> = Vec::new();
    for tunnel in &config.tunnels {
        let result = if name_counts[tunnel.name.as_str()] == 1 {
            start_tunnel(tunnel, directory, &ready).await
        } else {
            Err("duplicate tunnel name".into())
        };
        match result {
            Ok(tunnel) => {
                statuses.insert(
                    tunnel.name,
                    diagnostics::Status::listening(
                        tunnel.listeners.agent_address,
                        tunnel.listeners.tcp_address,
                        &tunnel.listeners.tcp,
                    ),
                );
                ready.push(tunnel);
            }
            Err(error) => {
                eprintln!("Tunnel {}: startup failed: {error}", tunnel.name);
                statuses.insert(
                    tunnel.name.as_str(),
                    diagnostics::Status::failed(error.to_string()),
                );
            }
        }
    }
    if ready.is_empty() {
        return Err("no configured tunnel started".into());
    }

    let endpoint = config
        .diagnostics_socket
        .map(|path| diagnostics::Endpoint::bind(&directory.join(path)))
        .transpose()?;
    let tls = &tls;
    let statuses = &statuses;
    let (stop, stopping) = watch::channel(false);
    let stopping = &stopping;
    let mut active: FuturesUnordered<_> = ready
        .into_iter()
        .map(|tunnel| async move {
            let prefix = format!("Tunnel {}: ", tunnel.name);
            let status = &statuses[tunnel.name];
            let result = tunnel
                .listeners
                .run(tls, &tunnel.token, &prefix, Some(status), stopping)
                .await;
            status.stopped();
            if let Err(error) = &result
                && !*stopping.borrow()
            {
                eprintln!("{prefix}listener stopped: {error}");
            }
            result
        })
        .collect();
    let forwarding = async {
        let mut interrupted = false;
        while let Some(result) = active.next().await {
            interrupted |= *stopping.borrow() && result.is_err();
        }
        if !*stopping.borrow() {
            Err("all configured tunnel listeners stopped".into())
        } else if interrupted {
            Err("one or more tunnel sessions ended during shutdown".into())
        } else {
            Ok(())
        }
    };
    let serving = async {
        match endpoint {
            Some(endpoint) => {
                tokio::pin!(forwarding);
                let diagnostics = async {
                    tokio::select! {
                        biased;
                        () = shutdown::requested(stopping) => {}
                        result = endpoint.serve(statuses) => {
                            if let Err(error) = result {
                                eprintln!("Server diagnostics stopped: {error}");
                            }
                        }
                    }
                };
                tokio::select! {
                    biased;
                    () = diagnostics => forwarding.await,
                    result = &mut forwarding => result,
                }
            }
            None => forwarding.await,
        }
    };
    shutdown::run(signal, grace, stop, serving).await
}

struct ReadyTunnel<'a> {
    name: &'a str,
    token: Vec<u8>,
    listeners: Listeners,
}

async fn start_tunnel<'a>(
    tunnel: &'a config::Tunnel,
    directory: &Path,
    ready: &[ReadyTunnel<'_>],
) -> Result<ReadyTunnel<'a>> {
    let (agent, tcp) = tunnel.listeners()?;
    if agent == tcp && agent.port() != 0 {
        return Err(format!("Agent and TCP listeners both request {agent}").into());
    }
    for (role, address) in [("Agent", agent), ("TCP", tcp)] {
        if let Some(owner) = ready.iter().find(|owner| owner.listeners.contains(address)) {
            return Err(format!(
                "{role} listener {address} conflicts with tunnel {}",
                owner.name
            )
            .into());
        }
    }
    let token = tunnel.read_token(directory)?;
    if let Some(owner) = ready
        .iter()
        .find(|owner| bool::from(owner.token.ct_eq(&token)))
    {
        return Err(format!("credential matches tunnel {}", owner.name).into());
    }
    let listeners = Listeners::bind(agent, tcp).await?;
    Ok(ReadyTunnel {
        name: &tunnel.name,
        token,
        listeners,
    })
}

struct Listeners {
    agent: TcpListener,
    tcp: Arc<TcpListener>,
    agent_address: SocketAddr,
    tcp_address: SocketAddr,
}

impl Listeners {
    async fn bind(agent: SocketAddr, tcp: SocketAddr) -> Result<Self> {
        let agent_listener = TcpListener::bind(agent)
            .await
            .context(&format!("bind Agent listener {agent}"))?;
        let tcp_listener = TcpListener::bind(tcp)
            .await
            .context(&format!("bind TCP listener {tcp}"))?;
        Ok(Self {
            agent_address: agent_listener.local_addr()?,
            tcp_address: tcp_listener.local_addr()?,
            agent: agent_listener,
            tcp: Arc::new(tcp_listener),
        })
    }

    fn contains(&self, address: SocketAddr) -> bool {
        address == self.agent_address || address == self.tcp_address
    }

    async fn run(
        self,
        tls: &TlsAcceptor,
        token: &[u8],
        log_prefix: &str,
        status: Option<&diagnostics::Status>,
        stopping: &watch::Receiver<bool>,
    ) -> Result<()> {
        let Self {
            agent,
            tcp,
            agent_address,
            tcp_address,
        } = self;
        eprintln!("{log_prefix}Agent listener: {agent_address}");
        eprintln!("{log_prefix}TCP listener: {tcp_address}");

        let mut tcp = Some(tcp);
        let stopping_requested = shutdown::requested(stopping);
        tokio::pin!(stopping_requested);
        loop {
            let ws = tokio::select! {
                biased;
                () = &mut stopping_requested => return Ok(()),
                result = accept_authenticated(&agent, tls, token, log_prefix) => result?,
                result = reject_connections(tcp.as_deref().unwrap()) => return result.context("accept TCP without Agent"),
            };
            if let Some(status) = status {
                status.connected();
            }
            eprintln!("{log_prefix}Agent authenticated");
            let result = {
                let session =
                    session::run(ws, session::Side::Server(&mut tcp, stopping, log_prefix));
                tokio::pin!(session);
                tokio::select! {
                    biased;
                    () = &mut stopping_requested => {
                        drop(agent);
                        let result = session.await;
                        if let Err(error) = &result {
                            eprintln!("{log_prefix}Agent session ended during shutdown: {error}");
                        }
                        return result;
                    }
                    result = &mut session => result,
                    result = reject_connections(&agent) => return result.context("accept second Agent"),
                }
            };
            if let Some(status) = status {
                status.disconnected();
            }
            if let Err(error) = result {
                eprintln!("{log_prefix}Agent session ended: {error}");
            }
        }
    }
}

async fn reject_connections(listener: &TcpListener) -> std::io::Result<()> {
    loop {
        drop(listener.accept().await?);
    }
}
