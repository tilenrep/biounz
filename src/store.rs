use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, params};

use crate::module::Scan;

const SCHEMA_VERSION: i64 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Store(Connection);

pub struct Due {
    pub name: String,
    pub digest: String,
    pub at: i64,
}

/// The most recent run of a module, as persisted in the schedule database.
pub struct LastRun {
    pub at: i64,
    pub status: String,
    pub duration_ms: Option<i64>,
    pub error: Option<String>,
}

/// A module's persisted schedule and run history, as read by `--check`.
pub struct SavedSchedule {
    /// The pending occurrence, or `None` when the module has no saved future run.
    pub next_at: Option<i64>,
    pub last_run: Option<LastRun>,
}

/// What a finished job should record for its module.
pub struct RunRecord<'a> {
    pub started: i64,
    pub status: &'a str,
    pub duration_ms: i64,
    pub error: Option<&'a str>,
}

impl Store {
    pub fn open(path: &Path, directory: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        migrate(&db, directory)?;
        let identity = directory_identity(directory);
        db.execute(
            "INSERT OR IGNORE INTO config VALUES (1, ?1)",
            params![identity],
        )?;
        let configured: Vec<u8> =
            db.query_row("SELECT directory FROM config WHERE id = 1", [], |r| {
                r.get(0)
            })?;
        ensure!(
            configured == identity,
            "this state directory belongs to a different modules directory"
        );
        Ok(Self(db))
    }

