//! Entrypoint of the Elasticsearch container.
//!
//! Boot sequence of a server (`ELASTICSEARCH_MODE` unset):
//!   1. Anything that is not a server start (`bash`, `elasticsearch-keystore
//!      list`) goes straight to the image's entrypoint, as the server's user.
//!   2. Read the configuration; refuse to boot without a password.
//!   3. Hand the data directory to the server's user (volume.rs).
//!   4. The first node of a cluster makes sure of the cluster's CA and of
//!      its own certificate (tls.rs).
//!   5. Start the health server (/health, /role, and /tls/sign on the first
//!      node), 503 until the node answers.
//!   6. Any other node of a cluster has its certificate signed by the first,
//!      waiting for it when it has none yet.
//!   7. A node that was part of a cluster and starts on its own is made the
//!      whole cluster again (cluster.rs).
//!   8. Give the wrapper a user of its own in the file realm (security.rs).
//!   9. Spawn the image's entrypoint with the settings the wrapper owns and a
//!      fixed heap (config.rs), and supervise it.
//!  10. Once the node answers, make `ELASTIC_PASSWORD` the password of
//!      `elastic` if it is not already (security.rs).
//!
//! `ELASTICSEARCH_MODE=edge` runs HAProxy in front of a cluster instead
//! (edge.rs).

mod client;
mod cluster;
mod config;
mod edge;
mod health_server;
mod logs;
mod process_manager;
mod security;
mod tls;
mod volume;

use anyhow::Result;
use common::init_logging;
use config::{Config, Mode, CONFIG_DIR, SERVER_GID, SERVER_UID, WRAPPER_DIR};
use health_server::{AppState, Membership};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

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

    let started = match config::mode(std::env::var("ELASTICSEARCH_MODE").ok().as_deref()) {
        Ok(Mode::Server) => run(server_args(&args), root).await,
        Ok(Mode::Edge) => run_edge(),
        Err(e) => Err(e),
    };
    if let Err(e) = started {
        error!(error = %format!("{e:#}"), "refusing to start");
        std::process::exit(1);
    }
    Ok(())
}

/// Write HAProxy's configuration and become HAProxy.
fn run_edge() -> Result<()> {
    let config = edge::EdgeConfig::from_env()?;
    edge::write(&config)?;
    edge::check()?;
    info!(nodes = ?config.nodes, "starting HAProxy in front of the cluster");
    let (program, args) = edge::command();
    Err(std::process::Command::new(program)
        .args(args)
        .stderr(std::io::stdout())
        .exec()
        .into())
}

async fn run(args: &[String], root: bool) -> Result<()> {
    let config = Config::from_env()?;
    let cluster = config.cluster.as_ref();
    let owned = config::owned_settings(cluster);
    let forbidden = config::forbidden_settings(cluster);

    for (setting, found) in config::overridden(&owned, forbidden, |name| std::env::var(name).ok()) {
        warn!(
            setting,
            found, "this setting is the wrapper's to decide; the value given is not used"
        );
    }
    if root {
        volume::hand_over(&config.data_dir, SERVER_UID, SERVER_GID, WRAPPER_DIR)?;
    }
    let wrapper_dir = config.data_dir.join(WRAPPER_DIR);
    let tls_dir = wrapper_dir.join(tls::DIR);

    // The first node can sign before its own server is up, so a node added
    // with it is not kept waiting.
    let mut first_files = None;
    let mut signer = None;
    if let Some(cluster) = cluster.filter(|c| c.is_first()) {
        first_files = Some(tls::ensure_first(
            &tls_dir,
            &cluster.hostnames(),
            cluster.cert_days,
        )?);
        signer = Some(Arc::new(tls::Signer::new(
            &tls_dir,
            cluster.cert_days,
            tls::signing_token(&config.password)?,
        )));
    }
    let membership = match cluster {
        None => Membership::Alone,
        Some(c) if c.is_first() => Membership::First {
            node_name: c.node_name.clone(),
        },
        Some(_) => Membership::Member,
    };

    let wrapper_password = security::random_secret()?;
    let client = client::Client::new(security::WRAPPER_USER, &wrapper_password);

    // Before anything slow: a probe that finds the port closed cannot tell a
    // database that is starting from a container that is not there.
    let password_applied = Arc::new(AtomicBool::new(false));
    let state = Arc::new(
        AppState::new(client.clone(), password_applied.clone()).in_cluster(membership, signer),
    );
    tokio::spawn(health_server::run_forever(
        config.health_port,
        state.clone(),
    ));

    match cluster {
        Some(cluster) => {
            let files = match (first_files, &cluster.ca_host) {
                (Some(files), _) => files,
                (None, Some(host)) => {
                    let ca = tls::ClusterCa {
                        host: host.clone(),
                        port: config.health_port,
                        token: tls::signing_token(&config.password)?,
                    };
                    tls::ensure_member(&tls_dir, &cluster.hostnames(), &ca).await?
                }
                (None, None) => unreachable!("a node with no CA host is the first node"),
            };
            let owner = root.then_some((SERVER_UID, SERVER_GID));
            tls::install(&files, Path::new(CONFIG_DIR), owner)?;
            cluster::remember(&wrapper_dir)?;
            info!(
                node = %cluster.node_name, first = cluster.is_first(), seeds = ?cluster.seed_hosts,
                "starting as a node of a cluster"
            );
            // A cluster is only ever started by a node that ran on its own
            // first: the wrapper never names initial master nodes, because
            // a first node that lost its volume would then start a second
            // cluster next to the one the other nodes still form.
            if cluster.is_first() && !config.data_dir.join("_state").exists() {
                warn!(
                    "this volume has never held a cluster: the node waits for one to join, and \
                     does not start one. Start it once without ELASTICSEARCH_CLUSTER_ENABLED \
                     if this is meant to be a new cluster"
                );
            }
        }
        None if cluster::was_cluster_node(&wrapper_dir) => {
            cluster::back_to_one_node(&wrapper_dir, root)?;
        }
        None => {}
    }

    security::ensure_wrapper_user(&wrapper_password, root)?;

    let mut env = owned.clone();
    let user_java_opts = std::env::var("ES_JAVA_OPTS").ok();
    if let Some(opts) = config::java_opts(config.heap.as_deref(), user_java_opts.as_deref()) {
        env.push(("ES_JAVA_OPTS".to_string(), opts));
    }
    // The other name each owned setting could have come under, and the
    // settings that must not reach the server at all, under both names.
    let unset: Vec<String> = owned
        .iter()
        .map(|(setting, _)| config::setting_alias(setting))
        .chain(
            forbidden
                .iter()
                .flat_map(|setting| [setting.to_string(), config::setting_alias(setting)]),
        )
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
