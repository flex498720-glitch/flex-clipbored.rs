//! Simple, reliable local SQLite storage for FlexClipboard.
//!
//! All clipboard history lives in one internal database (`history.db`). The
//! only JSON files ever read are the legacy files during the one-time
//! migration; every original byte is preserved in `legacy_backup` inside the
//! database before the readable JSON files are removed.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{Local, NaiveDateTime, Utc};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const TIME_FMT: &str = "%Y-%m-%d %H:%M:%S";
pub const MAX_CAPTURE_BYTES: usize = 500_000;

/// Legacy on-disk format: one JSON object per line.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub time: String,
    pub text: String,
}

#[derive(Debug)]
pub enum StorageError {
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
    Invalid(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageError::Sqlite(e) => write!(f, "database error: {e}"),
            StorageError::Io(e) => write!(f, "file error: {e}"),
            StorageError::Invalid(s) => write!(f, "invalid data: {s}"),
        }
    }
}

impl std::error::Error for StorageError {}

impl From<rusqlite::Error> for StorageError {
    fn from(e: rusqlite::Error) -> Self {
        StorageError::Sqlite(e)
    }
}

impl From<std::io::Error> for StorageError {
    fn from(e: std::io::Error) -> Self {
        StorageError::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, StorageError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryRecord {
    pub id: String,
    pub seq: i64,
    pub time: String,
    pub text: String,
    pub source_line: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrityReport {
    pub ok: bool,
    pub integrity_check: String,
    pub entry_count: usize,
    pub change_version: i64,
    pub migration_complete: bool,
}

const SCHEMA_V1: &str = r#"
    CREATE TABLE IF NOT EXISTS entries (
        id TEXT PRIMARY KEY NOT NULL,
        seq INTEGER NOT NULL UNIQUE CHECK (seq > 0),
        time TEXT NOT NULL,
        text TEXT NOT NULL,
        source_line INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS idx_entries_seq ON entries(seq);
    CREATE INDEX IF NOT EXISTS idx_entries_time ON entries(time);

    CREATE TABLE IF NOT EXISTS pins (
        text TEXT PRIMARY KEY NOT NULL
    );

    CREATE TABLE IF NOT EXISTS settings (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        value_json TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS ignore_entries (
        fingerprint TEXT PRIMARY KEY NOT NULL,
        expires_at_ms INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS meta (
        key TEXT PRIMARY KEY NOT NULL,
        value TEXT NOT NULL
    );
    INSERT OR IGNORE INTO meta (key, value) VALUES ('schema_version', '1');
    INSERT OR IGNORE INTO meta (key, value) VALUES ('change_version', '0');
    INSERT OR IGNORE INTO meta (key, value) VALUES ('settings_version', '0');
    INSERT OR IGNORE INTO meta (key, value) VALUES ('migration_complete', '0');

    -- Verbatim raw bytes of legacy JSON files, so nothing is ever discarded.
    CREATE TABLE IF NOT EXISTS legacy_backup (
        file_name TEXT NOT NULL,
        line_no INTEGER NOT NULL,
        raw BLOB NOT NULL,
        PRIMARY KEY (file_name, line_no)
    );

    -- Content-free migration report (counts and status only).
    CREATE TABLE IF NOT EXISTS migration_report (
        key TEXT PRIMARY KEY NOT NULL,
        value TEXT NOT NULL
    );
"#;

pub struct Storage {
    conn: Connection,
}

impl Storage {
    /// Opens the internal database in `dir` (creating it if needed).
    pub fn open(dir: &Path) -> Result<Self> {
        let _ = std::fs::create_dir_all(dir);
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_FULL_MUTEX;
        let conn = Connection::open_with_flags(dir.join("history.db"), flags)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA foreign_keys = ON;
             PRAGMA temp_store = MEMORY;",
        )?;
        conn.execute_batch(SCHEMA_V1)?;
        Ok(Self { conn })
    }

    /// Format of the legacy `time` string, kept verbatim for UI display.
    pub fn now_string() -> String {
        Local::now().format(TIME_FMT).to_string()
    }

    pub fn change_version(&self) -> Result<i64> {
        self.meta_i64("change_version")
    }

    pub fn settings_version(&self) -> Result<i64> {
        self.meta_i64("settings_version")
    }

    fn meta_i64(&self, key: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT CAST(value AS INTEGER) FROM meta WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )?)
    }

    fn get_meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| r.get(0))
            .optional()?)
    }

