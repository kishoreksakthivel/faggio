use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::error::FaggioError;
use crate::lang::{RawEdge, RawSymbol};

const MAX_EVENT_LOG_ROWS: i64 = 5_000;

thread_local! {
    static EVENT_SOURCE_STACK: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
}

/// RAII guard setting the active instrumentation source (`"cli"`, `"mcp"`, `"ui"`, `"indexer"`)
/// on the current thread so core functions record accurate caller telemetry without duplication.
pub struct EventSourceGuard {
    _private: (),
}

impl EventSourceGuard {
    pub fn enter(source: &'static str) -> Self {
        EVENT_SOURCE_STACK.with(|stack| stack.borrow_mut().push(source));
        Self { _private: () }
    }
}

impl Drop for EventSourceGuard {
    fn drop(&mut self) {
        EVENT_SOURCE_STACK.with(|stack| {
            let _ = stack.borrow_mut().pop();
        });
    }
}

/// Returns the active event source on the current thread, defaulting to `"cli"`.
pub fn current_event_source() -> &'static str {
    EVENT_SOURCE_STACK.with(|stack| stack.borrow().last().copied().unwrap_or("cli"))
}

/// Input payload for recording an event in SQLite `event_log`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NewEvent {
    pub source: String,
    pub level: String,
    pub event_type: String,
    pub summary: String,
    pub raw_bytes: usize,
    pub served_bytes: usize,
    pub latency_us: u64,
}

/// Persisted row from SQLite `event_log`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventRecord {
    pub id: i64,
    pub ts_unix: i64,
    pub source: String,
    pub level: String,
    pub event_type: String,
    pub summary: String,
    pub raw_bytes: usize,
    pub served_bytes: usize,
    pub latency_us: u64,
}

/// Aggregated token-savings and latency metrics for a single event type.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolTelemetry {
    pub event_type: String,
    pub calls: usize,
    pub total_raw_bytes: usize,
    pub total_served_bytes: usize,
    pub total_raw_tokens: usize,
    pub total_served_tokens: usize,
    pub reduction_pct: f64,
    pub avg_latency_us: f64,
}

/// Cumulative telemetry summary derived from `event_log`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TelemetrySummary {
    pub total_events: usize,
    pub total_raw_bytes: usize,
    pub total_served_bytes: usize,
    pub total_raw_tokens: usize,
    pub total_served_tokens: usize,
    pub overall_reduction_pct: f64,
    pub avg_latency_us: f64,
    pub by_tool: Vec<ToolTelemetry>,
    pub recent_token_events: Vec<EventRecord>,
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

INSERT OR IGNORE INTO meta (key, value) VALUES ('schema_version', '2');

CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY,
    rel_path TEXT NOT NULL UNIQUE,
    xxhash TEXT NOT NULL,
    language TEXT NOT NULL,
    indexed_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS symbols (
    id INTEGER PRIMARY KEY,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    fqn TEXT NOT NULL,
    short_name TEXT NOT NULL,
    kind TEXT NOT NULL,
    signature TEXT NOT NULL,
    start_byte INTEGER NOT NULL,
    end_byte INTEGER NOT NULL,
    start_line INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    effects TEXT NOT NULL DEFAULT '',
    mutates TEXT NOT NULL DEFAULT '',
    transforms TEXT NOT NULL DEFAULT '',
    fan_in INTEGER NOT NULL DEFAULT 0,
    fan_out INTEGER NOT NULL DEFAULT 0,
    is_entrypoint INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_symbols_fqn ON symbols(fqn);
CREATE INDEX IF NOT EXISTS idx_symbols_short_name ON symbols(short_name);
CREATE INDEX IF NOT EXISTS idx_symbols_file_id ON symbols(file_id);
CREATE INDEX IF NOT EXISTS idx_symbols_effects ON symbols(effects) WHERE effects != '';

CREATE TABLE IF NOT EXISTS edges (
    source_id INTEGER NOT NULL REFERENCES symbols(id) ON DELETE CASCADE,
    source_fqn TEXT NOT NULL DEFAULT '',
    target_ref TEXT NOT NULL,
    target_fqn TEXT NOT NULL DEFAULT '',
    edge_type TEXT NOT NULL,
    flow_kind TEXT NOT NULL DEFAULT 'CALLS',
    flow_meta TEXT NOT NULL DEFAULT '',
    confidence INTEGER NOT NULL DEFAULT 100,
    PRIMARY KEY (source_id, target_ref, edge_type)
);

CREATE INDEX IF NOT EXISTS idx_edges_source_id ON edges(source_id);
CREATE INDEX IF NOT EXISTS idx_edges_target_ref ON edges(target_ref);
CREATE INDEX IF NOT EXISTS idx_edges_src_flow ON edges(source_fqn, flow_kind, confidence);
CREATE INDEX IF NOT EXISTS idx_edges_dst_flow ON edges(target_fqn, flow_kind, confidence);

CREATE VIRTUAL TABLE IF NOT EXISTS symbols_fts USING fts5(
    fqn,
    signature,
    content='symbols',
    content_rowid='id',
    tokenize='unicode61'
);

CREATE TRIGGER IF NOT EXISTS symbols_ai AFTER INSERT ON symbols BEGIN
    INSERT INTO symbols_fts(rowid, fqn, signature)
    VALUES (new.id, new.fqn, new.signature);
END;

CREATE TRIGGER IF NOT EXISTS symbols_ad AFTER DELETE ON symbols BEGIN
    INSERT INTO symbols_fts(symbols_fts, rowid, fqn, signature)
    VALUES ('delete', old.id, old.fqn, old.signature);
END;

CREATE TRIGGER IF NOT EXISTS symbols_au AFTER UPDATE OF fqn, signature ON symbols BEGIN
    INSERT INTO symbols_fts(symbols_fts, rowid, fqn, signature)
    VALUES ('delete', old.id, old.fqn, old.signature);
    INSERT INTO symbols_fts(rowid, fqn, signature)
    VALUES (new.id, new.fqn, new.signature);
END;

CREATE TABLE IF NOT EXISTS event_log (
    id INTEGER PRIMARY KEY,
    ts_unix INTEGER NOT NULL,
    source TEXT NOT NULL,
    level TEXT NOT NULL,
    event_type TEXT NOT NULL,
    summary TEXT NOT NULL,
    raw_bytes INTEGER NOT NULL DEFAULT 0,
    served_bytes INTEGER NOT NULL DEFAULT 0,
    latency_us INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_event_log_ts ON event_log(ts_unix DESC);

PRAGMA user_version = 2;
"#;

/// Opens (or creates) the repository graph SQLite database at `db_path`,
/// configuring WAL mode, foreign keys, and idempotently initializing/migrating the v2 schema.
pub fn open_db(db_path: &Path) -> Result<Connection, FaggioError> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut conn = Connection::open(db_path)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )?;

    let has_symbols: bool = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'symbols'",
        [],
        |r| Ok(r.get::<_, i64>(0)? > 0),
    )?;

    if !has_symbols {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(SCHEMA_SQL)?;
        tx.commit()?;
    } else {
        let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if user_version < 2 {
            migrate_v1_to_v2(&mut conn)?;
        }
    }

    Ok(conn)
}

fn load_table_columns(tx: &Transaction<'_>, table: &str) -> Result<HashSet<String>, FaggioError> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = tx.prepare(&pragma)?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    let mut cols = HashSet::new();
    for col in rows {
        cols.insert(col?);
    }
    Ok(cols)
}

