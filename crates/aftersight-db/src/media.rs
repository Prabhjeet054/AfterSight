//! Best-effort deletion of encrypted media after a shred or a forget.
//!
//! The database stores the relative path and retries it. A [`MediaCleanup`]
//! implementation performs the unlink. Paths that escape the root are refused.

use std::fs;
use std::path::{Component, Path, PathBuf};

/// Deletes one stored media file and reports how many bytes the store still holds.
///
/// `relative` is the value from `frames.media_path`. Return true when the file
/// is gone, including when it was already absent.
pub trait MediaCleanup: Send + Sync {
    /// Removes `relative`. A false return leaves the path queued for another try.
    fn remove(&self, relative: &str) -> bool;

    /// Bytes of media this store still holds. The database file is not included.
    fn stored_bytes(&self) -> u64;
}

/// Drops nothing. Paths stay queued until a real cleaner is installed.
#[derive(Clone, Copy, Debug, Default)]
pub struct NopMediaCleanup;

impl MediaCleanup for NopMediaCleanup {
    fn remove(&self, _relative: &str) -> bool {
        false
    }

    fn stored_bytes(&self) -> u64 {
        0
    }
}

/// Unlinks files under `root`. Absolute paths and `..` are refused.
#[derive(Clone, Debug)]
pub struct DirectoryMediaCleanup {
    root: PathBuf,
}

impl DirectoryMediaCleanup {
    /// `root` is the directory `frames.media_path` is relative to.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Joins `relative` onto the root when the path cannot escape it.
    #[must_use]
    pub fn resolve(&self, relative: &str) -> Option<PathBuf> {
        safe_join(&self.root, relative)
    }
}

impl MediaCleanup for DirectoryMediaCleanup {
    fn remove(&self, relative: &str) -> bool {
        let Some(path) = safe_join(&self.root, relative) else {
            return false;
        };
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => false,
            Ok(meta) if meta.is_file() => fs::remove_file(&path).is_ok(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
            Ok(_) | Err(_) => false,
        }
    }

    fn stored_bytes(&self) -> u64 {
        directory_bytes(&self.root)
    }
}

fn safe_join(root: &Path, relative: &str) -> Option<PathBuf> {
    if relative.is_empty() || relative.contains('\0') {
        return None;
    }
    let rel = Path::new(relative);
    if rel.is_absolute() {
        return None;
    }
    let escapes = rel.components().any(|component| {
        matches!(component, Component::ParentDir | Component::RootDir | Component::Prefix(_))
    });
    if escapes {
        return None;
    }
    Some(root.join(rel))
}

/// Deletes regular files under `root` whose relative path is not in `known`.
///
/// Symlinks are left in place. `known` entries are the `frames.media_path` values.
/// The return value is how many files were removed.
#[must_use]
pub fn sweep_orphan_files(root: &Path, known: &[String]) -> u64 {
    let known: std::collections::HashSet<&str> = known.iter().map(String::as_str).collect();
    let mut removed = 0_u64;
    sweep_dir(root, root, &known, &mut removed);
    removed
}

fn sweep_dir(root: &Path, dir: &Path, known: &std::collections::HashSet<&str>, removed: &mut u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            sweep_dir(root, &path, known, removed);
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let Some(relative) = relative_to(root, &path) else {
            continue;
        };
        if known.contains(relative.as_str()) {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            *removed = removed.saturating_add(1);
        }
    }
}

fn relative_to(root: &Path, path: &Path) -> Option<String> {
    let stripped = path.strip_prefix(root).ok()?;
    let mut out = String::new();
    for component in stripped.components() {
        let Component::Normal(part) = component else {
            return None;
        };
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(&part.to_string_lossy());
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn directory_bytes(root: &Path) -> u64 {
    let mut total = 0_u64;
    walk(root, &mut total);
    total
}

fn walk(dir: &Path, total: &mut u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            *total = total.saturating_add(meta.len());
        } else if meta.is_dir() {
            walk(&entry.path(), total);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{safe_join, DirectoryMediaCleanup, MediaCleanup};

    #[test]
    fn escaped_paths_are_refused_and_a_file_is_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cleanup = DirectoryMediaCleanup::new(dir.path());
        assert!(cleanup.resolve("../secret").is_none());
        assert!(cleanup.resolve("/etc/passwd").is_none());
        assert!(!cleanup.remove("../secret"));
        let file = dir.path().join("shot.bin");
        std::fs::write(&file, b"cipher").expect("write");
        assert!(cleanup.stored_bytes() >= 6);
        assert!(cleanup.remove("shot.bin"));
        assert!(!file.exists());
        assert!(cleanup.remove("shot.bin"));
        let nested = dir.path().join("day");
        std::fs::create_dir(&nested).expect("dir");
        std::fs::write(nested.join("a.bin"), b"xx").expect("write");
        assert!(safe_join(dir.path(), "day/a.bin").is_some());
        assert!(cleanup.remove("day/a.bin"));
    }

    #[test]
    fn sweep_removes_planted_files_and_keeps_known_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let nested = dir.path().join("2026/12/09/4");
        std::fs::create_dir_all(&nested).expect("dir");
        let kept = nested.join("7.asm");
        let orphan = nested.join("9.asm");
        std::fs::write(&kept, b"cipher").expect("kept");
        std::fs::write(&orphan, b"orphan").expect("orphan");
        let known = ["2026/12/09/4/7.asm".to_owned()];
        assert_eq!(super::sweep_orphan_files(dir.path(), &known), 1);
        assert!(kept.exists());
        assert!(!orphan.exists());
    }
}