    /// Runs `f` in an IMMEDIATE transaction (acquiring the write lock up front,
    /// so two processes cannot conflict or lose writes) and bumps the version.
    fn write_tx<T>(&mut self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = f(&tx)?;
        let version: i64 = tx.query_row(
            "SELECT CAST(value AS INTEGER) + 1 FROM meta WHERE key = 'change_version'",
            [],
            |r| r.get(0),
        )?;
        set_meta_tx(&tx, "change_version", &version.to_string())?;
        tx.commit()?;
        Ok(value)
    }

    fn next_seq(tx: &Transaction<'_>) -> Result<i64> {
        Ok(tx.query_row("SELECT COALESCE(MAX(seq), 0) + 1 FROM entries", [], |r| r.get(0))?)
    }

    /// Adds a newly captured clip with a fresh stable UUID. Duplicate text is
    /// allowed (matching current behavior) and gets its own unique ID.
    pub fn insert_entry(&mut self, time: &str, text: &str) -> Result<EntryRecord> {
        if text.len() > MAX_CAPTURE_BYTES {
            return Err(StorageError::Invalid(format!("clip exceeds {MAX_CAPTURE_BYTES} bytes")));
        }
        self.write_tx(|tx| {
            let rec = EntryRecord {
                id: Uuid::new_v4().to_string(),
                seq: Self::next_seq(tx)?,
                time: time.to_string(),
                text: text.to_string(),
                source_line: 0,
            };
            tx.execute(
                "INSERT INTO entries (id, seq, time, text, source_line) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![rec.id, rec.seq, rec.time, rec.text, rec.source_line],
            )?;
            Ok(rec)
        })
    }

    /// All entries in original order (oldest first).
    pub fn list_entries(&self) -> Result<Vec<EntryRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, seq, time, text, source_line FROM entries ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(EntryRecord {
                id: r.get(0)?,
                seq: r.get(1)?,
                time: r.get(2)?,
                text: r.get(3)?,
                source_line: r.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Deletes exactly the specified IDs. Deleting one of two identical clips
    /// leaves the other intact (fixes the old hash-based duplicate deletion bug).
    pub fn delete_entries_by_ids(&mut self, ids: &[String]) -> Result<usize> {
        self.write_tx(|tx| {
            let mut deleted = 0usize;
            for id in ids {
                deleted += tx.execute("DELETE FROM entries WHERE id = ?1", params![id])?;
            }
            Ok(deleted)
        })
    }

    /// "Clear all": keeps pinned clips, matching current behavior.
    pub fn clear_unpinned(&mut self) -> Result<usize> {
        self.write_tx(|tx| {
            Ok(tx.execute("DELETE FROM entries WHERE text NOT IN (SELECT text FROM pins)", [])?)
        })
    }

    /// Applies retention and max_entries atomically; pins and entries with
    /// unparseable timestamps are preserved (matching current behavior).
    pub fn enforce_limits(&mut self, retention_days: u32, max_entries: usize) -> Result<usize> {
        self.write_tx(|tx| {
            let pins = load_pins(tx)?;
            let rows = load_entries_raw(tx)?;
            let cutoff = if retention_days > 0 {
                Some(Local::now().naive_local() - chrono::Duration::days(retention_days as i64))
            } else {
                None
            };
            let mut to_delete: HashSet<String> = HashSet::new();
            let mut unpinned_alive = 0usize;
            for (id, time, text) in &rows {
                if pins.contains(text) {
                    continue;
                }
                let expired = match (cutoff, NaiveDateTime::parse_from_str(time, TIME_FMT).ok()) {
                    (Some(cut), Some(dt)) => dt < cut,
                    _ => false,
                };
                if expired {
                    to_delete.insert(id.clone());
                } else {
                    unpinned_alive += 1;
                }
            }
            let max = max_entries.max(10);
            if unpinned_alive > max {
                let mut excess = unpinned_alive - max;
                for (id, _, text) in &rows {
                    if excess == 0 {
                        break;
                    }
                    if pins.contains(text) || to_delete.contains(id) {
                        continue;
                    }
                    to_delete.insert(id.clone());
                    excess -= 1;
                }
            }
            for id in &to_delete {
                tx.execute("DELETE FROM entries WHERE id = ?1", params![id])?;
            }
            Ok(to_delete.len())
        })
    }

    pub fn list_pins(&self) -> Result<HashSet<String>> {
        let mut stmt = self.conn.prepare("SELECT text FROM pins")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        let mut out = HashSet::new();
        for row in rows {
            out.insert(row?);
        }
        Ok(out)
    }

    /// Pins are keyed by exact text, preserving current semantics for duplicate
    /// text and orphan pins.
    pub fn set_pin(&mut self, text: &str, pinned: bool) -> Result<()> {
        self.write_tx(|tx| {
            if pinned {
                tx.execute("INSERT OR IGNORE INTO pins (text) VALUES (?1)", params![text])?;
            } else {
                tx.execute("DELETE FROM pins WHERE text = ?1", params![text])?;
            }
            Ok(())
        })
    }

    pub fn get_settings_json(&self) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value_json FROM settings WHERE id = 1", [], |r| r.get(0))
            .optional()?)
    }

