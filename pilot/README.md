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
- Server: Linux is the tested platform. `systemctl` is optional (services show
  “unsupported” without it); `journalctl` is optional (journal logs); `/proc` is
  used for processes. The daemon runs as the managed user; root is optional but
  then it has root's authority.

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
missing.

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
pilot probe prod --yes
```

`--yes` trusts and pins the server key after showing its fingerprint. Without a
pinned key and without `--yes`, `probe`/`run` refuse in non-interactive mode and
prompt on a TTY. The TUI asks with a blocking fingerprint modal instead.

```sh
pilot probe prod          # Welcome + SysInfo, then exit
pilot run prod -- 'uptime && df -h'   # one command, streams output, exits with its code
pilot                     # launch the TUI (select the profile, Enter to connect)
```

To pin manually, copy the base64 public key from the server:

```sh
pilot fingerprint --key ~/.config/pilot/server.key   # prints the public key too
pilot profiles add --name prod --direct-host server.example.com \
  --server-key '<base64 server public key>'
```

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
  --remote-command '~/.local/bin/pilotd --stdio'

pilot probe sshbox
pilot
```

`pilot` invokes:

```sh
ssh -T [-p PORT] [-i KEYFILE] [-o ConnectTimeout=10] user@host '~/.local/bin/pilotd --stdio'
```

Your `~/.ssh/config`, agent, ProxyJump, `Match` blocks and 2FA all apply. Host
key verification is whatever OpenSSH is configured to do. **SSH mode does not
layer Noise inside SSH** — the SSH channel already provides encryption and
server authentication. The TUI shows the transport and encryption source in the
status bar.

## TUI

Launch with no subcommand:

```sh
pilot
```

Screens: **1** Connections · **2** Dashboard · **3** Shell · **4** Files ·
**5** Processes · **6** Services · **7** Logs · **8** Help · **9** Settings.

| Key | Action |
|---|---|
| `1`…`9` | Jump to screen |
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
  local file.
- **Settings**: config paths, identity fingerprint, pinned server keys, clear a
  pin.

Profiles and the last screen/profile are persisted in
`~/.config/pilot/client.json` (0600).

### Configuration paths

Everything defaults under `$PILOT_CONFIG_DIR`, else `$XDG_CONFIG_HOME/pilot`,
else `~/.config/pilot`:

```
client.json   saved profiles, last screen/profile
identity.key  client X25519 identity (0600)
server.json   server listen address, allowlist, file roots, features
server.key    server X25519 identity (0600)
```

Both `pilot` and `pilotd` accept `--config PATH`; key paths can be overridden
with `pilot --identity PATH` and `pilotd keygen --out PATH`.

## Security notes

- **Exec is a shell by design.** An authorized client can do anything the
  `pilotd` user can do. Feature flags and file roots are guardrails, not a
  sandbox.
- **Direct transport** authenticates the server via the pinned key and the
  client via the server's allowlist. Noise XX gives mutual authentication,
  integrity and forward secrecy. A wrong pinned key aborts before the client
  reveals its static key. An unauthorized client key is rejected by the server.
- **TOFU** protects later connections, not the first one. Compare fingerprints
  out of band, or pin manually, if you need to defeat a first-connection MITM.
- **SSH transport** relies on OpenSSH for server authentication and encryption.
  Keep host key checking strict in your SSH config.
- File operations reject `..`, absolute paths outside the roots, and symlinks
  that resolve outside the roots. There is still a check/use race if a local
  attacker can modify paths inside a root; see `DESIGN.md` limitations.
- Config and key files are written 0600 (parent directory 0700). Do not commit
  `server.key` or `identity.key`; tests generate keys in temporary directories.
- No audit log in v0.1. Server stderr logs connection events and warnings.
- Handshake timeout 10 s; max frame/line 16 MiB; max file read 8 MiB per
  request; client transfers capped at 512 MiB.

## Tests and CI

```sh
cd pilot
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
cargo build --locked --release
```

The test suite includes protocol framing and Noise tests, server stdio and direct
transport integration tests (real `pilotd` process, Exec/ExecCancel/files/path
escapes), TUI state and render smoke tests with `TestBackend`, and real-binary
smoke tests (`keygen`, `fingerprint`, `profiles`, `pilot run` over Noise).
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
- **SSH works but the TUI cannot connect** — run the exact `ssh` command from
  the Connections details pane manually; check that `pilotd --stdio` is on the
  remote `PATH` and that the remote command is quoted correctly.
- **No journal/service data** — install/enable `journalctl`/`systemctl`, or run
  the daemon with enough privileges to read them.
