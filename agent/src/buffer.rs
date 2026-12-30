//! Local event buffer (CAPTURE_AGENT_CONTEXT.md §5, component 5).
//!
//! Events are appended after merge and redaction (§5: nothing reaches disk
//! unredacted; `append` refuses events not marked `redacted`), read back for upload and for the "recorded today" view, and
//! deleted once the server confirms a batch.
//!
//! TODO(phase 3, §8.3): encrypt at rest with a key held in the OS keychain.

use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};

use crate::schema::{format_ts, parse_ts, EventData, LocalEvent};

#[derive(Debug, thiserror::Error)]
pub enum BufferError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("stored row is corrupt: {0}")]
    Corrupt(String),
    #[error("refusing to store an event that has not been redacted")]
    Unredacted,
}

pub type Result<T> = std::result::Result<T, BufferError>;

/// Row id plus event, as returned for upload.
pub type StoredEvent = (i64, LocalEvent);

pub struct Buffer {
    conn: Connection,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS events (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    source    TEXT    NOT NULL,
    timestamp TEXT    NOT NULL,   -- UTC, ISO 8601 with ms and Z (sorts lexically)
    duration  REAL    NOT NULL CHECK (duration >= 0),
    data      TEXT    NOT NULL,   -- JSON object
    redacted  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS events_ts ON events(timestamp);
";

impl Buffer {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)?;
        conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES ('buffer_schema', '1')",
            [],
        )?;
        Ok(Buffer { conn })
    }

    /// Stable random device id (§6.2): created once, never derived from the
    /// hostname or network.
    pub fn device_id(&self) -> Result<String> {
        if let Some(id) = self.meta("device_id")? {
            return Ok(id);
        }
        let id = uuid::Uuid::new_v4().to_string();
        self.conn.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES ('device_id', ?1)",
            params![id],
        )?;
        // Re-read in case another writer won the race.
        Ok(self.meta("device_id")?.unwrap_or(id))
    }

    /// A value from the `meta` table (e.g. the cached policy).
    pub fn meta_value(&self, key: &str) -> Result<Option<String>> {
        self.meta(key)
    }

    /// Insert or replace a value in the `meta` table.
    pub fn set_meta_value(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// Append events in one transaction.
    pub fn append(&mut self, events: &[LocalEvent]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        if events.iter().any(|e| !e.redacted) {
            return Err(BufferError::Unredacted);
        }
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO events(source, timestamp, duration, data, redacted)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for e in events {
                stmt.execute(params![
                    e.data.source().as_str(),
                    format_ts(&e.timestamp),
                    e.duration,
                    e.data.data_json().to_string(),
                    e.redacted,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Events that start in `[from, to)`, oldest first.
    pub fn events_between(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<LocalEvent>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, source, timestamp, duration, data, redacted FROM events
             WHERE timestamp >= ?1 AND timestamp < ?2 ORDER BY timestamp, id",
        )?;
        let rows = stmt.query_map(params![format_ts(&from), format_ts(&to)], row)?;
        rows.map(|r| r?.map(|(_, e)| e)).collect()
    }

    /// Oldest events first, for upload.
    pub fn oldest(&self, limit: usize) -> Result<Vec<StoredEvent>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, source, timestamp, duration, data, redacted FROM events
             ORDER BY id LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], row)?;
        rows.map(|r| r?).collect()
    }

    /// Delete rows after the server has confirmed them.
    pub fn delete(&mut self, ids: &[i64]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM events WHERE id = ?1")?;
            for id in ids {
                stmt.execute(params![id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn count(&self) -> Result<u64> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, i64>(0))?
            as u64)
    }
}

type RawRow = (i64, String, String, f64, String, bool);

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<StoredEvent>> {
    let raw: RawRow = (
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
    );
    Ok(decode(raw))
}

fn decode((id, source, ts, duration, data, redacted): RawRow) -> Result<StoredEvent> {
    let corrupt = |m: String| BufferError::Corrupt(format!("row {id}: {m}"));
    let timestamp = parse_ts(&ts).map_err(|e| corrupt(e.to_string()))?;
    let json = serde_json::from_str(&data).map_err(|e| corrupt(e.to_string()))?;
    let data = EventData::from_parts(&source, json).map_err(|e| corrupt(e.to_string()))?;
    Ok((
        id,
        LocalEvent {
            timestamp,
            duration,
            data,
            redacted,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{AfkData, AfkStatus, WindowData};
    use chrono::{Duration, TimeZone};

    fn ev(sec: i64, app: &str) -> LocalEvent {
        LocalEvent {
            timestamp: Utc.with_ymd_and_hms(2026, 5, 6, 12, 0, 0).unwrap() + Duration::seconds(sec),
            duration: 1.5,
            data: EventData::Window(WindowData {
                app: app.into(),
                title: "synthetic".into(),
            }),
            redacted: true,
        }
    }

    #[test]
    fn append_and_read_back() {
        let mut b = Buffer::open_in_memory().unwrap();
        let afk = LocalEvent {
            data: EventData::Afk(AfkData {
                status: AfkStatus::Afk,
            }),
            ..ev(5, "x")
        };
        b.append(&[ev(0, "A"), ev(2, "B"), afk.clone()]).unwrap();
        assert_eq!(b.count().unwrap(), 3);
        let from = ev(0, "").timestamp;
        let got = b.events_between(from, from + Duration::seconds(3)).unwrap();
        assert_eq!(got, vec![ev(0, "A"), ev(2, "B")]);
        let all = b.oldest(10).unwrap();
        assert_eq!(all[2].1, afk);
    }

    #[test]
    fn refuses_unredacted_events_and_writes_nothing() {
        let mut b = Buffer::open_in_memory().unwrap();
        let raw = LocalEvent {
            redacted: false,
            ..ev(1, "B")
        };
        assert!(matches!(
            b.append(&[ev(0, "A"), raw]),
            Err(BufferError::Unredacted)
        ));
        assert_eq!(b.count().unwrap(), 0);
    }

    #[test]
    fn delete_removes_only_confirmed_rows() {
        let mut b = Buffer::open_in_memory().unwrap();
        b.append(&[ev(0, "A"), ev(1, "B"), ev(2, "C")]).unwrap();
        let ids: Vec<i64> = b.oldest(2).unwrap().into_iter().map(|(id, _)| id).collect();
        b.delete(&ids).unwrap();
        let rest = b.oldest(10).unwrap();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].1, ev(2, "C"));
    }

    #[test]
    fn device_id_is_stable_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buffer.sqlite3");
        let id = Buffer::open(&path).unwrap().device_id().unwrap();
        assert_eq!(uuid::Uuid::parse_str(&id).unwrap().get_version_num(), 4);
        let again = Buffer::open(&path).unwrap().device_id().unwrap();
        assert_eq!(id, again);
    }

    #[test]
    fn events_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buffer.sqlite3");
        Buffer::open(&path).unwrap().append(&[ev(0, "A")]).unwrap();
        assert_eq!(Buffer::open(&path).unwrap().count().unwrap(), 1);
    }
}
