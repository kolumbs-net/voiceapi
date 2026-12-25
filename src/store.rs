//! SQLite persistence — the single source of truth for all requests and errors.
//! Uses the bundled SQLite (no system libsqlite3 dependency).

use crate::serial::LineEvent;
use rusqlite::{params, Connection, Transaction};
use serde::Serialize;
use std::os::unix::fs::PermissionsExt;

/// One row of the log, shaped exactly like the `log` table so the API view and
/// the database read identically.
#[derive(Serialize)]
pub struct LogRow {
    pub rowid: i64,
    pub ts: String,
    /// `error` or `warn`, or `debug` for what went over the serial line.
    pub severity: String,
    /// The operation that failed; for the serial line `sent` or `received`.
    pub context: Option<String>,
    pub message: String,
    pub req_rowid: Option<i64>,
}

/// How many serial line rows are kept. Errors are never dropped.
const MAX_LINE_ROWS: i64 = 5_000;

/// The log was called `errors` while it held nothing else.
const RENAME_ERRORS: &str = "ALTER TABLE errors RENAME TO log";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS requests (
  rowid         INTEGER PRIMARY KEY,
  ts_received   TEXT NOT NULL,
  ts_responded  TEXT,
  client_addr   TEXT,
  req_id        INTEGER,
  op            TEXT NOT NULL,
  params_json   TEXT,
  ok            INTEGER,
  response_json TEXT,
  error_code    TEXT,
  duration_ms   INTEGER
);
CREATE TABLE IF NOT EXISTS log (
  rowid     INTEGER PRIMARY KEY,
  ts        TEXT NOT NULL,
  severity  TEXT NOT NULL,
  context   TEXT,
  message   TEXT NOT NULL,
  req_rowid INTEGER REFERENCES requests(rowid)
);
CREATE TABLE IF NOT EXISTS config (
  id      INTEGER PRIMARY KEY CHECK (id = 1),
  at_port TEXT,
  pin     TEXT
);
";

/// Modem configuration, persisted so the service comes up unattended.
#[derive(Default)]
pub struct ModemConfig {
    pub at_port: Option<String>,
    pub pin: Option<String>,
}

fn create_tables(conn: &Connection) -> rusqlite::Result<()> {
    if conn.table_exists(None, "errors")? {
        conn.execute_batch(RENAME_ERRORS)?;
    }
    conn.execute_batch(SCHEMA)
}

pub struct Store {
    conn: Connection,
}

