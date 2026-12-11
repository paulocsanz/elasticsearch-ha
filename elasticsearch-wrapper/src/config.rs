//! What the wrapper reads from the environment, and what it hands to
//! Elasticsearch.
//!
//! Elasticsearch in the official image takes a setting from an environment
//! variable of the same name (`discovery.type=single-node`). The wrapper uses
//! that door for the few settings it owns and leaves every other variable as
//! it found it, so a setting the user declares on the service reaches the
//! server untouched.

use anyhow::{bail, Context, Result};
use common::ConfigExt;
use std::env;
use std::path::PathBuf;

pub const HTTP_PORT: u16 = 9200;
pub const HOME: &str = "/usr/share/elasticsearch";
pub const DATA_DIR: &str = "/usr/share/elasticsearch/data";
pub const CONFIG_DIR: &str = "/usr/share/elasticsearch/config";
/// The wrapper's own directory on the volume: the cluster's certificates and
/// the note that the node was part of a cluster. Root's, like the wrapper.
pub const WRAPPER_DIR: &str = "railway-wrapper";
/// The user the official image runs the server as, and its group.
pub const SERVER_UID: u32 = 1000;
pub const SERVER_GID: u32 = 0;
/// The heap when none is asked for. Left to itself the server takes half of
/// the memory the container may use and touches every page of it at start:
/// under a 32 GB limit that is 16 GB held by an empty database.
pub const DEFAULT_HEAP: &str = "1g";

/// The attribute that tells the first node from the others (cluster.rs).
pub const ROOT_ATTRIBUTE: &str = "railway_root";

/// The settings the wrapper decides in either shape. A value the user gave
/// for one of them is replaced, with a warning: the health probe, the
/// password and the plain HTTP port the platform's proxy talks to all depend
/// on them.
const ALWAYS: &[(&str, &str)] = &[
    ("xpack.security.enabled", "true"),
    // The image would otherwise generate certificates into the container's
    // filesystem on first start and serve HTTPS with a CA nobody outside has;
    // they would be gone with the container while the volume stays.
    ("xpack.security.autoconfiguration.enabled", "false"),
    ("xpack.security.enrollment.enabled", "false"),
    // Plain HTTP on 9200. TLS is the platform's: the private network is
    // encrypted, and a public domain terminates TLS before the service.
    ("xpack.security.http.ssl.enabled", "false"),
];

/// On top of `ALWAYS`, for one node on its own.
const STANDALONE: &[(&str, &str)] = &[
    // One node that elects itself. Without it the server waits for the other
    // nodes of a cluster nobody declared.
    ("discovery.type", "single-node"),
    ("xpack.security.transport.ssl.enabled", "false"),
];

/// Settings that must not reach a node of a cluster, whatever their value.
/// `single-node` makes a node refuse every other; a list of initial masters
/// makes an empty node found a cluster of its own instead of joining.
const NOT_IN_A_CLUSTER: &[&str] = &["discovery.type", "cluster.initial_master_nodes"];

/// The settings the wrapper decides, for one node or for a node of a
/// cluster.
pub fn owned_settings(cluster: Option<&ClusterConfig>) -> Vec<(String, String)> {
    let mut settings: Vec<(String, String)> = ALWAYS
        .iter()
        .map(|(setting, value)| (setting.to_string(), value.to_string()))
        .collect();
    let Some(cluster) = cluster else {
        settings.extend(
            STANDALONE
                .iter()
                .map(|(setting, value)| (setting.to_string(), value.to_string())),
        );
        return settings;
    };
    let tls = crate::tls::INSTALLED_DIR;
    let mut add = |setting: &str, value: String| settings.push((setting.to_string(), value));
    // Nodes talk to each other over TLS and let in whoever shows a
    // certificate the cluster's CA signed (tls.rs). The name in it is not
    // checked: a node's address changes with every deployment.
    add("xpack.security.transport.ssl.enabled", "true".into());
    add(
        "xpack.security.transport.ssl.verification_mode",
        "certificate".into(),
    );
    add(
        "xpack.security.transport.ssl.key",
        format!("{tls}/node.key"),
    );
    add(
        "xpack.security.transport.ssl.certificate",
        format!("{tls}/node.crt"),
    );
    add(
        "xpack.security.transport.ssl.certificate_authorities",
        format!("{tls}/ca.crt"),
    );
    add("discovery.seed_hosts", cluster.seed_hosts.join(","));
    // Otherwise the container's id, new at every deployment.
    add("node.name", cluster.node_name.clone());
    if let Some(host) = &cluster.publish_host {
        add("network.publish_host", host.clone());
    }
    // The first node on one side, every other node on the other, and copies
    // of a shard spread over the two sides: a shard that has a replica
    // always has a copy on the first node (cluster.rs).
    add(
        &format!("node.attr.{ROOT_ATTRIBUTE}"),
        cluster.is_first().to_string(),
    );
    add(
        "cluster.routing.allocation.awareness.attributes",
        ROOT_ATTRIBUTE.into(),
    );
    // A shard with no replica stays where it is instead of being moved to
    // even out the nodes: what the first node held alone, it keeps.
    add("cluster.routing.rebalance.enable", "replicas".into());
    settings
}

