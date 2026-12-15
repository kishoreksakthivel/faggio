use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use clap::ValueEnum;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::error::FaggioError;
use crate::index_engine::rel_to_abs;
use crate::lang::LanguageRegistry;
use crate::overlay::{build_hot_overlay, HotOverlay, OverlaySymbol};
use crate::store::{self, current_event_source, NewEvent};

/// A symbol search hit returned by [`search_symbols`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymbolHit {
    pub id: i64,
    pub fqn: String,
    pub short_name: String,
    pub kind: String,
    pub signature: String,
    pub rel_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub is_dirty: bool,
}

/// Summary of an outgoing callee, interface, or dispatch target attached to a [`SymbolSlice`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CalleeSignature {
    pub edge_type: String,
    pub target_ref: String,
    pub resolved_fqn: Option<String>,
    pub signature: Option<String>,
    pub rel_path: Option<String>,
    pub start_line: Option<usize>,
    pub confidence: i32,
}

/// Exact disk byte-slice and optional outgoing target signatures for a symbol.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymbolSlice {
    pub fqn: String,
    pub short_name: String,
    pub kind: String,
    pub signature: String,
    pub rel_path: String,
    pub start_byte: usize,
    pub end_byte: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub source_text: String,
    pub callees: Vec<CalleeSignature>,
    pub is_dirty: bool,
}

/// Traversal direction for impact tracing.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum TraceDirection {
    Up,
    Down,
    Both,
}

impl TraceDirection {
    fn includes_down(self) -> bool {
        matches!(self, Self::Down | Self::Both)
    }

    fn includes_up(self) -> bool {
        matches!(self, Self::Up | Self::Both)
    }
}

/// A single hop discovered by [`trace_impact`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TraceHop {
    pub hop: usize,
    pub direction: String,
    pub source_fqn: String,
    pub target_fqn: String,
    pub target_kind: String,
    pub edge_type: String,
    pub confidence: i32,
    pub rel_path: String,
    pub start_line: usize,
    pub is_dirty: bool,
}

/// Searches indexed symbols via FTS5 `symbols_fts` (falling back to SQL `LIKE` when
/// `query` contains punctuation) and merges real-time dirty symbols from [`HotOverlay`].
pub fn search_symbols(
    repo_root: &Path,
    db_path: &Path,
    custom_ignores: &[String],
    query: &str,
    kind: Option<&str>,
    limit: usize,
) -> Result<Vec<SymbolHit>, FaggioError> {
    let trimmed = query.trim();
    if trimmed.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }

    let started = Instant::now();
    let registry = LanguageRegistry::default();
    let overlay = build_hot_overlay(repo_root, &registry, custom_ignores)?;
    let conn = store::open_db(db_path)?;

    let sql_fetch_limit = limit.saturating_mul(10).max(500);
    let sqlite_hits = query_sqlite_search(&conn, trimmed, kind, sql_fetch_limit)?;

    let mut merged: Vec<SymbolHit> = Vec::new();
    for hit in sqlite_hits {
        if !overlay.shadowed_paths.contains(&hit.rel_path) {
            merged.push(hit);
        }
    }

    let q_lower = trimmed.to_ascii_lowercase();
    let terms: Vec<String> = q_lower
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();

    for (idx, sym) in overlay.symbols.iter().enumerate() {
        if let Some(k) = kind {
            if sym.kind != k {
                continue;
            }
        }
        if overlay_symbol_matches(sym, &q_lower, &terms) {
            merged.push(SymbolHit {
                id: -((idx as i64) + 1),
                fqn: sym.fqn.clone(),
                short_name: sym.short_name.clone(),
                kind: sym.kind.clone(),
                signature: sym.signature.clone(),
                rel_path: sym.rel_path.clone(),
                start_line: sym.start_line,
                end_line: sym.end_line,
                is_dirty: true,
            });
        }
    }

    merged.sort_by(|a, b| {
        let a_exact =
            a.fqn.eq_ignore_ascii_case(trimmed) || a.short_name.eq_ignore_ascii_case(trimmed);
        let b_exact =
            b.fqn.eq_ignore_ascii_case(trimmed) || b.short_name.eq_ignore_ascii_case(trimmed);
        let a_prefix = a.short_name.to_ascii_lowercase().starts_with(&q_lower);
        let b_prefix = b.short_name.to_ascii_lowercase().starts_with(&q_lower);

        b_exact
            .cmp(&a_exact)
            .then(b_prefix.cmp(&a_prefix))
            .then(b.is_dirty.cmp(&a.is_dirty))
            .then(a.fqn.cmp(&b.fqn))
            .then(a.rel_path.cmp(&b.rel_path))
    });
    merged.truncate(limit);

    let mut seen_files: HashSet<&str> = HashSet::new();
    let mut raw_bytes = 0usize;
    let mut served_bytes = 0usize;
    for hit in &merged {
        if seen_files.insert(hit.rel_path.as_str()) {
            if let Ok(meta) = std::fs::metadata(rel_to_abs(repo_root, &hit.rel_path)) {
                raw_bytes += meta.len() as usize;
            }
        }
        served_bytes += hit.fqn.len() + hit.signature.len() + hit.rel_path.len() + 24;
    }

    store::record_event(
        db_path,
        NewEvent {
            source: current_event_source().to_string(),
            level: "info".to_string(),
            event_type: "search".to_string(),
            summary: format!("query={trimmed:?} hits={}", merged.len()),
            raw_bytes: raw_bytes.max(served_bytes),
            served_bytes,
            latency_us: started.elapsed().as_micros() as u64,
        },
    );

    Ok(merged)
}

