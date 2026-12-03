use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use chrono::Utc;
use pilot_proto::message::Msg;
use serde::Serialize;

/// Append-only, one-JSON-line-per-request audit log. Created 0600. Writes are
/// serialized through a mutex so concurrent streams cannot interleave lines.
pub struct AuditLog {
    file: Mutex<File>,
}

#[derive(Serialize)]
pub struct AuditEntry<'a> {
    pub ts: String,
    pub client: &'a str,
    pub request: &'a str,
    pub target: &'a str,
    pub outcome: &'a str,
    pub duration_ms: u128,
}

impl AuditLog {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                create_private_dir(parent)?;
            }
        }
        let mut options = OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        Ok(Self {
            file: Mutex::new(file),
        })
    }

    pub fn record(
        &self,
        client: &str,
        request: &str,
        target: &str,
        outcome: &str,
        duration: Duration,
    ) {
        let entry = AuditEntry {
            ts: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            client,
            request,
            target,
            outcome,
            duration_ms: duration.as_millis(),
        };
        let Ok(mut file) = self.file.lock() else {
            return;
        };
        if serde_json::to_writer(&mut *file, &entry).is_ok() {
            let _ = file.write_all(b"\n");
            let _ = file.flush();
        }
    }
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

/// Human-readable request kind and short target for the audit line.
pub fn describe(msg: &Msg) -> (&'static str, String) {
    match msg {
        Msg::Ping => ("ping", String::new()),
        Msg::SysInfo => ("sys_info", String::new()),
        Msg::Exec { command, cwd } => (
            "exec",
            match cwd {
                Some(cwd) => format!("{cwd} $ {command}"),
                None => command.clone(),
            },
        ),
        Msg::ExecCancel => ("exec_cancel", String::new()),
        Msg::FsList { path, .. } => ("fs_list", path.clone()),
        Msg::FsRead { path, .. } => ("fs_read", path.clone()),
        Msg::FsWrite { path, .. } => ("fs_write", path.clone()),
        Msg::FsMkdir { path, .. } => ("fs_mkdir", path.clone()),
        Msg::FsRename { from, to } => ("fs_rename", format!("{from} -> {to}")),
        Msg::FsDelete { path, .. } => ("fs_delete", path.clone()),
        Msg::FsStat { path } => ("fs_stat", path.clone()),
        Msg::ProcList => ("proc_list", String::new()),
        Msg::ProcKill { pid, signal } => ("proc_kill", format!("{pid} SIG{signal}")),
        Msg::SvcList => ("svc_list", String::new()),
        Msg::SvcAction { unit, action } => ("svc_action", format!("{action} {unit}")),
        Msg::LogsOpen {
            source,
            target,
            follow,
            ..
        } => (
            "logs_open",
            format!(
                "{source}:{} follow={follow}",
                target.as_deref().unwrap_or("")
            ),
        ),
        Msg::LogsClose => ("logs_close", String::new()),
        Msg::ModuledStatus => ("moduled_status", String::new()),
        Msg::ModuledAction { action } => ("moduled_action", action.clone()),
        Msg::Disconnect => ("disconnect", String::new()),
        Msg::Hello { .. } => ("hello", String::new()),
        Msg::Welcome { .. } => ("welcome", String::new()),
        Msg::Ok { .. } => ("ok", String::new()),
        Msg::Err { .. } => ("err", String::new()),
        Msg::Event { .. } => ("event", String::new()),
        Msg::Exit { .. } => ("exit", String::new()),
        Msg::LogLine { .. } => ("log_line", String::new()),
        Msg::End => ("end", String::new()),
    }
}

/// Keep audit target fields short enough for one JSON line.
pub fn short_target(target: &str) -> String {
    const MAX: usize = 200;
    if target.chars().count() <= MAX {
        return target.to_string();
    }
    let mut out: String = target.chars().take(MAX - 1).collect();
    out.push('…');
    out
}