fn migrate_v1_to_v2(conn: &mut Connection) -> Result<(), FaggioError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current_ver: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if current_ver >= 2 {
        tx.commit()?;
        return Ok(());
    }

    let symbol_cols = load_table_columns(&tx, "symbols")?;
    for (col, ddl) in [
        ("effects", "ALTER TABLE symbols ADD COLUMN effects TEXT NOT NULL DEFAULT ''"),
        ("mutates", "ALTER TABLE symbols ADD COLUMN mutates TEXT NOT NULL DEFAULT ''"),
        ("transforms", "ALTER TABLE symbols ADD COLUMN transforms TEXT NOT NULL DEFAULT ''"),
        ("fan_in", "ALTER TABLE symbols ADD COLUMN fan_in INTEGER NOT NULL DEFAULT 0"),
        ("fan_out", "ALTER TABLE symbols ADD COLUMN fan_out INTEGER NOT NULL DEFAULT 0"),
        ("is_entrypoint", "ALTER TABLE symbols ADD COLUMN is_entrypoint INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !symbol_cols.contains(col) {
            tx.execute_batch(ddl)?;
        }
    }

    let edge_cols = load_table_columns(&tx, "edges")?;
    for (col, ddl) in [
        ("source_fqn", "ALTER TABLE edges ADD COLUMN source_fqn TEXT NOT NULL DEFAULT ''"),
        ("target_fqn", "ALTER TABLE edges ADD COLUMN target_fqn TEXT NOT NULL DEFAULT ''"),
        ("flow_kind", "ALTER TABLE edges ADD COLUMN flow_kind TEXT NOT NULL DEFAULT 'CALLS'"),
        ("flow_meta", "ALTER TABLE edges ADD COLUMN flow_meta TEXT NOT NULL DEFAULT ''"),
    ] {
        if !edge_cols.contains(col) {
            tx.execute_batch(ddl)?;
        }
    }

    tx.execute_batch(
        "UPDATE edges
         SET source_fqn = COALESCE((SELECT s.fqn FROM symbols s WHERE s.id = edges.source_id), ''),
             target_fqn = target_ref,
             flow_kind = CASE
                 WHEN edge_type != '' THEN edge_type
                 ELSE 'CALLS'
             END
         WHERE source_fqn = '' OR target_fqn = '';

         DROP TRIGGER IF EXISTS symbols_au;
         CREATE TRIGGER symbols_au AFTER UPDATE OF fqn, signature ON symbols BEGIN
             INSERT INTO symbols_fts(symbols_fts, rowid, fqn, signature)
             VALUES ('delete', old.id, old.fqn, old.signature);
             INSERT INTO symbols_fts(rowid, fqn, signature)
             VALUES (new.id, new.fqn, new.signature);
         END;

         CREATE INDEX IF NOT EXISTS idx_edges_src_flow ON edges(source_fqn, flow_kind, confidence);
         CREATE INDEX IF NOT EXISTS idx_edges_dst_flow ON edges(target_fqn, flow_kind, confidence);
         CREATE INDEX IF NOT EXISTS idx_symbols_effects ON symbols(effects) WHERE effects != '';",
    )?;

    run_post_index_pass(&tx)?;
    set_meta(&tx, "schema_version", "2")?;
    tx.execute_batch("PRAGMA user_version = 2;")?;
    tx.commit()?;
    Ok(())
}

/// Executes the post-index SQL pass inside an active transaction:
/// 1. Promotes `CALLS` edges to `MUTATES_PARAM` when `flow_meta` (`arg0`, `arg1`, ...) matches
///    the callee's `mutates` list (and demotes stale `MUTATES_PARAM` edges if callee changed).
/// 2. Computes `fan_in`, `fan_out`, and `is_entrypoint` (`1` for `XML_MAPS_TO` targets).
pub fn run_post_index_pass(tx: &Transaction<'_>) -> Result<(), FaggioError> {
    tx.execute_batch(
        "UPDATE edges
         SET flow_kind = CASE
             WHEN flow_meta != '' AND EXISTS (
                 SELECT 1
                 FROM symbols callee
                 WHERE callee.fqn = edges.target_fqn
                   AND callee.mutates != ''
                   AND (
                       (instr(edges.flow_meta, ',') = 0
                        AND (',' || callee.mutates || ',') LIKE ('%,' || edges.flow_meta || ',%'))
                       OR
                       (instr(edges.flow_meta, ',') > 0 AND EXISTS (
                           WITH RECURSIVE split(tok, rest) AS (
                               SELECT '', edges.flow_meta || ','
                               UNION ALL
                               SELECT substr(rest, 1, instr(rest, ',') - 1),
                                      substr(rest, instr(rest, ',') + 1)
                               FROM split
                               WHERE rest != ''
                           )
                           SELECT 1 FROM split
                           WHERE tok != ''
                             AND (',' || callee.mutates || ',') LIKE ('%,' || tok || ',%')
                       ))
                   )
             ) THEN 'MUTATES_PARAM'
             ELSE 'CALLS'
         END
         WHERE edge_type = 'CALLS'
           AND (flow_kind = 'MUTATES_PARAM' OR (flow_kind = 'CALLS' AND flow_meta != ''));

         UPDATE symbols
         SET
             fan_out = COALESCE((SELECT COUNT(*) FROM edges e WHERE e.source_id = symbols.id), 0),
             fan_in = COALESCE((SELECT COUNT(*) FROM edges e WHERE e.target_fqn = symbols.fqn), 0),
             is_entrypoint = CASE
                 WHEN EXISTS (
                     SELECT 1 FROM edges e
                     WHERE e.target_fqn = symbols.fqn AND e.flow_kind = 'XML_MAPS_TO'
                 ) THEN 1
                 ELSE 0
             END
         WHERE
             fan_out != COALESCE((SELECT COUNT(*) FROM edges e WHERE e.source_id = symbols.id), 0)
             OR fan_in != COALESCE((SELECT COUNT(*) FROM edges e WHERE e.target_fqn = symbols.fqn), 0)
             OR is_entrypoint != CASE
                 WHEN EXISTS (
                     SELECT 1 FROM edges e
                     WHERE e.target_fqn = symbols.fqn AND e.flow_kind = 'XML_MAPS_TO'
                 ) THEN 1
                 ELSE 0
             END;",
    )?;
    Ok(())
}

