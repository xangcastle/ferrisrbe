//! The files a dumped server maps from outside its volume: the dynamic
//! loader, libc and locale files of the runner image it ran in. CRIU maps
//! them back by path on restore and checks only their size, so a runner
//! image that changed one of them can hand the server other code at the
//! addresses it expects, or refuse the restore only when a size differs.
//!
//! `checkpoint` records the size and digest of each such file next to the
//! images; `resume` refuses a host where any of them differs, so the job
//! starts cold instead.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rbe_core::types::DigestInfo;

const FILE: &str = "host-files";

/// A mapped file's size and SHA-256.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    size: u64,
    hash: String,
}

impl Recorded {
    fn of(path: &Path) -> Result<Self> {
        let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let digest = DigestInfo::from_bytes(&data);
        Ok(Self {
            size: digest.size as u64,
            hash: digest.hash_to_string(),
        })
    }
}

/// The path of the file a `/proc/<pid>/maps` line maps, when it maps one
/// that still exists.
fn mapped_path(line: &str) -> Option<&str> {
    let path = line.splitn(6, ' ').nth(5)?.trim_start();
    (path.starts_with('/') && !path.ends_with(" (deleted)")).then_some(path)
}

/// `pid` and every process below it, as `criu dump -t` takes them.
fn process_tree(pid: u32) -> Vec<u32> {
    let mut tree = vec![pid];
    let mut next = 0;
    while next < tree.len() {
        let parent = tree[next];
        next += 1;
        let tasks = std::fs::read_dir(format!("/proc/{parent}/task"));
        for task in tasks.into_iter().flatten().flatten() {
            let children =
                std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
            tree.extend(
                children
                    .split_whitespace()
                    .filter_map(|c| c.parse::<u32>().ok()),
            );
        }
    }
    tree
}

/// The regular files the process tree of `pid` maps from outside `volume`,
/// whose own files travel with the dump.
pub fn mapped_outside(pid: u32, volume: &Path) -> Result<BTreeMap<PathBuf, Recorded>> {
    let mut files = BTreeMap::new();
    for process in process_tree(pid) {
        let Ok(maps) = std::fs::read_to_string(format!("/proc/{process}/maps")) else {
            continue;
        };
        for path in maps.lines().filter_map(mapped_path).map(PathBuf::from) {
            if path.starts_with(volume) || files.contains_key(&path) || !path.is_file() {
                continue;
            }
            let recorded = Recorded::of(&path)?;
            files.insert(path, recorded);
        }
    }
    Ok(files)
}

fn format(files: &BTreeMap<PathBuf, Recorded>) -> String {
    let mut text = String::new();
    for (path, recorded) in files {
        let _ = writeln!(
            text,
            "{} {} {}",
            recorded.hash,
            recorded.size,
            path.display()
        );
    }
    text
}

fn parse(text: &str) -> Result<BTreeMap<PathBuf, Recorded>> {
    text.lines()
        .map(|line| {
            let mut fields = line.splitn(3, ' ');
            let (Some(hash), Some(size), Some(path)) =
                (fields.next(), fields.next(), fields.next())
            else {
                bail!("malformed line {line:?}");
            };
            let size = size
                .parse()
                .with_context(|| format!("malformed size in {line:?}"))?;
            Ok((
                PathBuf::from(path),
                Recorded {
                    size,
                    hash: hash.to_string(),
                },
            ))
        })
        .collect()
}

/// Records `files` next to the images in `dump`.
pub fn record(dump: &Path, files: &BTreeMap<PathBuf, Recorded>) -> Result<()> {
    std::fs::write(dump.join(FILE), format(files))
        .with_context(|| format!("recording the mapped host files in {}", dump.display()))
}

/// The first recorded file that this host lacks or holds with other contents.
fn changed(saved: &BTreeMap<PathBuf, Recorded>) -> Option<String> {
    saved
        .iter()
        .find_map(|(path, recorded)| match Recorded::of(path) {
            Ok(here) if here == *recorded => None,
            Ok(_) => Some(format!("{} has other contents", path.display())),
            Err(_) => Some(format!("{} is missing", path.display())),
        })
}

/// Fails when a file the server dumped into `dump` maps from its host differs
/// here. A dump from before the files were recorded passes.
pub fn check(dump: &Path) -> Result<()> {
    let path = dump.join(FILE);
    if !path.exists() {
        return Ok(());
    }
    let saved = parse(&std::fs::read_to_string(&path)?)
        .with_context(|| format!("reading {}", path.display()))?;
    if let Some(change) = changed(&saved) {
        bail!("the server was dumped on another runner image: {change}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_existing_files_with_absolute_paths_are_mapped_files() {
        let maps = [
            "ffff8a000000-ffff8a1c0000 r-xp 00000000 00:2e 1311 /usr/lib/libc.so.6",
            "ffff8a1c0000-ffff8a1d0000 r--p 00000000 00:2e 77 /usr/lib/locale/C.utf8/LC_NAME",
            "ffff8a200000-ffff8a210000 r-xp 00000000 00:2e 9 /tmp/libunix_jni.so (deleted)",
            "ffff8a300000-ffff8a310000 rw-p 00000000 00:00 0 ",
            "ffffc0000000-ffffc0021000 rw-p 00000000 00:00 0                          [stack]",
            "ffff8a400000-ffff8a410000 r--p 00000000 00:2e 12 /opt/a dir/lib.so",
        ];
        let paths: Vec<_> = maps.iter().filter_map(|l| mapped_path(l)).collect();
        assert_eq!(
            paths,
            [
                "/usr/lib/libc.so.6",
                "/usr/lib/locale/C.utf8/LC_NAME",
                "/opt/a dir/lib.so"
            ]
        );
    }

    #[test]
    fn a_host_file_changed_in_place_refuses_the_restore() {
        let host = tempfile::tempdir().unwrap();
        let dump = tempfile::tempdir().unwrap();
        let locale = host.path().join("LC NAME");
        std::fs::write(&locale, "name of the old image").unwrap();
        let files = BTreeMap::from([(locale.clone(), Recorded::of(&locale).unwrap())]);
        record(dump.path(), &files).unwrap();
        check(dump.path()).unwrap();

        std::fs::write(&locale, "name of the new image").unwrap();
        let error = check(dump.path()).unwrap_err().to_string();
        assert!(error.contains("has other contents"), "{error}");

        std::fs::remove_file(&locale).unwrap();
        let error = check(dump.path()).unwrap_err().to_string();
        assert!(error.contains("is missing"), "{error}");
    }

    #[test]
    fn a_dump_without_recorded_host_files_passes() {
        check(tempfile::tempdir().unwrap().path()).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn this_process_maps_its_loader_from_outside_any_volume() {
        let files = mapped_outside(std::process::id(), Path::new("/nonexistent")).unwrap();
        assert!(!files.is_empty());
        let none = mapped_outside(std::process::id(), Path::new("/")).unwrap();
        assert!(none.is_empty());
    }
}
