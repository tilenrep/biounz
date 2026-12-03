use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use mlua::chunk::ChunkMode;
use mlua::{HookTriggers, Lua, LuaOptions, StdLib, Value, VmState};
#[cfg(test)]
use rhai::Position;
use rhai::{Array, Dynamic, Engine, EvalAltResult, ImmutableString, NativeCallContext};

use crate::module::Language;

type ScriptResult<T> = Result<T, Box<EvalAltResult>>;
const MAX_OPERATIONS: u64 = 1_000_000;
// Bounds allocations made by the script and by C-implemented library calls.
const LUA_MEMORY_LIMIT: usize = 32 * 1024 * 1024;
// Bounds host file reads so `read_text("/dev/zero")` cannot exhaust memory.
const MAX_READ_BYTES: u64 = 8 * 1024 * 1024;
// Globals that could load more code or hide a VM error from the instruction hook.
const REMOVED_LUA_GLOBALS: [&str; 5] = ["load", "loadfile", "dofile", "pcall", "xpcall"];

/// Coordinates shutdown with the job that is currently running.
///
/// The scheduling thread stops a job after a grace period and can signal its
/// process group (or process tree on Windows) without waiting forever.
pub struct JobControl {
    stopped: AtomicBool,
    child: Mutex<Option<u32>>,
}

impl Default for JobControl {
    fn default() -> Self {
        Self::new()
    }
}

impl JobControl {
    pub fn new() -> Self {
        Self {
            stopped: AtomicBool::new(false),
            child: Mutex::new(None),
        }
    }

    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    fn child(&self) -> std::sync::MutexGuard<'_, Option<u32>> {
        self.child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Registers the child process. Returns false when shutdown already started.
    fn attach(&self, pid: u32) -> bool {
        let mut child = self.child();
        if self.stopped() {
            return false;
        }
        *child = Some(pid);
        true
    }

    fn detach(&self, pid: u32) {
        let mut child = self.child();
        if *child == Some(pid) {
            *child = None;
        }
    }

    /// Asks the running child's process group to terminate.
    pub fn terminate(&self) {
        if let Some(pid) = *self.child() {
            signal(pid, false);
        }
    }

    /// Kills the running child's process group.
    pub fn kill(&self) {
        if let Some(pid) = *self.child() {
            signal(pid, true);
        }
    }
}

#[cfg(unix)]
fn signal(pid: u32, force: bool) {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;

    let signal = if force {
        Signal::SIGKILL
    } else {
        Signal::SIGTERM
    };
    let _ = killpg(Pid::from_raw(pid as i32), signal);
}

#[cfg(windows)]
fn signal(pid: u32, force: bool) {
    // Windows has no POSIX process groups; taskkill ends the whole process tree.
    let mut command = Command::new("taskkill");
    command.args(["/PID", &pid.to_string(), "/T"]);
    if force {
        command.arg("/F");
    }
    let _ = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(not(any(unix, windows)))]
fn signal(_pid: u32, _force: bool) {}

pub fn run(directory: &Path, name: &str, source: &str, control: &Arc<JobControl>) -> Result<()> {
    let source = source.trim_start_matches('\u{feff}');
    match Language::from_path(Path::new(name)).context("unsupported script extension")? {
        Language::Rhai => run_rhai(directory, name, source, control),
        Language::Lua => run_lua(directory, name, source, control),
    }
}

/// Compiles a module without running it, so `--check` reports what the daemon would reject.
pub fn validate(directory: &Path, name: &str, source: &str) -> Result<()> {
    let source = source.trim_start_matches('\u{feff}');
    let control = Arc::new(JobControl::new());
    match Language::from_path(Path::new(name)).context("unsupported script extension")? {
        Language::Rhai => engine(directory, MAX_OPERATIONS, &control)
            .compile(source)
            .map(|_| ())
            .map_err(|err| anyhow::anyhow!("script syntax: {err}")),
        Language::Lua => build_lua(directory, &control)
            .map_err(lua_error)?
            .load(source)
            .set_name(name)
            .set_mode(ChunkMode::Text)
            .into_function()
            .map(|_| ())
            .map_err(|err| anyhow::anyhow!("script syntax: {err}")),
    }
}

fn run_rhai(directory: &Path, name: &str, source: &str, control: &Arc<JobControl>) -> Result<()> {
    let engine = engine(directory, MAX_OPERATIONS, control);
    let mut script = engine
        .compile(source)
        .map_err(|err| anyhow::anyhow!("script syntax: {err}"))?;
    script.set_source(name);
    engine
        .run_ast(&script)
        .map_err(|err| anyhow::anyhow!("script error: {err}"))
}

