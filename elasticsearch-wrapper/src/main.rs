//! Entrypoint of the Elasticsearch container.
//!
//! Boot sequence:
//!   1. Anything that is not a server start (`bash`, `elasticsearch-keystore
//!      list`) goes straight to the image's entrypoint, as the server's user.
//!   2. Read the configuration; refuse to boot without a password.
//!   3. Hand the data directory to the server's user (volume.rs).
//!   4. Start the health server (/health, /role), 503 until the node answers.
//!   5. Give the wrapper a user of its own in the file realm (security.rs).
//!   6. Spawn the image's entrypoint with the settings the wrapper owns and a
//!      fixed heap (config.rs), and supervise it.
//!   7. Once the node answers, make `ELASTIC_PASSWORD` the password of
//!      `elastic` if it is not already (security.rs).

mod client;
mod config;
mod health_server;
mod logs;
mod process_manager;
mod security;
mod volume;

use anyhow::Result;
use common::init_logging;
use config::{Config, OWNED_SETTINGS, SERVER_GID, SERVER_UID};
use health_server::AppState;
use std::os::unix::process::CommandExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, warn};

/// The image's entrypoint starts the server when it is given no arguments,
/// its own word for it, or server flags (`-E key=value`); anything else is
/// another program to run.
fn is_server_start(args: &[String]) -> bool {
    args.first()
        .is_none_or(|first| first == process_manager::SERVER_COMMAND || first.starts_with('-'))
}

/// The arguments for the server itself.
fn server_args(args: &[String]) -> &[String] {
    match args.first() {
        Some(first) if first == process_manager::SERVER_COMMAND => &args[1..],
        _ => args,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = nix::unistd::geteuid().is_root();
    if !is_server_start(&args) {
        let mut command = std::process::Command::new(process_manager::UPSTREAM_ENTRYPOINT);
        command.args(&args);
        if root {
            command.uid(SERVER_UID).gid(SERVER_GID);
        }
        return Err(command.exec().into());
    }

    let _guard = init_logging("elasticsearch-wrapper");

    if let Err(e) = run(server_args(&args), root).await {
        error!(error = %format!("{e:#}"), "refusing to start");
        std::process::exit(1);
    }
    Ok(())
}

async fn run(args: &[String], root: bool) -> Result<()> {
    let config = Config::from_env()?;

    for (setting, found) in config::overridden(|name| std::env::var(name).ok()) {
        warn!(
            setting,
            found, "this setting is the wrapper's to decide; the value given is not used"
        );
    }
    if root {
        volume::hand_over(&config.data_dir, SERVER_UID, SERVER_GID)?;
    }

    let wrapper_password = security::random_secret()?;
    let client = client::Client::new(security::WRAPPER_USER, &wrapper_password);

    // Before anything slow: a probe that finds the port closed cannot tell a
    // database that is starting from a container that is not there.
    let password_applied = Arc::new(AtomicBool::new(false));
    let state = Arc::new(AppState::new(client.clone(), password_applied.clone()));
    tokio::spawn(health_server::run_forever(
        config.health_port,
        state.clone(),
    ));

    security::ensure_wrapper_user(&wrapper_password, root)?;

    let mut env: Vec<(String, String)> = OWNED_SETTINGS
        .iter()
        .map(|(setting, value)| (setting.to_string(), value.to_string()))
        .collect();
    let user_java_opts = std::env::var("ES_JAVA_OPTS").ok();
    if let Some(opts) = config::java_opts(config.heap.as_deref(), user_java_opts.as_deref()) {
        env.push(("ES_JAVA_OPTS".to_string(), opts));
    }
    // The other name each owned setting could have come under.
    let unset: Vec<String> = OWNED_SETTINGS
        .iter()
        .map(|(setting, _)| config::setting_alias(setting))
        .collect();

    let child = process_manager::spawn_server(args, &env, &unset, root)?;
    if let Some(pid) = child.id() {
        state.child_pid.store(pid as i32, Ordering::Relaxed);
    }
    tokio::spawn(security::PasswordStep::new(client, &config.password, password_applied).run());
    process_manager::supervise(child, Duration::from_secs(config.shutdown_timeout_secs)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn no_arguments_the_images_word_or_flags_start_the_server() {
        assert!(is_server_start(&args(&[])));
        assert!(is_server_start(&args(&["eswrapper"])));
        assert!(is_server_start(&args(&["-E", "cluster.name=mine"])));
        assert!(is_server_start(&args(&["-Ecluster.name=mine"])));
    }

    #[test]
    fn another_program_is_passed_to_the_upstream_entrypoint() {
        assert!(!is_server_start(&args(&["bash"])));
        assert!(!is_server_start(&args(&["elasticsearch-keystore", "list"])));
    }

    #[test]
    fn the_images_word_is_not_handed_on_twice() {
        assert_eq!(
            server_args(&args(&["eswrapper", "-E", "a=b"])),
            &args(&["-E", "a=b"])[..]
        );
        assert_eq!(
            server_args(&args(&["-E", "a=b"])),
            &args(&["-E", "a=b"])[..]
        );
        assert!(server_args(&args(&[])).is_empty());
    }
}
