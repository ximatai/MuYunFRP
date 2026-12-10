use std::future::Future;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use crate::{Context, Result};

pub(crate) async fn requested(stop: &watch::Receiver<bool>) {
    let _ = stop.clone().wait_for(|requested| *requested).await;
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
    stop: watch::Sender<bool>,
    serving: impl Future<Output = Result<()>>,
) -> Result<()> {
    tokio::pin!(serving);
    tokio::select! {
        biased;
        () = signal => {}
        result = &mut serving => return result,
    }
    let deadline = Instant::now() + grace;
    stop.send_replace(true);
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
