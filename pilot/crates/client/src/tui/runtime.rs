use std::path::{Path, PathBuf};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use pilot_proto::config::ClientConfig;
use pilot_proto::conn::Welcome;
use pilot_proto::identity::decode_public_key;
use pilot_proto::message::{
    FsListing, FsReadResult, ModuledActionResult, ModuledStatusResult, Msg, ProcEntry,
    ServiceActionOutput, ServiceUnit, SysInfo,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::transport;
use crate::tui::app::{Cmd, Msg as UiMsg, Screen};
use crate::tui::session::{self, Role, SessionEvent, SessionHandle};
use pilot_proto::Identity;

const TRANSFER_CHUNK: u64 = 4 * 1024 * 1024;
const TRANSFER_LIMIT: u64 = 512 * 1024 * 1024;

enum Internal {
    Connected {
        generation: u64,
        profile: pilot_proto::config::Profile,
        welcome: Welcome,
        control: SessionHandle,
        stream: Option<SessionHandle>,
        trust: Option<String>,
        stream_error: Option<String>,
    },
    PinRequired {
        generation: u64,
        profile: pilot_proto::config::Profile,
        server_key: String,
        fingerprint: String,
        sas: String,
    },
}

struct Runtime {
    config_path: PathBuf,
    config: ClientConfig,
    identity: Identity,
    control: Option<SessionHandle>,
    stream: Option<SessionHandle>,
    generation: u64,
    ui: mpsc::UnboundedSender<UiMsg>,
    internal: mpsc::UnboundedSender<Internal>,
}

/// Start the command executor. Returns the channel the TUI uses to request
/// side effects.
pub fn start(
    config_path: PathBuf,
    config: ClientConfig,
    identity: Identity,
    ui: mpsc::UnboundedSender<UiMsg>,
) -> mpsc::UnboundedSender<Cmd> {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<SessionEvent>();

    let mut runtime = Runtime {
        config_path,
        config,
        identity,
        control: None,
        stream: None,
        generation: 0,
        ui: ui.clone(),
        internal: internal_tx,
    };

    tokio::spawn(async move {
        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    runtime.handle_cmd(cmd, &event_tx).await;
                }
                internal = internal_rx.recv() => {
                    let Some(internal) = internal else { break };
                    runtime.handle_internal(internal);
                }
                event = event_rx.recv() => {
                    let Some(event) = event else { break };
                    runtime.handle_session_event(event);
                }
            }
        }
    });

    cmd_tx
}

