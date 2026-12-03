use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use pilot_proto::message::{FsEntry, FsListing, FsReadResult, FsStatResult};
use pilot_proto::MAX_FILE_READ;

use crate::errors::HandlerError;

/// Canonicalizes paths and confines them to the configured roots. Rejects
/// `..` components outright and follows symlinks before the root check, so a
/// symlink inside a root cannot read outside it.
pub struct FileGuard<'a> {
    roots: &'a [PathBuf],
}

impl<'a> FileGuard<'a> {
    pub fn new(roots: &'a [PathBuf]) -> Self {
        Self { roots }
    }

    fn absolutize(&self, path: &str) -> Result<PathBuf, HandlerError> {
        if path.trim().is_empty() {
            return Err(HandlerError::invalid("path must not be empty"));
        }
        let path = PathBuf::from(path);
        if path.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(HandlerError::forbidden("path must not contain '..'"));
        }
        if path.is_absolute() {
            return Ok(path);
        }
        let root = self
            .roots
            .first()
            .ok_or_else(|| HandlerError::forbidden("no file roots are configured"))?;
        Ok(root.join(path))
    }

    fn check_inside(&self, path: &Path) -> Result<(), HandlerError> {
        if self.roots.iter().any(|root| path.starts_with(root)) {
            Ok(())
        } else {
            Err(HandlerError::forbidden(format!(
                "path {} is outside the configured file roots",
                path.display()
            )))
        }
    }

    /// Resolve a path that must already exist.
    pub fn resolve_existing(&self, path: &str) -> Result<PathBuf, HandlerError> {
        let abs = self.absolutize(path)?;
        let canonical = abs
            .canonicalize()
            .map_err(|err| HandlerError::not_found(format!("{}: {err}", abs.display())))?;
        self.check_inside(&canonical)?;
        Ok(canonical)
    }

    /// Resolve a destination that may not exist yet. The nearest existing
    /// ancestor is canonicalized (catching symlink escapes) and the remaining
    /// components are appended.
    pub fn resolve_new(&self, path: &str) -> Result<PathBuf, HandlerError> {
        let abs = self.absolutize(path)?;
        if abs.exists() {
            return self.resolve_existing(path);
        }
        let mut ancestor = abs.as_path();
        let mut missing: Vec<std::ffi::OsString> = Vec::new();
        loop {
            if ancestor.exists() {
                break;
            }
            let name = ancestor
                .file_name()
                .ok_or_else(|| HandlerError::invalid("path has no file name"))?;
            missing.push(name.to_os_string());
            ancestor = ancestor
                .parent()
                .ok_or_else(|| HandlerError::invalid("path has no existing ancestor"))?;
        }
        let canonical = ancestor
            .canonicalize()
            .map_err(|err| HandlerError::not_found(format!("{}: {err}", ancestor.display())))?;
        self.check_inside(&canonical)?;
        let mut result = canonical;
        for name in missing.iter().rev() {
            result.push(name);
        }
        for root in self.roots {
            if result.as_path() == root.as_path() {
                return Err(HandlerError::forbidden(
                    "refusing to operate on a file root",
                ));
            }
        }
        Ok(result)
    }

    fn ensure_not_root(&self, path: &Path) -> Result<(), HandlerError> {
        if self.roots.iter().any(|root| root.as_path() == path) {
            return Err(HandlerError::forbidden("refusing to modify a file root"));
        }
        Ok(())
    }
}

fn entry_kind(metadata: &fs::Metadata) -> &'static str {
    if metadata.is_dir() {
        "dir"
    } else if metadata.is_file() {
        "file"
    } else if metadata.file_type().is_symlink() {
        "symlink"
    } else {
        "other"
    }
}

