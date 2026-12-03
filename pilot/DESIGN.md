# pilot — design, threat model and protocol

`pilot` is an encrypted client/server administration tool. The **owner is the
client**: they keep a TUI on their own machine, connect to servers they manage,
and administer those servers interactively. A small daemon (`pilotd`) runs as
the managed user (root is optional) and exposes capabilities over a single,
transport-agnostic protocol.

This document records the research and the decisions behind v0.1. It is meant to
be reviewable on its own: architecture, threat model, crypto rationale, protocol
specification, permission model, TUI information architecture, limitations and a
roadmap live here. `README.md` is the quick start.

---

## 1. Problem and goals

Managing a handful of servers today usually means SSH plus a pile of one-off
commands. That works, but it is not a coherent administration surface: there is
no consistent file browser, process table, service control, log viewer or
dashboard, and every action has different ergonomics. Existing control panels
are web applications with a large attack surface and a different trust model
(the panel is the authority). `pilot` keeps authority with the client and the
server's own local permissions.

Goals:

- **One extensive TUI** for dashboards, shell, files, processes, services and
  logs, with a stable keyboard model, modals and a command palette.
- **Two transports with the same protocol**: OpenSSH stdio (reuse existing
  trust, agent, keys and 2FA) and direct end-to-end encrypted TCP (Noise XX with
  pinned server keys and an authorized-client allowlist).
- **No plaintext fallback.** Direct connections are always Noise; SSH relies on
  the OpenSSH channel.
- **Explicit trust decisions.** The client pins a server public key per profile
  (TOFU on first connect, hard failure on mismatch); the server authorizes
  client public keys from its config.
- **Boring, debuggable wire format.** Newline-delimited JSON with base64 binary
  fields, so the protocol behaves identically on stdio and TCP and can be
  inspected with ordinary tools when the transport is a test harness.
- **Reviewable implementation.** Small modules, a lean dependency set, safe
  Rust (`#![forbid(unsafe_code)]`), Linux-first with graceful degradation.

Non-goals for v0.1:

- Multi-user RBAC, session recording, or a web UI.
- Replacing SSH configuration management, containers or orchestration.
- A general remote-desktop / file-sync product.
- Windows server parity. The code compiles on non-Linux targets and returns
  clear “unsupported” errors where `/proc`, `journalctl` or `systemctl` are
  missing, but Linux is the tested platform.
- A sandbox around Exec. File roots are confined, but an authorized client can
  still run arbitrary commands as the daemon user.

---

## 2. Threat model

### 2.1 Assets

- The server's files, processes and services, bounded by the daemon's Unix
  identity and the configured feature flags / file roots.
- The client's identity private key (`identity.key`).
- The server's identity private key (`server.key`).
- The pinned server public keys in the client config (trust anchors).
- Command output, file contents and logs in transit.

### 2.2 Actors

- **Owner/client**: trusted to administer the server. Their machine is trusted
  for the duration of a session.
- **Server**: trusted to execute what it is asked to execute. A compromised
  server can always do anything the daemon's user can do; encryption does not
  change that.
- **Network attacker**: can observe, drop, delay, replay or modify traffic. May
  control a port forward, proxy or DNS answer.
- **Unauthorized client**: has network reachability to a direct listener but no
  authorized private key.
- **Local unprivileged user on the server**: cannot read the key files (0600)
  unless they can already act as the daemon user. They are subject to the same
  filesystem permissions as any process of that user.

### 2.3 Trust models per transport

**SSH transport.** Trust is delegated to OpenSSH: host key verification,
server authentication, user authentication (keys, agent, 2FA), channel
encryption and integrity. `pilotd --stdio` speaks the protocol over the SSH
channel. We deliberately do **not** stack Noise inside SSH: the channel is
already encrypted and authenticated, a second handshake adds no security and
creates a confusing “which key authenticates what” story. The SSH config, host
key aliases, jump hosts, agent forwarding policy and 2FA are all the user's
existing, audited tools.

**Direct transport.** Trust is end-to-end and explicit:

- The server has a static X25519 key (`server.key`).
- The client has a static X25519 key (`identity.key`).
- The server accepts only public keys listed in `authorized_clients`.
- The client pins the server public key in the profile. On first contact it
  shows the SHA-256 fingerprint and requires confirmation (TOFU); later
  connections hard-fail on mismatch.
- Noise XX authenticates both static keys and provides forward secrecy. A
  passive recorder cannot decrypt a later session even if both long-term keys
  leak later.

