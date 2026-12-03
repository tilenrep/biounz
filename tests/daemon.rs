use std::fs;
use std::path::Path;
use std::process::{Child, Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};

const TIMEOUT: Duration = Duration::from_secs(20);

struct Daemon(Child);

impl Daemon {
    fn start(root: &Path) -> Result<Self> {
        Self::start_with(root, &[])
    }

    fn start_with(root: &Path, args: &[&str]) -> Result<Self> {
        Ok(Self(
            Command::new(env!("CARGO_BIN_EXE_moduled"))
                .current_dir(root)
                // No rustc, Cargo, or interpreter executable is available on PATH.
                .env("PATH", "")
                .args(args)
                .spawn()?,
        ))
    }

    #[cfg(target_os = "linux")]
    fn start_with_stdout(root: &Path, stdout: fs::File) -> Result<Self> {
        use std::process::Stdio;

        Ok(Self(
            Command::new(env!("CARGO_BIN_EXE_moduled"))
                .current_dir(root)
                .env("PATH", "")
                .stdout(Stdio::from(stdout))
                .spawn()?,
        ))
    }

    #[cfg(unix)]
    fn start_with_path(root: &Path, path: &str) -> Result<Self> {
        Ok(Self(
            Command::new(env!("CARGO_BIN_EXE_moduled"))
                .current_dir(root)
                .env("PATH", path)
                .spawn()?,
        ))
    }

