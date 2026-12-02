use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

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

        match directive.as_str() {
            "now" => Ok(Self::Now),
            expression => {
                let fields: Vec<_> = expression.split_whitespace().collect();
                let [minute, hour, day, month, weekday] = fields.as_slice() else {
                    anyhow::bail!(
                        "expected `now` or five cron fields: minute hour day-of-month month day-of-week"
                    );
                };
                // Croner discards empty list entries after stripping the weekday modifier.
                let weekday_items = weekday.strip_prefix('+').unwrap_or(weekday);
                ensure!(
                    ![*minute, *hour, *day, *month, weekday_items]
                        .iter()
                        .any(|field| field.split(',').any(str::is_empty)),
                    "invalid cron schedule: empty list entry"
                );
                // Cronie treats day fields starting with `*` as AND matches.
                // Croner does this for a bare `*`, but needs `+` for stepped wildcards.
                let weekday = if (day.starts_with('*') || weekday.starts_with('*'))
                    && *day != "*"
                    && *weekday != "*"
                    && !weekday.starts_with('+')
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
        }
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

    pub fn matches_timestamp(&self, at: i64) -> Result<bool> {
        match self {
            Self::Now => Ok(true),
            Self::Cron(cron) => Ok(cron.is_time_matching(
                &DateTime::from_timestamp(at, 0).context("invalid saved cron timestamp")?,
            )?),
        }
    }
}

impl Module {
    pub fn parse(source: String, language: Language, now: DateTime<Utc>) -> Result<Self> {
        let schedule = Schedule::parse(&source, language)?;
        let first_at = schedule.next_after(now)?.unwrap_or_else(|| now.timestamp());
        let digest = blake3::hash(source.as_bytes()).to_hex().to_string();
        Ok(Self {
            source,
            digest,
            schedule,
            first_at,
        })
    }
}

#[derive(Default)]
pub struct Scan {
    pub modules: BTreeMap<String, Module>,
    pub errors: BTreeMap<String, String>,
    pub unreadable: BTreeSet<String>,
}

pub fn scan(directory: &Path, now: DateTime<Utc>) -> Result<Scan> {
    let mut scan = Scan::default();
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(scan),
        Err(error) => return Err(error).with_context(|| format!("read {}", directory.display())),
    };

    for entry in entries {
        let entry = entry.context("read module directory entry")?;
        let path = entry.path();
        let Some(language) = Language::from_path(&path) else {
            continue;
        };
        if !entry.file_type()?.is_file() {
            continue;
        }
        let filename = entry.file_name();
        let Some(name) = filename.to_str() else {
            scan.errors
                .insert(format!("{filename:?}"), "filename is not UTF-8".into());
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let source = match load_source(&path) {
            Ok(source) => source,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                scan.unreadable.insert(name.into());
                scan.errors
                    .insert(name.into(), format!("read module: {error}"));
                continue;
            }
        };
        match source.and_then(|result| Module::parse(result, language, now)) {
            Ok(module) => {
                scan.modules.insert(name.into(), module);
            }
            Err(error) => {
                scan.errors.insert(name.into(), format!("{error:#}"));
            }
        }
    }
    Ok(scan)
}

// Distinguish unreadable files from readable files with invalid content.
fn load_source(path: &Path) -> io::Result<Result<String>> {
    let mut bytes = Vec::new();
    File::open(path).and_then(|file| {
        file.take((MAX_SOURCE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
    })?;
    if bytes.len() > MAX_SOURCE_BYTES {
        return Ok(Err(anyhow::anyhow!("source exceeds 1 MiB")));
    }
    Ok(String::from_utf8(bytes).context("source is not UTF-8"))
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
        ] {
            assert!(
                Schedule::parse(text, Language::Rhai).is_err(),
                "accepted {text}"
            );
        }
        assert!(Schedule::parse("// schedule: 0,30 * * * *", Language::Rhai).is_ok());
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
        let result = scan(dir.path(), Utc::now())?;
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
}