/// Records an event into `event_log`, bounding the table to the newest 5,000 rows.
/// Non-fatal on read-only or unavailable databases so queries never fail due to telemetry logging.
pub fn record_event(db_path: &Path, event: NewEvent) {
    let _ = try_record_event(db_path, &event);
}

fn try_record_event(db_path: &Path, event: &NewEvent) -> Result<(), FaggioError> {
    let conn = open_db(db_path)?;
    let ts_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    conn.execute(
        "INSERT INTO event_log (ts_unix, source, level, event_type, summary, raw_bytes, served_bytes, latency_us)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            ts_unix,
            event.source,
            event.level,
            event.event_type,
            event.summary,
            event.raw_bytes as i64,
            event.served_bytes as i64,
            event.latency_us as i64,
        ],
    )?;

    conn.execute(
        "DELETE FROM event_log
         WHERE id NOT IN (
             SELECT id FROM event_log ORDER BY id DESC LIMIT ?1
         )",
        [MAX_EVENT_LOG_ROWS],
    )?;

    Ok(())
}

/// Queries recent `event_log` entries ordered newest-first with optional `source` and `level` filters.
pub fn query_events(
    db_path: &Path,
    source: Option<&str>,
    level: Option<&str>,
    limit: usize,
) -> Result<Vec<EventRecord>, FaggioError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let conn = open_db(db_path)?;
    let mut stmt = conn.prepare(
        "SELECT id, ts_unix, source, level, event_type, summary, raw_bytes, served_bytes, latency_us
         FROM event_log
         WHERE (?1 IS NULL OR source = ?1)
           AND (?2 IS NULL OR level = ?2)
         ORDER BY ts_unix DESC, id DESC
         LIMIT ?3",
    )?;
    let rows = stmt.query_map(params![source, level, limit as i64], map_event_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Computes cumulative token-savings and latency metrics from `event_log`.
pub fn load_telemetry_summary(db_path: &Path) -> Result<TelemetrySummary, FaggioError> {
    let conn = open_db(db_path)?;

    let (total_events, total_raw_bytes, total_served_bytes, total_latency_us): (
        i64,
        i64,
        i64,
        i64,
    ) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(raw_bytes), 0), COALESCE(SUM(served_bytes), 0), COALESCE(SUM(latency_us), 0)
         FROM event_log",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;

    let mut stmt = conn.prepare(
        "SELECT event_type, COUNT(*), COALESCE(SUM(raw_bytes), 0), COALESCE(SUM(served_bytes), 0), COALESCE(SUM(latency_us), 0)
         FROM event_log
         GROUP BY event_type
         ORDER BY event_type ASC",
    )?;
    let tool_rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)? as usize,
            r.get::<_, i64>(2)? as usize,
            r.get::<_, i64>(3)? as usize,
            r.get::<_, i64>(4)? as u64,
        ))
    })?;

    let mut grouped: BTreeMap<String, ToolTelemetry> = BTreeMap::new();
    for row in tool_rows {
        let (event_type, calls, raw_b, served_b, sum_lat) = row?;
        let reduction_pct = compute_reduction_pct(raw_b, served_b);
        let avg_latency_us = if calls == 0 {
            0.0
        } else {
            sum_lat as f64 / calls as f64
        };
        grouped.insert(
            event_type.clone(),
            ToolTelemetry {
                event_type,
                calls,
                total_raw_bytes: raw_b,
                total_served_bytes: served_b,
                total_raw_tokens: raw_b / 4,
                total_served_tokens: served_b / 4,
                reduction_pct,
                avg_latency_us,
            },
        );
    }

    let mut recent_stmt = conn.prepare(
        "SELECT id, ts_unix, source, level, event_type, summary, raw_bytes, served_bytes, latency_us
         FROM event_log
         WHERE raw_bytes > 0 OR served_bytes > 0
         ORDER BY ts_unix DESC, id DESC
         LIMIT 25",
    )?;
    let recent_rows = recent_stmt.query_map([], map_event_row)?;
    let mut recent_token_events = Vec::new();
    for row in recent_rows {
        recent_token_events.push(row?);
    }

    let raw_b = total_raw_bytes.max(0) as usize;
    let served_b = total_served_bytes.max(0) as usize;
    let count = total_events.max(0) as usize;

    Ok(TelemetrySummary {
        total_events: count,
        total_raw_bytes: raw_b,
        total_served_bytes: served_b,
        total_raw_tokens: raw_b / 4,
        total_served_tokens: served_b / 4,
        overall_reduction_pct: compute_reduction_pct(raw_b, served_b),
        avg_latency_us: if count == 0 {
            0.0
        } else {
            total_latency_us.max(0) as f64 / count as f64
        },
        by_tool: grouped.into_values().collect(),
        recent_token_events,
    })
}

