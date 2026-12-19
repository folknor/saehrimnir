//! Process shutdown plumbing: [`wait_for_signal`] turns SIGTERM / SIGINT
//! into a future, and [`requested`] is the one way a connection-level
//! `select!` observes the shared shutdown watch that `run.rs` flips
//! (with a short graceful budget before it stops waiting on tasks).

/// Resolve when SIGTERM or SIGINT (Ctrl-C) arrives.
///
/// On non-unix platforms, falls back to Ctrl-C only. The mock is
/// brokkr-spawned on Linux in production; the windows path is just
/// "compiles cleanly for `cargo check` on every host".
#[cfg(unix)]
pub async fn wait_for_signal() {
    use tokio::signal::unix::{SignalKind, signal};

    let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM handler");
    let mut sigint = signal(SignalKind::interrupt()).expect("install SIGINT handler");

    tokio::select! {
        _ = sigterm.recv() => {}
        _ = sigint.recv() => {}
    }
}

#[cfg(not(unix))]
pub async fn wait_for_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

/// Resolve once the process-wide shutdown watch says `true`, or once
/// its sender is gone (nobody can ever say "keep going" again, so that
/// is shutdown too). Pending otherwise. The one rule every
/// connection-level `select!` uses: treating a closed channel as
/// "not yet" instead makes `changed()` return `Err` immediately on
/// every poll, so a `biased` select spins on that arm forever and
/// starves the branch it was racing (a read, a TLS handshake and its
/// timeout).
pub async fn requested(rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}