impl Runtime {
    async fn handle_cmd(&mut self, cmd: Cmd, event_tx: &mpsc::UnboundedSender<SessionEvent>) {
        match cmd {
            Cmd::Batch(cmds) => {
                for cmd in cmds {
                    Box::pin(self.handle_cmd(cmd, event_tx)).await;
                }
            }
            Cmd::Connect { profile, trust } => {
                if let Some(control) = self.control.take() {
                    control.close();
                }
                if let Some(stream) = self.stream.take() {
                    stream.close();
                }
                self.generation = self.generation.wrapping_add(1);
                let generation = self.generation;
                let identity = self.identity.clone();
                let ui = self.ui.clone();
                let internal = self.internal.clone();
                let event_tx = event_tx.clone();
                tokio::spawn(async move {
                    connect_task(generation, profile, identity, trust, ui, internal, event_tx)
                        .await;
                });
            }
            Cmd::Disconnect => {
                self.generation = self.generation.wrapping_add(1);
                if let Some(control) = self.control.take() {
                    control.close();
                }
                if let Some(stream) = self.stream.take() {
                    stream.close();
                }
            }
            Cmd::RefreshSysInfo => {
                self.request::<SysInfo>(Msg::SysInfo, UiMsg::SysInfo);
            }
            Cmd::ListFiles(path) => {
                self.request::<FsListing>(
                    Msg::FsList {
                        path,
                        show_hidden: true,
                    },
                    UiMsg::FilesListed,
                );
            }
            Cmd::ReadFile(path) => {
                let Some(handle) = self.control.clone() else {
                    self.error("not connected");
                    return;
                };
                let ui = self.ui.clone();
                tokio::spawn(async move {
                    let result: Result<FsReadResult, String> = handle
                        .request(Msg::FsRead {
                            path,
                            max_bytes: None,
                            offset: None,
                        })
                        .await
                        .and_then(|value| serde_json::from_value(value).map_err(|e| e.to_string()));
                    match result {
                        Ok(read) => {
                            let _ = ui.send(UiMsg::FileRead {
                                path: read.path,
                                data_b64: read.data_b64,
                                encoding: read.encoding,
                                size: read.size,
                                truncated: read.truncated,
                            });
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::Error(err));
                        }
                    }
                });
            }
            Cmd::WriteFile { path, content } => {
                let Some(handle) = self.control.clone() else {
                    self.error("not connected");
                    return;
                };
                let ui = self.ui.clone();
                tokio::spawn(async move {
                    let data_b64 = B64.encode(content.as_bytes());
                    let result = handle
                        .request(Msg::FsWrite {
                            path: path.clone(),
                            data_b64,
                            append: false,
                            offset: None,
                        })
                        .await;
                    match result {
                        Ok(_) => {
                            let _ = ui.send(UiMsg::FileWritten(path));
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::Error(err));
                        }
                    }
                });
            }
            Cmd::Mkdir { path } => {
                let refresh = parent_of(&path);
                self.mutate_file(
                    Msg::FsMkdir {
                        path: path.clone(),
                        recursive: false,
                    },
                    format!("created {path}"),
                    refresh,
                );
            }
            Cmd::Rename { from, to } => {
                let refresh = parent_of(&to);
                self.mutate_file(
                    Msg::FsRename {
                        from: from.clone(),
                        to: to.clone(),
                    },
                    format!("renamed {from} -> {to}"),
                    refresh,
                );
            }
            Cmd::Delete { path, recursive } => {
                let refresh = parent_of(&path);
                self.mutate_file(
                    Msg::FsDelete {
                        path: path.clone(),
                        recursive,
                    },
                    format!("deleted {path}"),
                    refresh,
                );
            }
            Cmd::Download { remote, local } => {
                let Some(handle) = self.control.clone() else {
                    self.error("not connected");
                    return;
                };
                let ui = self.ui.clone();
                tokio::spawn(async move {
                    match download_file(&handle, &remote, &local).await {
                        Ok(bytes) => {
                            let _ = ui.send(UiMsg::Status(format!(
                                "downloaded {bytes} bytes to {local}"
                            )));
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::Error(err));
                        }
                    }
                });
            }
            Cmd::Upload { local, remote } => {
                let Some(handle) = self.control.clone() else {
                    self.error("not connected");
                    return;
                };
                let ui = self.ui.clone();
                tokio::spawn(async move {
                    match upload_file(&handle, &local, &remote).await {
                        Ok(bytes) => {
                            let _ = ui
                                .send(UiMsg::Status(format!("uploaded {bytes} bytes to {remote}")));
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::Error(err));
                        }
                    }
                });
            }
            Cmd::ListProcs => {
                self.request::<Vec<ProcEntry>>(Msg::ProcList, UiMsg::ProcsListed);
            }
            Cmd::KillProc { pid, signal } => {
                let Some(handle) = self.control.clone() else {
                    self.error("not connected");
                    return;
                };
                let ui = self.ui.clone();
                tokio::spawn(async move {
                    match handle
                        .request(Msg::ProcKill {
                            pid,
                            signal: signal.clone(),
                        })
                        .await
                    {
                        Ok(_) => {
                            let _ = ui.send(UiMsg::Status(format!("sent SIG{signal} to {pid}")));
                            let _ = ui.send(UiMsg::Status("refreshing processes".into()));
                            if let Ok(value) = handle.request(Msg::ProcList).await {
                                if let Ok(entries) = serde_json::from_value::<Vec<ProcEntry>>(value)
                                {
                                    let _ = ui.send(UiMsg::ProcsListed(entries));
                                }
                            }
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::Error(err));
                        }
                    }
                });
            }
            Cmd::ListServices => {
                self.request::<Vec<ServiceUnit>>(Msg::SvcList, UiMsg::ServicesListed);
            }
            Cmd::ServiceAction { unit, action } => {
                let Some(handle) = self.control.clone() else {
                    self.error("not connected");
                    return;
                };
                let ui = self.ui.clone();
                tokio::spawn(async move {
                    let result = handle
                        .request(Msg::SvcAction {
                            unit: unit.clone(),
                            action: action.clone(),
                        })
                        .await
                        .and_then(|value| {
                            serde_json::from_value::<ServiceActionOutput>(value)
                                .map_err(|e| e.to_string())
                        });
                    match result {
                        Ok(out) => {
                            let message =
                                format!("systemctl {action} {}: exit {}", out.unit, out.code);
                            let _ = ui.send(UiMsg::ServiceActionDone(if out.output.is_empty() {
                                message
                            } else {
                                format!("{message} — {}", out.output.lines().next().unwrap_or(""))
                            }));
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::Error(err));
                        }
                    }
                });
            }
            Cmd::ModuledStatus => {
                self.request::<ModuledStatusResult>(Msg::ModuledStatus, UiMsg::ModuledStatus);
            }
            Cmd::ModuledAction(action) => {
                let Some(handle) = self.control.clone() else {
                    self.error("not connected");
                    return;
                };
                let ui = self.ui.clone();
                tokio::spawn(async move {
                    let result = handle
                        .request(Msg::ModuledAction {
                            action: action.clone(),
                        })
                        .await
                        .and_then(|value| {
                            serde_json::from_value::<ModuledActionResult>(value)
                                .map_err(|e| e.to_string())
                        });
                    match result {
                        Ok(out) => {
                            let _ = ui.send(UiMsg::ModuledActionDone(out));
                        }
                        Err(err) => {
                            let _ = ui.send(UiMsg::Error(err));
                        }
                    }
                });
            }
            Cmd::RunCommand(command) => {
                let Some(handle) = self.stream.clone() else {
                    self.error("stream channel is not connected");
                    return;
                };
                let ui = self.ui.clone();
                tokio::spawn(async move {
                    if let Err(err) = handle.start_stream(Msg::Exec { command, cwd: None }).await {
                        let _ = ui.send(UiMsg::Error(err));
                    }
                });
            }
            Cmd::CancelStream => {
                if let Some(handle) = self.stream.clone() {
                    let ui = self.ui.clone();
                    tokio::spawn(async move {
                        if let Err(err) = handle.cancel(Msg::ExecCancel).await {
                            let _ = ui.send(UiMsg::Error(err));
                        }
                    });
                }
            }
            Cmd::CloseLogs => {
                if let Some(handle) = self.stream.clone() {
                    let ui = self.ui.clone();
                    tokio::spawn(async move {
                        if let Err(err) = handle.cancel(Msg::LogsClose).await {
                            let _ = ui.send(UiMsg::Error(err));
                        }
                    });
                }
            }
            Cmd::OpenLogs {
                source,
                target,
                follow,
            } => {
                let Some(handle) = self.stream.clone() else {
                    self.error("stream channel is not connected");
                    return;
                };
                let ui = self.ui.clone();
                tokio::spawn(async move {
                    if let Err(err) = handle
                        .start_stream(Msg::LogsOpen {
                            source,
                            target,
                            follow,
                            lines: Some(200),
                        })
                        .await
                    {
                        let _ = ui.send(UiMsg::Error(err));
                    }
                });
            }
            Cmd::SaveLogs { path, lines } => match std::fs::write(&path, lines.join("\n")) {
                Ok(()) => {
                    let _ = self.ui.send(UiMsg::Status(format!("saved logs to {path}")));
                }
                Err(err) => self.error(format!("save logs: {err}")),
            },
            Cmd::SaveProfile { profile, original } => {
                if let Some(original) = &original {
                    if original != &profile.name {
                        self.config.remove(original);
                    }
                }
                self.config.upsert(profile);
                self.persist(true);
            }
            Cmd::RemoveProfile(name) => {
                self.config.remove(&name);
                self.persist(true);
            }
            Cmd::ClearPin(profile) => {
                if let Some(p) = self.config.find_mut(&profile) {
                    p.transport.set_server_public_key(None);
                }
                self.persist(true);
            }
            Cmd::SavePreferences { screen, profile } => {
                self.config.last_screen = Some(screen_name(screen));
                self.config.last_profile = profile;
                self.persist(false);
            }
        }
    }

    fn request<T>(&self, msg: Msg, map: impl FnOnce(T) -> UiMsg + Send + 'static)
    where
        T: serde::de::DeserializeOwned + Send + 'static,
    {
        let Some(handle) = self.control.clone() else {
            self.error("not connected");
            return;
        };
        let ui = self.ui.clone();
        tokio::spawn(async move {
            match handle.request(msg).await {
                Ok(value) => match serde_json::from_value::<T>(value) {
                    Ok(parsed) => {
                        let _ = ui.send(map(parsed));
                    }
                    Err(err) => {
                        let _ = ui.send(UiMsg::Error(format!("decode response: {err}")));
                    }
                },
                Err(err) => {
                    let _ = ui.send(UiMsg::Error(err));
                }
            }
        });
    }

    fn mutate_file(&self, msg: Msg, success: String, refresh_dir: String) {
        let Some(handle) = self.control.clone() else {
            self.error("not connected");
            return;
        };
        let ui = self.ui.clone();
        tokio::spawn(async move {
            match handle.request(msg).await {
                Ok(_) => {
                    let _ = ui.send(UiMsg::Status(success));
                    if let Ok(value) = handle
                        .request(Msg::FsList {
                            path: refresh_dir,
                            show_hidden: true,
                        })
                        .await
                    {
                        if let Ok(listing) = serde_json::from_value::<FsListing>(value) {
                            let _ = ui.send(UiMsg::FilesListed(listing));
                        }
                    }
                }
                Err(err) => {
                    let _ = ui.send(UiMsg::Error(err));
                }
            }
        });
    }

    fn handle_internal(&mut self, internal: Internal) {
        let generation = match &internal {
            Internal::Connected { generation, .. } | Internal::PinRequired { generation, .. } => {
                *generation
            }
        };
        if generation != self.generation {
            return;
        }
        match internal {
            Internal::PinRequired {
                profile,
                server_key,
                fingerprint,
                sas,
                ..
            } => {
                let _ = self.ui.send(UiMsg::PinRequired {
                    profile,
                    server_key,
                    fingerprint,
                    sas,
                });
            }
            Internal::Connected {
                profile,
                welcome,
                control,
                stream,
                trust,
                stream_error,
                ..
            } => {
                if let Some(key) = trust {
                    if let Some(stored) = self.config.find_mut(&profile.name) {
                        stored.transport.set_server_public_key(Some(key));
                    }
                    self.persist(true);
                }
                let transport_label = profile.transport.kind().to_string();
                let encryption = profile.transport.encryption().to_string();
                self.control = Some(control.clone());
                self.stream = stream.clone();
                let _ = self.ui.send(UiMsg::SessionReady {
                    role: Role::Control,
                    profile: profile.name.clone(),
                    transport: transport_label.clone(),
                    encryption: encryption.clone(),
                    welcome: welcome.clone(),
                });
                if let Some(stream) = stream {
                    let _ = self.ui.send(UiMsg::SessionReady {
                        role: Role::Stream,
                        profile: profile.name,
                        transport: transport_label,
                        encryption,
                        welcome,
                    });
                    drop(stream);
                } else if let Some(err) = stream_error {
                    let _ = self.ui.send(UiMsg::Error(format!("stream channel: {err}")));
                }
            }
        }
    }

    fn handle_session_event(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::Frame { role, env } => match env.msg {
                Msg::Event { stream, data_b64 } => {
                    let _ = self.ui.send(UiMsg::StreamData { stream, data_b64 });
                }
                Msg::Exit { code } => {
                    let _ = self.ui.send(UiMsg::StreamExit(code));
                }
                Msg::LogLine { line } => {
                    let _ = self.ui.send(UiMsg::LogLine(line));
                }
                Msg::End => {
                    let _ = self.ui.send(UiMsg::StreamEnd);
                }
                Msg::Err { code, message } => {
                    let message = format!("{code}: {message}");
                    if role == Role::Stream {
                        let _ = self.ui.send(UiMsg::StreamError(message));
                    } else {
                        let _ = self.ui.send(UiMsg::Error(message));
                    }
                }
                _ => {}
            },
            SessionEvent::Error { role, message } => {
                let message = format!("{} session: {message}", role.label());
                if role == Role::Stream {
                    let _ = self.ui.send(UiMsg::StreamError(message));
                } else {
                    let _ = self.ui.send(UiMsg::Error(message));
                }
            }
            SessionEvent::Closed { role, reason } => {
                if role == Role::Control {
                    if let Some(stream) = self.stream.take() {
                        stream.close();
                    }
                    self.control = None;
                } else {
                    self.stream = None;
                }
                let _ = self.ui.send(UiMsg::SessionClosed { role, reason });
            }
        }
    }

    fn persist(&mut self, notify_profiles: bool) {
        match self.config.save(&self.config_path) {
            Ok(()) => {
                if notify_profiles {
                    let _ = self
                        .ui
                        .send(UiMsg::ProfilesChanged(self.config.profiles.clone()));
                }
            }
            Err(err) => {
                let _ = self
                    .ui
                    .send(UiMsg::Error(format!("save client config: {err}")));
            }
        }
    }

    fn error(&self, message: impl Into<String>) {
        let _ = self.ui.send(UiMsg::Error(message.into()));
    }
}

