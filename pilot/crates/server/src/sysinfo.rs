use std::fs;

use pilot_proto::message::{DiskUsage, SysInfo};

use crate::context::ServerContext;

pub fn collect(ctx: &ServerContext) -> SysInfo {
    let mut info = SysInfo {
        hostname: hostname(),
        os: os_name(),
        arch: std::env::consts::ARCH.to_string(),
        kernel: kernel_version(),
        ..SysInfo::default()
    };
    if let Some((uptime, load)) = uptime_and_load() {
        info.uptime_secs = uptime;
        info.load_avg = load;
    }
    info.cpu_count = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    if let Some((total, available)) = memory() {
        info.memory_total_kb = total;
        info.memory_available_kb = available;
    }
    info.disks = disk_usage(&ctx.roots);
    info
}

fn hostname() -> String {
    #[cfg(target_os = "linux")]
    if let Ok(name) = fs::read_to_string("/proc/sys/kernel/hostname") {
        let name = name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "unknown".to_string())
}

fn os_name() -> String {
    #[cfg(target_os = "linux")]
    if let Ok(text) = fs::read_to_string("/etc/os-release") {
        for line in text.lines() {
            if let Some(value) = line.strip_prefix("PRETTY_NAME=") {
                return value.trim_matches('"').to_string();
            }
        }
    }
    std::env::consts::OS.to_string()
}

fn kernel_version() -> String {
    #[cfg(target_os = "linux")]
    if let Ok(text) = fs::read_to_string("/proc/sys/kernel/osrelease") {
        let text = text.trim();
        if !text.is_empty() {
            return text.to_string();
        }
    }
    "unknown".to_string()
}

#[cfg(target_os = "linux")]
fn uptime_and_load() -> Option<(u64, [f64; 3])> {
    let uptime = fs::read_to_string("/proc/uptime").ok()?;
    let secs = uptime.split_whitespace().next()?.parse::<f64>().ok()?;
    let load = fs::read_to_string("/proc/loadavg").ok()?;
    let mut parts = load.split_whitespace();
    let one = parts.next()?.parse().ok()?;
    let five = parts.next()?.parse().ok()?;
    let fifteen = parts.next()?.parse().ok()?;
    Some((secs as u64, [one, five, fifteen]))
}

#[cfg(not(target_os = "linux"))]
fn uptime_and_load() -> Option<(u64, [f64; 3])> {
    None
}

#[cfg(target_os = "linux")]
fn memory() -> Option<(u64, u64)> {
    let text = fs::read_to_string("/proc/meminfo").ok()?;
    let mut total = None;
    let mut available = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = rest.split_whitespace().next()?.parse().ok();
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            available = rest.split_whitespace().next()?.parse().ok();
        }
    }
    Some((total?, available.unwrap_or(0)))
}

#[cfg(not(target_os = "linux"))]
fn memory() -> Option<(u64, u64)> {
    None
}

#[cfg(unix)]
fn disk_usage(roots: &[std::path::PathBuf]) -> Vec<DiskUsage> {
    use nix::sys::statvfs::statvfs;
    roots
        .iter()
        .filter_map(|root| {
            let stat = statvfs(root).ok()?;
            let block = stat.block_size();
            let total = stat.blocks().saturating_mul(block);
            let available = stat.blocks_available().saturating_mul(block);
            let used_percent = if total == 0 {
                0
            } else {
                (((total - available) as f64 / total as f64) * 100.0).round() as u8
            };
            Some(DiskUsage {
                path: root.display().to_string(),
                total_bytes: total,
                available_bytes: available,
                used_percent,
            })
        })
        .collect()
}

#[cfg(not(unix))]
fn disk_usage(_roots: &[std::path::PathBuf]) -> Vec<DiskUsage> {
    Vec::new()
}
