use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use croner::Cron;

const MAX_SOURCE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy)]
pub enum Language {
    Rhai,
    Lua,
}

impl Language {
    pub fn from_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()? {
            "rhai" => Some(Self::Rhai),
            "lua" => Some(Self::Lua),
            _ => None,
        }
    }

    pub fn is_script(path: &Path) -> bool {
        Self::from_path(path).is_some()
    }

    fn comment_prefix(self) -> &'static str {
        match self {
            Self::Rhai => "//",
            Self::Lua => "--",
        }
    }

    fn comment_char(self) -> char {
        match self {
            Self::Rhai => '/',
            Self::Lua => '-',
        }
    }
}

/// Reads the `schedule:` directive from the opening comments of the file header.
///
/// Both languages accept repeated comment marks (`///`, `---`). Lua long comments
/// such as `--[[ banner ]]` are skipped, and their contents never count as directives.
fn header_directive(source: &str, language: Language) -> Result<Option<String>> {
    let prefix = language.comment_prefix();
    let prefix_char = language.comment_char();
    let lua = matches!(language, Language::Lua);
    let mut directive = None;
    let mut banner = None;
    let lines = source
        .trim_start_matches('\u{feff}')
        .split(|c| c == '\n' || (lua && c == '\r'));
    for line in lines {
        let mut text = line.trim();
        while !text.is_empty() {
            // Skip the rest of a banner that spans several lines.
            if let Some(level) = banner {
                let Some(rest) = long_comment_end(text, level) else {
                    break;
                };
                banner = None;
                text = rest.trim();
                continue;
            }
            let Some(comment) = text.strip_prefix(prefix) else {
                return Ok(directive);
            };
            let opener = if lua {
                long_comment_open(comment)
            } else {
                None
            };
            if let Some((level, rest)) = opener {
                banner = Some(level);
                text = rest.trim();
                continue;
            }
            let comment = comment.trim_start_matches(prefix_char).trim_start();
            if let Some(value) = comment.strip_prefix("schedule:") {
                ensure!(directive.is_none(), "multiple schedule directives");
                directive = Some(value.trim().to_owned());
            }
            break;
        }
    }
    Ok(directive)
}

/// Splits a Lua long-bracket opening (`[[`, `[=[`, ...) into its level and the remainder.
fn long_comment_open(text: &str) -> Option<(usize, &str)> {
    let rest = text.strip_prefix('[')?;
    let level = rest.len() - rest.trim_start_matches('=').len();
    rest[level..].strip_prefix('[').map(|after| (level, after))
}

/// Finds the closing brackets of a Lua long comment, returning the text after them.
fn long_comment_end(text: &str, level: usize) -> Option<&str> {
    let equals = "=".repeat(level);
    (0..text.len()).find_map(|index| {
        let rest = text.get(index..)?.strip_prefix(']')?;
        rest.strip_prefix(&equals)?.strip_prefix(']')
    })
}

pub struct Module {
    pub source: String,
    pub digest: String,
    pub schedule: Schedule,
    pub first_at: i64,
}

pub enum Schedule {
    Now,
    Cron(Box<Cron>),
}

impl Schedule {
    fn parse(source: &str, language: Language) -> Result<Self> {
        let prefix = language.comment_prefix();
        let directive = header_directive(source, language)?
            .with_context(|| format!("missing `{prefix} schedule: ...` in the file header"))?;

        if directive.eq_ignore_ascii_case("now") {
            return Ok(Self::Now);
        }
        let fields: Vec<_> = directive.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields.as_slice() else {
            anyhow::bail!(
                "expected `now` or five cron fields: minute hour day-of-month month day-of-week"
            );
        };
        // Croner accepts more grammar than Cronie's five fields; reject the extras so a
        // script does not silently rely on syntax the documentation does not promise.
        for field in [*minute, *hour, *day, *month, *weekday] {
            ensure!(
                valid_cron_field(field),
                "invalid cron field {field:?}: expected Cronie five-field syntax \
                 (no `?`, `L`, `W`, `#`, or `+`)"
            );
        }
        // Croner discards empty list entries after stripping the weekday modifier.
        ensure!(
            ![*minute, *hour, *day, *month, *weekday]
                .iter()
                .any(|field| field.split(',').any(str::is_empty)),
            "invalid cron schedule: empty list entry"
        );
        // Cronie treats day fields starting with `*` as AND matches.
        // Croner does this for a bare `*`, but needs `+` for stepped wildcards.
        let weekday =
            if (day.starts_with('*') || weekday.starts_with('*')) && *day != "*" && *weekday != "*"
            {
                format!("+{weekday}")
            } else {
                weekday.to_string()
            };
        let expression = format!("{minute} {hour} {day} {month} {weekday}");
        Ok(Self::Cron(Box::new(
            expression.parse().context("invalid cron schedule")?,
        )))
    }