async fn connect_task(
    generation: u64,
    profile: pilot_proto::config::Profile,
    identity: Identity,
    trust: Option<String>,
    ui: mpsc::UnboundedSender<UiMsg>,
    internal: mpsc::UnboundedSender<Internal>,
    event_tx: mpsc::UnboundedSender<SessionEvent>,
) {
    if let Err(err) = transport::validate_profile(&profile) {
        let _ = ui.send(UiMsg::Error(err.to_string()));
        return;
    }
    let direct_unpinned = matches!(
        &profile.transport,
        pilot_proto::config::Transport::Direct {
            server_public_key: None,
            ..
        }
    );
    if direct_unpinned && trust.is_none() {
        match transport::open(&profile, &identity, None, true).await {
            Ok(connected) => {
                let Some(key) = connected.server_key else {
                    let _ = ui.send(UiMsg::Error("server did not present a static key".into()));
                    return;
                };
                let server_key = B64.encode(&key);
                let fingerprint = pilot_proto::identity::fingerprint(&key);
                let sas = connected
                    .sas
                    .clone()
                    .unwrap_or_else(|| "unavailable".into());
                let _ = internal.send(Internal::PinRequired {
                    generation,
                    profile,
                    server_key,
                    fingerprint,
                    sas,
                });
            }
            Err(err) => {
                let _ = ui.send(UiMsg::Error(format!("connect: {err:#}")));
            }
        }
        return;
    }

    let expected = match trust.as_deref() {
        Some(encoded) => match decode_public_key(encoded) {
            Ok(key) => Some(key),
            Err(err) => {
                let _ = ui.send(UiMsg::Error(format!("pinned key: {err}")));
                return;
            }
        },
        None => None,
    };

    let control_conn = match transport::open(&profile, &identity, expected.as_deref(), true).await {
        Ok(connected) => connected,
        Err(err) => {
            let _ = ui.send(UiMsg::Error(format!("connect: {err:#}")));
            return;
        }
    };
    let welcome = control_conn.welcome.clone();
    let control = session::spawn(control_conn.conn, Role::Control, event_tx.clone());

    let (stream, stream_error) =
        match transport::open(&profile, &identity, expected.as_deref(), true).await {
            Ok(connected) => (
                Some(session::spawn(connected.conn, Role::Stream, event_tx)),
                None,
            ),
            Err(err) => (None, Some(format!("{err:#}"))),
        };

    let _ = internal.send(Internal::Connected {
        generation,
        profile,
        welcome,
        control,
        stream,
        trust,
        stream_error,
    });
}

