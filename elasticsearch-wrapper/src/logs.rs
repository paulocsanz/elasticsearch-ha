//! Relays the server's output to stdout in the shape the platform reads.
//!
//! Elasticsearch in the image logs one JSON object per line, with the level
//! under `log.level` (ECS). The platform lifts a top-level `level` and
//! `message` and nothing else, so as they come every line would show as
//! "info" and an error would look like any other line. This turns each one
//! into a line with a top-level `level` and `message`.
//!
//! What is not a server log line (the entrypoint's own messages, the JVM's
//! warnings on stderr, a crash dump) becomes a line of the same shape, so a
//! JVM warning is not painted as an error for having come through stderr.

use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

#[derive(Deserialize)]
struct ServerLine {
    #[serde(rename = "log.level")]
    level: String,
    message: String,
    #[serde(rename = "log.logger", default)]
    logger: String,
    #[serde(rename = "event.dataset", default)]
    dataset: String,
    #[serde(rename = "error.type", default)]
    error_type: String,
    #[serde(rename = "error.message", default)]
    error_message: String,
    #[serde(rename = "error.stack_trace", default)]
    stack_trace: String,
}

/// Where a line came from, which decides the level of one that carries none.
#[derive(Clone, Copy)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// Elasticsearch's level names mapped onto the four the platform colours.
/// `CRITICAL` is the deprecation log's word for "will stop working in the
/// next major version": a warning, not a failure.
fn level(server_level: &str) -> &'static str {
    match server_level.to_ascii_uppercase().as_str() {
        "FATAL" | "ERROR" => "error",
        "WARN" | "WARNING" | "CRITICAL" => "warn",
        "DEBUG" | "TRACE" => "debug",
        _ => "info",
    }
}

/// One output line for one line the server wrote.
pub fn relay_line(line: &str, stream: Stream) -> String {
    let Ok(parsed) = serde_json::from_str::<ServerLine>(line) else {
        let level = match stream {
            Stream::Stdout => "info",
            Stream::Stderr => "warn",
        };
        return json!({ "level": level, "message": line }).to_string();
    };
    let mut out = json!({
        "level": level(&parsed.level),
        "message": parsed.message,
    });
    if !parsed.logger.is_empty() {
        out["logger"] = json!(parsed.logger);
    }
    if parsed.dataset == "elasticsearch.deprecation" {
        out["deprecation"] = json!(true);
    }
    if !parsed.error_type.is_empty() || !parsed.error_message.is_empty() {
        out["error"] = json!(format!("{}: {}", parsed.error_type, parsed.error_message));
    }
    if !parsed.stack_trace.is_empty() {
        out["stack_trace"] = json!(parsed.stack_trace);
    }
    out.to_string()
}

/// Copy `stream` to stdout line by line until it closes.
pub async fn relay<R: AsyncRead + Unpin>(stream: R, from: Stream) {
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if !line.trim().is_empty() {
            println!("{}", relay_line(&line, from));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(line: &str, stream: Stream) -> serde_json::Value {
        serde_json::from_str(&relay_line(line, stream)).unwrap()
    }

    #[test]
    fn a_server_line_keeps_its_message_and_gets_a_platform_level() {
        let line = r#"{"@timestamp":"2026-12-11T02:01:39.629Z","log.level": "WARN","message":"low disk", "ecs.version": "1.2.0","service.name":"ES_ECS","event.dataset":"elasticsearch.server","process.thread.name":"main","log.logger":"org.elasticsearch.cluster.Disk","elasticsearch.node.name":"n1","elasticsearch.cluster.name":"docker-cluster"}"#;
        assert_eq!(
            parsed(line, Stream::Stdout),
            json!({ "level": "warn", "message": "low disk", "logger": "org.elasticsearch.cluster.Disk" })
        );
    }

    #[test]
    fn an_exception_stays_one_entry() {
        let line = r#"{"log.level":"ERROR","message":"failed","log.logger":"x","error.type":"java.io.IOException","error.message":"disk full","error.stack_trace":"java.io.IOException: disk full\n\tat a.b(C.java:1)\n"}"#;
        let out = parsed(line, Stream::Stdout);
        assert_eq!(out["level"], "error");
        assert_eq!(out["error"], "java.io.IOException: disk full");
        assert!(out["stack_trace"].as_str().unwrap().contains("at a.b"));
        assert_eq!(relay_line(line, Stream::Stdout).lines().count(), 1);
    }

    #[test]
    fn a_deprecation_is_marked_and_is_a_warning() {
        let line = r#"{"log.level":"CRITICAL","message":"this setting goes away","event.dataset":"elasticsearch.deprecation"}"#;
        let out = parsed(line, Stream::Stdout);
        assert_eq!(out["level"], "warn");
        assert_eq!(out["deprecation"], true);
    }

    #[test]
    fn levels_map_onto_error_warn_info_debug() {
        assert_eq!(level("FATAL"), "error");
        assert_eq!(level("ERROR"), "error");
        assert_eq!(level("WARN"), "warn");
        assert_eq!(level("INFO"), "info");
        assert_eq!(level("DEBUG"), "debug");
        assert_eq!(level("TRACE"), "debug");
        assert_eq!(level("something"), "info");
    }

    #[test]
    fn a_line_that_is_not_a_server_log_line_gets_the_same_shape() {
        assert_eq!(
            parsed("Created elasticsearch keystore", Stream::Stdout),
            json!({ "level": "info", "message": "Created elasticsearch keystore" })
        );
        assert_eq!(
            parsed(
                "WARNING: A terminally deprecated method has been called",
                Stream::Stderr
            ),
            json!({ "level": "warn", "message": "WARNING: A terminally deprecated method has been called" })
        );
        assert_eq!(
            parsed(r#"{"other":1}"#, Stream::Stdout)["message"],
            r#"{"other":1}"#
        );
    }
}
