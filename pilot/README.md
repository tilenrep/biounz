# pilot

Encrypted client/server server-management with an extensive terminal UI.

`pilot` is a TUI you run on **your** machine. It connects to servers you manage
and administers them over two transports:

- **SSH** — reuse your existing OpenSSH config, agent, keys and 2FA. The client
  runs `ssh host pilotd --stdio` and speaks the protocol over the SSH channel.
- **Direct end-to-end encrypted TCP** — `pilotd serve` listens on a port and
  every connection is a Noise XX handshake with static X25519 keys. The server
  authorizes client public keys from its config; the client pins the server key
  (TOFU on first connect, hard error on mismatch).

No plaintext fallback. One protocol, two transports. See
[`DESIGN.md`](DESIGN.md) for the threat model, protocol specification, TUI
information architecture, and known limitations.

---

## Requirements

- Rust 1.89+ to build (the `pilot/` workspace has its own `Cargo.lock`).
- Client: a real terminal; OpenSSH client for the SSH transport.
- Server: Linux is the tested platform (kernel 5.6+ for the `openat2` file
  confinement). `systemctl` is optional (services show “unsupported” without
  it); `journalctl` is optional (journal logs); `/proc` is used for processes.
  The daemon runs as the managed user; root is optional but then it has root's
  authority.

## Build

```sh
cd pilot
cargo build --release
# target/release/pilot   (client + TUI)
# target/release/pilotd  (server daemon)
```

Install by copying the binaries wherever you prefer. There is no daemon unit in
v0.1: start `pilotd serve` under your init system or a terminal multiplexer if
you want it to stay up.

## Quick start — direct (E2E Noise)

### 1. Server keys and configuration

On the server:

```sh
pilotd keygen
# wrote /home/me/.config/pilot/server.key (fingerprint A1B2:C3D4:...)
```

On the client, generate an identity and print its public key:

```sh
pilot keygen
pilot fingerprint
# A1B2:... (fingerprint)
# public key: <base64 X25519 public key>
```

Put that public key in `~/.config/pilot/server.json` on the server:

```json
{
  "listen": "0.0.0.0:7777",
  "authorized_clients": [
    { "public_key": "PASTE_CLIENT_PUBLIC_KEY_HERE", "label": "laptop" }
  ],
  "file_roots": ["/"],
  "audit_log": "/var/log/pilot/audit.jsonl",
  "features": {
    "exec": true,
    "files": true,
    "processes": true,
    "services": true,
    "logs": true
  }
}
```

`file_roots` confines every file operation. `"/"` is the convenient default for
an administrator; narrow it (for example `["/srv", "/var/log"]`) when you can.
The daemon creates a default config and `server.key` on first run if they are
missing. `audit_log` is optional: when set, one JSON line is appended per request
(UTC timestamp, client fingerprint, kind, target, outcome, duration) and the
file is created 0600.

### 2. Start the server

```sh
pilotd serve --listen 0.0.0.0:7777
# 2025-01-01 12:00:00 pilotd 0.1.0 listening on 0.0.0.0:7777 (direct/Noise XX, server key ...)
```

`--listen` is optional; without it the address from `server.json` is used.
`--once` accepts one connection and exits (useful for tests). Ensure the port is
reachable through your firewall.

### 3. Client profile

```sh
pilot profiles add --name prod --direct-host server.example.com --direct-port 7777
pilot trust prod --yes
```

`pilot trust` connects, prints the server **fingerprint** and the Noise
**SAS** (short authentication string, six groups of three digits), and pins the
key after confirmation. Compare both values with the server log out of band when
you need to rule out a first-connection MITM. For scripts, use
`--fingerprint <hex>` to pin only when the hex fingerprint matches, or pin the
base64 key manually:

```sh
pilot fingerprint --key ~/.config/pilot/server.key   # prints the public key too
pilot profiles pin prod '<base64 server public key>'
```

Without a pinned key, `probe`/`run` refuse in non-interactive mode and prompt on
a TTY; `--yes` trusts the key. The TUI shows a blocking fingerprint + SAS modal
instead.

```sh
pilot probe prod          # Welcome + SysInfo, then exit
pilot run prod -- 'uptime && df -h'   # one command, streams output, exits with its code
pilot                     # launch the TUI (select the profile, Enter to connect)
```

`pilot fingerprint` and `pilot keygen` use the global `--identity PATH` as their
default key path; `--key`/`--out` still override it.

## Quick start — SSH

The SSH transport requires `sshd` on the server and the OpenSSH client on the
client. Put `pilotd` on the server, for example:

```sh
install -m 755 target/release/pilotd ~/.local/bin/pilotd
```

The server still needs a config with file roots and feature flags (the daemon
creates a default one on first run):

```sh
~/.local/bin/pilotd --help
```

Then, on the client:

