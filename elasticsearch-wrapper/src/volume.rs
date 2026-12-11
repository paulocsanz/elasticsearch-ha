//! The data directory belongs to the server's user.
//!
//! A platform volume arrives owned by root, and Elasticsearch runs as an
//! unprivileged user: it would stop at the first file it tries to create.
//! The data directory and whatever sits directly in it (the `lost+found` of
//! a fresh filesystem, a directory copied in by hand) are handed to the
//! server's user when they are not already. Below that, only a subtree whose
//! top is wrong is walked, so a volume the server has been writing to costs
//! one directory listing per start.

use anyhow::{Context, Result};
use std::os::unix::fs::{lchown, MetadataExt};
use std::path::Path;
use tracing::info;

fn owned_by(path: &Path, uid: u32) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.uid() == uid)
}

fn hand_over_tree(path: &Path, uid: u32, gid: u32) -> Result<()> {
    lchown(path, Some(uid), Some(gid))
        .with_context(|| format!("cannot change the owner of {}", path.display()))?;
    let is_dir = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    if is_dir {
        for entry in
            std::fs::read_dir(path).with_context(|| format!("cannot list {}", path.display()))?
        {
            hand_over_tree(&entry?.path(), uid, gid)?;
        }
    }
    Ok(())
}

/// Returns how many entries (the directory itself included) changed owner.
/// The entry named `keep` stays whose it is: the wrapper's own directory,
/// with the key of the cluster's CA in it.
pub fn hand_over(data_dir: &Path, uid: u32, gid: u32, keep: &str) -> Result<usize> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("cannot create {}", data_dir.display()))?;
    let mut changed = 0;
    if !owned_by(data_dir, uid) {
        lchown(data_dir, Some(uid), Some(gid))
            .with_context(|| format!("cannot change the owner of {}", data_dir.display()))?;
        changed += 1;
    }
    for entry in std::fs::read_dir(data_dir)
        .with_context(|| format!("cannot list {}", data_dir.display()))?
    {
        let path = entry?.path();
        if path.file_name().is_some_and(|name| name == keep) {
            continue;
        }
        if !owned_by(&path, uid) {
            hand_over_tree(&path, uid, gid)?;
            changed += 1;
        }
    }
    if changed > 0 {
        info!(path = %data_dir.display(), entries = changed, "data directory handed to the server's user");
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_already_owned_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("indices/a")).unwrap();
        std::fs::write(dir.path().join("node.lock"), "").unwrap();
        let me = std::fs::metadata(dir.path()).unwrap();
        // Whoever runs the tests owns the files: nothing to change, and no
        // privilege needed to find that out.
        assert_eq!(
            hand_over(dir.path(), me.uid(), me.gid(), "railway-wrapper").unwrap(),
            0
        );
    }

    #[test]
    fn a_missing_directory_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let me = std::fs::metadata(dir.path()).unwrap();
        assert_eq!(
            hand_over(&data, me.uid(), me.gid(), "railway-wrapper").unwrap(),
            0
        );
        assert!(data.is_dir());
    }
}
