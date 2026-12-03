use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use pilot_proto::message::{Envelope, Msg};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::cancel::CancelToken;
use crate::protocol::{send_frame, SharedWriter};

/// Run a shell command in its own process group and stream stdout/stderr as
/// base64 `Event` frames, then an `Exit` and `End`.
pub async fn run(
    id: u64,
    command: &str,
    cwd: Option<&str>,
    token: CancelToken,
    writer: SharedWriter,
) -> Result<()> {
    let mut cmd = shell_command(command);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().context("spawn shell command")?;
    let pid = child.id();
    let mut stdout = child.stdout.take().context("capture stdout")?;
    let mut stderr = child.stderr.take().context("capture stderr")?;

    let mut out_buf = vec![0u8; 16 * 1024];
    let mut err_buf = vec![0u8; 16 * 1024];
    let mut out_eof = false;
    let mut err_eof = false;
    let mut status: Option<std::process::ExitStatus> = None;
    let mut grace_deadline: Option<Instant> = None;
    let mut cancelled = false;

    loop {
        if cancelled || (status.is_some() && out_eof && err_eof) {
            break;
        }
        let deadline = grace_deadline;
        let deadline_fut = async move {
            match deadline {
                Some(at) => tokio::time::sleep_until(tokio::time::Instant::from(at)).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            _ = token.cancelled() => {
                cancelled = true;
                terminate_group(pid).await;
                status = Some(child.wait().await.context("wait for cancelled command")?);
                break;
            }
            result = child.wait(), if status.is_none() => {
                status = Some(result.context("wait for command")?);
                // Descendants may keep the pipes open; do not hang forever.
                grace_deadline = Some(Instant::now() + Duration::from_secs(2));
            }
            result = stdout.read(&mut out_buf), if !out_eof => {
                match result.context("read stdout")? {
                    0 => out_eof = true,
                    n => {
                        send_event(&writer, id, "stdout", &out_buf[..n]).await?;
                    }
                }
            }
            result = stderr.read(&mut err_buf), if !err_eof => {
                match result.context("read stderr")? {
                    0 => err_eof = true,
                    n => {
                        send_event(&writer, id, "stderr", &err_buf[..n]).await?;
                    }
                }
            }
            _ = deadline_fut => {
                break;
            }
        }
    }

    if status.is_none() {
        status = Some(child.wait().await.context("wait for command")?);
    }
    let code = match status.and_then(|s| s.code()) {
        Some(code) => code,
        None if cancelled => 130,
        None => 1,
    };
    send_frame(&writer, Envelope::new(id, Msg::Exit { code })).await?;
    let _ = child.kill().await;
    Ok(())
}

async fn send_event(writer: &SharedWriter, id: u64, stream: &str, data: &[u8]) -> Result<()> {
    send_frame(
        writer,
        Envelope::new(
            id,
            Msg::Event {
                stream: stream.to_string(),
                data_b64: B64.encode(data),
            },
        ),
    )
    .await
}

fn shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(command);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(command);
        cmd
    }
}

/// TERM the process group, give it 200 ms, then KILL. Safe wrappers from nix;
/// no unsafe signal handling in this crate.
async fn terminate_group(pid: Option<u32>) {
    #[cfg(unix)]
    {
        use nix::sys::signal::{killpg, Signal};
        use nix::unistd::Pid;
        let Some(pid) = pid else { return };
        let pgid = Pid::from_raw(pid as i32);
        let _ = killpg(pgid, Signal::SIGTERM);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = killpg(pgid, Signal::SIGKILL);
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}
