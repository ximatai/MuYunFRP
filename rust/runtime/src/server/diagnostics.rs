use std::collections::BTreeMap;
#[cfg(not(unix))]
use std::ffi::OsString;
use std::net::SocketAddr;
#[cfg(not(unix))]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use tokio::net::TcpListener;

#[cfg(not(unix))]
use crate::Result;
#[cfg(not(unix))]
use crate::server::ManagementRequest;
#[cfg(not(unix))]
use tokio::sync::mpsc;

pub(super) type Statuses = Mutex<BTreeMap<String, Arc<Status>>>;

#[cfg(unix)]
mod local;
#[cfg(unix)]
pub(super) use local::{Endpoint, query};

#[cfg(not(unix))]
pub(super) struct Endpoint;

#[cfg(not(unix))]
impl Endpoint {
    pub fn bind(_: &Path) -> Result<Self> {
        Err("local diagnostics require Unix sockets".into())
    }

    pub async fn serve(
        self,
        _: &Statuses,
        _: &Path,
        _: mpsc::Sender<ManagementRequest>,
    ) -> Result<()> {
        Err("local diagnostics require Unix sockets".into())
    }
}

#[cfg(not(unix))]
pub(super) async fn query(_: &[OsString]) -> Result<u8> {
    Err("local diagnostics require Unix sockets".into())
}

pub(super) struct Status {
    pub(super) token_file: Option<PathBuf>,
    listeners: Listeners,
    change: Mutex<(Event, Instant)>,
}

enum Listeners {
    Bound {
        agent: SocketAddr,
        tcp: SocketAddr,
        listener: Weak<TcpListener>,
    },
    Failed(String),
}

#[derive(Clone, Copy)]
enum Event {
    Listening,
    StartupFailed,
    Authenticated,
    Disconnected,
    Draining,
    Stopped,
}

impl Status {
    pub fn listening(
        agent: SocketAddr,
        tcp: SocketAddr,
        listener: &Arc<TcpListener>,
        token_file: Option<PathBuf>,
    ) -> Self {
        Self {
            token_file,
            listeners: Listeners::Bound {
                agent,
                tcp,
                listener: Arc::downgrade(listener),
            },
            change: Mutex::new((Event::Listening, Instant::now())),
        }
    }

    pub fn failed(reason: String) -> Self {
        Self {
            token_file: None,
            listeners: Listeners::Failed(reason),
            change: Mutex::new((Event::StartupFailed, Instant::now())),
        }
    }

    pub fn connected(&self) {
        self.record(Event::Authenticated);
    }

    pub fn disconnected(&self) {
        self.record(Event::Disconnected);
    }

    pub fn stopped(&self) {
        self.record(Event::Stopped);
    }

    pub fn draining(&self) {
        self.record(Event::Draining);
    }

    fn record(&self, event: Event) {
        let mut change = self.change.lock().unwrap();
        if !matches!(change.0, Event::Draining) || matches!(event, Event::Stopped) {
            *change = (event, Instant::now());
        }
    }
}
