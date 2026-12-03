use std::collections::HashMap;
use std::fs;

use pilot_proto::message::ProcEntry;

use crate::errors::HandlerError;

#[cfg(target_os = "linux")]
pub fn list() -> Result<Vec<ProcEntry>, HandlerError> {
    if !std::path::Path::new("/proc").is_dir() {
        return Err(HandlerError::unsupported("/proc is not available"));
    }
    let uptime = fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
        .unwrap_or(1.0)
        .max(1.0);
    let users = users();

    let mut entries = Vec::new();
    let proc_dir = fs::read_dir("/proc").map_err(|e| HandlerError::internal(e.to_string()))?;
    for entry in proc_dir.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let Some(mut proc) = read_proc(pid, uptime, &users) else {
            continue;
        };
        proc.command = read_cmdline(pid).unwrap_or(proc.command);
        entries.push(proc);
    }
    entries.sort_by_key(|p| p.pid);
    Ok(entries)
}

#[cfg(not(target_os = "linux"))]
pub fn list() -> Result<Vec<ProcEntry>, HandlerError> {
    Err(HandlerError::unsupported(
        "process listing requires Linux /proc",
    ))
}

#[cfg(target_os = "linux")]
fn read_proc(pid: i32, uptime: f64, users: &HashMap<u32, String>) -> Option<ProcEntry> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let lparen = stat.find('(')?;
    let rparen = stat.rfind(')')?;
    let comm = &stat[lparen + 1..rparen];
    let rest: Vec<&str> = stat[rparen + 1..].split_whitespace().collect();
    if rest.len() < 22 {
        return None;
    }
    let ppid = rest[1].parse().ok()?;
    let utime: u64 = rest[11].parse().ok()?;
    let stime: u64 = rest[12].parse().ok()?;
    let rss_pages: u64 = rest[21].parse().ok()?;

    let uid = read_uid(pid).unwrap_or(0);
    // USER_HZ is 100 on Linux; page size is assumed to be 4096. Both are
    // approximations, documented in DESIGN.md.
    let cpu_percent = ((utime + stime) as f64 / 100.0) / uptime * 100.0;

    Some(ProcEntry {
        pid,
        ppid,
        user: users.get(&uid).cloned().unwrap_or_else(|| uid.to_string()),
        state: state_name(rest[0]),
        cpu_percent: (cpu_percent * 10.0).round() / 10.0,
        rss_bytes: rss_pages * 4096,
        command: comm.to_string(),
    })
}

#[cfg(target_os = "linux")]
fn read_uid(pid: i32) -> Option<u32> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn read_cmdline(pid: i32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let command = raw
        .split(|b| *b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).to_string())
        .collect::<Vec<_>>()
        .join(" ");
    if command.is_empty() {
        None
    } else {
        Some(command)
    }
}

#[cfg(target_os = "linux")]
fn users() -> HashMap<u32, String> {
    let mut users = HashMap::new();
    if let Ok(passwd) = fs::read_to_string("/etc/passwd") {
        for line in passwd.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 3 {
                if let Ok(uid) = parts[2].parse::<u32>() {
                    users.insert(uid, parts[0].to_string());
                }
            }
        }
    }
    users
}

#[cfg(target_os = "linux")]
fn state_name(state: &str) -> String {
    let name = match state {
        "R" => "running",
        "S" => "sleeping",
        "D" => "disk-sleep",
        "Z" => "zombie",
        "T" => "stopped",
        "t" => "tracing",
        "I" => "idle",
        "X" => "dead",
        _ => return state.to_string(),
    };
    name.to_string()
}

pub fn kill(pid: i32, signal: &str) -> Result<(), HandlerError> {
    if pid <= 1 {
        return Err(HandlerError::forbidden(
            "refusing to signal pid 1 or an invalid pid",
        ));
    }
    #[cfg(unix)]
    {
        use nix::sys::signal::{kill as nix_kill, Signal};
        use nix::unistd::Pid;
        let sig = match signal.to_ascii_uppercase().trim_start_matches("SIG") {
            "TERM" => Signal::SIGTERM,
            "KILL" => Signal::SIGKILL,
            "INT" => Signal::SIGINT,
            "HUP" => Signal::SIGHUP,
            other => {
                return Err(HandlerError::invalid(format!(
                    "unsupported signal {other}; use TERM, KILL or INT"
                )))
            }
        };
        nix_kill(Pid::from_raw(pid), sig).map_err(|err| match err {
            nix::errno::Errno::ESRCH => HandlerError::not_found(format!("no such process {pid}")),
            nix::errno::Errno::EPERM => {
                HandlerError::forbidden(format!("permission denied signalling process {pid}"))
            }
            other => HandlerError::internal(format!("kill {pid}: {other}")),
        })?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, signal);
        Err(HandlerError::unsupported(
            "signalling processes requires a Unix host",
        ))
    }
}
