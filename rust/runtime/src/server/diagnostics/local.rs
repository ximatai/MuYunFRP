use std::ffi::OsString;
use std::fmt::Write as _;
use std::net::{Ipv6Addr, SocketAddr};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use std::{fs, io, thread};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpSocket, TcpStream, UnixListener, UnixStream};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::time::{Instant, timeout, timeout_at};

use super::{Event, Listeners, Status, Statuses};
use crate::server::config::read_token_file;
use crate::server::{
    Candidate, Lifecycle, ManagementCommand, ManagementRequest, USAGE, config::valid_name,
};
use crate::{Context, Result};

const TRANSACTION_LIMIT: Duration = Duration::from_secs(4);
const QUERY_LIMIT: Duration = Duration::from_secs(6);
const PROBE_LIMIT: Duration = Duration::from_secs(2);
const MAX_PATH: usize = 1024;
const MAX_HOST: usize = 260; // A 253-byte DNS name, trailing dot and :65535.
const MAX_COMMAND: u64 = (MAX_PATH + MAX_HOST + 80) as u64;
const MAX_STATUS_LINE: u64 = 1024;

pub(in crate::server) struct Endpoint {
    listener: UnixListener,
    path: PathBuf,
    bound: fs::Metadata,
}

fn same_socket(bound: &fs::Metadata, current: &fs::Metadata) -> bool {
    current.file_type().is_socket()
        && current.dev() == bound.dev()
        && current.ino() == bound.ino()
        && current.ctime() == bound.ctime()
        && current.ctime_nsec() == bound.ctime_nsec()
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        // Keep the listener alive while removing its own directory entry.
        // The check and unlink rely on the operator-controlled directory:
        // other processes running as the same UID must not mutate it concurrently.
        if fs::symlink_metadata(&self.path).is_ok_and(|entry| same_socket(&self.bound, &entry))
            && let Err(error) = fs::remove_file(&self.path)
        {
            eprintln!("Server diagnostics: remove socket: {error}");
        }
    }
}

impl Endpoint {
    pub fn bind(path: &Path) -> Result<Self> {
        if path.as_os_str().as_encoded_bytes().contains(&0) {
            return Err("diagnostics socket requires a filesystem path without NUL bytes".into());
        }
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let metadata = parent
            .metadata()
            .context("inspect diagnostics socket directory")?;
        if !metadata.is_dir() || metadata.uid() != uid() || metadata.mode() & 0o077 != 0 {
            return Err(
                "diagnostics socket requires an owner-only directory owned by Server user".into(),
            );
        }

        // Bind exclusively even if a previous process left a stale entry.
        let listener = UnixListener::bind(path).context(
            "bind diagnostics socket (check for an existing path or use a shorter path)",
        )?;
        let bound = fs::symlink_metadata(path).context("inspect bound diagnostics socket")?;
        if !bound.file_type().is_socket() || bound.uid() != uid() {
            return Err("diagnostics socket path changed during startup".into());
        }
        Ok(Self {
            listener,
            path: path.to_owned(),
            bound,
        })
    }

    pub async fn serve(
        self,
        statuses: &Statuses,
        config: &Path,
        requests: mpsc::Sender<ManagementRequest>,
    ) -> Result<()> {
        let read_slot = Arc::new(Semaphore::new(1));
        loop {
            let (stream, _) = self
                .listener
                .accept()
                .await
                .context("accept diagnostics connection")?;
            if peer_is_owner(&stream) {
                // One transaction at a time bounds local work and opt-in probes.
                let _ = timeout(
                    TRANSACTION_LIMIT,
                    respond(stream, statuses, config, &requests, &read_slot),
                )
                .await;
            }
        }
    }
}

fn uid() -> u32 {
    // geteuid has no arguments and reports the effective local process owner.
    unsafe { libc::geteuid() }
}

fn peer_is_owner(stream: &UnixStream) -> bool {
    stream.peer_cred().is_ok_and(|peer| peer.uid() == uid())
}

