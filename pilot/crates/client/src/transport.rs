use std::io;
use std::pin::Pin;
use std::process::Stdio;
use std::task::{Context, Poll};

use anyhow::{bail, Context as _, Result};
use pilot_proto::config::{Profile, Transport};
use pilot_proto::conn::{Connection, Welcome};
use pilot_proto::transport::{boxed, BoxStream};
use pilot_proto::{handshake_initiator, Identity, HANDSHAKE_TIMEOUT};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub struct Connected {
    pub conn: Connection<BoxStream>,
    pub welcome: Welcome,
    /// Server static key for the direct transport (None over SSH).
    pub server_key: Option<Vec<u8>>,
    /// Short authentication string from the Noise handshake hash.
    pub sas: Option<String>,
}

/// Open a profile over its configured transport, run `Hello` and return the
/// ready connection. Direct connections must present a pinned key or the
/// caller must explicitly accept the returned key (TOFU).
pub async fn open(
    profile: &Profile,
    identity: &Identity,
    expected_pin: Option<&[u8]>,
    inherit_stderr: bool,
) -> Result<Connected> {
    let version = env!("CARGO_PKG_VERSION");
    match &profile.transport {
        Transport::Ssh {
            host,
            port,
            user,
            identity: ssh_identity,
            remote_command,
            ssh_options,
        } => {
            let mut command = Command::new("ssh");
            command.arg("-T");
            if let Some(port) = port {
                command.arg("-p").arg(port.to_string());
            }
            if let Some(key) = ssh_identity {
                command.arg("-i").arg(key);
            }
            command.arg("-o").arg("ConnectTimeout=10");
            for option in ssh_options {
                command.arg(option);
            }
            let destination = match user {
                Some(user) => format!("{user}@{host}"),
                None => host.clone(),
            };
            command.arg(destination);
            command.arg(
                remote_command
                    .clone()
                    .unwrap_or_else(|| "pilotd --stdio".to_string()),
            );
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true);
            if inherit_stderr {
                command.stderr(Stdio::inherit());
            } else {
                command.stderr(Stdio::piped());
            }
            let mut child = command.spawn().with_context(|| {
                format!(
                    "spawn ssh to {} (is the OpenSSH client installed?)",
                    profile.transport.target()
                )
            })?;
            if !inherit_stderr {
                if let Some(mut stderr) = child.stderr.take() {
                    // Drain so ssh never blocks on a full pipe. The transport
                    // itself reports failures as a closed stream.
                    tokio::spawn(async move {
                        use tokio::io::AsyncReadExt;
                        let mut sink = [0u8; 4096];
                        while let Ok(n) = stderr.read(&mut sink).await {
                            if n == 0 {
                                break;
                            }
                        }
                    });
                }
            }
            let stdin = child.stdin.take().context("ssh stdin")?;
            let stdout = child.stdout.take().context("ssh stdout")?;
            let stream: BoxStream = boxed(SshStream {
                _child: child,
                stdin,
                stdout,
            });
            finish_hello(
                stream,
                version,
                "SSH transport failed: check the ssh command, remote pilotd path, and OpenSSH authentication",
            )
            .await
        }
        Transport::Direct {
            host,
            port,
            server_public_key,
        } => {
            let expected = match (expected_pin, server_public_key) {
                (Some(pin), _) => Some(pin.to_vec()),
                (None, Some(encoded)) => Some(
                    pilot_proto::identity::decode_public_key(encoded)
                        .context("pinned server public key in profile is invalid")?,
                ),
                (None, None) => None,
            };
            let socket = tokio::time::timeout(
                HANDSHAKE_TIMEOUT,
                TcpStream::connect((host.as_str(), *port)),
            )
            .await
            .context("TCP connect timed out")?
            .with_context(|| format!("connect to {host}:{port}"))?;
            socket.set_nodelay(true).ok();
            let handshake = handshake_initiator(socket, identity, expected.as_deref()).await?;
            let server_key = handshake.remote_static.clone();
            let sas = pilot_proto::crypto::sas_from_hash(&handshake.handshake_hash);
            let stream: BoxStream = boxed(handshake.stream);
            let mut connected = finish_hello(
                stream,
                version,
                "the server rejected the direct connection: check that this client key is authorized in server.json (authorized_clients) and that the pinned server key is correct",
            )
            .await?;
            connected.server_key = Some(server_key);
            connected.sas = Some(sas);
            Ok(connected)
        }
    }
}

async fn finish_hello(stream: BoxStream, version: &str, hint: &str) -> Result<Connected> {
    let mut conn = Connection::new(stream);
    let welcome = tokio::time::timeout(HANDSHAKE_TIMEOUT, conn.hello(version))
        .await
        .context("timed out waiting for Welcome")?
        .with_context(|| hint.to_string())?;
    Ok(Connected {
        conn,
        welcome,
        server_key: None,
        sas: None,
    })
}

/// A byte stream backed by an ssh child process's stdin/stdout.
struct SshStream {
    _child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl AsyncRead for SshStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for SshStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

/// Validate that a profile has a usable transport before touching the network.
pub fn validate_profile(profile: &Profile) -> Result<()> {
    match &profile.transport {
        Transport::Ssh { host, .. } => {
            if host.trim().is_empty() {
                bail!("SSH profile host must not be empty");
            }
        }
        Transport::Direct { host, port, .. } => {
            if host.trim().is_empty() {
                bail!("direct profile host must not be empty");
            }
            if *port == 0 {
                bail!("direct profile port must not be 0");
            }
        }
    }
    Ok(())
}
