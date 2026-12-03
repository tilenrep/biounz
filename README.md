# moduled

`moduled` watches a directory for plain-text [Rhai](https://rhai.rs/) and [Lua 5.4](https://www.lua.org/manual/5.4/) scripts and runs them on a schedule. Both interpreters and SQLite are embedded in the daemon. **A deployed host does not need Rust, Cargo, SQLite, or a separate interpreter.** There is no dependency on system crontab.

Use a `moduled` executable built for your OS and CPU: Linux, macOS, or Windows. The same scripts work on each as long as they use portable operations or check the platform before calling OS-specific tools. It is not one universal binary; the executable still needs a compatible OS version and system ABI (such as glibc for a standard Linux GNU build). The [checks workflow](.github/workflows/ci.yml) runs tests, formatting, clippy, and the minimum supported Rust version on every push and pull request. The optional [Native builds workflow](.github/workflows/build.yml) packages builds on those three platforms when run manually.

## Quick start

To build from source, install Rust 1.89 or later and a native C compiler/linker (used to build bundled Lua and SQLite):

```sh
cargo build --locked --release
```

Run the built `target/release/moduled` (or `target\release\moduled.exe` on Windows). With a prebuilt copy, run `./moduled` or `.\moduled.exe` instead. The daemon creates `modules/` if needed, then watches it. From another terminal, copy a script into it:

```sh
cp examples/hello.rhai modules/.hello.tmp
mv modules/.hello.tmp modules/hello.rhai
```

In PowerShell:

```powershell
Copy-Item examples/hello.rhai modules/.hello.tmp
Move-Item modules/.hello.tmp modules/hello.rhai
```

The daemon prints a greeting with the host OS and architecture. Use `--modules PATH` and `--state PATH` to override `modules/` and `.moduled/`, which are relative to the daemon's working directory by default. Stop with Ctrl-C, or SIGTERM on Unix. The daemon stops dispatching new jobs and waits up to `--shutdown-grace` seconds (10 by default) for the active job. If the job is still running after that, the daemon terminates its process group (its process tree on Windows) and then kills it, so shutdown always finishes. A second Ctrl-C or SIGTERM terminates the active job's process group and exits immediately. It stays in the foreground; use a service supervisor appropriate to the host for unattended operation.

## Write a script

A module is a UTF-8 `.rhai` or `.lua` file, up to 1 MiB, with one schedule directive in the opening comments (`//` or `///` for Rhai, `--` or `---` for Lua). Lua long comments such as `--[[ ... ]]` may come before the directive, but their contents are never searched. There is no `main` function or build step: top-level statements run directly. Modules are standalone and cannot import other scripts. Old `.rs` modules are ignored.

```rhai
// schedule: 30 3 * * SUN

print("Running on " + host_os() + "/" + host_arch());
append_text("runs.log", "weekly job ran\n");
```

The [Lua example](examples/hello.lua) uses the same helpers:

```lua
-- schedule: now
print("Running Lua on " .. host_os() .. "/" .. host_arch())
```

- **`schedule: now`** — runs when first seen and again when the file contents change. Touching the file or restarting the daemon does not rerun an unchanged script. If the daemon observes removal or invalid schedule metadata, a subsequent valid file is treated as newly added.
- **`schedule: <minute> <hour> <day-of-month> <month> <day-of-week>`** — five-field cron syntax in **UTC**. Fields accept numbers, `*`, lists (`1,15`), ranges (`MON-FRI`, `1-5`), and steps (`*/2`). Month and weekday names are case-insensitive. Extended syntax such as `?`, `L`, `W`, `#`, or a leading `+` is rejected rather than silently reinterpreted. Standard expressions follow Cronie's day rule: if either day field starts with `*` (including steps such as `*/2`), both day fields must match. Otherwise, either day field can match. A new or edited cron module starts at the next match. Missed occurrences while the daemon is offline or busy are combined into one catch-up run. The keyword `now` is case-insensitive too.

The daemon ignores dot-prefixed files, symlinks, and subdirectories. Save changes to a temporary file and rename it into place to avoid partial reads. Removing a module cancels future runs, not a run already dispatched. The watcher also rescans periodically in case it misses events; only `.rhai` and `.lua` writes trigger a rescan, and unchanged scripts are skipped by size, modification time, and (on Unix) change time and inode, so a log file written by a script does not cause a full re-read.

If a script cannot be read — an I/O error, invalid UTF-8, or more than 1 MiB — the daemon skips that script and keeps its last known schedule, because it cannot prove the script was removed. If the watched directory itself cannot be read, the daemon pauses dispatch and keeps every saved schedule and run history until it returns. Other scripts, and other directory entries that cannot be examined, do not stop the scan. Once the file is readable again, an unchanged script resumes from its saved state. Invalid schedule metadata is different: the module is not scheduled, so a later valid file is treated as newly added.

### Host functions

| Function | Behavior |
| --- | --- |
| `print(value)` | Print to the daemon's stdout. |
| `host_os()`, `host_arch()` | Return Rust platform identifiers, e.g. `linux`, `macos`, `windows`, `x86_64`, `aarch64`. |
| `path_exists(path)` | Return whether a path exists; surface I/O errors as script errors. |
| `read_text(path)` | Read a UTF-8 file of at most 8 MiB. |
| `append_text(path, text)` | Append UTF-8 text, creating the file if needed. |
| `run_command(program, args)` | Run a host executable with a list of strings and wait for its numeric exit code. Use `["arg"]` in Rhai or `{"arg"}` in Lua. Use an absolute executable path or a bare name on `PATH`. The daemon does not insert a shell. |

Relative file paths and the working directory of child commands use the watched directory. Child commands inherit the daemon's environment, stdout, and stderr, but aren't given interactive stdin. A missing executable or a process terminated without an exit code raises a script error. A nonzero exit code is returned to the script for it to handle.

## Execution and trust

Scripts run in the daemon process on a worker thread, one at a time. The watcher stays active. Each interpreter stops runaway scripts: Rhai after 1,000,000 operations and Lua after 1,000,000 VM instructions. The Lua state is also limited to 32 MiB of allocations. These limits bound memory use and script steps, not elapsed time: allocation failures stop a script that asks for too much memory, but a CPU-bound C library call (such as a slow Lua pattern match or `table.concat`) is not interrupted, and a child process runs to completion. Lua exposes the base, string, table, math, and UTF-8 libraries, except for `load`, `loadfile`, `dofile`, `pcall`, and `xpcall`; protected calls are disabled so scripts cannot catch and ignore the instruction limit.

**Scripts are trusted code, not sandboxed plugins.** The file and command functions operate with the daemon account's permissions. Keep both the module directory and the state directory under your control, and run as a dedicated unprivileged account by default. On Unix the state directory must have no group or other permissions (`chmod 700`); on Windows choose a private directory with appropriate ACLs.

The daemon locks the state directory to prevent competing instances from using the same DB. Each DB is tied to the absolute path of its watched directory. A dispatch is recorded in `schedule.sqlite3` **before** evaluation. Failed or interrupted jobs are not replayed automatically; a cron job waits for its next scheduled occurrence. A crash after recording the dispatch can therefore lose that run.

The lock is per state directory, not per watched directory. Run one daemon per watched directory: a second daemon with a different state directory sees the same scripts and runs each of them again, so use separate module directories (or the same state directory, which the lock rejects) instead.

## OS update example

[`examples/os-update.rhai`](examples/os-update.rhai) is not enabled by default. It checks the platform and skips non-Linux hosts. On Linux it reads `os-release` and checks the expected executable for exact Debian, Ubuntu, Fedora, Arch, and CachyOS IDs. It does not guess from `ID_LIKE` and rejects OSTree systems.

The example only prints the proposed commands unless you set `apply_updates` to `true`. To preview it now, change the schedule to `now` in a staging copy and then place it in `modules/`. Actual upgrades require appropriate privileges and a maintenance window. The example does not elevate privileges, handle reboots, or replace distro-specific update tooling.

## Status and validation

Use `moduled --check` (optionally with `--modules PATH` and `--state PATH`) to validate the scripts and list each module's next run without starting the daemon. It does not take the state lock, so it can run beside a running daemon and will show the last run recorded in the database. It exits non-zero when any script has a problem.

Run history is stored in `schedule.sqlite3` with the start time, status (`ok`, `failed`, or `interrupted`), duration, and the last error. The daemon logs every run with a UTC timestamp and duration. If a job fails during a daemon run, the daemon exits non-zero when it is stopped. On Unix, a second SIGTERM or SIGINT exits immediately with status 130.

## Checks

To enable manual builds on GitHub, set the repository variable `NATIVE_BUILD_OWNERS` under **Settings → Secrets and variables → Actions → Variables**. Enter the GitHub usernames of the code owners who should be allowed to build, separated by commas with no spaces or `@` prefixes (for example, `alice,bob`). If the variable is unset, the build job is skipped.

Listed owners with repository write access can click **Actions → Native builds → Run workflow**. GitHub shows the button to other users with write access too, but the build job checks both who started the run and who requested a rerun. This check applies to the workflow as written; it doesn't prevent users who can edit the workflow from removing it.

Run the checks locally at any time:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
```

The checks workflow runs these on every push and pull request, plus a job that builds with the minimum supported Rust version (1.89).
