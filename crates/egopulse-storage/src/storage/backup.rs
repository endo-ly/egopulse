//! SQLite DB backup module.
//!
//! Provides timestamp-based backup file naming, snapshot creation via
//! `VACUUM INTO`, generation-based pruning, and the next-run schedule
//! calculator used by the periodic backup scheduler.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration, NaiveTime, Utc};
use chrono_tz::Tz;
use rusqlite::{Connection, OptionalExtension, params};
use tracing::warn;

use crate::storage::Database;
use egopulse_core::error::StorageError;
use egopulse_core::util::try_date;

const BACKUP_LAST_RUN_KEY: &str = "backup_last_run";

/// Builds the backup file name in the configured timezone.
///
/// The timestamp is rendered as `{prefix}-YYYYMMDD-HHMMSS.db` using the
/// supplied IANA timezone, so nightly runs stamp the local date even when
/// the process runs in UTC. When `timezone` cannot be parsed as an IANA
/// timezone identifier, UTC is used as a fallback to keep the function pure.
pub fn generate_backup_filename(now: DateTime<Utc>, timezone: &str, prefix: &str) -> String {
    let formatted = match timezone.parse::<Tz>() {
        Ok(tz) => now.with_timezone(&tz).format("%Y%m%d-%H%M%S").to_string(),
        Err(_) => now.format("%Y%m%d-%H%M%S").to_string(),
    };
    format!("{prefix}-{formatted}.db")
}

/// Outcome of a single backup run.
#[derive(Debug, Clone)]
pub struct BackupOutcome {
    /// Absolute path of the created backup file.
    /// When `integrity_ok` is `false`, the file has already been removed.
    pub path: PathBuf,
    /// Whether `PRAGMA integrity_check` returned `ok` against the snapshot.
    pub integrity_ok: bool,
}

/// Inputs for a single backup operation, decoupled from [`egopulse_core::config::Config`]
/// so the storage layer stays testable without the full config graph.
#[derive(Debug, Clone)]
pub struct BackupSettings {
    pub enabled: bool,
    pub dest_dir: PathBuf,
    pub max_generations: u32,
    pub tz: String,
    pub now: DateTime<Utc>,
}

/// Pluggable integrity checker used by [`run_backup_with_integrity_checker`].
///
/// Accepts a backup file path and returns whether the file passes
/// `PRAGMA integrity_check`. Exposed as a `fn` type so the production path
/// and tests can substitute their own validation strategy.
pub type IntegrityChecker = fn(&Path) -> Result<bool, StorageError>;

/// Runs a single backup with the production integrity checker.
///
/// Creates a `VACUUM INTO` snapshot at `<dest_dir>/{prefix}-YYYYMMDD-HHMMSS.db`
/// stamped with `now` interpreted in `timezone`. The snapshot is then verified
/// via `run_pragma_integrity_check`; a failed check removes the file and
/// returns `BackupOutcome { integrity_ok: false }`.
///
/// `max_generations` is forwarded to generation pruning (see [`prune_old_backups`]).
///
/// # Errors
///
/// Returns [`StorageError`] when the snapshot cannot be created (disk full,
/// permission denied, etc.) or the integrity checker raises an I/O error.
pub fn run_backup(
    db: &Database,
    dest_dir: &Path,
    timezone: &str,
    now: DateTime<Utc>,
    max_generations: u32,
    prefix: &str,
) -> Result<BackupOutcome, StorageError> {
    run_backup_with_integrity_checker(
        db,
        dest_dir,
        timezone,
        now,
        max_generations,
        prefix,
        run_pragma_integrity_check,
    )
}

/// Testable variant of [`run_backup`] that accepts a custom [`IntegrityChecker`].
///
/// Production callers should use [`run_backup`]; tests inject a checker that
/// simulates corruption without touching the filesystem.
pub fn run_backup_with_integrity_checker(
    db: &Database,
    dest_dir: &Path,
    timezone: &str,
    now: DateTime<Utc>,
    max_generations: u32,
    prefix: &str,
    checker: IntegrityChecker,
) -> Result<BackupOutcome, StorageError> {
    std::fs::create_dir_all(dest_dir)?;
    let dest_path = dest_dir.join(generate_backup_filename(now, timezone, prefix));

    {
        let conn = db.get_conn()?;
        vacuum_into(&conn, &dest_path)?;
    }

    finalize_backup(dest_dir, dest_path, max_generations, prefix, checker)
}