    fn wait_for_file(&mut self, path: &Path) -> Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if fs::read_to_string(path).is_ok_and(|text| !text.trim().is_empty()) {
                return Ok(());
            }
            ensure!(
                self.0.try_wait()?.is_none(),
                "daemon exited while waiting for {path:?}"
            );
            ensure!(Instant::now() < deadline, "timed out waiting for {path:?}");
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_for(&mut self, marker: &Path, expected: &str) -> Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if fs::read_to_string(marker).is_ok_and(|text| text == expected) {
                return Ok(());
            }
            ensure!(
                self.0.try_wait()?.is_none(),
                "daemon exited while waiting for {marker:?}"
            );
            ensure!(
                Instant::now() < deadline,
                "timed out waiting for {marker:?}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    #[cfg(unix)]
    fn stop(self) -> Result<()> {
        self.stop_with(true)
    }

    #[cfg(unix)]
    fn stop_with(mut self, expect_success: bool) -> Result<()> {
        let status = Command::new("kill")
            .args(["-TERM", &self.0.id().to_string()])
            .status()?;
        ensure!(status.success(), "could not send SIGTERM");
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.0.try_wait()? {
                ensure!(
                    status.success() == expect_success,
                    "daemon exited with {status} (expected success: {expect_success})"
                );
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "daemon did not stop after SIGTERM"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    #[cfg(windows)]
    fn stop(self) -> Result<()> {
        self.stop_with(true)
    }

    #[cfg(windows)]
    fn stop_with(mut self, _expect_success: bool) -> Result<()> {
        // Windows has no per-process POSIX SIGTERM. Check persistence after a forced stop.
        self.0.kill()?;
        self.0.wait()?;
        Ok(())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn deploy_source(modules: &Path, name: &str, source: &str) -> Result<()> {
    let stage = modules.join(".staging");
    fs::write(&stage, source)?;
    fs::rename(stage, modules.join(name))?;
    Ok(())
}

fn deploy(modules: &Path, name: &str, output: &str, line: &str) -> Result<()> {
    let source = format!("// schedule: now\nappend_text(\"../{output}\", {line:?} + \"\\n\");\n");
    deploy_source(modules, name, &source)
}

fn deploy_lua(modules: &Path, name: &str, output: &str, line: &str) -> Result<()> {
    let source = format!("-- schedule: now\nappend_text(\"../{output}\", {line:?} .. \"\\n\")\n");
    deploy_source(modules, name, &source)
}

fn rewind_schedule(root: &Path, name: &str, at: i64) -> Result<()> {
    use rusqlite::{Connection, params};

    let db = Connection::open(root.join(".moduled/schedule.sqlite3"))?;
    let changes = db.execute(
        "UPDATE schedules SET next_at = ?1 WHERE name = ?2",
        params![at, name],
    )?;
    ensure!(changes == 1, "no saved schedule for {name:?}");
    Ok(())
}

fn run_check(root: &Path) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_moduled"))
        .current_dir(root)
        .env("PATH", "")
        .arg("--check")
        .output()?)
}

#[cfg(unix)]
fn send_signal(pid: u32, signal: &str) -> Result<()> {
    let status = Command::new("kill")
        .args([signal, &pid.to_string()])
        .status()?;
    ensure!(status.success(), "could not send {signal} to {pid}");
    Ok(())
}

/// Whether a non-zombie process still belongs to the process group.
///
/// `kill -0` succeeds for a zombie, and a killed group can stay visible until the
/// reaper runs, so inspect each process's state instead.
#[cfg(target_os = "linux")]
fn process_group_is_alive(group: u32) -> Result<bool> {
    for entry in fs::read_dir("/proc")? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let stat = match fs::read_to_string(entry.path().join("stat")) {
            Ok(stat) => stat,
            Err(_) => continue, // The process exited between listing and reading.
        };
        // Format: pid (comm) state ppid pgrp ...; comm may contain spaces or parentheses.
        let Some((_, rest)) = stat.rsplit_once(") ") else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let state = fields.next().unwrap_or_default();
        let _ppid = fields.next();
        let pgrp = fields.next().unwrap_or_default();
        if pgrp.parse::<u32>().ok() == Some(group) && !matches!(state, "Z" | "X") {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn process_group_is_alive(group: u32) -> Result<bool> {
    Ok(Command::new("kill")
        .args(["-0", &format!("-{group}")])
        .stderr(std::process::Stdio::null())
        .status()?
        .success())
}

/// Kills a leftover process group if a test fails before the daemon does.
#[cfg(unix)]
struct ProcessGroup(u32);

#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-KILL", &format!("-{}", self.0)])
            .stderr(std::process::Stdio::null())
            .status();
    }
}

#[test]
fn lua_and_rhai_jobs_run_without_an_external_interpreter() -> Result<()> {
    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    fs::write(
        modules.join("job.lua"),
        "-- description\r-- schedule: now\rappend_text('../lua-output', 'lua\\n')\r",
    )?;
    deploy(&modules, "job.rhai", "rhai-output", "rhai")?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&root.path().join("lua-output"), "lua\n")?;
    daemon.wait_for(&root.path().join("rhai-output"), "rhai\n")?;
    daemon.stop()
}

#[test]
fn lua_cron_module_runs_one_catch_up_for_missed_occurrences() -> Result<()> {
    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    deploy_source(
        &modules,
        "cron.lua",
        "-- schedule: 0 0 29 2 *\nappend_text(\"../cron-output\", \"cron\\n\")\n",
    )?;
    let ready = root.path().join("ready");
    deploy(&modules, "ready.rhai", "ready", "started")?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&ready, "started\n")?;
    daemon.stop()?;
    assert!(!root.path().join("cron-output").exists());

    // Leap day 2024 stands for occurrences missed while the daemon was offline.
    rewind_schedule(root.path(), "cron.lua", 1_709_164_800)?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&root.path().join("cron-output"), "cron\n")?;
    daemon.stop()?;
    assert_eq!(
        fs::read_to_string(root.path().join("cron-output"))?,
        "cron\n"
    );
    Ok(())
}

#[test]
fn invalid_and_broken_lua_modules_do_not_block_other_jobs() -> Result<()> {
    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    // Lua needs `--` comments, so this module has no schedule directive.
    deploy_source(
        &modules,
        "header.lua",
        "// schedule: now\nappend_text(\"../header-ran\", \"ran\\n\")\n",
    )?;
    // The header parses, but the chunk does not compile.
    deploy_source(
        &modules,
        "broken.lua",
        "-- schedule: now\nprint(\"unterminated\n",
    )?;
    let ready = root.path().join("ready");
    deploy_lua(&modules, "ready.lua", "ready", "started")?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&ready, "started\n")?;

    // A Lua job after the broken one still runs.
    let after = root.path().join("after");
    deploy_lua(&modules, "zz-after.lua", "after", "still running")?;
    daemon.wait_for(&after, "still running\n")?;
    // A job failed during this run, so the daemon reports that on exit.
    daemon.stop_with(false)?;
    assert!(!root.path().join("header-ran").exists());
    Ok(())
}

