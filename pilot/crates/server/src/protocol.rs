use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use pilot_proto::framing::{FrameReader, FrameWriter};
use pilot_proto::message::{Envelope, Msg};
use pilot_proto::transport::BoxStream;
use pilot_proto::PROTOCOL_VERSION;
use tokio::io::WriteHalf;
use tokio::sync::Mutex;

use crate::audit;
use crate::cancel::CancelToken;
use crate::context::ServerContext;
use crate::errors::{to_err_msg, HandlerError};
use crate::{exec, files, logs, moduled, procs, services, sysinfo};

pub type SharedWriter = Arc<Mutex<FrameWriter<WriteHalf<BoxStream>>>>;

pub async fn send_frame(writer: &SharedWriter, env: Envelope) -> Result<()> {
    let mut guard = writer.lock().await;
    guard.send(&env).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamKind {
    Exec,
    Logs,
}

struct ActiveStream {
    id: u64,
    kind: StreamKind,
    token: CancelToken,
}

/// Identity of the connection for audit lines and logs.
#[derive(Debug, Clone)]
pub struct ConnInfo {
    /// Client key fingerprint on the direct transport, or `ssh/stdio`.
    pub client: String,
}

fn audit(
    ctx: &ServerContext,
    info: &ConnInfo,
    request: &str,
    target: &str,
    outcome: &str,
    start: Instant,
) {
    if let Some(log) = &ctx.audit {
        log.record(
            &info.client,
            request,
            &audit::short_target(target),
            outcome,
            start.elapsed(),
        );
    }
}

/// Serve one protocol connection: `Hello`/`Welcome`, then sequential requests.
/// Streaming requests are handled by a task so cancel messages are still read.
pub async fn run(stream: BoxStream, ctx: Arc<ServerContext>, info: ConnInfo) -> Result<()> {
    let (read, write) = tokio::io::split(stream);
    let mut reader = FrameReader::new(read);
    let writer: SharedWriter = Arc::new(Mutex::new(FrameWriter::new(write)));

    let first = tokio::time::timeout(pilot_proto::HANDSHAKE_TIMEOUT, reader.next())
        .await
        .context("timed out waiting for Hello")??;
    let Some(hello) = first else {
        bail!("client closed the connection before Hello");
    };

    match &hello.msg {
        Msg::Hello {
            protocol_version,
            client_name,
            client_version,
        } => {
            if *protocol_version != PROTOCOL_VERSION {
                send_frame(
                    &writer,
                    Envelope::new(
                        hello.id,
                        Msg::err(
                            "version_mismatch",
                            format!(
                                "server speaks protocol v{PROTOCOL_VERSION}, client sent v{protocol_version}"
                            ),
                        ),
                    ),
                )
                .await?;
                let mut guard = writer.lock().await;
                let _ = guard.shutdown().await;
                bail!("client protocol version {protocol_version} is not supported");
            }
            crate::log_info!(
                "client {client_name} {client_version} connected ({}, protocol v{protocol_version})",
                match ctx.transport {
                    crate::context::TransportKind::Direct => "direct/Noise",
                    crate::context::TransportKind::Stdio => "ssh/stdio",
                }
            );
        }
        other => {
            send_frame(
                &writer,
                Envelope::new(hello.id, Msg::err("bad_handshake", "expected Hello")),
            )
            .await?;
            bail!("first frame was not Hello: {other:?}");
        }
    }

    send_frame(
        &writer,
        Envelope::new(
            hello.id,
            Msg::Welcome {
                server_version: env!("CARGO_PKG_VERSION").to_string(),
                hostname: hostname(),
                os: std::env::consts::OS.to_string(),
                capabilities: ctx.capabilities(),
                server_public_key: ctx.advertised_public_key(),
            },
        ),
    )
    .await?;

    let active: Arc<Mutex<Option<ActiveStream>>> = Arc::new(Mutex::new(None));
    let busy = Arc::new(AtomicBool::new(false));

    loop {
        let envelope = match reader.next().await {
            Ok(Some(env)) => env,
            Ok(None) => break,
            Err(err) => {
                crate::log_warn!("protocol read error: {err:#}");
                break;
            }
        };
        let id = envelope.id;
        let msg = envelope.msg;
        let request_start = Instant::now();
        let (request_kind, request_target) = audit::describe(&msg);

        match msg {
            Msg::Disconnect => {
                if let Some(stream) = active.lock().await.as_ref() {
                    stream.token.cancel();
                }
                let _ =
                    send_frame(&writer, Envelope::new(id, Msg::ok(serde_json::json!({})))).await;
                audit(
                    &ctx,
                    &info,
                    request_kind,
                    &request_target,
                    "ok",
                    request_start,
                );
                break;
            }
            Msg::ExecCancel | Msg::LogsClose => {
                let want = if matches!(msg, Msg::ExecCancel) {
                    StreamKind::Exec
                } else {
                    StreamKind::Logs
                };
                let guard = active.lock().await;
                match guard.as_ref() {
                    Some(stream) if stream.kind == want => {
                        stream.token.cancel();
                        drop(guard);
                        let _ = send_frame(
                            &writer,
                            Envelope::new(id, Msg::ok(serde_json::json!({"cancelled": true}))),
                        )
                        .await;
                    }
                    Some(_) => {
                        drop(guard);
                        let _ = send_frame(
                            &writer,
                            Envelope::new(id, Msg::err("invalid", "a different stream is active")),
                        )
                        .await;
                    }
                    None => {
                        drop(guard);
                        let _ = send_frame(
                            &writer,
                            Envelope::new(id, Msg::ok(serde_json::json!({"cancelled": false}))),
                        )
                        .await;
                    }
                }
                audit(
                    &ctx,
                    &info,
                    request_kind,
                    &request_target,
                    "ok",
                    request_start,
                );
            }
            Msg::Exec { .. } | Msg::LogsOpen { .. } => {
                if busy.swap(true, Ordering::SeqCst) {
                    let _ = send_frame(
                        &writer,
                        Envelope::new(id, Msg::err("busy", "another request is in progress")),
                    )
                    .await;
                    audit(
                        &ctx,
                        &info,
                        request_kind,
                        &request_target,
                        "busy",
                        request_start,
                    );
                    continue;
                }
                if let Err(err) = check_stream_feature(&msg, &ctx) {
                    busy.store(false, Ordering::SeqCst);
                    let code = match &err {
                        Msg::Err { code, .. } => code.clone(),
                        _ => "forbidden".to_string(),
                    };
                    let _ = send_frame(&writer, Envelope::new(id, err)).await;
                    audit(
                        &ctx,
                        &info,
                        request_kind,
                        &request_target,
                        &code,
                        request_start,
                    );
                    continue;
                }
                let kind = if matches!(msg, Msg::Exec { .. }) {
                    StreamKind::Exec
                } else {
                    StreamKind::Logs
                };
                let token = CancelToken::new();
                *active.lock().await = Some(ActiveStream {
                    id,
                    kind,
                    token: token.clone(),
                });

                let ctx = ctx.clone();
                let info = info.clone();
                let stream_kind = request_kind;
                let stream_target = request_target.clone();
                let stream_start = request_start;
                let writer = writer.clone();
                let active = active.clone();
                let busy = busy.clone();
                tokio::spawn(async move {
                    let result = match &msg {
                        Msg::Exec { command, cwd } => {
                            exec::run(id, command, cwd.as_deref(), token, writer.clone()).await
                        }
                        Msg::LogsOpen {
                            source,
                            target,
                            follow,
                            lines,
                        } => {
                            logs::run(logs::LogsRequest {
                                id,
                                source,
                                target: target.as_deref(),
                                follow: *follow,
                                lines: *lines,
                                roots: &ctx.files,
                                token,
                                writer: writer.clone(),
                            })
                            .await
                        }
                        _ => unreachable!("stream dispatch"),
                    };
                    let mut guard = active.lock().await;
                    if guard.as_ref().is_some_and(|s| s.id == id) {
                        *guard = None;
                    }
                    drop(guard);
                    busy.store(false, Ordering::SeqCst);
                    match result {
                        Ok(()) => {
                            audit(&ctx, &info, stream_kind, &stream_target, "ok", stream_start);
                            let _ = send_frame(&writer, Envelope::new(id, Msg::End)).await;
                        }
                        Err(err) => {
                            crate::log_warn!("stream {id} failed: {err:#}");
                            let code = match &err.downcast_ref::<HandlerError>() {
                                Some(handler) => handler.code.to_string(),
                                None => "internal".to_string(),
                            };
                            audit(
                                &ctx,
                                &info,
                                stream_kind,
                                &stream_target,
                                &code,
                                stream_start,
                            );
                            let _ = send_frame(&writer, Envelope::new(id, to_err_msg(&err))).await;
                            let _ = send_frame(&writer, Envelope::new(id, Msg::End)).await;
                        }
                    }
                });
            }
            other => {
                if busy.load(Ordering::SeqCst) {
                    let _ = send_frame(
                        &writer,
                        Envelope::new(
                            id,
                            Msg::err("busy", "wait for the current stream to finish"),
                        ),
                    )
                    .await;
                    audit(
                        &ctx,
                        &info,
                        request_kind,
                        &request_target,
                        "busy",
                        request_start,
                    );
                    continue;
                }
                let response = match dispatch(other, &ctx).await {
                    Ok(msg) => msg,
                    Err(err) => {
                        crate::log_warn!("request failed: {err:#}");
                        to_err_msg(&err)
                    }
                };
                let outcome = match &response {
                    Msg::Err { code, .. } => code.clone(),
                    _ => "ok".to_string(),
                };
                audit(
                    &ctx,
                    &info,
                    request_kind,
                    &request_target,
                    &outcome,
                    request_start,
                );
                if send_frame(&writer, Envelope::new(id, response))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }

    if let Some(stream) = active.lock().await.as_ref() {
        stream.token.cancel();
    }
    let mut guard = writer.lock().await;
    let _ = guard.shutdown().await;
    Ok(())
}

fn check_stream_feature(msg: &Msg, ctx: &ServerContext) -> Result<(), Msg> {
    match msg {
        Msg::Exec { .. } if !ctx.config.features.exec => {
            Err(Msg::err("forbidden", "exec is disabled in server.json"))
        }
        Msg::LogsOpen { .. } if !ctx.config.features.logs => {
            Err(Msg::err("forbidden", "logs are disabled in server.json"))
        }
        _ => Ok(()),
    }
}

async fn dispatch(msg: Msg, ctx: &ServerContext) -> Result<Msg> {
    match msg {
        Msg::Ping => Ok(Msg::ok(serde_json::json!({"pong": true}))),
        Msg::SysInfo => Ok(Msg::ok(sysinfo::collect(ctx))),
        Msg::FsList { path, show_hidden } => {
            require(ctx.config.features.files, "files")?;
            Ok(Msg::ok(files::list(&ctx.files, &path, show_hidden)?))
        }
        Msg::FsRead {
            path,
            max_bytes,
            offset,
        } => {
            require(ctx.config.features.files, "files")?;
            Ok(Msg::ok(files::read(&ctx.files, &path, max_bytes, offset)?))
        }
        Msg::FsWrite {
            path,
            data_b64,
            append,
            ..
        } => {
            require(ctx.config.features.files, "files")?;
            Ok(Msg::ok(files::write(&ctx.files, &path, &data_b64, append)?))
        }
        Msg::FsMkdir { path, recursive } => {
            require(ctx.config.features.files, "files")?;
            Ok(Msg::ok(files::mkdir(&ctx.files, &path, recursive)?))
        }
        Msg::FsRename { from, to } => {
            require(ctx.config.features.files, "files")?;
            Ok(Msg::ok(files::rename(&ctx.files, &from, &to)?))
        }
        Msg::FsDelete { path, recursive } => {
            require(ctx.config.features.files, "files")?;
            files::delete(&ctx.files, &path, recursive)?;
            Ok(Msg::ok(serde_json::json!({"deleted": path})))
        }
        Msg::FsStat { path } => {
            require(ctx.config.features.files, "files")?;
            Ok(Msg::ok(files::stat(&ctx.files, &path)?))
        }
        Msg::ProcList => {
            require(ctx.config.features.processes, "processes")?;
            Ok(Msg::ok(procs::list(&ctx.proc_sampler)?))
        }
        Msg::ProcKill { pid, signal } => {
            require(ctx.config.features.processes, "processes")?;
            procs::kill(pid, &signal)?;
            Ok(Msg::ok(serde_json::json!({"pid": pid, "signal": signal})))
        }
        Msg::SvcList => {
            require(ctx.config.features.services, "services")?;
            Ok(Msg::ok(services::list()?))
        }
        Msg::SvcAction { unit, action } => {
            require(ctx.config.features.services, "services")?;
            Ok(Msg::ok(services::action(&unit, &action)?))
        }
        Msg::ModuledStatus => {
            require_moduled(ctx)?;
            Ok(Msg::ok(moduled::status(&ctx.config.moduled).await?))
        }
        Msg::ModuledAction { action } => {
            require_moduled(ctx)?;
            Ok(Msg::ok(
                moduled::action(&ctx.config.moduled, &action).await?,
            ))
        }
        _ => Err(HandlerError::unsupported("request is not valid in this state").into()),
    }
}

fn require_moduled(ctx: &ServerContext) -> Result<()> {
    if ctx.config.moduled.enabled {
        Ok(())
    } else {
        Err(HandlerError::unsupported("moduled integration is disabled in server.json").into())
    }
}

fn require(enabled: bool, feature: &str) -> Result<()> {
    if enabled {
        Ok(())
    } else {
        Err(HandlerError::forbidden(format!("{feature} is disabled in server.json")).into())
    }
}

fn hostname() -> String {
    #[cfg(target_os = "linux")]
    if let Ok(name) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let name = name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
    }
    std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_string())
}
