use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::time::Duration;

use pilot_proto::config::ModuledConfig;
use pilot_proto::message::{ModuledActionResult, ModuledModule, ModuledStatusResult};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::errors::HandlerError;

const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const ACTION_TIMEOUT: Duration = Duration::from_secs(15);
const IS_ACTIVE_TIMEOUT: Duration = Duration::from_secs(5);
const OUTPUT_CAP: usize = 1024 * 1024;

/// Query `moduled --check` and (when possible) running state. No database is
/// opened; this only invokes the configured binary and systemctl.
pub async fn status(config: &ModuledConfig) -> Result<ModuledStatusResult, HandlerError> {
    let mut command = Command::new(&config.binary);
    command.arg("--check");
    if let Some(modules) = &config.modules {
        command.arg("--modules").arg(modules);
    }
    if let Some(state) = &config.state {
        command.arg("--state").arg(state);
    }
    let output = run_output(command, CHECK_TIMEOUT, "moduled --check").await?;
    let check_exit = output.status.code().unwrap_or(-1);
    let mut check_output = combine_output(&output);
    let (modules, summary) = parse_check(&check_output);

    let (running, note) = if let Some(service) = &config.service {
        match systemctl_is_active(service).await {
            Ok(running) => (running, None),
            Err(err) => (
                false,
                Some(format!(
                    "systemctl is-active {service} failed: {}",
                    err.message
                )),
            ),
        }
    } else {
        let lock = lock_path(config);
        match lock {
            Some(lock) if lock.exists() => (
                true,
                Some(format!(
                    "note: running detected from lock file {} (best effort; no service configured)",
                    lock.display()
                )),
            ),
            _ => (false, None),
        }
    };
    if let Some(note) = note {
        if !check_output.is_empty() && !check_output.ends_with('\n') {
            check_output.push('\n');
        }
        check_output.push_str(&note);
        check_output = truncate(check_output);
    }

    Ok(ModuledStatusResult {
        running,
        service: config.service.clone(),
        binary: config.binary.clone(),
        check_exit,
        check_output,
        modules,
        summary,
    })
}

/// Start/stop/restart through the configured systemd unit and report the
/// resulting active state. Requires `moduled.service`.
pub async fn action(
    config: &ModuledConfig,
    action: &str,
) -> Result<ModuledActionResult, HandlerError> {
    let action = action.to_ascii_lowercase();
    if !matches!(action.as_str(), "start" | "stop" | "restart") {
        return Err(HandlerError::invalid(format!(
            "unsupported moduled action {action}; use start, stop or restart"
        )));
    }
    let service = config.service.as_deref().ok_or_else(|| {
        HandlerError::unsupported(
            "moduled.service is not configured; lifecycle actions require systemd",
        )
    })?;
    let mut command = Command::new("systemctl");
    command.arg(&action).arg(service);
    let output = run_output(command, ACTION_TIMEOUT, "systemctl moduled action").await?;
    let mut combined = combine_output(&output);
    let running = systemctl_is_active(service).await.unwrap_or(false);
    if !combined.is_empty() && !combined.ends_with('\n') {
        combined.push('\n');
    }
    combined.push_str(&format!("is-active: {running}"));
    Ok(ModuledActionResult {
        action,
        running,
        output: truncate(combined),
    })
}

/// Parse the documented `moduled --check` lines. Unknown lines are retained in
/// the caller's raw `check_output`; this function only extracts modules and the
/// summary.
pub fn parse_check(output: &str) -> (Vec<ModuledModule>, String) {
    let mut modules: Vec<ModuledModule> = Vec::new();
    let mut summary = String::new();
    for line in output.lines() {
        let line = line.trim_end();
        if let Some((name, rest)) = line.split_once(": next ") {
            let (next, last) = match rest.split_once(", last ") {
                Some((next, last)) => {
                    (Some(next.trim().to_string()), Some(last.trim().to_string()))
                }
                None => (Some(rest.trim().to_string()), None),
            };
            upsert(&mut modules, name.trim()).next = next;
            if last.is_some() {
                upsert(&mut modules, name.trim()).last = last;
            }
            continue;
        }
        if let Some((name, problem)) = line
            .split_once(": skipped: ")
            .or_else(|| line.split_once(": problem: "))
        {
            upsert(&mut modules, name.trim()).problem = Some(problem.trim().to_string());
            continue;
        }
        if is_summary(line) {
            summary = line.to_string();
        }
    }
    (modules, summary)
}

fn upsert<'a>(modules: &'a mut Vec<ModuledModule>, name: &str) -> &'a mut ModuledModule {
    if let Some(index) = modules.iter().position(|module| module.name == name) {
        return &mut modules[index];
    }
    modules.push(ModuledModule {
        name: name.to_string(),
        next: None,
        last: None,
        problem: None,
    });
    modules.last_mut().expect("just pushed")
}

fn is_summary(line: &str) -> bool {
    let Some((count, rest)) = line.split_once(" modules, ") else {
        return false;
    };
    count.trim().parse::<usize>().is_ok() && rest.ends_with(" with problems")
}

