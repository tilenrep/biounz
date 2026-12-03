use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::PROTOCOL_VERSION;

/// One newline-delimited JSON envelope. `id` correlates requests, streaming
/// events and responses; the handshake uses id 0.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Envelope {
    #[serde(default = "default_version")]
    pub v: u32,
    pub id: u64,
    pub msg: Msg,
}

fn default_version() -> u32 {
    PROTOCOL_VERSION
}

impl Envelope {
    pub fn new(id: u64, msg: Msg) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id,
            msg,
        }
    }
}

/// All protocol messages. Requests and responses live in the same enum so the
/// framing layer is direction-agnostic; the JSON tag is `type` (snake_case).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Msg {
    // Handshake
    Hello {
        protocol_version: u32,
        client_name: String,
        client_version: String,
    },
    Welcome {
        server_version: String,
        hostname: String,
        os: String,
        capabilities: Vec<String>,
        /// Present on the direct transport, absent over SSH (where sshd
        /// authenticates the server).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_public_key: Option<String>,
    },

    // Generic responses
    Ok {
        #[serde(default)]
        payload: Value,
    },
    Err {
        code: String,
        message: String,
    },

    // Streaming frames
    Event {
        stream: String,
        data_b64: String,
    },
    Exit {
        code: i32,
    },
    LogLine {
        line: String,
    },
    End,

    // Requests
    Ping,
    SysInfo,
    Exec {
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    ExecCancel,
    FsList {
        path: String,
        #[serde(default)]
        show_hidden: bool,
    },
    FsRead {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_bytes: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<u64>,
    },
    FsWrite {
        path: String,
        data_b64: String,
        #[serde(default)]
        append: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<u64>,
    },
    FsMkdir {
        path: String,
        #[serde(default)]
        recursive: bool,
    },
    FsRename {
        from: String,
        to: String,
    },
    FsDelete {
        path: String,
        #[serde(default)]
        recursive: bool,
    },
    FsStat {
        path: String,
    },
    ProcList,
    ProcKill {
        pid: i32,
        signal: String,
    },
    SvcList,
    SvcAction {
        unit: String,
        action: String,
    },
    LogsOpen {
        source: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(default)]
        follow: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lines: Option<u32>,
    },
    LogsClose,
    ModuledStatus,
    ModuledAction {
        action: String,
    },
    Disconnect,
}

impl Msg {
    pub fn ok<T: Serialize>(payload: T) -> Self {
        Msg::Ok {
            payload: serde_json::to_value(payload).unwrap_or(Value::Null),
        }
    }

    pub fn err(code: impl Into<String>, message: impl Into<String>) -> Self {
        Msg::Err {
            code: code.into(),
            message: message.into(),
        }
    }

    /// Requests that open a long-lived event stream. Everything else is a
    /// normal request/response exchange.
    pub fn opens_stream(&self) -> bool {
        matches!(self, Msg::Exec { .. } | Msg::LogsOpen { .. })
    }

    /// Control messages that are accepted while a stream is active.
    pub fn cancels_stream(&self) -> bool {
        matches!(self, Msg::ExecCancel | Msg::LogsClose)
    }
}

/// Decode the payload of an `Ok` response.
pub fn parse_ok<T: serde::de::DeserializeOwned>(payload: Value) -> anyhow::Result<T> {
    Ok(serde_json::from_value(payload)?)
}

// ---------------------------------------------------------------------------
// Payloads
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct DiskUsage {
    pub path: String,
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub used_percent: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct SysInfo {
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub kernel: String,
    pub uptime_secs: u64,
    pub load_avg: [f64; 3],
    pub cpu_count: usize,
    pub memory_total_kb: u64,
    pub memory_available_kb: u64,
    pub disks: Vec<DiskUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FsEntry {
    pub name: String,
    pub path: String,
    /// `file`, `dir`, `symlink` or `other`.
    pub kind: String,
    pub size: u64,
    #[serde(default)]
    pub mtime: i64,
    #[serde(default)]
    pub mode: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FsListing {
    pub path: String,
    pub entries: Vec<FsEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FsReadResult {
    pub path: String,
    pub data_b64: String,
    /// `text` when the bytes are valid UTF-8, `binary` otherwise.
    pub encoding: String,
    pub size: u64,
    /// Offset of the first returned byte.
    pub offset: u64,
    /// True when the returned slice reaches EOF.
    pub eof: bool,
    /// True when the server capped the read at its per-request limit.
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FsStatResult {
    pub path: String,
    pub kind: String,
    pub size: u64,
    pub mtime: i64,
    pub mode: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProcEntry {
    pub pid: i32,
    pub ppid: i32,
    pub user: String,
    pub state: String,
    /// Approximate lifetime CPU usage (see DESIGN.md).
    pub cpu_percent: f64,
    pub rss_bytes: u64,
    pub command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServiceUnit {
    pub unit: String,
    pub load: String,
    pub active: String,
    pub sub: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModuledModule {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModuledStatusResult {
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub binary: String,
    pub check_exit: i32,
    pub check_output: String,
    pub modules: Vec<ModuledModule>,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModuledActionResult {
    pub action: String,
    pub running: bool,
    pub output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct ServiceActionOutput {
    pub unit: String,
    pub action: String,
    pub code: i32,
    pub output: String,
}

/// Capability strings advertised by the server in `Welcome`.
pub mod capabilities {
    pub const SYSINFO: &str = "sysinfo";
    pub const EXEC: &str = "exec";
    pub const FILES: &str = "files";
    pub const PROCESSES: &str = "processes";
    pub const SERVICES: &str = "services";
    pub const LOGS: &str = "logs";
    pub const MODULED: &str = "moduled";
    pub const STREAM_CANCEL: &str = "stream-cancel";
    pub const DIRECT_NOISE: &str = "direct-noise-xx";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_json_shape_is_stable() {
        let env = Envelope::new(7, Msg::Ping);
        let json = serde_json::to_string(&env).unwrap();
        assert_eq!(json, r#"{"v":1,"id":7,"msg":{"type":"ping"}}"#);
        let back: Envelope = serde_json::from_str(&json).unwrap();
        assert_eq!(back, env);
    }

    #[test]
    fn exec_request_roundtrip() {
        let msg = Msg::Exec {
            command: "printf hi".into(),
            cwd: None,
        };
        let env = Envelope::new(3, msg.clone());
        let json = serde_json::to_string(&env).unwrap();
        let back: Envelope = serde_json::from_str(&json).unwrap();
        assert_eq!(back.msg, msg);
    }

    #[test]
    fn ok_payload_helpers() {
        let msg = Msg::ok(serde_json::json!({"pong": true}));
        let Msg::Ok { payload } = msg else {
            panic!("expected ok");
        };
        assert_eq!(payload["pong"], true);
        let parsed: serde_json::Value = parse_ok(payload).unwrap();
        assert_eq!(parsed["pong"], true);
    }
}
