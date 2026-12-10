//! Server and Agent entry points for the experimental tunnel.

mod agent;
mod flow;
mod server;
mod session;
#[cfg(test)]
mod test_support;

use std::ffi::{OsStr, OsString};
use std::fmt::Display;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use muyun_frp_protocol::{MAX_MESSAGE, MAX_TOKEN};
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};

pub use agent::agent;
pub use server::{server, server_command};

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

fn socket_address(value: &OsStr, role: &str) -> Result<SocketAddr> {
    value
        .to_str()
        .ok_or("address must be valid UTF-8")?
        .parse()
        .context(role)
}

fn loopback(value: &OsStr, role: &str) -> Result<SocketAddr> {
    let address = socket_address(value, role)?;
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
    Err(io::Error::new(io::ErrorKind::UnexpectedEof, "WebSocket closed").into())
}