/// Creates a backup snapshot from a raw connection (used before pool construction).
///
/// Unlike [`run_backup`], this opens the source database directly via a fresh
/// `Connection`, which is required for the startup path where the r2d2 pool
/// has not been built yet.
///
/// # Errors
///
/// Returns [`StorageError`] on snapshot creation, integrity check, or pruning
/// failures.
pub fn run_startup_backup(
    db_path: &Path,
    settings: &BackupSettings,
    prefix: &str,
) -> Result<BackupOutcome, StorageError> {
    std::fs::create_dir_all(&settings.dest_dir)?;
    let dest_path =
        settings
            .dest_dir
            .join(generate_backup_filename(settings.now, &settings.tz, prefix));

    {
        let conn = Connection::open(db_path)?;
        conn.busy_timeout(super::SQLITE_BUSY_TIMEOUT)?;
        vacuum_into(&conn, &dest_path)?;
    }

    finalize_backup(
        &settings.dest_dir,
        dest_path,
        settings.max_generations,
        prefix,
        run_pragma_integrity_check,
    )
}

/// Writes a `VACUUM INTO` snapshot of `conn` to `dest_path`.
///
/// The destination is pre-created empty with mode `0600` before SQLite writes
/// it, so a backup is never readable by other users, not even briefly. SQLite
/// accepts an existing empty file as the `VACUUM INTO` target. On failure the
/// partial file is removed.
fn vacuum_into(conn: &Connection, dest_path: &Path) -> Result<(), StorageError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(dest_path)?;

    let escaped = dest_path.to_string_lossy().replace('\'', "''");
    if let Err(error) = conn.execute_batch(&format!("VACUUM INTO '{escaped}'")) {
        let _ = std::fs::remove_file(dest_path);
        return Err(error.into());
    }
    Ok(())
}

fn finalize_backup(
    dest_dir: &Path,
    dest_path: PathBuf,
    max_generations: u32,
    prefix: &str,
    checker: IntegrityChecker,
) -> Result<BackupOutcome, StorageError> {
    let integrity_ok = checker(&dest_path)?;
    let outcome = BackupOutcome {
        path: dest_path,
        integrity_ok,
    };
    if !integrity_ok {
        let _ = std::fs::remove_file(&outcome.path);
        warn!(
            path = %outcome.path.display(),
            "backup integrity check failed; removed file"
        );
        return Ok(outcome);
    }

    prune_old_backups(dest_dir, max_generations, prefix)?;

    Ok(outcome)
}

/// Runs `PRAGMA integrity_check` against the supplied SQLite file.
fn run_pragma_integrity_check(path: &Path) -> Result<bool, StorageError> {
    let conn = Connection::open(path)?;
    let result: String = conn.query_row("PRAGMA integrity_check;", [], |row| row.get(0))?;
    Ok(result == "ok")
}

/// Removes the oldest `{prefix}-*.db` files beyond `max_generations`.
///
/// Files are sorted by name (descending timestamp) and the oldest overflow is
/// deleted. Non-matching files (notes, manual copies, subdirectories, and
/// files with a different prefix) are preserved. A missing or empty directory
/// is a no-op.
///
/// # Errors
///
/// Returns [`StorageError`] only when an existing entry cannot be removed.
pub fn prune_old_backups(
    dir: &Path,
    max_generations: u32,
    prefix: &str,
) -> Result<usize, StorageError> {
    if max_generations == 0 {
        return Ok(0);
    }
    if !dir.exists() {
        return Ok(0);
    }

    let mut names: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str()
            && is_backup_filename(name, prefix)
        {
            names.push(name.to_string());
        }
    }

    names.sort_unstable_by(|a, b| b.cmp(a));

    let mut removed = 0usize;
    for name in names.into_iter().skip(max_generations as usize) {
        std::fs::remove_file(dir.join(name))?;
        removed += 1;
    }
    Ok(removed)
}