```sh
pilot profiles add --name sshbox \
  --ssh-host server.example.com \
  --ssh-user admin \
  --remote-command '~/.local/bin/pilotd --stdio' \
  --ssh-option -o --ssh-option StrictHostKeyChecking=yes

pilot probe sshbox
pilot
```

`pilot` invokes:

```sh
ssh -T [-p PORT] [-i KEYFILE] [-o ConnectTimeout=10] user@host '~/.local/bin/pilotd --stdio'
```

Your `~/.ssh/config`, agent, ProxyJump, `Match` blocks and 2FA all apply. Each
`--ssh-option` value is passed to `ssh` as one argv element (repeat it for
arguments that take a value), so patterns like `-J jump`, `-F config`, or
`-o StrictHostKeyChecking=yes` are supported without shell quotes. Host key
verification is whatever OpenSSH is configured to do. **SSH mode does not layer
Noise inside SSH** — the SSH channel already provides encryption and server
authentication. The TUI shows the transport and encryption source in the status
bar.

## Managing moduled

`pilot` can inspect and manage the [`moduled`](../README.md) scheduler daemon
running on a target server. It stays deliberately decoupled: `pilotd` invokes
the configured `moduled` binary and, optionally, systemd. It never reads or
writes the scheduler's SQLite database.

Enable it in `server.json` on the target server (all fields except `enabled` are
optional):

```json
{
  "moduled": {
    "enabled": true,
    "binary": "moduled",
    "modules": "/home/me/modules",
    "state": "/home/me/.moduled",
    "service": "moduled.service"
  }
}
```

- `binary` is an absolute path or a bare name on `PATH`.
- `modules` and `state` must be absolute when set; they are passed as
  `--modules` and `--state` to `moduled --check`.
- `service` is the systemd unit used for `start`/`stop`/`restart` and journal
  logs. Without it, lifecycle actions return a clear `unsupported` error;
  running state falls back to `<state>/daemon.lock` (best effort).
- The server advertises the `moduled` capability in `Welcome` only when
  `enabled` is true. Disabled or absent config returns `unsupported`.

CLI examples:

```sh
pilot moduled status prod
pilot moduled status prod --json
pilot moduled start prod
pilot moduled stop prod
pilot moduled restart prod
```

`status` runs `moduled --check` (10 s timeout, 1 MiB output cap), parses module
`next`/`last`/`skipped`/`problem` lines and the trailing
`N modules, M with problems` summary, and reports the exit code. Running state
uses `systemctl is-active <service>` when a service is configured; otherwise it
reports whether the state lock file exists.

TUI: press `m` or `0` for the **Moduled** screen.

| Key | Action |
|---|---|
| `r` | Refresh status |
| `s` | Start (confirmation) |
| `x` | Stop (confirmation) |
| `R` | Restart (confirmation) |
| `l` | Open Logs prefilled with the journal unit |
| `Enter` | Module details / check-output tail |
| `/` | Filter modules |
| `q` / `Esc` | Back |

Lifecycle actions run `systemctl` as the `pilotd` user. A root-run daemon can
manage system units; an unprivileged daemon generally cannot (use a user unit or
grant suitable privileges explicitly). `pilot` does not use `systemctl --user`.

## TUI

Launch with no subcommand:

```sh
pilot
```

Screens: **1** Connections · **2** Dashboard · **3** Shell · **4** Files ·
**5** Processes · **6** Services · **m/0** Moduled · **7** Logs · **8** Help ·
**9** Settings.

| Key | Action |
|---|---|
| `1`…`9` | Jump to screen |
| `m` / `0` | Moduled scheduler screen |
| `Tab` / `Shift-Tab` | Next / previous screen |
| `?` | Help overlay with every binding |
| `:` | Command palette (`:files`, `:connect prod`, `:screen 7`, …) |
| `q` | Back, or quit from Connections |
| `Esc` | Back / close modal / leave file view or log stream |
| `Ctrl-C` | Quit, or cancel a running shell command |
| arrows / `hjkl` | Navigate |
| `Enter` | Activate / confirm |

Highlights:

- **Connections**: `n` new profile form, `e` edit, `d` delete, `t` test,
  `c`/`Enter` connect, `/` filter. Direct profiles show the pinned fingerprint.
- **Dashboard**: system info and disk usage; `r` refresh, `x` disconnect.
- **Shell**: `/bin/sh -c` on the server (or `cmd /C` on Windows), live
  stdout/stderr, `Ctrl-C` kills the process group, `Ctrl-L` clears, `↑`/`↓`
  history.
- **Files**: browse, view text or binary hex, edit and `Ctrl-S` save, `n` mkdir,
  `R` rename, `d` delete, `g` download, `u` upload, `h` hidden, `s` sort,
  `/` filter.
- **Processes**: sortable table, filter, `x` SIGTERM, `X` SIGKILL, `i` SIGINT,
  all with confirmation.