    pub fn next_after(&self, now: DateTime<Utc>) -> Result<Option<i64>> {
        match self {
            Self::Now => Ok(None),
            Self::Cron(cron) => Ok(Some(
                cron.find_next_occurrence(&now, false)
                    .context("cron schedule has no reachable next occurrence")?
                    .timestamp(),
            )),
        }
    }

    /// The next occurrence to save, using now itself when the schedule has no next one.
    fn next_at(&self, now: DateTime<Utc>) -> Result<i64> {
        Ok(self.next_after(now)?.unwrap_or_else(|| now.timestamp()))
    }

    pub fn matches_timestamp(&self, at: i64) -> Result<bool> {
        match self {
            Self::Now => Ok(true),
            Self::Cron(cron) => Ok(cron.is_time_matching(
                &DateTime::from_timestamp(at, 0).context("invalid saved cron timestamp")?,
            )?),
        }
    }
}

/// Accepts one comma-separated cron field: ranges of values or names, with an optional step.
fn valid_cron_field(field: &str) -> bool {
    !field.is_empty() && field.split(',').all(valid_cron_item)
}

fn valid_cron_item(item: &str) -> bool {
    let (base, step) = match item.split_once('/') {
        Some((base, step)) => (base, Some(step)),
        None => (item, None),
    };
    if step.is_some_and(|step| step.is_empty() || !step.bytes().all(|b| b.is_ascii_digit())) {
        return false;
    }
    match base.split_once('-') {
        Some((start, end)) => valid_cron_value(start) && valid_cron_value(end),
        None => valid_cron_value(base),
    }
}

fn valid_cron_value(value: &str) -> bool {
    value == "*"
        || (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
        || (value.len() == 3 && value.bytes().all(|b| b.is_ascii_alphabetic()))
}

impl Module {
    pub fn parse(source: String, language: Language, now: DateTime<Utc>) -> Result<Self> {
        let schedule = Schedule::parse(&source, language)?;
        let first_at = schedule.next_at(now)?;
        let digest = blake3::hash(source.as_bytes()).to_hex().to_string();
        Ok(Self {
            source,
            digest,
            schedule,
            first_at,
        })
    }

    /// The occurrence to save for this module when it is (re)added at `now`.
    pub(crate) fn next_at(&self, now: DateTime<Utc>) -> Result<i64> {
        self.schedule.next_at(now)
    }
}

/// Metadata used to skip re-reading and re-hashing a script that did not change.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
    // A replacement can keep the size and restore the modification time (tar -x,
    // rsync -t, cp -p). The change time and inode still distinguish it on Unix.
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(unix)]
    inode: u64,
}