/// The settings taken out of the server's environment.
pub fn forbidden_settings(cluster: Option<&ClusterConfig>) -> &'static [&'static str] {
    match cluster {
        Some(_) => NOT_IN_A_CLUSTER,
        None => &[],
    }
}

/// What the service is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// An Elasticsearch node, alone or in a cluster.
    Server,
    /// HAProxy in front of the nodes of a cluster (edge.rs).
    Edge,
}

/// `ELASTICSEARCH_MODE`: unset or `server`, or `edge`.
pub fn mode(value: Option<&str>) -> Result<Mode> {
    match value.map(str::trim).unwrap_or_default() {
        "" | "server" => Ok(Mode::Server),
        "edge" => Ok(Mode::Edge),
        other => bail!("ELASTICSEARCH_MODE must be server or edge (got {other:?})"),
    }
}

/// A node of a cluster (`ELASTICSEARCH_CLUSTER_ENABLED=true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterConfig {
    pub node_name: String,
    /// The name the other nodes reach this one at.
    pub publish_host: Option<String>,
    /// Where a node looks for the cluster.
    pub seed_hosts: Vec<String>,
    /// The first node, which holds the cluster's CA. `None` on that node.
    pub ca_host: Option<String>,
    pub cert_days: u32,
}

impl ClusterConfig {
    /// The node the cluster grew from: it holds the CA, and it is the one a
    /// way back to a single node keeps.
    pub fn is_first(&self) -> bool {
        self.ca_host.is_none()
    }

    /// The names this node's certificate is for.
    pub fn hostnames(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for name in self.publish_host.iter().chain([&self.node_name]) {
            if is_hostname(name) && !names.contains(name) {
                names.push(name.clone());
            }
        }
        if names.is_empty() {
            names.push("localhost".to_string());
        }
        names
    }
}

/// The cluster part of the environment; `None` for one node on its own.
pub fn cluster(lookup: impl Fn(&str) -> Option<String>) -> Result<Option<ClusterConfig>> {
    let set = |name: &str| {
        lookup(name)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let enabled =
        set("ELASTICSEARCH_CLUSTER_ENABLED").is_some_and(|v| v.eq_ignore_ascii_case("true"));
    if !enabled {
        return Ok(None);
    }
    let publish_host = set("RAILWAY_PRIVATE_DOMAIN");
    if let Some(bad) = publish_host.iter().find(|h| !is_hostname(h)) {
        bail!("RAILWAY_PRIVATE_DOMAIN is not a hostname ({bad:?})");
    }
    let ca_host = set("ELASTICSEARCH_CA_HOST");
    if let Some(bad) = ca_host.iter().find(|h| !is_hostname(h)) {
        bail!("ELASTICSEARCH_CA_HOST is not a hostname ({bad:?})");
    }
    let mut seed_hosts = list(&set("ELASTICSEARCH_SEED_HOSTS").unwrap_or_default());
    if let Some(bad) = seed_hosts.iter().find(|h| !is_hostname(h)) {
        bail!("bad host {bad:?} in ELASTICSEARCH_SEED_HOSTS");
    }
    // The first node is always a way into the cluster.
    if let Some(first) = &ca_host {
        if !seed_hosts.contains(first) {
            seed_hosts.insert(0, first.clone());
        }
    }
    if seed_hosts.is_empty() {
        bail!("ELASTICSEARCH_SEED_HOSTS must name the other nodes of the cluster");
    }
    let node_name = set("ELASTICSEARCH_NODE_NAME")
        .or_else(|| {
            publish_host
                .as_ref()
                .and_then(|host| host.split('.').next().map(str::to_string))
        })
        .or_else(|| set("HOSTNAME"))
        .unwrap_or_else(|| "elasticsearch".to_string());
    if node_name.chars().any(|c| c.is_control() || c == ',') {
        bail!("ELASTICSEARCH_NODE_NAME is not a name ({node_name:?})");
    }
    Ok(Some(ClusterConfig {
        node_name,
        publish_host,
        seed_hosts,
        ca_host,
        cert_days: set("ELASTICSEARCH_CERT_DAYS")
            .and_then(|v| v.parse().ok())
            .filter(|days| (1..=3650).contains(days))
            .unwrap_or(820),
    }))
}

/// A comma-separated list, trimmed, without its empty entries.
pub fn list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect()
}

