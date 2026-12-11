//! Supervision of the Elasticsearch process.
//!
//! The wrapper spawns the image's own entrypoint, which puts
//! `ELASTIC_PASSWORD` in the keystore as the bootstrap password and replaces
//! itself with the server launcher. The container lives and dies with that
//! child.

use crate::config::{HOME, SERVER_GID, SERVER_UID};
use crate::logs::{self, Stream};
use anyhow::{Context, Result};
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::signal::unix::{signal, SignalKind};
use tracing::{error, info, warn};

pub const UPSTREAM_ENTRYPOINT: &str = "/usr/local/bin/docker-entrypoint.sh";
/// The word the image's entrypoint takes as "start the server".
pub const SERVER_COMMAND: &str = "eswrapper";

/// Spawn `docker-entrypoint.sh eswrapper [args...]` with `env` added to the
/// wrapper's own environment and `unset` taken out of it. Both of its
/// streams are piped so every line reaches the platform in one shape
/// (logs.rs).
pub fn spawn_server(
    args: &[String],
    env: &[(String, String)],
    unset: &[String],
    drop_privileges: bool,
) -> Result<Child> {
    info!(?args, "starting the upstream entrypoint");
    let mut command = Command::new(UPSTREAM_ENTRYPOINT);
    command.arg(SERVER_COMMAND).args(args).current_dir(HOME);
    for name in unset {
        command.env_remove(name);
    }
    for (name, value) in env {
        command.env(name, value);
    }
    if drop_privileges {
        // Elasticsearch refuses to run as root, and the image runs it as
        // this user.
        command.uid(SERVER_UID).gid(SERVER_GID);
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false)
        .spawn()
        .context("failed to spawn the upstream entrypoint")?;
    if let Some(stdout) = child.stdout.take() {
        tokio::spawn(logs::relay(stdout, Stream::Stdout));
    }
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(logs::relay(stderr, Stream::Stderr));
    }
    Ok(child)
}

/// Forward SIGTERM/SIGINT to the server and wait for it to stop; exit with a
/// failure code if it stops on its own.
pub async fn supervise(mut child: Child, shutdown_timeout: Duration) -> Result<()> {
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;

    tokio::select! {
        status = child.wait() => {
            let code = match status {
                Ok(s) => {
                    error!(code = s.code(), "the process exited unexpectedly");
                    s.code().unwrap_or(1)
                }
                Err(e) => {
                    error!(error = %format!("{e:#}"), "wait error");
                    1
                }
            };
            // An unasked exit must never look like success: under an
            // on-failure restart policy a clean 0 here would leave the
            // database down until someone redeploys.
            std::process::exit(if code == 0 { 1 } else { code });
        }
        _ = sigterm.recv() => info!("received SIGTERM, shutting down"),
        _ = sigint.recv() => info!("received SIGINT, shutting down"),
    }

    stop(&mut child, shutdown_timeout).await;
    std::process::exit(0);
}

/// SIGTERM the process and wait for it to end; kill it after `timeout`.
pub async fn stop(child: &mut Child, timeout: Duration) {
    let Some(pid) = child.id().map(|id| Pid::from_raw(id as i32)) else {
        // Already reaped.
        return;
    };
    let _ = signal::kill(pid, Signal::SIGTERM);
    tokio::select! {
        _ = child.wait() => {}
        _ = tokio::time::sleep(timeout) => {
            warn!("the process did not exit in time, killing it");
            let _ = child.kill().await;
        }
    }
}
