use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::DEFAULT_DIRECT_PORT;

/// Configuration directory: `$PILOT_CONFIG_DIR`, else
/// `$XDG_CONFIG_HOME/pilot`, else `$HOME/.config/pilot`.
pub fn config_dir() -> PathBuf {
    if let Some(dir) = env::var_os("PILOT_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join("pilot");
    }
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".config").join("pilot");
    }
    PathBuf::from(".config").join("pilot")
}

pub fn server_config_path() -> PathBuf {
    config_dir().join("server.json")
}

pub fn client_config_path() -> PathBuf {
    config_dir().join("client.json")
}

// ---------------------------------------------------------------------------
// Server configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthorizedClient {
    /// Base64 X25519 public key.
    pub public_key: String,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Features {
    #[serde(default = "yes")]
    pub exec: bool,
    #[serde(default = "yes")]
    pub files: bool,
    #[serde(default = "yes")]
    pub processes: bool,
    #[serde(default = "yes")]
    pub services: bool,
    #[serde(default = "yes")]
    pub logs: bool,
}

fn yes() -> bool {
    true
}

impl Default for Features {
    fn default() -> Self {
        Self {
            exec: true,
            files: true,
            processes: true,
            services: true,
            logs: true,
        }
    }
}

/// Optional integration with the `moduled` scheduler daemon. Pilot invokes the
/// binary and (optionally) systemd; it never opens the scheduler database.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModuledConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Absolute path or bare binary name looked up on PATH.
    #[serde(default = "default_moduled_binary")]
    pub binary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modules: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<PathBuf>,
    /// Optional systemd unit used for lifecycle actions and logs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
}

fn default_moduled_binary() -> String {
    "moduled".to_string()
}

impl Default for ModuledConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            binary: default_moduled_binary(),
            modules: None,
            state: None,
            service: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerConfig {
    /// Address used by `pilotd serve` when `--listen` is not given.
    #[serde(default = "default_listen")]
    pub listen: String,
    /// Path to the server X25519 identity. Defaults to `server.key` next to
    /// this config file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_path: Option<PathBuf>,
    #[serde(default)]
    pub authorized_clients: Vec<AuthorizedClient>,
    /// Filesystem roots file operations are confined to.
    #[serde(default = "default_roots")]
    pub file_roots: Vec<PathBuf>,
    /// Optional append-only JSON-lines audit log. Created 0600.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_log: Option<PathBuf>,
    #[serde(default)]
    pub moduled: ModuledConfig,
    #[serde(default)]
    pub features: Features,
}

fn default_listen() -> String {
    format!("127.0.0.1:{DEFAULT_DIRECT_PORT}")
}

fn default_roots() -> Vec<PathBuf> {
    vec![PathBuf::from("/")]
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            identity_path: None,
            authorized_clients: Vec::new(),
            file_roots: default_roots(),
            audit_log: None,
            moduled: ModuledConfig::default(),
            features: Features::default(),
        }
    }
}

