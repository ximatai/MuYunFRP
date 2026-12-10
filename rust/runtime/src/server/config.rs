use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use muyun_frp_protocol::MAX_TOKEN;
use serde::Deserialize;

use crate::{Context, Result, loopback};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub cert: PathBuf,
    pub key: PathBuf,
    pub diagnostics_socket: Option<PathBuf>,
    shutdown_grace_seconds: Option<u64>,
    pub tunnels: Vec<Tunnel>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Tunnel {
    pub name: String,
    pub agent_listen: String,
    pub tcp_listen: String,
    token_env: Option<String>,
    token_file: Option<PathBuf>,
}

impl Config {
    pub const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(30);

    pub fn shutdown_grace(&self) -> Duration {
        self.shutdown_grace_seconds
            .map_or(Self::DEFAULT_SHUTDOWN_GRACE, Duration::from_secs)
    }

    pub fn read(path: &Path) -> Result<Self> {
        let input = fs::read_to_string(path).context("read Server configuration")?;
        // TOML diagnostics can include the entire input line, including a
        // credential that was accidentally written into the file.
        let config: Self = toml::from_str(&input).map_err(|error| match error.span() {
            Some(span) => {
                let line = input
                    .bytes()
                    .take(span.start)
                    .filter(|&byte| byte == b'\n')
                    .count()
                    + 1;
                format!("invalid Server TOML or configuration fields at line {line}")
            }
            None => "invalid Server TOML or configuration fields".into(),
        })?;
        if config.tunnels.is_empty() {
            return Err("Server configuration requires at least one tunnel".into());
        }
        if config
            .shutdown_grace_seconds
            .is_some_and(|seconds| !(1..=300).contains(&seconds))
        {
            return Err("shutdown_grace_seconds must be between 1 and 300".into());
        }
        if config
            .tunnels
            .iter()
            .any(|tunnel| !valid_name(&tunnel.name))
        {
            return Err(
                "tunnel name must be 1 to 64 ASCII letters, digits, hyphens or underscores".into(),
            );
        }
        Ok(config)
    }
}

pub(super) fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

impl Tunnel {
    pub fn read_token(&self, directory: &Path) -> Result<(Vec<u8>, Option<PathBuf>)> {
        match (&self.token_env, &self.token_file) {
            (Some(name), None) => {
                if name.is_empty() || name.contains(['=', '\0']) {
                    return Err("token_env is invalid".into());
                }
                let token = std::env::var_os(name)
                    .ok_or("token_env is unset")?
                    .as_encoded_bytes()
                    .to_vec();
                validate_token(&token)?;
                Ok((token, None))
            }
            (None, Some(path)) => {
                let path =
                    std::path::absolute(directory.join(path)).context("resolve token_file path")?;
                Ok((read_token_file(&path)?, Some(path)))
            }
            _ => Err("specify exactly one of token_env or token_file".into()),
        }
    }

    pub fn listeners(&self) -> Result<(SocketAddr, SocketAddr)> {
        Ok((
            loopback(OsStr::new(&self.agent_listen), "Agent listen address")?,
            loopback(OsStr::new(&self.tcp_listen), "TCP listen address")?,
        ))
    }
}

pub(super) fn read_token_file(path: &Path) -> Result<Vec<u8>> {
    if !fs::metadata(path).context("inspect token_file")?.is_file() {
        return Err("token_file must be a regular file".into());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    // A FIFO installed in place of the credential must not block open,
    // including when it replaces the path just before this call.
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let file = options.open(path).context("open token_file")?;
    if !file.metadata().context("inspect token_file")?.is_file() {
        return Err("token_file must be a regular file".into());
    }
    let mut bytes = Vec::new();
    file.take((MAX_TOKEN + 1) as u64)
        .read_to_end(&mut bytes)
        .context("read token_file")?;
    validate_token(&bytes)?;
    Ok(bytes)
}

fn validate_token(bytes: &[u8]) -> Result<()> {
    if !(1..=MAX_TOKEN).contains(&bytes.len()) {
        return Err(format!("tunnel token must be 1 to {MAX_TOKEN} bytes").into());
    }
    Ok(())
}