/// Reads exact `start_byte..end_byte` source slices from disk for `fqn_or_name`
/// across [`HotOverlay`] and non-shadowed SQLite symbols.
pub fn read_symbol(
    repo_root: &Path,
    db_path: &Path,
    custom_ignores: &[String],
    fqn_or_name: &str,
    include_callees: bool,
) -> Result<Vec<SymbolSlice>, FaggioError> {
    let target = fqn_or_name.trim();
    if target.is_empty() {
        return Ok(Vec::new());
    }

    let started = Instant::now();
    let registry = LanguageRegistry::default();
    let overlay = build_hot_overlay(repo_root, &registry, custom_ignores)?;
    let conn = store::open_db(db_path)?;

    let matched = find_matching_symbols(&conn, &overlay, target)?;
    let mut slices = Vec::with_capacity(matched.len());
    let mut file_sizes_counted: HashSet<String> = HashSet::new();
    let mut total_raw_bytes = 0usize;
    let mut total_served_bytes = 0usize;

    for sym in matched {
        let abs_path = rel_to_abs(repo_root, &sym.rel_path);
        let bytes = std::fs::read(&abs_path)?;
        if file_sizes_counted.insert(sym.rel_path.clone()) {
            total_raw_bytes += bytes.len();
        }
        if sym.start_byte > sym.end_byte || sym.end_byte > bytes.len() {
            return Err(FaggioError::GraphError(format!(
                "invalid byte span {}..{} for '{}' in '{}' (len={})",
                sym.start_byte,
                sym.end_byte,
                sym.fqn,
                sym.rel_path,
                bytes.len()
            )));
        }

        let source_text = String::from_utf8(bytes[sym.start_byte..sym.end_byte].to_vec())
            .map_err(|e| {
                FaggioError::InvalidUtf8(format!(
                    "symbol slice '{}' in '{}' is not valid UTF-8: {e}",
                    sym.fqn, sym.rel_path
                ))
            })?;

        let callees = if include_callees {
            resolve_callees_merged(&conn, &overlay, &sym)?
        } else {
            Vec::new()
        };

        total_served_bytes += source_text.len()
            + callees
                .iter()
                .map(|c| {
                    c.signature
                        .as_deref()
                        .unwrap_or(&c.target_ref)
                        .len()
                        + 16
                })
                .sum::<usize>();

        slices.push(SymbolSlice {
            fqn: sym.fqn,
            short_name: sym.short_name,
            kind: sym.kind,
            signature: sym.signature,
            rel_path: sym.rel_path,
            start_byte: sym.start_byte,
            end_byte: sym.end_byte,
            start_line: sym.start_line,
            end_line: sym.end_line,
            source_text,
            callees,
            is_dirty: sym.is_dirty,
        });
    }

    let level = if slices.is_empty() { "warn" } else { "info" };
    store::record_event(
        db_path,
        NewEvent {
            source: current_event_source().to_string(),
            level: level.to_string(),
            event_type: "symbol".to_string(),
            summary: format!(
                "target={target:?} slices={} callees={include_callees}",
                slices.len()
            ),
            raw_bytes: total_raw_bytes,
            served_bytes: total_served_bytes,
            latency_us: started.elapsed().as_micros() as u64,
        },
    );

    Ok(slices)
}