async fn download_file(handle: &SessionHandle, remote: &str, local: &str) -> Result<u64, String> {
    let mut file = tokio::fs::File::create(local)
        .await
        .map_err(|err| format!("create {local}: {err}"))?;
    let mut offset = 0u64;
    loop {
        let value = handle
            .request(Msg::FsRead {
                path: remote.to_string(),
                max_bytes: Some(TRANSFER_CHUNK),
                offset: Some(offset),
            })
            .await?;
        let read: FsReadResult =
            serde_json::from_value(value).map_err(|err| format!("decode response: {err}"))?;
        let data = B64.decode(&read.data_b64).unwrap_or_default();
        file.write_all(&data)
            .await
            .map_err(|err| format!("write {local}: {err}"))?;
        offset += data.len() as u64;
        if offset > TRANSFER_LIMIT {
            return Err("download exceeds the 512 MiB client limit".into());
        }
        if read.eof || data.is_empty() {
            break;
        }
    }
    file.flush()
        .await
        .map_err(|err| format!("flush {local}: {err}"))?;
    Ok(offset)
}

async fn upload_file(handle: &SessionHandle, local: &str, remote: &str) -> Result<u64, String> {
    let metadata = tokio::fs::metadata(local)
        .await
        .map_err(|err| format!("stat {local}: {err}"))?;
    if metadata.len() > TRANSFER_LIMIT {
        return Err("upload exceeds the 512 MiB client limit".into());
    }
    let mut file = tokio::fs::File::open(local)
        .await
        .map_err(|err| format!("open {local}: {err}"))?;
    let mut buf = vec![0u8; TRANSFER_CHUNK as usize];
    let mut sent = 0u64;
    let mut first = true;
    loop {
        let n = file
            .read(&mut buf)
            .await
            .map_err(|err| format!("read {local}: {err}"))?;
        if n == 0 {
            break;
        }
        let data_b64 = B64.encode(&buf[..n]);
        handle
            .request(Msg::FsWrite {
                path: remote.to_string(),
                data_b64,
                append: !first,
                offset: Some(sent),
            })
            .await?;
        first = false;
        sent += n as u64;
    }
    if sent == 0 {
        // Create an empty remote file rather than leaving the destination
        // untouched.
        handle
            .request(Msg::FsWrite {
                path: remote.to_string(),
                data_b64: String::new(),
                append: false,
                offset: None,
            })
            .await?;
    }
    Ok(sent)
}

fn parent_of(path: &str) -> String {
    Path::new(path)
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "/".into())
}

fn screen_name(screen: Screen) -> String {
    screen.title().to_ascii_lowercase()
}
