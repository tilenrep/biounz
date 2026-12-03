use super::*;
use std::ffi::{OsStr, OsString};
use std::os::fd::OwnedFd;

use rustix::fs::{
    fstat, mkdirat, openat, openat2, renameat, statat, unlinkat, AtFlags, Dir, FileType, Mode,
    OFlags, ResolveFlags, Stat,
};
use rustix::io::Errno;

pub struct Root {
    pub path: PathBuf,
    pub fd: OwnedFd,
}

impl Root {
    pub fn open(path: &Path) -> Result<Self, Errno> {
        let fd = rustix::fs::open(
            path,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self {
            path: path.to_path_buf(),
            fd,
        })
    }
}

fn resolve() -> ResolveFlags {
    ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS
}

fn map_err(context: &str, err: Errno) -> HandlerError {
    let code = match err {
        Errno::NOENT | Errno::NOTDIR => "not_found",
        Errno::ACCESS | Errno::PERM => "forbidden",
        Errno::EXIST => "already_exists",
        Errno::XDEV | Errno::LOOP => "forbidden",
        Errno::NOSYS => "unsupported",
        _ => "internal",
    };
    HandlerError::new(code, format!("{context}: {err}"))
}

/// Normalize lexically: reject `..`, drop `.`; relative paths are resolved
/// against the first configured root.
fn normalize(roots: &[Root], path: &str) -> Result<PathBuf, HandlerError> {
    if path.trim().is_empty() {
        return Err(HandlerError::invalid("path must not be empty"));
    }
    let raw = Path::new(path);
    let mut normalized = if raw.is_absolute() {
        PathBuf::from("/")
    } else {
        roots
            .first()
            .ok_or_else(|| HandlerError::forbidden("no file roots are configured"))?
            .path
            .clone()
    };
    for component in raw.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                return Err(HandlerError::forbidden("path must not contain '..'"))
            }
            Component::Normal(name) => normalized.push(name),
            Component::Prefix(_) => return Err(HandlerError::invalid("unsupported path prefix")),
        }
    }
    Ok(normalized)
}

fn locate<'a>(roots: &'a [Root], path: &str) -> Result<(&'a Root, PathBuf), HandlerError> {
    let normalized = normalize(roots, path)?;
    let mut best: Option<(&Root, PathBuf)> = None;
    for root in roots {
        let rel = if normalized == root.path {
            PathBuf::new()
        } else if let Ok(rel) = normalized.strip_prefix(&root.path) {
            rel.to_path_buf()
        } else {
            continue;
        };
        let better = best
            .as_ref()
            .map(|(current, _)| root.path.as_os_str().len() > current.path.as_os_str().len())
            .unwrap_or(true);
        if better {
            best = Some((root, rel));
        }
    }
    best.ok_or_else(|| {
        HandlerError::forbidden(format!(
            "path {} is outside the configured file roots",
            normalized.display()
        ))
    })
}

fn open_rel(root: &Root, rel: &Path, flags: OFlags, mode: Mode) -> Result<OwnedFd, HandlerError> {
    let path = if rel.as_os_str().is_empty() {
        OsStr::new(".")
    } else {
        rel.as_os_str()
    };
    openat2(&root.fd, path, flags | OFlags::CLOEXEC, mode, resolve())
        .map_err(|err| map_err("open", err))
}

fn parent_name(rel: &Path) -> Result<(PathBuf, OsString), HandlerError> {
    if rel.as_os_str().is_empty() {
        return Err(HandlerError::forbidden("refusing to modify a file root"));
    }
    let name = rel
        .file_name()
        .ok_or_else(|| HandlerError::invalid("path has no file name"))?
        .to_os_string();
    let parent = rel.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
    Ok((parent, name))
}

fn kind_of(stat: &Stat) -> &'static str {
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => "dir",
        FileType::RegularFile => "file",
        FileType::Symlink => "symlink",
        _ => "other",
    }
}

fn stat_result(path: String, stat: &Stat) -> FsStatResult {
    FsStatResult {
        path,
        kind: kind_of(stat).to_string(),
        size: stat.st_size.max(0) as u64,
        mtime: stat.st_mtime,
        mode: stat.st_mode,
        target: None,
    }
}

fn stat_at(dir: &OwnedFd, name: &OsStr, flags: AtFlags) -> Result<Stat, HandlerError> {
    statat(dir, name, flags).map_err(|err| map_err("stat", err))
}

