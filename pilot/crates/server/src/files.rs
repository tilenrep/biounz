use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use pilot_proto::message::{FsEntry, FsListing, FsReadResult, FsStatResult};
use pilot_proto::MAX_FILE_READ;

use crate::errors::HandlerError;

/// Open handles for the configured file roots. On Linux each root is opened
/// once and every operation is anchored to that directory fd with
/// `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)`, so a symlink swapped in
/// after validation cannot escape the root. Other platforms use the
/// canonicalization fallback in `legacy`.
pub struct FileRoots {
    #[cfg(target_os = "linux")]
    roots: Vec<linux::Root>,
    #[cfg(not(target_os = "linux"))]
    roots: Vec<PathBuf>,
}

impl FileRoots {
    pub fn open(paths: &[PathBuf]) -> Self {
        #[cfg(target_os = "linux")]
        {
            let mut roots = Vec::new();
            for path in paths {
                match path.canonicalize() {
                    Ok(canonical) => match linux::Root::open(&canonical) {
                        Ok(root) => roots.push(root),
                        Err(err) => {
                            crate::log_warn!("ignoring file root {}: {err}", canonical.display());
                        }
                    },
                    Err(err) => {
                        crate::log_warn!("ignoring file root {}: {err}", path.display());
                    }
                }
            }
            Self { roots }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let mut roots = Vec::new();
            for path in paths {
                match path.canonicalize() {
                    Ok(canonical) => roots.push(canonical),
                    Err(err) => {
                        crate::log_warn!("ignoring file root {}: {err}", path.display());
                    }
                }
            }
            Self { roots }
        }
    }

    pub fn paths(&self) -> Vec<PathBuf> {
        #[cfg(target_os = "linux")]
        {
            self.roots.iter().map(|root| root.path.clone()).collect()
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.roots.clone()
        }
    }

    pub fn open_read(&self, path: &str) -> Result<fs::File, HandlerError> {
        #[cfg(target_os = "linux")]
        {
            linux::open_read(&self.roots, path)
        }
        #[cfg(not(target_os = "linux"))]
        {
            legacy::open_read(&self.roots, path)
        }
    }
}

pub fn list(roots: &FileRoots, path: &str, show_hidden: bool) -> Result<FsListing, HandlerError> {
    #[cfg(target_os = "linux")]
    {
        linux::list(&roots.roots, path, show_hidden)
    }
    #[cfg(not(target_os = "linux"))]
    {
        legacy::list(&roots.roots, path, show_hidden)
    }
}

pub fn read(
    roots: &FileRoots,
    path: &str,
    max_bytes: Option<u64>,
    offset: Option<u64>,
) -> Result<FsReadResult, HandlerError> {
    #[cfg(target_os = "linux")]
    {
        linux::read(&roots.roots, path, max_bytes, offset)
    }
    #[cfg(not(target_os = "linux"))]
    {
        legacy::read(&roots.roots, path, max_bytes, offset)
    }
}

pub fn write(
    roots: &FileRoots,
    path: &str,
    data_b64: &str,
    append: bool,
) -> Result<FsStatResult, HandlerError> {
    #[cfg(target_os = "linux")]
    {
        linux::write(&roots.roots, path, data_b64, append)
    }
    #[cfg(not(target_os = "linux"))]
    {
        legacy::write(&roots.roots, path, data_b64, append)
    }
}

pub fn mkdir(roots: &FileRoots, path: &str, recursive: bool) -> Result<FsStatResult, HandlerError> {
    #[cfg(target_os = "linux")]
    {
        linux::mkdir(&roots.roots, path, recursive)
    }
    #[cfg(not(target_os = "linux"))]
    {
        legacy::mkdir(&roots.roots, path, recursive)
    }
}

pub fn rename(roots: &FileRoots, from: &str, to: &str) -> Result<FsStatResult, HandlerError> {
    #[cfg(target_os = "linux")]
    {
        linux::rename(&roots.roots, from, to)
    }
    #[cfg(not(target_os = "linux"))]
    {
        legacy::rename(&roots.roots, from, to)
    }
}

pub fn delete(roots: &FileRoots, path: &str, recursive: bool) -> Result<(), HandlerError> {
    #[cfg(target_os = "linux")]
    {
        linux::delete(&roots.roots, path, recursive)
    }
    #[cfg(not(target_os = "linux"))]
    {
        legacy::delete(&roots.roots, path, recursive)
    }
}

pub fn stat(roots: &FileRoots, path: &str) -> Result<FsStatResult, HandlerError> {
    #[cfg(target_os = "linux")]
    {
        linux::stat(&roots.roots, path)
    }
    #[cfg(not(target_os = "linux"))]
    {
        legacy::stat(&roots.roots, path)
    }
}

#[cfg(target_os = "linux")]
#[path = "files/linux.rs"]
mod linux;

#[cfg(not(target_os = "linux"))]
#[path = "files/legacy.rs"]
mod legacy;

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, FileRoots) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("a.txt"), b"hello").unwrap();
        let roots = FileRoots::open(&[root]);
        (dir, roots)
    }

    #[test]
    fn rejects_parent_dir_escape() {
        let (_dir, roots) = setup();
        assert!(read(&roots, "../etc/passwd", None, None).is_err());
        assert!(read(&roots, "/etc/passwd", None, None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape_and_late_symlink_swap() {
        let (_dir, roots) = setup();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"outside").unwrap();
        let root = roots.paths()[0].clone();
        std::os::unix::fs::symlink(outside.path(), root.join("outside")).unwrap();
        let err = read(&roots, "outside/secret", None, None).unwrap_err();
        assert_eq!(err.code, "forbidden");

        std::os::unix::fs::symlink(outside.path().join("secret"), root.join("link")).unwrap();
        let err = read(&roots, "link", None, None).unwrap_err();
        assert_eq!(err.code, "forbidden");
    }

    #[test]
    fn read_write_list_roundtrip() {
        let (_dir, roots) = setup();
        let root = roots.paths()[0].display().to_string();
        let listing = list(&roots, &root, true).unwrap();
        assert!(listing.entries.iter().any(|e| e.name == "a.txt"));
        let first = read(&roots, "a.txt", None, None).unwrap();
        assert_eq!(B64.decode(&first.data_b64).unwrap(), b"hello");
        write(&roots, "sub/new.txt", &B64.encode(b"world"), false).unwrap();
        let second = read(&roots, "sub/new.txt", None, None).unwrap();
        assert_eq!(B64.decode(&second.data_b64).unwrap(), b"world");
        write(&roots, "sub/new.txt", &B64.encode(b"!"), true).unwrap();
        let third = read(&roots, "sub/new.txt", None, None).unwrap();
        assert_eq!(B64.decode(&third.data_b64).unwrap(), b"world!");
        mkdir(&roots, "sub/deep", true).unwrap();
        rename(&roots, "sub/new.txt", "sub/renamed.txt").unwrap();
        delete(&roots, "sub/renamed.txt", false).unwrap();
        delete(&roots, "sub/deep", true).unwrap();
    }
}