#[test]
fn added_and_edited_modules_run_but_an_unchanged_module_stays_consumed() -> Result<()> {
    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    let output = root.path().join("output");
    let ready = root.path().join("ready");
    fs::create_dir(&modules)?;
    deploy(&modules, "ready.rhai", "ready", "started")?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&ready, "started\n")?;

    deploy(&modules, "job.rhai", "output", "first")?;
    daemon.wait_for(&output, "first\n")?;
    deploy(&modules, "job.rhai", "output", "second")?;
    daemon.wait_for(&output, "first\nsecond\n")?;
    daemon.stop()?;

    let done = root.path().join("done");
    deploy(&modules, "zz-sentinel.rhai", "done", "restarted")?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&done, "restarted\n")?;
    daemon.stop()?;
    assert_eq!(fs::read_to_string(output)?, "first\nsecond\n");
    assert_eq!(fs::read_to_string(ready)?, "started\n");
    Ok(())
}

#[cfg(unix)]
#[test]
fn unreadable_module_does_not_block_other_jobs() -> Result<()> {
    use std::io::ErrorKind;
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    deploy(&modules, "blocked.rhai", "blocked", "ran")?;
    deploy_lua(&modules, "blocked.lua", "blocked-lua", "ran")?;
    deploy_lua(&modules, "ready.lua", "ready-lua", "ran")?;
    deploy(&modules, "ready.rhai", "ready", "ran")?;
    let blocked = modules.join("blocked.rhai");
    let blocked_lua = modules.join("blocked.lua");
    for path in [&blocked, &blocked_lua] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o000))?;
    }
    match fs::File::open(&blocked) {
        Ok(_) => return Ok(()), // A privileged test runner can bypass the mode bits.
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {}
        Err(error) => return Err(error.into()),
    }
    if fs::File::open(&blocked_lua).is_ok() {
        return Ok(());
    }

    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&root.path().join("ready"), "ran\n")?;
    daemon.wait_for(&root.path().join("ready-lua"), "ran\n")?;
    assert!(!root.path().join("blocked").exists());
    assert!(!root.path().join("blocked-lua").exists());

    for path in [&blocked, &blocked_lua] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    daemon.wait_for(&root.path().join("blocked"), "ran\n")?;
    daemon.wait_for(&root.path().join("blocked-lua"), "ran\n")?;
    daemon.stop()
}

#[test]
fn restart_corrects_a_saved_cron_occurrence_that_no_longer_matches() -> Result<()> {
    use chrono::{DateTime, Datelike, Timelike, Utc};
    use rusqlite::{Connection, params};

    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    let ready = root.path().join("ready");
    deploy(&modules, "ready.rhai", "ready", "started")?;
    let now = Utc::now().timestamp();
    let stale = DateTime::from_timestamp(now.div_euclid(60) * 60 - 60, 0).unwrap();
    let day = if stale.day() <= 14 { 28 } else { 14 };
    let source = format!(
        "// schedule: {} {} {day} * */1\nappend_text(\"../unexpected\", \"ran\");",
        stale.minute(),
        stale.hour()
    );
    fs::write(modules.join("job.rhai"), source)?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&ready, "started\n")?;
    daemon.stop()?;

    let db = Connection::open(root.path().join(".moduled/schedule.sqlite3"))?;
    assert_eq!(
        db.execute(
            "UPDATE schedules SET next_at = ?1 WHERE name = 'job.rhai'",
            params![stale.timestamp()],
        )?,
        1
    );
    drop(db);
    deploy(&modules, "ready.rhai", "ready", "restarted")?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&ready, "started\nrestarted\n")?;
    daemon.stop()?;

    assert!(!root.path().join("unexpected").exists());
    let db = Connection::open(root.path().join(".moduled/schedule.sqlite3"))?;
    let next: i64 = db.query_row(
        "SELECT next_at FROM schedules WHERE name = 'job.rhai'",
        [],
        |row| row.get(0),
    )?;
    assert!(next > now);
    assert_eq!(DateTime::from_timestamp(next, 0).unwrap().day(), day);
    Ok(())
}

