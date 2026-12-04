//! A uid of its own for each running sandboxed action.
//!
//! The kernel lets a process signal any other whose real or saved uid matches
//! its own, whatever user namespace either lives in. Under the worker's uid, a
//! sandboxed action's `kill -9 -1` ends every other running action, and its
//! `kill -TERM 1` drains the worker. A worker running as root therefore runs
//! each sandboxed action under a uid that no other running action holds, and
//! hands it the execution directory the worker prepared.

use std::collections::BTreeSet;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// The lowest uid an action runs as; within the 65536 uids a rootless podman
/// maps, so the local stack behaves as a node does.
pub const FIRST_UID: u32 = 10_000;

/// Uids from [`FIRST_UID`] the user namespace must map for the pool to be
/// used; far more than a worker runs actions at once.
const UIDS: u32 = 4096;

/// The uids of the running actions.
#[derive(Debug, Clone, Default)]
pub struct ActionUsers {
    held: Arc<Mutex<BTreeSet<u32>>>,
}

impl ActionUsers {
    /// The pool of a worker running as root in a user namespace that maps
    /// [`UIDS`] uids from [`FIRST_UID`]; `None` otherwise, since only root
    /// can start a process under another uid, and only under a mapped one.
    pub fn for_this_process() -> Option<Self> {
        let mapped = match std::fs::read_to_string("/proc/self/uid_map") {
            Ok(uid_map) => maps(&uid_map, FIRST_UID, UIDS),
            Err(_) => !cfg!(target_os = "linux"),
        };
        (unsafe { libc::geteuid() } == 0 && mapped).then(Self::default)
    }

    /// The lowest uid from [`FIRST_UID`] that no running action holds, until
    /// the returned [`ActionUser`] is dropped.
    pub fn acquire(&self) -> ActionUser {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let uid = (FIRST_UID..=u32::MAX)
            .find(|uid| !held.contains(uid))
            .expect("fewer running actions than uids");
        held.insert(uid);
        ActionUser {
            uid,
            held: self.held.clone(),
        }
    }
}

/// A uid held by one running action.
#[derive(Debug)]
pub struct ActionUser {
    uid: u32,
    held: Arc<Mutex<BTreeSet<u32>>>,
}

impl ActionUser {
    pub fn uid(&self) -> u32 {
        self.uid
    }
}

impl Drop for ActionUser {
    fn drop(&mut self) {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.uid);
    }
}

/// Whether one line of `uid_map` (`inside outside count`) maps the `count`
/// uids from `first`.
fn maps(uid_map: &str, first: u32, count: u32) -> bool {
    let last = u64::from(first) + u64::from(count);
    uid_map.lines().any(|line| {
        let fields: Vec<u64> = line
            .split_whitespace()
            .filter_map(|field| field.parse().ok())
            .collect();
        matches!(fields[..], [inside, _, extent] if inside <= u64::from(first) && last <= inside + extent)
    })
}

/// Gives `uid` (as owner and group) `root` and every directory and
/// single-link regular file under it. A file with more links is hard-linked
/// from the blob cache and stays the worker's: the action reads it but cannot
/// change its mode and write over the cached blob. Symlinks are neither
/// followed nor changed.
pub fn hand_over(root: &Path, uid: u32) -> io::Result<()> {
    let chown = |path: &Path| std::os::unix::fs::lchown(path, Some(uid), Some(uid));
    chown(root)?;
    let mut pending: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let path = entry.path();
            if file_type.is_dir() {
                chown(&path)?;
                pending.push(path);
            } else if file_type.is_file() && entry.metadata()?.nlink() == 1 {
                chown(&path)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_running_action_holds_a_uid_no_other_holds() {
        let users = ActionUsers::default();
        let first = users.acquire();
        let second = users.acquire();
        assert_eq!((first.uid(), second.uid()), (FIRST_UID, FIRST_UID + 1));

        drop(first);
        let third = users.acquire();
        assert_eq!(third.uid(), FIRST_UID);
        assert_eq!(users.acquire().uid(), FIRST_UID + 2);
    }

    #[test]
    fn the_pool_needs_its_uids_mapped_in_one_extent() {
        assert!(maps("         0          0 4294967295\n", FIRST_UID, UIDS));
        assert!(maps("0 1000 1\n1 100000 65536\n", FIRST_UID, UIDS));
        assert!(!maps("0 0 1\n", FIRST_UID, UIDS));
        assert!(!maps("0 0 10001\n10001 20001 8192\n", FIRST_UID, UIDS));
        assert!(!maps("", FIRST_UID, UIDS));
    }

    #[test]
    fn hand_over_leaves_files_linked_from_the_cache_to_the_worker() {
        if ActionUsers::for_this_process().is_none() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let exec = root.path().join("exec");
        std::fs::create_dir_all(exec.join("out/sub")).unwrap();
        std::fs::write(exec.join("private"), "copy").unwrap();
        std::fs::write(cache.path().join("blob"), "cached").unwrap();
        std::fs::hard_link(cache.path().join("blob"), exec.join("linked")).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", exec.join("link")).unwrap();

        hand_over(&exec, FIRST_UID).unwrap();

        let owner = |name: &str| std::fs::symlink_metadata(exec.join(name)).unwrap().uid();
        assert_eq!(owner(""), FIRST_UID);
        assert_eq!(owner("out/sub"), FIRST_UID);
        assert_eq!(owner("private"), FIRST_UID);
        assert_eq!(owner("linked"), 0);
        assert_eq!(owner("link"), 0);
        assert_eq!(std::fs::metadata("/etc/hostname").unwrap().uid(), 0);
    }
}
