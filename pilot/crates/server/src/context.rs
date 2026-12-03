use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use pilot_proto::config::ServerConfig;
use pilot_proto::{identity, Identity};

use crate::log_warn;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    /// Reached through `ssh host pilotd --stdio`; sshd authenticated the
    /// server, so no Noise layer is used.
    Stdio,
    /// Direct TCP secured with Noise XX.
    Direct,
}

/// Immutable per-process server state shared by every connection.
pub struct ServerContext {
    pub config: ServerConfig,
    pub identity: Identity,
    /// Canonicalized file roots. Unusable roots are logged and skipped.
    pub roots: Vec<PathBuf>,
    pub transport: TransportKind,
}

impl ServerContext {
    pub fn new(config: ServerConfig, identity: Identity) -> Arc<Self> {
        let mut roots = Vec::new();
        for root in &config.file_roots {
            match root.canonicalize() {
                Ok(canonical) => roots.push(canonical),
                Err(err) => log_warn!("ignoring file root {}: {err}", root.display()),
            }
        }
        Arc::new(Self {
            config,
            identity,
            roots,
            transport: TransportKind::Stdio,
        })
    }

    pub fn with_transport(self: &Arc<Self>, transport: TransportKind) -> Arc<Self> {
        Arc::new(Self {
            config: self.config.clone(),
            identity: self.identity.clone(),
            roots: self.roots.clone(),
            transport,
        })
    }

    /// Server public key advertised in `Welcome` on the direct transport.
    pub fn advertised_public_key(&self) -> Option<String> {
        match self.transport {
            TransportKind::Direct => Some(self.identity.public_b64()),
            TransportKind::Stdio => None,
        }
    }

    pub fn capabilities(&self) -> Vec<String> {
        self.config.capabilities()
    }

    pub fn fingerprint(&self) -> String {
        identity::fingerprint(self.identity.public_key())
    }

    pub fn load(config_path: &std::path::Path) -> Result<(ServerConfig, Identity)> {
        let config = ServerConfig::load_or_create(config_path)?;
        let identity_path = config.resolved_identity_path(config_path);
        let identity = Identity::load_or_generate(&identity_path)
            .with_context(|| format!("load server identity {}", identity_path.display()))?;
        let ctx = Self::new(config, identity.clone());
        Ok((ctx.config.clone(), identity))
    }
}