pub fn list(roots: &[Root], path: &str, show_hidden: bool) -> Result<FsListing, HandlerError> {
    let (root, rel) = locate(roots, path)?;
    let fd = open_rel(
        root,
        &rel,
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
    )?;
    let dir = Dir::read_from(&fd).map_err(|err| map_err("read directory", err))?;
    let base = root.path.join(&rel);
    let mut entries = Vec::new();
    for entry in dir {
        let entry = entry.map_err(|err| map_err("read directory entry", err))?;
        let name = String::from_utf8_lossy(entry.file_name().to_bytes()).into_owned();
        if name == "." || name == ".." {
            continue;
        }
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let stat = match stat_at(&fd, OsStr::new(&name), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(_) => continue,
        };
        entries.push(FsEntry {
            name: name.clone(),
            path: base.join(&name).display().to_string(),
            kind: kind_of(&stat).to_string(),
            size: stat.st_size.max(0) as u64,
            mtime: stat.st_mtime,
            mode: stat.st_mode,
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
        path: base.display().to_string(),
        entries,
    })
}

pub fn read(
    roots: &[Root],
    path: &str,
    max_bytes: Option<u64>,
    offset: Option<u64>,
) -> Result<FsReadResult, HandlerError> {
    let (root, rel) = locate(roots, path)?;
    let fd = open_rel(root, &rel, OFlags::RDONLY, Mode::empty())?;
    let stat = fstat(&fd).map_err(|err| map_err("stat file", err))?;
    if kind_of(&stat) != "file" {
        return Err(HandlerError::invalid(format!(
            "{} is not a regular file",
            root.path.join(&rel).display()
        )));
    }
    let total = stat.st_size.max(0) as u64;
    let offset = offset.unwrap_or(0).min(total);
    let limit = max_bytes.unwrap_or(MAX_FILE_READ).min(MAX_FILE_READ);
    let mut file = fs::File::from(fd);
    file.seek(SeekFrom::Start(offset))
        .map_err(|err| HandlerError::internal(format!("seek file: {err}")))?;
    let mut data = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(limit)
        .read_to_end(&mut data)
        .map_err(|err| HandlerError::internal(format!("read file: {err}")))?;
    let end = offset + data.len() as u64;
    let truncated = end < total;
    let encoding = if std::str::from_utf8(&data).is_ok() {
        "text"
    } else {
        "binary"
    };
    Ok(FsReadResult {
        path: root.path.join(&rel).display().to_string(),
        data_b64: B64.encode(&data),
        encoding: encoding.to_string(),
        size: total,
        offset,
        eof: end >= total,
        truncated,
    })
}

pub fn write(
    roots: &[Root],
    path: &str,
    data_b64: &str,
    append: bool,
) -> Result<FsStatResult, HandlerError> {
    let data = B64
        .decode(data_b64)
        .map_err(|err| HandlerError::invalid(format!("data is not valid base64: {err}")))?;
    if data.len() as u64 > MAX_FILE_READ {
        return Err(HandlerError::invalid(format!(
            "write exceeds the {} byte limit",
            MAX_FILE_READ
        )));
    }
    let (root, rel) = locate(roots, path)?;
    let (parent, name) = parent_name(&rel)?;
    let display = root.path.join(&rel).display().to_string();

    if append {
        let fd = open_rel(
            root,
            &rel,
            OFlags::WRONLY | OFlags::CREATE | OFlags::APPEND,
            Mode::from_raw_mode(0o600),
        )?;
        let mut file = fs::File::from(fd);
        file.write_all(&data)
            .map_err(|err| HandlerError::internal(format!("append file: {err}")))?;
        file.flush()
            .map_err(|err| HandlerError::internal(format!("flush file: {err}")))?;
        let stat = fstat(&file).map_err(|err| map_err("stat written file", err))?;
        return Ok(stat_result(display, &stat));
    }

    let parent_fd = open_rel(
        root,
        &parent,
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
    )?;
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp = OsString::from(format!(".pilot-tmp-{pid}-{nanos}"));
    let temp_fd = openat(
        &parent_fd,
        temp.as_os_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|err| map_err("create temporary file", err))?;
    {
        let mut file = fs::File::from(temp_fd);
        file.write_all(&data)
            .map_err(|err| HandlerError::internal(format!("write temporary file: {err}")))?;
        file.flush()
            .map_err(|err| HandlerError::internal(format!("flush temporary file: {err}")))?;
    }
    if let Err(err) = renameat(&parent_fd, temp.as_os_str(), &parent_fd, name.as_os_str()) {
        let _ = unlinkat(&parent_fd, temp.as_os_str(), AtFlags::empty());
        return Err(map_err("rename temporary file", err));
    }
    let stat = stat_at(&parent_fd, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)?;
    Ok(stat_result(display, &stat))
}

pub fn mkdir(roots: &[Root], path: &str, recursive: bool) -> Result<FsStatResult, HandlerError> {
    let (root, rel) = locate(roots, path)?;
    if rel.as_os_str().is_empty() {
        return Err(HandlerError::forbidden("refusing to modify a file root"));
    }
    let display = root.path.join(&rel).display().to_string();
    if !recursive {
        let (parent, name) = parent_name(&rel)?;
        let parent_fd = open_rel(
            root,
            &parent,
            OFlags::RDONLY | OFlags::DIRECTORY,
            Mode::empty(),
        )?;
        mkdirat(&parent_fd, name.as_os_str(), Mode::from_raw_mode(0o755))
            .map_err(|err| map_err("create directory", err))?;
        let stat = stat_at(&parent_fd, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        return Ok(stat_result(display, &stat));
    }

    let mut current = rustix::io::dup(&root.fd).map_err(|err| map_err("dup root", err))?;
    for component in rel.components() {
        let Component::Normal(name) = component else {
            return Err(HandlerError::invalid("invalid directory component"));
        };
        match mkdirat(&current, name, Mode::from_raw_mode(0o755)) {
            Ok(()) => {}
            Err(Errno::EXIST) => {}
            Err(err) => return Err(map_err("create directory", err)),
        }
        current = openat2(
            &current,
            name,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            resolve(),
        )
        .map_err(|err| map_err("open directory", err))?;
    }
    let stat = fstat(&current).map_err(|err| map_err("stat directory", err))?;
    Ok(stat_result(display, &stat))
}

pub fn rename(roots: &[Root], from: &str, to: &str) -> Result<FsStatResult, HandlerError> {
    let (src_root, src_rel) = locate(roots, from)?;
    let (dst_root, dst_rel) = locate(roots, to)?;
    let (src_parent, src_name) = parent_name(&src_rel)?;
    let (dst_parent, dst_name) = parent_name(&dst_rel)?;
    let src_dir = open_rel(
        src_root,
        &src_parent,
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
    )?;
    let dst_dir = open_rel(
        dst_root,
        &dst_parent,
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
    )?;
    stat_at(&src_dir, src_name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)?;
    renameat(
        &src_dir,
        src_name.as_os_str(),
        &dst_dir,
        dst_name.as_os_str(),
    )
    .map_err(|err| map_err("rename", err))?;
    let stat = stat_at(&dst_dir, dst_name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)?;
    Ok(stat_result(
        dst_root.path.join(&dst_rel).display().to_string(),
        &stat,
    ))
}

fn remove_tree(dir: &OwnedFd) -> Result<(), HandlerError> {
    let iter = Dir::read_from(dir).map_err(|err| map_err("read directory", err))?;
    let mut names = Vec::new();
    for entry in iter {
        let entry = entry.map_err(|err| map_err("read directory entry", err))?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        names.push(entry.file_name().to_owned());
    }
    for name in names {
        let stat = statat(dir, name.as_c_str(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|err| map_err("stat", err))?;
        if kind_of(&stat) == "dir" {
            let child = openat2(
                dir,
                name.as_c_str(),
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
                resolve(),
            )
            .map_err(|err| map_err("open directory", err))?;
            remove_tree(&child)?;
            unlinkat(dir, name.as_c_str(), AtFlags::REMOVEDIR)
                .map_err(|err| map_err("remove directory", err))?;
        } else {
            unlinkat(dir, name.as_c_str(), AtFlags::empty())
                .map_err(|err| map_err("remove file", err))?;
        }
    }
    Ok(())
}

pub fn delete(roots: &[Root], path: &str, recursive: bool) -> Result<(), HandlerError> {
    let (root, rel) = locate(roots, path)?;
    let (parent, name) = parent_name(&rel)?;
    let parent_fd = open_rel(
        root,
        &parent,
        OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
    )?;
    let stat = stat_at(&parent_fd, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)?;
    if kind_of(&stat) == "dir" {
        if recursive {
            let dir = openat2(
                &parent_fd,
                name.as_os_str(),
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
                resolve(),
            )
            .map_err(|err| map_err("open directory", err))?;
            remove_tree(&dir)?;
        }
        unlinkat(&parent_fd, name.as_os_str(), AtFlags::REMOVEDIR)
            .map_err(|err| map_err("remove directory", err))?;
    } else {
        unlinkat(&parent_fd, name.as_os_str(), AtFlags::empty())
            .map_err(|err| map_err("remove file", err))?;
    }
    Ok(())
}

pub fn stat(roots: &[Root], path: &str) -> Result<FsStatResult, HandlerError> {
    let (root, rel) = locate(roots, path)?;
    let fd = open_rel(root, &rel, OFlags::PATH, Mode::empty())?;
    let stat = fstat(&fd).map_err(|err| map_err("stat path", err))?;
    Ok(stat_result(
        root.path.join(&rel).display().to_string(),
        &stat,
    ))
}

pub fn open_read(roots: &[Root], path: &str) -> Result<fs::File, HandlerError> {
    let (root, rel) = locate(roots, path)?;
    let fd = open_rel(root, &rel, OFlags::RDONLY, Mode::empty())?;
    let stat = fstat(&fd).map_err(|err| map_err("stat file", err))?;
    if kind_of(&stat) != "file" {
        return Err(HandlerError::invalid(format!(
            "{} is not a regular file",
            root.path.join(&rel).display()
        )));
    }
    Ok(fs::File::from(fd))
}