pub(in crate::server) async fn query(args: &[OsString]) -> Result<u8> {
    let (socket, request) = match args {
        [command, flag, socket, rest @ ..] if flag == "--socket" => {
            let fields = rest
                .iter()
                .map(|arg| arg.to_str())
                .collect::<Option<Vec<_>>>();
            match (command.to_str(), fields.as_deref()) {
                (Some("status"), Some([])) => (socket, "status\n".into()),
                (
                    Some(
                        command @ ("status" | "check" | "preflight" | "add" | "stop" | "restart"
                        | "rotate"),
                    ),
                    Some([name]),
                ) if valid_name(name) => (socket, format!("{command} {name}\n")),
                (Some("check"), Some([name, "--http-path", path]))
                    if valid_name(name) && valid_http_path(path) =>
                {
                    (socket, format!("check {name} {path}\n"))
                }
                (
                    Some("check"),
                    Some(
                        [name, "--http-path", path, "--http-host", host]
                        | [name, "--http-host", host, "--http-path", path],
                    ),
                ) => {
                    if !valid_name(name) || !valid_http_path(path) {
                        return Err("invalid tunnel name or HTTP path; use an origin-form path such as /health".into());
                    }
                    if !valid_http_host(host) {
                        return Err("invalid HTTP Host; use a DNS name, IPv4 address or bracketed IPv6 address with optional port".into());
                    }
                    (socket, format!("check {name} {path} {host}\n"))
                }
                (Some("check"), Some([_, "--http-path", _])) => {
                    return Err(
                        "invalid tunnel name or HTTP path; use an origin-form path such as /health"
                            .into(),
                    );
                }
                _ => return Err(USAGE.into()),
            }
        }
        _ => return Err(USAGE.into()),
    };
    let reply = match timeout(QUERY_LIMIT, exchange(Path::new(socket), &request)).await {
        Ok(result) => result.context("Server diagnostics unavailable (verify the Server is running with this socket enabled)"),
        Err(_) => Err("Server diagnostics unavailable: query timed out".into()),
    };
    let (code, report) = if args[0] == "rotate" {
        reply.context("rotation outcome unconfirmed. Check status, then verify which credential authenticates before changing the file again")?
    } else if matches!(args[0].to_str(), Some("add" | "stop" | "restart")) {
        reply.context(&format!(
            "{} outcome unconfirmed. Use status to check the tunnel before retrying",
            args[0].to_string_lossy()
        ))?
    } else {
        reply?
    };
    print!("{report}");
    Ok(code)
}

async fn exchange(path: &Path, request: &str) -> Result<(u8, String)> {
    let mut stream = UnixStream::connect(path).await?;
    if !peer_is_owner(&stream) {
        return Err("diagnostics peer must run as the current user".into());
    }
    stream.write_all(request.as_bytes()).await?;
    let code = stream.read_u8().await?;
    let mut report = String::new();
    stream.read_to_string(&mut report).await?;
    if code > 3 || !report.ends_with('\n') {
        return Err("invalid diagnostics response".into());
    }
    Ok((code, report))
}

async fn respond(
    mut stream: UnixStream,
    statuses: &Statuses,
    config: &Path,
    requests: &mpsc::Sender<ManagementRequest>,
    read_slot: &Arc<Semaphore>,
) -> io::Result<()> {
    let mut request = String::new();
    BufReader::new(&mut stream)
        .take(MAX_COMMAND)
        .read_line(&mut request)
        .await?;
    let mut fields = request
        .strip_suffix('\n')
        .unwrap_or_default()
        .splitn(5, ' ');
    let verb = fields.next();
    let name = fields.next();
    let path = fields.next();
    let host = fields.next();
    let (code, report) = match (verb, name, path, host, fields.next()) {
        (Some("status"), None, None, None, None) => {
            let mut report = String::new();
            for (name, status) in statuses.lock().unwrap().iter() {
                writeln!(report, "{}", status_line(name, status)).unwrap();
            }
            (0, report)
        }
        (Some("status" | "check"), Some(name), path, host, None)
            if valid_name(name)
                && path.is_none_or(valid_http_path)
                && host.is_none_or(valid_http_host)
                && (verb == Some("check") || path.is_none()) =>
        {
            let status = statuses.lock().unwrap().get(name).cloned();
            match status {
                Some(status) if verb == Some("check") => check(name, &status, path, host).await,
                Some(status) => (0, format!("{}\n", status_line(name, &status))),
                None => (2, format!("Unknown tunnel: {name}\n")),
            }
        }
        (Some(command @ ("preflight" | "add")), Some(name), None, None, None)
            if valid_name(name) =>
        {
            let already_added = statuses
                .lock()
                .unwrap()
                .get(name)
                .is_some_and(|status| matches!(&status.listeners, Listeners::Bound { .. }));
            if already_added {
                (1, format!("{name}: tunnel has already been added\n"))
            } else {
                match manage_tunnel(name, command == "add", config, requests, read_slot).await {
                    Ok(report) => (0, report),
                    Err(error) => (1, format!("{name}: {command} failed: {error}\n")),
                }
            }
        }
        (Some("rotate"), Some(name), None, None, None) if valid_name(name) => {
            match rotate_tunnel(name, statuses, requests, read_slot).await {
                Ok(report) => (0, report),
                Err(error) => (1, format!("{name}: rotate failed: {error}\n")),
            }
        }
        (Some(command @ ("stop" | "restart")), Some(name), None, None, None)
            if valid_name(name) =>
        {
            let action = if command == "stop" {
                Lifecycle::Stop
            } else {
                Lifecycle::Restart
            };
            let request = ManagementCommand::Lifecycle {
                name: name.into(),
                action,
            };
            match request_management(request, requests).await {
                Ok(report) => (0, report),
                Err(error) => (1, format!("{name}: {command} failed: {error}\n")),
            }
        }
        _ => (2, "Invalid diagnostics request\n".into()),
    };
    stream.write_u8(code).await?;
    stream.write_all(report.as_bytes()).await?;
    stream.shutdown().await
}