/// Traverses upstream callers/routes/interfaces and/or downstream callees/implementations
/// across the union of [`HotOverlay`] edges and non-shadowed SQLite edges using a cycle-safe,
/// hop-by-hop BFS bounded to `1..=5` hops.
pub fn trace_impact(
    repo_root: &Path,
    db_path: &Path,
    custom_ignores: &[String],
    fqn_or_name: &str,
    direction: TraceDirection,
    max_hops: usize,
) -> Result<Vec<TraceHop>, FaggioError> {
    let target = fqn_or_name.trim();
    if target.is_empty() || max_hops == 0 {
        return Ok(Vec::new());
    }

    let started = Instant::now();
    let registry = LanguageRegistry::default();
    let overlay = build_hot_overlay(repo_root, &registry, custom_ignores)?;
    let conn = store::open_db(db_path)?;
    let hops_limit = max_hops.clamp(1, 5);

    let graph = MergedGraph::build(&conn, &overlay)?;
    let seed_indices = graph.find_seeds(target);
    if seed_indices.is_empty() {
        store::record_event(
            db_path,
            NewEvent {
                source: current_event_source().to_string(),
                level: "warn".to_string(),
                event_type: "trace".to_string(),
                summary: format!("target={target:?} not found"),
                raw_bytes: 0,
                served_bytes: 0,
                latency_us: started.elapsed().as_micros() as u64,
            },
        );
        return Ok(Vec::new());
    }

    let mut hops = Vec::new();
    let mut seen_hops: HashSet<(String, String, String, String, usize)> = HashSet::new();

    if direction.includes_down() {
        run_bfs(
            &graph,
            &seed_indices,
            hops_limit,
            true,
            &mut hops,
            &mut seen_hops,
        );
    }

    if direction.includes_up() {
        run_bfs(
            &graph,
            &seed_indices,
            hops_limit,
            false,
            &mut hops,
            &mut seen_hops,
        );
    }

    hops.sort_by(|a, b| {
        a.direction
            .cmp(&b.direction)
            .then(a.hop.cmp(&b.hop))
            .then(Reverse(a.confidence).cmp(&Reverse(b.confidence)))
            .then(a.target_fqn.cmp(&b.target_fqn))
            .then(a.source_fqn.cmp(&b.source_fqn))
            .then(a.edge_type.cmp(&b.edge_type))
    });

    let mut touched_files: HashSet<&str> = HashSet::new();
    for &idx in &seed_indices {
        touched_files.insert(graph.nodes[idx].rel_path.as_str());
    }
    let mut served_bytes = 0usize;
    for h in &hops {
        touched_files.insert(h.rel_path.as_str());
        served_bytes +=
            h.source_fqn.len() + h.target_fqn.len() + h.edge_type.len() + h.rel_path.len() + 32;
    }
    let mut raw_bytes = 0usize;
    for rel in touched_files {
        if let Ok(meta) = std::fs::metadata(rel_to_abs(repo_root, rel)) {
            raw_bytes += meta.len() as usize;
        }
    }

    store::record_event(
        db_path,
        NewEvent {
            source: current_event_source().to_string(),
            level: "info".to_string(),
            event_type: "trace".to_string(),
            summary: format!(
                "target={target:?} dir={direction:?} max_hops={hops_limit} hops={}",
                hops.len()
            ),
            raw_bytes: raw_bytes.max(served_bytes),
            served_bytes,
            latency_us: started.elapsed().as_micros() as u64,
        },
    );

    Ok(hops)
}

fn overlay_symbol_matches(sym: &OverlaySymbol, q_lower: &str, terms: &[String]) -> bool {
    let fqn_lower = sym.fqn.to_ascii_lowercase();
    let sig_lower = sym.signature.to_ascii_lowercase();
    let short_lower = sym.short_name.to_ascii_lowercase();

    if fqn_lower.contains(q_lower) || sig_lower.contains(q_lower) || short_lower.contains(q_lower) {
        return true;
    }

    if terms.len() > 1 {
        return terms
            .iter()
            .all(|term| fqn_lower.contains(term) || sig_lower.contains(term));
    }

    false
}