impl ServerConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("read server config {}", path.display()))?;
        let config: Self = serde_json::from_str(&text)
            .with_context(|| format!("parse server config {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    /// Load a config, or create a default one (with a fresh server identity)
    /// on first run.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        if path.exists() {
            return Self::load(path);
        }
        let config = Self::default();
        config.save(path)?;
        Ok(config)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        write_private_file(path, &serde_json::to_vec_pretty(self)?)
    }

    pub fn validate(&self) -> Result<()> {
        if self.listen.trim().is_empty() {
            bail!("server listen address must not be empty");
        }
        if self.file_roots.is_empty() {
            bail!("server config must define at least one file root");
        }
        for root in &self.file_roots {
            if !root.is_absolute() {
                bail!("file root {} must be an absolute path", root.display());
            }
        }
        if self.moduled.binary.trim().is_empty() {
            bail!("moduled.binary must not be empty");
        }
        for (name, path) in [
            ("moduled.modules", self.moduled.modules.as_ref()),
            ("moduled.state", self.moduled.state.as_ref()),
        ] {
            if let Some(path) = path {
                if !path.is_absolute() {
                    bail!("{name} must be an absolute path when set");
                }
            }
        }
        if let Some(service) = &self.moduled.service {
            if service.trim().is_empty() {
                bail!("moduled.service must not be empty when set");
            }
        }
        for client in &self.authorized_clients {
            crate::identity::decode_public_key(&client.public_key).with_context(|| {
                format!(
                    "authorized client {} has an invalid public key",
                    if client.label.is_empty() {
                        &client.public_key
                    } else {
                        &client.label
                    }
                )
            })?;
        }
        Ok(())
    }

    /// Identity path resolved next to the config file.
    pub fn resolved_identity_path(&self, config_path: &Path) -> PathBuf {
        self.identity_path.clone().unwrap_or_else(|| {
            config_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("server.key")
        })
    }

    pub fn is_authorized(&self, public_key: &[u8]) -> bool {
        self.authorized_clients.iter().any(|client| {
            crate::identity::decode_public_key(&client.public_key)
                .map(|key| key == public_key)
                .unwrap_or(false)
        })
    }

    pub fn capabilities(&self) -> Vec<String> {
        use crate::message::capabilities as caps;
        let mut out = vec![caps::SYSINFO.to_string(), caps::STREAM_CANCEL.to_string()];
        if self.features.exec {
            out.push(caps::EXEC.to_string());
        }
        if self.features.files {
            out.push(caps::FILES.to_string());
        }
        if self.features.processes {
            out.push(caps::PROCESSES.to_string());
        }
        if self.features.services {
            out.push(caps::SERVICES.to_string());
        }
        if self.features.logs {
            out.push(caps::LOGS.to_string());
        }
        out.push(caps::DIRECT_NOISE.to_string());
        if self.moduled.enabled {
            out.push(caps::MODULED.to_string());
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Client configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Transport {
    /// Spawn the system OpenSSH client; the SSH channel provides encryption and
    /// server authentication.
    Ssh {
        host: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        identity: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_command: Option<String>,
        /// Extra argv elements passed to `ssh` before the destination, for
        /// example `["-o", "StrictHostKeyChecking=yes"]` or `["-J", "jump"]`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        ssh_options: Vec<String>,
    },
    /// Direct TCP with a Noise XX handshake and a pinned server key.
    Direct {
        host: String,
        #[serde(default = "default_direct_port")]
        port: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_public_key: Option<String>,
    },
}

fn default_direct_port() -> u16 {
    DEFAULT_DIRECT_PORT
}

impl Transport {
    pub fn kind(&self) -> &'static str {
        match self {
            Transport::Ssh { .. } => "ssh",
            Transport::Direct { .. } => "direct",
        }
    }

    pub fn encryption(&self) -> &'static str {
        match self {
            Transport::Ssh { .. } => "SSH channel",
            Transport::Direct { .. } => "Noise XX E2E",
        }
    }

    pub fn target(&self) -> String {
        match self {
            Transport::Ssh { host, user, .. } => match user {
                Some(user) => format!("{user}@{host}"),
                None => host.clone(),
            },
            Transport::Direct { host, port, .. } => format!("{host}:{port}"),
        }
    }

    pub fn server_public_key(&self) -> Option<&str> {
        match self {
            Transport::Ssh { .. } => None,
            Transport::Direct {
                server_public_key, ..
            } => server_public_key.as_deref(),
        }
    }

    pub fn set_server_public_key(&mut self, key: Option<String>) {
        if let Transport::Direct {
            server_public_key, ..
        } = self
        {
            *server_public_key = key;
        }
    }

    pub fn ssh_remote_command(&self) -> String {
        match self {
            Transport::Ssh { remote_command, .. } => remote_command
                .clone()
                .unwrap_or_else(|| "pilotd --stdio".to_string()),
            Transport::Direct { .. } => String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    pub transport: Transport,
}

impl Profile {
    pub fn new(name: impl Into<String>, transport: Transport) -> Self {
        Self {
            name: name.into(),
            transport,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ClientConfig {
    #[serde(default)]
    pub profiles: Vec<Profile>,
    /// Screen the TUI should open on next launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_screen: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_profile: Option<String>,
    /// TUI scrollback limit for shell and logs (clamped to 100..=100_000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrollback_lines: Option<usize>,
}

impl ClientConfig {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(path)
            .with_context(|| format!("read client config {}", path.display()))?;
        let config: Self = serde_json::from_str(&text)
            .with_context(|| format!("parse client config {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        write_private_file(path, &serde_json::to_vec_pretty(self)?)
    }

    pub fn validate(&self) -> Result<()> {
        for (i, profile) in self.profiles.iter().enumerate() {
            if profile.name.trim().is_empty() {
                bail!("profile at index {i} has an empty name");
            }
            if self.profiles[..i].iter().any(|p| p.name == profile.name) {
                bail!("duplicate profile name {}", profile.name);
            }
            match &profile.transport {
                Transport::Ssh {
                    host, ssh_options, ..
                } => {
                    if host.trim().is_empty() {
                        bail!("profile {} has an empty host", profile.name);
                    }
                    for option in ssh_options {
                        if option.is_empty() {
                            bail!("profile {} has an empty ssh option", profile.name);
                        }
                        if option.contains('\0') {
                            bail!("profile {} has an ssh option containing NUL", profile.name);
                        }
                    }
                }
                Transport::Direct { host, .. } => {
                    if host.trim().is_empty() {
                        bail!("profile {} has an empty host", profile.name);
                    }
                }
            }
        }
        if let Some(limit) = self.scrollback_lines {
            if !(100..=100_000).contains(&limit) {
                bail!("scrollback_lines must be between 100 and 100000");
            }
        }
        Ok(())
    }

    pub fn find(&self, name: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.name == name)
    }

    pub fn find_mut(&mut self, name: &str) -> Option<&mut Profile> {
        self.profiles.iter_mut().find(|p| p.name == name)
    }

    pub fn upsert(&mut self, profile: Profile) {
        if let Some(existing) = self.find_mut(&profile.name) {
            *existing = profile;
        } else {
            self.profiles.push(profile);
        }
    }

    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.profiles.len();
        self.profiles.retain(|p| p.name != name);
        self.profiles.len() != before
    }
}

/// Write a file that may contain trust material: parent directory 0700, file
/// 0600 on Unix.
fn write_private_file(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        create_dir_private(parent)?;
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true).mode(0o600);
        let mut file = opts
            .open(path)
            .with_context(|| format!("write {}", path.display()))?;
        file.write_all(data)?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        fs::write(path, data).with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

fn create_dir_private(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .with_context(|| format!("create directory {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path).with_context(|| format!("create directory {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_config_defaults_and_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.json");
        let config = ServerConfig {
            authorized_clients: vec![AuthorizedClient {
                public_key: crate::Identity::generate().unwrap().public_b64(),
                label: "laptop".into(),
            }],
            file_roots: vec![dir.path().to_path_buf()],
            ..ServerConfig::default()
        };
        config.save(&path).unwrap();
        let loaded = ServerConfig::load(&path).unwrap();
        assert_eq!(loaded, config);
        assert!(loaded.features.exec);
        assert!(loaded.capabilities().contains(&"files".to_string()));
    }

    #[test]
    fn moduled_config_validation() {
        let good = ServerConfig {
            moduled: ModuledConfig {
                enabled: true,
                binary: "moduled".into(),
                modules: Some(PathBuf::from("/srv/modules")),
                state: Some(PathBuf::from("/var/lib/moduled")),
                service: Some("moduled.service".into()),
            },
            ..ServerConfig::default()
        };
        good.validate().unwrap();
        assert!(good.capabilities().contains(&"moduled".to_string()));

        let no_binary = ServerConfig {
            moduled: ModuledConfig {
                binary: "  ".into(),
                ..ModuledConfig::default()
            },
            ..ServerConfig::default()
        };
        assert!(no_binary.validate().is_err());

        let relative = ServerConfig {
            moduled: ModuledConfig {
                modules: Some(PathBuf::from("modules")),
                ..ModuledConfig::default()
            },
            ..ServerConfig::default()
        };
        assert!(relative.validate().is_err());

        let empty_service = ServerConfig {
            moduled: ModuledConfig {
                service: Some(" ".into()),
                ..ModuledConfig::default()
            },
            ..ServerConfig::default()
        };
        assert!(empty_service.validate().is_err());
        assert!(!ServerConfig::default()
            .capabilities()
            .contains(&"moduled".to_string()));
    }

    #[test]
    fn server_config_rejects_relative_root() {
        let config = ServerConfig {
            file_roots: vec![PathBuf::from("relative")],
            ..ServerConfig::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn server_config_allows_missing_optional_fields() {
        let config: ServerConfig =
            serde_json::from_str(r#"{"authorized_clients":[],"file_roots":["/tmp"]}"#).unwrap();
        assert_eq!(config.listen, "127.0.0.1:7777");
        assert!(config.features.processes);
    }

    #[test]
    fn client_config_roundtrip_and_transports() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        let mut config = ClientConfig::default();
        config.upsert(Profile::new(
            "laptop",
            Transport::Ssh {
                host: "example.com".into(),
                port: Some(2222),
                user: Some("root".into()),
                identity: None,
                remote_command: Some("pilotd --stdio".into()),
                ssh_options: vec!["-o".into(), "StrictHostKeyChecking=yes".into()],
            },
        ));
        config.upsert(Profile::new(
            "box",
            Transport::Direct {
                host: "10.0.0.5".into(),
                port: 7777,
                server_public_key: Some("AAAA".into()),
            },
        ));
        config.save(&path).unwrap();
        let mut loaded = ClientConfig::load(&path).unwrap();
        assert_eq!(loaded.profiles.len(), 2);
        assert_eq!(loaded.profiles[0].transport.kind(), "ssh");
        assert_eq!(loaded.profiles[1].transport.target(), "10.0.0.5:7777");
        assert_eq!(
            loaded.profiles[1].transport.server_public_key(),
            Some("AAAA")
        );
        assert!(loaded.remove("box"));
        assert!(!loaded.remove("box"));
    }

    #[test]
    fn transport_json_is_tagged() {
        let json = serde_json::to_string(&Transport::Direct {
            host: "h".into(),
            port: 1,
            server_public_key: None,
        })
        .unwrap();
        assert!(json.contains(r#""type":"direct""#));
        let ssh = serde_json::to_string(&Transport::Ssh {
            host: "h".into(),
            port: None,
            user: None,
            identity: None,
            remote_command: None,
            ssh_options: Vec::new(),
        })
        .unwrap();
        assert!(ssh.contains(r#""type":"ssh""#));
        assert!(!ssh.contains("port"));
    }

    #[test]
    fn ssh_options_and_scrollback_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.json");
        let mut config = ClientConfig {
            scrollback_lines: Some(1234),
            ..ClientConfig::default()
        };
        config.upsert(Profile::new(
            "sshbox",
            Transport::Ssh {
                host: "host".into(),
                port: None,
                user: None,
                identity: None,
                remote_command: None,
                ssh_options: vec![
                    "-o".into(),
                    "StrictHostKeyChecking=yes".into(),
                    "-J".into(),
                    "jump".into(),
                ],
            },
        ));
        config.save(&path).unwrap();
        let loaded = ClientConfig::load(&path).unwrap();
        assert_eq!(loaded.scrollback_lines, Some(1234));
        match &loaded.profiles[0].transport {
            Transport::Ssh { ssh_options, .. } => {
                assert_eq!(
                    ssh_options,
                    &["-o", "StrictHostKeyChecking=yes", "-J", "jump"]
                );
            }
            _ => panic!("expected ssh"),
        }
        let mut bad = loaded.clone();
        bad.scrollback_lines = Some(1);
        assert!(bad.validate().is_err());
        if let Transport::Ssh { ssh_options, .. } = &mut bad.profiles[0].transport {
            ssh_options.push(String::new());
        }
        bad.scrollback_lines = None;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn duplicate_profile_names_are_rejected() {
        let config = ClientConfig {
            profiles: vec![
                Profile::new(
                    "a",
                    Transport::Direct {
                        host: "h".into(),
                        port: 1,
                        server_public_key: None,
                    },
                ),
                Profile::new(
                    "a",
                    Transport::Direct {
                        host: "h".into(),
                        port: 1,
                        server_public_key: None,
                    },
                ),
            ],
            ..ClientConfig::default()
        };
        assert!(config.validate().is_err());
    }
}
