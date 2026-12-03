use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use anyhow::{bail, Context as _, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::identity::Identity;
use crate::HANDSHAKE_TIMEOUT;

/// Noise XX with X25519, ChaChaPoly and BLAKE2s. XX gives mutual
/// authentication and forward secrecy; the client pin is checked against the
/// responder static key learned during the handshake.
pub const NOISE_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";

const MAX_HANDSHAKE_MSG: usize = 65_535;
const MAX_PLAINTEXT_RECORD: usize = 32 * 1024;
const MAX_CIPHERTEXT_RECORD: usize = MAX_PLAINTEXT_RECORD + 16;

pub struct HandshakeResult<S> {
    pub stream: NoiseStream<S>,
    /// The peer's static X25519 public key.
    pub remote_static: Vec<u8>,
    /// The Noise handshake hash (`h`) after the final handshake message.
    pub handshake_hash: Vec<u8>,
}

/// Derive a short authentication string from the Noise handshake hash.
///
/// Six groups of three decimal digits (18 digits) from the first 24 bytes.
/// Comparing this out of band authenticates the specific handshake, including
/// its ephemeral keys, and therefore defeats a first-connection MITM.
pub fn sas_from_hash(hash: &[u8]) -> String {
    let mut groups = Vec::with_capacity(6);
    for chunk in hash.chunks(4).take(6) {
        let mut bytes = [0u8; 4];
        bytes[..chunk.len()].copy_from_slice(chunk);
        groups.push(format!("{:03}", u32::from_le_bytes(bytes) % 1000));
    }
    groups.join(" ")
}

/// Client side of the Noise XX handshake.
///
/// If `expected_server` is set it must match the responder static key, or the
/// handshake is aborted (before the client reveals its own static key).
pub async fn handshake_initiator<S>(
    mut stream: S,
    identity: &Identity,
    expected_server: Option<&[u8]>,
) -> Result<HandshakeResult<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (transport, remote_static, handshake_hash) = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        handshake_initiator_inner(&mut stream, identity, expected_server),
    )
    .await
    .context("Noise handshake timed out")??;
    Ok(HandshakeResult {
        stream: NoiseStream::new(stream, transport),
        remote_static,
        handshake_hash,
    })
}

async fn handshake_initiator_inner<S>(
    stream: &mut S,
    identity: &Identity,
    expected_server: Option<&[u8]>,
) -> Result<(snow::TransportState, Vec<u8>, Vec<u8>)>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let params = NOISE_PARAMS.parse().context("parse Noise parameters")?;
    let mut handshake = snow::Builder::new(params)
        .local_private_key(identity.private_key())
        .context("load local static key")?
        .build_initiator()
        .context("build Noise initiator")?;

    // -> e
    let mut buf = vec![0u8; MAX_HANDSHAKE_MSG];
    let n = handshake
        .write_message(&[], &mut buf)
        .context("write Noise message 1")?;
    write_handshake_msg(stream, &buf[..n]).await?;

    // <- e, ee, s, es
    let msg = read_handshake_msg(stream).await?;
    handshake
        .read_message(&msg, &mut buf)
        .context("read Noise message 2")?;
    let remote = handshake
        .get_remote_static()
        .context("responder did not present a static key")?
        .to_vec();

    if let Some(expected) = expected_server {
        if expected != remote.as_slice() {
            bail!(
                "server key mismatch: pinned {}, presented {}",
                crate::identity::fingerprint(expected),
                crate::identity::fingerprint(&remote)
            );
        }
    }

    // -> s, se
    let n = handshake
        .write_message(&[], &mut buf)
        .context("write Noise message 3")?;
    write_handshake_msg(stream, &buf[..n]).await?;

    let handshake_hash = handshake.get_handshake_hash().to_vec();
    let transport = handshake
        .into_transport_mode()
        .context("enter Noise transport mode")?;
    Ok((transport, remote, handshake_hash))
}

/// Server side of the Noise XX handshake. `authorize` is called with the
/// client's static public key; returning false aborts the connection.
pub async fn handshake_responder<S, F>(
    mut stream: S,
    identity: &Identity,
    authorize: F,
) -> Result<HandshakeResult<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&[u8]) -> bool,
{
    let (transport, remote_static, handshake_hash) = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        handshake_responder_inner(&mut stream, identity, authorize),
    )
    .await
    .context("Noise handshake timed out")??;
    Ok(HandshakeResult {
        stream: NoiseStream::new(stream, transport),
        remote_static,
        handshake_hash,
    })
}