fn engine(directory: &Path, max_operations: u64, control: &Arc<JobControl>) -> Engine {
    let mut engine = Engine::new();
    engine.set_max_operations(max_operations);
    let interrupted = Arc::clone(control);
    engine.on_progress(move |_| {
        if interrupted.stopped() {
            Some(Dynamic::UNIT)
        } else {
            None
        }
    });
    engine.register_fn("host_os", || std::env::consts::OS);
    engine.register_fn("host_arch", || std::env::consts::ARCH);

    let root = directory.to_path_buf();
    engine.register_fn(
        "path_exists",
        move |ctx: NativeCallContext, path: &str| -> ScriptResult<bool> {
            root.join(path)
                .try_exists()
                .map_err(|err| script_error_at(&ctx, format!("check {path:?}: {err}")))
        },
    );
    let root = directory.to_path_buf();
    engine.register_fn(
        "read_text",
        move |ctx: NativeCallContext, path: &str| -> ScriptResult<String> {
            read_text(&root.join(path))
                .map_err(|err| script_error_at(&ctx, format!("read {path:?}: {err}")))
        },
    );
    let root = directory.to_path_buf();
    engine.register_fn(
        "append_text",
        move |ctx: NativeCallContext, path: &str, text: &str| -> ScriptResult<()> {
            append_text(&root.join(path), text.as_bytes())
                .map_err(|err| script_error_at(&ctx, format!("append to {path:?}: {err}")))
        },
    );
    let root = directory.to_path_buf();
    let job = Arc::clone(control);
    engine.register_fn(
        "run_command",
        move |ctx: NativeCallContext, program: &str, args: Array| -> ScriptResult<rhai::INT> {
            let args = args
                .into_iter()
                .map(|arg| {
                    arg.try_cast::<ImmutableString>().ok_or_else(|| {
                        script_error_at(&ctx, "run_command arguments must be strings".into())
                    })
                })
                .collect::<ScriptResult<Vec<_>>>()?;
            command(&root, program, args.iter().map(|arg| arg.as_str()), &job)
                .map(rhai::INT::from)
                .map_err(|err| script_error_at(&ctx, format!("{err:#}")))
        },
    );
    engine
}

fn run_lua(directory: &Path, name: &str, source: &str, control: &Arc<JobControl>) -> Result<()> {
    let lua = build_lua(directory, control).map_err(lua_error)?;
    let function = lua
        .load(source)
        .set_name(name)
        .set_mode(ChunkMode::Text)
        .into_function()
        .map_err(|err| anyhow::anyhow!("script syntax: {err}"))?;
    function
        .call(())
        .map_err(|err| anyhow::anyhow!("script error: {err}"))
}

fn build_lua(directory: &Path, control: &Arc<JobControl>) -> mlua::Result<Lua> {
    let libraries = StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8;
    let lua = Lua::new_with(libraries, LuaOptions::default())?;
    lua.set_memory_limit(LUA_MEMORY_LIMIT)?;
    let globals = lua.globals();
    // Scripts use only the module source. A Lua protected call could catch the hook error.
    for removed in REMOVED_LUA_GLOBALS {
        globals.set(removed, Value::Nil)?;
    }
    const HOOK_INTERVAL: u32 = 1_000;
    let remaining = Cell::new(MAX_OPERATIONS / u64::from(HOOK_INTERVAL));
    let interrupted = Arc::clone(control);
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(HOOK_INTERVAL),
        move |_, _| {
            if interrupted.stopped() {
                return Err(mlua::Error::runtime("shutdown requested"));
            }
            let ticks = remaining.get().saturating_sub(1);
            remaining.set(ticks);
            if ticks == 0 {
                Err(mlua::Error::runtime("Lua instruction limit exceeded"))
            } else {
                Ok(VmState::Continue)
            }
        },
    )?;
    globals.set(
        "host_os",
        lua.create_function(|_, ()| Ok(std::env::consts::OS))?,
    )?;
    globals.set(
        "host_arch",
        lua.create_function(|_, ()| Ok(std::env::consts::ARCH))?,
    )?;

    let root = directory.to_path_buf();
    globals.set(
        "path_exists",
        lua.create_function(move |_, path: Value| {
            let path = lua_file_path(path)?;
            root.join(&path)
                .try_exists()
                .map_err(|err| mlua::Error::runtime(format!("check {path:?}: {err}")))
        })?,
    )?;
    let root = directory.to_path_buf();
    globals.set(
        "read_text",
        lua.create_function(move |_, path: Value| {
            let path = lua_file_path(path)?;
            read_text(&root.join(&path))
                .map_err(|err| mlua::Error::runtime(format!("read {path:?}: {err}")))
        })?,
    )?;
    let root = directory.to_path_buf();
    globals.set(
        "append_text",
        lua.create_function(move |_, (path, text): (Value, String)| {
            let path = lua_file_path(path)?;
            append_text(&root.join(&path), text.as_bytes())
                .map_err(|err| mlua::Error::runtime(format!("append to {path:?}: {err}")))
        })?,
    )?;
    let root = directory.to_path_buf();
    let job = Arc::clone(control);
    globals.set(
        "run_command",
        lua.create_function(move |_, (program, args): (String, mlua::Table)| {
            let args = lua_command_args(args)?;
            command(&root, &program, args.values().map(String::as_str), &job)
                .map_err(|err| mlua::Error::runtime(format!("{err:#}")))
        })?,
    )?;

    Ok(lua)
}