async fn manage_tunnel(
    name: &str,
    add: bool,
    config: &Path,
    requests: &mpsc::Sender<ManagementRequest>,
    read_slot: &Arc<Semaphore>,
) -> Result<String> {
    let config = config.to_owned();
    let name = name.to_owned();
    let candidate = read_from_disk(read_slot, move || Candidate::read(&config, &name)).await?;
    request_management(ManagementCommand::Admission { candidate, add }, requests).await
}

async fn rotate_tunnel(
    name: &str,
    statuses: &Statuses,
    requests: &mpsc::Sender<ManagementRequest>,
    read_slot: &Arc<Semaphore>,
) -> Result<String> {
    let status = statuses
        .lock()
        .unwrap()
        .get(name)
        .cloned()
        .ok_or_else(|| format!("Unknown tunnel: {name}"))?;
    if matches!(
        status.change.lock().unwrap().0,
        Event::StartupFailed | Event::Stopped | Event::Draining
    ) {
        return Err(format!("Tunnel {name} must be running to rotate its credential").into());
    }
    let path = status.token_file.clone().ok_or(
        "token_env credentials require restarting the Server with the updated process environment",
    )?;
    let token = read_from_disk(read_slot, move || read_token_file(&path)).await?;
    request_management(
        ManagementCommand::Rotate {
            name: name.into(),
            status,
            token: token.into(),
        },
        requests,
    )
    .await
}

async fn read_from_disk<T: Send + 'static>(
    read_slot: &Arc<Semaphore>,
    read: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let permit = read_slot
        .clone()
        .try_acquire_owned()
        .map_err(|_| "another tunnel configuration read is still in progress")?;
    let (loaded, result) = oneshot::channel();
    // File reads can outlive a diagnostics timeout. Keep at most one worker
    // and detach it from the Tokio runtime so a stuck read can't delay exit.
    thread::Builder::new()
        .name("tunnel-config-reader".into())
        .spawn(move || {
            let result = read();
            drop(permit);
            let _ = loaded.send(result);
        })
        .context("start tunnel configuration reader")?;
    result.await.context("receive tunnel configuration read")?
}

async fn request_management(
    command: ManagementCommand,
    requests: &mpsc::Sender<ManagementRequest>,
) -> Result<String> {
    let (reply, response) = oneshot::channel();
    requests
        .send(ManagementRequest { command, reply })
        .await
        .map_err(|_| "Server stopped accepting tunnel changes")?;
    response.await.context("receive tunnel operation result")?
}

fn status_line(name: &str, status: &Status) -> String {
    let (event, when) = *status.change.lock().unwrap();
    let change = match event {
        Event::Listening => "listening",
        Event::StartupFailed => "startup_failed",
        Event::Authenticated => "authenticated",
        Event::Disconnected => "disconnected",
        Event::Draining => "draining",
        Event::Stopped => "listener_stopped",
    };
    let state = match (&status.listeners, event) {
        (Listeners::Failed(reason), _) => {
            format!("listeners=failed agent=offline reason={reason}")
        }
        (Listeners::Bound { agent, tcp, .. }, Event::Stopped) => {
            format!("listeners=stopped agent_listen={agent} tcp_listen={tcp} agent=offline")
        }
        (Listeners::Bound { agent, tcp, .. }, Event::Draining) => {
            format!("listeners=draining agent_listen={agent} tcp_listen={tcp} agent=draining")
        }
        (Listeners::Bound { agent, tcp, .. }, _) => {
            let online = if matches!(event, Event::Authenticated) {
                "online"
            } else {
                "offline"
            };
            format!("listeners=ready agent_listen={agent} tcp_listen={tcp} agent={online}")
        }
    };
    format!(
        "{name}: {state} last_change={change} age_seconds={} target=unverified",
        when.elapsed().as_secs()
    )
}

