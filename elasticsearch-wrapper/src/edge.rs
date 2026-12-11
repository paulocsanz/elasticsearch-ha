//! Edge mode (`ELASTICSEARCH_MODE=edge`): HAProxy in front of the nodes.
//!
//! One address for the cluster. Every node takes any request and passes it
//! to the nodes that hold the shards, so there is no primary to find: the
//! edge spreads connections over the nodes whose `/health` answers 200 and
//! leaves out one that stops answering.
//!
//! TCP passthrough on 9200. Nothing is terminated or read here.

use crate::config::{self, is_hostname, HTTP_PORT};
use anyhow::{bail, Context, Result};
use common::ConfigExt;

pub const CONFIG_FILE: &str = "/tmp/railway-haproxy.cfg";
pub const STATS_PORT: u16 = 8404;

#[derive(Debug, Clone)]
pub struct EdgeConfig {
    pub nodes: Vec<String>,
    pub health_port: u16,
    pub max_conn: u32,
    pub timeout_connect: String,
    pub timeout_client: String,
    pub timeout_server: String,
    pub timeout_check: String,
    pub check_interval: String,
}

impl EdgeConfig {
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            nodes: nodes(&String::env_or("ELASTICSEARCH_NODES", ""))?,
            health_port: u16::env_parse("HEALTH_CHECK_PORT", 8080),
            max_conn: u32::env_parse("HAPROXY_MAX_CONN", 10000),
            timeout_connect: duration("HAPROXY_TIMEOUT_CONNECT", "10s"),
            timeout_client: duration("HAPROXY_TIMEOUT_CLIENT", "30m"),
            timeout_server: duration("HAPROXY_TIMEOUT_SERVER", "30m"),
            timeout_check: duration("HAPROXY_TIMEOUT_CHECK", "3s"),
            check_interval: duration("HAPROXY_CHECK_INTERVAL", "3s"),
        })
    }
}

/// A HAProxy duration from a variable, or the default when the value is not
/// one (it lands in the configuration file).
fn duration(name: &str, default: &str) -> String {
    let value = String::env_or(name, default);
    let digits = value.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = &value[digits.len()..];
    let valid = !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit())
        && matches!(unit, "" | "ms" | "s" | "m" | "h");
    if valid {
        value
    } else {
        default.to_string()
    }
}

/// The nodes' hostnames.
pub fn nodes(raw: &str) -> Result<Vec<String>> {
    let nodes = config::list(raw);
    if nodes.is_empty() {
        bail!("ELASTICSEARCH_NODES must list the nodes");
    }
    if let Some(bad) = nodes.iter().find(|n| !is_hostname(n)) {
        bail!("bad host {bad:?} in ELASTICSEARCH_NODES");
    }
    Ok(nodes)
}

pub fn render(config: &EdgeConfig) -> String {
    let mut cfg = format!(
        "global\n\
         \x20   maxconn {max_conn}\n\
         \x20   user haproxy\n\
         \x20   group haproxy\n\
         \n\
         defaults\n\
         \x20   mode tcp\n\
         \x20   option tcpka\n\
         \x20   option redispatch\n\
         \x20   retries 3\n\
         \x20   timeout connect {connect}\n\
         \x20   timeout client {client}\n\
         \x20   timeout server {server}\n\
         \x20   timeout check {check}\n\
         \n\
         resolvers railway\n\
         \x20   parse-resolv-conf\n\
         \x20   resolve_retries 3\n\
         \x20   timeout resolve 1s\n\
         \x20   timeout retry   1s\n\
         \x20   hold other      10s\n\
         \x20   hold refused    10s\n\
         \x20   hold nx         10s\n\
         \x20   hold timeout    10s\n\
         \x20   hold valid      10s\n\
         \x20   hold obsolete   10s\n\
         \n\
         listen stats\n\
         \x20   bind :::{STATS_PORT} v4v6\n\
         \x20   mode http\n\
         \x20   stats enable\n\
         \x20   stats uri /stats\n\
         \x20   stats refresh 10s\n\
         \n\
         listen elasticsearch_http\n\
         \x20   bind :::{HTTP_PORT} v4v6\n\
         \x20   balance roundrobin\n\
         \x20   option httpchk\n\
         \x20   http-check send meth GET uri /health\n\
         \x20   http-check expect status 200\n\
         \x20   default-server check port {health} inter {interval} fall 2 rise 2 \
         resolvers railway init-addr last,libc,none on-marked-down shutdown-sessions\n",
        max_conn = config.max_conn,
        connect = config.timeout_connect,
        client = config.timeout_client,
        server = config.timeout_server,
        check = config.timeout_check,
        health = config.health_port,
        interval = config.check_interval,
    );
    for (index, host) in config.nodes.iter().enumerate() {
        cfg.push_str(&format!(
            "    server node{} {host}:{HTTP_PORT}\n",
            index + 1
        ));
    }
    cfg
}

pub fn write(config: &EdgeConfig) -> Result<()> {
    std::fs::write(CONFIG_FILE, render(config))
        .with_context(|| format!("failed to write {CONFIG_FILE}"))
}

/// HAProxy's own verdict on the file, before it is started quiet: what is
/// wrong with a configuration is only ever said on stderr.
pub fn check() -> Result<()> {
    let output = std::process::Command::new("haproxy")
        .args(["-c", "-f", CONFIG_FILE])
        .output()
        .context("failed to run haproxy")?;
    if !output.status.success() {
        bail!(
            "HAProxy refuses its configuration: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// HAProxy says a server went down or came back on stderr, where a platform
/// reads every line as an error: the caller points its stderr at stdout. It
/// is given no log target of its own, which would say each change twice.
/// (`-q` is not the way: it closes stdout as well.)
pub fn command() -> (String, Vec<String>) {
    (
        "haproxy".to_string(),
        vec!["-f".to_string(), CONFIG_FILE.to_string(), "-db".to_string()],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> EdgeConfig {
        EdgeConfig {
            nodes: vec![
                "es-1.railway.internal".into(),
                "es-2.railway.internal".into(),
                "es-3.railway.internal".into(),
            ],
            health_port: 8080,
            max_conn: 10000,
            timeout_connect: "10s".into(),
            timeout_client: "30m".into(),
            timeout_server: "30m".into(),
            timeout_check: "3s".into(),
            check_interval: "3s".into(),
        }
    }

    #[test]
    fn the_http_port_lists_every_node_checked_on_the_health_port() {
        let cfg = render(&config());
        assert!(cfg.contains("bind :::9200 v4v6"));
        for n in 1..=3 {
            assert!(cfg.contains(&format!("server node{n} es-{n}.railway.internal:9200\n")));
        }
        assert_eq!(cfg.matches("check port 8080").count(), 1);
        assert!(cfg.contains("balance roundrobin"));
        assert!(cfg.contains("bind :::8404 v4v6"));
    }

    #[test]
    fn nodes_must_be_hostnames() {
        assert_eq!(nodes("a.internal, b.internal").unwrap().len(), 2);
        assert!(nodes("").is_err());
        assert!(nodes("a.internal\n  server evil 1.2.3.4").is_err());
    }

    #[test]
    fn a_duration_that_is_not_one_falls_back() {
        std::env::set_var("EDGE_TEST_GOOD", "500ms");
        std::env::set_var("EDGE_TEST_BAD", "3s\n  mode http");
        assert_eq!(duration("EDGE_TEST_GOOD", "3s"), "500ms");
        assert_eq!(duration("EDGE_TEST_BAD", "3s"), "3s");
        assert_eq!(duration("EDGE_TEST_UNSET", "3s"), "3s");
    }
}