/// A name that is safe in a configuration file and in a certificate.
pub fn is_hostname(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        && !value.starts_with(['.', '-'])
}

#[derive(Debug, Clone)]
pub struct Config {
    pub password: String,
    pub health_port: u16,
    pub shutdown_timeout_secs: u64,
    pub data_dir: PathBuf,
    /// `None` leaves the heap to the server's own sizing.
    pub heap: Option<String>,
    /// `None` for one node on its own.
    pub cluster: Option<ClusterConfig>,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            password: password(
                env::var("ELASTIC_PASSWORD").ok(),
                env::var("ELASTIC_PASSWORD_FILE").ok(),
            )?,
            health_port: u16::env_parse("HEALTH_PORT", 8080),
            shutdown_timeout_secs: u64::env_parse("ELASTICSEARCH_SHUTDOWN_TIMEOUT", 60),
            data_dir: PathBuf::from(DATA_DIR),
            heap: heap(env::var("ELASTICSEARCH_HEAP").ok().as_deref())?,
            cluster: cluster(|name| env::var(name).ok())?,
        })
    }
}

/// The password of the `elastic` user: the variable, or the file the
/// variable with the `_FILE` suffix names (the image's own convention).
fn password(value: Option<String>, file: Option<String>) -> Result<String> {
    let password = match (value, file) {
        (Some(_), Some(_)) => {
            bail!("ELASTIC_PASSWORD and ELASTIC_PASSWORD_FILE are both set; set one")
        }
        (Some(value), None) => value,
        (None, Some(path)) => std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read ELASTIC_PASSWORD_FILE ({path})"))?
            .trim_end_matches(['\n', '\r'])
            .to_string(),
        (None, None) => String::new(),
    };
    if password.is_empty() {
        bail!(
            "ELASTIC_PASSWORD must be set: the server is reachable by every service of the project"
        );
    }
    // The server refuses a shorter one when it is set through the API, which
    // is how the wrapper applies it (security.rs).
    if password.chars().count() < 6 {
        bail!("ELASTIC_PASSWORD must have at least 6 characters");
    }
    Ok(password)
}

/// `ELASTICSEARCH_HEAP`: a size the JVM reads (`512m`, `2g`), or `auto` for
/// the server's own sizing.
fn heap(value: Option<&str>) -> Result<Option<String>> {
    let value = value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_HEAP);
    if value.eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    let (digits, unit) = value.split_at(value.len() - 1);
    let sized = matches!(unit, "m" | "M" | "g" | "G")
        && !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit())
        && digits.parse::<u64>().is_ok_and(|n| n > 0);
    if !sized {
        bail!("ELASTICSEARCH_HEAP must be a size such as 512m or 2g, or auto (got {value:?})");
    }
    Ok(Some(value.to_ascii_lowercase()))
}

/// `ES_JAVA_OPTS` for the server: the heap first, then what the user set, so
/// a `-Xmx` of theirs is the one the JVM keeps.
pub fn java_opts(heap: Option<&str>, user: Option<&str>) -> Option<String> {
    let user = user.map(str::trim).filter(|v| !v.is_empty());
    let sets_heap = user.is_some_and(|opts| opts.split_whitespace().any(|o| o.starts_with("-Xmx")));
    match (heap, user) {
        (Some(heap), Some(user)) if !sets_heap => Some(format!("-Xms{heap} -Xmx{heap} {user}")),
        (Some(heap), None) => Some(format!("-Xms{heap} -Xmx{heap}")),
        (_, user) => user.map(str::to_string),
    }
}