An active MITM on the first direct connection can present its own key. TOFU
cannot prevent that; comparing the fingerprint out of band (or pinning it
manually) does. This is the same trade-off as SSH's `StrictHostKeyChecking=ask`
on first use, made explicit in the UI.

### 2.4 What end-to-end encryption protects

- Confidentiality and integrity of the protocol on hostile networks, including
  through port forwards and reverse proxies that terminate TCP.
- Server authentication to the client (pinned static key) and client
  authentication to the server (allowlist) for the direct transport.
- Forward secrecy of recorded direct sessions.

It does **not** protect against:

- A compromised server or a malicious daemon operator; exec is a shell by
  design and the daemon runs with the managed user's authority.
- A compromised client machine or a user who confirms the wrong fingerprint.
- Traffic analysis (sizes and timing of frames are visible).
- Authorization mistakes in `server.json` (for example `file_roots: ["/"]`
  intentionally grants the whole filesystem to authorized clients).
- Anything outside the daemon's process/user boundary.

---

## 3. Architecture

```
 client host                                      managed server
┌───────────────────────────────┐                ┌──────────────────────────────┐
│ pilot (TUI)                   │  transport 1   │ sshd                         │
│  App state + update + view    │ ─────────────▶ │  └─ pilotd --stdio           │
│  session actors (tokio)       │   OpenSSH      │                              │
│   ├ control session ──────────┼────────────────┼─ framed JSON RPC             │
│   └ stream session ───────────┼──┐             │                              │
│                               │  │ transport 2 │ pilotd serve :7777           │
│                               │  └── Noise ───▶│  └─ framed JSON RPC          │
└───────────────────────────────┘   over TCP     └──────────────────────────────┘
```

The protocol layer only knows `AsyncRead + AsyncWrite`. Transports move bytes:

- **SSH**: `pilot` spawns the system `ssh` client with piped stdio and runs
  `pilotd --stdio` remotely. One SSH process per session.
- **Direct**: `pilot` connects TCP, performs a Noise XX handshake with static
  keys, then runs the same framed JSON protocol over the encrypted stream.

The TUI uses two connections per profile:

- a **control** session for request/response calls (SysInfo, files, processes,
  services);
- a **stream** session for long-lived output (Exec, logs), which can be
  cancelled without blocking control calls.

This is why the protocol stays “one sequential request per connection” while the
UI remains responsive: streaming and control are separate byte streams. A
server also accepts `ExecCancel` / `LogsClose` on the streaming connection while
the stream is active, so cancellation is immediate.

### 3.1 Workspace layout

```
pilot/
  Cargo.toml            # separate workspace, own Cargo.lock
  DESIGN.md
  README.md
  crates/
    proto/              # message types, framing, Noise, keys, config, client conn
      src/{lib,message,framing,crypto,identity,config,conn,transport}.rs
    server/             # binary pilotd
      src/{main,protocol,exec,files,procs,services,moduled,logs,sysinfo,audit,cancel,context,errors,logging}.rs
      src/files/{linux,legacy}.rs  # fd-anchored ops + canonicalization fallback
    client/             # binary pilot
      src/{main,cli,transport}.rs
      src/tui/{mod,app,view,runtime,session}.rs
  tests are in-crate and in crates/*/tests/
```

`pilot` is not a member of the root repository workspace; it has its own
`Cargo.lock`, MSRV (`rust-version = "1.89"`) and CI workflow. The existing
`moduled` crate and lockfile are untouched.

---

## 4. Transport and crypto rationale

### 4.1 Why Noise XX, and not TLS

- **No PKI.** We do not have certificate authorities for “my laptop talks to my
  box”. A Noise static-key pin is exactly the trust model we want: one key, one
  fingerprint, one explicit decision. TLS would require either a private CA,
  self-signed certificate plumbing, or hostname validation that does not match
  IP-only servers well.
- **Mutual authentication in one handshake.** XX authenticates both parties'
  static keys. The server checks the client key after message 3; the client
  checks the server key after message 2 (before revealing its own static key in
  message 3, so a wrong pin aborts before client authentication).