fn query_sqlite_search(
    conn: &Connection,
    trimmed: &str,
    kind: Option<&str>,
    limit: usize,
) -> Result<Vec<SymbolHit>, FaggioError> {
    let has_punctuation = !trimmed
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c.is_whitespace());

    if !has_punctuation {
        if let Some(fts_expr) = build_fts5_query(trimmed) {
            let mut stmt = conn.prepare(
                "SELECT s.id, s.fqn, s.short_name, s.kind, s.signature, f.rel_path, s.start_line, s.end_line
                 FROM symbols_fts fts
                 JOIN symbols s ON s.id = fts.rowid
                 JOIN files f ON f.id = s.file_id
                 WHERE symbols_fts MATCH ?1
                   AND (?2 IS NULL OR s.kind = ?2)
                 ORDER BY bm25(symbols_fts), s.fqn
                 LIMIT ?3",
            )?;
            let rows_res = stmt.query_map(params![fts_expr, kind, limit as i64], map_symbol_hit);
            if let Ok(rows) = rows_res {
                let mut hits = Vec::new();
                for row in rows {
                    hits.push(row?);
                }
                return Ok(hits);
            }
        }
    }

    let like_pat = format!("%{}%", escape_like(trimmed));
    let mut stmt = conn.prepare(
        "SELECT s.id, s.fqn, s.short_name, s.kind, s.signature, f.rel_path, s.start_line, s.end_line
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE (s.fqn LIKE ?1 ESCAPE '\\' OR s.short_name LIKE ?1 ESCAPE '\\' OR s.signature LIKE ?1 ESCAPE '\\')
           AND (?2 IS NULL OR s.kind = ?2)
         ORDER BY
           CASE WHEN s.fqn = ?3 OR s.short_name = ?3 THEN 0 ELSE 1 END,
           s.fqn
         LIMIT ?4",
    )?;
    let rows = stmt.query_map(params![like_pat, kind, trimmed, limit as i64], map_symbol_hit)?;
    let mut hits = Vec::new();
    for row in rows {
        hits.push(row?);
    }
    Ok(hits)
}

#[derive(Clone)]
struct ResolvedSymbol {
    sqlite_id: Option<i64>,
    fqn: String,
    short_name: String,
    kind: String,
    signature: String,
    rel_path: String,
    start_byte: usize,
    end_byte: usize,
    start_line: usize,
    end_line: usize,
    is_dirty: bool,
}

impl ResolvedSymbol {
    fn from_overlay(sym: &OverlaySymbol) -> Self {
        Self {
            sqlite_id: None,
            fqn: sym.fqn.clone(),
            short_name: sym.short_name.clone(),
            kind: sym.kind.clone(),
            signature: sym.signature.clone(),
            rel_path: sym.rel_path.clone(),
            start_byte: sym.start_byte,
            end_byte: sym.end_byte,
            start_line: sym.start_line,
            end_line: sym.end_line,
            is_dirty: true,
        }
    }
}

fn find_matching_symbols(
    conn: &Connection,
    overlay: &HotOverlay,
    target: &str,
) -> Result<Vec<ResolvedSymbol>, FaggioError> {
    let base_sql = "SELECT s.id, s.fqn, s.short_name, s.kind, s.signature, f.rel_path,
                           s.start_byte, s.end_byte, s.start_line, s.end_line
                    FROM symbols s
                    JOIN files f ON f.id = s.file_id";

    // Tier 1: exact FQN
    let mut combined: Vec<ResolvedSymbol> = overlay
        .symbols
        .iter()
        .filter(|s| s.fqn == target)
        .map(ResolvedSymbol::from_overlay)
        .collect();
    let mut exact_stmt = conn.prepare(&format!(
        "{base_sql} WHERE s.fqn = ?1 ORDER BY f.rel_path, s.start_byte"
    ))?;
    for row in collect_sqlite_symbols(&mut exact_stmt, [target])? {
        if !overlay.shadowed_paths.contains(&row.rel_path) {
            combined.push(row);
        }
    }
    if !combined.is_empty() {
        combined.sort_by(|a, b| a.rel_path.cmp(&b.rel_path).then(a.start_byte.cmp(&b.start_byte)));
        return Ok(combined);
    }

    // Tier 2: short_name
    let mut short_combined: Vec<ResolvedSymbol> = overlay
        .symbols
        .iter()
        .filter(|s| s.short_name == target)
        .map(ResolvedSymbol::from_overlay)
        .collect();
    let mut short_stmt = conn.prepare(&format!(
        "{base_sql} WHERE s.short_name = ?1 ORDER BY f.rel_path, s.start_byte"
    ))?;
    for row in collect_sqlite_symbols(&mut short_stmt, [target])? {
        if !overlay.shadowed_paths.contains(&row.rel_path) {
            short_combined.push(row);
        }
    }
    if !short_combined.is_empty() {
        short_combined
            .sort_by(|a, b| a.rel_path.cmp(&b.rel_path).then(a.start_byte.cmp(&b.start_byte)));
        return Ok(short_combined);
    }

    // Tier 3: suffix FQN match (e.g. "ClassName.methodName")
    let suffix = format!(".{target}");
    let mut suffix_combined: Vec<ResolvedSymbol> = overlay
        .symbols
        .iter()
        .filter(|s| s.fqn.ends_with(&suffix))
        .map(ResolvedSymbol::from_overlay)
        .collect();
    let suffix_pat = format!("%.{}", escape_like(target));
    let mut suffix_stmt = conn.prepare(&format!(
        "{base_sql} WHERE s.fqn LIKE ?1 ESCAPE '\\' ORDER BY f.rel_path, s.start_byte"
    ))?;
    for row in collect_sqlite_symbols(&mut suffix_stmt, [suffix_pat.as_str()])? {
        if !overlay.shadowed_paths.contains(&row.rel_path) {
            suffix_combined.push(row);
        }
    }
    suffix_combined
        .sort_by(|a, b| a.rel_path.cmp(&b.rel_path).then(a.start_byte.cmp(&b.start_byte)));
    Ok(suffix_combined)
}

