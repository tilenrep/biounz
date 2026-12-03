use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use pilot_proto::message::{Envelope, Msg};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

use crate::cancel::CancelToken;
use crate::errors::HandlerError;
use crate::files::FileRoots;
use crate::protocol::{send_frame, SharedWriter};

const MAX_PENDING: usize = 64 * 1024;
const LOG_CHUNK: usize = 16 * 1024;

/// Stream log lines from journald or a followed file until cancelled.
pub struct LogsRequest<'a> {
    pub id: u64,
    pub source: &'a str,
    pub target: Option<&'a str>,
    pub follow: bool,
    pub lines: Option<u32>,
    pub roots: &'a FileRoots,
    pub token: CancelToken,
    pub writer: SharedWriter,
}

pub async fn run(request: LogsRequest<'_>) -> Result<()> {
    let lines = request.lines.unwrap_or(200).clamp(1, 5000);
    match request.source {
        "journal" => {
            journal(
                request.id,
                request.target,
                request.follow,
                lines,
                request.token,
                request.writer,
            )
            .await
        }
        "file" => {
            let target = request
                .target
                .ok_or_else(|| HandlerError::invalid("file logs require a target path"))?;
            file(
                request.id,
                request.roots,
                target,
                request.follow,
                lines,
                request.token,
                request.writer,
            )
            .await
        }
        other => Err(HandlerError::invalid(format!(
            "unknown log source {other}; use journal or file"
        ))
        .into()),
    }
}

async fn journal(
    id: u64,
    target: Option<&str>,
    follow: bool,
    lines: u32,
    token: CancelToken,
    writer: SharedWriter,
) -> Result<()> {
    let journalctl = find_in_path("journalctl")
        .ok_or_else(|| HandlerError::unsupported("journalctl is not installed"))?;
    let mut cmd = Command::new(journalctl);
    cmd.arg("-n")
        .arg(lines.to_string())
        .arg("--no-pager")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if follow {
        cmd.arg("-f");
    }
    if let Some(unit) = target {
        if unit.trim().is_empty() || unit.starts_with('-') || unit.chars().any(char::is_whitespace)
        {
            return Err(HandlerError::invalid("invalid unit name").into());
        }
        cmd.arg("--unit").arg(unit);
    }
    let mut child = cmd.spawn().context("spawn journalctl")?;
    let stdout = child.stdout.take().context("capture journalctl stdout")?;
    let stderr = child.stderr.take().context("capture journalctl stderr")?;
    let mut out = BufReader::new(stdout);
    let mut err = BufReader::new(stderr);
    let mut out_done = false;
    let mut err_done = false;
    let mut out_buf = String::new();
    let mut err_buf = String::new();

    loop {
        if out_done && err_done {
            break;
        }
        tokio::select! {
            _ = token.cancelled() => {
                let _ = child.kill().await;
                break;
            }
            n = out.read_line(&mut out_buf), if !out_done => {
                let n = n.context("read journalctl stdout")?;
                if n == 0 {
                    out_done = true;
                } else {
                    let line = std::mem::take(&mut out_buf);
                    send_line(&writer, id, &line).await?;
                }
            }
            n = err.read_line(&mut err_buf), if !err_done => {
                let n = n.context("read journalctl stderr")?;
                if n == 0 {
                    err_done = true;
                } else {
                    let line = format!("journalctl: {}", std::mem::take(&mut err_buf));
                    send_line(&writer, id, &line).await?;
                }
            }
        }
    }
    let _ = child.wait().await;
    Ok(())
}

async fn file(
    id: u64,
    roots: &FileRoots,
    target: &str,
    follow: bool,
    lines: u32,
    token: CancelToken,
    writer: SharedWriter,
) -> Result<()> {
    let mut std_file = roots.open_read(target)?;
    let metadata = std_file.metadata()?;
    let len = metadata.len();
    // Read up to the last 1 MiB to find the tail without loading huge files.
    let window = len.min(1024 * 1024);
    let start = len - window;
    let mut initial = vec![0u8; window as usize];
    {
        use std::io::{Read, Seek, SeekFrom};
        std_file.seek(SeekFrom::Start(start))?;
        std_file.read_exact(&mut initial)?;
    }
    let text = String::from_utf8_lossy(&initial);
    let mut tail: Vec<&str> = text.split('\n').collect();
    if tail.last().is_some_and(|l| l.is_empty()) {
        tail.pop();
    }
    let skip = tail.len().saturating_sub(lines as usize);
    for line in &tail[skip..] {
        send_line(&writer, id, line).await?;
    }

    if !follow {
        return Ok(());
    }

    let mut file = tokio::fs::File::from_std(std_file);
    let mut position = len;
    tokio::io::AsyncSeekExt::seek(&mut file, std::io::SeekFrom::Start(position))
        .await
        .context("seek to end of log")?;
    let mut pending = Vec::new();
    let mut buf = vec![0u8; 32 * 1024];

    loop {
        tokio::select! {
            _ = token.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_millis(250)) => {
                let metadata = match tokio::fs::metadata(target).await {
                    Ok(m) => m,
                    Err(_) => break,
                };
                if metadata.len() < position {
                    // Truncated or rotated: reopen through the anchored root.
                    match roots.open_read(target) {
                        Ok(reopened) => {
                            file = tokio::fs::File::from_std(reopened);
                            position = 0;
                            let _ = tokio::io::AsyncSeekExt::seek(
                                &mut file,
                                std::io::SeekFrom::Start(0),
                            )
                            .await;
                        }
                        Err(_) => break,
                    }
                }
                let n = file.read(&mut buf).await.context("read log append")?;
                if n == 0 {
                    continue;
                }
                position += n as u64;
                pending.extend_from_slice(&buf[..n]);
                while let Some(idx) = pending.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = pending.drain(..=idx).collect();
                    send_line(&writer, id, &String::from_utf8_lossy(&line)).await?;
                }
                if pending.len() > MAX_PENDING {
                    let line: Vec<u8> = pending.drain(..MAX_PENDING).collect();
                    send_line(&writer, id, &String::from_utf8_lossy(&line)).await?;
                }
            }
        }
    }
    Ok(())
}

async fn send_line(writer: &SharedWriter, id: u64, line: &str) -> Result<()> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.len() <= LOG_CHUNK {
        return send_frame(
            writer,
            Envelope::new(
                id,
                Msg::LogLine {
                    line: line.to_string(),
                },
            ),
        )
        .await;
    }
    let mut start = 0;
    while start < line.len() {
        let mut end = (start + LOG_CHUNK).min(line.len());
        while end < line.len() && !line.is_char_boundary(end) {
            end -= 1;
        }
        send_frame(
            writer,
            Envelope::new(
                id,
                Msg::LogLine {
                    line: line[start..end].to_string(),
                },
            ),
        )
        .await?;
        start = end;
    }
    Ok(())
}

fn find_in_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}