- **Small, reviewed primitives.** Noise specifies the handshake composition;
  the implementation is the [`snow`](https://crates.io/crates/snow) crate
  (0.10). The suite is `Noise_XX_25519_ChaChaPoly_BLAKE2s`:
  X25519 ECDH, ChaCha20-Poly1305 AEAD, BLAKE2s hash/HKDF.
- **Forward secrecy and a compact record layer.** `snow::TransportState`
  provides per-record AEAD with nonce management; we add length-prefixed
  records (max 32 KiB plaintext per record) over the byte stream.
- **Auditability.** The handshake is a few hundred lines in `proto/src/crypto.rs`
  plus a well-known library, instead of a TLS stack and certificate policy.

SSH mode uses OpenSSH's own crypto and authentication and does not layer Noise;
layering would only duplicate work.

### 4.2 Key generation and fingerprints

- X25519 keypair generation uses `snow::Builder::generate_keypair`.
- Key files are JSON with base64 private/public keys, written with mode 0600
  (parent directory 0700) on Unix.
- Fingerprint = SHA-256 of the raw public key, rendered as uppercase hex groups
  of four separated by colons, for example
  `A1B2:C3D4:…`. The config stores the base64 public key; comparisons decode to
  raw bytes, never strings.
- The same key format is used by client and server, so
  `pilot fingerprint --key ~/.config/pilot/server.key` prints the server key
  fingerprint without a running server.

### 4.3 TOFU flow and SAS (direct)

Noise XX exposes a handshake hash covering both static keys and both ephemeral
keys. `pilot-proto` derives a **short authentication string (SAS)**: six groups
of three decimal digits (18 digits) from the first 24 bytes of that hash. Each
direct connection has its own SAS; the server logs the SAS for that handshake.

1. Profile has no `server_public_key`.
2. The client connects, performs Noise XX with no pin, and learns the responder
   static key, its SHA-256 fingerprint, and the SAS.
3. The TUI shows a blocking modal with the fingerprint and SAS. `y` pins the key
   in `client.json` and reconnects; anything else refuses. The CLI has the same
   flow through `pilot trust <profile>` (`--yes`, or
   `--fingerprint <hex>` for scripts).
4. `pilot profiles pin <name> <base64-key>` sets a pin manually when the key was
   obtained out of band.
5. On every later connection the pinned key is passed to the handshake. A
   mismatch aborts before the client sends its own static key.

Comparing the SAS **out of band** (read it from the server log, not from the
same network path) authenticates the specific handshake and defeats a
first-connection MITM. Blindly accepting the fingerprint/SAS shown by an
unknown server does not: it only records the key for future connections.

---

## 5. Configuration

All paths default under `$PILOT_CONFIG_DIR`, else `$XDG_CONFIG_HOME/pilot`, else
`$HOME/.config/pilot`. Config and key files are written 0600.

### 5.1 Server (`server.json`)

```json
{
  "listen": "127.0.0.1:7777",
  "identity_path": "/etc/pilot/server.key",
  "authorized_clients": [
    { "public_key": "base64 X25519 public key", "label": "laptop" }
  ],
  "file_roots": ["/srv", "/var/log"],
  "audit_log": "/var/log/pilot/audit.jsonl",
  "moduled": {
    "enabled": true,
    "binary": "moduled",
    "modules": "/srv/modules",
    "state": "/var/lib/moduled",
    "service": "moduled.service"
  },
  "features": {
    "exec": true,
    "files": true,
    "processes": true,
    "services": true,
    "logs": true
  }
}
```

`pilotd` creates a default config and `server.key` on first run. An empty
`authorized_clients` means direct connections are rejected. `identity_path` is
resolved relative to the config file when omitted. `file_roots` must be absolute
and are opened once at startup; invalid roots are logged and skipped. The
default root is `/` because the tool is for administrators — narrow it in
production. `audit_log` is optional: when set it is created 0600 and receives
one JSON line per request (UTC timestamp, client key fingerprint, request kind,
short target, outcome, duration ms). The `moduled` section is optional and
disabled by default; when present, `binary` must be non-empty, `modules` and
`state` must be absolute, and `service` must be non-empty if set.

### 5.2 Client (`client.json`)

```json
{
  "profiles": [
    {
      "name": "prod",
      "transport": {
        "type": "direct",
        "host": "server.example.com",
        "port": 7777,
        "server_public_key": "base64 X25519 public key"
      }
    },
    {
      "name": "sshbox",
      "transport": {
        "type": "ssh",
        "host": "server.example.com",
        "port": 22,
        "user": "admin",
        "identity": "/home/me/.ssh/id_ed25519",
        "remote_command": "~/.local/bin/pilotd --stdio",
        "ssh_options": ["-o", "StrictHostKeyChecking=yes", "-J", "jump.example.com"]
      }
    }
  ],
  "last_screen": "dashboard",
  "last_profile": "prod",
  "scrollback_lines": 5000
}
```

`ssh_options` is a list of argv elements appended to the `ssh` command before
the destination. Each element is passed as one argument (never a shell string),
so `-o`/`ProxyJump`/`-J`/`-F` are safe to configure; the destination and remote
command remain separate arguments. `scrollback_lines` controls the shell and log
retention (100–100000, default 5000).

Profiles are managed by the TUI (Connections screen: `n`, `e`, `d`) and by
`pilot profiles list|add|remove|pin` for scripts.

---

## 6. Protocol specification

### 6.1 Envelope and framing

One envelope per line:

```json
{"v":1,"id":42,"msg":{"type":"ping"}}
```

- `v`: envelope/protocol version, currently `1`.
- `id`: unsigned 64-bit correlation id. The handshake uses id `0`.
- `msg`: internally tagged message (`type` field, snake_case).

Limits: maximum frame/line 16 MiB, read timeout for the handshake 10 s, maximum
handshake message 64 KiB, maximum file read 8 MiB per request, maximum Noise
record plaintext 32 KiB. A peer that exceeds a limit is disconnected.

Framing is newline-delimited JSON (`proto/src/framing.rs`). `FrameReader`
enforces the line cap before parsing and tracks how much of the current frame
has already been scanned, so multi-megabyte frames do not trigger quadratic
rescans; `FrameWriter` refuses oversized frames and flushes every frame so the
Noise record layer sees whole messages.

### 6.2 Handshake

1. Client sends `Hello { protocol_version, client_name, client_version }`
   (id 0), wrapped by whichever transport is in use.
2. Server replies `Welcome { server_version, hostname, os, capabilities,
   server_public_key? }`. `server_public_key` is present for direct connections
   and absent over SSH (sshd authenticated the server).
3. A version mismatch yields `Err { code: "version_mismatch" }` followed by
   connection close.

On direct TCP the Noise handshake happens **before** `Hello`. After the final
Noise message both sides can read the handshake hash and derive the SAS
described in §4.3. On SSH the transport handshake is the SSH connection itself.

### 6.3 Message table

| Message | Direction | Kind | Payload / response |
|---|---|---|---|
| `hello` | C→S | handshake | version, client name/version |
| `welcome` | S→C | handshake | version, host, OS, capabilities, optional server key |
| `ok` | S→C | response | arbitrary JSON payload |
| `err` | S→C | response | `code`, `message` |
| `event` | S→C | stream | `stream: "stdout"|"stderr"`, `data_b64` |
| `exit` | S→C | stream | process exit `code` |
| `log_line` | S→C | stream | `line` |
| `end` | S→C | stream | no payload; stream is complete |
| `ping` | C→S | request | `{ "pong": true }` |
| `sys_info` | C→S | request | `SysInfo` |
| `exec` | C→S | streaming request | `command`, optional `cwd` |
| `exec_cancel` | C→S | control during stream | cancels the active Exec |
| `fs_list` | C→S | request | `path`, `show_hidden` → `FsListing` |
| `fs_read` | C→S | request | `path`, `max_bytes?`, `offset?` → `FsReadResult` |
| `fs_write` | C→S | request | `path`, `data_b64`, `append` → `FsStatResult` |
| `fs_mkdir` | C→S | request | `path`, `recursive` → `FsStatResult` |
| `fs_rename` | C→S | request | `from`, `to` → `FsStatResult` |
| `fs_delete` | C→S | request | `path`, `recursive` → `{ "deleted": path }` |
| `fs_stat` | C→S | request | `path` → `FsStatResult` |
| `proc_list` | C→S | request | `ProcEntry[]` |
| `proc_kill` | C→S | request | `pid`, `signal` (`TERM`/`KILL`/`INT`) |
| `svc_list` | C→S | request | `ServiceUnit[]` |
| `svc_action` | C→S | request | `unit`, `action` (`start`/`stop`/`restart`/`status`/…) → output/exit code |
| `moduled_status` | C→S | request | server config → `ModuledStatusResult` (running, service, binary, exit, parsed modules, summary, raw output) |
| `moduled_action` | C→S | request | `action` (`start`/`stop`/`restart`; requires configured service) → `ModuledActionResult` |
| `logs_open` | C→S | streaming request | `source: "journal"|"file"`, `target?`, `follow`, `lines?` |
| `logs_close` | C→S | control during stream | cancels the active log stream |
| `disconnect` | C→S | request | graceful close |

Response payloads (`SysInfo`, `FsListing`, `ProcEntry`, `ServiceUnit`, …) are
defined in `proto/src/message.rs` and serialized as plain JSON. Binary file
content is base64; `FsReadResult.encoding` is `text` when the bytes are valid
UTF-8 and `binary` otherwise. `offset`/`eof`/`truncated` support chunked
transfers; the client caps transfers at 512 MiB and the server at 8 MiB per
read/write.

### 6.4 Streaming lifecycle

A streaming request is acknowledged by frames, not by `ok`:

```
C→S exec(id=7)
S→C event(id=7, stdout, ...)*
S→C event(id=7, stderr, ...)*
S→C exit(id=7, code=3)
S→C end(id=7)
```

While a stream is active, ordinary requests receive `err { code: "busy" }`.
`exec_cancel` and `logs_close` are accepted and answered with their own `ok`
frame; the stream ends with `exit` (exec) and `end`. The server clears its busy
state **before** sending `end`, so a client can issue the next request as soon
as it sees `end`. On disconnect or reader failure the server cancels the active
stream token and terminates the process group.

Error codes used by v1: `version_mismatch`, `bad_handshake`, `busy`, `invalid`,
`forbidden`, `not_found`, `already_exists`, `unsupported`, `internal`.

---

## 7. Server capability and permission model

`pilotd` runs as the managed user. When started as root it has root's authority;
when started as a normal user it is bounded by that user's permissions. It does
not drop privileges or use ambient capabilities.

Per-request authorization:

- `features.exec` gates Exec (a shell by design: `/bin/sh -c COMMAND`, or
  `cmd /C` on Windows).
- `features.files` gates listing/read/write/mkdir/rename/delete/stat. Every path
  is normalized lexically (`..` rejected), matched against the longest
  configured root, and operated on through that root's directory fd.
  - **Linux:** each root is opened once at startup and every operation uses
    `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)` (kernel 5.6+); reads and
    writes use the returned fd, and mkdir/rename/delete use
    `mkdirat`/`renameat`/`unlinkat` with opened parent directory fds. Symlinks are resolved only beneath the
    root, so a symlink swapped in after validation cannot escape it. Atomic
    non-append writes create the temp file and rename it through the same parent
    fd. Recursive directory walks use directory fds and `statat` with
    `AT_SYMLINK_NOFOLLOW`.
  - **Other platforms:** the canonicalization fallback checks the nearest
    existing ancestor and appends the remaining components. It rejects `..` and
    symlink escapes but retains the legacy check/use window.
  - Roots themselves cannot be renamed or deleted.
- `features.processes` gates `/proc` listing and `kill` (`TERM`/`KILL`/`INT`,
  pids > 1 only). `/proc` absence returns `unsupported`. CPU% is computed from
  utime+stime deltas between consecutive ProcList samples divided by elapsed
  wall time; RSS uses `sysconf(_SC_PAGE_SIZE)`. The first sample reports 0%.
- `features.services` gates `systemctl` listing/actions. Missing `systemctl` or
  a non-systemd host returns `unsupported`; action output and exit code are
  returned even on failure so the TUI can show the real error.
- `moduled` (optional config section) gates scheduler integration. Status runs
  the configured binary with `--check` plus `--modules`/`--state` (10 s timeout,
  1 MiB retained output), parses module lines and the summary, and detects
  running state with `systemctl is-active <service>` or, without a service,
  `<state>/daemon.lock` as a best effort. Actions require `moduled.service` and
  run `systemctl start|stop|restart <service>` (15 s timeout), then report the
  resulting active state. The daemon never opens the scheduler SQLite database.
- `features.logs` gates `journalctl` and followed files. File logs are opened
  through the same fd-anchored root helper; unit names and paths are validated,
  child processes run with `LC_ALL=C` and are killed on cancel. Lines are split
  into 16 KiB `LogLine` chunks rather than truncated, so arbitrarily long lines
  arrive intact.

Exec specifics: the command runs in a new process group (Unix). Cancel sends
`SIGTERM` to the group, waits 200 ms, then `SIGKILL`, and reports exit code 130.
Stdout/stderr are streamed as separate `event` frames. A 2 s grace period after
the direct child exits avoids hanging forever on pipes held by grandchildren.

File writes are atomic for non-append writes (temp file in the target directory
then rename), so a reader never sees a half-written file.

`pilotd serve` logs to stderr with local timestamps; stdout is not used for
logging because in stdio mode it carries the protocol. When `audit_log` is set,
every request (including streams when they finish) appends one JSON line with a
UTC timestamp, client key fingerprint (or `ssh/stdio` over SSH), request kind,
short target, outcome code, and duration in milliseconds.

The direct listener is bounded:

- at most 8 concurrent Noise handshakes (queued connections wait at most 2 s,
  then are dropped);
- at most 64 live connections (new accepts are dropped while at the cap);
- rejected authentication sleeps 200 ms before the connection is released.

These are constants in `pilotd`; the 10 s handshake timeout additionally bounds
incomplete handshakes.

---

## 8. TUI information architecture

### 8.1 Elm/TEA structure

- `App { state }` with `update(msg) -> Option<Cmd>`; `Cmd` describes side
  effects and never performs I/O itself.
- `view(state, frame)` is pure and renders every screen with ratatui.
- Network I/O lives in tokio session actors (`tui/session.rs`): one actor for
  control requests, one for streams. The UI thread only receives `Msg`s over
  channels and never blocks.
- `tui/runtime.rs` executes `Cmd`s, owns config writes and session handles, and
  turns network results back into `Msg`s.
- The main loop selects between terminal input (a dedicated reader thread) and
  a 500 ms tick. Crossterm raw mode is restored by a drop guard.
- `PILOT_TUI_TEST=1` renders every screen with ratatui's `TestBackend` and exits
  without touching a real terminal; unit tests render each screen and modal.

### 8.2 Screens

| # | Screen | Contents |
|---|---|---|
| 1 | Connections | Profile list with ssh/direct badge and pin status, details pane, add/edit/delete forms, connect/test, filter, server fingerprint |
| 2 | Dashboard | hostname/OS/kernel/uptime/load/CPU/memory, disk gauges, session and capability list, shortcuts |
| 3 | Shell | scrollback with stdout/stderr colors, input line, history, cancel, clear, scroll |
| 4 | Files | path, sortable/filterable listing, text view, hex view for binary, editor, mkdir/rename/delete, download/upload, hidden toggle |
| 5 | Processes | pid/ppid/user/state/cpu%/rss/command table, filter, sort, TERM/KILL/INT confirmation, details |
| 6 | Services | unit/load/active/sub/description table, filter, start/stop/restart confirmation, details |
| `m`/`0` | Moduled | scheduler running/service/binary/summary, module `next`/`last`/`problem` table, filter, start/stop/restart confirmation, module details/check-output tail, journal logs shortcut |
| 7 | Logs | journal unit or file path, follow toggle, filter, clear, save locally, scroll |
| 8 | Help | full keybinding reference (also available as a `?` overlay) |
| 9 | Settings | paths, identity fingerprint, pinned server keys (TOFU), clear pin, about |

Modals: confirmation, text input, error, TOFU fingerprint + SAS, profile form. The
command palette (`:`) accepts `connect [name]`, `disconnect`, `refresh`,
`screen <1-9|name>`, screen names, `help` and `quit`.

### 8.3 Keybindings

Global:

| Key | Action |
|---|---|
| `1`…`9` | Open screen |
| `Tab` / `Shift-Tab` | Next / previous screen |
| `?` | Help overlay |
| `:` | Command palette |
| `q` | Back, or quit from Connections |
| `Esc` | Back / close modal / leave view or stream |
| `Ctrl-C` | Quit, or cancel a running shell command |
| arrows / `hjkl` | Navigate lists |
| `Enter` | Activate / confirm |
| `PgUp`/`PgDn`/`Home`/`End` | Scroll |

Connections: `Enter`/`c` connect, `t` test, `n` new, `e` edit, `d` delete,
`/` filter, `x` disconnect confirmation.

Shell: `Enter` run, `Ctrl-C` cancel, `Ctrl-L` clear, `↑`/`↓` history,
`PgUp`/`PgDn` scroll, `Home`/`End` top/bottom.

Files (browse): `Enter` open, `v` view, `e` edit, `Ctrl-S` save, `r` refresh,
`R` rename, `d` delete, `n` mkdir, `g` download, `u` upload, `h` hidden,
`s` sort, `/` filter. View: `e` edit, `j`/`k` scroll, `Esc` back. Edit:
`Ctrl-S` save, `Esc` discard, arrows move, `Enter` newline.

Processes: `r` refresh, `s` sort, `/` filter, `Enter` details, `x` SIGTERM,
`X` SIGKILL, `i` SIGINT (all with confirmation).

Services: `r` refresh, `s` start, `S` stop, `R` restart, `d` details, `/` filter.

Moduled: `m`/`0` open, `r` refresh, `s` start, `x` stop, `R` restart,
`l` journal logs for the service, `Enter` module details/check-output tail,
`/` filter.

Logs: `o` pick source, `r` reopen, `f` toggle follow, `/` filter, `c` clear,
`w` save to local file, `Esc` close, `PgUp`/`PgDn` scroll.

Settings: `↑`/`↓` select pin, `x` clear pin.

---

## 9. Testing and CI

- **proto**: envelope JSON shape, framing roundtrip, oversized frame rejection,
  clean/partial EOF, large-frame scanning without quadratic rescans, Noise
  handshake between two static keys (including handshake hash/SAS), wrong pinned
  server key, unauthorized client key, key file permissions, config defaults and
  roundtrips (including `ssh_options`, `scrollback_lines`, moduled config
  validation), remote error typing.
- **server unit tests**: path escape (`..`, absolute outside root), symlink
  escape and symlink-swap rejection, file operations through the fd-anchored
  Linux implementation, recursive mkdir/delete, root deletion refusal,
  `/proc/stat` parsing (including spaces/parentheses in comm), CPU delta math,
  page-size RSS, and long-line splitting.
- **server integration**: spawn real `pilotd --stdio` and drive Ping/SysInfo/Exec
  (stdout, stderr, exit code), ExecCancel of `sleep 30`, FsWrite/FsRead/FsList,
  path-escape rejection, `/proc` listing, a >8 MiB chunked write/read roundtrip,
  a 200 KB log line reassembled from `LogLine` chunks, and an audit log
  containing a request line with mode 0600. Direct tests spawn `pilotd serve
  --listen 127.0.0.1:0 [--once]`, read the bound port from stderr, and verify
  pinned-key exec, unauthorized client rejection, wrong-pin rejection, and a
  24-connection bogus-handshake burst while a valid client is accepted and
  answered. Moduled tests use a fake `moduled --check` script (parsed modules,
  exit code, lock-file running detection), disabled config, a no-service action
  rejection, and a fake `systemctl` on `PATH` for the action path and audit
  line.
- **client**: App update tests for navigation, modals, profile form, palette,
  shell history, TOFU (including SAS), configurable scrollback, and pin
  clearing; render smoke tests for every screen, modal, the palette/help
  overlay, populated screens and a tiny terminal; real-binary tests for
  `--help`, `keygen` (0600 and global `--identity` default), `fingerprint`
  (including global `--identity`), `profiles add/list/pin/remove`, `trust` with
  `--fingerprint` against an in-process Noise server, headless TUI including
  the Moduled screen, `pilot moduled status --json` against an in-process Noise
  server, and a full `pilot run` over Noise (stdout and exit code).
- **CI**: `.github/workflows/pilot.yml` runs in `pilot/`: `cargo fmt --check`,
  `cargo clippy --locked --all-targets -- -D warnings`,
  `cargo test --locked --all-targets`, `cargo build --locked --release`, plus an
  MSRV 1.89 `cargo check --locked --all-targets` job. The existing `moduled`
  workflow is untouched.

All crates use `#![forbid(unsafe_code)]`. No unsafe blocks are needed: signals,
`statvfs` and `sysconf` use safe `nix` wrappers; `openat2`/`*at` operations use
safe `rustix` wrappers; process groups use safe std/tokio APIs.

---

## 10. Security limitations and explicit design choices (v1)

### Fixed in this revision

- **File-root TOCTOU (Linux).** Filesystem operations are now fd-anchored with
  `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)` plus `mkdirat`/`renameat`/
  `unlinkat` on opened parent fds. A symlink swapped in after validation no
  longer escapes the root; tests cover a symlink pointing outside and a late
  swap. Deletion walks directory fds without following symlinks. The
  canonicalization implementation remains only as the non-Linux fallback and is
  documented as such.
- **Audit log.** Optional `audit_log` in `server.json`; one JSON line per
  request with UTC timestamp, client key fingerprint (or `ssh/stdio`), request
  kind, short target, outcome, and duration. Created 0600. Server stderr still
  carries connection events and warnings.
- **First-connection MITM / TOFU.** Noise handshakes expose their hash; both
  sides derive an 18-digit SAS. The TUI modal and `pilot trust <profile>` show
  fingerprint + SAS, and the server logs the same SAS for that handshake.
  `pilot profiles pin` allows manual pinning. Comparing the SAS out of band
  defeats a first-connection MITM; blindly confirming values shown by an unknown
  server still does not, because it only records whatever key was presented.
- **Direct-listener abuse.** At most 8 concurrent handshakes, 64 live
  connections, and a 200 ms backoff after rejected authentication; incomplete
  handshakes are also bounded by the 10 s timeout. The listener is still a
  network service — a firewall or VPN remains the right outer boundary.
- **Approximate process metrics.** CPU% is now a delta between samples (not a
  lifetime average) and RSS uses `sysconf(_SC_PAGE_SIZE)`; still approximate:
  `/proc` ticks are sampled, short-lived processes may show 0%, and CPU% can
  exceed 100 on multi-core hosts.
- **Chunked transfers.** The client library and TUI download/upload loop in
  4 MiB chunks using `offset`/`append` and work for files well above 8 MiB, up to
  a 512 MiB per-operation cap. The text editor remains read-only above the 8 MiB
  single-read cap so a truncated buffer cannot overwrite the file.
- **Long log lines.** Server log lines are split into 16 KiB `LogLine` chunks
  instead of being truncated; the TUI retains each chunk as a log line and
  applies its scrollback limit. `scrollback_lines` in `client.json` controls
  shell/log retention (100–100000, default 5000).
- **SSH options.** Profiles accept `ssh_options: Vec<String>`; each element is
  passed as one `ssh` argv element, so `-o`, `-J`/ProxyJump, `-F` and
  `StrictHostKeyChecking` can be configured without shell injection.

### Kept as explicit design choices

- **Exec is a shell by design.** `features.exec` runs `/bin/sh -c COMMAND` (or
  `cmd /C` on Windows) as the `pilotd` user. That is the permission boundary:
  authorized clients can do anything that user can do, and a root-run daemon
  grants root authority. Feature flags, file roots and audit logs are
  guardrails, not a sandbox; run `pilotd` as an unprivileged managed user when
  you want an OS-enforced boundary.
- **SSH trust stays OpenSSH's job.** `ssh_options` lets the owner select host-key
  policy, jump hosts, config files and agent behavior. `pilot` deliberately does
  not pin a separate server key or layer Noise inside SSH; sshd authenticates
  the server and the SSH channel provides confidentiality/integrity. The server
  identity is whatever OpenSSH verifies (known_hosts, CA, or explicit policy).
- **Two connections per profile.** Control (requests) and stream (exec/logs) are
  separate SSH/TCP sessions. This is intentional: a long-running command or log
  follow can be cancelled without blocking file/process/dashboard requests, and
  the protocol keeps its simple one-sequential-request-per-connection rule. The
  cost is two handshakes per connect; the direct listener caps both.
- **Linux-first.** Linux is the tested platform and the fd-anchored filesystem,
  `/proc`, `journalctl` and `systemctl` paths are exercised there. Other
  platforms compile and return clear `unsupported` errors for unavailable
  capabilities, but are not a supported server target in v1.
- **Config files at rest.** Client/server config, identity keys and audit logs
  are written 0600 (directories 0700) but are not encrypted at rest. The host's
  OS access controls are the boundary; protect the client and server hosts,
  especially `identity.key` and `server.key`.
- **No scheduler database access.** Pilot only invokes the `moduled` binary and
  systemd. It never reads or writes the SQLite schedule database. This keeps
  the scheduler schema private and avoids concurrent-writer hazards. Starting
  and stopping the scheduler runs `systemctl` with the daemon user's
  privileges: a root-run `pilotd` can manage system units, while an
  unprivileged daemon generally cannot. `--user` units are deliberately not
  used in v1 (documented limitation).
- **Transfer and buffer caps.** Server read/write 8 MiB per request; client
  download/upload 512 MiB per operation; TUI scrollback configurable up to
  100,000 lines; each log chunk 16 KiB. These are deliberate memory bounds, not
  protocol limits that imply truncation.

---

## 11. Roadmap

- QR/known-good fingerprint exchange and a guided SAS comparison workflow.
- Optional session recording with clear user consent.
- Resumable chunked transfers and progress reporting in the TUI.
- Service/log backends beyond systemd (OpenRC, launchd, Docker) behind the same
  capability strings.
- Multiple concurrent streams per connection with a stream table, or a
  dedicated control/stream multiplexing protocol version.
- SSH transport that *also* supports an end-to-end Noise layer when the SSH
  endpoint is not trusted (documented opt-in; never automatic).
- Key rotation, `authorized_clients` reload without restart, and per-client
  feature scopes.
- Non-interactive JSON output mode for every command (`pilot --json`).
- Packaging: static musl binaries, man pages, shell completions.