impl Stamp {
    fn new(metadata: &Metadata) -> Self {
        Self {
            // A stamp without a modification time cannot prove the file is unchanged.
            modified: metadata.modified().ok(),
            len: metadata.len(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            #[cfg(unix)]
            inode: metadata.ino(),
        }
    }

    fn usable(self) -> bool {
        self.modified.is_some()
    }
}

#[derive(Default)]
pub struct Scan {
    pub modules: BTreeMap<String, Arc<Module>>,
    /// Invalid schedule metadata and content that cannot be read as a module.
    pub errors: BTreeMap<String, String>,
    /// Scripts whose content cannot be read; their saved schedule is kept.
    pub unreadable: BTreeSet<String>,
    /// Directory-entry problems that are not tied to a single named script.
    pub warnings: Vec<String>,
    pub(crate) stamps: BTreeMap<String, Stamp>,
    /// Modules whose content was reused from the previous scan instead of re-read.
    pub(crate) cached: BTreeSet<String>,
}

impl Scan {
    /// Forgets a cached module so the next scan re-reads it and recomputes its
    /// first occurrence instead of reusing a timestamp captured when it was added.
    pub fn forget(&mut self, name: &str) {
        self.modules.remove(name);
        self.stamps.remove(name);
        self.cached.remove(name);
    }
}

/// Scans the module directory, reusing unchanged modules from a previous scan.
///
/// Reading and hashing are skipped when the size and modification time match the
/// previous scan, so a periodic rescan does not touch every script.
pub fn scan(directory: &Path, now: DateTime<Utc>, previous: &Scan) -> Result<Scan> {
    let mut scan = Scan::default();
    // A missing directory must be reported, not treated as an empty one: the caller
    // keeps the saved schedules while the directory is away and resumes afterwards.
    let entries =
        fs::read_dir(directory).with_context(|| format!("read {}", directory.display()))?;

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                scan.warnings
                    .push(format!("skip module directory entry: {error}"));
                continue;
            }
        };
        let path = entry.path();
        let Some(language) = Language::from_path(&path) else {
            continue;
        };
        let filename = entry.file_name();
        let Some(name) = filename.to_str() else {
            scan.errors.insert(
                filename.to_string_lossy().into_owned(),
                "filename is not UTF-8".into(),
            );
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                scan.unreadable.insert(name.into());
                scan.errors
                    .insert(name.into(), format!("inspect module: {error}"));
                continue;
            }
        };
        if !file_type.is_file() {
            continue;
        }
        let stamp = match entry.metadata() {
            Ok(metadata) => Stamp::new(&metadata),
            Err(error) => {
                scan.unreadable.insert(name.into());
                scan.errors
                    .insert(name.into(), format!("inspect module: {error}"));
                continue;
            }
        };
        if stamp.usable()
            && previous.stamps.get(name) == Some(&stamp)
            && let Some(module) = previous.modules.get(name)
        {
            scan.stamps.insert(name.into(), stamp);
            scan.cached.insert(name.into());
            scan.modules.insert(name.into(), Arc::clone(module));
            continue;
        }
        let source = match load_source(&path) {
            Ok(source) => source,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                // An I/O failure keeps the last known schedule.
                scan.unreadable.insert(name.into());
                scan.errors
                    .insert(name.into(), format!("read module: {error}"));
                continue;
            }
        };
        match source.and_then(|result| Module::parse(result, language, now)) {
            Ok(module) => {
                scan.stamps.insert(name.into(), stamp);
                scan.modules.insert(name.into(), Arc::new(module));
            }
            Err(error) => {
                // Unreadable content keeps the schedule; invalid metadata does not.
                if is_content_error(&error) {
                    scan.unreadable.insert(name.into());
                }
                scan.errors.insert(name.into(), format!("{error:#}"));
            }
        }
    }
    Ok(scan)
}

/// Distinguishes content the daemon cannot read from metadata it refuses to schedule.
fn is_content_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ContentError>().is_some()
}

