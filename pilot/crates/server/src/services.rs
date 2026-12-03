use std::process::Command;

use pilot_proto::message::{ServiceActionOutput, ServiceUnit};

use crate::errors::HandlerError;

const MAX_OUTPUT: usize = 1024 * 1024;

fn find_in_path(program: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

fn require_systemctl() -> Result<std::path::PathBuf, HandlerError> {
    find_in_path("systemctl").ok_or_else(|| {
        HandlerError::unsupported("systemctl is not installed; services require systemd")
    })
}

pub fn list() -> Result<Vec<ServiceUnit>, HandlerError> {
    let systemctl = require_systemctl()?;
    let output = Command::new(systemctl)
        .args([
            "list-units",
            "--type=service",
            "--all",
            "--no-pager",
            "--plain",
        ])
        .env("LC_ALL", "C")
        .output()
        .map_err(|err| HandlerError::internal(format!("run systemctl: {err}")))?;
    if !output.status.success() && output.stdout.is_empty() {
        return Err(HandlerError::unsupported(format!(
            "systemctl is not usable here: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut units = Vec::new();
    for line in text.lines() {
        let line = line.trim_start_matches(['●', '*', ' ']);
        if line.is_empty() || line.starts_with("UNIT ") || line.starts_with("0 loaded") {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 4 || !parts[0].contains('.') {
            continue;
        }
        units.push(ServiceUnit {
            unit: parts[0].to_string(),
            load: parts[1].to_string(),
            active: parts[2].to_string(),
            sub: parts[3].to_string(),
            description: parts[4..].join(" "),
        });
    }
    Ok(units)
}

pub fn action(unit: &str, action: &str) -> Result<ServiceActionOutput, HandlerError> {
    let systemctl = require_systemctl()?;
    if unit.trim().is_empty() || unit.starts_with('-') || unit.chars().any(char::is_whitespace) {
        return Err(HandlerError::invalid("invalid unit name"));
    }
    let action = action.to_ascii_lowercase();
    if !matches!(
        action.as_str(),
        "start" | "stop" | "restart" | "status" | "enable" | "disable"
    ) {
        return Err(HandlerError::invalid(format!(
            "unsupported service action {action}"
        )));
    }
    let output = Command::new(systemctl)
        .arg(&action)
        .arg(unit)
        .env("LC_ALL", "C")
        .output()
        .map_err(|err| HandlerError::internal(format!("run systemctl {action}: {err}")))?;
    let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    if combined.len() > MAX_OUTPUT {
        combined.truncate(MAX_OUTPUT);
        combined.push_str("\n[output truncated]");
    }
    Ok(ServiceActionOutput {
        unit: unit.to_string(),
        action,
        code: output.status.code().unwrap_or(-1),
        output: combined.trim_end().to_string(),
    })
}
