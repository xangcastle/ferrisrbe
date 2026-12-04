//! Paths a client names inside an execution root: the working directory and
//! the declared outputs. The worker resolves them outside the sandbox, with
//! its own view of the filesystem, so a path that is absolute, climbs with
//! `..` or crosses a symlink would reach files of the worker or of other
//! executions.

use std::io;
use std::path::{Component, Path, PathBuf};

/// Why a path inside an execution root could not be used.
#[derive(Debug, thiserror::Error)]
pub enum ExecPathError {
    /// A directory on the way is a symlink, which would lead out of the
    /// execution root.
    #[error("{0} is a symlink")]
    Symlink(PathBuf),
    /// A directory on the way exists and is not a directory.
    #[error("{0} exists and is not a directory")]
    NotADirectory(PathBuf),
    /// The filesystem failed.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Whether `path` is a non-empty relative path made only of plain names: no
/// leading `/`, no `.` and no `..`, as REAPI requires of a working directory
/// and of output paths.
pub fn is_clean_relative(path: &str) -> bool {
    !path.is_empty()
        && path.split('/').all(|name| name != "." && name != "..")
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

/// The first directory of `relative` under `root` that is a symlink, looking
/// at every component but the last unless `include_last`. The walk stops
/// at the first component that does not exist or is not a directory, since
/// nothing below it can be reached.
pub async fn first_symlink(
    root: &Path,
    relative: &Path,
    include_last: bool,
) -> io::Result<Option<PathBuf>> {
    let components: Vec<_> = relative.components().collect();
    let checked = if include_last {
        components.len()
    } else {
        components.len().saturating_sub(1)
    };
    let mut path = root.to_path_buf();
    for component in &components[..checked] {
        path.push(component);
        match tokio::fs::symlink_metadata(&path).await {
            Ok(metadata) if metadata.file_type().is_symlink() => return Ok(Some(path)),
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

/// Creates `relative` under `root` one directory at a time, refusing to
/// cross a symlink, unlike `create_dir_all`, which follows them.
pub async fn create_dirs_beneath(root: &Path, relative: &Path) -> Result<(), ExecPathError> {
    let mut path = root.to_path_buf();
    for component in relative.components() {
        path.push(component);
        if let Err(e) = tokio::fs::create_dir(&path).await {
            if e.kind() != io::ErrorKind::AlreadyExists {
                return Err(e.into());
            }
        }
        let metadata = tokio::fs::symlink_metadata(&path).await?;
        if metadata.file_type().is_symlink() {
            return Err(ExecPathError::Symlink(path));
        }
        if !metadata.is_dir() {
            return Err(ExecPathError::NotADirectory(path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_relative_paths_of_plain_names_are_clean() {
        for clean in ["out", "bazel-out/k8-fastbuild/bin/a.o", "pkg/sub/"] {
            assert!(is_clean_relative(clean), "{clean}");
        }
        for unclean in [
            "",
            "/etc/passwd",
            "..",
            "../exec-2/secret",
            "out/../../x",
            "./out",
            "out/./x",
            ".",
        ] {
            assert!(!is_clean_relative(unclean), "{unclean}");
        }
    }

    #[tokio::test]
    async fn a_symlinked_directory_on_the_way_is_found_and_never_crossed() {
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("real")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("real/leak")).unwrap();

        assert_eq!(
            first_symlink(root.path(), Path::new("real/leak/secret"), false)
                .await
                .unwrap(),
            Some(root.path().join("real/leak"))
        );
        assert_eq!(
            first_symlink(root.path(), Path::new("real/leak"), false)
                .await
                .unwrap(),
            None,
            "the last component is the output itself, which may be a symlink"
        );
        assert_eq!(
            first_symlink(root.path(), Path::new("real/leak"), true)
                .await
                .unwrap(),
            Some(root.path().join("real/leak"))
        );
        assert_eq!(
            first_symlink(root.path(), Path::new("missing/a/b"), true)
                .await
                .unwrap(),
            None
        );

        let created = create_dirs_beneath(root.path(), Path::new("real/leak/made")).await;
        assert!(
            matches!(&created, Err(ExecPathError::Symlink(p)) if p == &root.path().join("real/leak")),
            "{created:?}"
        );
        assert!(!outside.path().join("made").exists());
    }

    #[tokio::test]
    async fn directories_are_created_through_existing_ones() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("a")).unwrap();
        std::fs::write(root.path().join("file"), b"").unwrap();

        create_dirs_beneath(root.path(), Path::new("a/b/c"))
            .await
            .unwrap();
        assert!(root.path().join("a/b/c").is_dir());
        create_dirs_beneath(root.path(), Path::new("a/b/c"))
            .await
            .unwrap();

        let through_file = create_dirs_beneath(root.path(), Path::new("file/x")).await;
        assert!(
            matches!(through_file, Err(ExecPathError::NotADirectory(_))),
            "{through_file:?}"
        );
    }
}