fn collect_sqlite_symbols<P: rusqlite::Params>(
    stmt: &mut rusqlite::Statement<'_>,
    params: P,
) -> Result<Vec<ResolvedSymbol>, FaggioError> {
    let rows = stmt.query_map(params, |row| {
        Ok(ResolvedSymbol {
            sqlite_id: Some(row.get(0)?),
            fqn: row.get(1)?,
            short_name: row.get(2)?,
            kind: row.get(3)?,
            signature: row.get(4)?,
            rel_path: row.get(5)?,
            start_byte: row.get::<_, i64>(6)? as usize,
            end_byte: row.get::<_, i64>(7)? as usize,
            start_line: row.get::<_, i64>(8)? as usize,
            end_line: row.get::<_, i64>(9)? as usize,
            is_dirty: false,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn resolve_callees_merged(
    conn: &Connection,
    overlay: &HotOverlay,
    sym: &ResolvedSymbol,
) -> Result<Vec<CalleeSignature>, FaggioError> {
    let mut raw_edges: Vec<(String, String, i32)> = Vec::new();

    if sym.is_dirty {
        for e in &overlay.edges {
            if e.source_fqn == sym.fqn
                && e.source_rel_path == sym.rel_path
                && matches!(e.edge_type.as_str(), "CALLS" | "IMPLEMENTS" | "XML_MAPS_TO")
            {
                raw_edges.push((e.edge_type.clone(), e.target_ref.clone(), e.confidence));
            }
        }
    } else if let Some(sym_id) = sym.sqlite_id {
        let mut stmt = conn.prepare(
            "SELECT edge_type, target_ref, confidence
             FROM edges
             WHERE source_id = ?1
               AND edge_type IN ('CALLS', 'IMPLEMENTS', 'XML_MAPS_TO')",
        )?;
        let rows = stmt.query_map([sym_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i32>(2)?,
            ))
        })?;
        for r in rows {
            raw_edges.push(r?);
        }
    }

    let mut out = Vec::new();
    for (edge_type, target_ref, confidence) in raw_edges {
        let mut targets = lookup_target_signatures(conn, overlay, &edge_type, &target_ref, confidence)?;
        if targets.is_empty() {
            out.push(CalleeSignature {
                edge_type,
                target_ref,
                resolved_fqn: None,
                signature: None,
                rel_path: None,
                start_line: None,
                confidence,
            });
        } else {
            out.append(&mut targets);
        }
    }

    out.sort_by(|a, b| {
        Reverse(a.confidence)
            .cmp(&Reverse(b.confidence))
            .then(a.edge_type.cmp(&b.edge_type))
            .then(a.target_ref.cmp(&b.target_ref))
            .then(a.resolved_fqn.cmp(&b.resolved_fqn))
    });
    Ok(out)
}

fn lookup_target_signatures(
    conn: &Connection,
    overlay: &HotOverlay,
    edge_type: &str,
    target_ref: &str,
    confidence: i32,
) -> Result<Vec<CalleeSignature>, FaggioError> {
    let mut results = Vec::new();

    for sym in &overlay.symbols {
        if sym.fqn == target_ref {
            results.push(CalleeSignature {
                edge_type: edge_type.to_string(),
                target_ref: target_ref.to_string(),
                resolved_fqn: Some(sym.fqn.clone()),
                signature: Some(sym.signature.clone()),
                rel_path: Some(sym.rel_path.clone()),
                start_line: Some(sym.start_line),
                confidence,
            });
        }
    }

    let mut stmt = conn.prepare(
        "SELECT s.fqn, s.signature, f.rel_path, s.start_line
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE s.fqn = ?1",
    )?;
    let rows = stmt.query_map([target_ref], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)? as usize,
        ))
    })?;
    for row in rows {
        let (fqn, sig, rel_path, start_line) = row?;
        if !overlay.shadowed_paths.contains(&rel_path) {
            results.push(CalleeSignature {
                edge_type: edge_type.to_string(),
                target_ref: target_ref.to_string(),
                resolved_fqn: Some(fqn),
                signature: Some(sig),
                rel_path: Some(rel_path),
                start_line: Some(start_line),
                confidence,
            });
        }
    }

    if results.is_empty() && edge_type == "CALLS" && confidence < 100 {
        for sym in &overlay.symbols {
            if sym.short_name == target_ref && matches!(sym.kind.as_str(), "method" | "constructor")
            {
                results.push(CalleeSignature {
                    edge_type: edge_type.to_string(),
                    target_ref: target_ref.to_string(),
                    resolved_fqn: Some(sym.fqn.clone()),
                    signature: Some(sym.signature.clone()),
                    rel_path: Some(sym.rel_path.clone()),
                    start_line: Some(sym.start_line),
                    confidence,
                });
            }
        }

        let mut short_stmt = conn.prepare(
            "SELECT s.fqn, s.signature, f.rel_path, s.start_line
             FROM symbols s
             JOIN files f ON f.id = s.file_id
             WHERE s.short_name = ?1 AND s.kind IN ('method', 'constructor')",
        )?;
        let short_rows = short_stmt.query_map([target_ref], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)? as usize,
            ))
        })?;
        for row in short_rows {
            let (fqn, sig, rel_path, start_line) = row?;
            if !overlay.shadowed_paths.contains(&rel_path) {
                results.push(CalleeSignature {
                    edge_type: edge_type.to_string(),
                    target_ref: target_ref.to_string(),
                    resolved_fqn: Some(fqn),
                    signature: Some(sig),
                    rel_path: Some(rel_path),
                    start_line: Some(start_line),
                    confidence,
                });
            }
        }
    }

    Ok(results)
}