fn mtime_secs(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn mode_of(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode()
}

#[cfg(not(unix))]
fn mode_of(_metadata: &fs::Metadata) -> u32 {
    0
}

fn io_err(context: &str, err: std::io::Error) -> HandlerError {
    let code = match err.kind() {
        std::io::ErrorKind::NotFound => "not_found",
        std::io::ErrorKind::PermissionDenied => "forbidden",
        std::io::ErrorKind::AlreadyExists => "already_exists",
        _ => "internal",
    };
    HandlerError::new(code, format!("{context}: {err}"))
}

pub fn list(roots: &[PathBuf], path: &str, show_hidden: bool) -> Result<FsListing, HandlerError> {
    let guard = FileGuard::new(roots);
    let dir = guard.resolve_existing(path)?;
    let metadata = fs::metadata(&dir).map_err(|e| io_err("stat directory", e))?;
    if !metadata.is_dir() {
        return Err(HandlerError::invalid(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    let mut entries = Vec::new();
    let read_dir = fs::read_dir(&dir).map_err(|e| io_err("read directory", e))?;
    for entry in read_dir {
        let entry = entry.map_err(|e| io_err("read directory entry", e))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let entry_path = dir.join(&name);
        let metadata = match fs::symlink_metadata(&entry_path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        entries.push(FsEntry {
            name,
            path: entry_path.display().to_string(),
            kind: entry_kind(&metadata).to_string(),
            size: metadata.len(),
            mtime: mtime_secs(&metadata),
            mode: mode_of(&metadata),
        });
    }
    entries.sort_by(|a, b| {
        let a_dir = a.kind == "dir";
        let b_dir = b.kind == "dir";
        b_dir
            .cmp(&a_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(FsListing {
        path: dir.display().to_string(),
        entries,
    })
}

pub fn read(
    roots: &[PathBuf],
    path: &str,
    max_bytes: Option<u64>,
    offset: Option<u64>,
) -> Result<FsReadResult, HandlerError> {
    let guard = FileGuard::new(roots);
    let file_path = guard.resolve_existing(path)?;
    let metadata = fs::metadata(&file_path).map_err(|e| io_err("stat file", e))?;
    if !metadata.is_file() {
        return Err(HandlerError::invalid(format!(
            "{} is not a regular file",
            file_path.display()
        )));
    }
    let total = metadata.len();
    let offset = offset.unwrap_or(0).min(total);
    let limit = max_bytes.unwrap_or(MAX_FILE_READ).min(MAX_FILE_READ);
    let mut file = fs::File::open(&file_path).map_err(|e| io_err("open file", e))?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| io_err("seek file", e))?;
    let mut data = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(limit)
        .read_to_end(&mut data)
        .map_err(|e| io_err("read file", e))?;
    let end = offset + data.len() as u64;
    let truncated = end < total;
    let encoding = if std::str::from_utf8(&data).is_ok() {
        "text"
    } else {
        "binary"
    };
    Ok(FsReadResult {
        path: file_path.display().to_string(),
        data_b64: B64.encode(&data),
        encoding: encoding.to_string(),
        size: total,
        offset,
        eof: end >= total,
        truncated,
    })
}

pub fn write(
    roots: &[PathBuf],
    path: &str,
    data_b64: &str,
    append: bool,
) -> Result<FsStatResult, HandlerError> {
    let data = B64
        .decode(data_b64)
        .map_err(|e| HandlerError::invalid(format!("data is not valid base64: {e}")))?;
    if data.len() as u64 > MAX_FILE_READ {
        return Err(HandlerError::invalid(format!(
            "write exceeds the {} byte limit",
            MAX_FILE_READ
        )));
    }
    let guard = FileGuard::new(roots);
    let target = guard.resolve_new(path)?;
    guard.ensure_not_root(&target)?;
    let parent = target
        .parent()
        .ok_or_else(|| HandlerError::invalid("path has no parent directory"))?;
    if !parent.is_dir() {
        return Err(HandlerError::not_found(format!(
            "parent directory {} does not exist",
            parent.display()
        )));
    }

    if append {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&target)
            .map_err(|e| io_err("open file for append", e))?;
        file.write_all(&data)
            .map_err(|e| io_err("append file", e))?;
        file.flush().map_err(|e| io_err("flush file", e))?;
    } else {
        // Atomic: temp file in the same directory, then rename over the target.
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = parent.join(format!(".pilot-tmp-{pid}-{nanos}"));
        fs::write(&tmp, &data).map_err(|e| io_err("write temporary file", e))?;
        if let Err(err) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(io_err("rename temporary file", err));
        }
    }

    let metadata = fs::metadata(&target).map_err(|e| io_err("stat written file", e))?;
    Ok(FsStatResult {
        path: target.display().to_string(),
        kind: entry_kind(&metadata).to_string(),
        size: metadata.len(),
        mtime: mtime_secs(&metadata),
        mode: mode_of(&metadata),
        target: None,
    })
}

pub fn mkdir(roots: &[PathBuf], path: &str, recursive: bool) -> Result<FsStatResult, HandlerError> {
    let guard = FileGuard::new(roots);
    let target = guard.resolve_new(path)?;
    guard.ensure_not_root(&target)?;
    if recursive {
        fs::create_dir_all(&target).map_err(|e| io_err("create directory", e))?;
    } else {
        fs::create_dir(&target).map_err(|e| io_err("create directory", e))?;
    }
    let metadata = fs::metadata(&target).map_err(|e| io_err("stat directory", e))?;
    Ok(FsStatResult {
        path: target.display().to_string(),
        kind: entry_kind(&metadata).to_string(),
        size: 0,
        mtime: mtime_secs(&metadata),
        mode: mode_of(&metadata),
        target: None,
    })
}

pub fn rename(roots: &[PathBuf], from: &str, to: &str) -> Result<FsStatResult, HandlerError> {
    let guard = FileGuard::new(roots);
    let source = guard.resolve_existing(from)?;
    guard.ensure_not_root(&source)?;
    let dest = guard.resolve_new(to)?;
    guard.ensure_not_root(&dest)?;
    fs::rename(&source, &dest).map_err(|e| io_err("rename", e))?;
    let metadata = fs::metadata(&dest).map_err(|e| io_err("stat renamed path", e))?;
    Ok(FsStatResult {
        path: dest.display().to_string(),
        kind: entry_kind(&metadata).to_string(),
        size: metadata.len(),
        mtime: mtime_secs(&metadata),
        mode: mode_of(&metadata),
        target: None,
    })
}

pub fn delete(roots: &[PathBuf], path: &str, recursive: bool) -> Result<(), HandlerError> {
    let guard = FileGuard::new(roots);
    let target = guard.resolve_existing(path)?;
    guard.ensure_not_root(&target)?;
    let metadata = fs::symlink_metadata(&target).map_err(|e| io_err("stat path", e))?;
    if metadata.is_dir() {
        if recursive {
            fs::remove_dir_all(&target).map_err(|e| io_err("remove directory", e))
        } else {
            fs::remove_dir(&target).map_err(|e| io_err("remove directory", e))
        }
    } else {
        fs::remove_file(&target).map_err(|e| io_err("remove file", e))
    }
}

pub fn stat(roots: &[PathBuf], path: &str) -> Result<FsStatResult, HandlerError> {
    let guard = FileGuard::new(roots);
    let target = guard.resolve_existing(path)?;
    let metadata = fs::symlink_metadata(&target).map_err(|e| io_err("stat path", e))?;
    Ok(FsStatResult {
        path: target.display().to_string(),
        kind: entry_kind(&metadata).to_string(),
        size: metadata.len(),
        mtime: mtime_secs(&metadata),
        mode: mode_of(&metadata),
        target: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, Vec<PathBuf>) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("a.txt"), b"hello").unwrap();
        (dir, vec![root])
    }

    #[test]
    fn rejects_parent_dir_escape() {
        let (_dir, roots) = setup();
        let guard = FileGuard::new(&roots);
        assert!(guard.resolve_existing("../etc/passwd").is_err());
        assert!(guard.resolve_existing("/etc/passwd").is_err());
        assert!(guard.resolve_new("../escape").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() {
        let (_dir, roots) = setup();
        std::os::unix::fs::symlink("/etc", roots[0].join("outside")).unwrap();
        let guard = FileGuard::new(&roots);
        let err = guard.resolve_existing("outside/passwd").unwrap_err();
        assert!(err.message.contains("outside the configured file roots"));
    }

    #[test]
    fn read_write_list_roundtrip() {
        let (_dir, roots) = setup();
        let listing = list(&roots, roots[0].to_str().unwrap(), true).unwrap();
        assert!(listing.entries.iter().any(|e| e.name == "a.txt"));
        let first = read(&roots, "a.txt", None, None).unwrap();
        assert_eq!(first.encoding, "text");
        assert_eq!(B64.decode(&first.data_b64).unwrap(), b"hello");

        write(&roots, "sub/new.txt", &B64.encode(b"world"), false).unwrap();
        let second = read(&roots, "sub/new.txt", None, None).unwrap();
        assert_eq!(B64.decode(&second.data_b64).unwrap(), b"world");
        write(&roots, "sub/new.txt", &B64.encode(b"!"), true).unwrap();
        let third = read(&roots, "sub/new.txt", None, None).unwrap();
        assert_eq!(B64.decode(&third.data_b64).unwrap(), b"world!");

        rename(&roots, "sub/new.txt", "sub/renamed.txt").unwrap();
        assert!(read(&roots, "sub/renamed.txt", None, None).is_ok());
        delete(&roots, "sub/renamed.txt", false).unwrap();
        assert!(read(&roots, "sub/renamed.txt", None, None).is_err());
    }

    #[test]
    fn read_offset_chunks() {
        let (_dir, roots) = setup();
        let first = read(&roots, "a.txt", Some(2), Some(0)).unwrap();
        assert_eq!(B64.decode(&first.data_b64).unwrap(), b"he");
        assert!(!first.eof);
        assert!(first.truncated);
        let second = read(&roots, "a.txt", Some(8), Some(2)).unwrap();
        assert_eq!(B64.decode(&second.data_b64).unwrap(), b"llo");
        assert!(second.eof);
    }
}