/// Returns `true` when `name` matches the backup file pattern for `prefix`.
fn is_backup_filename(name: &str, prefix: &str) -> bool {
    let Some(rest) = name.strip_prefix(prefix) else {
        return false;
    };
    let Some(rest) = rest.strip_prefix('-') else {
        return false;
    };
    let Some(stem) = rest.strip_suffix(".db") else {
        return false;
    };
    stem.len() == 15
        && stem.as_bytes().iter().enumerate().all(|(i, b)| {
            if i == 8 {
                *b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
}

/// Schedule inputs for computing the next periodic backup run.
#[derive(Debug, Clone, Copy)]
pub struct BackupSchedule<'a> {
    /// Whether periodic backups are enabled.
    pub enabled: bool,
    /// Local time of day in `HH:MM` format.
    pub time: &'a str,
    /// Days between periodic backup runs.
    pub interval_days: u32,
}

/// Returns the next UTC instant at which the periodic backup should run.
///
/// The base date is today on the first run, or `last_run_at + interval_days`
/// afterwards. Probing starts no earlier than today so a long shutdown still
/// resumes at the next occurrence of `time`, searching today through two days
/// ahead (DST gaps can make the chosen local time nonexistent).
///
/// Returns `None` when the config is disabled, the timezone is invalid, or
/// the `time` string cannot be parsed as `HH:MM`. DST gaps and folds are
/// resolved via the shared [`try_date`] helper so that backup scheduling
/// matches the sleep scheduler's semantics.
pub fn compute_next_backup_run(
    schedule: &BackupSchedule<'_>,
    timezone: &str,
    now: DateTime<Utc>,
    last_run_at: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    if !schedule.enabled {
        return None;
    }
    let tz = timezone.parse::<Tz>().ok()?;
    let time = parse_hhmm(schedule.time)?;
    let local_now = now.with_timezone(&tz);

    let base_date = match last_run_at {
        None => local_now.date_naive(),
        Some(last) => {
            let local_last = last.with_timezone(&tz);
            local_last.date_naive() + Duration::days(schedule.interval_days as i64)
        }
    };

    let start_date = base_date.max(local_now.date_naive());
    for offset in 0..=2 {
        let candidate = start_date + Duration::days(offset);
        if let Some(instant) = try_date(tz, candidate, time, &local_now) {
            return Some(instant);
        }
    }

    None
}

fn parse_hhmm(schedule: &str) -> Option<NaiveTime> {
    let (h, m) = schedule.split_once(':')?;
    let hour: u32 = h.parse().ok()?;
    let minute: u32 = m.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    NaiveTime::from_hms_opt(hour, minute, 0)
}

/// Persists `last_run` into `db_meta.backup_last_run` as an RFC3339 string.
///
/// # Errors
///
/// Returns [`StorageError`] when the upsert cannot be executed.
pub fn upsert_backup_last_run(db: &Database, last_run: DateTime<Utc>) -> Result<(), StorageError> {
    let conn = db.get_conn()?;
    conn.execute(
        "INSERT INTO db_meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![BACKUP_LAST_RUN_KEY, last_run.to_rfc3339()],
    )?;
    Ok(())
}

/// Reads the most recent periodic backup timestamp from `db_meta`.
///
/// # Errors
///
/// Returns [`StorageError`] on database failures; a missing row yields `None`.
pub fn get_backup_last_run(db: &Database) -> Result<Option<DateTime<Utc>>, StorageError> {
    let conn = db.get_conn()?;
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM db_meta WHERE key = ?1",
            params![BACKUP_LAST_RUN_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw
        .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|dt| dt.with_timezone(&Utc)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::StoredMessage;

    fn test_db() -> (Database, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("runtime").join("egopulse.db");
        let db = crate::test_support::open_database(&db_path).expect("db");
        (db, dir)
    }

    fn insert_message(db: &Database, id: &str, content: &str) {
        let msg = StoredMessage::user(1, "alice".to_string(), content.to_string());
        let msg = StoredMessage {
            id: id.to_string(),
            ..msg
        };
        db.store_message_only(&msg).expect("store_message");
    }

    fn fail_integrity(_: &Path) -> Result<bool, StorageError> {
        Ok(false)
    }

    #[test]
    fn generate_backup_filename_uses_configured_timezone() {
        // Arrange: 2026-06-20T18:00:00Z = 2026-06-21T03:00:00 Asia/Tokyo
        let now: DateTime<Utc> = "2026-06-20T18:00:00Z".parse().unwrap();
        let tz = "Asia/Tokyo";

        // Act
        let name = generate_backup_filename(now, tz, "egopulse");

        // Assert
        assert_eq!(name, "egopulse-20260621-030000.db");
    }

    #[test]
    fn run_backup_creates_file_at_destination() {
        // Arrange
        let (db, _src_dir) = test_db();
        let dest = tempfile::tempdir().expect("dest");
        let now: DateTime<Utc> = "2026-06-20T03:00:00Z".parse().unwrap();

        // Act
        let outcome = run_backup(&db, dest.path(), "UTC", now, 1, "egopulse").expect("backup");

        // Assert
        assert_eq!(
            outcome.path.file_name().unwrap().to_str().unwrap(),
            "egopulse-20260620-030000.db"
        );
        assert!(outcome.path.exists(), "backup file should exist");
        assert!(outcome.integrity_ok);
    }

    #[cfg(unix)]
    #[test]
    fn run_backup_creates_file_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        // Arrange
        let (db, _src_dir) = test_db();
        let dest = tempfile::tempdir().expect("dest");
        let now: DateTime<Utc> = "2026-06-20T03:00:00Z".parse().unwrap();

        // Act
        let outcome = run_backup(&db, dest.path(), "UTC", now, 1, "egopulse").expect("backup");

        // Assert
        let mode = std::fs::metadata(&outcome.path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "backup must be owner-only");
    }

    #[test]
    fn run_backup_copies_all_tables_and_rows() {
        // Arrange
        let (db, _src_dir) = test_db();
        insert_message(&db, "msg-1", "hello");
        insert_message(&db, "msg-2", "world");
        let dest = tempfile::tempdir().expect("dest");
        let now: DateTime<Utc> = "2026-06-20T03:00:00Z".parse().unwrap();

        // Act
        let outcome = run_backup(&db, dest.path(), "UTC", now, 1, "egopulse").expect("backup");

        // Assert
        let conn = Connection::open(&outcome.path).expect("open backup");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
            .expect("count");
        assert_eq!(count, 2, "messages table should be copied");
    }

    #[test]
    fn run_backup_runs_integrity_check_on_success() {
        // Arrange
        let (db, _src_dir) = test_db();
        let dest = tempfile::tempdir().expect("dest");
        let now: DateTime<Utc> = "2026-06-20T03:00:00Z".parse().unwrap();

        // Act
        let outcome = run_backup(&db, dest.path(), "UTC", now, 1, "egopulse").expect("backup");

        // Assert
        assert!(
            outcome.integrity_ok,
            "integrity should pass on a fresh VACUUM INTO"
        );
        let verify = run_pragma_integrity_check(&outcome.path).expect("recheck");
        assert!(verify, "manual recheck must also report ok");
    }

    #[test]
    fn run_backup_deletes_file_when_integrity_check_fails() {
        // Arrange
        let (db, _src_dir) = test_db();
        let dest = tempfile::tempdir().expect("dest");
        let now: DateTime<Utc> = "2026-06-20T03:00:00Z".parse().unwrap();

        // Act
        let outcome = run_backup_with_integrity_checker(
            &db,
            dest.path(),
            "UTC",
            now,
            1,
            "egopulse",
            fail_integrity,
        )
        .expect("backup");

        // Assert
        assert!(!outcome.integrity_ok);
        assert!(
            !outcome.path.exists(),
            "corrupted backup should be removed from disk"
        );
    }

    #[test]
    fn failed_integrity_check_skips_generation_pruning() {
        // Arrange
        let (db, _src_dir) = test_db();
        let dest = tempfile::tempdir().expect("dest");
        touch(dest.path(), "egopulse-20260601-030000.db");
        touch(dest.path(), "egopulse-20260602-030000.db");
        let now: DateTime<Utc> = "2026-06-20T03:00:00Z".parse().unwrap();

        // Act
        let outcome = run_backup_with_integrity_checker(
            &db,
            dest.path(),
            "UTC",
            now,
            1,
            "egopulse",
            fail_integrity,
        )
        .expect("backup");

        // Assert
        assert!(!outcome.integrity_ok);
        assert!(!outcome.path.exists());
        assert!(dest.path().join("egopulse-20260601-030000.db").exists());
        assert!(dest.path().join("egopulse-20260602-030000.db").exists());
    }

    fn touch(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"stub").expect("touch");
    }

    #[test]
    fn prune_old_backups_deletes_oldest_beyond_max() {
        // Arrange: 5 backups dated 06/01..06/05
        let dir = tempfile::tempdir().expect("dir");
        for day in 1..=5 {
            touch(dir.path(), &format!("egopulse-2026060{day}-030000.db"));
        }

        // Act
        let removed = prune_old_backups(dir.path(), 3, "egopulse").expect("prune");

        // Assert: 2 oldest removed, 3 newest retained
        assert_eq!(removed, 2);
        for day in 3..=5 {
            assert!(
                dir.path()
                    .join(format!("egopulse-2026060{day}-030000.db"))
                    .exists(),
                "newest {day} should remain"
            );
        }
        for day in 1..=2 {
            assert!(
                !dir.path()
                    .join(format!("egopulse-2026060{day}-030000.db"))
                    .exists(),
                "oldest {day} should be deleted"
            );
        }
    }

    #[test]
    fn prune_old_backups_keeps_all_when_below_max() {
        // Arrange
        let dir = tempfile::tempdir().expect("dir");
        for day in 1..=3 {
            touch(dir.path(), &format!("egopulse-2026060{day}-030000.db"));
        }

        // Act
        let removed = prune_old_backups(dir.path(), 5, "egopulse").expect("prune");

        // Assert
        assert_eq!(removed, 0);
        for day in 1..=3 {
            assert!(
                dir.path()
                    .join(format!("egopulse-2026060{day}-030000.db"))
                    .exists(),
                "{day} should remain"
            );
        }
    }

    #[test]
    fn prune_old_backups_handles_missing_or_empty_dir() {
        // Arrange
        let missing = tempfile::tempdir().expect("missing");
        let path_outside = missing.path().join("does_not_exist");
        let empty = tempfile::tempdir().expect("empty");

        // Act
        let removed_missing = prune_old_backups(&path_outside, 3, "egopulse").expect("prune");
        let removed_empty = prune_old_backups(empty.path(), 3, "egopulse").expect("prune");

        // Assert
        assert_eq!(removed_missing, 0);
        assert_eq!(removed_empty, 0);
    }

    #[test]
    fn prune_old_backups_ignores_non_backup_files() {
        // Arrange: 3 valid backups, plus noise
        let dir = tempfile::tempdir().expect("dir");
        for day in 1..=3 {
            touch(dir.path(), &format!("egopulse-2026060{day}-030000.db"));
        }
        touch(dir.path(), "notes.txt");
        touch(dir.path(), "egopulse-manual.db");
        std::fs::create_dir(dir.path().join("old")).expect("mkdir");

        // Act
        let removed = prune_old_backups(dir.path(), 2, "egopulse").expect("prune");

        // Assert: only the oldest valid backup is removed
        assert_eq!(removed, 1);
        assert!(
            !dir.path().join("egopulse-20260601-030000.db").exists(),
            "oldest valid backup removed"
        );
        assert!(dir.path().join("notes.txt").exists(), "notes preserved");
        assert!(
            dir.path().join("egopulse-manual.db").exists(),
            "manual backup preserved"
        );
        assert!(dir.path().join("old").exists(), "subdir preserved");
    }

    fn backup_config<'a>(interval_days: u32, time: &'a str) -> BackupSchedule<'a> {
        BackupSchedule {
            enabled: true,
            time,
            interval_days,
        }
    }

    fn disabled_config<'a>() -> BackupSchedule<'a> {
        BackupSchedule {
            enabled: false,
            time: "00:00",
            interval_days: 1,
        }
    }

    #[test]
    fn compute_next_backup_run_first_run_returns_today_or_tomorrow() {
        // Arrange
        let config = backup_config(1, "14:00");
        let tz = "Asia/Tokyo";

        // Sub-case (a): now = 13:00 JST → today 14:00 JST is future
        let now_a: DateTime<Utc> = "2026-01-15T04:00:00Z".parse().unwrap();
        // Sub-case (b): now = 15:00 JST → today 14:00 JST passed → tomorrow
        let now_b: DateTime<Utc> = "2026-01-15T06:00:00Z".parse().unwrap();

        // Act
        let next_a = compute_next_backup_run(&config, tz, now_a, None).unwrap();
        let next_b = compute_next_backup_run(&config, tz, now_b, None).unwrap();

        // Assert
        assert_eq!(
            next_a,
            "2026-01-15T05:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert_eq!(
            next_b,
            "2026-01-16T05:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
    }

    #[test]
    fn compute_next_backup_run_with_last_run_uses_interval() {
        // Arrange: 7-day cadence, last run 2026-06-14 03:00 UTC
        let config = backup_config(7, "03:00");
        let tz = "UTC";
        let now: DateTime<Utc> = "2026-06-16T12:00:00Z".parse().unwrap();
        let last_run: DateTime<Utc> = "2026-06-14T03:00:00Z".parse().unwrap();

        // Act
        let next = compute_next_backup_run(&config, tz, now, Some(last_run)).unwrap();

        // Assert: last_run + 7 days = 2026-06-21 03:00 UTC
        assert_eq!(
            next,
            "2026-06-21T03:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
    }

    #[test]
    fn compute_next_backup_run_returns_none_when_disabled() {
        // Arrange
        let config = disabled_config();
        let now: DateTime<Utc> = "2026-06-20T03:00:00Z".parse().unwrap();

        // Act
        let next = compute_next_backup_run(&config, "UTC", now, None);

        // Assert
        assert!(next.is_none());
    }

    #[test]
    fn compute_next_backup_run_returns_none_for_invalid_time_format() {
        // Arrange
        let cfg_25_99 = BackupSchedule {
            time: "25:99",
            ..backup_config(1, "03:00")
        };
        let cfg_abc = BackupSchedule {
            time: "abc",
            ..backup_config(1, "03:00")
        };
        let now: DateTime<Utc> = "2026-06-20T03:00:00Z".parse().unwrap();

        // Act
        let next_25_99 = compute_next_backup_run(&cfg_25_99, "UTC", now, None);
        let next_abc = compute_next_backup_run(&cfg_abc, "UTC", now, None);

        // Assert
        assert!(next_25_99.is_none(), "25:99 should be rejected");
        assert!(next_abc.is_none(), "abc should be rejected");
    }

    #[test]
    fn compute_next_backup_run_resumes_after_long_gap() {
        // Arrange: weekly cadence with a last run 100 days ago.
        let config = backup_config(7, "03:00");
        let tz = "UTC";
        let last_run: DateTime<Utc> = "2026-01-04T03:00:00Z".parse().unwrap();
        let before: DateTime<Utc> = "2026-04-14T02:00:00Z".parse().unwrap();
        let after: DateTime<Utc> = "2026-04-14T04:00:00Z".parse().unwrap();

        // Act
        let next_before = compute_next_backup_run(&config, tz, before, Some(last_run)).unwrap();
        let next_after = compute_next_backup_run(&config, tz, after, Some(last_run)).unwrap();

        // Assert
        assert_eq!(
            next_before,
            "2026-04-14T03:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert_eq!(
            next_after,
            "2026-04-15T03:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
    }

    #[test]
    fn compute_next_backup_run_handles_dst_gap_after_long_gap() {
        // Arrange: last run 100 days ago and the resumed day has a DST gap.
        let config = backup_config(1, "02:30");
        let tz = "America/New_York";
        let last_run: DateTime<Utc> = "2025-11-28T07:30:00Z".parse().unwrap();
        let now: DateTime<Utc> = "2026-03-08T06:00:00Z".parse().unwrap();

        // Act
        let next = compute_next_backup_run(&config, tz, now, Some(last_run)).unwrap();

        // Assert: 03:00 EDT = 07:00 UTC
        assert_eq!(
            next,
            "2026-03-08T07:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
    }

    #[test]
    fn compute_next_backup_run_handles_dst_gap() {
        // Arrange: America/New_York, DST starts 2026-03-08 02:00 EST → 03:00 EDT.
        // Local 02:30 does not exist; should move to 03:00 EDT.
        let config = backup_config(1, "02:30");
        let tz = "America/New_York";
        let now: DateTime<Utc> = "2026-03-08T06:00:00Z".parse().unwrap();

        // Act
        let next = compute_next_backup_run(&config, tz, now, None).unwrap();

        // Assert: 03:00 EDT = 07:00 UTC
        assert_eq!(
            next,
            "2026-03-08T07:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
    }

    #[test]
    fn compute_next_backup_run_handles_dst_fold() {
        // Arrange: America/New_York, DST ends 2026-11-01 02:00 EDT → 01:00 EST.
        // Local 01:30 happens twice; earliest instant wins (01:30 EDT = 05:30 UTC).
        let config = backup_config(1, "01:30");
        let tz = "America/New_York";
        let now: DateTime<Utc> = "2026-11-01T04:00:00Z".parse().unwrap();

        // Act
        let next = compute_next_backup_run(&config, tz, now, None).unwrap();

        // Assert: 01:30 EDT = 05:30 UTC
        assert_eq!(
            next,
            "2026-11-01T05:30:00Z".parse::<DateTime<Utc>>().unwrap()
        );
    }

    fn backup_settings(dest_dir: PathBuf) -> BackupSettings {
        BackupSettings {
            enabled: true,
            dest_dir,
            max_generations: 12,
            tz: "UTC".to_string(),
            now: "2026-06-20T03:00:00Z".parse().unwrap(),
        }
    }

    #[test]
    fn database_new_with_backup_creates_startup_backup_before_migration() {
        // Arrange: create an existing DB, then close it
        let src = tempfile::tempdir().expect("src");
        let db_path = src.path().join("runtime").join("egopulse.db");
        {
            let _db = crate::test_support::open_database(&db_path).expect("seed db");
        }
        let backup_dir = tempfile::tempdir().expect("backup");
        let settings = backup_settings(backup_dir.path().to_path_buf());

        // Act
        let _db = Database::new_with_backup(&db_path, &settings).expect("open with backup");

        // Assert
        let expected = backup_dir.path().join("egopulse-20260620-030000.db");
        assert!(expected.exists(), "startup backup file should exist");
    }

    #[cfg(unix)]
    #[test]
    fn run_startup_backup_creates_file_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        // Arrange
        let src = tempfile::tempdir().expect("src");
        let db_path = src.path().join("runtime").join("egopulse.db");
        {
            let _db = crate::test_support::open_database(&db_path).expect("seed db");
        }
        let backup_dir = tempfile::tempdir().expect("backup");
        let settings = backup_settings(backup_dir.path().to_path_buf());

        // Act
        let outcome = run_startup_backup(&db_path, &settings, "egopulse").expect("backup");

        // Assert
        let mode = std::fs::metadata(&outcome.path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "startup backup must be owner-only");
    }

    #[test]
    fn database_new_with_backup_skips_backup_when_db_file_missing() {
        // Arrange: DB file does not exist (first run)
        let src = tempfile::tempdir().expect("src");
        let db_path = src.path().join("runtime").join("egopulse.db");
        let backup_dir = tempfile::tempdir().expect("backup");
        let settings = backup_settings(backup_dir.path().to_path_buf());

        // Act
        let _db = Database::new_with_backup(&db_path, &settings).expect("open with backup");

        // Assert
        assert!(
            backup_dir.path().read_dir().unwrap().count() == 0,
            "no backup should be created on first run"
        );
    }

    #[test]
    fn database_new_with_backup_aborts_when_startup_backup_fails() {
        // Arrange: existing DB, but dest_dir is a regular file (unwritable as dir)
        let src = tempfile::tempdir().expect("src");
        let db_path = src.path().join("runtime").join("egopulse.db");
        {
            let _db = crate::test_support::open_database(&db_path).expect("seed db");
        }
        let bogus = tempfile::tempdir().expect("bogus");
        let bogus_dest = bogus.path().join("not_a_dir"); // regular file path
        std::fs::write(&bogus_dest, b"blocker").expect("blocker");
        let settings = backup_settings(bogus_dest.clone());

        // Act
        let result = Database::new_with_backup(&db_path, &settings);

        // Startup must abort when the pre-migration backup
        // fails, so an irreversible schema change never runs without a safety net.
        match result {
            Err(error) => assert!(
                matches!(
                    error,
                    egopulse_core::error::StorageError::MigrationBackupFailed { .. }
                ),
                "expected MigrationBackupFailed, got {error}"
            ),
            Ok(_db) => panic!("startup must abort on backup failure, not succeed"),
        }
    }

    #[test]
    fn run_backup_preserves_fts_rowid_mapping_with_rowid_gaps() {
        // Arrange: eligible rows with a deleted middle row leave rowid gaps in
        // every FTS-indexed table.
        let (db, _src_dir) = test_db();
        {
            let conn = db.get_conn().expect("conn");
            for (id, content) in [
                ("msg-a", "alphabackupmsg payload"),
                ("msg-b", "bravobackupmsg payload"),
                ("msg-c", "charliebackupmsg payload"),
            ] {
                conn.execute(
                    "INSERT INTO messages
                        (id, chat_id, sender_id, content, sender_kind, timestamp, message_kind)
                     VALUES (?1, 1, 'alice', ?2, 'user', '2026-01-01T00:00:00Z', 'message')",
                    params![id, content],
                )
                .expect("insert message");
            }
            conn.execute("DELETE FROM messages WHERE id = 'msg-b'", [])
                .expect("delete middle message");

            for (id, title) in [
                ("evt-a", "alphabackupevent title"),
                ("evt-b", "bravobackupevent title"),
                ("evt-c", "charliebackupevent title"),
            ] {
                conn.execute(
                    "INSERT INTO episode_events
                        (id, agent_id, experienced_at, encoded_at, kind, title, body_md,
                         ripple_strength, certainty, sleep_run_id, source_refs_json,
                         created_at, updated_at)
                     VALUES (?1, 'agent-a', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z',
                             'insight', ?2, 'body payload',
                             3, 'stated', 'run-1', NULL,
                             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    params![id, title],
                )
                .expect("insert event");
            }
            conn.execute("DELETE FROM episode_events WHERE id = 'evt-b'", [])
                .expect("delete middle event");

            for (id, period_key, summary) in [
                ("rollup-a", "2026-W01", "alphabackuprollup summary"),
                ("rollup-b", "2026-W02", "bravobackuprollup summary"),
                ("rollup-c", "2026-W03", "charliebackuprollup summary"),
            ] {
                conn.execute(
                    "INSERT INTO episode_rollups
                        (id, agent_id, granularity, period_key, period_start,
                         period_end_exclusive, summary_md, max_ripple, event_count,
                         generated_run_id, created_at, updated_at)
                     VALUES (?1, 'agent-a', 'week', ?2,
                             '2026-01-01T00:00:00Z', '2026-01-08T00:00:00Z', ?3,
                             3, 1, 'run-1',
                             '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                    params![id, period_key, summary],
                )
                .expect("insert rollup");
            }
            conn.execute("DELETE FROM episode_rollups WHERE id = 'rollup-b'", [])
                .expect("delete middle rollup");

            for (sql, label) in [
                ("SELECT rowid FROM messages ORDER BY rowid", "messages"),
                (
                    "SELECT rowid FROM episode_events ORDER BY rowid",
                    "episode_events",
                ),
                (
                    "SELECT rowid FROM episode_rollups ORDER BY rowid",
                    "episode_rollups",
                ),
            ] {
                let rowids: Vec<i64> = conn
                    .prepare(sql)
                    .expect("prepare rowid query")
                    .query_map([], |row| row.get(0))
                    .expect("query rowids")
                    .collect::<Result<Vec<_>, _>>()
                    .expect("collect rowids");
                assert_eq!(rowids, vec![1, 3], "{label} must keep a rowid gap");
            }
        }
        let dest = tempfile::tempdir().expect("dest");
        let now: DateTime<Utc> = "2026-06-20T03:00:00Z".parse().unwrap();

        // Act
        let outcome = run_backup(&db, dest.path(), "UTC", now, 1, "egopulse").expect("backup");

        // Assert: FTS searches on the backup join to the right rows.
        assert!(outcome.integrity_ok);
        let backup = Connection::open(&outcome.path).expect("open backup");
        let ids = |sql: &str, query: &str| -> Vec<String> {
            backup
                .prepare(sql)
                .expect("prepare backup fts query")
                .query_map([query], |row| row.get(0))
                .expect("query backup fts")
                .collect::<Result<Vec<_>, _>>()
                .expect("collect backup fts")
        };
        let message_sql = "SELECT m.id FROM messages_fts
             JOIN messages m ON m.rowid = messages_fts.rowid
             WHERE messages_fts MATCH ?1 ORDER BY m.id";
        assert_eq!(ids(message_sql, "alphabackupmsg"), vec!["msg-a"]);
        assert_eq!(ids(message_sql, "charliebackupmsg"), vec!["msg-c"]);
        assert!(ids(message_sql, "bravobackupmsg").is_empty());

        let event_sql = "SELECT e.id FROM episode_events_fts
             JOIN episode_events e ON e.rowid = episode_events_fts.rowid
             WHERE episode_events_fts MATCH ?1 ORDER BY e.id";
        assert_eq!(ids(event_sql, "alphabackupevent"), vec!["evt-a"]);
        assert_eq!(ids(event_sql, "charliebackupevent"), vec!["evt-c"]);
        assert!(ids(event_sql, "bravobackupevent").is_empty());

        let rollup_sql = "SELECT r.id FROM episode_rollups_fts
             JOIN episode_rollups r ON r.rowid = episode_rollups_fts.rowid
             WHERE episode_rollups_fts MATCH ?1 ORDER BY r.id";
        assert_eq!(ids(rollup_sql, "alphabackuprollup"), vec!["rollup-a"]);
        assert_eq!(ids(rollup_sql, "charliebackuprollup"), vec!["rollup-c"]);
        assert!(ids(rollup_sql, "bravobackuprollup").is_empty());

        backup
            .execute_batch(
                "INSERT INTO episode_events_fts(episode_events_fts, rank) VALUES('integrity-check', 1);
                 INSERT INTO episode_rollups_fts(episode_rollups_fts, rank) VALUES('integrity-check', 1);
                 INSERT INTO messages_fts(messages_fts) VALUES('integrity-check');",
            )
            .expect("backup fts integrity check");
    }
}