struct GraphNode {
    fqn: String,
    short_name: String,
    kind: String,
    rel_path: String,
    start_line: usize,
    is_dirty: bool,
}

#[derive(Clone)]
struct GraphLink {
    src: usize,
    dst: usize,
    edge_type: String,
    confidence: i32,
    edge_is_dirty: bool,
}

struct MergedGraph {
    nodes: Vec<GraphNode>,
    by_fqn: HashMap<String, Vec<usize>>,
    by_short_name: HashMap<String, Vec<usize>>,
    methods_by_type_fqn: HashMap<String, Vec<usize>>,
    adj_down: Vec<Vec<GraphLink>>,
    adj_up: Vec<Vec<GraphLink>>,
}

impl MergedGraph {
    fn build(conn: &Connection, overlay: &HotOverlay) -> Result<Self, FaggioError> {
        let mut nodes: Vec<GraphNode> = Vec::new();
        let mut sql_id_to_idx: HashMap<i64, usize> = HashMap::new();
        let mut overlay_key_to_idx: HashMap<(String, String), Vec<usize>> = HashMap::new();

        {
            let mut stmt = conn.prepare(
                "SELECT s.id, s.fqn, s.short_name, s.kind, f.rel_path, s.start_line
                 FROM symbols s
                 JOIN files f ON f.id = s.file_id",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)? as usize,
                ))
            })?;
            for row in rows {
                let (sql_id, fqn, short_name, kind, rel_path, start_line) = row?;
                if overlay.shadowed_paths.contains(&rel_path) {
                    continue;
                }
                let idx = nodes.len();
                sql_id_to_idx.insert(sql_id, idx);
                nodes.push(GraphNode {
                    fqn,
                    short_name,
                    kind,
                    rel_path,
                    start_line,
                    is_dirty: false,
                });
            }
        }

        for sym in &overlay.symbols {
            let idx = nodes.len();
            overlay_key_to_idx
                .entry((sym.rel_path.clone(), sym.fqn.clone()))
                .or_default()
                .push(idx);
            nodes.push(GraphNode {
                fqn: sym.fqn.clone(),
                short_name: sym.short_name.clone(),
                kind: sym.kind.clone(),
                rel_path: sym.rel_path.clone(),
                start_line: sym.start_line,
                is_dirty: true,
            });
        }

        let mut by_fqn: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_short_name: HashMap<String, Vec<usize>> = HashMap::new();
        let mut methods_by_type_fqn: HashMap<String, Vec<usize>> = HashMap::new();
        let mut method_by_type_and_name: HashMap<(String, String), Vec<usize>> = HashMap::new();

        for (idx, node) in nodes.iter().enumerate() {
            by_fqn.entry(node.fqn.clone()).or_default().push(idx);
            by_short_name
                .entry(node.short_name.clone())
                .or_default()
                .push(idx);

            if matches!(node.kind.as_str(), "method" | "constructor") {
                if let Some((parent_fqn, _)) = node.fqn.rsplit_once('.') {
                    methods_by_type_fqn
                        .entry(parent_fqn.to_string())
                        .or_default()
                        .push(idx);
                    if node.kind == "method" {
                        method_by_type_and_name
                            .entry((parent_fqn.to_string(), node.short_name.clone()))
                            .or_default()
                            .push(idx);
                    }
                }
            }
        }

        // Collect all active edges (clean SQLite + dirty overlay)
        let mut raw_edges: Vec<(usize, String, String, i32, bool)> = Vec::new();
        {
            let mut stmt = conn.prepare(
                "SELECT source_id, target_ref, edge_type, confidence FROM edges",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i32>(3)?,
                ))
            })?;
            for row in rows {
                let (source_id, target_ref, edge_type, confidence) = row?;
                if let Some(&src_idx) = sql_id_to_idx.get(&source_id) {
                    raw_edges.push((src_idx, target_ref, edge_type, confidence, false));
                }
            }
        }

        for edge in &overlay.edges {
            if let Some(src_indices) =
                overlay_key_to_idx.get(&(edge.source_rel_path.clone(), edge.source_fqn.clone()))
            {
                for &src_idx in src_indices {
                    raw_edges.push((
                        src_idx,
                        edge.target_ref.clone(),
                        edge.edge_type.clone(),
                        edge.confidence,
                        true,
                    ));
                }
            }
        }

        let mut adj_down: Vec<Vec<GraphLink>> = vec![Vec::new(); nodes.len()];
        let mut adj_up: Vec<Vec<GraphLink>> = vec![Vec::new(); nodes.len()];

        let mut add_link = |src: usize, dst: usize, edge_type: &str, confidence: i32, dirty: bool| {
            let link = GraphLink {
                src,
                dst,
                edge_type: edge_type.to_string(),
                confidence,
                edge_is_dirty: dirty,
            };
            adj_down[src].push(link.clone());
            adj_up[dst].push(link);
        };

        for (src_idx, target_ref, edge_type, confidence, edge_is_dirty) in raw_edges {
            // 1. Direct symbol-to-symbol link
            if let Some(targets) = by_fqn.get(&target_ref) {
                for &dst_idx in targets {
                    add_link(src_idx, dst_idx, &edge_type, confidence, edge_is_dirty);
                }
            }

            // 2. Low-confidence unqualified CALLS fallback matching method/constructor short_name
            if edge_type == "CALLS" && confidence < 100 {
                if let Some(targets) = by_short_name.get(&target_ref) {
                    for &dst_idx in targets {
                        if matches!(nodes[dst_idx].kind.as_str(), "method" | "constructor") {
                            add_link(src_idx, dst_idx, &edge_type, confidence, edge_is_dirty);
                        }
                    }
                }
            }

            // 3. web.xml XML_MAPS_TO class target -> entry methods of that class
            if edge_type == "XML_MAPS_TO" {
                if let Some(methods) = methods_by_type_fqn.get(&target_ref) {
                    for &m_idx in methods {
                        add_link(src_idx, m_idx, &edge_type, confidence, edge_is_dirty);
                    }
                }
            }

            // 4. Polymorphic dispatch: interface/superclass method -> implementing/subclass method
            if edge_type == "IMPLEMENTS" || edge_type == "EXTENDS" {
                let impl_type_fqn = &nodes[src_idx].fqn;
                if let Some(iface_methods) = methods_by_type_fqn.get(&target_ref) {
                    for &iface_m_idx in iface_methods {
                        if nodes[iface_m_idx].kind != "method" {
                            continue;
                        }
                        if let Some(impl_methods) = method_by_type_and_name.get(&(
                            impl_type_fqn.clone(),
                            nodes[iface_m_idx].short_name.clone(),
                        )) {
                            for &impl_m_idx in impl_methods {
                                let poly_dirty = edge_is_dirty
                                    || nodes[impl_m_idx].is_dirty
                                    || nodes[iface_m_idx].is_dirty;
                                add_link(
                                    iface_m_idx,
                                    impl_m_idx,
                                    &edge_type,
                                    confidence,
                                    poly_dirty,
                                );
                            }
                        }
                    }
                }
            }
        }

        Ok(Self {
            nodes,
            by_fqn,
            by_short_name,
            methods_by_type_fqn,
            adj_down,
            adj_up,
        })
    }

    fn find_seeds(&self, target: &str) -> Vec<usize> {
        if let Some(exact) = self.by_fqn.get(target) {
            return exact.clone();
        }
        if let Some(short) = self.by_short_name.get(target) {
            return short.clone();
        }
        let suffix = format!(".{target}");
        let mut out = Vec::new();
        for (idx, node) in self.nodes.iter().enumerate() {
            if node.fqn.ends_with(&suffix) {
                out.push(idx);
            }
        }
        out
    }
}

