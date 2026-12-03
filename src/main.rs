#![forbid(unsafe_code)]

mod module;
mod runner;
mod store;

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use clap::Parser;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};

use crate::module::{Language, Module, Scan};
use crate::runner::JobControl;
use crate::store::{Due, LastRun, RunRecord, Store};

const RESCAN_INTERVAL: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(250);
const KILL_GRACE: Duration = Duration::from_secs(2);

#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Watch standalone Rhai (.rhai) and Lua (.lua) scripts in this directory.
    #[arg(long, default_value = "modules")]
    modules: PathBuf,

    /// Store the SQLite database and lock here (private directory).
    #[arg(long, default_value = ".moduled")]
    state: PathBuf,

    /// Seconds to wait for the active job on shutdown before terminating it.
    #[arg(long, default_value_t = 10)]
    shutdown_grace: u64,

    /// Validate and list the scripts with their schedules, then exit.
    #[arg(long)]
    check: bool,
}

fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(code) => code,
        Err(error) => {
            log(format!("{error:#}"));
            ExitCode::FAILURE
        }
    }
}

fn log(message: impl std::fmt::Display) {
    eprintln!(
        "{} moduled: {message}",
        Utc::now().format("%Y-%m-%dT%H:%M:%SZ")
    );
}

fn run(args: Args) -> Result<ExitCode> {
    if args.check {
        return check(&args);
    }
    fs::create_dir_all(&args.modules)
        .with_context(|| format!("create modules directory {}", args.modules.display()))?;
    let directory = args
        .modules
        .canonicalize()
        .context("resolve modules directory")?;
    let state = open_state_dir(&args.state)?;
    ensure!(
        state != directory,
        "the modules and state directories must differ"
    );
    let _lock = lock_state(&state)?;
    let store = Store::open(&state.join("schedule.sqlite3"), &directory)
        .context("open schedule database")?;
    let signals = Signals::install()?;
    log(format!(
        "watching {} (UTC); state in {}",
        directory.display(),
        state.display()
    ));
    let mut daemon = Daemon::new(
        directory,
        store,
        signals,
        Duration::from_secs(args.shutdown_grace),
    );
    Ok(daemon.run())
}

