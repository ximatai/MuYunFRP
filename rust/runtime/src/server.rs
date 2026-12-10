mod config;
mod diagnostics;
pub(crate) mod shutdown;

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt, stream::FuturesUnordered};
use muyun_frp_protocol::{AUTHENTICATED, BAD_TOKEN, BAD_VERSION, HELLO};
use subtle::ConstantTimeEq;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::{WebSocketStream, accept_async_with_config};

use self::shutdown::Drain;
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
       muyun-frp-server check --socket <path> <tunnel> [--http-path </path> [--http-host <host[:port]>]]
       muyun-frp-server <preflight|add|stop|restart|rotate> --socket <path> <tunnel>";

pub async fn server(args: impl Iterator<Item = OsString>) -> Result<()> {
    launch(&args.collect::<Vec<_>>()).await
}

pub async fn server_command(args: impl Iterator<Item = OsString>) -> u8 {
    let args = args.collect::<Vec<_>>();
    if args.first().is_some_and(|arg| {
        matches!(
            arg.to_str(),
            Some("status" | "check" | "preflight" | "add" | "stop" | "restart" | "rotate")
        )
    }) {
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
            if !matches!(
                agent.to_str(),
                Some(
                    "--config"
                        | "status"
                        | "check"
                        | "preflight"
                        | "add"
                        | "stop"
                        | "restart"
                        | "rotate"
                )
            ) =>
        {
            let agent = loopback(agent, "Agent listen address")?;
            let tcp = loopback(tcp, "TCP listen address")?;
            let token = token()?;
            let tls = load_tls(cert, key)?;
            let signal = shutdown::signal()?;
            let listeners = Listeners::bind(agent, tcp).await?;
            let (stop, stopping) = watch::channel(Drain::Accepting);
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
    let statuses = Mutex::new(BTreeMap::new());
    let mut reserved = BTreeMap::new();
    let (stop, stopping) = watch::channel(Drain::Accepting);
    let stopping = &stopping;
    let tls = &tls;
    let mut active = FuturesUnordered::new();
    for tunnel in &config.tunnels {
        let result = if name_counts[tunnel.name.as_str()] == 1 {
            match Candidate::from_config(tunnel, directory) {
                Ok(candidate) => candidate
                    .bind(&reserved)
                    .await
                    .map(|listeners| (candidate, listeners)),
                Err(error) => Err(error),
            }
        } else {
            Err("duplicate tunnel name".into())
        };
        match result {
            Ok((candidate, listeners)) => {
                let tunnel = register(candidate, listeners, &mut reserved, &statuses);
                active.push(run_tunnel(tunnel, tls, stopping, grace));
            }
            Err(error) => {
                eprintln!("Tunnel {}: startup failed: {error}", tunnel.name);
                statuses.lock().unwrap().insert(
                    tunnel.name.clone(),
                    Arc::new(diagnostics::Status::failed(error.to_string())),
                );
            }
        }
    }
    if active.is_empty() {
        return Err("no configured tunnel started".into());
    }

    let endpoint = config
        .diagnostics_socket
        .map(|path| diagnostics::Endpoint::bind(&directory.join(path)))
        .transpose()?;
    let (requests, mut pending_requests) = mpsc::channel::<ManagementRequest>(1);
    let statuses = &statuses;
    let forwarding = async {
        let mut interrupted = false;
        let mut management_open = true;
        let shutdown = shutdown::requested(stopping);
        tokio::pin!(shutdown);
        loop {
            if active.is_empty()
                && (stopping.borrow().requested()
                    || !management_open
                    || !reserved
                        .values()
                        .any(|tunnel| matches!(tunnel.state, RunningState::Stopped)))
            {
                break;
            }
            tokio::select! {
                biased;
                _ = &mut shutdown, if active.is_empty() => break,
                Some(exit) = active.next(), if !active.is_empty() => {
                    let entry = reserved.get_mut(&exit.name).unwrap();
                    let state = std::mem::replace(&mut entry.state, RunningState::Failed);
                    if stopping.borrow().requested() {
                        interrupted |= exit.result.is_err();
                    } else if let RunningState::Draining(action) = state {
                        entry.state = RunningState::Stopped;
                        let next = match action {
                            Lifecycle::Stop => None,
                            Lifecycle::Restart => entry.restart(&exit.name, statuses).await.ok(),
                            Lifecycle::Rotate(token) => {
                                let listeners = exit.listeners.expect("rotation retains listeners");
                                entry.token = token;
                                Some(entry.activate(&exit.name, listeners, statuses))
                            }
                        };
                        if let Some(tunnel) = next {
                            active.push(run_tunnel(tunnel, tls, stopping, grace));
                        }
                    }
                }
                request = pending_requests.recv(), if management_open && !stopping.borrow().requested() => {
                    let Some(ManagementRequest { command, reply }) = request else {
                        management_open = false;
                        continue;
                    };
                    if reply.is_closed() {
                        continue;
                    }
                    match command.apply(&mut reserved, statuses, &reply, stopping).await {
                        Ok((report, tunnel)) => {
                            if let Some(tunnel) = tunnel {
                                active.push(run_tunnel(tunnel, tls, stopping, grace));
                            }
                            let _ = reply.send(Ok(report));
                        }
                        Err(error) => {
                            let _ = reply.send(Err(error));
                        }
                    }
                }
            }
        }
        if !stopping.borrow().requested() {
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
                        _ = shutdown::requested(stopping) => {}
                        result = endpoint.serve(statuses, path, requests) => {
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

struct ReadyTunnel {
    name: String,
    token: Arc<[u8]>,
    listeners: Listeners,
    status: Arc<diagnostics::Status>,
    stop_request: oneshot::Receiver<Drain>,
}

struct TunnelExit {
    name: String,
    listeners: Option<Listeners>,
    result: Result<()>,
}

async fn run_tunnel(
    tunnel: ReadyTunnel,
    tls: &TlsAcceptor,
    stopping: &watch::Receiver<Drain>,
    grace: Duration,
) -> TunnelExit {
    let prefix = format!("Tunnel {}: ", tunnel.name);
    let (stop, draining) = watch::channel(Drain::Accepting);
    let listeners = tunnel.listeners;
    let serve = listeners
        .clone()
        .run(tls, &tunnel.token, &prefix, Some(&tunnel.status), &draining);
    tokio::pin!(serve);
    let (result, listeners) = tokio::select! {
        biased;
        _ = shutdown::requested(stopping) => {
            drop(listeners);
            stop.send_replace(Drain::Stop);
            (serve.await, None)
        }
        Ok(mode) = tunnel.stop_request => {
            // Rotation keeps the bound sockets across the drain, allowing
            // cutover without a new bind or a window for another process.
            let retained = (mode == Drain::Rotate).then_some(listeners);
            stop.send_replace(mode);
            let drain = async {
                if let Some(listeners) = &retained {
                    tokio::select! {
                        biased;
                        result = &mut serve => return result,
                        _ = reject_connections(&listeners.agent) => {},
                        _ = reject_connections(&listeners.tcp) => {},
                    }
                }
                (&mut serve).await
            };
            tokio::select! {
                biased;
                // Process shutdown takes ownership of the deadline and
                // releases any sockets retained for rotation.
                _ = shutdown::requested(stopping) => {
                    drop(retained);
                    (serve.await, None)
                }
                result = timeout(grace, drain) => {
                    let result = match result {
                        Ok(result) => result,
                        Err(_) => {
                            eprintln!("{prefix}drain deadline reached; closing remaining connections");
                            Ok(())
                        }
                    };
                    (result, retained)
                }
            }
        }
        result = &mut serve => (result, None),
    };
    tunnel.status.stopped();
    if let Err(error) = &result
        && !stopping.borrow().requested()
    {
        eprintln!("{prefix}listener stopped: {error}");
    }
    TunnelExit {
        name: tunnel.name,
        listeners,
        result,
    }
}

struct Reservation {
    addresses: [SocketAddr; 2],
    token: Arc<[u8]>,
    state: RunningState,
    token_file: Option<PathBuf>,
}

enum Lifecycle {
    Stop,
    Restart,
    Rotate(Arc<[u8]>),
}

enum RunningState {
    Running(oneshot::Sender<Drain>),
    Draining(Lifecycle),
    Stopped,
    Failed,
}

type Reservations = BTreeMap<String, Reservation>;

struct Candidate {
    name: String,
    agent: SocketAddr,
    tcp: SocketAddr,
    token: Arc<[u8]>,
    token_file: Option<PathBuf>,
}

struct ManagementRequest {
    command: ManagementCommand,
    reply: oneshot::Sender<Result<String>>,
}

enum ManagementCommand {
    Admission {
        candidate: Candidate,
        add: bool,
    },
    Lifecycle {
        name: String,
        action: Lifecycle,
    },
    Rotate {
        name: String,
        status: Arc<diagnostics::Status>,
        token: Arc<[u8]>,
    },
}

impl ManagementCommand {
    async fn apply(
        self,
        reserved: &mut Reservations,
        statuses: &diagnostics::Statuses,
        reply: &oneshot::Sender<Result<String>>,
        stopping: &watch::Receiver<Drain>,
    ) -> Result<(String, Option<ReadyTunnel>)> {
        match self {
            Self::Admission { candidate, add } => {
                let listeners = candidate.bind(reserved).await?;
                if reply.is_closed() || stopping.borrow().requested() {
                    return Err("Server stopped accepting this change".into());
                }
                if add {
                    let report = format!(
                        "{}: added agent_listen={} tcp_listen={} agent=offline target=unverified\n",
                        candidate.name, listeners.agent_address, listeners.tcp_address
                    );
                    Ok((
                        report,
                        Some(register(candidate, listeners, reserved, statuses)),
                    ))
                } else {
                    Ok((
                        format!(
                            "{}: preflight passed. Both listeners were available.\n",
                            candidate.name
                        ),
                        None,
                    ))
                }
            }
            Self::Lifecycle { name, action } => {
                let entry = reserved
                    .get_mut(&name)
                    .ok_or_else(|| format!("Unknown tunnel: {name}"))?;
                match &entry.state {
                    RunningState::Running(_) => {
                        let status = statuses.lock().unwrap().get(&name).unwrap().clone();
                        entry.begin_drain(&status, action);
                        Ok((
                            format!("{name}: draining. Use status to check the tunnel.\n"),
                            None,
                        ))
                    }
                    RunningState::Draining(_) => {
                        Err(format!("Tunnel {name} is already draining").into())
                    }
                    RunningState::Failed | RunningState::Stopped
                        if matches!(action, Lifecycle::Restart) =>
                    {
                        let tunnel = entry.restart(&name, statuses).await?;
                        Ok((
                            format!("{name}: restarted agent=offline target=unverified\n"),
                            Some(tunnel),
                        ))
                    }
                    RunningState::Failed | RunningState::Stopped => {
                        Ok((format!("{name}: already stopped\n"), None))
                    }
                }
            }
            Self::Rotate {
                name,
                status,
                token,
            } => {
                let entry = reserved
                    .get(&name)
                    .ok_or_else(|| format!("Unknown tunnel: {name}"))?;
                if !matches!(entry.state, RunningState::Running(_)) {
                    return Err(
                        format!("Tunnel {name} must be running to rotate its credential").into(),
                    );
                }
                if !Arc::ptr_eq(&status, statuses.lock().unwrap().get(&name).unwrap()) {
                    return Err(format!(
                        "Tunnel {name} changed during the credential read; retry rotation"
                    )
                    .into());
                }
                if bool::from(entry.token.ct_eq(&token)) {
                    return Ok((
                        format!("{name}: credential already applied. No drain started.\n"),
                        None,
                    ));
                }
                check_token_conflict(reserved, &token)?;
                reserved
                    .get_mut(&name)
                    .unwrap()
                    .begin_drain(&status, Lifecycle::Rotate(token));
                Ok((
                    format!(
                        "{name}: credential rotation scheduled; draining. Use status to check the tunnel.\n"
                    ),
                    None,
                ))
            }
        }
    }
}

impl Candidate {
    fn from_config(tunnel: &config::Tunnel, directory: &Path) -> Result<Self> {
        let (agent, tcp) = tunnel.listeners()?;
        if agent == tcp && agent.port() != 0 {
            return Err(format!("Agent and TCP listeners both request {agent}").into());
        }
        let (token, token_file) = tunnel.read_token(directory)?;
        Ok(Self {
            name: tunnel.name.clone(),
            agent,
            tcp,
            token: token.into(),
            token_file,
        })
    }

    fn read(path: &Path, name: &str) -> Result<Self> {
        if !std::fs::metadata(path)
            .context("inspect Server configuration")?
            .is_file()
        {
            return Err("Server configuration must be a regular file".into());
        }
        let config = config::Config::read(path)?;
        let mut entries = config.tunnels.iter().filter(|entry| entry.name == name);
        let tunnel = entries
            .next()
            .ok_or_else(|| format!("Tunnel {name} is missing from the Server configuration"))?;
        if entries.next().is_some() {
            return Err("duplicate tunnel name".into());
        }
        Self::from_config(tunnel, path.parent().unwrap_or(Path::new(".")))
    }

    async fn bind(&self, reserved: &Reservations) -> Result<Listeners> {
        if reserved.contains_key(&self.name) {
            return Err(format!("Tunnel {} has already been added", self.name).into());
        }
        for (role, address) in [("Agent", self.agent), ("TCP", self.tcp)] {
            if let Some((name, _)) = reserved
                .iter()
                .find(|(_, reservation)| reservation.addresses.contains(&address))
            {
                return Err(
                    format!("{role} listener {address} conflicts with tunnel {name}").into(),
                );
            }
        }
        check_token_conflict(reserved, &self.token)?;
        Listeners::bind(self.agent, self.tcp).await
    }
}

fn check_token_conflict(reserved: &Reservations, token: &[u8]) -> Result<()> {
    for (name, reservation) in reserved {
        let matches_current = bool::from(reservation.token.ct_eq(token));
        let matches_pending = match &reservation.state {
            RunningState::Draining(Lifecycle::Rotate(pending)) => bool::from(pending.ct_eq(token)),
            _ => false,
        };
        if matches_current || matches_pending {
            return Err(format!("credential matches tunnel {name}").into());
        }
    }
    Ok(())
}

fn register(
    candidate: Candidate,
    listeners: Listeners,
    reserved: &mut Reservations,
    statuses: &diagnostics::Statuses,
) -> ReadyTunnel {
    let mut entry = Reservation {
        addresses: [listeners.agent_address, listeners.tcp_address],
        token: candidate.token,
        token_file: candidate.token_file,
        state: RunningState::Stopped,
    };
    let tunnel = entry.activate(&candidate.name, listeners, statuses);
    reserved.insert(candidate.name, entry);
    tunnel
}

impl Reservation {
    fn begin_drain(&mut self, status: &diagnostics::Status, action: Lifecycle) {
        let mode = if matches!(action, Lifecycle::Rotate(_)) {
            Drain::Rotate
        } else {
            Drain::Stop
        };
        let RunningState::Running(stop) =
            std::mem::replace(&mut self.state, RunningState::Draining(action))
        else {
            unreachable!("entry is running")
        };
        status.draining();
        let _ = stop.send(mode);
    }

    fn activate(
        &mut self,
        name: &str,
        listeners: Listeners,
        statuses: &diagnostics::Statuses,
    ) -> ReadyTunnel {
        let status = Arc::new(diagnostics::Status::listening(
            listeners.agent_address,
            listeners.tcp_address,
            &listeners.tcp,
            self.token_file.clone(),
        ));
        statuses.lock().unwrap().insert(name.into(), status.clone());
        let (stop, stop_request) = oneshot::channel();
        self.state = RunningState::Running(stop);
        ReadyTunnel {
            name: name.into(),
            token: self.token.clone(),
            listeners,
            status,
            stop_request,
        }
    }

    async fn restart(
        &mut self,
        name: &str,
        statuses: &diagnostics::Statuses,
    ) -> Result<ReadyTunnel> {
        let [agent, tcp] = self.addresses;
        match Listeners::bind(agent, tcp).await {
            Ok(listeners) => Ok(self.activate(name, listeners, statuses)),
            Err(error) => {
                eprintln!("Tunnel {name}: restart failed: {error}");
                statuses.lock().unwrap().insert(
                    name.into(),
                    Arc::new(diagnostics::Status::failed(format!(
                        "restart failed: {error}"
                    ))),
                );
                self.state = RunningState::Stopped;
                Err(error)
            }
        }
    }
}

#[derive(Clone)]
struct Listeners {
    agent: Arc<TcpListener>,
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
            agent: Arc::new(agent_listener),
            tcp: Arc::new(tcp_listener),
        })
    }

    async fn run(
        self,
        tls: &TlsAcceptor,
        token: &[u8],
        log_prefix: &str,
        status: Option<&diagnostics::Status>,
        stopping: &watch::Receiver<Drain>,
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
                _ = &mut stopping_requested => return Ok(()),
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
                    _ = &mut stopping_requested => {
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
