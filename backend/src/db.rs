//! SQLite storage (schema + idempotent migrations), shared single connection.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::Result;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Params};
use serde_json::{Map, Value};

/// Data directory: `$DATA_DIR` or `~/.memo`.
pub fn data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("DATA_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    home_dir().join(".memo")
}

pub fn home_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

pub fn db_path() -> PathBuf {
    data_dir().join("memo.db")
}

pub fn recordings_dir() -> PathBuf {
    data_dir().join("recordings")
}

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    fn from_connection(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let db = Db { conn: Arc::new(Mutex::new(conn)) };
        db.init()?;
        Ok(db)
    }

    pub fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn init(&self) -> Result<()> {
        let conn = self.lock();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS meetings (
                id TEXT PRIMARY KEY,
                title TEXT DEFAULT 'Untitled Meeting',
                audio_path TEXT,
                duration_seconds INTEGER DEFAULT 0,
                created_at DATETIME,
                status TEXT DEFAULT 'processing'
            );
            CREATE TABLE IF NOT EXISTS transcript_segments (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                meeting_id TEXT,
                speaker TEXT DEFAULT 'Speaker A',
                start_time REAL,
                end_time REAL,
                text TEXT,
                version INTEGER DEFAULT 1,
                FOREIGN KEY (meeting_id) REFERENCES meetings(id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS minutes (
                meeting_id TEXT PRIMARY KEY,
                summary TEXT,
                key_points TEXT,
                action_items TEXT,
                next_steps TEXT,
                raw_response TEXT,
                generated_at DATETIME,
                FOREIGN KEY (meeting_id) REFERENCES meetings(id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT
            );",
        )?;
        add_column_if_missing(&conn, "transcript_segments", "version", "INTEGER DEFAULT 1");
        add_column_if_missing(&conn, "meetings", "error_message", "TEXT");
        add_column_if_missing(&conn, "minutes", "language", "TEXT");
        for column in ["topics", "decisions", "key_figures", "open_questions", "detail_level"] {
            add_column_if_missing(&conn, "minutes", column, "TEXT");
        }
        tracing::info!("Database tables initialized");
        Ok(())
    }

    pub fn execute<P: Params>(&self, sql: &str, params: P) -> Result<usize> {
        Ok(self.lock().execute(sql, params)?)
    }

    /// Run a query and return each row as a JSON array of column values.
    pub fn query_rows<P: Params>(&self, sql: &str, params: P) -> Result<Vec<Vec<Value>>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(sql)?;
        let n = stmt.column_count();
        let rows = stmt.query_map(params, |row| {
            (0..n).map(|i| row.get_ref(i).map(value_ref_to_json)).collect::<rusqlite::Result<Vec<_>>>()
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn query_one<P: Params>(&self, sql: &str, params: P) -> Result<Option<Vec<Value>>> {
        Ok(self.query_rows(sql, params)?.into_iter().next())
    }

    /// All settings as a key → value map.
    pub fn settings(&self) -> Result<Map<String, Value>> {
        let mut map = Map::new();
        for row in self.query_rows("SELECT key, value FROM settings", [])? {
            if let Some(Value::String(k)) = row.first() {
                map.insert(k.clone(), row.get(1).cloned().unwrap_or(Value::Null));
            }
        }
        Ok(map)
    }

    /// Settings as plain strings (NULL values are skipped).
    pub fn settings_str(&self) -> Result<std::collections::HashMap<String, String>> {
        Ok(self
            .settings()?
            .into_iter()
            .filter_map(|(k, v)| match v {
                Value::String(s) => Some((k, s)),
                Value::Null => None,
                other => Some((k, other.to_string())),
            })
            .collect())
    }

    /// `[speaker]: text` lines for a meeting (optionally restricted to one version).
    pub fn transcript_text(&self, meeting_id: &str, version: Option<i64>) -> Result<String> {
        let rows = match version {
            Some(v) => self.query_rows(
                "SELECT speaker, text FROM transcript_segments WHERE meeting_id = ?1 AND version = ?2 ORDER BY start_time",
                rusqlite::params![meeting_id, v],
            )?,
            None => self.query_rows(
                "SELECT speaker, text FROM transcript_segments WHERE meeting_id = ?1 ORDER BY start_time",
                [meeting_id],
            )?,
        };
        Ok(rows.iter().map(|r| format!("[{}]: {}", py_str(&r[0]), py_str(&r[1]))).collect::<Vec<_>>().join("\n"))
    }

    /// Highest transcript version of a meeting (`None` when it has no segments).
    pub fn latest_transcript_version(&self, meeting_id: &str) -> Option<i64> {
        self.query_one("SELECT MAX(version) FROM transcript_segments WHERE meeting_id = ?1", [meeting_id])
            .ok()
            .flatten()
            .and_then(|r| as_i64(&r[0]))
    }

    pub fn set_meeting_error(&self, meeting_id: &str, message: &str) {
        if let Err(e) = self
            .execute("UPDATE meetings SET status = 'error', error_message = ?1 WHERE id = ?2", [message, meeting_id])
        {
            tracing::error!("Failed to mark meeting {} as error: {}", meeting_id, e);
        }
    }
}

fn add_column_if_missing(conn: &Connection, table: &str, column: &str, col_type: &str) {
    let result = (|| -> rusqlite::Result<()> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let cols = stmt.query_map([], |r| r.get::<_, String>(1))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if !cols.iter().any(|c| c == column) {
            conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} {col_type}"), [])?;
            tracing::info!("Migration: added {} column to {}", column, table);
        }
        Ok(())
    })();
    if let Err(e) = result {
        tracing::warn!("Migration check skipped ({}.{}): {}", table, column, e);
    }
}

fn value_ref_to_json(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::String(String::from_utf8_lossy(b).into_owned()),
    }
}

/// Render a JSON value the way Python's `str()` would for DB values used in text.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

pub fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

pub fn as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok().or_else(|| s.trim().parse::<f64>().ok().map(|f| f as i64)),
        _ => None,
    }
}

/// Current local time in Python `datetime.now().isoformat()` style.
pub fn now_iso() -> String {
    chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.6f").to_string()
}