    pub fn reconcile(&mut self, scan: &Scan, now: DateTime<Utc>) -> Result<()> {
        let tx = self.0.transaction()?;
        let mut known = {
            let mut query = tx.prepare("SELECT name, digest FROM schedules")?;
            query
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<BTreeMap<_, _>>>()?
        };
        for (name, module) in &scan.modules {
            if known.remove(name).as_deref() == Some(module.digest.as_str()) {
                continue;
            }
            // A cached module keeps the occurrence computed when it was parsed. If the
            // row was lost or damaged since then, saving that old timestamp would cause
            // an immediate catch-up run, so compute the occurrence from now instead.
            let next_at = if scan.cached.contains(name) {
                module.next_at(now)?
            } else {
                module.first_at
            };
            tx.execute(
                "INSERT INTO schedules (name, digest, next_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(name) DO UPDATE SET digest = excluded.digest, next_at = excluded.next_at",
                params![name, module.digest, next_at],
            )?;
        }
        for name in known.keys() {
            if !scan.unreadable.contains(name) {
                tx.execute("DELETE FROM schedules WHERE name = ?1", [name])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn due(&self, now: i64, scan: &Scan) -> Result<Option<Due>> {
        let mut query = self.0.prepare(
            "SELECT name, digest, next_at FROM schedules WHERE next_at <= ?1 ORDER BY next_at, name",
        )?;
        let mut rows = query.query([now])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            if !scan.unreadable.contains(&name) {
                return Ok(Some(Due {
                    name,
                    digest: row.get(1)?,
                    at: row.get(2)?,
                }));
            }
        }
        Ok(None)
    }

    // Persist the claim before running module code. A mismatch only means the row changed.
    pub fn claim(&self, due: &Due, next_at: Option<i64>) -> Result<bool> {
        let changes = self.0.execute(
            "UPDATE schedules SET next_at = ?1 WHERE name = ?2 AND digest = ?3 AND next_at = ?4",
            params![next_at, due.name, due.digest, due.at],
        )?;
        Ok(changes == 1)
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        self.0
            .execute("DELETE FROM schedules WHERE name = ?1", [name])?;
        Ok(())
    }

    pub fn record_run(&self, name: &str, run: &RunRecord<'_>) -> Result<()> {
        self.0.execute(
            "UPDATE schedules SET last_run = ?1, last_status = ?2, last_duration_ms = ?3,
             last_error = ?4 WHERE name = ?5",
            params![run.started, run.status, run.duration_ms, run.error, name],
        )?;
        Ok(())
    }
}

/// Reads saved schedules and run history without taking the state lock, so `--check`
/// can run beside the daemon.
pub fn read_schedules(path: &Path) -> Result<BTreeMap<String, SavedSchedule>> {
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open {}", path.display()))?;
    db.busy_timeout(BUSY_TIMEOUT)?;
    let mut query = db.prepare(
        "SELECT name, next_at, last_run, last_status, last_duration_ms, last_error
         FROM schedules",
    )?;
    let rows = query.query_map([], |row| {
        let last_run = match row.get::<_, Option<i64>>(2)? {
            Some(at) => Some(LastRun {
                at,
                status: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                duration_ms: row.get(4)?,
                error: row.get(5)?,
            }),
            None => None,
        };
        Ok((
            row.get::<_, String>(0)?,
            SavedSchedule {
                next_at: row.get(1)?,
                last_run,
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn migrate(db: &Connection, directory: &Path) -> Result<()> {
    let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    match version {
        0 => {
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS config (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    directory BLOB NOT NULL
                );
                CREATE TABLE IF NOT EXISTS schedules (
                    name TEXT PRIMARY KEY NOT NULL,
                    digest TEXT NOT NULL,
                    next_at INTEGER,
                    last_run INTEGER,
                    last_status TEXT,
                    last_duration_ms INTEGER,
                    last_error TEXT
                );
                CREATE INDEX IF NOT EXISTS schedules_due ON schedules(next_at, name);",
            )?;
            // Earlier releases created the schedules table without the run history columns.
            for (column, definition) in [
                ("last_run", "INTEGER"),
                ("last_status", "TEXT"),
                ("last_duration_ms", "INTEGER"),
                ("last_error", "TEXT"),
            ] {
                if !has_column(db, "schedules", column)? {
                    db.execute_batch(&format!(
                        "ALTER TABLE schedules ADD COLUMN {column} {definition}"
                    ))?;
                }
            }
            // Rewrite a legacy directory identity, which used the unstable
            // `OsStr::as_encoded_bytes` encoding, to the new stable format.
            db.execute(
                "UPDATE config SET directory = ?1 WHERE id = 1 AND directory = ?2",
                params![directory_identity(directory), legacy_identity(directory)],
            )?;
            db.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        SCHEMA_VERSION => {}
        version => bail!(
            "state database schema version {version} is newer than this daemon supports \
             ({SCHEMA_VERSION})"
        ),
    }
    Ok(())
}

fn has_column(db: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut query = db.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A fixed, platform-tagged encoding of the watched directory.
///
/// `OsStr::as_encoded_bytes` is explicitly unspecified, so the value is derived
/// from the platform's stable byte representation instead.
fn directory_identity(directory: &Path) -> Vec<u8> {
    let mut identity = b"moduled-directory-v1\0".to_vec();
    identity.extend(os_identity(directory.as_os_str()));
    identity
}

#[cfg(unix)]
fn os_identity(os: &OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;

    let mut identity = b"unix\0".to_vec();
    identity.extend(os.as_bytes());
    identity
}

#[cfg(windows)]
fn os_identity(os: &OsStr) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;

    let mut identity = b"windows\0".to_vec();
    for unit in os.encode_wide() {
        identity.extend(unit.to_le_bytes());
    }
    identity
}

#[cfg(not(any(unix, windows)))]
fn os_identity(os: &OsStr) -> Vec<u8> {
    let mut identity = b"other\0".to_vec();
    identity.extend(os.to_string_lossy().as_bytes());
    identity
}

fn legacy_identity(directory: &Path) -> Vec<u8> {
    directory.as_os_str().as_encoded_bytes().to_vec()
}

/// Reads the persisted occurrence of a cron row, if any. Used by tests and repairs.
#[cfg(test)]
fn saved_occurrence(store: &Store, name: &str) -> Result<Option<i64>> {
    let mut query = store
        .0
        .prepare("SELECT next_at FROM schedules WHERE name = ?1")?;
    let mut rows = query.query([name])?;
    Ok(match rows.next()? {
        Some(row) => row.get(0)?,
        None => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::{Language, Module};
    use std::collections::BTreeSet;

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, 0).unwrap()
    }

    #[test]
    fn now_survives_restart_and_reschedules_after_edit_or_removal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = tmp.path().join("test.sqlite3");
        let mut scan = Scan {
            modules: BTreeMap::from([(
                "job.rhai".to_owned(),
                Module::parse("// schedule: now".into(), Language::Rhai, at(100))?.into(),
            )]),
            ..Scan::default()
        };
        let mut store = Store::open(&db, tmp.path())?;
        store.reconcile(&scan, at(100))?;
        assert!(store.due(99, &scan)?.is_none());
        assert!(store.claim(&store.due(100, &scan)?.unwrap(), None)?);
        drop(store);

        let mut store = Store::open(&db, tmp.path())?;
        store.reconcile(&scan, at(200))?;
        assert!(store.due(200, &scan)?.is_none());
        scan.modules.insert(
            "job.rhai".into(),
            Module::parse(
                "// schedule: now\n// edited".into(),
                Language::Rhai,
                at(200),
            )?
            .into(),
        );
        store.reconcile(&scan, at(200))?;
        let due = store.due(200, &scan)?.unwrap();
        assert!(store.claim(&due, None)?);
        assert!(!store.claim(&due, None)?);
        store.reconcile(&Scan::default(), at(300))?;
        store.reconcile(&scan, at(300))?;
        assert!(store.due(201, &scan)?.is_some());
        Ok(())
    }

    #[test]
    fn cron_misses_coalesce_to_one_run_on_restart() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = tmp.path().join("test.sqlite3");
        let mut scan = Scan {
            modules: BTreeMap::from([(
                "job.rhai".to_owned(),
                Module::parse("// schedule: * * * * *".into(), Language::Rhai, at(1))?.into(),
            )]),
            ..Scan::default()
        };
        let mut store = Store::open(&db, tmp.path())?;
        store.reconcile(&scan, at(1))?;
        assert!(store.due(59, &scan)?.is_none());
        drop(store);

        let mut store = Store::open(&db, tmp.path())?;
        let module = Module::parse("// schedule: * * * * *".into(), Language::Rhai, at(350))?;
        let next = module.schedule.next_after(at(350))?;
        scan.modules.insert("job.rhai".into(), module.into());
        store.reconcile(&scan, at(350))?;
        let overdue = store.due(350, &scan)?.unwrap();
        assert_eq!(overdue.at, 60);
        assert!(store.claim(&overdue, next)?);
        assert!(store.due(359, &scan)?.is_none());
        assert_eq!(store.due(360, &scan)?.unwrap().at, 360);
        assert!(Store::open(&db, &tmp.path().join("elsewhere")).is_err());
        Ok(())
    }

    #[test]
    fn unreadable_modules_keep_their_schedule_without_blocking_other_jobs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut store = Store::open(&tmp.path().join("test.sqlite3"), tmp.path())?;
        let mut scan = Scan::default();
        for name in ["completed.rhai", "pending.rhai"] {
            scan.modules.insert(
                name.into(),
                Module::parse("// schedule: now".into(), Language::Rhai, at(100))?.into(),
            );
        }
        store.reconcile(&scan, at(100))?;
        let completed = store.due(100, &scan)?.unwrap();
        assert_eq!(completed.name, "completed.rhai");
        assert!(store.claim(&completed, None)?);

        let healthy = Scan {
            modules: BTreeMap::from([(
                "healthy.rhai".into(),
                Module::parse("// schedule: now".into(), Language::Rhai, at(200))?.into(),
            )]),
            unreadable: scan.modules.keys().cloned().collect(),
            ..Scan::default()
        };
        store.reconcile(&healthy, at(200))?;
        let due = store.due(200, &healthy)?.unwrap();
        assert_eq!(due.name, "healthy.rhai");
        assert!(store.claim(&due, None)?);
        assert!(store.due(200, &healthy)?.is_none());

        store.reconcile(&scan, at(300))?;
        let pending = store.due(300, &scan)?.unwrap();
        assert_eq!(pending.name, "pending.rhai");
        assert_eq!(pending.at, 100);
        assert!(store.claim(&pending, None)?);
        assert!(store.due(300, &scan)?.is_none());
        Ok(())
    }

    #[test]
    fn a_damaged_row_is_reinserted_with_a_fresh_occurrence() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut store = Store::open(&tmp.path().join("test.sqlite3"), tmp.path())?;
        // The module was parsed at second 100, so its cached first occurrence is 120.
        let scan = Scan {
            modules: BTreeMap::from([(
                "job.rhai".to_owned(),
                Module::parse("// schedule: * * * * *".into(), Language::Rhai, at(100))?.into(),
            )]),
            cached: BTreeSet::from(["job.rhai".to_owned()]),
            ..Scan::default()
        };
        store.reconcile(&scan, at(100))?;
        assert_eq!(saved_occurrence(&store, "job.rhai")?, Some(120));

        store.0.execute(
            "UPDATE schedules SET digest = 'stale', next_at = 1 WHERE name = 'job.rhai'",
            [],
        )?;
        // Repairing the row long after the cached occurrence must not run it again now.
        store.reconcile(&scan, at(350))?;
        assert_eq!(saved_occurrence(&store, "job.rhai")?, Some(360));
        Ok(())
    }

    #[test]
    fn run_history_survives_a_reopen() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = tmp.path().join("test.sqlite3");
        let scan = Scan {
            modules: BTreeMap::from([(
                "job.rhai".to_owned(),
                Module::parse("// schedule: now".into(), Language::Rhai, at(100))?.into(),
            )]),
            ..Scan::default()
        };
        let mut store = Store::open(&db, tmp.path())?;
        store.reconcile(&scan, at(100))?;
        store.record_run(
            "job.rhai",
            &RunRecord {
                started: 100,
                status: "failed",
                duration_ms: 42,
                error: Some("boom"),
            },
        )?;
        drop(store);

        let saved = read_schedules(&db)?;
        let schedule = &saved["job.rhai"];
        assert_eq!(schedule.next_at, Some(100));
        let run = schedule.last_run.as_ref().unwrap();
        assert_eq!(run.at, 100);
        assert_eq!(run.status, "failed");
        assert_eq!(run.duration_ms, Some(42));
        assert_eq!(run.error.as_deref(), Some("boom"));
        Ok(())
    }

    #[test]
    fn saved_schedules_without_history_are_readable() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = tmp.path().join("test.sqlite3");
        let scan = Scan {
            modules: BTreeMap::from([(
                "job.rhai".to_owned(),
                Module::parse("// schedule: now".into(), Language::Rhai, at(100))?.into(),
            )]),
            ..Scan::default()
        };
        let mut store = Store::open(&db, tmp.path())?;
        store.reconcile(&scan, at(100))?;
        drop(store);

        let saved = read_schedules(&db)?;
        assert_eq!(saved["job.rhai"].next_at, Some(100));
        assert!(saved["job.rhai"].last_run.is_none());
        assert!(read_schedules(&tmp.path().join("missing.sqlite3"))?.is_empty());
        Ok(())
    }

    #[test]
    fn legacy_schema_is_migrated_and_identity_rewritten() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join("test.sqlite3");
        let legacy = legacy_identity(tmp.path());
        {
            let db = Connection::open(&db_path)?;
            db.execute_batch(
                "CREATE TABLE config (
                    id INTEGER PRIMARY KEY CHECK (id = 1),
                    directory BLOB NOT NULL
                );
                CREATE TABLE schedules (
                    name TEXT PRIMARY KEY NOT NULL,
                    digest TEXT NOT NULL,
                    next_at INTEGER
                );",
            )?;
            db.execute("INSERT INTO config VALUES (1, ?1)", params![legacy])?;
        }
        let store = Store::open(&db_path, tmp.path())?;
        let version: i64 = store
            .0
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        assert_eq!(version, SCHEMA_VERSION);
        assert!(saved_occurrence(&store, "missing")?.is_none());
        assert!(has_column(&store.0, "schedules", "last_status")?);
        Ok(())
    }
}
