//! What a node of a cluster needs beyond its settings (config.rs) and its
//! certificate (tls.rs).
//!
//! **The first node holds a copy of everything that has a copy to spare.**
//! The first node carries one value of a node attribute and every other node
//! the other, and the cluster spreads the copies of a shard over the values
//! of that attribute. A shard with a replica therefore has one copy on the
//! first node and one elsewhere; when the first node is away both copies
//! live on the others, and one comes back when it returns. A shard with no
//! replica has one copy, wherever it was created: it is not moved around to
//! even out the nodes, so what the first node held before the cluster it
//! still holds.
//!
//! This is what a way back to a single node rests on. The platform's revert
//! deletes every other node with its volume and restarts the first one on
//! its own, so the first node must be able to stand in for the whole
//! cluster. `/role` on the first node says whether it can, right now
//! (`holds_everything`).
//!
//! **The way back.** A node that was part of a cluster remembers the other
//! voters, and on its own it would wait for a majority of them for ever
//! (with `discovery.type=single-node` it refuses to start instead). The
//! wrapper leaves a note on the volume at every start as a cluster node;
//! a start on its own that finds the note first runs the server's own
//! `elasticsearch-node unsafe-bootstrap`, which makes this node the whole
//! cluster again with the state it has. Shards it has no copy of are gone
//! with the volumes that held them.

use crate::client::ShardCopy;
use crate::config::{HOME, SERVER_GID, SERVER_UID};
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use tracing::{info, warn};

const NOTE: &str = "was-a-cluster-node";
const NODE_TOOL: &str = "/usr/share/elasticsearch/bin/elasticsearch-node";

/// Leave the note: this volume's node has been started as part of a cluster.
pub fn remember(wrapper_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(wrapper_dir)
        .with_context(|| format!("failed to create {}", wrapper_dir.display()))?;
    std::fs::write(wrapper_dir.join(NOTE), b"")
        .with_context(|| format!("failed to write the note in {}", wrapper_dir.display()))
}

pub fn was_cluster_node(wrapper_dir: &Path) -> bool {
    wrapper_dir.join(NOTE).exists()
}

/// Make this node the whole cluster again, offline, and drop the note.
pub fn back_to_one_node(wrapper_dir: &Path, drop_privileges: bool) -> Result<()> {
    info!(
        "this node was part of a cluster and starts on its own: making it the whole cluster again"
    );
    let mut command = Command::new(NODE_TOOL);
    command
        .arg("unsafe-bootstrap")
        .current_dir(HOME)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if drop_privileges {
        command.uid(SERVER_UID).gid(SERVER_GID);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to run {NODE_TOOL}"))?;
    // The tool asks to confirm.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"y\n");
    }
    let output = child
        .wait_with_output()
        .with_context(|| format!("{NODE_TOOL} did not finish"))?;
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let last = said
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or_default()
        .chars()
        .take(300)
        .collect::<String>();
    if !output.status.success() {
        bail!("{NODE_TOOL} unsafe-bootstrap failed: {last}");
    }
    info!(tool = %last, "this node is the whole cluster again; an index it held no copy of is gone with the other nodes");
    if let Err(e) = std::fs::remove_file(wrapper_dir.join(NOTE)) {
        warn!(error = %e, "could not remove the note that this node was part of a cluster");
    }
    Ok(())
}

/// Whether `node` holds a started copy of every shard. The second value
/// names up to three indices it does not, for the answer of `/role`.
pub fn holds_everything(shards: &[ShardCopy], node: &str) -> (bool, Vec<String>) {
    let mut held: BTreeMap<(&str, &str), bool> = BTreeMap::new();
    for copy in shards {
        let here = copy.state == "STARTED" && copy.node.as_deref() == Some(node);
        *held.entry((&copy.index, &copy.shard)).or_insert(false) |= here;
    }
    let mut missing: Vec<String> = Vec::new();
    for ((index, _), here) in &held {
        if !here && !missing.iter().any(|name| name == index) {
            missing.push(index.to_string());
        }
    }
    let all = missing.is_empty();
    missing.truncate(3);
    (all, missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(index: &str, shard: &str, state: &str, node: Option<&str>) -> ShardCopy {
        ShardCopy {
            index: index.into(),
            shard: shard.into(),
            state: state.into(),
            node: node.map(str::to_string),
        }
    }

    #[test]
    fn a_node_with_a_started_copy_of_every_shard_holds_everything() {
        let shards = [
            copy("books", "0", "STARTED", Some("es-1")),
            copy("books", "0", "STARTED", Some("es-2")),
            copy("wide", "0", "STARTED", Some("es-3")),
            copy("wide", "0", "STARTED", Some("es-1")),
            copy("wide", "1", "STARTED", Some("es-1")),
            copy("wide", "1", "UNASSIGNED", None),
        ];
        assert_eq!(holds_everything(&shards, "es-1"), (true, vec![]));
        assert_eq!(holds_everything(&[], "es-1"), (true, vec![]));
    }

    #[test]
    fn a_shard_held_elsewhere_or_still_arriving_is_named() {
        let shards = [
            copy("books", "0", "STARTED", Some("es-1")),
            copy("solo", "0", "STARTED", Some("es-2")),
            copy("late", "0", "INITIALIZING", Some("es-1")),
            copy("late", "0", "STARTED", Some("es-3")),
        ];
        assert_eq!(
            holds_everything(&shards, "es-1"),
            (false, vec!["late".to_string(), "solo".to_string()])
        );
    }

    #[test]
    fn the_note_is_left_and_found() {
        let dir = tempfile::tempdir().unwrap();
        let wrapper = dir.path().join("railway-wrapper");
        assert!(!was_cluster_node(&wrapper));
        remember(&wrapper).unwrap();
        remember(&wrapper).unwrap();
        assert!(was_cluster_node(&wrapper));
    }
}