fn lua_error(err: mlua::Error) -> anyhow::Error {
    anyhow::anyhow!("script error: {err}")
}

fn lua_file_path(path: Value) -> mlua::Result<String> {
    let Value::String(path) = path else {
        return Err(mlua::Error::runtime("file path must be a string"));
    };
    Ok(path.to_str()?.to_owned())
}

fn lua_command_args(table: mlua::Table) -> mlua::Result<BTreeMap<mlua::Integer, String>> {
    let invalid = || mlua::Error::runtime("run_command arguments must be a list of strings");
    let mut args = BTreeMap::new();
    for pair in table.pairs::<Value, Value>() {
        let (Value::Integer(index), Value::String(arg)) = pair? else {
            return Err(invalid());
        };
        args.insert(index, arg.to_str()?.to_string());
    }
    if !args.keys().copied().eq((1..).take(args.len())) {
        return Err(invalid());
    }
    Ok(args)
}

fn append_text(path: &Path, text: &[u8]) -> std::io::Result<()> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(text)
}

fn read_text(path: &Path) -> io::Result<String> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_READ_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_READ_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds {MAX_READ_BYTES} bytes"),
        ));
    }
    String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn command<'a>(
    directory: &Path,
    program: &str,
    args: impl IntoIterator<Item = &'a str>,
    control: &Arc<JobControl>,
) -> Result<i32> {
    let path = Path::new(program);
    anyhow::ensure!(
        path.is_absolute() || path.file_name() == Some(OsStr::new(program)),
        "use an absolute executable path or a bare name on PATH"
    );
    let mut command = Command::new(program);
    command
        .current_dir(directory)
        .stdin(Stdio::null())
        .args(args);
    // A new process group lets the daemon terminate the whole command tree.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0000_0200); // CREATE_NEW_PROCESS_GROUP
    let mut child = command
        .spawn()
        .with_context(|| format!("start {program:?}"))?;
    let pid = child.id();
    if !control.attach(pid) {
        // Shutdown began while the child was starting.
        signal(pid, true);
    }
    let status = child
        .wait()
        .with_context(|| format!("wait for {program:?}"))?;
    control.detach(pid);
    status
        .code()
        .with_context(|| format!("{program:?} terminated without an exit code: {status}"))
}

#[cfg(test)]
fn script_error(message: String) -> Box<EvalAltResult> {
    EvalAltResult::ErrorRuntime(message.into(), Position::NONE).into()
}

