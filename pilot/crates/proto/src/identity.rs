use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::crypto::NOISE_PARAMS;

const KEY_VERSION: u32 = 1;

/// An X25519 identity keypair used for the Noise handshake.
#[derive(Clone)]
pub struct Identity {
    private: Vec<u8>,
    public: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
struct KeyFile {
    version: u32,
    algorithm: String,
    private_key: String,
    public_key: String,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity")
            .field("public_key", &self.public_b64())
            .field("fingerprint", &self.fingerprint())
            .finish_non_exhaustive()
    }
}

impl Identity {
    /// Generate a fresh X25519 keypair using snow's key generation.
    pub fn generate() -> Result<Self> {
        let params = NOISE_PARAMS
            .parse()
            .context("invalid Noise parameter string")?;
        let keypair = snow::Builder::new(params)
            .generate_keypair()
            .context("generate X25519 keypair")?;
        Ok(Self {
            private: keypair.private,
            public: keypair.public,
        })
    }

    pub fn from_parts(private: Vec<u8>, public: Vec<u8>) -> Result<Self> {
        if private.len() != 32 {
            bail!("private key must be 32 bytes, got {}", private.len());
        }
        if public.len() != 32 {
            bail!("public key must be 32 bytes, got {}", public.len());
        }
        Ok(Self { private, public })
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("read identity key {}", path.display()))?;
        let file: KeyFile = serde_json::from_str(&text)
            .with_context(|| format!("parse identity key {}", path.display()))?;
        if file.version != KEY_VERSION {
            bail!("unsupported key file version {}", file.version);
        }
        if file.algorithm != "x25519" {
            bail!("unsupported key algorithm {}", file.algorithm);
        }
        let private = B64.decode(file.private_key).context("decode private key")?;
        let public = B64.decode(file.public_key).context("decode public key")?;
        Self::from_parts(private, public)
    }

    pub fn load_or_generate(path: &Path) -> Result<Self> {
        if path.exists() {
            Self::load(path)
        } else {
            let identity = Self::generate()?;
            identity.save(path, false)?;
            Ok(identity)
        }
    }

    /// Persist the key with 0600 permissions on Unix.
    pub fn save(&self, path: &Path, force: bool) -> Result<()> {
        if path.exists() && !force {
            bail!(
                "refusing to overwrite existing key {} (use --force)",
                path.display()
            );
        }
        if let Some(parent) = path.parent() {
            create_private_dir(parent)?;
        }
        let file = KeyFile {
            version: KEY_VERSION,
            algorithm: "x25519".into(),
            private_key: B64.encode(&self.private),
            public_key: B64.encode(&self.public),
        };
        let json = serde_json::to_vec_pretty(&file)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true).mode(0o600);
            let mut out = opts
                .open(path)
                .with_context(|| format!("create key {}", path.display()))?;
            out.write_all(&json)?;
            out.sync_all()?;
        }
        #[cfg(not(unix))]
        {
            fs::write(path, &json)?;
        }
        Ok(())
    }

    pub fn private_key(&self) -> &[u8] {
        &self.private
    }

    pub fn public_key(&self) -> &[u8] {
        &self.public
    }

    pub fn public_b64(&self) -> String {
        B64.encode(&self.public)
    }

    /// Human-readable SHA-256 fingerprint of the public key, as uppercase hex
    /// groups of four separated by colons.
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.public)
    }

    /// Compact (no separators) lowercase hex fingerprint, useful for config
    /// comparisons and logs.
    pub fn fingerprint_compact(&self) -> String {
        hex::encode(Sha256::digest(&self.public))
    }
}

/// SHA-256 fingerprint of a raw X25519 public key.
pub fn fingerprint(public_key: &[u8]) -> String {
    let digest = Sha256::digest(public_key);
    let hex = hex::encode_upper(digest);
    hex.as_bytes()
        .chunks(4)
        .map(|c| std::str::from_utf8(c).unwrap_or_default().to_string())
        .collect::<Vec<_>>()
        .join(":")
}

/// Decode a base64 public key from config.
pub fn decode_public_key(encoded: &str) -> Result<Vec<u8>> {
    let key = B64
        .decode(encoded.trim())
        .context("public key is not valid base64")?;
    if key.len() != 32 {
        bail!("public key must be 32 bytes, got {}", key.len());
    }
    Ok(key)
}

/// Normalize a fingerprint for tolerant comparison: strip separators, lowercase.
pub fn normalize_fingerprint(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

pub fn default_server_key_path(config_dir: &Path) -> PathBuf {
    config_dir.join("server.key")
}

pub fn default_client_key_path(config_dir: &Path) -> PathBuf {
    config_dir.join("identity.key")
}

fn create_private_dir(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(path)
            .with_context(|| format!("create config directory {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
            .with_context(|| format!("create config directory {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keygen_save_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.key");
        let identity = Identity::generate().unwrap();
        identity.save(&path, false).unwrap();

        let loaded = Identity::load(&path).unwrap();
        assert_eq!(loaded.public_key(), identity.public_key());
        assert_eq!(loaded.fingerprint(), identity.fingerprint());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        assert!(identity.save(&path, false).is_err());
        identity.save(&path, true).unwrap();
    }

    #[test]
    fn fingerprint_is_grouped_hex_and_stable() {
        let identity = Identity::generate().unwrap();
        let fp = identity.fingerprint();
        assert_eq!(fp.len(), 64 + 15);
        assert!(fp.contains(':'));
        assert_eq!(normalize_fingerprint(&fp), identity.fingerprint_compact());
    }

    #[test]
    fn public_key_base64_roundtrip() {
        let identity = Identity::generate().unwrap();
        let decoded = decode_public_key(&identity.public_b64()).unwrap();
        assert_eq!(decoded, identity.public_key());
        assert!(decode_public_key("not base64!!!").is_err());
        assert!(decode_public_key(&B64.encode([1u8; 5])).is_err());
    }
}