async fn handshake_responder_inner<S, F>(
    stream: &mut S,
    identity: &Identity,
    authorize: F,
) -> Result<(snow::TransportState, Vec<u8>, Vec<u8>)>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnOnce(&[u8]) -> bool,
{
    let params = NOISE_PARAMS.parse().context("parse Noise parameters")?;
    let mut handshake = snow::Builder::new(params)
        .local_private_key(identity.private_key())
        .context("load local static key")?
        .build_responder()
        .context("build Noise responder")?;

    // -> e
    let msg = read_handshake_msg(stream).await?;
    let mut buf = vec![0u8; MAX_HANDSHAKE_MSG];
    handshake
        .read_message(&msg, &mut buf)
        .context("read Noise message 1")?;

    // <- e, ee, s, es
    let n = handshake
        .write_message(&[], &mut buf)
        .context("write Noise message 2")?;
    write_handshake_msg(stream, &buf[..n]).await?;

    // -> s, se
    let msg = read_handshake_msg(stream).await?;
    handshake
        .read_message(&msg, &mut buf)
        .context("read Noise message 3")?;

    let remote = handshake
        .get_remote_static()
        .context("initiator did not present a static key")?
        .to_vec();
    if !authorize(&remote) {
        bail!(
            "client key {} is not authorized",
            crate::identity::fingerprint(&remote)
        );
    }

    let handshake_hash = handshake.get_handshake_hash().to_vec();
    let transport = handshake
        .into_transport_mode()
        .context("enter Noise transport mode")?;
    Ok((transport, remote, handshake_hash))
}

async fn write_handshake_msg<W: AsyncWrite + Unpin>(stream: &mut W, data: &[u8]) -> Result<()> {
    if data.len() > MAX_HANDSHAKE_MSG {
        bail!("Noise handshake message too large");
    }
    stream
        .write_all(&(data.len() as u32).to_be_bytes())
        .await
        .context("write handshake length")?;
    stream
        .write_all(data)
        .await
        .context("write handshake message")?;
    stream.flush().await.context("flush handshake message")?;
    Ok(())
}

async fn read_handshake_msg<R: AsyncRead + Unpin>(stream: &mut R) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    stream
        .read_exact(&mut len)
        .await
        .context("read handshake length")?;
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > MAX_HANDSHAKE_MSG {
        bail!("invalid Noise handshake message length {len}");
    }
    let mut data = vec![0u8; len];
    stream
        .read_exact(&mut data)
        .await
        .context("read handshake message")?;
    Ok(data)
}

/// An encrypted byte stream: Noise transport records over an inner stream.
///
/// The framing layer writes exactly one JSON frame per flush, so each frame is
/// split into records of at most 32 KiB.
pub struct NoiseStream<S> {
    inner: S,
    transport: snow::TransportState,
    plain: VecDeque<u8>,
    read_len: [u8; 4],
    read_len_have: usize,
    read_payload: Vec<u8>,
    read_payload_have: usize,
    reading_payload: bool,
    write_plain: Vec<u8>,
    write_pending: Vec<u8>,
    write_pending_off: usize,
}

impl<S> NoiseStream<S> {
    fn new(inner: S, transport: snow::TransportState) -> Self {
        Self {
            inner,
            transport,
            plain: VecDeque::new(),
            read_len: [0; 4],
            read_len_have: 0,
            read_payload: Vec::new(),
            read_payload_have: 0,
            reading_payload: false,
            write_plain: Vec::new(),
            write_pending: Vec::new(),
            write_pending_off: 0,
        }
    }
}