- **Services**: start/stop/restart with confirmation and details.
- **Logs**: journal unit or file path, follow toggle, filter, clear, save to a
  local file. Long lines are delivered in 16 KiB chunks rather than truncated.
- **Settings**: config paths, identity fingerprint, pinned server keys, clear a
  pin.

Profiles, the last screen/profile and `scrollback_lines` are persisted in
`~/.config/pilot/client.json` (0600). Downloads/uploads are chunked in 4 MiB
pieces (512 MiB per operation); files above the 8 MiB single-read cap are
view-only in the editor.

### Configuration paths

Everything defaults under `$PILOT_CONFIG_DIR`, else `$XDG_CONFIG_HOME/pilot`,
else `~/.config/pilot`:

```
client.json   saved profiles, last screen/profile
identity.key  client X25519 identity (0600)
server.json   server listen address, allowlist, file roots, features, moduled
server.key    server X25519 identity (0600)
```

Both `pilot` and `pilotd` accept `--config PATH`; key paths can be overridden
with `pilot --identity PATH` and `pilotd keygen --out PATH`. Client profiles may
also set `"ssh_options": ["-o", "StrictHostKeyChecking=yes"]` and
`"scrollback_lines": 5000`.

## Security notes

- **Exec is a shell by design.** An authorized client can do anything the
  `pilotd` user can do. Feature flags and file roots are guardrails, not a
  sandbox.
- **Direct transport** authenticates the server via the pinned key and the
  client via the server's allowlist. Noise XX gives mutual authentication,
  integrity and forward secrecy. A wrong pinned key aborts before the client
  reveals its static key. An unauthorized client key is rejected by the server.
- **TOFU/SAS** protects later connections; the SAS lets you verify a first
  connection out of band. Blindly confirming the values shown by an unknown
  server only records the presented key, so compare the SAS with the server log
  (or pin manually) when it matters.
- **SSH transport** relies on OpenSSH for server authentication and encryption.
  Use `ssh_options` to enforce your host-key policy, jump hosts and config file.
- On Linux, file operations are fd-anchored with
  `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)` and `*at` operations on
  opened parent fds, so a symlink swapped in after validation cannot escape a
  root. The non-Linux fallback uses canonicalization and keeps the legacy
  check/use caveat; see `DESIGN.md` limitations.
- The optional `audit_log` records one JSON line per request (0600), including
  the client key fingerprint on direct connections. Server stderr logs
  connection events and warnings.
- Direct listeners bound concurrent handshakes (8), live connections (64), and
  add a 200 ms backoff after rejected authentication. Incomplete handshakes are
  also cut off by the 10 s timeout. A firewall/VPN is still the outer boundary.
- Config and key files are written 0600 (parent directory 0700) but are not
  encrypted at rest; host OS controls are the boundary. Do not commit
  `server.key` or `identity.key`; tests generate keys in temporary directories.
- Handshake timeout 10 s; max frame/line 16 MiB; max file read 8 MiB per
  request; chunked transfers capped at 512 MiB; scrollback configurable up to
  100,000 lines.

## Tests and CI

```sh
cd pilot
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo build --locked --release
```

The test suite includes protocol framing and Noise/SAS tests, server stdio and
direct transport integration tests (real `pilotd` process, Exec/ExecCancel/files/
path escapes, audit lines, a >8 MiB chunked roundtrip, long log lines and a
bogus-handshake burst), TUI state and render smoke tests with `TestBackend`, and
real-binary smoke tests (`keygen`, `fingerprint`, `profiles`, `trust`, and
`pilot run` over Noise).
`PILOT_TUI_TEST=1 pilot` renders every screen headlessly and exits. CI lives in
`.github/workflows/pilot.yml` and also checks MSRV 1.89.

## Troubleshooting

- **`unsupported: systemctl is not installed`** — the server is not running
  systemd, or `systemctl` is not in `PATH`. Other screens still work.
- **`forbidden: path … is outside the configured file roots`** — add the root to
  `server.json` and restart `pilotd`.
- **`busy`** — a stream is active on that connection. The TUI uses separate
  control and stream sessions; CLI callers should wait for `End`.
- **`server key mismatch`** — the server key changed (reinstall/rotation) or
  someone is intercepting. Remove the pin in Settings (`x`) or edit
  `client.json` only after verifying the new fingerprint out of band.
- **`the server rejected the direct connection`** — the Noise handshake
  succeeded but the server refused the client. Add this client's public key to
  `authorized_clients` in `server.json`, restart `pilotd`, and check that the
  pinned server key is current. The underlying reset/EOF is preserved in the
  error chain.
- **SSH works but the TUI cannot connect** — run the exact `ssh` command from
  the Connections details pane manually, including any `ssh_options`; check that
  `pilotd --stdio` is on the remote `PATH` and quoting is correct.
- **No journal/service data** — install/enable `journalctl`/`systemctl`, or run
  the daemon with enough privileges to read them.
