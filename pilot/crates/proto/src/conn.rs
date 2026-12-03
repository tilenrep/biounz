use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, ReadHalf, WriteHalf};

use crate::framing::{FrameReader, FrameWriter};
use crate::message::{self, Envelope, Msg};
use crate::{CLIENT_NAME, PROTOCOL_VERSION};

/// A remote `Err` response, preserved as a typed error so callers can react to
/// the protocol code (for example `forbidden` or `unsupported`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for RemoteError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Welcome {
    pub server_version: String,
    pub hostname: String,
    pub os: String,
    pub capabilities: Vec<String>,
    pub server_public_key: Option<String>,
}

/// Client-side protocol connection over a (possibly encrypted) byte stream.
pub struct Connection<S> {
    reader: FrameReader<ReadHalf<S>>,
    writer: FrameWriter<WriteHalf<S>>,
    next_id: u64,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    pub fn new(stream: S) -> Self {
        let (read, write) = tokio::io::split(stream);
        Self {
            reader: FrameReader::new(read),
            writer: FrameWriter::new(write),
            next_id: 1,
        }
    }

    /// Send `Hello` and wait for `Welcome`. A protocol version mismatch is
    /// reported as an error; the caller should close the connection.
    pub async fn hello(&mut self, client_version: &str) -> Result<Welcome> {
        self.writer
            .send(&Envelope::new(
                0,
                Msg::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    client_name: CLIENT_NAME.to_string(),
                    client_version: client_version.to_string(),
                },
            ))
            .await?;
        let env = self
            .reader
            .next()
            .await?
            .context("server closed the connection during handshake")?;
        match env.msg {
            Msg::Welcome {
                server_version,
                hostname,
                os,
                capabilities,
                server_public_key,
            } => Ok(Welcome {
                server_version,
                hostname,
                os,
                capabilities,
                server_public_key,
            }),
            Msg::Err { code, message } => {
                bail!("server rejected handshake ({code}): {message}")
            }
            other => bail!("expected welcome, got {other:?}"),
        }
    }

    /// Send a request and wait for its `Ok`/`Err` response.
    pub async fn request(&mut self, msg: Msg) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.writer.send(&Envelope::new(id, msg)).await?;
        let env = self
            .reader
            .next()
            .await?
            .context("connection closed while waiting for a response")?;
        if env.id != id {
            bail!("response id {} does not match request id {}", env.id, id);
        }
        match env.msg {
            Msg::Ok { payload } => Ok(payload),
            Msg::Err { code, message } => Err(RemoteError { code, message }.into()),
            other => bail!("unexpected response frame: {other:?}"),
        }
    }

    /// Send a typed request and decode the payload.
    pub async fn call<T: DeserializeOwned>(&mut self, msg: Msg) -> Result<T> {
        let payload = self.request(msg).await?;
        message::parse_ok(payload)
    }

    /// Start a streaming request (Exec or LogsOpen). The caller then reads
    /// frames with [`Connection::next_frame`] until `End`.
    pub async fn start_stream(&mut self, msg: Msg) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.writer.send(&Envelope::new(id, msg)).await?;
        Ok(id)
    }

    /// Read the next frame. Cancellation requests use their own ids, so
    /// streaming loops should ignore frames with a different id.
    pub async fn next_frame(&mut self) -> Result<Option<Envelope>> {
        self.reader.next().await
    }

    pub async fn send_control(&mut self, msg: Msg) -> Result<()> {
        let id = self.next_id;
        self.next_id += 1;
        self.writer.send(&Envelope::new(id, msg)).await
    }

    pub async fn ping(&mut self) -> Result<Value> {
        self.request(Msg::Ping).await
    }

    /// Split into raw reader/writer halves plus the next correlation id. Used
    /// by the TUI session actors, which must read frames and send cancellation
    /// requests concurrently.
    pub fn into_parts(self) -> (FrameReader<ReadHalf<S>>, FrameWriter<WriteHalf<S>>, u64) {
        (self.reader, self.writer, self.next_id)
    }

    pub async fn disconnect(&mut self) -> Result<()> {
        self.send_control(Msg::Disconnect).await?;
        let _ = self.writer.shutdown().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Msg;

    #[tokio::test]
    async fn hello_and_request_roundtrip() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let (r, w) = tokio::io::split(server);
            let mut reader = FrameReader::new(r);
            let mut writer = FrameWriter::new(w);
            let hello = reader.next().await.unwrap().unwrap();
            assert!(matches!(hello.msg, Msg::Hello { .. }));
            writer
                .send(&Envelope::new(
                    hello.id,
                    Msg::Welcome {
                        server_version: "0.1.0".into(),
                        hostname: "test".into(),
                        os: "linux".into(),
                        capabilities: vec!["sysinfo".into()],
                        server_public_key: None,
                    },
                ))
                .await
                .unwrap();
            let req = reader.next().await.unwrap().unwrap();
            assert_eq!(req.id, 1);
            assert!(matches!(req.msg, Msg::Ping));
            writer
                .send(&Envelope::new(
                    req.id,
                    Msg::ok(serde_json::json!({"pong": true})),
                ))
                .await
                .unwrap();
        });

        let mut conn = Connection::new(client);
        let welcome = conn.hello("0.1.0").await.unwrap();
        assert_eq!(welcome.hostname, "test");
        let pong: Value = conn.call(Msg::Ping).await.unwrap();
        assert_eq!(pong["pong"], true);
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn remote_errors_are_typed() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let (r, w) = tokio::io::split(server);
            let mut reader = FrameReader::new(r);
            let mut writer = FrameWriter::new(w);
            let req = reader.next().await.unwrap().unwrap();
            writer
                .send(&Envelope::new(
                    req.id,
                    Msg::err("forbidden", "exec disabled"),
                ))
                .await
                .unwrap();
        });
        let mut conn = Connection::new(client);
        let err = conn.request(Msg::Ping).await.unwrap_err();
        let remote = err.downcast_ref::<RemoteError>().unwrap();
        assert_eq!(remote.code, "forbidden");
    }
}