fn map_event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EventRecord> {
    Ok(EventRecord {
        id: row.get(0)?,
        ts_unix: row.get(1)?,
        source: row.get(2)?,
        level: row.get(3)?,
        event_type: row.get(4)?,
        summary: row.get(5)?,
        raw_bytes: row.get::<_, i64>(6)?.max(0) as usize,
        served_bytes: row.get::<_, i64>(7)?.max(0) as usize,
        latency_us: row.get::<_, i64>(8)?.max(0) as u64,
    })
}

fn compute_reduction_pct(raw_bytes: usize, served_bytes: usize) -> f64 {
    if raw_bytes == 0 {
        0.0
    } else {
        ((raw_bytes as f64 - served_bytes as f64) / raw_bytes as f64) * 100.0
    }
}

/// Reads a value from the `meta` table by key.
pub fn get_meta(conn: &Connection, key: &str) -> Result<Option<String>, FaggioError> {
    let value = conn
        .query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(value)
}

/// Upserts a key/value pair into the `meta` table inside an active transaction.
pub fn set_meta(tx: &Transaction<'_>, key: &str, value: &str) -> Result<(), FaggioError> {
    tx.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Deletes a key from the `meta` table inside an active transaction.
pub fn delete_meta(tx: &Transaction<'_>, key: &str) -> Result<(), FaggioError> {
    tx.execute("DELETE FROM meta WHERE key = ?1", [key])?;
    Ok(())
}

/// Loads all currently indexed `rel_path -> xxhash` entries from `files`.
pub fn load_file_hashes(conn: &Connection) -> Result<HashMap<String, String>, FaggioError> {
    let mut stmt = conn.prepare("SELECT rel_path, xxhash FROM files")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut map = HashMap::new();
    for row in rows {
        let (path, hash) = row?;
        map.insert(path, hash);
    }
    Ok(map)
}

/// Returns `(total_files, total_symbols, total_edges)` stored in the database.
pub fn count_totals(conn: &Connection) -> Result<(usize, usize, usize), FaggioError> {
    let files: i64 = conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
    let symbols: i64 = conn.query_row("SELECT COUNT(*) FROM symbols", [], |r| r.get(0))?;
    let edges: i64 = conn.query_row("SELECT COUNT(*) FROM edges", [], |r| r.get(0))?;
    Ok((files as usize, symbols as usize, edges as usize))
}

/// Sums approximate file byte sizes for a given set of relative paths, or queries total
/// file count if needed (used for telemetry estimates without walking disk repeatedly).
pub fn sum_symbol_span_bytes(conn: &Connection, rel_paths: &[&str]) -> usize {
    let mut total = 0usize;
    let Ok(mut stmt) = conn.prepare(
        "SELECT COALESCE(MAX(s.end_byte), 0)
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE f.rel_path = ?1",
    ) else {
        return 0;
    };
    for rel in rel_paths {
        if let Ok(max_end) = stmt.query_row([*rel], |r| r.get::<_, i64>(0)) {
            total += max_end.max(0) as usize;
        }
    }
    total
}

/// Deletes a file row by `rel_path` (cascading to its symbols/edges and cleaning FTS5).
/// Returns the number of `files` rows removed (`0` or `1`).
pub fn delete_file(tx: &Transaction<'_>, rel_path: &str) -> Result<usize, FaggioError> {
    // Delete symbols explicitly before deleting the file row so `AFTER DELETE` triggers
    // are guaranteed to fire for FTS5 even on SQLite builds where FK cascades bypass triggers.
    tx.execute(
        "DELETE FROM symbols WHERE file_id IN (SELECT id FROM files WHERE rel_path = ?1)",
        [rel_path],
    )?;
    let deleted = tx.execute("DELETE FROM files WHERE rel_path = ?1", [rel_path])?;
    Ok(deleted)
}

/// Replaces any existing graph data for `rel_path` with the newly extracted symbols and edges.
pub fn upsert_file_graph(
    tx: &Transaction<'_>,
    rel_path: &str,
    xxhash: &str,
    language: &str,
    indexed_at: i64,
    symbols: &[RawSymbol],
    edges: &[RawEdge],
) -> Result<(), FaggioError> {
    delete_file(tx, rel_path)?;

    tx.execute(
        "INSERT INTO files (rel_path, xxhash, language, indexed_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![rel_path, xxhash, language, indexed_at],
    )?;
    let file_id = tx.last_insert_rowid();

    let mut fqn_to_id: HashMap<String, i64> = HashMap::with_capacity(symbols.len());
    {
        let mut sym_stmt = tx.prepare_cached(
            "INSERT INTO symbols (
                file_id, fqn, short_name, kind, signature,
                start_byte, end_byte, start_line, end_line,
                effects, mutates, transforms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        )?;

        for sym in symbols {
            sym_stmt.execute(params![
                file_id,
                sym.fqn,
                sym.short_name,
                sym.kind,
                sym.signature,
                sym.start_byte as i64,
                sym.end_byte as i64,
                sym.start_line as i64,
                sym.end_line as i64,
                sym.effects,
                sym.mutates,
                sym.transforms,
            ])?;
            let sym_id = tx.last_insert_rowid();
            fqn_to_id.entry(sym.fqn.clone()).or_insert(sym_id);
        }
    }

    if !edges.is_empty() {
        let mut edge_stmt = tx.prepare_cached(
            "INSERT OR IGNORE INTO edges (
                source_id, source_fqn, target_ref, target_fqn, edge_type, flow_kind, flow_meta, confidence
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for edge in edges {
            if let Some(&source_id) = fqn_to_id.get(&edge.source_fqn) {
                let flow_kind = if edge.flow_kind.is_empty() {
                    edge.edge_type.as_str()
                } else {
                    edge.flow_kind.as_str()
                };
                edge_stmt.execute(params![
                    source_id,
                    edge.source_fqn,
                    edge.target_ref,
                    edge.target_ref,
                    edge.edge_type,
                    flow_kind,
                    edge.flow_meta,
                    edge.confidence,
                ])?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn store_cascade_and_fts5_stay_in_sync_across_upsert_and_delete() {
        let dir = TempDir::new().expect("temp dir");
        let db_path = dir.path().join("graph.db");
        let mut conn = open_db(&db_path).expect("open_db");

        let syms = vec![
            RawSymbol {
                fqn: "com.acme.Widget".to_string(),
                short_name: "Widget".to_string(),
                kind: "class".to_string(),
                signature: "public class Widget".to_string(),
                start_byte: 0,
                end_byte: 40,
                start_line: 1,
                end_line: 4,
                effects: String::new(),
                mutates: String::new(),
                transforms: String::new(),
            },
            RawSymbol {
                fqn: "com.acme.Widget.spin".to_string(),
                short_name: "spin".to_string(),
                kind: "method".to_string(),
                signature: "public void spin()".to_string(),
                start_byte: 22,
                end_byte: 38,
                start_line: 2,
                end_line: 3,
                effects: String::new(),
                mutates: String::new(),
                transforms: String::new(),
            },
        ];
        let edges = vec![RawEdge {
            source_fqn: "com.acme.Widget.spin".to_string(),
            target_ref: "com.acme.Motor.start".to_string(),
            edge_type: "CALLS".to_string(),
            flow_kind: "CALLS".to_string(),
            flow_meta: String::new(),
            confidence: 100,
        }];

        {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("tx");
            upsert_file_graph(&tx, "src/Widget.java", "0001", "java", 100, &syms, &edges)
                .expect("upsert");
            tx.commit().expect("commit");
        }

        let matches: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM symbols_fts WHERE symbols_fts MATCH 'Widget'",
                [],
                |r| r.get(0),
            )
            .expect("fts count");
        assert_eq!(matches, 2);

        {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("tx2");
            let deleted = delete_file(&tx, "src/Widget.java").expect("delete_file");
            assert_eq!(deleted, 1);
            tx.commit().expect("commit2");
        }

        assert_eq!(count_totals(&conn).expect("totals"), (0, 0, 0));
        let fts_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM symbols_fts WHERE symbols_fts MATCH 'Widget'",
                [],
                |r| r.get(0),
            )
            .expect("fts after delete");
        assert_eq!(fts_after, 0);
    }

    #[test]
    fn migrates_v1_schema_to_v2_with_indexes_and_post_pass() {
        let dir = TempDir::new().expect("temp dir");
        let db_path = dir.path().join("legacy_v1.db");

        // Build an explicit v1 database (`PRAGMA user_version = 1`) before opening with v2 store::open_db
        {
            let v1_conn = Connection::open(&db_path).expect("open v1 db");
            v1_conn
                .execute_batch(
                    "PRAGMA journal_mode = WAL;
                     PRAGMA foreign_keys = ON;
                     CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                     INSERT INTO meta (key, value) VALUES ('schema_version', '1');
                     CREATE TABLE files (
                         id INTEGER PRIMARY KEY,
                         rel_path TEXT NOT NULL UNIQUE,
                         xxhash TEXT NOT NULL,
                         language TEXT NOT NULL,
                         indexed_at INTEGER NOT NULL
                     );
                     CREATE TABLE symbols (
                         id INTEGER PRIMARY KEY,
                         file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
                         fqn TEXT NOT NULL,
                         short_name TEXT NOT NULL,
                         kind TEXT NOT NULL,
                         signature TEXT NOT NULL,
                         start_byte INTEGER NOT NULL,
                         end_byte INTEGER NOT NULL,
                         start_line INTEGER NOT NULL,
                         end_line INTEGER NOT NULL
                     );
                     CREATE INDEX idx_symbols_fqn ON symbols(fqn);
                     CREATE INDEX idx_symbols_short_name ON symbols(short_name);
                     CREATE INDEX idx_symbols_file_id ON symbols(file_id);
                     CREATE TABLE edges (
                         source_id INTEGER NOT NULL REFERENCES symbols(id) ON DELETE CASCADE,
                         target_ref TEXT NOT NULL,
                         edge_type TEXT NOT NULL,
                         confidence INTEGER NOT NULL DEFAULT 100,
                         PRIMARY KEY (source_id, target_ref, edge_type)
                     );
                     CREATE INDEX idx_edges_source_id ON edges(source_id);
                     CREATE INDEX idx_edges_target_ref ON edges(target_ref);
                     CREATE VIRTUAL TABLE symbols_fts USING fts5(
                         fqn, signature, content='symbols', content_rowid='id', tokenize='unicode61'
                     );
                     CREATE TRIGGER symbols_ai AFTER INSERT ON symbols BEGIN
                         INSERT INTO symbols_fts(rowid, fqn, signature) VALUES (new.id, new.fqn, new.signature);
                     END;
                     CREATE TRIGGER symbols_ad AFTER DELETE ON symbols BEGIN
                         INSERT INTO symbols_fts(symbols_fts, rowid, fqn, signature) VALUES ('delete', old.id, old.fqn, old.signature);
                     END;
                     CREATE TRIGGER symbols_au AFTER UPDATE ON symbols BEGIN
                         INSERT INTO symbols_fts(symbols_fts, rowid, fqn, signature) VALUES ('delete', old.id, old.fqn, old.signature);
                         INSERT INTO symbols_fts(rowid, fqn, signature) VALUES (new.id, new.fqn, new.signature);
                     END;
                     CREATE TABLE event_log (
                         id INTEGER PRIMARY KEY,
                         ts_unix INTEGER NOT NULL,
                         source TEXT NOT NULL,
                         level TEXT NOT NULL,
                         event_type TEXT NOT NULL,
                         summary TEXT NOT NULL,
                         raw_bytes INTEGER NOT NULL DEFAULT 0,
                         served_bytes INTEGER NOT NULL DEFAULT 0,
                         latency_us INTEGER NOT NULL DEFAULT 0
                     );
                     INSERT INTO files (id, rel_path, xxhash, language, indexed_at)
                     VALUES (1, 'web.xml', 'aaaa', 'xml', 1), (2, 'OrderServlet.java', 'bbbb', 'java', 1);
                     INSERT INTO symbols (id, file_id, fqn, short_name, kind, signature, start_byte, end_byte, start_line, end_line)
                     VALUES
                       (10, 1, 'web.xml:OrderServlet:/orders', '/orders', 'xml_endpoint', '<servlet-mapping> /orders', 0, 20, 1, 2),
                       (11, 2, 'com.acme.OrderServlet', 'OrderServlet', 'class', 'public class OrderServlet', 0, 100, 1, 10),
                       (12, 2, 'com.acme.OrderServlet.doPost', 'doPost', 'method', 'public void doPost()', 20, 80, 3, 7);
                     INSERT INTO edges (source_id, target_ref, edge_type, confidence)
                     VALUES
                       (10, 'com.acme.OrderServlet', 'XML_MAPS_TO', 100),
                       (12, 'com.acme.OrderDao.save', 'CALLS', 100);
                     PRAGMA user_version = 1;",
                )
                .expect("seed v1 schema");
        }

        // Open with v2 store::open_db -> triggers transactional v1 -> v2 migration
        let conn = open_db(&db_path).expect("migrate v1 to v2");
        let user_ver: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .expect("user_version");
        assert_eq!(user_ver, 2);
        assert_eq!(get_meta(&conn, "schema_version").unwrap().as_deref(), Some("2"));

        // Verify new columns and computed post-pass metrics on symbols
        let (effects, mutates, transforms, fan_in, fan_out, is_entry): (
            String,
            String,
            String,
            i64,
            i64,
            i64,
        ) = conn
            .query_row(
                "SELECT effects, mutates, transforms, fan_in, fan_out, is_entrypoint
                 FROM symbols WHERE id = 11",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .expect("query migrated symbol");
        assert_eq!(effects, "");
        assert_eq!(mutates, "");
        assert_eq!(transforms, "");
        assert_eq!(fan_in, 1);
        assert_eq!(fan_out, 0);
        assert_eq!(is_entry, 1);

        let do_post_fan_out: i64 = conn
            .query_row("SELECT fan_out FROM symbols WHERE id = 12", [], |r| r.get(0))
            .expect("doPost fan_out");
        assert_eq!(do_post_fan_out, 1);

        // Verify backfilled columns on edges
        let (src_fqn, dst_fqn, flow_kind, flow_meta): (String, String, String, String) = conn
            .query_row(
                "SELECT source_fqn, target_fqn, flow_kind, flow_meta FROM edges WHERE source_id = 10",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .expect("query migrated edge");
        assert_eq!(src_fqn, "web.xml:OrderServlet:/orders");
        assert_eq!(dst_fqn, "com.acme.OrderServlet");
        assert_eq!(flow_kind, "XML_MAPS_TO");
        assert_eq!(flow_meta, "");

        // Verify covering indexes exist
        for idx_name in [
            "idx_edges_src_flow",
            "idx_edges_dst_flow",
            "idx_symbols_effects",
        ] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                    [idx_name],
                    |r| r.get(0),
                )
                .expect("index check");
            assert_eq!(exists, 1, "missing index {idx_name}");
        }

        // Verify FTS5 remains intact and idempotent re-open succeeds
        let fts_hits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM symbols_fts WHERE symbols_fts MATCH 'OrderServlet'",
                [],
                |r| r.get(0),
            )
            .expect("fts after migration");
        assert_eq!(fts_hits, 3);
        drop(conn);

        let conn2 = open_db(&db_path).expect("idempotent open_db");
        let user_ver2: i64 = conn2
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .expect("user_version2");
        assert_eq!(user_ver2, 2);
    }
}
