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
/// The user the official image runs the server as, and its group.
pub const SERVER_UID: u32 = 1000;
pub const SERVER_GID: u32 = 0;
/// The heap when none is asked for. Left to itself the server takes half of
/// the memory the container may use and touches every page of it at start:
/// under a 32 GB limit that is 16 GB held by an empty database.
pub const DEFAULT_HEAP: &str = "1g";

/// The settings the wrapper decides. A value the user gave for one of them is
/// replaced, with a warning: the health probe, the password and the plain
/// HTTP port the platform's proxy talks to all depend on them.
pub const OWNED_SETTINGS: &[(&str, &str)] = &[
    // One node that elects itself. Without it the server waits for the other
    // nodes of a cluster nobody declared.
    ("discovery.type", "single-node"),
    ("xpack.security.enabled", "true"),
    // The image would otherwise generate certificates into the container's
    // filesystem on first start and serve HTTPS with a CA nobody outside has;
    // they would be gone with the container while the volume stays.
    ("xpack.security.autoconfiguration.enabled", "false"),
    ("xpack.security.enrollment.enabled", "false"),
    // Plain HTTP on 9200. TLS is the platform's: the private network is
    // encrypted, and a public domain terminates TLS before the service.
    ("xpack.security.http.ssl.enabled", "false"),
    ("xpack.security.transport.ssl.enabled", "false"),
];

#[derive(Debug, Clone)]
pub struct Config {
    pub password: String,
    pub health_port: u16,
    pub shutdown_timeout_secs: u64,
    pub data_dir: PathBuf,
    /// `None` leaves the heap to the server's own sizing.
    pub heap: Option<String>,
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

/// The owned settings the environment declares with another value, as
/// `(setting, value found)`.
pub fn overridden(lookup: impl Fn(&str) -> Option<String>) -> Vec<(&'static str, String)> {
    OWNED_SETTINGS
        .iter()
        .filter_map(|(setting, value)| {
            let found = lookup(setting).or_else(|| lookup(&setting_alias(setting)))?;
            (found != *value).then_some((*setting, found))
        })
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
            overridden(env),
            vec![
                ("discovery.type", "multi-node".to_string()),
                ("xpack.security.enabled", "false".to_string())
            ]
        );
    }
}
