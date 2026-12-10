use std::future::Future;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use crate::{Context, Result};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Drain {
    Accepting,
    Stop,
    Rotate,
}

impl Drain {
    pub(crate) fn requested(self) -> bool {
        self != Self::Accepting
    }
}

pub(crate) async fn requested(stop: &watch::Receiver<Drain>) -> Drain {
    stop.clone()
        .wait_for(|mode| mode.requested())
        .await
        .map_or(Drain::Stop, |mode| *mode)
}

#[cfg(unix)]
pub(super) fn signal() -> Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut term = signal(SignalKind::terminate()).context("listen for SIGTERM")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("listen for SIGINT")?;
    Ok(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

#[cfg(not(unix))]
pub(super) fn signal() -> Result<impl Future<Output = ()>> {
    Ok(std::future::pending())
}

pub(super) async fn run(
    signal: impl Future<Output = ()>,
    grace: Duration,
    stop: watch::Sender<Drain>,
    serving: impl Future<Output = Result<()>>,
) -> Result<()> {
    tokio::pin!(serving);
    tokio::select! {
        biased;
        () = signal => {}
        result = &mut serving => return result,
    }
    let deadline = Instant::now() + grace;
    stop.send_replace(Drain::Stop);
    eprintln!(
        "Server: shutdown requested; drain deadline is {}s",
        grace.as_secs()
    );
    tokio::select! {
        biased;
        () = sleep_until(deadline) => eprintln!("Server: drain deadline reached; closing remaining connections"),
        result = &mut serving => {
            result.context("drain interrupted")?;
            eprintln!("Server: drain complete");
        }
    }
    Ok(())
}
