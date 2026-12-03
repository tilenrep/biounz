use std::path::Path;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use pilot_proto::config::{Profile, Transport};
use pilot_proto::conn::Welcome;
use pilot_proto::identity::decode_public_key;
use pilot_proto::message::{
    FsEntry, FsListing, ModuledActionResult, ModuledModule, ModuledStatusResult, ProcEntry,
    ServiceUnit, SysInfo,
};

use crate::tui::session::Role;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Connections,
    Dashboard,
    Shell,
    Files,
    Processes,
    Services,
    Moduled,
    Logs,
    Help,
    Settings,
}

impl Screen {
    pub const ALL: [Screen; 10] = [
        Screen::Connections,
        Screen::Dashboard,
        Screen::Shell,
        Screen::Files,
        Screen::Processes,
        Screen::Services,
        Screen::Moduled,
        Screen::Logs,
        Screen::Help,
        Screen::Settings,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Screen::Connections => "Connections",
            Screen::Dashboard => "Dashboard",
            Screen::Shell => "Shell",
            Screen::Files => "Files",
            Screen::Processes => "Processes",
            Screen::Services => "Services",
            Screen::Moduled => "Moduled",
            Screen::Logs => "Logs",
            Screen::Help => "Help",
            Screen::Settings => "Settings",
        }
    }

    pub fn number(self) -> u8 {
        match self {
            Screen::Connections => 1,
            Screen::Dashboard => 2,
            Screen::Shell => 3,
            Screen::Files => 4,
            Screen::Processes => 5,
            Screen::Services => 6,
            Screen::Moduled => 0,
            Screen::Logs => 7,
            Screen::Help => 8,
            Screen::Settings => 9,
        }
    }

    /// Short key shown in the tab bar. `m`/`0` both open Moduled.
    pub fn key_hint(self) -> String {
        if self == Screen::Moduled {
            "m".to_string()
        } else {
            self.number().to_string()
        }
    }

    pub fn from_number(n: u8) -> Option<Self> {
        Self::ALL.iter().copied().find(|s| s.number() == n)
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "connections" | "profiles" => Some(Screen::Connections),
            "dashboard" | "dash" | "home" => Some(Screen::Dashboard),
            "shell" | "exec" => Some(Screen::Shell),
            "files" | "fs" => Some(Screen::Files),
            "processes" | "procs" | "ps" => Some(Screen::Processes),
            "services" | "svc" => Some(Screen::Services),
            "moduled" | "modules" | "scheduler" => Some(Screen::Moduled),
            "logs" | "log" => Some(Screen::Logs),
            "help" => Some(Screen::Help),
            "settings" | "about" | "keys" => Some(Screen::Settings),
            _ => None,
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Esc,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Tab,
    BackTab,
    PageUp,
    PageDown,
    Home,
    End,
    Ctrl(char),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting {
        profile: String,
    },
    Connected {
        profile: String,
        transport: String,
        encryption: String,
    },
}