#[test]
fn corrupt_saved_schedules_are_repaired_instead_of_stopping_the_daemon() -> Result<()> {
    use rusqlite::{Connection, params};

    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    // Leap-day schedules do not run while the test is running.
    for name in ["job.rhai", "cron.rhai"] {
        deploy_source(
            &modules,
            name,
            "// schedule: 0 0 29 2 *\nappend_text(\"../unexpected\", \"ran\\n\");\n",
        )?;
    }
    deploy(&modules, "ready.rhai", "ready", "started")?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&root.path().join("ready"), "started\n")?;
    daemon.stop()?;

    let db = Connection::open(root.path().join(".moduled/schedule.sqlite3"))?;
    // A row without a current module, a row whose digest no longer matches, and a
    // row with a timestamp outside chrono's range must all be repaired in place.
    db.execute(
        "INSERT INTO schedules (name, digest, next_at) VALUES ('ghost.rhai', 'gone', 1)",
        [],
    )?;
    db.execute(
        "UPDATE schedules SET digest = 'stale', next_at = 1 WHERE name = 'job.rhai'",
        [],
    )?;
    db.execute(
        "UPDATE schedules SET next_at = ?1 WHERE name = 'cron.rhai'",
        params![-99_999_999_999_999_999_i64],
    )?;
    drop(db);

    deploy(&modules, "ready.rhai", "ready", "restarted")?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&root.path().join("ready"), "started\nrestarted\n")?;
    daemon.stop()?;

    assert!(!root.path().join("unexpected").exists());
    let db = Connection::open(root.path().join(".moduled/schedule.sqlite3"))?;
    let ghost: i64 = db.query_row(
        "SELECT COUNT(*) FROM schedules WHERE name = 'ghost.rhai'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(ghost, 0);
    let digest: String = db.query_row(
        "SELECT digest FROM schedules WHERE name = 'job.rhai'",
        [],
        |row| row.get(0),
    )?;
    assert_ne!(digest, "stale");
    let next: i64 = db.query_row(
        "SELECT next_at FROM schedules WHERE name = 'cron.rhai'",
        [],
        |row| row.get(0),
    )?;
    assert!(chrono::DateTime::from_timestamp(next, 0).is_some());
    Ok(())
}

#[test]
fn invalid_utf8_script_keeps_its_saved_schedule() -> Result<()> {
    use rusqlite::Connection;

    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    deploy(&modules, "job.rhai", "output", "first")?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&root.path().join("output"), "first\n")?;

    // Unreadable content must not be treated as a removed module.
    let job = modules.join("job.rhai");
    let original = fs::read(&job)?;
    fs::write(&job, [0x2f, 0x2f, 0x20, 0xff, 0xfe])?;
    thread::sleep(Duration::from_millis(500));
    let db = Connection::open(root.path().join(".moduled/schedule.sqlite3"))?;
    let saved: i64 = db.query_row(
        "SELECT COUNT(*) FROM schedules WHERE name = 'job.rhai'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(saved, 1);
    drop(db);
    daemon.stop()?;

    // Restoring the same content resumes from the saved state instead of rerunning.
    fs::write(&job, original)?;
    deploy(&modules, "ready.rhai", "ready", "restarted")?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&root.path().join("ready"), "restarted\n")?;
    daemon.stop()?;
    assert_eq!(fs::read_to_string(root.path().join("output"))?, "first\n");
    Ok(())
}

