use std::collections::HashMap;
use std::fs;
use std::sync::Mutex;
use std::time::Instant;

use pilot_proto::message::ProcEntry;

use crate::errors::HandlerError;

/// Per-server process sampler. CPU% is the delta of utime+stime between two
/// `/proc/pid/stat` samples divided by elapsed wall time; the first sample is
/// 0%. RSS uses the runtime page size from `sysconf(_SC_PAGE_SIZE)`.
#[derive(Default)]
pub struct ProcSampler {
    last: Option<Instant>,
    ticks: HashMap<i32, u64>,
}

impl ProcSampler {
    pub fn new() -> Self {
        Self::default()
    }
}

#[cfg(target_os = "linux")]
pub fn list(sampler: &Mutex<ProcSampler>) -> Result<Vec<ProcEntry>, HandlerError> {
    use nix::unistd::{sysconf, SysconfVar};

    if !std::path::Path::new("/proc").is_dir() {
        return Err(HandlerError::unsupported("/proc is not available"));
    }
    let clock_ticks = sysconf(SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .filter(|value| *value > 0)
        .unwrap_or(100) as f64;
    let page_size = sysconf(SysconfVar::PAGE_SIZE)
        .ok()
        .flatten()
        .filter(|value| *value > 0)
        .unwrap_or(4096) as u64;
    let users = users();
    let now = Instant::now();

    let mut sampler = sampler
        .lock()
        .map_err(|_| HandlerError::internal("process sampler mutex poisoned"))?;
    let elapsed = sampler
        .last
        .map(|last| now.duration_since(last).as_secs_f64())
        .unwrap_or(0.0);
    let mut next_ticks = HashMap::new();
    let mut entries = Vec::new();

    let proc_dir = fs::read_dir("/proc").map_err(|e| HandlerError::internal(e.to_string()))?;
    for entry in proc_dir.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let previous = sampler.ticks.get(&pid).copied();
        let Some((mut proc, ticks)) =
            read_proc(pid, &users, previous, elapsed, clock_ticks, page_size)
        else {
            continue;
        };
        proc.command = read_cmdline(pid).unwrap_or(proc.command);
        next_ticks.insert(pid, ticks);
        entries.push(proc);
    }
    entries.sort_by_key(|p| p.pid);
    sampler.ticks = next_ticks;
    sampler.last = Some(now);
    Ok(entries)
}

#[cfg(not(target_os = "linux"))]
pub fn list(_sampler: &Mutex<ProcSampler>) -> Result<Vec<ProcEntry>, HandlerError> {
    Err(HandlerError::unsupported(
        "process listing requires Linux /proc",
    ))
}

#[cfg(target_os = "linux")]
fn read_proc(
    pid: i32,
    users: &HashMap<u32, String>,
    previous_ticks: Option<u64>,
    elapsed_secs: f64,
    clock_ticks: f64,
    page_size: u64,
) -> Option<(ProcEntry, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = parse_stat(&stat)?;
    let current_ticks = fields.utime + fields.stime;
    let cpu = previous_ticks
        .map(|previous| cpu_percent_delta(previous, current_ticks, elapsed_secs, clock_ticks))
        .unwrap_or(0.0);
    let uid = read_uid(pid).unwrap_or(0);
    let entry = ProcEntry {
        pid,
        ppid: fields.ppid,
        user: users.get(&uid).cloned().unwrap_or_else(|| uid.to_string()),
        state: state_name(&fields.state),
        cpu_percent: (cpu * 10.0).round() / 10.0,
        rss_bytes: rss_bytes(fields.rss_pages, page_size),
        command: fields.comm,
    };
    Some((entry, current_ticks))
}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
struct StatFields {
    comm: String,
    state: String,
    ppid: i32,
    utime: u64,
    stime: u64,
    rss_pages: u64,
}

#[cfg(target_os = "linux")]
fn parse_stat(stat: &str) -> Option<StatFields> {
    let lparen = stat.find('(')?;
    let rparen = stat.rfind(')')?;
    let comm = stat[lparen + 1..rparen].to_string();
    let rest: Vec<&str> = stat[rparen + 1..].split_whitespace().collect();
    if rest.len() < 22 {
        return None;
    }
    Some(StatFields {
        comm,
        state: rest[0].to_string(),
        ppid: rest[1].parse().ok()?,
        utime: rest[11].parse().ok()?,
        stime: rest[12].parse().ok()?,
        rss_pages: rest[21].parse().ok()?,
    })
}

#[cfg(target_os = "linux")]
fn cpu_percent_delta(previous: u64, current: u64, elapsed_secs: f64, clock_ticks: f64) -> f64 {
    let delta = current.saturating_sub(previous) as f64;
    let elapsed = elapsed_secs.max(0.001);
    if clock_ticks <= 0.0 {
        return 0.0;
    }
    (delta / clock_ticks / elapsed * 100.0).max(0.0)
}

#[cfg(target_os = "linux")]
fn rss_bytes(pages: u64, page_size: u64) -> u64 {
    pages.saturating_mul(page_size)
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn sample_stat() -> String {
        let mut rest = vec!["0"; 22];
        rest[0] = "S";
        rest[1] = "42";
        rest[11] = "100";
        rest[12] = "50";
        rest[21] = "7";
        format!("123 (my ) proc) {}", rest.join(" "))
    }

    #[test]
    fn parses_stat_with_spaces_and_parens_in_comm() {
        let fields = parse_stat(&sample_stat()).unwrap();
        assert_eq!(fields.comm, "my ) proc");
        assert_eq!(fields.state, "S");
        assert_eq!(fields.ppid, 42);
        assert_eq!(fields.utime, 100);
        assert_eq!(fields.stime, 50);
        assert_eq!(fields.rss_pages, 7);
    }

    #[test]
    fn computes_cpu_delta_not_lifetime_average() {
        assert_eq!(cpu_percent_delta(0, 100, 1.0, 100.0), 100.0);
        assert_eq!(cpu_percent_delta(100, 150, 2.0, 100.0), 25.0);
        assert_eq!(cpu_percent_delta(150, 100, 1.0, 100.0), 0.0);
        assert_eq!(cpu_percent_delta(0, 100, 0.0, 100.0), 100_000.0);
        assert_eq!(cpu_percent_delta(0, 100, 1.0, 0.0), 0.0);
    }

    #[test]
    fn rss_uses_page_size() {
        assert_eq!(rss_bytes(7, 4096), 28_672);
        assert_eq!(rss_bytes(7, 8192), 57_344);
    }
}