/// Keeps the file and line of the failing call when a host function reports an error.
fn script_error_at(context: &NativeCallContext<'_>, message: String) -> Box<EvalAltResult> {
    EvalAltResult::ErrorRuntime(message.into(), context.call_position()).into()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn control() -> Arc<JobControl> {
        Arc::new(JobControl::new())
    }

    // Tests exercise the interpreter directly with a control that is never stopped.
    fn run(directory: &Path, name: &str, source: &str) -> Result<()> {
        super::run(directory, name, source, &control())
    }

    fn engine(directory: &Path, max_operations: u64) -> Engine {
        super::engine(directory, max_operations, &control())
    }

    #[test]
    fn registered_functions_and_relative_paths_work() -> Result<()> {
        let root = tempfile::tempdir()?;
        run(
            root.path(),
            "test.rhai",
            "if path_exists(\"output\") { throw \"already exists\"; } append_text(\"output\", host_os() + \"/\" + host_arch());",
        )?;
        assert_eq!(
            fs::read_to_string(root.path().join("output"))?,
            format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH)
        );
        run(
            root.path(),
            "read.rhai",
            "if read_text(\"output\") != host_os() + \"/\" + host_arch() { throw \"unexpected content\"; }",
        )?;
        Ok(())
    }

    #[test]
    fn infinite_script_hits_operation_limit() -> Result<()> {
        let root = tempfile::tempdir()?;
        let error = engine(root.path(), 100)
            .run("let x = 0; loop { x += 1; }")
            .unwrap_err();
        assert!(matches!(*error, EvalAltResult::ErrorTooManyOperations(_)));
        Ok(())
    }

    #[test]
    fn lua_host_helpers_use_module_paths() -> Result<()> {
        let root = tempfile::tempdir()?;
        run(
            root.path(),
            "test.lua",
            "\u{feff}assert(not path_exists('output'))\n\
             append_text('output', host_os() .. '/' .. host_arch())\n\
             assert(path_exists('output'))\n\
             assert(read_text('output') == host_os() .. '/' .. host_arch())",
        )?;
        assert_eq!(
            fs::read_to_string(root.path().join("output"))?,
            format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH)
        );
        run(
            root.path(),
            "hello.lua",
            include_str!("../examples/hello.lua"),
        )
    }

    #[test]
    fn lua_file_helpers_reject_numeric_paths() -> Result<()> {
        let root = tempfile::tempdir()?;
        run(
            root.path(),
            "test.lua",
            "append_text('123', 'original'); assert(path_exists('123')); assert(read_text('123') == 'original')",
        )?;
        for source in [
            "path_exists(123)",
            "read_text(123)",
            "append_text(123, 'extra')",
        ] {
            let error = run(root.path(), "test.lua", source).unwrap_err();
            assert!(
                error.to_string().contains("file path must be a string"),
                "{source}: {error}"
            );
        }
        assert_eq!(fs::read_to_string(root.path().join("123"))?, "original");
        Ok(())
    }

    #[test]
    fn lua_stops_infinite_scripts() -> Result<()> {
        let root = tempfile::tempdir()?;
        let error = run(
            root.path(),
            "loop.lua",
            "assert(load == nil and loadfile == nil and dofile == nil\n\
             and pcall == nil and xpcall == nil and coroutine == nil)\nwhile true do end",
        )
        .unwrap_err();
        assert!(error.to_string().contains("Lua instruction limit exceeded"));
        Ok(())
    }

    #[test]
    fn lua_memory_limit_bounds_library_allocations() -> Result<()> {
        let root = tempfile::tempdir()?;
        for source in [
            "local text = string.rep('x', 64 * 1024 * 1024)",
            "local parts = {} local i = 0 while true do i = i + 1 parts[i] = string.rep('y', 1024 * 1024) end",
        ] {
            let error = run(root.path(), "memory.lua", source).unwrap_err();
            assert!(error.to_string().contains("memory"), "{source}: {error}");
        }
        Ok(())
    }

    #[test]
    fn read_text_rejects_files_over_the_byte_cap() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::File::create(root.path().join("large"))?.set_len(MAX_READ_BYTES + 1)?;
        for (name, source) in [
            ("large.lua", "read_text('large')"),
            ("large.rhai", "read_text(\"large\");"),
        ] {
            let error = run(root.path(), name, source).unwrap_err();
            assert!(
                error.to_string().contains("file exceeds"),
                "{name}: {error}"
            );
        }
        Ok(())
    }

    #[test]
    fn syntax_errors_are_labelled_for_both_languages() -> Result<()> {
        let root = tempfile::tempdir()?;
        for (name, source) in [("bad.lua", "print("), ("bad.rhai", "let = ;")] {
            let error = run(root.path(), name, source).unwrap_err();
            assert!(
                error.to_string().starts_with("script syntax:"),
                "{name}: {error}"
            );
        }
        Ok(())
    }

    #[test]
    fn validate_compiles_modules_without_running_them() -> Result<()> {
        let root = tempfile::tempdir()?;
        for (name, source) in [
            ("ok.rhai", "append_text(\"ran\", \"yes\");"),
            ("ok.lua", "append_text('ran', 'yes')"),
        ] {
            super::validate(root.path(), name, source)?;
        }
        assert!(!root.path().join("ran").exists());

        for (name, source) in [("bad.rhai", "let = ;"), ("bad.lua", "print(\"unterminated")] {
            let error = super::validate(root.path(), name, source).unwrap_err();
            assert!(
                error.to_string().starts_with("script syntax:"),
                "{name}: {error}"
            );
        }
        Ok(())
    }

    #[test]
    fn lua_validates_command_arguments_before_launch() -> Result<()> {
        let root = tempfile::tempdir()?;
        for args in ["{1}", "{[2] = 'gap'}", "{name = 'value'}"] {
            let error = run(
                root.path(),
                "bad.lua",
                &format!("run_command('unused', {args})"),
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("arguments must be a list of strings")
            );
        }
        Ok(())
    }

    #[test]
    fn bundled_examples_parse() -> Result<()> {
        let root = tempfile::tempdir()?;
        let engine = engine(root.path(), MAX_OPERATIONS);
        for source in [
            include_str!("../examples/hello.rhai"),
            include_str!("../examples/os-update.rhai"),
        ] {
            engine.compile(source)?;
        }
        Ok(())
    }

    #[test]
    fn os_update_preview_never_launches_a_package_manager() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut engine = engine(root.path(), MAX_OPERATIONS);
        engine.register_fn("host_os", || "linux");
        engine.register_fn("path_exists", |path: &str| -> ScriptResult<bool> {
            Ok(matches!(path, "/etc/os-release" | "/usr/bin/pacman"))
        });
        engine.register_fn("read_text", |_: &str| -> ScriptResult<String> {
            Ok("ID=\"cachyos\"\nID_LIKE=arch\n".into())
        });
        engine.register_fn(
            "run_command",
            |_: &str, _: Array| -> ScriptResult<rhai::INT> {
                Err(script_error(
                    "preview should never invoke run_command".into(),
                ))
            },
        );
        let lines = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let captured = lines.clone();
        engine.on_print(move |line| captured.borrow_mut().push(line.to_owned()));
        engine
            .run(include_str!("../examples/os-update.rhai"))
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        assert_eq!(
            lines.borrow().as_slice(),
            [
                "Detected cachyos; apply updates: false",
                "/usr/bin/pacman -Syu --noconfirm"
            ]
        );
        Ok(())
    }

    #[test]
    fn os_update_stops_if_apt_cannot_refresh_indexes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut engine = engine(root.path(), MAX_OPERATIONS);
        engine.register_fn("host_os", || "linux");
        engine.register_fn("path_exists", |path: &str| -> ScriptResult<bool> {
            Ok(matches!(path, "/etc/os-release" | "/usr/bin/apt-get"))
        });
        engine.register_fn("read_text", |_: &str| "ID=debian\n");
        engine.register_fn(
            "run_command",
            |program: &str, args: Array| -> ScriptResult<rhai::INT> {
                let args: Vec<_> = args.into_iter().map(|arg| arg.cast::<String>()).collect();
                assert_eq!(program, "/usr/bin/apt-get");
                assert_eq!(args, ["--error-on=any", "update"]);
                Ok(100)
            },
        );
        let source = include_str!("../examples/os-update.rhai").replacen(
            "let apply_updates = false;",
            "let apply_updates = true;",
            1,
        );
        let error = engine.run(&source).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("/usr/bin/apt-get exited with status 100")
        );
        Ok(())
    }

    #[test]
    fn a_stopped_job_interrupts_runaway_scripts() -> Result<()> {
        let root = tempfile::tempdir()?;
        for (name, source) in [("loop.rhai", "loop {}"), ("loop.lua", "while true do end")] {
            let control = control();
            control.stop();
            let error = super::run(root.path(), name, source, &control).unwrap_err();
            let message = error.to_string().to_lowercase();
            assert!(
                message.contains("terminat") || message.contains("shutdown"),
                "{name}: {error}"
            );
        }
        Ok(())
    }

    #[test]
    fn host_errors_report_the_script_line() -> Result<()> {
        let root = tempfile::tempdir()?;
        let error = run(
            root.path(),
            "line.rhai",
            "let first = 1;\nread_text(\"missing\");",
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("line 2"), "{message}");
        Ok(())
    }

    #[test]
    fn command_arguments_are_type_checked_before_launch() -> Result<()> {
        let root = tempfile::tempdir()?;
        let error = run(root.path(), "bad.rhai", "run_command(\"unused\", [1]);").unwrap_err();
        assert!(error.to_string().contains("arguments must be strings"));
        Ok(())
    }
}