#[cfg(unix)]
#[test]
fn shutdown_terminates_a_job_that_outlives_the_grace_period() -> Result<()> {
    if !Path::new("/bin/sh").exists() {
        return Ok(());
    }
    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    fs::write(
        modules.join("long.rhai"),
        "// schedule: now\nrun_command(\"/bin/sh\", [\"-c\", \"echo $$ > ../child.pid; sleep 60\"]);\n",
    )?;
    let mut daemon = Daemon::start_with(root.path(), &["--shutdown-grace", "0"])?;
    let pidfile = root.path().join("child.pid");
    daemon.wait_for_file(&pidfile)?;
    let pid = fs::read_to_string(&pidfile)?.trim().to_owned();
    daemon.stop()?;

    // The whole process group, including `sleep`, must be gone.
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let alive = Command::new("kill").args(["-0", &pid]).status()?.success();
        if !alive {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "child process {pid} survived shutdown"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_panicking_worker_does_not_wedge_the_scheduler() -> Result<()> {
    if !Path::new("/dev/full").exists() {
        return Ok(());
    }
    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    // Rhai's print uses println!, which panics when stdout cannot be written.
    deploy_source(
        &modules,
        "a-print.rhai",
        "// schedule: now\nprint(\"the worker will panic\");\n",
    )?;
    deploy(&modules, "b-after.rhai", "after-panic", "ran")?;
    let full = fs::OpenOptions::new().write(true).open("/dev/full")?;
    let mut daemon = Daemon::start_with_stdout(root.path(), full)?;
    daemon.wait_for(&root.path().join("after-panic"), "ran\n")?;
    // The panic is recorded as a failed run during this daemon run.
    daemon.stop_with(false)
}

#[test]
fn a_missing_modules_directory_keeps_schedules_and_resumes() -> Result<()> {
    use rusqlite::Connection;

    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    let output = root.path().join("output");
    deploy(&modules, "job.rhai", "output", "ran")?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&output, "ran\n")?;

    let away = root.path().join("modules.away");
    fs::rename(&modules, &away)?;
    thread::sleep(Duration::from_secs(6));
    {
        let db = Connection::open(root.path().join(".moduled/schedule.sqlite3"))?;
        let (saved, last_run): (i64, Option<i64>) = db.query_row(
            "SELECT COUNT(*), MAX(last_run) FROM schedules WHERE name = 'job.rhai'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(saved, 1, "a missing modules directory removed the schedule");
        assert!(last_run.is_some(), "the run history was removed");
    }

    fs::rename(&away, &modules)?;
    let ready = root.path().join("ready");
    deploy(&modules, "ready.rhai", "ready", "resumed")?;
    daemon.wait_for(&ready, "resumed\n")?;
    daemon.stop()?;
    // The unchanged `now` module stays consumed instead of running again.
    assert_eq!(fs::read_to_string(output)?, "ran\n");
    Ok(())
}

#[test]
fn an_out_of_range_now_occurrence_runs_the_module_again() -> Result<()> {
    use rusqlite::{Connection, params};

    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    let output = root.path().join("output");
    deploy(&modules, "job.rhai", "output", "ran")?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&output, "ran\n")?;
    daemon.stop()?;

    let db = Connection::open(root.path().join(".moduled/schedule.sqlite3"))?;
    db.execute(
        "UPDATE schedules SET next_at = ?1 WHERE name = 'job.rhai'",
        params![-99_999_999_999_999_999_i64],
    )?;
    drop(db);

    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&output, "ran\nran\n")?;
    daemon.stop()
}