fn other<E: std::fmt::Display>(e: E) -> io::Error {
    io::Error::other(e.to_string())
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for NoiseStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let this = &mut *self;
        loop {
            if !this.plain.is_empty() {
                let n = buf.remaining().min(this.plain.len());
                let chunk: Vec<u8> = this.plain.drain(..n).collect();
                buf.put_slice(&chunk);
                return Poll::Ready(Ok(()));
            }
            if this.reading_payload {
                let dst = &mut this.read_payload[this.read_payload_have..];
                let mut rb = ReadBuf::new(dst);
                match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                    Poll::Ready(Ok(())) => {
                        let n = rb.filled().len();
                        if n == 0 {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "encrypted stream closed in the middle of a record",
                            )));
                        }
                        this.read_payload_have += n;
                        if this.read_payload_have == this.read_payload.len() {
                            let payload = std::mem::take(&mut this.read_payload);
                            let mut out = vec![0u8; payload.len()];
                            let n = this
                                .transport
                                .read_message(&payload, &mut out)
                                .map_err(other)?;
                            this.plain.extend(&out[..n]);
                            this.reading_payload = false;
                            this.read_payload_have = 0;
                        }
                    }
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return Poll::Pending,
                }
            } else {
                let dst = &mut this.read_len[this.read_len_have..];
                let mut rb = ReadBuf::new(dst);
                match Pin::new(&mut this.inner).poll_read(cx, &mut rb) {
                    Poll::Ready(Ok(())) => {
                        let n = rb.filled().len();
                        if n == 0 {
                            if this.read_len_have == 0 {
                                return Poll::Ready(Ok(()));
                            }
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "encrypted stream closed in the middle of a length prefix",
                            )));
                        }
                        this.read_len_have += n;
                        if this.read_len_have == 4 {
                            let len = u32::from_be_bytes(this.read_len) as usize;
                            if len == 0 || len > MAX_CIPHERTEXT_RECORD {
                                return Poll::Ready(Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    format!("invalid Noise record length {len}"),
                                )));
                            }
                            this.read_payload = vec![0u8; len];
                            this.read_payload_have = 0;
                            this.read_len_have = 0;
                            this.reading_payload = true;
                        }
                    }
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Pending => return Poll::Pending,
                }
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for NoiseStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.write_plain.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        while !this.write_plain.is_empty() {
            let take = this.write_plain.len().min(MAX_PLAINTEXT_RECORD);
            let chunk: Vec<u8> = this.write_plain.drain(..take).collect();
            let mut cipher = vec![0u8; chunk.len() + 16];
            let n = this
                .transport
                .write_message(&chunk, &mut cipher)
                .map_err(other)?;
            this.write_pending
                .extend_from_slice(&(n as u32).to_be_bytes());
            this.write_pending.extend_from_slice(&cipher[..n]);
        }

        while this.write_pending_off < this.write_pending.len() {
            let remaining = &this.write_pending[this.write_pending_off..];
            match Pin::new(&mut this.inner).poll_write(cx, remaining) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write encrypted record",
                    )));
                }
                Poll::Ready(Ok(n)) => this.write_pending_off += n,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        this.write_pending.clear();
        this.write_pending_off = 0;

        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(())),
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.as_mut().poll_flush(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => {}
        }
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::decode_public_key;

    #[tokio::test]
    async fn noise_handshake_between_static_keys() {
        let server_identity = Identity::generate().unwrap();
        let client_identity = Identity::generate().unwrap();
        let server_pub = server_identity.public_key().to_vec();
        let client_pub = client_identity.public_key().to_vec();

        let (a, b) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(async move {
            handshake_responder(a, &server_identity, |key| key == client_pub).await
        });
        let client = handshake_initiator(b, &client_identity, Some(&server_pub))
            .await
            .unwrap();
        let server = server.await.unwrap().unwrap();
        assert_eq!(client.remote_static, server_pub);
        assert_eq!(server.remote_static, client_identity.public_key());
    }

    #[tokio::test]
    async fn wrong_pinned_server_key_is_rejected() {
        let server_identity = Identity::generate().unwrap();
        let client_identity = Identity::generate().unwrap();
        let wrong = Identity::generate().unwrap().public_key().to_vec();
        let client_pub = client_identity.public_key().to_vec();
        let server_pub = server_identity.public_key().to_vec();

        let (a, b) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            handshake_responder(a, &server_identity, |key| key == client_pub).await
        });
        let err = match handshake_initiator(b, &client_identity, Some(&wrong)).await {
            Ok(_) => panic!("wrong pin must fail"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("mismatch"));
        // The presented key is the real server key.
        assert!(err
            .to_string()
            .contains(&crate::identity::fingerprint(&server_pub)[..8]));
    }

    #[tokio::test]
    async fn unauthorized_client_key_is_rejected() {
        let server_identity = Identity::generate().unwrap();
        let client_identity = Identity::generate().unwrap();
        let server_pub = server_identity.public_key().to_vec();

        let (a, b) = tokio::io::duplex(64 * 1024);
        let server =
            tokio::spawn(async move { handshake_responder(a, &server_identity, |_| false).await });
        let client = handshake_initiator(b, &client_identity, Some(&server_pub)).await;
        let server_err = match server.await.unwrap() {
            Ok(_) => panic!("unauthorized client must be rejected"),
            Err(err) => err,
        };
        assert!(server_err.to_string().contains("not authorized"));
        // The client completed its side but cannot use the stream.
        let mut client = client.unwrap();
        let mut buf = [0u8; 8];
        let n = client.stream.read(&mut buf).await.unwrap_or(0);
        assert_eq!(n, 0);
    }

    #[test]
    fn sas_is_deterministic_and_hash_dependent() {
        let a = [1u8; 32];
        let b = [2u8; 32];
        let first = sas_from_hash(&a);
        assert_eq!(first, sas_from_hash(&a));
        assert_ne!(first, sas_from_hash(&b));
        let groups: Vec<&str> = first.split(' ').collect();
        assert_eq!(groups.len(), 6);
        for group in groups {
            assert_eq!(group.len(), 3);
            assert!(group.chars().all(|c| c.is_ascii_digit()));
        }
    }

    #[test]
    fn parses_public_key_from_config() {
        let identity = Identity::generate().unwrap();
        let key = decode_public_key(&identity.public_b64()).unwrap();
        assert_eq!(key, identity.public_key());
    }
}
