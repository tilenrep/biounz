use anyhow::{bail, Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::message::Envelope;
use crate::MAX_FRAME;

/// Newline-delimited JSON frame reader. Enforces a hard cap on the length of
/// one line so a peer cannot make us allocate without bound.
pub struct FrameReader<R> {
    inner: R,
    buf: Vec<u8>,
    pos: usize,
    scanned: usize,
    max_frame: usize,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(8 * 1024),
            pos: 0,
            scanned: 0,
            max_frame: MAX_FRAME,
        }
    }

    /// Construct a reader with a smaller cap. Used by tests; production code
    /// uses `MAX_FRAME`.
    pub fn with_limit(inner: R, max_frame: usize) -> Self {
        Self {
            inner,
            buf: Vec::with_capacity(1024),
            pos: 0,
            scanned: 0,
            max_frame,
        }
    }

    /// Read the next envelope. Returns `Ok(None)` on a clean EOF at a frame
    /// boundary; a partial frame at EOF is an error.
    pub async fn next(&mut self) -> Result<Option<Envelope>> {
        loop {
            let search_start = self.pos + self.scanned;
            if let Some(nl) = self.buf[search_start..].iter().position(|b| *b == b'\n') {
                let end = search_start + nl;
                let line = &self.buf[self.pos..end];
                let line_len = line.len();
                if line_len > self.max_frame {
                    bail!("frame exceeds maximum size of {} bytes", self.max_frame);
                }
                let mut owned = Vec::with_capacity(line_len);
                owned.extend_from_slice(line);
                self.pos = end + 1;
                self.scanned = 0;
                self.compact();
                let text = std::str::from_utf8(&owned).context("frame is not valid UTF-8")?;
                if text.trim().is_empty() {
                    continue;
                }
                let env: Envelope =
                    serde_json::from_str(text).context("malformed JSON frame from peer")?;
                if env.v != crate::PROTOCOL_VERSION {
                    bail!(
                        "unsupported envelope version {} (expected {})",
                        env.v,
                        crate::PROTOCOL_VERSION
                    );
                }
                return Ok(Some(env));
            }

            if self.buf.len() - self.pos > self.max_frame {
                bail!("frame exceeds maximum size of {} bytes", self.max_frame);
            }

            self.scanned = self.buf.len() - self.pos;
            self.compact();
            let mut chunk = [0u8; 8192];
            let n = self.inner.read(&mut chunk).await.context("read frame")?;
            if n == 0 {
                if self.buf.len() == self.pos {
                    return Ok(None);
                }
                bail!("connection closed in the middle of a frame");
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    fn compact(&mut self) {
        if self.pos == 0 {
            return;
        }
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
            self.scanned = 0;
        } else if self.pos > 64 * 1024 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }
}

/// Newline-delimited JSON frame writer. Each call serializes exactly one
/// envelope and flushes it, so the Noise record layer sees complete messages.
pub struct FrameWriter<W> {
    inner: W,
}

impl<W: AsyncWrite + Unpin> FrameWriter<W> {
    pub fn new(inner: W) -> Self {
        Self { inner }
    }

    pub async fn send(&mut self, env: &Envelope) -> Result<()> {
        let mut json = serde_json::to_vec(env).context("serialize frame")?;
        if json.len() + 1 > MAX_FRAME {
            bail!("refusing to send frame larger than {} bytes", MAX_FRAME);
        }
        json.push(b'\n');
        self.inner.write_all(&json).await.context("write frame")?;
        self.inner.flush().await.context("flush frame")?;
        Ok(())
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        self.inner.shutdown().await.context("shutdown stream")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Msg;

    #[tokio::test]
    async fn roundtrips_frames() {
        let (a, b) = tokio::io::duplex(4096);
        let mut writer = FrameWriter::new(a);
        let mut reader = FrameReader::new(b);

        writer
            .send(&Envelope::new(
                1,
                Msg::Hello {
                    protocol_version: 1,
                    client_name: "test".into(),
                    client_version: "0.1.0".into(),
                },
            ))
            .await
            .unwrap();
        writer
            .send(&Envelope::new(
                2,
                Msg::FsList {
                    path: "/tmp".into(),
                    show_hidden: true,
                },
            ))
            .await
            .unwrap();

        let first = reader.next().await.unwrap().unwrap();
        assert_eq!(first.id, 1);
        assert!(matches!(first.msg, Msg::Hello { .. }));

        let second = reader.next().await.unwrap().unwrap();
        assert_eq!(second.id, 2);
        assert!(matches!(
            second.msg,
            Msg::FsList {
                show_hidden: true,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn reads_multi_megabyte_frame() {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let payload = "x".repeat(2 * 1024 * 1024);
        tokio::spawn(async move {
            let mut writer = FrameWriter::new(a);
            writer
                .send(&Envelope::new(
                    9,
                    Msg::Ok {
                        payload: serde_json::json!({ "blob": payload }),
                    },
                ))
                .await
                .unwrap();
        });
        let mut reader = FrameReader::new(b);
        let env = reader.next().await.unwrap().unwrap();
        assert_eq!(env.id, 9);
        match env.msg {
            Msg::Ok { payload } => {
                assert_eq!(payload["blob"].as_str().unwrap().len(), 2 * 1024 * 1024);
            }
            _ => panic!("expected ok"),
        }
    }

    #[tokio::test]
    async fn rejects_oversized_frame() {
        let (a, b) = tokio::io::duplex(4096);
        let mut writer = FrameWriter::new(a);
        let reader = FrameReader::with_limit(b, 64);
        writer.send(&Envelope::new(1, Msg::Ping)).await.unwrap();
        // Bypass FrameWriter's own cap by writing a long raw line.
        let (mut raw, b2) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let line = vec![b'x'; 128];
            raw.write_all(&line).await.unwrap();
            raw.write_all(b"\n").await.unwrap();
        });
        let mut reader2 = FrameReader::with_limit(b2, 64);
        let err = reader2.next().await.unwrap_err();
        assert!(err.to_string().contains("maximum size"));
        drop(writer);
        drop(reader);
    }

    #[tokio::test]
    async fn clean_eof_returns_none() {
        let (a, b) = tokio::io::duplex(64);
        drop(a);
        let mut reader = FrameReader::new(b);
        assert!(reader.next().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn partial_frame_at_eof_is_an_error() {
        let (mut a, b) = tokio::io::duplex(64);
        a.write_all(br#"{"v":1,"id":1"#).await.unwrap();
        drop(a);
        let mut reader = FrameReader::new(b);
        let err = reader.next().await.unwrap_err();
        assert!(err.to_string().contains("middle of a frame"));
    }
}