#[cfg(unix)]
#[test]
fn a_second_shutdown_signal_kills_the_active_process_group() -> Result<()> {
    if !Path::new("/bin/sh").exists() {
        return Ok(());
    }
    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    fs::write(
        modules.join("long.rhai"),
        "// schedule: now\nrun_command(\"/bin/sh\", [\"-c\", \"echo $$ > ../child.pid; sleep 60\"]);\n",
    )?;
    let mut daemon = Daemon::start_with_path(
        root.path(),
        &std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into()),
    )?;
    let pidfile = root.path().join("child.pid");
    daemon.wait_for_file(&pidfile)?;
    let pid: u32 = fs::read_to_string(&pidfile)?.trim().parse()?;
    let _group = ProcessGroup(pid);
    ensure!(
        process_group_is_alive(pid)?,
        "the child process group {pid} did not start"
    );

    send_signal(daemon.0.id(), "-TERM")?;
    thread::sleep(Duration::from_millis(300));
    send_signal(daemon.0.id(), "-TERM")?;

    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = daemon.0.try_wait()? {
            break status;
        }
        ensure!(
            Instant::now() < deadline,
            "daemon did not exit after the second signal"
        );
        thread::sleep(Duration::from_millis(25));
    };
    ensure!(status.code() == Some(130), "daemon exited with {status}");

    let deadline = Instant::now() + TIMEOUT;
    loop {
        if !process_group_is_alive(pid)? {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "a live process from group {pid} survived the second signal"
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn check_mode_lists_schedules_and_reports_invalid_scripts() -> Result<()> {
    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    fs::write(
        modules.join("good.rhai"),
        "// schedule: 0 3 * * SUN\nprint(1);\n",
    )?;
    fs::write(modules.join("bad.rhai"), "print(1);\n")?;

    let output = Command::new(env!("CARGO_BIN_EXE_moduled"))
        .current_dir(root.path())
        .env("PATH", "")
        .arg("--check")
        .output()?;
    ensure!(
        !output.status.success(),
        "--check accepted an invalid script"
    );
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("good.rhai: next "), "{stdout}");
    assert!(stdout.contains("bad.rhai: skipped:"), "{stdout}");

    fs::remove_file(modules.join("bad.rhai"))?;
    let output = Command::new(env!("CARGO_BIN_EXE_moduled"))
        .current_dir(root.path())
        .env("PATH", "")
        .arg("--check")
        .output()?;
    ensure!(output.status.success(), "--check rejected valid scripts");
    assert!(!output.stdout.is_empty());
    Ok(())
}

#[test]
fn check_mode_reports_scripts_that_cannot_compile() -> Result<()> {
    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    fs::write(
        modules.join("good.rhai"),
        "// schedule: 0 3 * * SUN\nprint(1);\n",
    )?;
    fs::write(modules.join("bad.rhai"), "// schedule: now\nlet = ;\n")?;
    fs::write(
        modules.join("bad.lua"),
        "-- schedule: now\nprint(\"unterminated\n",
    )?;

    let output = run_check(root.path())?;
    ensure!(
        !output.status.success(),
        "--check accepted scripts that cannot compile"
    );
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("good.rhai: next "), "{stdout}");
    assert!(
        stdout.contains("bad.rhai: problem: script syntax:"),
        "{stdout}"
    );
    assert!(
        stdout.contains("bad.lua: problem: script syntax:"),
        "{stdout}"
    );
    assert!(stdout.contains("3 modules, 2 with problems"), "{stdout}");
    Ok(())
}

#[test]
fn check_mode_accepts_a_missing_modules_directory() -> Result<()> {
    let root = tempfile::tempdir()?;
    let output = run_check(root.path())?;
    ensure!(
        output.status.success(),
        "--check failed before the daemon created modules/: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout.contains("warning: modules directory modules does not exist"),
        "{stdout}"
    );
    assert!(stdout.contains("0 modules, 0 with problems"), "{stdout}");
    Ok(())
}

#[test]
fn check_mode_reports_a_saved_pending_occurrence_as_due() -> Result<()> {
    let root = tempfile::tempdir()?;
    let modules = root.path().join("modules");
    fs::create_dir(&modules)?;
    deploy(&modules, "job.rhai", "output", "ran")?;
    let mut daemon = Daemon::start(root.path())?;
    daemon.wait_for(&root.path().join("output"), "ran\n")?;
    daemon.stop()?;

    // Leap day 2024 stands for an occurrence that is saved but not yet consumed.
    rewind_schedule(root.path(), "job.rhai", 1_709_164_800)?;
    let output = run_check(root.path())?;
    ensure!(
        output.status.success(),
        "--check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout.contains("job.rhai: next 2024-02-29T00:00:00Z (pending)"),
        "{stdout}"
    );
    assert!(stdout.contains(", last "), "{stdout}");
    Ok(())
}