/// Validates the scripts without taking the state lock, so it can run beside the daemon.
fn check(args: &Args) -> Result<ExitCode> {
    let directory = match args.modules.canonicalize() {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // The daemon creates the default `modules/` on first start.
            println!(
                "warning: modules directory {} does not exist",
                args.modules.display()
            );
            println!("0 modules, 0 with problems");
            return Ok(ExitCode::SUCCESS);
        }
        Err(error) => return Err(error).context("resolve modules directory"),
    };
    let now = Utc::now();
    let scan = module::scan(&directory, now, &Scan::default())?;
    let saved = store::read_schedules(&args.state.join("schedule.sqlite3"))
        .inspect_err(|error| log(format!("run history unavailable: {error:#}")))
        .unwrap_or_default();

    for warning in &scan.warnings {
        println!("warning: {warning}");
    }
    let mut problems = scan.errors.len();
    for (name, module) in &scan.modules {
        if let Err(error) = runner::validate(&directory, name, &module.source) {
            println!("{name}: problem: {error:#}");
            problems += 1;
            continue;
        }
        let next = match saved.get(name).and_then(|saved| saved.next_at) {
            Some(at) if at <= now.timestamp() => format!("{} (pending)", timestamp(at)),
            _ => match module.schedule.next_after(now) {
                Ok(Some(at)) => timestamp(at),
                Ok(None) => "next content change".to_owned(),
                Err(error) => format!("unavailable: {error:#}"),
            },
        };
        let last = saved
            .get(name)
            .and_then(|saved| saved.last_run.as_ref())
            .map(|run| format!(", last {}", describe_run(run)))
            .unwrap_or_default();
        println!("{name}: next {next}{last}");
    }
    for (name, error) in &scan.errors {
        println!("{name}: skipped: {error}");
    }
    println!("{} modules, {problems} with problems", scan.modules.len());
    Ok(if problems == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn describe_run(run: &LastRun) -> String {
    let duration = run
        .duration_ms
        .map(|millis| format!(" in {millis} ms"))
        .unwrap_or_default();
    let error = run
        .error
        .as_deref()
        .map(|error| format!(" ({error})"))
        .unwrap_or_default();
    format!("{} {}{duration}{error}", timestamp(run.at), run.status)
}

fn timestamp(at: i64) -> String {
    DateTime::from_timestamp(at, 0)
        .map(|time| time.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| format!("{at} (out of range)"))
}

struct Signals {
    stopping: AtomicBool,
    count: AtomicUsize,
    active: Mutex<Option<Arc<JobControl>>>,
}

impl Signals {
    fn install() -> Result<Arc<Self>> {
        let signals = Arc::new(Self {
            stopping: AtomicBool::new(false),
            count: AtomicUsize::new(0),
            active: Mutex::new(None),
        });
        let handler = Arc::clone(&signals);
        ctrlc::set_handler(move || {
            if handler.count.fetch_add(1, Ordering::SeqCst) >= 1 {
                log("second shutdown signal; terminating the active job and exiting now");
                handler.kill_active();
                std::process::exit(130);
            }
            handler.stopping.store(true, Ordering::SeqCst);
            log("shutdown requested; finishing the active job");
        })
        .context("install shutdown signal handler")?;
        Ok(signals)
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    fn set_active(&self, control: Option<Arc<JobControl>>) {
        *self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = control;
    }

    fn kill_active(&self) {
        let active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(control) = active.as_ref() {
            // Stopping first also terminates a child that starts while we exit.
            control.stop();
            control.kill();
        }
    }
}

struct JobOutcome {
    name: String,
    started: i64,
    duration: Duration,
    interrupted: bool,
    result: std::result::Result<(), String>,
}

struct ActiveJob {
    name: String,
    started: i64,
    handle: JoinHandle<()>,
    control: Arc<JobControl>,
}

struct Daemon {
    directory: PathBuf,
    store: Store,
    signals: Arc<Signals>,
    grace: Duration,
    current: Scan,
    warnings: Vec<String>,
    last_scan_error: Option<String>,
    active: Option<ActiveJob>,
    outcomes: Receiver<JobOutcome>,
    outcome_sender: Sender<JobOutcome>,
    failures: usize,
}

impl Daemon {
    fn new(directory: PathBuf, store: Store, signals: Arc<Signals>, grace: Duration) -> Self {
        let (outcome_sender, outcomes) = mpsc::channel();
        Self {
            directory,
            store,
            signals,
            grace,
            current: Scan::default(),
            warnings: Vec::new(),
            last_scan_error: None,
            active: None,
            outcomes,
            outcome_sender,
            failures: 0,
        }
    }

    fn run(&mut self) -> ExitCode {
        let (events, wake) = mpsc::sync_channel(1);
        // Keep a sender in this scope: when the watcher cannot be installed, the
        // channel would otherwise disconnect and turn every wait into a busy loop.
        let _watcher = match watch(&self.directory, events.clone()) {
            Ok(watcher) => Some(watcher),
            Err(error) => {
                log(format!(
                    "filesystem watch unavailable, using periodic scans: {error:#}"
                ));
                None
            }
        };
        let mut scan_again = true;
        let mut next_scan = Instant::now();
        while !self.signals.stopping() {
            if scan_again || Instant::now() >= next_scan {
                self.rescan(Utc::now());
                next_scan = Instant::now() + RESCAN_INTERVAL;
            }
            self.collect_outcome();
            if self.active.is_none() && self.last_scan_error.is_none() && !self.signals.stopping() {
                self.dispatch();
            }
            scan_again = wait_for_change(&wake);
        }
        self.shutdown()
    }

    fn rescan(&mut self, now: DateTime<Utc>) {
        let scan = match module::scan(&self.directory, now, &self.current) {
            Ok(scan) => scan,
            Err(error) => {
                self.note_scan_error(format!("{error:#}"));
                return;
            }
        };
        for (name, error) in &scan.errors {
            if self.current.errors.get(name) != Some(error) {
                log(format!("ignoring {name}: {error}"));
            }
        }
        if self.warnings != scan.warnings {
            for warning in &scan.warnings {
                log(warning);
            }
            self.warnings.clone_from(&scan.warnings);
        }
        if let Err(error) = self.store.reconcile(&scan, now) {
            self.note_scan_error(format!("save schedules: {error:#}"));
            return;
        }
        self.current = scan;
        self.last_scan_error = None;
    }

    fn note_scan_error(&mut self, message: String) {
        if self.last_scan_error.as_deref() != Some(message.as_str()) {
            log(format!("scan failed; pausing dispatch: {message}"));
        }
        self.last_scan_error = Some(message);
    }

    fn dispatch(&mut self) {
        let now = Utc::now();
        let due = match self.store.due(now.timestamp(), &self.current) {
            Ok(Some(due)) => due,
            Ok(None) => return,
            Err(error) => {
                self.note_scan_error(format!("read schedules: {error:#}"));
                return;
            }
        };
        let Some(job) = self.current.modules.get(&due.name).cloned() else {
            self.repair(&due.name, "no current module");
            return;
        };
        if job.digest != due.digest {
            self.repair(&due.name, "the module changed before dispatch");
            return;
        }
        let saved = match DateTime::from_timestamp(due.at, 0) {
            Some(saved) => saved,
            None => {
                self.reschedule(&due, &job, now, "the saved occurrence is out of range");
                return;
            }
        };
        match job.schedule.matches_timestamp(due.at) {
            Ok(true) => {}
            Ok(false) => {
                // A saved occurrence may have been calculated by an older cron parser.
                match job.schedule.next_after(saved) {
                    Ok(next) => {
                        self.claim(&due, next);
                    }
                    Err(error) => self.repair(
                        &due.name,
                        &format!("the saved occurrence is unusable: {error:#}"),
                    ),
                }
                return;
            }
            Err(error) => {
                self.reschedule(
                    &due,
                    &job,
                    now,
                    &format!("the saved occurrence is invalid: {error:#}"),
                );
                return;
            }
        }
        let next = match job.schedule.next_after(now) {
            Ok(next) => next,
            Err(error) => {
                self.repair(
                    &due.name,
                    &format!("the schedule has no next occurrence: {error:#}"),
                );
                return;
            }
        };
        if !self.claim(&due, next) {
            return;
        }
        self.spawn(&due.name, &job);
    }

    /// Deletes a damaged row; the next scan adds the module back with a fresh occurrence.
    fn repair(&mut self, name: &str, reason: &str) {
        log(format!("repairing the saved schedule for {name}: {reason}"));
        // The cached module still carries the first occurrence from when it was parsed.
        // Forget it so the next scan recomputes the occurrence from the current time.
        self.current.forget(name);
        if let Err(error) = self.store.delete(name) {
            log(format!(
                "could not repair the saved schedule for {name}: {error:#}"
            ));
        }
    }

    fn reschedule(&mut self, due: &Due, job: &Module, now: DateTime<Utc>, reason: &str) {
        log(format!(
            "repairing the saved schedule for {}: {reason}",
            due.name
        ));
        match job.schedule.next_after(now) {
            Ok(Some(next)) => {
                self.claim(due, Some(next));
            }
            Ok(None) => self.repair(
                &due.name,
                "the saved occurrence is unusable; adding the module again",
            ),
            Err(error) => self.repair(&due.name, &format!("{error:#}")),
        }
    }

    fn claim(&mut self, due: &Due, next: Option<i64>) -> bool {
        match self.store.claim(due, next) {
            Ok(true) => true,
            Ok(false) => {
                log(format!(
                    "the saved schedule for {} changed before dispatch; skipping this run",
                    due.name
                ));
                false
            }
            Err(error) => {
                log(format!(
                    "could not save the dispatch of {}: {error:#}",
                    due.name
                ));
                false
            }
        }
    }

    fn spawn(&mut self, name: &str, job: &Module) {
        let source = job.source.clone();
        let directory = self.directory.clone();
        let control = Arc::new(JobControl::new());
        let worker_control = Arc::clone(&control);
        let sender = self.outcome_sender.clone();
        let worker_name = name.to_owned();
        let started = Utc::now().timestamp();
        // Publish the control before the worker starts so a second signal can reach it.
        self.signals.set_active(Some(Arc::clone(&control)));
        let handle = thread::Builder::new()
            .name("module-worker".into())
            .spawn(move || {
                log(format!("running {worker_name}"));
                let began = Instant::now();
                let result = runner::run(&directory, &worker_name, &source, &worker_control)
                    .map_err(|error| format!("{error:#}"));
                let duration = began.elapsed();
                let _ = sender.send(JobOutcome {
                    name: worker_name,
                    started,
                    duration,
                    interrupted: worker_control.stopped(),
                    result,
                });
            });
        match handle {
            Ok(handle) => {
                self.active = Some(ActiveJob {
                    name: name.to_owned(),
                    started,
                    handle,
                    control,
                });
            }
            Err(error) => {
                self.signals.set_active(None);
                log(format!("could not start the job for {name}: {error}"));
            }
        }
    }

    fn collect_outcome(&mut self) {
        match self.outcomes.try_recv() {
            Ok(outcome) => self.finish(outcome),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => self.collect_finished_worker(),
        }
    }

    fn finish(&mut self, outcome: JobOutcome) {
        self.record(outcome);
        if let Some(job) = self.active.take() {
            self.signals.set_active(None);
            join(job.handle);
        }
    }

    /// Reaps a worker that ended without sending an outcome. The daemon keeps its own
    /// sender alive, so without this check a panic would wedge dispatch forever.
    fn collect_finished_worker(&mut self) {
        let Some(job) = self.active.as_ref() else {
            return;
        };
        if !job.handle.is_finished() {
            return;
        }
        let job = self.active.take().expect("checked above");
        self.signals.set_active(None);
        let panicked = job.handle.join().is_err();
        // The worker sends immediately before it exits; prefer that outcome if present.
        if let Ok(outcome) = self.outcomes.try_recv() {
            self.record(outcome);
            return;
        }
        if panicked {
            log(format!(
                "the job for {} panicked; recording a failed run",
                job.name
            ));
        } else {
            log(format!(
                "the job for {} ended without a result; recording a failed run",
                job.name
            ));
        }
        self.record(JobOutcome {
            name: job.name,
            started: job.started,
            duration: Duration::ZERO,
            interrupted: false,
            result: Err("worker panicked".into()),
        });
    }

    fn shutdown(&mut self) -> ExitCode {
        let Some(job) = self.active.take() else {
            self.signals.set_active(None);
            return self.exit_code();
        };
        log(format!(
            "waiting up to {}s for the active job {}",
            self.grace.as_secs(),
            job.name
        ));
        let outcome = match self.outcomes.recv_timeout(self.grace) {
            Ok(outcome) => Some(outcome),
            Err(_) => {
                log(format!(
                    "job {} is still running; asking its process group to terminate",
                    job.name
                ));
                job.control.stop();
                job.control.terminate();
                match self.outcomes.recv_timeout(KILL_GRACE) {
                    Ok(outcome) => Some(outcome),
                    Err(_) => {
                        log(format!(
                            "job {} did not terminate; killing its process group",
                            job.name
                        ));
                        job.control.kill();
                        self.outcomes.recv_timeout(KILL_GRACE).ok()
                    }
                }
            }
        };
        match outcome {
            Some(outcome) => {
                self.record(outcome);
                join(job.handle);
            }
            None => {
                log(format!(
                    "job {} is still running; exiting without waiting for it",
                    job.name
                ));
                self.record(JobOutcome {
                    name: job.name,
                    started: job.started,
                    duration: Duration::ZERO,
                    interrupted: false,
                    result: Err("did not stop before shutdown".into()),
                });
            }
        }
        self.signals.set_active(None);
        self.exit_code()
    }

    fn record(&mut self, outcome: JobOutcome) {
        let duration = format_duration(outcome.duration);
        let status = match (&outcome.result, outcome.interrupted) {
            (Ok(()), _) => {
                log(format!("completed {} in {duration}", outcome.name));
                "ok"
            }
            (Err(error), true) => {
                log(format!(
                    "interrupted {} after {duration}: {error}",
                    outcome.name
                ));
                "interrupted"
            }
            (Err(error), false) => {
                self.failures += 1;
                log(format!("{} failed after {duration}: {error}", outcome.name));
                "failed"
            }
        };
        let error = outcome.result.as_ref().err().map(String::as_str);
        let run = RunRecord {
            started: outcome.started,
            status,
            duration_ms: outcome.duration.as_millis() as i64,
            error,
        };
        if let Err(error) = self.store.record_run(&outcome.name, &run) {
            log(format!(
                "could not record the run of {}: {error:#}",
                outcome.name
            ));
        }
    }

    fn exit_code(&self) -> ExitCode {
        if self.failures == 0 {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    }
}

fn format_duration(duration: Duration) -> String {
    if duration.as_secs() >= 1 {
        format!("{:.3}s", duration.as_secs_f64())
    } else {
        format!("{} ms", duration.as_millis())
    }
}

fn open_state_dir(path: &Path) -> Result<PathBuf> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder
        .create(path)
        .with_context(|| format!("create state directory {}", path.display()))?;
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspect state directory {}", path.display()))?;
    ensure!(
        metadata.is_dir(),
        "{} must be a real directory",
        path.display()
    );
    #[cfg(unix)]
    ensure!(
        metadata.permissions().mode() & 0o077 == 0,
        "{} must have no group or other permissions (chmod 700)",
        path.display()
    );
    path.canonicalize().context("resolve state directory")
}

fn lock_state(state: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let lock = options
        .open(state.join("daemon.lock"))
        .context("open daemon lock")?;
    lock.try_lock()
        .context("lock state directory (is another daemon running?)")?;
    Ok(lock)
}

fn watch(directory: &Path, sender: SyncSender<()>) -> Result<RecommendedWatcher> {
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
        let event = match event {
            Ok(event) => event,
            Err(error) => {
                log(format!("watch error: {error}"));
                return;
            }
        };
        if event.kind.is_access() {
            return;
        }
        // Only script writes can change the schedule. Ignoring other files (such as a
        // log written by a script inside the watched directory) avoids a full rescan
        // on every run.
        if !event.paths.iter().any(|path| Language::is_script(path)) {
            return;
        }
        let _ = sender.try_send(());
    })?;
    watcher.watch(directory, RecursiveMode::NonRecursive)?;
    Ok(watcher)
}

fn join(job: JoinHandle<()>) {
    if job.join().is_err() {
        log("module worker panicked");
    }
}

/// Waits for a watcher event, turning a disconnected channel into one normal tick.
fn wait_for_change(wake: &Receiver<()>) -> bool {
    match wake.recv_timeout(TICK) {
        Ok(()) => true,
        Err(RecvTimeoutError::Timeout) => false,
        Err(RecvTimeoutError::Disconnected) => {
            thread::sleep(TICK);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disconnected_wake_channel_waits_instead_of_spinning() {
        let (sender, wake) = mpsc::channel();
        drop(sender);
        let started = Instant::now();
        assert!(!wait_for_change(&wake));
        assert!(started.elapsed() >= TICK);
    }
}