fn run_bfs(
    graph: &MergedGraph,
    seeds: &[usize],
    max_hops: usize,
    is_down: bool,
    out: &mut Vec<TraceHop>,
    seen_hops: &mut HashSet<(String, String, String, String, usize)>,
) {
    let dir_label = if is_down { "down" } else { "up" };
    let mut visited: HashSet<usize> = seeds.iter().copied().collect();
    let mut frontier: Vec<usize> = seeds.to_vec();

    for hop in 1..=max_hops {
        if frontier.is_empty() {
            break;
        }
        let mut next_frontier_set: HashSet<usize> = HashSet::new();
        let mut next_frontier: Vec<usize> = Vec::new();

        for &cur_idx in &frontier {
            let mut step_links: Vec<GraphLink> = if is_down {
                graph.adj_down[cur_idx].clone()
            } else {
                graph.adj_up[cur_idx].clone()
            };

            // When starting downstream trace on a type symbol, also enter its methods/constructors at hop 1.
            if is_down && hop == 1 {
                let cur_node = &graph.nodes[cur_idx];
                if matches!(
                    cur_node.kind.as_str(),
                    "class" | "interface" | "record" | "enum"
                ) {
                    if let Some(methods) = graph.methods_by_type_fqn.get(&cur_node.fqn) {
                        for &m_idx in methods {
                            step_links.push(GraphLink {
                                src: cur_idx,
                                dst: m_idx,
                                edge_type: "MEMBER".to_string(),
                                confidence: 100,
                                edge_is_dirty: cur_node.is_dirty || graph.nodes[m_idx].is_dirty,
                            });
                        }
                    }
                }
            }

            for link in step_links {
                let (from_idx, to_idx) = if is_down {
                    (link.src, link.dst)
                } else {
                    (link.dst, link.src)
                };

                if visited.contains(&to_idx) {
                    continue;
                }

                let from_node = &graph.nodes[from_idx];
                let to_node = &graph.nodes[to_idx];
                let dedup_key = (
                    dir_label.to_string(),
                    from_node.fqn.clone(),
                    to_node.fqn.clone(),
                    link.edge_type.clone(),
                    hop,
                );
                if seen_hops.insert(dedup_key) {
                    out.push(TraceHop {
                        hop,
                        direction: dir_label.to_string(),
                        source_fqn: from_node.fqn.clone(),
                        target_fqn: to_node.fqn.clone(),
                        target_kind: to_node.kind.clone(),
                        edge_type: link.edge_type,
                        confidence: link.confidence,
                        rel_path: to_node.rel_path.clone(),
                        start_line: to_node.start_line,
                        is_dirty: link.edge_is_dirty || to_node.is_dirty,
                    });
                }

                if next_frontier_set.insert(to_idx) {
                    next_frontier.push(to_idx);
                }
            }
        }

        visited.extend(next_frontier.iter().copied());
        frontier = next_frontier;
    }
}

fn map_symbol_hit(row: &rusqlite::Row<'_>) -> rusqlite::Result<SymbolHit> {
    Ok(SymbolHit {
        id: row.get(0)?,
        fqn: row.get(1)?,
        short_name: row.get(2)?,
        kind: row.get(3)?,
        signature: row.get(4)?,
        rel_path: row.get(5)?,
        start_line: row.get::<_, i64>(6)? as usize,
        end_line: row.get::<_, i64>(7)? as usize,
        is_dirty: false,
    })
}

fn build_fts5_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{}\"*", t.replace('"', "")))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}
