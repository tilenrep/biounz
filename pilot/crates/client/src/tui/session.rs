use anyhow::Result;
use pilot_proto::conn::Connection;
use pilot_proto::message::{Envelope, Msg};
use pilot_proto::transport::BoxStream;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Control,
    Stream,
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Role::Control => "control",
            Role::Stream => "stream",
        }
    }
}

#[derive(Debug)]
pub enum SessionEvent {
    Frame { role: Role, env: Envelope },
    Error { role: Role, message: String },
    Closed { role: Role, reason: String },
}

pub enum SessionCmd {
    Request {
        msg: Msg,
        reply: oneshot::Sender<Result<Value, String>>,
    },
    StartStream {
        msg: Msg,
    },
    Cancel {
        msg: Msg,
    },
    Close,
}

#[derive(Clone)]
pub struct SessionHandle {
    tx: mpsc::Sender<SessionCmd>,
}

impl SessionHandle {
    pub async fn request(&self, msg: Msg) -> Result<Value, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(SessionCmd::Request { msg, reply: tx })
            .await
            .map_err(|_| "session is closed".to_string())?;
        rx.await.map_err(|_| "session is closed".to_string())?
    }

    pub async fn start_stream(&self, msg: Msg) -> Result<(), String> {
        self.tx
            .send(SessionCmd::StartStream { msg })
            .await
            .map_err(|_| "session is closed".to_string())
    }

    pub async fn cancel(&self, msg: Msg) -> Result<(), String> {
        self.tx
            .send(SessionCmd::Cancel { msg })
            .await
            .map_err(|_| "session is closed".to_string())
    }

    pub fn close(&self) {
        let _ = self.tx.try_send(SessionCmd::Close);
    }
}

/// Create a session actor for a handshaked connection. The connection is split
/// so reads and writes proceed independently: the actor can send a cancel
/// request while a stream is still producing frames.
pub fn spawn(
    conn: Connection<BoxStream>,
    role: Role,
    events: mpsc::UnboundedSender<SessionEvent>,
) -> SessionHandle {
    let (reader, writer, next_id) = conn.into_parts();
    let (cmd_tx, cmd_rx) = mpsc::channel(16);
    let (frame_tx, frame_rx) = mpsc::unbounded_channel();

    tokio::spawn(async move {
        let mut reader = reader;
        loop {
            match reader.next().await {
                Ok(Some(env)) => {
                    if frame_tx.send(env).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(_) => break,
            }
        }
    });

    tokio::spawn(actor(writer, next_id, cmd_rx, frame_rx, role, events));
    SessionHandle { tx: cmd_tx }
}

async fn actor(
    mut writer: pilot_proto::framing::FrameWriter<tokio::io::WriteHalf<BoxStream>>,
    mut next_id: u64,
    mut cmd_rx: mpsc::Receiver<SessionCmd>,
    mut frame_rx: mpsc::UnboundedReceiver<Envelope>,
    role: Role,
    events: mpsc::UnboundedSender<SessionEvent>,
) {
    enum State {
        Idle,
        WaitResponse {
            id: u64,
            reply: oneshot::Sender<Result<Value, String>>,
        },
        Streaming {
            id: u64,
        },
    }
    let mut state = State::Idle;

    loop {
        let current = std::mem::replace(&mut state, State::Idle);
        match current {
            State::Idle => {
                let Some(cmd) = cmd_rx.recv().await else {
                    break;
                };
                match cmd {
                    SessionCmd::Request { msg, reply } => {
                        let id = next_id;
                        next_id += 1;
                        if let Err(err) = writer.send(&Envelope::new(id, msg)).await {
                            let _ = reply.send(Err(format!("send failed: {err}")));
                            break;
                        }
                        state = State::WaitResponse { id, reply };
                    }
                    SessionCmd::StartStream { msg } => {
                        let id = next_id;
                        next_id += 1;
                        if writer.send(&Envelope::new(id, msg)).await.is_err() {
                            break;
                        }
                        state = State::Streaming { id };
                    }
                    SessionCmd::Cancel { msg } => {
                        let id = next_id;
                        next_id += 1;
                        if writer.send(&Envelope::new(id, msg)).await.is_err() {
                            break;
                        }
                    }
                    SessionCmd::Close => break,
                }
            }
            State::WaitResponse { id, reply } => {
                tokio::select! {
                    frame = frame_rx.recv() => {
                        match frame {
                            Some(env) if env.id == id => {
                                let result = match env.msg {
                                    Msg::Ok { payload } => Ok(payload),
                                    Msg::Err { code, message } => Err(format!("{code}: {message}")),
                                    other => Err(format!("unexpected response: {other:?}")),
                                };
                                let _ = reply.send(result);
                            }
                            Some(env) => {
                                let _ = events.send(SessionEvent::Frame { role, env });
                                state = State::WaitResponse { id, reply };
                            }
                            None => {
                                let _ = reply.send(Err("connection closed".into()));
                                let _ = events.send(SessionEvent::Closed {
                                    role,
                                    reason: "connection closed".into(),
                                });
                                return;
                            }
                        }
                    }
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(SessionCmd::Close) | None => {
                                let _ = reply.send(Err("session closed".into()));
                                return;
                            }
                            Some(SessionCmd::Cancel { msg }) => {
                                let cancel_id = next_id;
                                next_id += 1;
                                if writer.send(&Envelope::new(cancel_id, msg)).await.is_err() {
                                    return;
                                }
                                state = State::WaitResponse { id, reply };
                            }
                            Some(SessionCmd::Request { reply: new_reply, .. }) => {
                                let _ = new_reply.send(Err("busy".into()));
                                state = State::WaitResponse { id, reply };
                            }
                            Some(SessionCmd::StartStream { .. }) => {
                                let _ = events.send(SessionEvent::Error {
                                    role,
                                    message: "session busy".into(),
                                });
                                state = State::WaitResponse { id, reply };
                            }
                        }
                    }
                }
            }
            State::Streaming { id } => {
                tokio::select! {
                    frame = frame_rx.recv() => {
                        match frame {
                            Some(env) => {
                                let is_end = env.id == id && matches!(env.msg, Msg::End);
                                let _ = events.send(SessionEvent::Frame { role, env });
                                if !is_end {
                                    state = State::Streaming { id };
                                }
                            }
                            None => {
                                let _ = events.send(SessionEvent::Closed {
                                    role,
                                    reason: "connection closed".into(),
                                });
                                return;
                            }
                        }
                    }
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(SessionCmd::Cancel { msg }) => {
                                let cancel_id = next_id;
                                next_id += 1;
                                if writer.send(&Envelope::new(cancel_id, msg)).await.is_err() {
                                    return;
                                }
                                state = State::Streaming { id };
                            }
                            Some(SessionCmd::Close) | None => {
                                let close_id = next_id;
                                let _ = writer.send(&Envelope::new(close_id, Msg::Disconnect)).await;
                                break;
                            }
                            Some(SessionCmd::Request { reply, .. }) => {
                                let _ = reply.send(Err("busy: a stream is active".into()));
                                state = State::Streaming { id };
                            }
                            Some(SessionCmd::StartStream { .. }) => {
                                let _ = events.send(SessionEvent::Error {
                                    role,
                                    message: "a stream is already active".into(),
                                });
                                state = State::Streaming { id };
                            }
                        }
                    }
                }
            }
        }
    }

    let _ = writer.shutdown().await;
}