/// The same setting under the name the image also accepts:
/// `ES_SETTING_XPACK_SECURITY_ENABLED` for `xpack.security.enabled`.
pub fn setting_alias(setting: &str) -> String {
    format!(
        "ES_SETTING_{}",
        setting
            .replace('_', "__")
            .replace('.', "_")
            .to_ascii_uppercase()
    )
}

/// The owned settings the environment declares with another value, and the
/// forbidden ones it declares at all, as `(setting, value found)`.
pub fn overridden(
    owned: &[(String, String)],
    forbidden: &[&str],
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let found = |setting: &str| lookup(setting).or_else(|| lookup(&setting_alias(setting)));
    owned
        .iter()
        .filter_map(|(setting, value)| {
            let found = found(setting)?;
            (found != *value).then(|| (setting.clone(), found))
        })
        .chain(
            forbidden
                .iter()
                .filter_map(|setting| Some((setting.to_string(), found(setting)?))),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_is_required_and_may_come_from_a_file() {
        assert!(password(None, None).is_err());
        assert!(password(Some(String::new()), None).is_err());
        assert!(password(Some("short".into()), None).is_err());
        assert_eq!(password(Some("secret-1".into()), None).unwrap(), "secret-1");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pw");
        std::fs::write(&path, "from-file\n").unwrap();
        let path = path.to_string_lossy().to_string();
        assert_eq!(password(None, Some(path.clone())).unwrap(), "from-file");
        assert!(password(Some("secret-1".into()), Some(path)).is_err());
        assert!(password(None, Some("/nowhere/pw".into())).is_err());
    }

    #[test]
    fn the_heap_defaults_to_a_fixed_size() {
        assert_eq!(heap(None).unwrap().as_deref(), Some("1g"));
        assert_eq!(heap(Some("")).unwrap().as_deref(), Some("1g"));
        assert_eq!(heap(Some("512M")).unwrap().as_deref(), Some("512m"));
        assert_eq!(heap(Some(" 4g ")).unwrap().as_deref(), Some("4g"));
        assert_eq!(heap(Some("auto")).unwrap(), None);
        for bad in ["1", "g", "0g", "1.5g", "2gb", "-1g", "lots"] {
            assert!(heap(Some(bad)).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn the_users_own_heap_flag_wins() {
        assert_eq!(
            java_opts(Some("1g"), None).as_deref(),
            Some("-Xms1g -Xmx1g")
        );
        assert_eq!(
            java_opts(Some("1g"), Some("-Dfoo=bar")).as_deref(),
            Some("-Xms1g -Xmx1g -Dfoo=bar")
        );
        assert_eq!(
            java_opts(Some("1g"), Some("-Xms2g -Xmx2g")).as_deref(),
            Some("-Xms2g -Xmx2g")
        );
        assert_eq!(
            java_opts(None, Some(" -Dfoo=bar ")).as_deref(),
            Some("-Dfoo=bar")
        );
        assert_eq!(java_opts(None, None), None);
    }

    #[test]
    fn a_setting_has_two_names_in_the_environment() {
        assert_eq!(setting_alias("discovery.type"), "ES_SETTING_DISCOVERY_TYPE");
        assert_eq!(
            setting_alias("xpack.security.http.ssl.enabled"),
            "ES_SETTING_XPACK_SECURITY_HTTP_SSL_ENABLED"
        );
        assert_eq!(setting_alias("a.b_c"), "ES_SETTING_A_B__C");
    }

    #[test]
    fn only_a_different_value_counts_as_overridden() {
        let env = |name: &str| match name {
            "xpack.security.enabled" => Some("false".to_string()),
            "ES_SETTING_DISCOVERY_TYPE" => Some("multi-node".to_string()),
            "xpack.security.http.ssl.enabled" => Some("false".to_string()),
            _ => None,
        };
        assert_eq!(
            overridden(&owned_settings(None), forbidden_settings(None), env),
            vec![
                ("xpack.security.enabled".to_string(), "false".to_string()),
                ("discovery.type".to_string(), "multi-node".to_string()),
            ]
        );
    }

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn one_node_on_its_own_unless_the_cluster_is_enabled() {
        assert_eq!(cluster(env(&[])).unwrap(), None);
        assert_eq!(
            cluster(env(&[(
                "ELASTICSEARCH_SEED_HOSTS",
                "es-2.railway.internal"
            )]))
            .unwrap(),
            None
        );
        let settings = owned_settings(None);
        assert!(settings.contains(&("discovery.type".into(), "single-node".into())));
        assert!(settings.contains(&(
            "xpack.security.transport.ssl.enabled".into(),
            "false".into()
        )));
    }

    #[test]
    fn the_first_node_has_no_ca_to_ask() {
        let first = cluster(env(&[
            ("ELASTICSEARCH_CLUSTER_ENABLED", "true"),
            (
                "ELASTICSEARCH_SEED_HOSTS",
                "es-2.railway.internal, es-3.railway.internal",
            ),
            ("RAILWAY_PRIVATE_DOMAIN", "es-1.railway.internal"),
        ]))
        .unwrap()
        .unwrap();
        assert!(first.is_first());
        assert_eq!(first.node_name, "es-1");
        assert_eq!(first.hostnames(), vec!["es-1.railway.internal", "es-1"]);
        assert_eq!(
            first.seed_hosts,
            vec!["es-2.railway.internal", "es-3.railway.internal"]
        );

        let settings = owned_settings(Some(&first));
        let get = |name: &str| {
            settings
                .iter()
                .find(|(setting, _)| setting == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(get("discovery.type"), None);
        assert_eq!(get("xpack.security.transport.ssl.enabled"), Some("true"));
        assert_eq!(
            get("xpack.security.transport.ssl.key"),
            Some("railway-tls/node.key")
        );
        assert_eq!(
            get("discovery.seed_hosts"),
            Some("es-2.railway.internal,es-3.railway.internal")
        );
        assert_eq!(get("node.name"), Some("es-1"));
        assert_eq!(get("network.publish_host"), Some("es-1.railway.internal"));
        assert_eq!(get("node.attr.railway_root"), Some("true"));
        assert_eq!(get("xpack.security.http.ssl.enabled"), Some("false"));
        assert_eq!(
            forbidden_settings(Some(&first)),
            &["discovery.type", "cluster.initial_master_nodes"]
        );
    }

    #[test]
    fn another_node_looks_for_the_cluster_at_the_first() {
        let member = cluster(env(&[
            ("ELASTICSEARCH_CLUSTER_ENABLED", "TRUE"),
            ("ELASTICSEARCH_CA_HOST", "es-1.railway.internal"),
            ("ELASTICSEARCH_SEED_HOSTS", "es-3.railway.internal"),
            ("RAILWAY_PRIVATE_DOMAIN", "es-2.railway.internal"),
        ]))
        .unwrap()
        .unwrap();
        assert!(!member.is_first());
        assert_eq!(
            member.seed_hosts,
            vec!["es-1.railway.internal", "es-3.railway.internal"]
        );
        let settings = owned_settings(Some(&member));
        assert!(settings.contains(&("node.attr.railway_root".into(), "false".into())));
    }

    #[test]
    fn a_cluster_needs_somewhere_to_look_and_names_that_are_names() {
        assert!(cluster(env(&[("ELASTICSEARCH_CLUSTER_ENABLED", "true")])).is_err());
        assert!(cluster(env(&[
            ("ELASTICSEARCH_CLUSTER_ENABLED", "true"),
            (
                "ELASTICSEARCH_SEED_HOSTS",
                "es-2\ndiscovery.type: single-node"
            ),
        ]))
        .is_err());
        assert!(cluster(env(&[
            ("ELASTICSEARCH_CLUSTER_ENABLED", "true"),
            ("ELASTICSEARCH_CA_HOST", "es 1"),
        ]))
        .is_err());
    }

    #[test]
    fn a_setting_that_would_split_a_cluster_is_reported_at_any_value() {
        let first = cluster(env(&[
            ("ELASTICSEARCH_CLUSTER_ENABLED", "true"),
            ("ELASTICSEARCH_SEED_HOSTS", "es-2.railway.internal"),
        ]))
        .unwrap()
        .unwrap();
        let found = overridden(
            &owned_settings(Some(&first)),
            forbidden_settings(Some(&first)),
            env(&[("discovery.type", "single-node")]),
        );
        assert_eq!(
            found,
            vec![("discovery.type".to_string(), "single-node".to_string())]
        );
    }

    #[test]
    fn the_mode_is_a_server_unless_it_says_edge() {
        assert_eq!(mode(None).unwrap(), Mode::Server);
        assert_eq!(mode(Some("")).unwrap(), Mode::Server);
        assert_eq!(mode(Some("server")).unwrap(), Mode::Server);
        assert_eq!(mode(Some("edge")).unwrap(), Mode::Edge);
        assert!(mode(Some("keeper")).is_err());
    }
}