impl Store {
    /// Open (creating if needed) the database and apply migrations. The file is
    /// restricted to 0600 because it stores the SIM PIN.
    pub fn open(path: &str) -> Result<Self, String> {
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        create_tables(&conn).map_err(|e| e.to_string())?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("cannot restrict permissions on {path}: {e}"))?;
        Ok(Self { conn })
    }

    /// Current modem configuration (empty if never set).
    pub fn get_config(&self) -> Result<ModemConfig, String> {
        self.conn
            .query_row(
                "SELECT at_port, pin FROM config WHERE id = 1",
                [],
                |r| Ok(ModemConfig { at_port: r.get(0)?, pin: r.get(1)? }),
            )
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(ModemConfig::default()),
                other => Err(other.to_string()),
            })
    }

    /// Update configuration. `None` leaves a field unchanged; `Some("")` clears it.
    pub fn set_config(&self, at_port: Option<&str>, pin: Option<&str>) -> Result<(), String> {
        // Outer Option = "was this field supplied"; inner = the value, where an
        // empty string means "clear it".
        fn norm(v: Option<&str>) -> Option<Option<&str>> {
            v.map(|s| if s.is_empty() { None } else { Some(s) })
        }
        let (at_port, pin) = (norm(at_port), norm(pin));
        self.conn
            .execute(
                "INSERT INTO config (id, at_port, pin) VALUES (1, ?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET
                   at_port = CASE WHEN ?3 THEN ?1 ELSE at_port END,
                   pin     = CASE WHEN ?4 THEN ?2 ELSE pin     END",
                params![
                    at_port.flatten(),
                    pin.flatten(),
                    at_port.is_some(),
                    pin.is_some()
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Record an incoming request; returns its rowid for later completion.
    pub fn insert_request(
        &self,
        ts_received: &str,
        client_addr: &str,
        req_id: Option<i64>,
        op: &str,
        params_json: &str,
    ) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO requests (ts_received, client_addr, req_id, op, params_json)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![ts_received, client_addr, req_id, op, params_json],
            )
            .map_err(|e| e.to_string())?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Complete a previously inserted request with its outcome.
    pub fn finish_request(
        &self,
        rowid: i64,
        ts_responded: &str,
        ok: bool,
        response_json: &str,
        error_code: Option<&str>,
        duration_ms: i64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE requests
                 SET ts_responded = ?2, ok = ?3, response_json = ?4, error_code = ?5, duration_ms = ?6
                 WHERE rowid = ?1",
                params![rowid, ts_responded, ok as i64, response_json, error_code, duration_ms],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Record an error not necessarily tied to a request (e.g. bring-up).
    pub fn record_error(
        &self,
        ts: &str,
        severity: &str,
        context: &str,
        message: &str,
        req_rowid: Option<i64>,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO log (ts, severity, context, message, req_rowid)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![ts, severity, context, message, req_rowid],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Store what went over the serial line during a request, dropping the oldest
    /// such rows.
    pub fn record_line_events(
        &mut self,
        events: &[LineEvent],
        req_rowid: Option<i64>,
    ) -> Result<(), String> {
        let store = |tx: &Transaction| {
            for e in events {
                tx.execute(
                    "INSERT INTO log (ts, severity, context, message, req_rowid)
                     VALUES (?1, 'debug', ?2, ?3, ?4)",
                    params![e.ts, e.direction, e.text, req_rowid],
                )?;
            }
            tx.execute(
                "DELETE FROM log WHERE severity = 'debug' AND rowid <=
                   (SELECT rowid FROM log WHERE severity = 'debug'
                    ORDER BY rowid DESC LIMIT 1 OFFSET ?1)",
                params![MAX_LINE_ROWS],
            )
        };
        let tx = self.conn.transaction().map_err(|e| e.to_string())?;
        store(&tx).map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }

    /// The newest log rows, oldest first; optionally without the serial line,
    /// or of one request.
    pub fn log(
        &self,
        errors_only: bool,
        req_rowid: Option<i64>,
        limit: u32,
    ) -> Result<Vec<LogRow>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT rowid, ts, severity, context, message, req_rowid FROM log
                 WHERE (NOT ?1 OR severity <> 'debug') AND (?2 IS NULL OR req_rowid = ?2)
                 ORDER BY rowid DESC LIMIT ?3",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![errors_only, req_rowid, limit], |r| {
                Ok(LogRow {
                    rowid: r.get(0)?,
                    ts: r.get(1)?,
                    severity: r.get(2)?,
                    context: r.get(3)?,
                    message: r.get(4)?,
                    req_rowid: r.get(5)?,
                })
            })
            .map_err(|e| e.to_string())?;
        let mut rows = rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
        rows.reverse();
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(text: &str) -> LineEvent {
        LineEvent { ts: "t".into(), direction: "sent", text: text.into() }
    }

    fn messages(rows: Vec<LogRow>) -> Vec<String> {
        rows.into_iter().map(|r| r.message).collect()
    }

    fn store() -> Store {
        let conn = Connection::open_in_memory().unwrap();
        create_tables(&conn).unwrap();
        Store { conn }
    }

    #[test]
    fn the_log_is_read_in_order_and_filtered() {
        let mut s = store();
        let first = s.insert_request("t", "", None, "send_sms", "{}").unwrap();
        let second = s.insert_request("t", "", None, "check", "{}").unwrap();
        s.record_line_events(&[event("a"), event("b")], Some(first)).unwrap();
        s.record_error("t", "error", "send_sms", "timeout", Some(first)).unwrap();
        s.record_line_events(&[event("c")], Some(second)).unwrap();
        assert_eq!(messages(s.log(false, None, 9).unwrap()), ["a", "b", "timeout", "c"]);
        assert_eq!(messages(s.log(false, None, 2).unwrap()), ["timeout", "c"]);
        assert_eq!(messages(s.log(false, Some(first), 9).unwrap()), ["a", "b", "timeout"]);
        assert_eq!(messages(s.log(true, None, 9).unwrap()), ["timeout"]);
    }

    #[test]
    fn old_serial_line_rows_are_dropped_but_errors_stay() {
        let mut s = store();
        s.record_error("t", "error", "bringup", "old error", None).unwrap();
        let many: Vec<LineEvent> = (0..MAX_LINE_ROWS + 3).map(|i| event(&i.to_string())).collect();
        s.record_line_events(&many, None).unwrap();
        let rows = messages(s.log(false, None, u32::MAX).unwrap());
        assert_eq!(rows.len() as i64, MAX_LINE_ROWS + 1);
        assert_eq!(rows[..2], ["old error", "3"]);
    }

    #[test]
    fn errors_of_an_older_version_move_into_the_log() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE errors (rowid INTEGER PRIMARY KEY, ts TEXT NOT NULL, severity TEXT NOT NULL,
               context TEXT, message TEXT NOT NULL, req_rowid INTEGER);
             INSERT INTO errors VALUES (9, 't', 'error', 'send_sms', 'kept', 31);",
        )
        .unwrap();
        create_tables(&conn).unwrap();
        create_tables(&conn).unwrap();
        let rows = Store { conn }.log(true, Some(31), 9).unwrap();
        assert_eq!((rows.len(), rows[0].rowid, rows[0].message.as_str()), (1, 9, "kept"));
    }
}