#[derive(Debug)]
struct ContentError(&'static str);

impl std::fmt::Display for ContentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for ContentError {}

// Distinguish unreadable files from readable files with invalid content.
fn load_source(path: &Path) -> io::Result<Result<String>> {
    let mut bytes = Vec::new();
    File::open(path).and_then(|file| {
        file.take((MAX_SOURCE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
    })?;
    if bytes.len() > MAX_SOURCE_BYTES {
        return Ok(Err(ContentError("source exceeds 1 MiB").into()));
    }
    Ok(String::from_utf8(bytes)
        .map_err(|_| anyhow::Error::new(ContentError("source is not UTF-8"))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn validates_metadata() {
        assert!(matches!(
            Schedule::parse(
                "\u{feff}// description\r\n// schedule: now\r\nfn main() {}\r\n",
                Language::Rhai
            )
            .unwrap(),
            Schedule::Now
        ));
        for text in [
            "fn main() {}\n// schedule: now",
            "// schedule: now\n// schedule: * * * * *",
            "// schedule: 0 * * * * *",
            "// schedule: 61 * * * *",
            "// schedule: 0,,30 * * * *",
            "// schedule: 0 0 */2 * +,MON",
            "// schedule: 0 0 * JAN, *",
            "// schedule: @daily",
            "// schedule: 0 0 ? * *",
            "// schedule: 0 0 L * *",
            "// schedule: 0 0 15W * *",
            "// schedule: 0 0 * * MON#2",
            "// schedule: 0 0 * * +MON",
            "// schedule: 0 0 * * MON/",
            "// schedule: 0 0 * * MON-",
        ] {
            assert!(
                Schedule::parse(text, Language::Rhai).is_err(),
                "accepted {text}"
            );
        }
        for text in [
            "// schedule: 0,30 * * * *",
            "// schedule: 0 0 * * WED",
            "// schedule: 0 0 * * MON-FRI",
            "// schedule: 0 0 * jan mon",
            "// schedule: NOW",
        ] {
            assert!(
                Schedule::parse(text, Language::Rhai).is_ok(),
                "rejected {text}"
            );
        }
        assert!(matches!(
            Schedule::parse("/// schedule: now\nfn main() {}", Language::Rhai).unwrap(),
            Schedule::Now
        ));
    }

    #[test]
    fn lua_schedules_use_opening_comments() {
        for text in [
            "\u{feff}-- description\r\n-- schedule: now\r\nprint(42)\r\n",
            "--- description\n--- schedule: now\nprint(42)\n",
            "--[[ banner ]]\n-- schedule: now\nprint(42)\n",
            "--[[\nOperating notes.\n]]\n-- schedule: now\nprint(42)\n",
            "--[==[\n-- schedule: * * * * *\n]==]\n-- schedule: now\n",
            "--[[ banner ]] -- schedule: now\n",
        ] {
            assert!(
                matches!(Schedule::parse(text, Language::Lua).unwrap(), Schedule::Now),
                "rejected {text:?}"
            );
        }
        for text in [
            "// schedule: now",
            "print(42)\n-- schedule: now",
            "--[=[\n-- schedule: now\n]=]",
            "--[[\n-- schedule: now\n]]",
            "--[[ banner\n-- schedule: now",
            "-- schedule: now\n-- schedule: now",
            "-- schedule: now\n--[[\n]]\n-- schedule: now",
        ] {
            assert!(
                Schedule::parse(text, Language::Lua).is_err(),
                "accepted {text:?}"
            );
        }
    }

    #[test]
    fn cron_uses_utc_and_excludes_current_instant() {
        let monday = Utc.with_ymd_and_hms(2026, 1, 5, 2, 30, 0).unwrap();
        let schedule = Schedule::parse("-- schedule: 30 2 * * MON", Language::Lua).unwrap();
        assert_eq!(
            schedule.next_after(monday).unwrap(),
            Some(monday.timestamp() + 7 * 86400)
        );
    }

    #[test]
    fn cron_uses_both_day_fields_when_one_starts_with_a_wildcard() {
        let start = Utc.with_ymd_and_hms(2026, 1, 5, 0, 0, 0).unwrap();
        for (expression, day) in [
            ("0 0 */2 * MON", 19),
            ("0 0 13 * */2", 13),
            ("0 0 */2 * */2", 11),
            ("0 0 7 * MON", 7),
        ] {
            let expected = Utc.with_ymd_and_hms(2026, 1, day, 0, 0, 0).unwrap();
            let schedule =
                Schedule::parse(&format!("// schedule: {expression}"), Language::Rhai).unwrap();
            assert_eq!(
                schedule.next_after(start).unwrap(),
                Some(expected.timestamp()),
                "{expression}"
            );
            assert!(schedule.matches_timestamp(expected.timestamp()).unwrap());
        }
        let stale = Utc.with_ymd_and_hms(2026, 1, 7, 0, 0, 0).unwrap();
        let schedule = Schedule::parse("// schedule: 0 0 */2 * MON", Language::Rhai).unwrap();
        assert!(!schedule.matches_timestamp(stale.timestamp()).unwrap());
    }

    #[test]
    fn scan_only_accepts_regular_script_modules() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("good.rhai"), "// schedule: now\nprint(42);")?;
        fs::write(dir.path().join("good.lua"), "-- schedule: now\nprint(42)")?;
        fs::write(dir.path().join("bad.lua"), "// schedule: now\nprint(42)")?;
        fs::write(dir.path().join("bad.rhai"), "print(42);")?;
        fs::write(dir.path().join(".partial.rhai"), "// schedule: now")?;
        fs::write(dir.path().join("legacy.rs"), "// schedule: now")?;
        fs::create_dir(dir.path().join("nested.rhai"))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink("good.rhai", dir.path().join("link.rhai"))?;
        let result = scan(dir.path(), Utc::now(), &Scan::default())?;
        assert_eq!(
            result
                .modules
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["good.lua", "good.rhai"]
        );
        assert_eq!(
            result.errors.keys().map(String::as_str).collect::<Vec<_>>(),
            ["bad.lua", "bad.rhai"]
        );
        Ok(())
    }

    #[test]
    fn unreadable_content_keeps_its_place_but_invalid_metadata_does_not() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let name = dir.path().join("job.rhai");
        fs::write(&name, [0x2f, 0x2f, 0x20, 0xff, 0xfe])?;
        let result = scan(dir.path(), Utc::now(), &Scan::default())?;
        assert!(result.unreadable.contains("job.rhai"));
        assert_eq!(
            result.errors.get("job.rhai").map(String::as_str),
            Some("source is not UTF-8")
        );

        fs::write(&name, "print(42);")?;
        let result = scan(dir.path(), Utc::now(), &Scan::default())?;
        assert!(!result.unreadable.contains("job.rhai"));
        assert!(result.modules.is_empty());
        Ok(())
    }

    #[test]
    fn unchanged_scripts_reuse_the_previous_scan() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("job.rhai"), "// schedule: now\nprint(1);")?;
        let start = Utc.with_ymd_and_hms(2026, 1, 5, 0, 0, 0).unwrap();
        let first = scan(dir.path(), start, &Scan::default())?;
        let reused = scan(dir.path(), start + chrono::Duration::seconds(30), &first)?;
        assert_eq!(
            reused.modules["job.rhai"].first_at,
            first.modules["job.rhai"].first_at
        );

        fs::write(dir.path().join("job.rhai"), "// schedule: now\nprint(2);")?;
        let reread = scan(dir.path(), start + chrono::Duration::seconds(60), &reused)?;
        assert_eq!(
            reread.modules["job.rhai"].first_at,
            (start + chrono::Duration::seconds(60)).timestamp()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn scan_detects_same_length_content_with_a_restored_mtime() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("job.rhai");
        fs::write(&path, "// schedule: now\nprint(1);")?;
        let start = Utc.with_ymd_and_hms(2026, 1, 5, 0, 0, 0).unwrap();
        let first = scan(dir.path(), start, &Scan::default())?;
        let len = fs::metadata(&path)?.len();
        let modified = fs::metadata(&path)?.modified()?;

        // Same length and the old modification time, as an archive extraction would leave it.
        fs::write(&path, "// schedule: now\nprint(2);")?;
        fs::File::open(&path)?.set_modified(modified)?;
        assert_eq!(fs::metadata(&path)?.len(), len);

        let second = scan(dir.path(), start, &first)?;
        assert_eq!(
            second.modules["job.rhai"].source,
            "// schedule: now\nprint(2);"
        );
        Ok(())
    }

    #[test]
    fn forgetting_a_module_recomputes_its_first_occurrence() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(
            dir.path().join("job.rhai"),
            "// schedule: * * * * *\nprint(1);",
        )?;
        let start = Utc.with_ymd_and_hms(2026, 1, 5, 0, 0, 0).unwrap();
        let first = scan(dir.path(), start, &Scan::default())?;
        let original = first.modules["job.rhai"].first_at;
        let later = start + chrono::Duration::seconds(120);
        let mut cached = scan(dir.path(), later, &first)?;
        assert_eq!(cached.modules["job.rhai"].first_at, original);

        cached.forget("job.rhai");
        let refreshed = scan(dir.path(), later, &cached)?;
        assert_eq!(
            refreshed.modules["job.rhai"].first_at,
            later.timestamp() + 60
        );
        Ok(())
    }
}