/// Best-effort running detection without a service: the daemon holds
/// `<state>/daemon.lock` while running.
pub fn lock_path(config: &ModuledConfig) -> Option<PathBuf> {
    config.state.as_ref().map(|state| state.join("daemon.lock"))
}

fn combine_output(output: &Output) -> String {
    let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    truncate(combined)
}

fn truncate(output: String) -> String {
    if output.len() <= OUTPUT_CAP {
        return output;
    }
    let mut end = OUTPUT_CAP;
    while end > 0 && !output.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = output[..end].to_string();
    truncated.push_str("\n[output truncated at 1 MiB]");
    truncated
}

async fn run_output(
    mut command: Command,
    timeout: Duration,
    what: &str,
) -> Result<Output, HandlerError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|err| {
        HandlerError::new("unsupported", format!("{what}: cannot run command: {err}"))
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| HandlerError::internal(format!("{what}: no stdout pipe")))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| HandlerError::internal(format!("{what}: no stderr pipe")))?;
    let combined = async move {
        let (stdout, stderr, status) = tokio::try_join!(
            read_capped(stdout, OUTPUT_CAP),
            read_capped(stderr, OUTPUT_CAP),
            child.wait()
        )?;
        Ok::<_, std::io::Error>(Output {
            status,
            stdout,
            stderr,
        })
    };
    match tokio::time::timeout(timeout, combined).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(err)) => Err(HandlerError::new(
            "unsupported",
            format!("{what}: command failed: {err}"),
        )),
        Err(_) => Err(HandlerError::new(
            "timeout",
            format!("{what} timed out after {}s", timeout.as_secs()),
        )),
    }
}

/// Drain a pipe but retain at most `cap` bytes, so a chatty command cannot
/// exhaust daemon memory.
async fn read_capped<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    cap: usize,
) -> std::io::Result<Vec<u8>> {
    let mut kept = Vec::with_capacity(cap.min(64 * 1024));
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if kept.len() < cap {
            let take = n.min(cap - kept.len());
            kept.extend_from_slice(&chunk[..take]);
        }
    }
    Ok(kept)
}

async fn systemctl_is_active(service: &str) -> Result<bool, HandlerError> {
    let mut command = Command::new("systemctl");
    command.arg("is-active").arg(service);
    let output = run_output(command, IS_ACTIVE_TIMEOUT, "systemctl is-active").await?;
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text.lines().next().unwrap_or("").trim() == "active")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_next_last_skipped_problem_and_summary() {
        let output = "\
warning: ignored line
alpha: next 2026-01-01T00:00:00Z, last 2025-12-31T23:00:00Z ok in 12 ms
beta: next next content change
broken: skipped: parse error: bad cron
gamma: problem: runner rejected source
2 modules, 2 with problems
";
        let (modules, summary) = parse_check(output);
        assert_eq!(summary, "2 modules, 2 with problems");
        assert_eq!(modules.len(), 4);
        let alpha = modules.iter().find(|m| m.name == "alpha").unwrap();
        assert_eq!(alpha.next.as_deref(), Some("2026-01-01T00:00:00Z"));
        assert_eq!(
            alpha.last.as_deref(),
            Some("2025-12-31T23:00:00Z ok in 12 ms")
        );
        assert!(alpha.problem.is_none());
        let beta = modules.iter().find(|m| m.name == "beta").unwrap();
        assert_eq!(beta.next.as_deref(), Some("next content change"));
        assert!(beta.last.is_none());
        assert_eq!(
            modules
                .iter()
                .find(|m| m.name == "broken")
                .unwrap()
                .problem
                .as_deref(),
            Some("parse error: bad cron")
        );
        assert_eq!(
            modules
                .iter()
                .find(|m| m.name == "gamma")
                .unwrap()
                .problem
                .as_deref(),
            Some("runner rejected source")
        );
    }

    #[test]
    fn parses_zero_module_summary() {
        let (modules, summary) = parse_check("0 modules, 0 with problems\n");
        assert!(modules.is_empty());
        assert_eq!(summary, "0 modules, 0 with problems");
    }

    #[test]
    fn running_detection_uses_lock_file_without_service() {
        let dir = tempfile::tempdir().unwrap();
        let config = ModuledConfig {
            enabled: true,
            binary: "moduled".into(),
            state: Some(dir.path().to_path_buf()),
            ..ModuledConfig::default()
        };
        let lock = lock_path(&config).unwrap();
        assert!(!lock.exists());
        std::fs::write(&lock, "").unwrap();
        assert!(lock.exists());
        let no_state = ModuledConfig::default();
        assert!(lock_path(&no_state).is_none());
    }

    #[test]
    fn truncates_output_at_cap() {
        let long = "x".repeat(OUTPUT_CAP + 10);
        let out = truncate(long);
        assert!(out.ends_with("[output truncated at 1 MiB]"));
        assert!(out.len() < OUTPUT_CAP + 40);
    }
}