async fn check(
    name: &str,
    status: &Status,
    path: Option<&str>,
    host: Option<&str>,
) -> (u8, String) {
    let (event, _) = *status.change.lock().unwrap();
    let mut report = format!("{name}:\n");
    let entry = match (&status.listeners, event) {
        (Listeners::Failed(reason), _) => {
            writeln!(report, "  Entry: startup failed ({reason})").unwrap();
            None
        }
        (Listeners::Bound { .. }, Event::Stopped) => {
            writeln!(report, "  Entry: listener stopped").unwrap();
            None
        }
        (Listeners::Bound { .. }, Event::Draining) => {
            writeln!(report, "  Entry: listener draining").unwrap();
            None
        }
        (Listeners::Bound { tcp, listener, .. }, _) => {
            writeln!(report, "  Entry: listening at {tcp}").unwrap();
            Some((*tcp, listener))
        }
    };
    let Some((tcp, listener)) = entry.filter(|_| matches!(event, Event::Authenticated)) else {
        let agent = if matches!(event, Event::Draining) {
            "draining"
        } else {
            "offline"
        };
        writeln!(report, "  Agent: {agent}\n  Target: unverified").unwrap();
        return (1, report);
    };
    report.push_str("  Agent: authenticated\n");
    let Some(path) = path else {
        report.push_str("  Target: unverified (use --http-path with a known-safe path)\n");
        return (3, report);
    };
    // Keep the configured listener bound for the probe. If the tunnel stops,
    // a different local process must not be able to receive the probe at this port.
    let Some(_listener) = listener.upgrade() else {
        report.push_str("  Target: unverified (TCP entry stopped)\n");
        return (1, report);
    };
    let deadline = Instant::now() + PROBE_LIMIT;
    let Ok(Ok(stream)) = timeout_at(deadline, connect_probe(tcp)).await else {
        report.push_str("  Probe: could not connect to TCP entry\n  Target: unverified\n");
        return (1, report);
    };
    let default_host = tcp.to_string();
    let code = match timeout_at(deadline, probe(stream, path, host.unwrap_or(&default_host))).await
    {
        Ok(Ok(status @ 200..=299)) => {
            writeln!(report, "  Target: HTTP {status} through tunnel").unwrap();
            0
        }
        Ok(Ok(status)) => {
            writeln!(report, "  Target: probe failed (HTTP {status})").unwrap();
            1
        }
        Ok(Err(reason)) => {
            writeln!(report, "  Target: probe failed ({reason})").unwrap();
            1
        }
        Err(_) => {
            report.push_str("  Target: probe failed (timed out)\n");
            1
        }
    };
    (code, report)
}

fn valid_http_path(path: &str) -> bool {
    path.len() <= MAX_PATH
        && path.starts_with('/')
        && !path.starts_with("//")
        && path
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'#' | b'\\'))
}

fn valid_http_host(host: &str) -> bool {
    if host.len() > MAX_HOST {
        return false;
    }
    let port = if let Some(literal) = host.strip_prefix('[') {
        let Some((ip, suffix)) = literal.split_once(']') else {
            return false;
        };
        if ip.parse::<Ipv6Addr>().is_err() {
            return false;
        }
        if suffix.is_empty() {
            None
        } else if let Some(port) = suffix.strip_prefix(':') {
            Some(port)
        } else {
            return false;
        }
    } else {
        let (name, port) = host
            .split_once(':')
            .map_or((host, None), |(name, port)| (name, Some(port)));
        let name = name.strip_suffix('.').unwrap_or(name);
        if name.len() > 253 || !name.split('.').all(valid_dns_label) {
            return false;
        }
        port
    };
    port.is_none_or(|port| {
        port.len() <= 5
            && port.bytes().all(|byte| byte.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|port| port > 0)
    })
}

fn valid_dns_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    bytes.len() <= 63
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
}

async fn connect_probe(tcp: SocketAddr) -> io::Result<TcpStream> {
    let socket = if tcp.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    // Dropping a one-shot probe must make the relay reset the stream.
    // A normal FIN would leave the target free to keep its write half open.
    socket.set_zero_linger()?;
    socket.connect(tcp).await
}

async fn probe(
    mut stream: TcpStream,
    path: &str,
    host: &str,
) -> std::result::Result<u16, &'static str> {
    let request = format!("GET {path} HTTP/1.0\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|_| "could not send HTTP request through tunnel")?;
    let mut line = Vec::new();
    BufReader::with_capacity(MAX_STATUS_LINE as usize, stream)
        .take(MAX_STATUS_LINE)
        .read_until(b'\n', &mut line)
        .await
        .map_err(|_| "no HTTP response; check Agent target and logs")?;
    if line.is_empty() {
        return Err("no HTTP response; check Agent target and logs");
    }
    let code = line
        .strip_suffix(b"\r\n")
        .and_then(|line| {
            line.strip_prefix(b"HTTP/1.0 ")
                .or_else(|| line.strip_prefix(b"HTTP/1.1 "))
        })
        .and_then(|line| {
            let (digits, _) = line.split_at_checked(3)?;
            (line.get(3) == Some(&b' ') && digits.iter().all(u8::is_ascii_digit))
                .then(|| std::str::from_utf8(digits).unwrap().parse::<u16>().unwrap())
        });
    code.filter(|code| (100..=599).contains(code))
        .ok_or("invalid or oversized HTTP status line")
}