impl ConnectionState {
    pub fn profile(&self) -> Option<&str> {
        match self {
            ConnectionState::Disconnected => None,
            ConnectionState::Connecting { profile } => Some(profile),
            ConnectionState::Connected { profile, .. } => Some(profile),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    Stdout,
    Stderr,
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellLine {
    pub text: String,
    pub kind: OutputKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellState {
    pub lines: Vec<ShellLine>,
    pub input: String,
    pub history: Vec<String>,
    pub history_index: Option<usize>,
    pub running: bool,
    pub scroll: usize,
    pub out_buf: String,
    pub err_buf: String,
    /// Maximum retained scrollback lines (configured via client.json).
    pub limit: usize,
}

impl Default for ShellState {
    fn default() -> Self {
        Self {
            lines: Vec::new(),
            input: String::new(),
            history: Vec::new(),
            history_index: None,
            running: false,
            scroll: 0,
            out_buf: String::new(),
            err_buf: String::new(),
            limit: 5000,
        }
    }
}

impl ShellState {
    pub fn push_output(&mut self, stream: &str, text: &str) {
        let kind = if stream == "stderr" {
            OutputKind::Stderr
        } else {
            OutputKind::Stdout
        };
        let buf = if kind == OutputKind::Stderr {
            &mut self.err_buf
        } else {
            &mut self.out_buf
        };
        buf.push_str(text);
        while let Some(idx) = buf.find('\n') {
            let line: String = buf.drain(..=idx).collect();
            self.lines.push(ShellLine {
                text: line.trim_end_matches('\n').to_string(),
                kind,
            });
        }
        if buf.len() as u64 > 64 * 1024 {
            let line = std::mem::take(buf);
            self.lines.push(ShellLine { text: line, kind });
        }
        self.trim();
    }

    pub fn flush_buffers(&mut self) {
        for (buf, kind) in [
            (std::mem::take(&mut self.out_buf), OutputKind::Stdout),
            (std::mem::take(&mut self.err_buf), OutputKind::Stderr),
        ] {
            if !buf.is_empty() {
                self.lines.push(ShellLine { text: buf, kind });
            }
        }
        self.trim();
    }

    fn trim(&mut self) {
        let max = self.limit.max(1);
        if self.lines.len() > max {
            self.lines.drain(..self.lines.len() - max);
        }
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.out_buf.clear();
        self.err_buf.clear();
        self.scroll = 0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileMode {
    #[default]
    Browse,
    View,
    Edit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileSort {
    #[default]
    Name,
    Size,
    Modified,
}

impl FileSort {
    pub fn label(self) -> &'static str {
        match self {
            FileSort::Name => "name",
            FileSort::Size => "size",
            FileSort::Modified => "modified",
        }
    }
    pub fn next(self) -> Self {
        match self {
            FileSort::Name => FileSort::Size,
            FileSort::Size => FileSort::Modified,
            FileSort::Modified => FileSort::Name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileView {
    pub path: String,
    pub text: String,
    pub binary: bool,
    pub size: u64,
    pub truncated: bool,
    pub scroll: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editor {
    pub path: String,
    pub lines: Vec<String>,
    pub row: usize,
    pub col: usize,
    pub scroll: usize,
    pub dirty: bool,
}

impl Editor {
    pub fn from_text(path: &str, text: &str) -> Self {
        let lines: Vec<String> = text.split('\n').map(|s| s.to_string()).collect();
        Self {
            path: path.to_string(),
            lines,
            row: 0,
            col: 0,
            scroll: 0,
            dirty: false,
        }
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn insert_char(&mut self, c: char) {
        let row = self.row.min(self.lines.len().saturating_sub(1));
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        let line = &mut self.lines[row];
        let col = self.col.min(line.len());
        if !line.is_char_boundary(col) {
            return;
        }
        line.insert(col, c);
        self.col = col + c.len_utf8();
        self.dirty = true;
    }

    pub fn newline(&mut self) {
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        let row = self.row.min(self.lines.len() - 1);
        let line = &mut self.lines[row];
        let col = self.col.min(line.len());
        let rest = line.split_off(col);
        self.lines.insert(row + 1, rest);
        self.row = row + 1;
        self.col = 0;
        self.dirty = true;
    }

    pub fn backspace(&mut self) {
        if self.lines.is_empty() {
            return;
        }
        if self.col > 0 {
            let row = self.row.min(self.lines.len() - 1);
            let line = &mut self.lines[row];
            let mut col = self.col.min(line.len());
            while col > 0 && !line.is_char_boundary(col) {
                col -= 1;
            }
            if col > 0 {
                let prev = line[..col]
                    .char_indices()
                    .next_back()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                line.replace_range(prev..col, "");
                self.col = prev;
            }
            self.dirty = true;
        } else if self.row > 0 {
            let row = self.row.min(self.lines.len() - 1);
            let current = self.lines.remove(row);
            self.row = row - 1;
            self.col = self.lines[self.row].len();
            self.lines[self.row].push_str(&current);
            self.dirty = true;
        }
    }

    pub fn move_left(&mut self) {
        if self.col > 0 {
            let line = &self.lines[self.row.min(self.lines.len().saturating_sub(1))];
            let mut col = self.col.min(line.len());
            while col > 0 && !line.is_char_boundary(col) {
                col -= 1;
            }
            self.col = line[..col]
                .char_indices()
                .next_back()
                .map(|(i, _)| i)
                .unwrap_or(0);
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.lines.get(self.row).map(|l| l.len()).unwrap_or(0);
        }
    }

    pub fn move_right(&mut self) {
        if self.lines.is_empty() {
            return;
        }
        let row = self.row.min(self.lines.len() - 1);
        let line = &self.lines[row];
        if self.col < line.len() {
            self.col = line[self.col..]
                .char_indices()
                .nth(1)
                .map(|(i, _)| self.col + i)
                .unwrap_or(line.len());
        } else if row + 1 < self.lines.len() {
            self.row = row + 1;
            self.col = 0;
        }
    }

    pub fn move_up(&mut self) {
        self.row = self.row.saturating_sub(1);
        self.col = self
            .col
            .min(self.lines.get(self.row).map(|l| l.len()).unwrap_or(0));
    }

    pub fn move_down(&mut self) {
        if self.row + 1 < self.lines.len() {
            self.row += 1;
        }
        self.col = self
            .col
            .min(self.lines.get(self.row).map(|l| l.len()).unwrap_or(0));
    }

    pub fn home(&mut self) {
        self.col = 0;
    }

    pub fn end(&mut self) {
        self.col = self.lines.get(self.row).map(|l| l.len()).unwrap_or(0);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FilesState {
    pub cwd: String,
    pub entries: Vec<FsEntry>,
    pub selected: usize,
    pub show_hidden: bool,
    pub filter: String,
    pub sort: FileSort,
    pub mode: FileMode,
    pub view: Option<FileView>,
    pub editor: Option<Editor>,
    pub pending_edit: bool,
    pub message: String,
}

impl FilesState {
    pub fn filtered_entries(&self) -> Vec<&FsEntry> {
        self.entries
            .iter()
            .filter(|e| self.show_hidden || !e.name.starts_with('.'))
            .filter(|e| {
                self.filter.is_empty()
                    || e.name
                        .to_ascii_lowercase()
                        .contains(&self.filter.to_ascii_lowercase())
            })
            .collect()
    }

    pub fn selected_entry(&self) -> Option<&FsEntry> {
        self.filtered_entries().get(self.selected).copied()
    }

    pub fn clamp(&mut self) {
        let len = self.filtered_entries().len();
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
    }

    pub fn sort_entries(&mut self) {
        let sort = self.sort;
        self.entries.sort_by(|a, b| {
            let dir = (b.kind == "dir").cmp(&(a.kind == "dir"));
            if dir != std::cmp::Ordering::Equal {
                return dir;
            }
            match sort {
                FileSort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                FileSort::Size => b.size.cmp(&a.size),
                FileSort::Modified => b.mtime.cmp(&a.mtime),
            }
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProcSort {
    #[default]
    Pid,
    Cpu,
    Memory,
    Command,
}

impl ProcSort {
    pub fn label(self) -> &'static str {
        match self {
            ProcSort::Pid => "pid",
            ProcSort::Cpu => "cpu",
            ProcSort::Memory => "mem",
            ProcSort::Command => "command",
        }
    }
    pub fn next(self) -> Self {
        match self {
            ProcSort::Pid => ProcSort::Cpu,
            ProcSort::Cpu => ProcSort::Memory,
            ProcSort::Memory => ProcSort::Command,
            ProcSort::Command => ProcSort::Pid,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProcsState {
    pub entries: Vec<ProcEntry>,
    pub selected: usize,
    pub filter: String,
    pub sort: ProcSort,
    pub message: String,
}

impl ProcsState {
    pub fn filtered(&self) -> Vec<&ProcEntry> {
        let needle = self.filter.to_ascii_lowercase();
        self.entries
            .iter()
            .filter(|p| {
                needle.is_empty()
                    || p.command.to_ascii_lowercase().contains(&needle)
                    || p.user.to_ascii_lowercase().contains(&needle)
                    || p.pid.to_string().contains(&needle)
            })
            .collect()
    }

    pub fn selected_entry(&self) -> Option<ProcEntry> {
        self.filtered().get(self.selected).map(|p| (*p).clone())
    }

    pub fn sort_entries(&mut self) {
        match self.sort {
            ProcSort::Pid => self.entries.sort_by_key(|p| p.pid),
            ProcSort::Cpu => self
                .entries
                .sort_by(|a, b| b.cpu_percent.total_cmp(&a.cpu_percent)),
            ProcSort::Memory => self.entries.sort_by_key(|p| std::cmp::Reverse(p.rss_bytes)),
            ProcSort::Command => self.entries.sort_by_key(|a| a.command.to_lowercase()),
        }
    }

    pub fn clamp(&mut self) {
        let len = self.filtered().len();
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServicesState {
    pub units: Vec<ServiceUnit>,
    pub selected: usize,
    pub filter: String,
    pub details: Option<String>,
    pub message: String,
}

impl ServicesState {
    pub fn filtered(&self) -> Vec<&ServiceUnit> {
        let needle = self.filter.to_ascii_lowercase();
        self.units
            .iter()
            .filter(|u| {
                needle.is_empty()
                    || u.unit.to_ascii_lowercase().contains(&needle)
                    || u.description.to_ascii_lowercase().contains(&needle)
            })
            .collect()
    }

    pub fn selected_unit(&self) -> Option<ServiceUnit> {
        self.filtered().get(self.selected).map(|u| (*u).clone())
    }

    pub fn clamp(&mut self) {
        let len = self.filtered().len();
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModuledState {
    pub status: Option<ModuledStatusResult>,
    pub selected: usize,
    pub filter: String,
    pub details: Option<String>,
    pub message: String,
}

impl ModuledState {
    pub fn filtered(&self) -> Vec<&ModuledModule> {
        let Some(status) = &self.status else {
            return Vec::new();
        };
        let needle = self.filter.to_ascii_lowercase();
        status
            .modules
            .iter()
            .filter(|module| {
                needle.is_empty()
                    || module.name.to_ascii_lowercase().contains(&needle)
                    || module
                        .problem
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains(&needle)
            })
            .collect()
    }

    pub fn selected_module(&self) -> Option<ModuledModule> {
        self.filtered().get(self.selected).map(|m| (*m).clone())
    }

    pub fn clamp(&mut self) {
        let len = self.filtered().len();
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogSource {
    Journal,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogsState {
    pub source: LogSource,
    pub target: String,
    pub follow: bool,
    pub lines: Vec<String>,
    pub filter: String,
    pub active: bool,
    pub scroll: usize,
    pub message: String,
    /// Maximum retained log lines (configured via client.json).
    pub limit: usize,
}

impl Default for LogsState {
    fn default() -> Self {
        Self {
            source: LogSource::Journal,
            target: String::new(),
            follow: true,
            lines: Vec::new(),
            filter: String::new(),
            active: false,
            scroll: 0,
            message: String::new(),
            limit: 5000,
        }
    }
}

impl LogsState {
    pub fn filtered(&self) -> Vec<&String> {
        let needle = self.filter.to_ascii_lowercase();
        self.lines
            .iter()
            .filter(|l| needle.is_empty() || l.to_ascii_lowercase().contains(&needle))
            .collect()
    }

    pub fn push(&mut self, line: String) {
        self.lines.push(line);
        let max = self.limit.max(1);
        if self.lines.len() > max {
            self.lines.drain(..self.lines.len() - max);
        }
    }

    pub fn source_label(&self) -> String {
        match self.source {
            LogSource::Journal => {
                if self.target.is_empty() {
                    "journal".into()
                } else {
                    format!("journal:{}", self.target)
                }
            }
            LogSource::File => self.target.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SettingsState {
    pub selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmAction {
    DeleteProfile(String),
    DeleteFile { path: String, recursive: bool },
    KillProcess { pid: i32, signal: String },
    Service { unit: String, action: String },
    ModuledAction { action: String },
    ClearPin(String),
    Disconnect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputAction {
    SetFilter(Screen),
    DownloadFile(String),
    UploadFile(String),
    Mkdir(String),
    Rename(String),
    OpenLogs,
    SaveLogs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormTransport {
    Ssh,
    Direct,
}

impl FormTransport {
    pub fn label(self) -> &'static str {
        match self {
            FormTransport::Ssh => "ssh",
            FormTransport::Direct => "direct",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileForm {
    pub title: String,
    pub original: Option<String>,
    pub name: String,
    pub transport: FormTransport,
    pub host: String,
    pub port: String,
    pub user: String,
    pub ssh_identity: String,
    pub remote_command: String,
    pub ssh_options: String,
    pub server_key: String,
    pub focus: usize,
    pub error: String,
}

impl ProfileForm {
    pub fn new() -> Self {
        Self {
            title: "New profile".into(),
            original: None,
            name: String::new(),
            transport: FormTransport::Ssh,
            host: String::new(),
            port: String::new(),
            user: String::new(),
            ssh_identity: String::new(),
            remote_command: "pilotd --stdio".into(),
            ssh_options: String::new(),
            server_key: String::new(),
            focus: 0,
            error: String::new(),
        }
    }

    pub fn from_profile(profile: &Profile) -> Self {
        let mut form = Self {
            title: format!("Edit profile {}", profile.name),
            original: Some(profile.name.clone()),
            name: profile.name.clone(),
            ..Self::new()
        };
        match &profile.transport {
            Transport::Ssh {
                host,
                port,
                user,
                identity,
                remote_command,
                ssh_options,
            } => {
                form.transport = FormTransport::Ssh;
                form.host = host.clone();
                form.port = port.map(|p| p.to_string()).unwrap_or_default();
                form.user = user.clone().unwrap_or_default();
                form.ssh_identity = identity
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                form.remote_command = remote_command
                    .clone()
                    .unwrap_or_else(|| "pilotd --stdio".into());
                form.ssh_options = ssh_options.join(" ");
            }
            Transport::Direct {
                host,
                port,
                server_public_key,
            } => {
                form.transport = FormTransport::Direct;
                form.host = host.clone();
                form.port = port.to_string();
                form.server_key = server_public_key.clone().unwrap_or_default();
            }
        }
        form
    }

    pub fn visible_fields(&self) -> Vec<usize> {
        match self.transport {
            FormTransport::Ssh => vec![0, 1, 2, 3, 4, 5, 6, 7],
            FormTransport::Direct => vec![0, 1, 2, 3, 8],
        }
    }

    pub fn field_label(index: usize) -> &'static str {
        match index {
            0 => "name",
            1 => "transport",
            2 => "host",
            3 => "port",
            4 => "ssh user",
            5 => "ssh identity",
            6 => "remote command",
            7 => "ssh options",
            8 => "server public key",
            _ => "",
        }
    }

    pub fn field_mut(&mut self, index: usize) -> &mut String {
        match index {
            0 => &mut self.name,
            1 => &mut self.host,
            2 => &mut self.host,
            3 => &mut self.port,
            4 => &mut self.user,
            5 => &mut self.ssh_identity,
            6 => &mut self.remote_command,
            7 => &mut self.ssh_options,
            _ => &mut self.server_key,
        }
    }

    pub fn next_field(&mut self, forward: bool) {
        let fields = self.visible_fields();
        let pos = fields.iter().position(|f| *f == self.focus).unwrap_or(0);
        let next = if forward {
            (pos + 1) % fields.len()
        } else {
            (pos + fields.len() - 1) % fields.len()
        };
        self.focus = fields[next];
    }

    pub fn toggle_transport(&mut self) {
        self.transport = match self.transport {
            FormTransport::Ssh => FormTransport::Direct,
            FormTransport::Direct => FormTransport::Ssh,
        };
        if self.transport == FormTransport::Direct && self.port.is_empty() {
            self.port = pilot_proto::DEFAULT_DIRECT_PORT.to_string();
        }
        self.focus = 1;
    }

    pub fn submit(&self) -> Result<Profile, String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("name must not be empty".into());
        }
        let host = self.host.trim();
        if host.is_empty() {
            return Err("host must not be empty".into());
        }
        match self.transport {
            FormTransport::Ssh => {
                let port = if self.port.trim().is_empty() {
                    None
                } else {
                    Some(
                        self.port
                            .trim()
                            .parse::<u16>()
                            .map_err(|_| "ssh port must be a number".to_string())?,
                    )
                };
                Ok(Profile::new(
                    name,
                    Transport::Ssh {
                        host: host.to_string(),
                        port,
                        user: if self.user.trim().is_empty() {
                            None
                        } else {
                            Some(self.user.trim().to_string())
                        },
                        identity: if self.ssh_identity.trim().is_empty() {
                            None
                        } else {
                            Some(self.ssh_identity.trim().into())
                        },
                        remote_command: if self.remote_command.trim().is_empty() {
                            None
                        } else {
                            Some(self.remote_command.trim().to_string())
                        },
                        ssh_options: self
                            .ssh_options
                            .split_whitespace()
                            .map(|s| s.to_string())
                            .collect(),
                    },
                ))
            }
            FormTransport::Direct => {
                let port = if self.port.trim().is_empty() {
                    pilot_proto::DEFAULT_DIRECT_PORT
                } else {
                    self.port
                        .trim()
                        .parse::<u16>()
                        .map_err(|_| "direct port must be a number".to_string())?
                };
                let key = if self.server_key.trim().is_empty() {
                    None
                } else {
                    decode_public_key(self.server_key.trim())
                        .map_err(|err| format!("server key: {err}"))?;
                    Some(self.server_key.trim().to_string())
                };
                Ok(Profile::new(
                    name,
                    Transport::Direct {
                        host: host.to_string(),
                        port,
                        server_public_key: key,
                    },
                ))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Modal {
    Confirm {
        title: String,
        message: String,
        action: ConfirmAction,
    },
    Input {
        title: String,
        prompt: String,
        value: String,
        action: InputAction,
    },
    Error {
        message: String,
    },
    Tofu {
        profile: Profile,
        server_key: String,
        fingerprint: String,
        sas: String,
    },
    ProfileForm(ProfileForm),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteCommand {
    Screen(Screen),
    Connect(Option<String>),
    Disconnect,
    Refresh,
    Quit,
    Help,
}

pub fn parse_palette(input: &str) -> Result<PaletteCommand, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("empty command".into());
    }
    let mut parts = input.splitn(2, char::is_whitespace);
    let command = parts.next().unwrap_or_default().to_ascii_lowercase();
    let arg = parts.next().map(|s| s.trim()).filter(|s| !s.is_empty());
    match command.as_str() {
        "connect" | "c" => Ok(PaletteCommand::Connect(arg.map(|s| s.to_string()))),
        "disconnect" | "dc" => Ok(PaletteCommand::Disconnect),
        "refresh" | "r" => Ok(PaletteCommand::Refresh),
        "quit" | "q" | "exit" => Ok(PaletteCommand::Quit),
        "help" | "?" => Ok(PaletteCommand::Help),
        "screen" => {
            let arg = arg.ok_or_else(|| "usage: screen <1-9|name>".to_string())?;
            if let Ok(number) = arg.parse::<u8>() {
                Screen::from_number(number)
                    .map(PaletteCommand::Screen)
                    .ok_or_else(|| format!("no screen numbered {number}"))
            } else {
                Screen::from_name(arg)
                    .map(PaletteCommand::Screen)
                    .ok_or_else(|| format!("unknown screen {arg}"))
            }
        }
        other => Screen::from_name(other)
            .map(PaletteCommand::Screen)
            .ok_or_else(|| format!("unknown command {other}")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    Connect {
        profile: Profile,
        trust: Option<String>,
    },
    Disconnect,
    RefreshSysInfo,
    ListFiles(String),
    ReadFile(String),
    WriteFile {
        path: String,
        content: String,
    },
    Mkdir {
        path: String,
    },
    Rename {
        from: String,
        to: String,
    },
    Delete {
        path: String,
        recursive: bool,
    },
    Download {
        remote: String,
        local: String,
    },
    Upload {
        local: String,
        remote: String,
    },
    ListProcs,
    KillProc {
        pid: i32,
        signal: String,
    },
    ListServices,
    ServiceAction {
        unit: String,
        action: String,
    },
    ModuledStatus,
    ModuledAction(String),
    RunCommand(String),
    CancelStream,
    CloseLogs,
    OpenLogs {
        source: String,
        target: Option<String>,
        follow: bool,
    },
    SaveLogs {
        path: String,
        lines: Vec<String>,
    },
    SaveProfile {
        profile: Profile,
        original: Option<String>,
    },
    RemoveProfile(String),
    ClearPin(String),
    SavePreferences {
        screen: Screen,
        profile: Option<String>,
    },
    Batch(Vec<Cmd>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    Key(Key),
    Tick,
    SessionReady {
        role: Role,
        profile: String,
        transport: String,
        encryption: String,
        welcome: Welcome,
    },
    SessionClosed {
        role: Role,
        reason: String,
    },
    PinRequired {
        profile: Profile,
        server_key: String,
        fingerprint: String,
        sas: String,
    },
    ProfilesChanged(Vec<Profile>),
    SysInfo(SysInfo),
    FilesListed(FsListing),
    FileRead {
        path: String,
        data_b64: String,
        encoding: String,
        size: u64,
        truncated: bool,
    },
    FileWritten(String),
    ProcsListed(Vec<ProcEntry>),
    ServicesListed(Vec<ServiceUnit>),
    ServiceActionDone(String),
    ModuledStatus(ModuledStatusResult),
    ModuledActionDone(ModuledActionResult),
    StreamData {
        stream: String,
        data_b64: String,
    },
    StreamExit(i32),
    StreamEnd,
    LogLine(String),
    StreamError(String),
    Error(String),
    Status(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveStream {
    Shell,
    Logs,
}

#[derive(Debug, Clone)]
pub struct State {
    pub screen: Screen,
    pub profiles: Vec<Profile>,
    pub selected_profile: usize,
    pub profile_filter: String,
    pub connection: ConnectionState,
    pub welcome: Option<Welcome>,
    pub identity_fingerprint: String,
    pub config_path: String,
    pub sysinfo: Option<SysInfo>,
    pub shell: ShellState,
    pub files: FilesState,
    pub procs: ProcsState,
    pub services: ServicesState,
    pub moduled: ModuledState,
    pub logs: LogsState,
    pub settings: SettingsState,
    pub modal: Option<Modal>,
    pub palette: Option<String>,
    pub show_help_overlay: bool,
    pub status: String,
    pub last_error: Option<String>,
    pub control_ready: bool,
    pub stream_ready: bool,
    pub active_stream: Option<ActiveStream>,
    pub should_quit: bool,
    pub ticks: u64,
}

impl State {
    pub fn new(
        profiles: Vec<Profile>,
        config_path: String,
        identity_fingerprint: String,
        last_screen: Option<&str>,
        last_profile: Option<&str>,
    ) -> Self {
        let screen = last_screen
            .and_then(Screen::from_name)
            .unwrap_or(Screen::Connections);
        let selected_profile = last_profile
            .and_then(|name| profiles.iter().position(|p| p.name == name))
            .unwrap_or(0);
        Self {
            screen,
            profiles,
            selected_profile,
            profile_filter: String::new(),
            connection: ConnectionState::Disconnected,
            welcome: None,
            identity_fingerprint,
            config_path,
            sysinfo: None,
            shell: ShellState::default(),
            files: FilesState {
                cwd: "/".into(),
                ..FilesState::default()
            },
            procs: ProcsState::default(),
            services: ServicesState::default(),
            moduled: ModuledState::default(),
            logs: LogsState::default(),
            settings: SettingsState::default(),
            modal: None,
            palette: None,
            show_help_overlay: false,
            status: "ready".into(),
            last_error: None,
            control_ready: false,
            stream_ready: false,
            active_stream: None,
            should_quit: false,
            ticks: 0,
        }
    }

    pub fn filtered_profiles(&self) -> Vec<Profile> {
        let needle = self.profile_filter.to_ascii_lowercase();
        self.profiles
            .iter()
            .filter(|p| {
                needle.is_empty()
                    || p.name.to_ascii_lowercase().contains(&needle)
                    || p.transport.target().to_ascii_lowercase().contains(&needle)
            })
            .cloned()
            .collect()
    }

    pub fn selected_profile(&self) -> Option<Profile> {
        self.filtered_profiles().get(self.selected_profile).cloned()
    }

    pub fn clamp_profile(&mut self) {
        let len = self.filtered_profiles().len();
        if len == 0 {
            self.selected_profile = 0;
        } else if self.selected_profile >= len {
            self.selected_profile = len - 1;
        }
    }

    pub fn pinned_keys(&self) -> Vec<(String, String, String)> {
        self.profiles
            .iter()
            .filter_map(|profile| {
                let key = profile.transport.server_public_key()?;
                let fingerprint = decode_public_key(key)
                    .map(|raw| pilot_proto::identity::fingerprint(&raw))
                    .unwrap_or_else(|_| "invalid key".into());
                Some((profile.name.clone(), fingerprint, key.to_string()))
            })
            .collect()
    }

    pub fn set_status(&mut self, status: impl Into<String>) {
        self.status = status.into();
    }

    /// Whether the connected server advertises the moduled capability.
    pub fn moduled_capable(&self) -> bool {
        self.welcome
            .as_ref()
            .map(|welcome| welcome.capabilities.iter().any(|cap| cap == "moduled"))
            .unwrap_or(false)
    }

    /// Apply the client.json `scrollback_lines` option (clamped for sanity).
    pub fn set_scrollback(&mut self, limit: usize) {
        let limit = limit.clamp(100, 100_000);
        self.shell.limit = limit;
        self.logs.limit = limit;
    }

    pub fn goto_screen(&mut self, screen: Screen) -> Option<Cmd> {
        if self.screen == screen {
            return None;
        }
        self.screen = screen;
        let mut commands = vec![Cmd::SavePreferences {
            screen,
            profile: self.connection.profile().map(|s| s.to_string()),
        }];
        if screen == Screen::Moduled
            && self.moduled.status.is_none()
            && self.control_ready
            && self.moduled_capable()
        {
            commands.push(Cmd::ModuledStatus);
        }
        if commands.len() == 1 {
            commands.pop()
        } else {
            Some(Cmd::Batch(commands))
        }
    }
}

pub struct App {
    pub state: State,
}

impl App {
    pub fn new(state: State) -> Self {
        Self { state }
    }

    pub fn update(&mut self, msg: Msg) -> Option<Cmd> {
        match msg {
            Msg::Key(key) => self.handle_key(key),
            Msg::Tick => {
                self.state.ticks += 1;
                None
            }
            Msg::SessionReady {
                role,
                profile,
                transport,
                encryption,
                welcome,
            } => {
                match role {
                    Role::Control => {
                        self.state.connection = ConnectionState::Connected {
                            profile: profile.clone(),
                            transport,
                            encryption,
                        };
                        self.state.welcome = Some(welcome);
                        self.state.control_ready = true;
                        self.state.set_status(format!("connected to {profile}"));
                        self.state.files.cwd = "/".into();
                        self.state.moduled = ModuledState::default();
                        let mut commands = vec![
                            Cmd::RefreshSysInfo,
                            Cmd::SavePreferences {
                                screen: self.state.screen,
                                profile: Some(profile),
                            },
                        ];
                        if self.state.moduled_capable() {
                            commands.push(Cmd::ModuledStatus);
                        }
                        return Some(Cmd::Batch(commands));
                    }
                    Role::Stream => {
                        self.state.stream_ready = true;
                        self.state.set_status("stream channel ready");
                    }
                }
                None
            }
            Msg::SessionClosed { role, reason } => {
                match role {
                    Role::Control => {
                        self.state.control_ready = false;
                        self.state.stream_ready = false;
                        self.state.connection = ConnectionState::Disconnected;
                        self.state.active_stream = None;
                        self.state.shell.running = false;
                        self.state.logs.active = false;
                        self.state.set_status(format!("disconnected: {reason}"));
                    }
                    Role::Stream => {
                        self.state.stream_ready = false;
                        self.state.active_stream = None;
                        self.state.shell.running = false;
                        self.state.logs.active = false;
                        self.state.set_status(format!("stream closed: {reason}"));
                    }
                }
                None
            }
            Msg::PinRequired {
                profile,
                server_key,
                fingerprint,
                sas,
            } => {
                self.state.modal = Some(Modal::Tofu {
                    profile,
                    server_key,
                    fingerprint,
                    sas,
                });
                self.state
                    .set_status("confirm the server key fingerprint to continue");
                None
            }
            Msg::ProfilesChanged(profiles) => {
                self.state.profiles = profiles;
                self.state.clamp_profile();
                None
            }
            Msg::SysInfo(info) => {
                self.state.sysinfo = Some(info);
                None
            }
            Msg::FilesListed(listing) => {
                self.state.files.cwd = listing.path;
                self.state.files.entries = listing.entries;
                self.state.files.sort_entries();
                self.state.files.clamp();
                self.state.files.message.clear();
                None
            }
            Msg::FileRead {
                path,
                data_b64,
                encoding,
                size,
                truncated,
            } => {
                let data = B64.decode(data_b64).unwrap_or_default();
                let pending_edit = self.state.files.pending_edit && !truncated;
                self.state.files.pending_edit = false;
                if truncated {
                    self.state
                        .set_status(format!("{path} is larger than 8 MiB; editing disabled"));
                }
                if encoding == "text" {
                    let text = String::from_utf8_lossy(&data).to_string();
                    if pending_edit {
                        self.state.files.editor = Some(Editor::from_text(&path, &text));
                        self.state.files.mode = FileMode::Edit;
                        self.state.set_status(format!("editing {path}"));
                    } else {
                        self.state.files.view = Some(FileView {
                            path,
                            text,
                            binary: false,
                            size,
                            truncated,
                            scroll: 0,
                        });
                        self.state.files.mode = FileMode::View;
                    }
                } else {
                    self.state.files.view = Some(FileView {
                        path,
                        text: hex_dump(&data, 4096),
                        binary: true,
                        size,
                        truncated,
                        scroll: 0,
                    });
                    self.state.files.mode = FileMode::View;
                }
                None
            }
            Msg::FileWritten(path) => {
                self.state.files.mode = FileMode::Browse;
                self.state.files.view = None;
                self.state.files.editor = None;
                self.state.set_status(format!("saved {path}"));
                Some(Cmd::ListFiles(self.state.files.cwd.clone()))
            }
            Msg::ProcsListed(entries) => {
                self.state.procs.entries = entries;
                self.state.procs.sort_entries();
                self.state.procs.clamp();
                None
            }
            Msg::ServicesListed(units) => {
                self.state.services.units = units;
                self.state.services.clamp();
                None
            }
            Msg::ServiceActionDone(message) => {
                self.state.services.message = message.clone();
                self.state.set_status(message);
                Some(Cmd::ListServices)
            }
            Msg::ModuledStatus(status) => {
                self.state.moduled.status = Some(status);
                self.state.moduled.details = None;
                self.state.moduled.clamp();
                self.state.set_status("moduled status refreshed");
                None
            }
            Msg::ModuledActionDone(result) => {
                self.state.moduled.message = format!(
                    "systemctl {}: {}",
                    result.action,
                    if result.running { "running" } else { "stopped" }
                );
                self.state.set_status(self.state.moduled.message.clone());
                Some(Cmd::ModuledStatus)
            }
            Msg::StreamData { stream, data_b64 } => {
                let data = B64.decode(data_b64).unwrap_or_default();
                let text = String::from_utf8_lossy(&data);
                if self.state.active_stream == Some(ActiveStream::Logs) {
                    for line in text.lines() {
                        self.state.logs.push(line.to_string());
                    }
                } else {
                    self.state.shell.push_output(&stream, &text);
                    self.state.shell.scroll = 0;
                }
                None
            }
            Msg::StreamExit(code) => {
                self.state.shell.running = false;
                self.state
                    .set_status(format!("command exited with code {code}"));
                None
            }
            Msg::StreamEnd => {
                self.state.shell.running = false;
                self.state.shell.flush_buffers();
                self.state.shell.scroll = 0;
                if self.state.active_stream == Some(ActiveStream::Logs) {
                    self.state.logs.active = false;
                }
                self.state.active_stream = None;
                None
            }
            Msg::LogLine(line) => {
                self.state.logs.push(line);
                self.state.logs.scroll = 0;
                None
            }
            Msg::StreamError(message) => {
                self.state.shell.running = false;
                self.state.logs.active = false;
                self.state.active_stream = None;
                self.state.last_error = Some(message.clone());
                self.state.set_status(message.clone());
                if self.state.modal.is_none() {
                    self.state.modal = Some(Modal::Error { message });
                }
                None
            }
            Msg::Error(message) => {
                if matches!(self.state.connection, ConnectionState::Connecting { .. }) {
                    self.state.connection = ConnectionState::Disconnected;
                }
                self.state.last_error = Some(message.clone());
                self.state.set_status(message.clone());
                if self.state.modal.is_none() {
                    self.state.modal = Some(Modal::Error { message });
                }
                None
            }
            Msg::Status(status) => {
                self.state.set_status(status);
                None
            }
        }
    }

    fn handle_key(&mut self, key: Key) -> Option<Cmd> {
        if self.state.show_help_overlay {
            if matches!(key, Key::Esc | Key::Char('q') | Key::Char('?')) {
                self.state.show_help_overlay = false;
            }
            return None;
        }
        if self.state.palette.is_some() {
            return self.handle_palette_key(key);
        }
        if self.state.modal.is_some() {
            return self.handle_modal_key(key);
        }

        // Screen-local Escape handling (back out of view/edit/log stream).
        if key == Key::Esc {
            if self.state.screen == Screen::Files && self.state.files.mode != FileMode::Browse {
                self.state.files.mode = FileMode::Browse;
                self.state.files.editor = None;
                return None;
            }
            if self.state.screen == Screen::Logs && self.state.logs.active {
                self.state.logs.active = false;
                self.state.active_stream = None;
                return Some(Cmd::CloseLogs);
            }
        }

        if let Key::Char(c) = key {
            if let Some(digit) = c.to_digit(10) {
                if let Some(screen) = Screen::from_number(digit as u8) {
                    return self.state.goto_screen(screen);
                }
            }
        }
        match key {
            Key::Tab => {
                let next = (self.state.screen.index() + 1) % Screen::ALL.len();
                return self.state.goto_screen(Screen::ALL[next]);
            }
            Key::BackTab => {
                let len = Screen::ALL.len();
                let prev = (self.state.screen.index() + len - 1) % len;
                return self.state.goto_screen(Screen::ALL[prev]);
            }
            Key::Char('?') => {
                self.state.show_help_overlay = true;
                return None;
            }
            Key::Char(':') => {
                self.state.palette = Some(String::new());
                return None;
            }
            Key::Char('m')
                if self.state.screen != Screen::Shell
                    && !(self.state.screen == Screen::Files
                        && self.state.files.mode == FileMode::Edit) =>
            {
                return self.state.goto_screen(Screen::Moduled);
            }
            Key::Ctrl('c') if self.state.screen != Screen::Shell => {
                self.state.should_quit = true;
                return None;
            }
            Key::Char('q') => {
                if self.state.screen == Screen::Files && self.state.files.mode != FileMode::Browse {
                    self.state.files.mode = FileMode::Browse;
                    self.state.files.editor = None;
                    return None;
                }
                if self.state.screen != Screen::Connections {
                    return self.state.goto_screen(Screen::Connections);
                }
                self.state.should_quit = true;
                return None;
            }
            Key::Esc => {
                if self.state.screen != Screen::Connections {
                    return self.state.goto_screen(Screen::Connections);
                }
                return None;
            }
            _ => {}
        }

        match self.state.screen {
            Screen::Connections => self.key_connections(key),
            Screen::Dashboard => self.key_dashboard(key),
            Screen::Shell => self.key_shell(key),
            Screen::Files => self.key_files(key),
            Screen::Processes => self.key_procs(key),
            Screen::Services => self.key_services(key),
            Screen::Moduled => self.key_moduled(key),
            Screen::Logs => self.key_logs(key),
            Screen::Help => None,
            Screen::Settings => self.key_settings(key),
        }
    }

    fn handle_palette_key(&mut self, key: Key) -> Option<Cmd> {
        match key {
            Key::Esc => {
                self.state.palette = None;
                None
            }
            Key::Backspace => {
                if let Some(input) = self.state.palette.as_mut() {
                    input.pop();
                }
                None
            }
            Key::Char(c) => {
                if let Some(input) = self.state.palette.as_mut() {
                    input.push(c);
                }
                None
            }
            Key::Enter => {
                let input = self.state.palette.take().unwrap_or_default();
                match parse_palette(&input) {
                    Ok(PaletteCommand::Screen(screen)) => self.state.goto_screen(screen),
                    Ok(PaletteCommand::Connect(name)) => {
                        let profile = match name {
                            Some(name) => {
                                self.state.profiles.iter().find(|p| p.name == name).cloned()
                            }
                            None => self.state.selected_profile(),
                        };
                        match profile {
                            Some(profile) => self.connect_profile(profile),
                            None => {
                                self.state.set_status("no profile selected");
                                None
                            }
                        }
                    }
                    Ok(PaletteCommand::Disconnect) => self.disconnect(),
                    Ok(PaletteCommand::Refresh) => {
                        if self.state.control_ready {
                            Some(Cmd::RefreshSysInfo)
                        } else {
                            self.state.set_status("not connected");
                            None
                        }
                    }
                    Ok(PaletteCommand::Quit) => {
                        self.state.should_quit = true;
                        None
                    }
                    Ok(PaletteCommand::Help) => {
                        self.state.show_help_overlay = true;
                        None
                    }
                    Err(err) => {
                        self.state.set_status(format!("palette: {err}"));
                        None
                    }
                }
            }
            _ => None,
        }
    }

    fn handle_modal_key(&mut self, key: Key) -> Option<Cmd> {
        let modal = self.state.modal.take()?;
        match modal {
            Modal::Confirm {
                title,
                message,
                action,
            } => match key {
                Key::Char('y') | Key::Char('Y') | Key::Enter => {
                    self.state.set_status(title.clone());
                    self.apply_confirm(action)
                }
                Key::Char('n') | Key::Char('N') | Key::Esc => {
                    self.state.set_status("cancelled");
                    None
                }
                _ => {
                    self.state.modal = Some(Modal::Confirm {
                        title,
                        message,
                        action,
                    });
                    None
                }
            },
            Modal::Input {
                title,
                prompt,
                mut value,
                action,
            } => match key {
                Key::Esc => {
                    self.state.set_status("cancelled");
                    None
                }
                Key::Backspace => {
                    value.pop();
                    self.state.modal = Some(Modal::Input {
                        title,
                        prompt,
                        value,
                        action,
                    });
                    None
                }
                Key::Char(c) => {
                    value.push(c);
                    self.state.modal = Some(Modal::Input {
                        title,
                        prompt,
                        value,
                        action,
                    });
                    None
                }
                Key::Enter => self.apply_input(action, value),
                _ => {
                    self.state.modal = Some(Modal::Input {
                        title,
                        prompt,
                        value,
                        action,
                    });
                    None
                }
            },
            Modal::Error { .. } => None,
            Modal::Tofu {
                profile,
                server_key,
                fingerprint,
                sas,
            } => match key {
                Key::Char('y') | Key::Char('Y') | Key::Enter => {
                    self.state.set_status(format!("trusted {fingerprint}"));
                    self.state.modal = None;
                    Some(Cmd::Connect {
                        profile,
                        trust: Some(server_key),
                    })
                }
                Key::Esc | Key::Char('n') | Key::Char('N') => {
                    if matches!(self.state.connection, ConnectionState::Connecting { .. }) {
                        self.state.connection = ConnectionState::Disconnected;
                    }
                    self.state.set_status("server key was not trusted");
                    None
                }
                _ => {
                    self.state.modal = Some(Modal::Tofu {
                        profile,
                        server_key,
                        fingerprint,
                        sas,
                    });
                    None
                }
            },
            Modal::ProfileForm(mut form) => match key {
                Key::Esc => {
                    self.state.set_status("cancelled");
                    None
                }
                Key::Enter => match form.submit() {
                    Ok(profile) => {
                        self.state
                            .set_status(format!("saved profile {}", profile.name));
                        let original = form.original.clone();
                        self.state
                            .profiles
                            .retain(|p| Some(&p.name) != original.as_ref());
                        self.state.profiles.push(profile.clone());
                        self.state.profiles.sort_by(|a, b| a.name.cmp(&b.name));
                        self.state.clamp_profile();
                        Some(Cmd::SaveProfile { profile, original })
                    }
                    Err(err) => {
                        form.error = err;
                        self.state.modal = Some(Modal::ProfileForm(form));
                        None
                    }
                },
                Key::Tab | Key::Down => {
                    form.next_field(true);
                    self.state.modal = Some(Modal::ProfileForm(form));
                    None
                }
                Key::BackTab | Key::Up => {
                    form.next_field(false);
                    self.state.modal = Some(Modal::ProfileForm(form));
                    None
                }
                Key::Left | Key::Right => {
                    if form.focus == 1 {
                        form.toggle_transport();
                    }
                    self.state.modal = Some(Modal::ProfileForm(form));
                    None
                }
                Key::Char(' ') if form.focus == 1 => {
                    form.toggle_transport();
                    self.state.modal = Some(Modal::ProfileForm(form));
                    None
                }
                Key::Char('s') if form.focus == 1 => {
                    form.transport = FormTransport::Ssh;
                    self.state.modal = Some(Modal::ProfileForm(form));
                    None
                }
                Key::Char('d') if form.focus == 1 => {
                    form.transport = FormTransport::Direct;
                    if form.port.is_empty() {
                        form.port = pilot_proto::DEFAULT_DIRECT_PORT.to_string();
                    }
                    self.state.modal = Some(Modal::ProfileForm(form));
                    None
                }
                Key::Char(c) if form.focus != 1 => {
                    form.field_mut(form.focus).push(c);
                    form.error.clear();
                    self.state.modal = Some(Modal::ProfileForm(form));
                    None
                }
                Key::Backspace if form.focus != 1 => {
                    form.field_mut(form.focus).pop();
                    self.state.modal = Some(Modal::ProfileForm(form));
                    None
                }
                _ => {
                    self.state.modal = Some(Modal::ProfileForm(form));
                    None
                }
            },
        }
    }

    fn apply_confirm(&mut self, action: ConfirmAction) -> Option<Cmd> {
        match action {
            ConfirmAction::DeleteProfile(name) => {
                self.state.profiles.retain(|p| p.name != name);
                self.state.clamp_profile();
                Some(Cmd::RemoveProfile(name))
            }
            ConfirmAction::DeleteFile { path, recursive } => Some(Cmd::Delete { path, recursive }),
            ConfirmAction::KillProcess { pid, signal } => Some(Cmd::KillProc { pid, signal }),
            ConfirmAction::Service { unit, action } => Some(Cmd::ServiceAction { unit, action }),
            ConfirmAction::ModuledAction { action } => Some(Cmd::ModuledAction(action)),
            ConfirmAction::ClearPin(name) => {
                if let Some(profile) = self.state.profiles.iter_mut().find(|p| p.name == name) {
                    profile.transport.set_server_public_key(None);
                }
                Some(Cmd::ClearPin(name))
            }
            ConfirmAction::Disconnect => self.disconnect(),
        }
    }

    fn disconnect(&mut self) -> Option<Cmd> {
        self.state.connection = ConnectionState::Disconnected;
        self.state.control_ready = false;
        self.state.stream_ready = false;
        self.state.active_stream = None;
        self.state.shell.running = false;
        self.state.logs.active = false;
        self.state.set_status("disconnected");
        Some(Cmd::Disconnect)
    }

    fn apply_input(&mut self, action: InputAction, value: String) -> Option<Cmd> {
        let value = value.trim().to_string();
        match action {
            InputAction::SetFilter(screen) => {
                match screen {
                    Screen::Connections => {
                        self.state.profile_filter = value;
                        self.state.selected_profile = 0;
                    }
                    Screen::Files => {
                        self.state.files.filter = value;
                        self.state.files.selected = 0;
                    }
                    Screen::Processes => {
                        self.state.procs.filter = value;
                        self.state.procs.selected = 0;
                    }
                    Screen::Services => {
                        self.state.services.filter = value;
                        self.state.services.selected = 0;
                    }
                    Screen::Moduled => {
                        self.state.moduled.filter = value;
                        self.state.moduled.selected = 0;
                    }
                    Screen::Logs => {
                        self.state.logs.filter = value;
                        self.state.logs.scroll = 0;
                    }
                    _ => {}
                }
                self.state.set_status("filter applied");
                None
            }
            InputAction::DownloadFile(remote) => {
                if value.is_empty() {
                    self.state.set_status("download cancelled");
                    return None;
                }
                Some(Cmd::Download {
                    remote,
                    local: value,
                })
            }
            InputAction::UploadFile(remote_dir) => {
                if value.is_empty() {
                    self.state.set_status("upload cancelled");
                    return None;
                }
                let name = Path::new(&value)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "upload.bin".into());
                let remote = Path::new(&remote_dir).join(name).display().to_string();
                Some(Cmd::Upload {
                    local: value,
                    remote,
                })
            }
            InputAction::Mkdir(base) => {
                if value.is_empty() {
                    return None;
                }
                let path = Path::new(&base).join(&value).display().to_string();
                Some(Cmd::Mkdir { path })
            }
            InputAction::Rename(from) => {
                if value.is_empty() {
                    return None;
                }
                let parent = Path::new(&from)
                    .parent()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "/".into());
                let to = Path::new(&parent).join(&value).display().to_string();
                Some(Cmd::Rename { from, to })
            }
            InputAction::OpenLogs => {
                let (source, target) = if value.is_empty() {
                    ("journal".to_string(), None)
                } else if value.starts_with('/') {
                    ("file".to_string(), Some(value.clone()))
                } else {
                    ("journal".to_string(), Some(value.clone()))
                };
                self.state.logs.source = if source == "file" {
                    LogSource::File
                } else {
                    LogSource::Journal
                };
                self.state.logs.target = target.clone().unwrap_or_default();
                self.state.logs.lines.clear();
                self.state.logs.active = true;
                self.state.active_stream = Some(ActiveStream::Logs);
                self.state
                    .set_status(format!("opening logs {}", self.state.logs.source_label()));
                Some(Cmd::OpenLogs {
                    source,
                    target,
                    follow: self.state.logs.follow,
                })
            }
            InputAction::SaveLogs => {
                if value.is_empty() {
                    return None;
                }
                let lines = self.state.logs.lines.clone();
                Some(Cmd::SaveLogs { path: value, lines })
            }
        }
    }

    fn connect_profile(&mut self, profile: Profile) -> Option<Cmd> {
        self.state.connection = ConnectionState::Connecting {
            profile: profile.name.clone(),
        };
        self.state
            .set_status(format!("connecting to {}…", profile.name));
        Some(Cmd::Connect {
            profile,
            trust: None,
        })
    }

    fn key_connections(&mut self, key: Key) -> Option<Cmd> {
        let len = self.state.filtered_profiles().len();
        match key {
            Key::Down | Key::Char('j') => {
                if len > 0 {
                    self.state.selected_profile = (self.state.selected_profile + 1) % len;
                }
                None
            }
            Key::Up | Key::Char('k') => {
                if len > 0 {
                    self.state.selected_profile = (self.state.selected_profile + len - 1) % len;
                }
                None
            }
            Key::Home => {
                self.state.selected_profile = 0;
                None
            }
            Key::End => {
                self.state.selected_profile = len.saturating_sub(1);
                None
            }
            Key::Enter | Key::Char('c') => match self.state.selected_profile() {
                Some(profile) => self.connect_profile(profile),
                None => {
                    self.state
                        .set_status("no profile selected; press n to add one");
                    None
                }
            },
            Key::Char('n') => {
                self.state.modal = Some(Modal::ProfileForm(ProfileForm::new()));
                None
            }
            Key::Char('e') => {
                if let Some(profile) = self.state.selected_profile() {
                    self.state.modal =
                        Some(Modal::ProfileForm(ProfileForm::from_profile(&profile)));
                }
                None
            }
            Key::Char('d') => {
                if let Some(profile) = self.state.selected_profile() {
                    self.state.modal = Some(Modal::Confirm {
                        title: format!("Delete profile {}", profile.name),
                        message: "Remove this profile from client.json?".into(),
                        action: ConfirmAction::DeleteProfile(profile.name),
                    });
                }
                None
            }
            Key::Char('f') | Key::Char('/') => {
                self.state.modal = Some(Modal::Input {
                    title: "Filter profiles".into(),
                    prompt: "substring of name or target".into(),
                    value: self.state.profile_filter.clone(),
                    action: InputAction::SetFilter(Screen::Connections),
                });
                None
            }
            Key::Char('t') => match self.state.selected_profile() {
                Some(profile) => {
                    self.state.set_status(format!("testing {}", profile.name));
                    self.connect_profile(profile)
                }
                None => None,
            },
            Key::Char('x') => {
                if matches!(self.state.connection, ConnectionState::Connected { .. }) {
                    self.state.modal = Some(Modal::Confirm {
                        title: "Disconnect".into(),
                        message: "Close the current session?".into(),
                        action: ConfirmAction::Disconnect,
                    });
                }
                None
            }
            _ => None,
        }
    }

    fn key_dashboard(&mut self, key: Key) -> Option<Cmd> {
        match key {
            Key::Char('r') | Key::Enter => {
                if self.state.control_ready {
                    Some(Cmd::RefreshSysInfo)
                } else {
                    self.state.set_status("not connected");
                    None
                }
            }
            Key::Char('x') => {
                if self.state.control_ready {
                    self.state.modal = Some(Modal::Confirm {
                        title: "Disconnect".into(),
                        message: "Close the current session?".into(),
                        action: ConfirmAction::Disconnect,
                    });
                }
                None
            }
            _ => None,
        }
    }

    fn key_shell(&mut self, key: Key) -> Option<Cmd> {
        match key {
            Key::Char(c) => {
                self.state.shell.input.push(c);
                self.state.shell.history_index = None;
                None
            }
            Key::Backspace => {
                self.state.shell.input.pop();
                None
            }
            Key::Enter => {
                let command = self.state.shell.input.trim().to_string();
                if command.is_empty() {
                    return None;
                }
                if !self.state.stream_ready {
                    self.state.set_status("stream channel is not connected");
                    return None;
                }
                self.state.shell.history.push(command.clone());
                self.state.shell.input.clear();
                self.state.shell.history_index = None;
                self.state.shell.running = true;
                self.state.shell.scroll = 0;
                self.state.active_stream = Some(ActiveStream::Shell);
                self.state.shell.lines.push(ShellLine {
                    text: format!("$ {command}"),
                    kind: OutputKind::Info,
                });
                Some(Cmd::RunCommand(command))
            }
            Key::Ctrl('c') => {
                if self.state.shell.running {
                    self.state.set_status("cancelling command");
                    Some(Cmd::CancelStream)
                } else {
                    self.state.shell.input.clear();
                    None
                }
            }
            Key::Ctrl('l') => {
                self.state.shell.clear();
                None
            }
            Key::Up => {
                let history = &self.state.shell.history;
                if history.is_empty() {
                    return None;
                }
                let idx = match self.state.shell.history_index {
                    Some(i) => i.saturating_sub(1),
                    None => history.len() - 1,
                };
                self.state.shell.history_index = Some(idx);
                self.state.shell.input = history[idx].clone();
                None
            }
            Key::Down => {
                let history = &self.state.shell.history;
                if history.is_empty() {
                    return None;
                }
                match self.state.shell.history_index {
                    Some(i) if i + 1 < history.len() => {
                        self.state.shell.history_index = Some(i + 1);
                        self.state.shell.input = history[i + 1].clone();
                    }
                    _ => {
                        self.state.shell.history_index = None;
                        self.state.shell.input.clear();
                    }
                }
                None
            }
            Key::PageUp => {
                self.state.shell.scroll = self.state.shell.scroll.saturating_add(10);
                None
            }
            Key::PageDown => {
                self.state.shell.scroll = self.state.shell.scroll.saturating_sub(10);
                None
            }
            Key::Home => {
                self.state.shell.scroll = self.state.shell.lines.len();
                None
            }
            Key::End => {
                self.state.shell.scroll = 0;
                None
            }
            _ => None,
        }
    }

    fn key_files(&mut self, key: Key) -> Option<Cmd> {
        let mode = self.state.files.mode;
        match mode {
            FileMode::Edit => self.key_editor(key),
            FileMode::View => match key {
                Key::Esc | Key::Char('q') => {
                    self.state.files.mode = FileMode::Browse;
                    None
                }
                Key::Char('e') => {
                    if let Some(view) = self.state.files.view.clone() {
                        if view.binary {
                            self.state.set_status("cannot edit a binary file");
                        } else if view.truncated {
                            self.state
                                .set_status("cannot edit: file was truncated at 8 MiB");
                        } else {
                            self.state.files.editor =
                                Some(Editor::from_text(&view.path, &view.text));
                            self.state.files.mode = FileMode::Edit;
                        }
                    }
                    None
                }
                Key::Down | Key::Char('j') => {
                    if let Some(view) = self.state.files.view.as_mut() {
                        view.scroll = view.scroll.saturating_add(1);
                    }
                    None
                }
                Key::Up | Key::Char('k') => {
                    if let Some(view) = self.state.files.view.as_mut() {
                        view.scroll = view.scroll.saturating_sub(1);
                    }
                    None
                }
                Key::PageDown => {
                    if let Some(view) = self.state.files.view.as_mut() {
                        view.scroll = view.scroll.saturating_add(15);
                    }
                    None
                }
                Key::PageUp => {
                    if let Some(view) = self.state.files.view.as_mut() {
                        view.scroll = view.scroll.saturating_sub(15);
                    }
                    None
                }
                _ => None,
            },
            FileMode::Browse => self.key_files_browse(key),
        }
    }

    fn key_files_browse(&mut self, key: Key) -> Option<Cmd> {
        let len = self.state.files.filtered_entries().len();
        match key {
            Key::Down | Key::Char('j') => {
                if len > 0 {
                    self.state.files.selected = (self.state.files.selected + 1) % len;
                }
                None
            }
            Key::Up | Key::Char('k') => {
                if len > 0 {
                    self.state.files.selected = (self.state.files.selected + len - 1) % len;
                }
                None
            }
            Key::Home => {
                self.state.files.selected = 0;
                None
            }
            Key::End => {
                self.state.files.selected = len.saturating_sub(1);
                None
            }
            Key::Enter | Key::Char('v') => {
                let entry = self.state.files.selected_entry().cloned()?;
                if entry.kind == "dir" {
                    self.state.files.cwd = entry.path;
                    self.state.files.selected = 0;
                    self.state.files.filter.clear();
                    Some(Cmd::ListFiles(self.state.files.cwd.clone()))
                } else {
                    self.state.files.pending_edit = false;
                    Some(Cmd::ReadFile(entry.path))
                }
            }
            Key::Backspace | Key::Left => {
                let parent = Path::new(&self.state.files.cwd)
                    .parent()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "/".into());
                self.state.files.cwd = parent;
                self.state.files.selected = 0;
                self.state.files.filter.clear();
                Some(Cmd::ListFiles(self.state.files.cwd.clone()))
            }
            Key::Char('h') => {
                self.state.files.show_hidden = !self.state.files.show_hidden;
                self.state.files.clamp();
                self.state.set_status(format!(
                    "hidden files {}",
                    if self.state.files.show_hidden {
                        "shown"
                    } else {
                        "hidden"
                    }
                ));
                None
            }
            Key::Char('s') => {
                self.state.files.sort = self.state.files.sort.next();
                self.state.files.sort_entries();
                self.state
                    .set_status(format!("sort: {}", self.state.files.sort.label()));
                None
            }
            Key::Char('f') | Key::Char('/') => {
                self.state.modal = Some(Modal::Input {
                    title: "Filter files".into(),
                    prompt: "substring of name".into(),
                    value: self.state.files.filter.clone(),
                    action: InputAction::SetFilter(Screen::Files),
                });
                None
            }
            Key::Char('n') => {
                self.state.modal = Some(Modal::Input {
                    title: "New directory".into(),
                    prompt: format!("name inside {}", self.state.files.cwd),
                    value: String::new(),
                    action: InputAction::Mkdir(self.state.files.cwd.clone()),
                });
                None
            }
            Key::Char('R') => {
                if let Some(entry) = self.state.files.selected_entry() {
                    self.state.modal = Some(Modal::Input {
                        title: "Rename".into(),
                        prompt: format!("new name for {}", entry.name),
                        value: entry.name.clone(),
                        action: InputAction::Rename(entry.path.clone()),
                    });
                }
                None
            }
            Key::Char('d') => {
                if let Some(entry) = self.state.files.selected_entry() {
                    self.state.modal = Some(Modal::Confirm {
                        title: format!("Delete {}", entry.name),
                        message: format!("Delete {} permanently?", entry.path),
                        action: ConfirmAction::DeleteFile {
                            path: entry.path.clone(),
                            recursive: entry.kind == "dir",
                        },
                    });
                }
                None
            }
            Key::Char('g') => {
                if let Some(entry) = self.state.files.selected_entry() {
                    let default = format!("./{}", entry.name);
                    self.state.modal = Some(Modal::Input {
                        title: "Download file".into(),
                        prompt: "local destination path".into(),
                        value: default,
                        action: InputAction::DownloadFile(entry.path.clone()),
                    });
                }
                None
            }
            Key::Char('u') => {
                self.state.modal = Some(Modal::Input {
                    title: "Upload file".into(),
                    prompt: format!("local path (uploaded into {})", self.state.files.cwd),
                    value: String::new(),
                    action: InputAction::UploadFile(self.state.files.cwd.clone()),
                });
                None
            }
            Key::Char('e') => {
                let entry = self.state.files.selected_entry().cloned();
                if let Some(entry) = entry {
                    if entry.kind == "dir" {
                        self.state.set_status("select a file to edit");
                    } else {
                        self.state.files.pending_edit = true;
                        return Some(Cmd::ReadFile(entry.path));
                    }
                }
                None
            }
            Key::Char('r') => Some(Cmd::ListFiles(self.state.files.cwd.clone())),
            _ => None,
        }
    }

    fn key_editor(&mut self, key: Key) -> Option<Cmd> {
        let Some(mut editor) = self.state.files.editor.take() else {
            self.state.files.mode = FileMode::Browse;
            return None;
        };
        let mut result = None;
        let mut keep = true;
        match key {
            Key::Esc => {
                let text = editor.text();
                let size = text.len() as u64;
                self.state.files.view = Some(FileView {
                    path: editor.path.clone(),
                    text,
                    binary: false,
                    size,
                    truncated: false,
                    scroll: 0,
                });
                self.state.files.mode = FileMode::View;
                keep = false;
            }
            Key::Ctrl('s') => {
                let path = editor.path.clone();
                let content = editor.text();
                editor.dirty = false;
                self.state.set_status("saving…");
                result = Some(Cmd::WriteFile { path, content });
            }
            Key::Char(c) => editor.insert_char(c),
            Key::Enter => editor.newline(),
            Key::Backspace => editor.backspace(),
            Key::Home => editor.home(),
            Key::End => editor.end(),
            Key::Up => editor.move_up(),
            Key::Down => editor.move_down(),
            Key::Left => editor.move_left(),
            Key::Right => editor.move_right(),
            Key::PageUp => editor.row = editor.row.saturating_sub(10),
            Key::PageDown => {
                editor.row = (editor.row + 10).min(editor.lines.len().saturating_sub(1));
            }
            _ => {}
        }
        if keep {
            self.state.files.editor = Some(editor);
        }
        result
    }

    fn key_procs(&mut self, key: Key) -> Option<Cmd> {
        let len = self.state.procs.filtered().len();
        match key {
            Key::Down | Key::Char('j') => {
                if len > 0 {
                    self.state.procs.selected = (self.state.procs.selected + 1) % len;
                }
                None
            }
            Key::Up | Key::Char('k') => {
                if len > 0 {
                    self.state.procs.selected = (self.state.procs.selected + len - 1) % len;
                }
                None
            }
            Key::Char('r') => {
                if self.state.control_ready {
                    Some(Cmd::ListProcs)
                } else {
                    self.state.set_status("not connected");
                    None
                }
            }
            Key::Char('s') => {
                self.state.procs.sort = self.state.procs.sort.next();
                self.state.procs.sort_entries();
                self.state
                    .set_status(format!("sort: {}", self.state.procs.sort.label()));
                None
            }
            Key::Char('f') | Key::Char('/') => {
                self.state.modal = Some(Modal::Input {
                    title: "Filter processes".into(),
                    prompt: "command, user or pid".into(),
                    value: self.state.procs.filter.clone(),
                    action: InputAction::SetFilter(Screen::Processes),
                });
                None
            }
            Key::Char('x') | Key::Char('X') | Key::Char('i') => {
                if let Some(proc) = self.state.procs.selected_entry() {
                    let signal = match key {
                        Key::Char('X') => "KILL",
                        Key::Char('i') => "INT",
                        _ => "TERM",
                    };
                    self.state.modal = Some(Modal::Confirm {
                        title: format!("Signal {}", proc.pid),
                        message: format!("Send SIG{signal} to {} ({})?", proc.pid, proc.command),
                        action: ConfirmAction::KillProcess {
                            pid: proc.pid,
                            signal: signal.to_string(),
                        },
                    });
                }
                None
            }
            Key::Enter => {
                if let Some(proc) = self.state.procs.selected_entry() {
                    self.state.procs.message =
                        format!("{} {} — {}", proc.pid, proc.user, proc.command);
                    self.state.set_status(self.state.procs.message.clone());
                }
                None
            }
            _ => None,
        }
    }

    fn key_services(&mut self, key: Key) -> Option<Cmd> {
        let len = self.state.services.filtered().len();
        match key {
            Key::Down | Key::Char('j') => {
                if len > 0 {
                    self.state.services.selected = (self.state.services.selected + 1) % len;
                }
                None
            }
            Key::Up | Key::Char('k') => {
                if len > 0 {
                    self.state.services.selected = (self.state.services.selected + len - 1) % len;
                }
                None
            }
            Key::Char('r') => {
                if self.state.control_ready {
                    Some(Cmd::ListServices)
                } else {
                    self.state.set_status("not connected");
                    None
                }
            }
            Key::Char('f') | Key::Char('/') => {
                self.state.modal = Some(Modal::Input {
                    title: "Filter services".into(),
                    prompt: "unit or description".into(),
                    value: self.state.services.filter.clone(),
                    action: InputAction::SetFilter(Screen::Services),
                });
                None
            }
            Key::Char('s') | Key::Char('S') | Key::Char('R') => {
                if let Some(unit) = self.state.services.selected_unit() {
                    let action = match key {
                        Key::Char('s') => "start",
                        Key::Char('S') => "stop",
                        _ => "restart",
                    };
                    self.state.modal = Some(Modal::Confirm {
                        title: format!("{action} {}", unit.unit),
                        message: format!("{action} {}?", unit.unit),
                        action: ConfirmAction::Service {
                            unit: unit.unit.clone(),
                            action: action.to_string(),
                        },
                    });
                }
                None
            }
            Key::Char('d') | Key::Enter => {
                if let Some(unit) = self.state.services.selected_unit() {
                    let details = format!(
                        "{}\nload: {}\nactive: {} ({})\n{}",
                        unit.unit, unit.load, unit.active, unit.sub, unit.description
                    );
                    self.state.services.details = Some(details);
                }
                None
            }
            _ => None,
        }
    }

    fn key_moduled(&mut self, key: Key) -> Option<Cmd> {
        if !self.state.moduled_capable() {
            self.state
                .set_status("server does not advertise moduled (disabled in server.json)");
            return None;
        }
        let len = self.state.moduled.filtered().len();
        match key {
            Key::Down | Key::Char('j') => {
                if len > 0 {
                    self.state.moduled.selected = (self.state.moduled.selected + 1) % len;
                }
                None
            }
            Key::Up | Key::Char('k') => {
                if len > 0 {
                    self.state.moduled.selected = (self.state.moduled.selected + len - 1) % len;
                }
                None
            }
            Key::Home => {
                self.state.moduled.selected = 0;
                None
            }
            Key::End => {
                self.state.moduled.selected = len.saturating_sub(1);
                None
            }
            Key::Char('r') => {
                if self.state.control_ready {
                    Some(Cmd::ModuledStatus)
                } else {
                    self.state.set_status("not connected");
                    None
                }
            }
            Key::Char('s') | Key::Char('x') | Key::Char('R') => {
                let action = match key {
                    Key::Char('s') => "start",
                    Key::Char('x') => "stop",
                    _ => "restart",
                };
                let service = self
                    .state
                    .moduled
                    .status
                    .as_ref()
                    .and_then(|status| status.service.clone());
                if service.is_none() {
                    self.state
                        .set_status("moduled.service is not configured on the server");
                    return None;
                }
                self.state.modal = Some(Modal::Confirm {
                    title: format!("{action} moduled"),
                    message: format!(
                        "systemctl {action} {}?",
                        service.unwrap_or_else(|| "moduled.service".into())
                    ),
                    action: ConfirmAction::ModuledAction {
                        action: action.to_string(),
                    },
                });
                None
            }
            Key::Char('l') => {
                let service = self
                    .state
                    .moduled
                    .status
                    .as_ref()
                    .and_then(|status| status.service.clone());
                let Some(service) = service else {
                    self.state
                        .set_status("no moduled.service configured; cannot open logs");
                    return None;
                };
                if !self.state.stream_ready {
                    self.state.set_status("stream channel is not connected");
                    return None;
                }
                self.state.logs.source = LogSource::Journal;
                self.state.logs.target = service.clone();
                self.state.logs.lines.clear();
                self.state.logs.filter.clear();
                self.state.logs.active = true;
                self.state.active_stream = Some(ActiveStream::Logs);
                let mut commands = Vec::new();
                if let Some(cmd) = self.state.goto_screen(Screen::Logs) {
                    commands.push(cmd);
                }
                commands.push(Cmd::OpenLogs {
                    source: "journal".into(),
                    target: Some(service),
                    follow: true,
                });
                Some(Cmd::Batch(commands))
            }
            Key::Enter | Key::Char('d') => {
                let Some(module) = self.state.moduled.selected_module() else {
                    self.state.set_status("no module selected");
                    return None;
                };
                let mut details = format!("module: {}", module.name);
                details.push_str(&format!(
                    "\nnext:   {}",
                    module.next.as_deref().unwrap_or("-")
                ));
                details.push_str(&format!(
                    "\nlast:   {}",
                    module.last.as_deref().unwrap_or("-")
                ));
                details.push_str(&format!(
                    "\nproblem: {}",
                    module.problem.as_deref().unwrap_or("-")
                ));
                if let Some(status) = &self.state.moduled.status {
                    if !status.check_output.is_empty() {
                        let tail: Vec<&str> = status
                            .check_output
                            .lines()
                            .rev()
                            .take(30)
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect();
                        details.push_str("\n\ncheck output (tail):\n");
                        details.push_str(&tail.join("\n"));
                    }
                    if !status.summary.is_empty() {
                        details.push_str(&format!("\n\nsummary: {}", status.summary));
                    }
                }
                self.state.moduled.details = Some(details);
                None
            }
            Key::Char('/') | Key::Char('f') => {
                self.state.modal = Some(Modal::Input {
                    title: "Filter modules".into(),
                    prompt: "name or problem substring".into(),
                    value: self.state.moduled.filter.clone(),
                    action: InputAction::SetFilter(Screen::Moduled),
                });
                None
            }
            _ => None,
        }
    }

    fn key_logs(&mut self, key: Key) -> Option<Cmd> {
        match key {
            Key::Char('o') => {
                let value = self.state.logs.source_label();
                self.state.modal = Some(Modal::Input {
                    title: "Open logs".into(),
                    prompt: "journal unit or absolute file path".into(),
                    value,
                    action: InputAction::OpenLogs,
                });
                None
            }
            Key::Char('f') => {
                self.state.logs.follow = !self.state.logs.follow;
                self.state.set_status(format!(
                    "follow {}",
                    if self.state.logs.follow { "on" } else { "off" }
                ));
                if self.state.logs.active {
                    let source = match self.state.logs.source {
                        LogSource::Journal => "journal".to_string(),
                        LogSource::File => "file".to_string(),
                    };
                    let target = if self.state.logs.target.is_empty() {
                        None
                    } else {
                        Some(self.state.logs.target.clone())
                    };
                    return Some(Cmd::Batch(vec![
                        Cmd::CloseLogs,
                        Cmd::OpenLogs {
                            source,
                            target,
                            follow: self.state.logs.follow,
                        },
                    ]));
                }
                None
            }
            Key::Char('c') => {
                self.state.logs.lines.clear();
                self.state.logs.scroll = 0;
                None
            }
            Key::Char('w') => {
                self.state.modal = Some(Modal::Input {
                    title: "Save logs".into(),
                    prompt: "local destination path".into(),
                    value: "./pilot-logs.txt".into(),
                    action: InputAction::SaveLogs,
                });
                None
            }
            Key::Char('r') => {
                let source = match self.state.logs.source {
                    LogSource::Journal => "journal".to_string(),
                    LogSource::File => "file".to_string(),
                };
                let target = if self.state.logs.target.is_empty() {
                    None
                } else {
                    Some(self.state.logs.target.clone())
                };
                self.state.logs.lines.clear();
                self.state.logs.active = true;
                self.state.active_stream = Some(ActiveStream::Logs);
                Some(Cmd::OpenLogs {
                    source,
                    target,
                    follow: self.state.logs.follow,
                })
            }
            Key::Char('/') => {
                self.state.modal = Some(Modal::Input {
                    title: "Filter logs".into(),
                    prompt: "substring".into(),
                    value: self.state.logs.filter.clone(),
                    action: InputAction::SetFilter(Screen::Logs),
                });
                None
            }
            Key::Up | Key::Char('k') => {
                self.state.logs.scroll = self.state.logs.scroll.saturating_add(1);
                None
            }
            Key::Down | Key::Char('j') => {
                self.state.logs.scroll = self.state.logs.scroll.saturating_sub(1);
                None
            }
            Key::PageUp => {
                self.state.logs.scroll = self.state.logs.scroll.saturating_add(15);
                None
            }
            Key::PageDown => {
                self.state.logs.scroll = self.state.logs.scroll.saturating_sub(15);
                None
            }
            Key::Esc => {
                if self.state.logs.active {
                    self.state.logs.active = false;
                    self.state.active_stream = None;
                    Some(Cmd::CloseLogs)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn key_settings(&mut self, key: Key) -> Option<Cmd> {
        let pins = self.state.pinned_keys();
        let len = pins.len();
        match key {
            Key::Down | Key::Char('j') => {
                if len > 0 {
                    self.state.settings.selected = (self.state.settings.selected + 1) % len;
                }
                None
            }
            Key::Up | Key::Char('k') => {
                if len > 0 {
                    self.state.settings.selected = (self.state.settings.selected + len - 1) % len;
                }
                None
            }
            Key::Char('x') => {
                if let Some((name, _, _)) = pins.get(self.state.settings.selected) {
                    self.state.modal = Some(Modal::Confirm {
                        title: format!("Clear pinned key for {name}"),
                        message: "The next direct connection will require TOFU confirmation."
                            .into(),
                        action: ConfirmAction::ClearPin(name.clone()),
                    });
                }
                None
            }
            _ => None,
        }
    }
}

pub fn hex_dump(data: &[u8], max: usize) -> String {
    let data = &data[..data.len().min(max)];
    let mut out = String::new();
    for (offset, chunk) in data.chunks(16).enumerate() {
        let mut hex = String::new();
        let mut ascii = String::new();
        for byte in chunk {
            hex.push_str(&format!("{byte:02x} "));
            ascii.push(if byte.is_ascii_graphic() || *byte == b' ' {
                *byte as char
            } else {
                '.'
            });
        }
        out.push_str(&format!("{:08x}  {hex:<48} |{ascii}|\n", offset * 16));
    }
    if data.len() < max {
        out.push_str(&format!("\n{} bytes\n", data.len()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str) -> Profile {
        Profile::new(
            name,
            Transport::Direct {
                host: "127.0.0.1".into(),
                port: 7777,
                server_public_key: None,
            },
        )
    }

    fn app() -> App {
        let mut state = State::new(
            vec![profile("a"), profile("b")],
            "/tmp/client.json".into(),
            "FP".into(),
            None,
            None,
        );
        state.control_ready = true;
        state.stream_ready = true;
        App::new(state)
    }

    #[test]
    fn screen_navigation_with_numbers_and_tabs() {
        let mut app = app();
        app.update(Msg::Key(Key::Char('4')));
        assert_eq!(app.state.screen, Screen::Files);
        app.update(Msg::Key(Key::Tab));
        assert_eq!(app.state.screen, Screen::Processes);
        app.update(Msg::Key(Key::BackTab));
        assert_eq!(app.state.screen, Screen::Files);
        app.update(Msg::Key(Key::Char('q')));
        assert_eq!(app.state.screen, Screen::Connections);
        app.update(Msg::Key(Key::Char('q')));
        assert!(app.state.should_quit);
    }

    #[test]
    fn modal_confirm_delete_profile() {
        let mut app = app();
        app.state.selected_profile = 0;
        app.update(Msg::Key(Key::Char('d')));
        assert!(matches!(app.state.modal, Some(Modal::Confirm { .. })));
        let cmd = app.update(Msg::Key(Key::Char('y')));
        assert!(matches!(cmd, Some(Cmd::RemoveProfile(_))));
        assert_eq!(app.state.profiles.len(), 1);
        assert!(app.state.modal.is_none());
    }

    #[test]
    fn modal_cancel_keeps_profile() {
        let mut app = app();
        app.update(Msg::Key(Key::Char('d')));
        app.update(Msg::Key(Key::Esc));
        assert_eq!(app.state.profiles.len(), 2);
        assert!(app.state.modal.is_none());
    }

    #[test]
    fn profile_form_submit_builds_direct_profile() {
        let mut app = app();
        app.update(Msg::Key(Key::Char('n')));
        // name
        for c in "box".chars() {
            app.update(Msg::Key(Key::Char(c)));
        }
        app.update(Msg::Key(Key::Tab));
        app.update(Msg::Key(Key::Char('d'))); // direct
        app.update(Msg::Key(Key::Tab));
        for c in "example.net".chars() {
            app.update(Msg::Key(Key::Char(c)));
        }
        app.update(Msg::Key(Key::Tab));
        // port default remains empty; submit uses 7777
        let cmd = app.update(Msg::Key(Key::Enter));
        let Some(Cmd::SaveProfile { profile, .. }) = cmd else {
            panic!("expected save profile, got {cmd:?}");
        };
        assert_eq!(profile.name, "box");
        assert!(matches!(
            profile.transport,
            Transport::Direct { port: 7777, .. }
        ));
    }

    #[test]
    fn palette_parses_commands() {
        assert_eq!(
            parse_palette("files").unwrap(),
            PaletteCommand::Screen(Screen::Files)
        );
        assert_eq!(
            parse_palette("screen 7").unwrap(),
            PaletteCommand::Screen(Screen::Logs)
        );
        assert_eq!(
            parse_palette("screen dashboard").unwrap(),
            PaletteCommand::Screen(Screen::Dashboard)
        );
        assert_eq!(
            parse_palette("moduled").unwrap(),
            PaletteCommand::Screen(Screen::Moduled)
        );
        assert_eq!(
            parse_palette("connect box").unwrap(),
            PaletteCommand::Connect(Some("box".into()))
        );
        assert!(parse_palette("bogus").is_err());
        assert!(parse_palette("screen 42").is_err());
        assert!(parse_palette("").is_err());
    }

    #[test]
    fn palette_enter_switches_screen() {
        let mut app = app();
        app.update(Msg::Key(Key::Char(':')));
        for c in "files".chars() {
            app.update(Msg::Key(Key::Char(c)));
        }
        app.update(Msg::Key(Key::Enter));
        assert_eq!(app.state.screen, Screen::Files);
        assert!(app.state.palette.is_none());
    }

    #[test]
    fn shell_history_and_run() {
        let mut app = app();
        app.state.screen = Screen::Shell;
        for c in "uname -a".chars() {
            app.update(Msg::Key(Key::Char(c)));
        }
        let cmd = app.update(Msg::Key(Key::Enter));
        assert_eq!(cmd, Some(Cmd::RunCommand("uname -a".into())));
        assert!(app.state.shell.running);
        assert_eq!(app.state.shell.history.len(), 1);
        app.update(Msg::Key(Key::Up));
        assert_eq!(app.state.shell.input, "uname -a");
        app.update(Msg::Key(Key::Down));
        assert!(app.state.shell.input.is_empty());
    }

    #[test]
    fn tofu_confirmation_returns_trusted_connect() {
        let mut app = app();
        app.update(Msg::PinRequired {
            profile: profile("a"),
            server_key: "AAAA".into(),
            fingerprint: "AA:BB".into(),
            sas: "001 002 003 004 005 006".into(),
        });
        assert!(matches!(app.state.modal, Some(Modal::Tofu { .. })));
        let cmd = app.update(Msg::Key(Key::Char('y')));
        match cmd {
            Some(Cmd::Connect { trust, .. }) => assert_eq!(trust.as_deref(), Some("AAAA")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn file_sort_and_filter() {
        let mut app = app();
        app.state.screen = Screen::Files;
        app.state.files.entries = vec![
            FsEntry {
                name: "b.txt".into(),
                path: "/b.txt".into(),
                kind: "file".into(),
                size: 10,
                mtime: 1,
                mode: 0,
            },
            FsEntry {
                name: "adir".into(),
                path: "/adir".into(),
                kind: "dir".into(),
                size: 0,
                mtime: 2,
                mode: 0,
            },
        ];
        app.update(Msg::Key(Key::Char('s')));
        assert_eq!(app.state.files.sort, FileSort::Size);
        app.state.files.filter = "b".into();
        assert_eq!(app.state.files.filtered_entries().len(), 1);
    }

    #[test]
    fn stream_output_buffers_partial_lines() {
        let mut shell = ShellState::default();
        shell.push_output("stdout", "hel");
        assert!(shell.lines.is_empty());
        shell.push_output("stdout", "lo\nworld");
        assert_eq!(shell.lines.len(), 1);
        assert_eq!(shell.lines[0].text, "hello");
        shell.flush_buffers();
        assert_eq!(shell.lines.len(), 2);
        assert_eq!(shell.lines[1].text, "world");
    }

    #[test]
    fn hex_dump_formats_bytes() {
        let text = hex_dump(b"hi", 16);
        assert!(text.contains("68 69"));
        assert!(text.contains("|hi|"));
    }

    #[test]
    fn scrollback_limit_is_configurable() {
        let mut shell = ShellState {
            limit: 3,
            ..ShellState::default()
        };
        for i in 0..10 {
            shell.push_output("stdout", &format!("line {i}\n"));
        }
        assert_eq!(shell.lines.len(), 3);
        assert_eq!(shell.lines[2].text, "line 9");

        let mut logs = LogsState {
            limit: 2,
            ..LogsState::default()
        };
        for i in 0..5 {
            logs.push(format!("log {i}"));
        }
        assert_eq!(logs.lines.len(), 2);
        assert_eq!(logs.lines[1], "log 4");
    }

    fn moduled_status() -> ModuledStatusResult {
        ModuledStatusResult {
            running: true,
            service: Some("moduled.service".into()),
            binary: "moduled".into(),
            check_exit: 0,
            check_output: "alpha: next soon\n1 modules, 0 with problems".into(),
            modules: vec![ModuledModule {
                name: "alpha".into(),
                next: Some("soon".into()),
                last: Some("yesterday ok".into()),
                problem: None,
            }],
            summary: "1 modules, 0 with problems".into(),
        }
    }

    #[test]
    fn moduled_screen_navigation_capability_and_shortcut() {
        let mut app = app();
        app.state.welcome = Some(pilot_proto::Welcome {
            server_version: "test".into(),
            hostname: "h".into(),
            os: "linux".into(),
            capabilities: vec!["moduled".into()],
            server_public_key: None,
        });
        app.update(Msg::Key(Key::Char('0')));
        assert_eq!(app.state.screen, Screen::Moduled);
        app.update(Msg::Key(Key::Char('m')));
        assert_eq!(app.state.screen, Screen::Moduled);

        // Typing m in the shell stays input, not a screen shortcut.
        app.update(Msg::Key(Key::Char('3')));
        app.update(Msg::Key(Key::Char('m')));
        assert_eq!(app.state.screen, Screen::Shell);
        assert_eq!(app.state.shell.input, "m");
    }

    #[test]
    fn moduled_refresh_action_and_details() {
        let mut app = app();
        app.state.screen = Screen::Moduled;
        app.state.welcome = Some(pilot_proto::Welcome {
            server_version: "test".into(),
            hostname: "h".into(),
            os: "linux".into(),
            capabilities: vec!["moduled".into()],
            server_public_key: None,
        });
        app.update(Msg::ModuledStatus(moduled_status()));
        assert!(app.state.moduled.status.is_some());
        assert_eq!(app.state.moduled.filtered().len(), 1);

        app.update(Msg::Key(Key::Enter));
        assert!(app
            .state
            .moduled
            .details
            .as_deref()
            .unwrap()
            .contains("alpha"));

        app.update(Msg::Key(Key::Char('s')));
        assert!(matches!(app.state.modal, Some(Modal::Confirm { .. })));
        let cmd = app.update(Msg::Key(Key::Char('y')));
        assert_eq!(cmd, Some(Cmd::ModuledAction("start".into())));

        let cmd = app.update(Msg::ModuledActionDone(ModuledActionResult {
            action: "start".into(),
            running: true,
            output: "ok".into(),
        }));
        assert_eq!(cmd, Some(Cmd::ModuledStatus));
        assert!(app.state.status.contains("systemctl start"));
    }

    #[test]
    fn moduled_incapable_server_reports_clear_message() {
        let mut app = app();
        app.state.screen = Screen::Moduled;
        app.state.welcome = Some(pilot_proto::Welcome {
            server_version: "test".into(),
            hostname: "h".into(),
            os: "linux".into(),
            capabilities: vec!["exec".into()],
            server_public_key: None,
        });
        app.update(Msg::Key(Key::Char('r')));
        assert!(app.state.status.contains("does not advertise moduled"));
    }

    #[test]
    fn settings_clear_pin_confirmation() {
        let mut app = app();
        app.state.profiles[0]
            .transport
            .set_server_public_key(Some(B64.encode([7u8; 32])));
        app.state.screen = Screen::Settings;
        assert_eq!(app.state.pinned_keys().len(), 1);
        app.update(Msg::Key(Key::Char('x')));
        assert!(matches!(app.state.modal, Some(Modal::Confirm { .. })));
        let cmd = app.update(Msg::Key(Key::Char('y')));
        assert!(matches!(cmd, Some(Cmd::ClearPin(_))));
    }
}