    pub fn set_settings_json(&mut self, json: &str) -> Result<()> {
        self.write_tx(|tx| {
            tx.execute(
                "INSERT INTO settings (id, value_json) VALUES (1, ?1)
                 ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json",
                params![json],
            )?;
            let v: i64 = tx.query_row(
                "SELECT CAST(value AS INTEGER) + 1 FROM meta WHERE key = 'settings_version'",
                [],
                |r| r.get(0),
            )?;
            set_meta_tx(tx, "settings_version", &v.to_string())
        })
    }

    /// 6-second capture suppression for restoring an old clip (replaces ignore.txt).
    pub fn write_ignore(&mut self, fingerprint: u64, now_ms: u128) -> Result<()> {
        let expires = now_ms.saturating_add(6000) as i64;
        self.write_tx(|tx| {
            tx.execute("DELETE FROM ignore_entries WHERE expires_at_ms < ?1", params![now_ms as i64])?;
            tx.execute(
                "INSERT INTO ignore_entries (fingerprint, expires_at_ms) VALUES (?1, ?2)
                 ON CONFLICT(fingerprint) DO UPDATE SET expires_at_ms = excluded.expires_at_ms",
                params![fingerprint as i64, expires],
            )?;
            Ok(())
        })
    }

    pub fn is_ignored(&self, fingerprint: u64, now_ms: u128) -> Result<bool> {
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT expires_at_ms FROM ignore_entries WHERE fingerprint = ?1",
                params![fingerprint as i64],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.map(|exp| (now_ms as i64) < exp).unwrap_or(false))
    }

    pub fn integrity_check(&self) -> Result<IntegrityReport> {
        let mut problems = Vec::new();
        let mut stmt = self.conn.prepare("PRAGMA integrity_check")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for row in rows {
            let v = row?;
            if !v.eq_ignore_ascii_case("ok") {
                problems.push(v);
            }
        }
        let entry_count: usize =
            self.conn.query_row("SELECT COUNT(*) FROM entries", [], |r| r.get::<_, i64>(0))? as usize;
        let change_version = self.change_version()?;
        let migration_complete = self.get_meta("migration_complete")?.as_deref() == Some("1");
        let integrity_check = if problems.is_empty() {
            "ok".into()
        } else {
            problems.join("; ")
        };
        Ok(IntegrityReport {
            ok: problems.is_empty(),
            integrity_check,
            entry_count,
            change_version,
            migration_complete,
        })
    }

    pub fn migration_report(&self) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare("SELECT key, value FROM migration_report ORDER BY key")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// One-time, idempotent migration from legacy JSON files.
    ///
    /// All raw bytes are preserved in `legacy_backup` inside the database.
    /// Malformed lines are counted and preserved, never silently dropped.
    /// Readable JSON files are removed only after a verified commit.
    pub fn migrate_from_json(&mut self, dir: &Path) -> Result<bool> {
        if self.get_meta("migration_complete")?.as_deref() == Some("1") {
            remove_legacy_files(dir);
            return Ok(false);
        }

        let mut history_bytes = read_if_exists(&dir.join("history.jsonl"))?;
        let mut pins_bytes = read_if_exists(&dir.join("pins.json"))?;
        let mut settings_bytes = read_if_exists(&dir.join("settings.json"))?;
        let mut ignore_bytes = read_if_exists(&dir.join("ignore.txt"))?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Another process may have completed migration while we read the files.
        if get_meta_tx(&tx, "migration_complete")?.as_deref() == Some("1") {
            tx.rollback()?;
            remove_legacy_files(dir);
            return Ok(false);
        }

        let started = Utc::now().to_rfc3339();
        let mut total_lines = 0usize;
        let mut imported = 0usize;
        let mut malformed = 0usize;
        let mut seq = 0i64;

        for (name, bytes) in [
            ("history.jsonl", &history_bytes),
            ("pins.json", &pins_bytes),
            ("settings.json", &settings_bytes),
            ("ignore.txt", &ignore_bytes),
        ] {
            if bytes.is_empty() {
                continue;
            }
            let mut lines: Vec<&[u8]> = bytes.split(|&b| b == b'\n').collect();
            if lines.last() == Some(&&b""[..]) {
                lines.pop(); // trailing newline is not an extra line
            }
            for (i, raw) in lines.into_iter().enumerate() {
                // Preserve the exact line bytes, including any malformed content.
                tx.execute(
                    "INSERT OR IGNORE INTO legacy_backup (file_name, line_no, raw) VALUES (?1, ?2, ?3)",
                    params![name, (i + 1) as i64, raw],
                )?;
            }
        }

        if !history_bytes.is_empty() {
            let text = String::from_utf8_lossy(&history_bytes);
            for (i, line) in text.lines().enumerate() {
                total_lines += 1;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    // Blank lines carry no record but were backed up verbatim.
                    continue;
                }
                match serde_json::from_str::<Entry>(trimmed) {
                    Ok(entry) => {
                        seq += 1;
                        tx.execute(
                            "INSERT INTO entries (id, seq, time, text, source_line) VALUES (?1, ?2, ?3, ?4, ?5)",
                            params![Uuid::new_v4().to_string(), seq, entry.time, entry.text, (i + 1) as i64],
                        )?;
                        imported += 1;
                    }
                    Err(_) => malformed += 1,
                }
            }
        }

        let mut pins_valid = 0usize;
        let mut pins_malformed = 0usize;
        if !pins_bytes.is_empty() {
            match serde_json::from_slice::<Vec<String>>(&pins_bytes) {
                Ok(pins) => {
                    for p in pins {
                        tx.execute("INSERT OR IGNORE INTO pins (text) VALUES (?1)", params![p])?;
                        pins_valid += 1;
                    }
                }
                Err(_) => pins_malformed += 1,
            }
        }

        if !settings_bytes.is_empty() {
            if let Ok(s) = std::str::from_utf8(&settings_bytes) {
                if serde_json::from_str::<serde_json::Value>(s).is_ok() {
                    tx.execute(
                        "INSERT OR REPLACE INTO settings (id, value_json) VALUES (1, ?1)",
                        params![s],
                    )?;
                }
            }
        }

        if !ignore_bytes.is_empty() {
            if let Ok(s) = std::str::from_utf8(&ignore_bytes) {
                let mut it = s.split_whitespace();
                if let (Some(h), Some(t)) = (it.next(), it.next()) {
                    if let (Ok(fp), Ok(ts)) = (h.parse::<u64>(), t.parse::<u128>()) {
                        let expires = ts.saturating_add(6000) as i64;
                        tx.execute(
                            "INSERT OR REPLACE INTO ignore_entries (fingerprint, expires_at_ms) VALUES (?1, ?2)",
                            params![fp as i64, expires],
                        )?;
                    }
                }
            }
        }

        // Verify before committing: no record lost, raw backup complete, DB sound.
        let db_count: usize =
            tx.query_row("SELECT COUNT(*) FROM entries", [], |r| r.get::<_, i64>(0))? as usize;
        let backup_lines: usize = tx.query_row(
            "SELECT COUNT(*) FROM legacy_backup WHERE file_name = 'history.jsonl'",
            [],
            |r| r.get::<_, i64>(0),
        )? as usize;
        if db_count != imported || backup_lines != total_lines {
            return Err(StorageError::Invalid(
                "migration verification failed: count mismatch".into(),
            ));
        }
        let mut problems = Vec::new();
        {
            let mut stmt = tx.prepare("PRAGMA integrity_check")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for row in rows {
                let v = row?;
                if !v.eq_ignore_ascii_case("ok") {
                    problems.push(v);
                }
            }
        }
        if !problems.is_empty() {
            return Err(StorageError::Invalid(format!(
                "migration verification failed: {}",
                problems.join("; ")
            )));
        }

        let finished = Utc::now().to_rfc3339();
        for (k, v) in [
            ("started_at", started.as_str()),
            ("finished_at", finished.as_str()),
            ("history_lines", &total_lines.to_string()),
            ("imported", &imported.to_string()),
            ("malformed", &malformed.to_string()),
            ("pins_valid", &pins_valid.to_string()),
            ("pins_malformed", &pins_malformed.to_string()),
            ("status", "verified"),
        ] {
            tx.execute(
                "INSERT OR REPLACE INTO migration_report (key, value) VALUES (?1, ?2)",
                params![k, v],
            )?;
        }
        set_meta_tx(&tx, "migration_complete", "1")?;
        tx.commit()?;

        // Commit succeeded: readable JSON is no longer needed; every byte is
        // preserved inside history.db's legacy_backup table.
        remove_legacy_files(dir);
        history_bytes.clear();
        pins_bytes.clear();
        settings_bytes.clear();
        ignore_bytes.clear();
        Ok(true)
    }
}

fn get_meta_tx(tx: &Transaction<'_>, key: &str) -> Result<Option<String>> {
    Ok(tx
        .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| r.get(0))
        .optional()?)
}

fn set_meta_tx(tx: &Transaction<'_>, key: &str, value: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn load_pins(tx: &Transaction<'_>) -> Result<HashSet<String>> {
    let mut stmt = tx.prepare("SELECT text FROM pins")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    let mut out = HashSet::new();
    for row in rows {
        out.insert(row?);
    }
    Ok(out)
}

type RawRow = (String, String, String);

fn load_entries_raw(tx: &Transaction<'_>) -> Result<Vec<RawRow>> {
    let mut stmt = tx.prepare("SELECT id, time, text FROM entries ORDER BY seq ASC")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn read_if_exists(path: &PathBuf) -> Result<Vec<u8>> {
    match std::fs::read(path) {
        Ok(b) => Ok(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

fn remove_legacy_files(dir: &Path) {
    for name in ["history.jsonl", "pins.json", "settings.json", "ignore.txt"] {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "flex-clipboard-test-{}-{}",
            name,
            Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn migration_preserves_all_records_and_removes_readable_json() {
        let dir = temp_dir("migration");
        let jsonl = concat!(
            "{\"time\":\"2026-12-22 10:00:00\",\"text\":\"same\"}\n",
            "{bad json line\n",
            "{\"time\":\"2026-12-22 10:00:00\",\"text\":\"same\"}\n",
            "{\"time\":\"2026-12-22 10:00:01\",\"text\":\"other\"}\n",
        );
        fs::write(dir.join("history.jsonl"), jsonl).unwrap();
        fs::write(dir.join("pins.json"), r#"["same"]"#).unwrap();
        fs::write(dir.join("settings.json"), r#"{"max_entries":42}"#).unwrap();

        let mut s = Storage::open(&dir).unwrap();
        assert!(s.migrate_from_json(&dir).unwrap());
        let entries = s.list_entries().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].text, "same");
        assert_eq!(entries[1].text, "same");
        assert_ne!(entries[0].id, entries[1].id, "duplicates need distinct IDs");
        assert_eq!(s.list_pins().unwrap().len(), 1);
        assert_eq!(s.integrity_check().unwrap().ok, true);
        assert!(!dir.join("history.jsonl").exists());
        assert!(!dir.join("pins.json").exists());
        assert!(!dir.join("settings.json").exists());
        let report = s.migration_report().unwrap();
        assert!(report.iter().any(|(k, v)| k == "malformed" && v == "1"));
        assert!(report.iter().any(|(k, v)| k == "imported" && v == "3"));

        // Repeat migration is idempotent and does not duplicate entries.
        assert!(!s.migrate_from_json(&dir).unwrap());
        assert_eq!(s.list_entries().unwrap().len(), 3);
        drop(s);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deleting_one_duplicate_keeps_the_other() {
        let dir = temp_dir("delete-duplicate");
        let mut s = Storage::open(&dir).unwrap();
        let a = s.insert_entry("2026-12-22 10:00:00", "same").unwrap();
        let b = s.insert_entry("2026-12-22 10:00:00", "same").unwrap();
        assert_eq!(s.delete_entries_by_ids(&[a.id]).unwrap(), 1);
        assert_eq!(s.list_entries().unwrap().len(), 1);
        assert_eq!(s.list_entries().unwrap()[0].id, b.id);
        drop(s);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn restart_and_concurrent_connections_do_not_lose_writes() {
        let dir = temp_dir("concurrent");
        let mut a = Storage::open(&dir).unwrap();
        let mut b = Storage::open(&dir).unwrap();
        for i in 0..25 {
            a.insert_entry("2026-12-22 10:00:00", &format!("a{i}")).unwrap();
            b.insert_entry("2026-12-22 10:00:00", &format!("b{i}")).unwrap();
        }
        drop(b);
        drop(a);
        let reopened = Storage::open(&dir).unwrap();
        assert_eq!(reopened.list_entries().unwrap().len(), 50);
        assert!(reopened.integrity_check().unwrap().ok);
        drop(reopened);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn limits_keep_pins_and_clear_unpinned() {
        let dir = temp_dir("limits");
        let mut s = Storage::open(&dir).unwrap();
        s.insert_entry("2020-01-01 00:00:00", "old").unwrap();
        s.insert_entry("2026-12-22 10:00:00", "new").unwrap();
        s.set_pin("old", true).unwrap();
        assert_eq!(s.enforce_limits(30, 10).unwrap(), 0);
        assert_eq!(s.clear_unpinned().unwrap(), 1);
        assert_eq!(s.list_entries().unwrap().len(), 1);
        assert_eq!(s.list_entries().unwrap()[0].text, "old");
        drop(s);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migration_roundtrips_unicode_long_text_and_verbatim_backup() {
        let dir = temp_dir("unicode");
        let long = format!("line1\tline2\n{}", "x".repeat(3000));
        let e1 = Entry { time: "2026-12-22 12:48:58".into(), text: "flex-clipboard-ui ".into() };
        let e2 = Entry { time: "2026-12-22 13:34:02".into(), text: format!("# FLEX Clipboard \u{FFFD} JSON\n{long}") };
        let e3 = Entry { time: "2026-12-22 13:34:03".into(), text: "flex-clipboard-ui ".into() };
        let mut original = String::new();
        for e in [&e1, &e2, &e3] {
            original.push_str(&serde_json::to_string(e).unwrap());
            original.push('\n');
        }
        fs::write(dir.join("history.jsonl"), &original).unwrap();

        let mut s = Storage::open(&dir).unwrap();
        assert!(s.migrate_from_json(&dir).unwrap());
        let entries = s.list_entries().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!((entries[0].time.as_str(), entries[0].text.as_str()), (&e1.time[..], &e1.text[..]));
        assert_eq!((entries[1].time.as_str(), entries[1].text.as_str()), (&e2.time[..], &e2.text[..]));
        assert_eq!((entries[2].time.as_str(), entries[2].text.as_str()), (&e3.time[..], &e3.text[..]));
        assert!(s.integrity_check().unwrap().ok);

        // Every original byte is preserved inside the internal database.
        let mut stmt = s.conn.prepare("SELECT raw FROM legacy_backup WHERE file_name = 'history.jsonl' ORDER BY line_no").unwrap();
        let backed_up: Vec<Vec<u8>> = stmt.query_map([], |r| r.get(0)).unwrap().map(|r| r.unwrap()).collect();
        let mut rejoined = Vec::new();
        for line in backed_up {
            rejoined.extend_from_slice(&line);
            rejoined.push(b'\n');
        }
        assert_eq!(rejoined, original.as_bytes());
        assert!(!dir.join("history.jsonl").exists());
        drop(stmt);
        drop(s);
        fs::remove_dir_all(&dir).unwrap();
    }
}
