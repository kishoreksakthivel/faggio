use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use clap::ValueEnum;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::error::FaggioError;
use crate::index_engine::rel_to_abs;
use crate::lang::LanguageRegistry;
use crate::overlay::{build_hot_overlay_with_head, HotOverlay, OverlaySymbol};
use crate::path_norm::strip_windows_verbatim;
use crate::store::{self, current_event_source, NewEvent};

/// Default minimum confidence threshold (`0..=100`) applied to graph traversal and callee expansion.
pub const DEFAULT_MIN_CONFIDENCE: i32 = 85;

/// Default maximum hits returned by `search_symbols` / `faggio_search`.
pub const DEFAULT_SEARCH_LIMIT: usize = 20;

/// Hard maximum hits configurable for `search_symbols` / `faggio_search`.
pub const MAX_SEARCH_LIMIT: usize = 100;

/// Soft serialized output budget (~12 KB) for `trace`, `symbol` bodies/overloads, and callee lists.
pub const SOFT_OUTPUT_BUDGET_BYTES: usize = 12 * 1024;

/// Maximum prefix size (~10 KB) kept when a single symbol body exceeds [`SOFT_OUTPUT_BUDGET_BYTES`].
const SINGLE_SYMBOL_TRUNCATE_BYTES: usize = 10 * 1024;

const XML_LIFECYCLE_METHODS: &[&str] = &[
    "doGet",
    "doPost",
    "doPut",
    "doDelete",
    "doHead",
    "doOptions",
    "doTrace",
    "service",
    "doFilter",
    "init",
    "destroy",
    "contextInitialized",
    "contextDestroyed",
];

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

fn is_zero(v: &usize) -> bool {
    *v == 0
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
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub effects: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mutates: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub transforms: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub fan_in: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub fan_out: usize,
    pub callees: Vec<CalleeSignature>,
    #[serde(default)]
    pub callees_omitted: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callees_truncation_note: Option<String>,
    #[serde(default)]
    pub truncated: bool,
    pub is_dirty: bool,
}

/// Output of [`search_symbols_with_options`], carrying hits, total count, path diagnostics, and git overlay warnings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SearchResult {
    pub hits: Vec<SymbolHit>,
    #[serde(default)]
    pub total_matches: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_warning: Option<String>,
}

/// Output of [`read_symbol_with_options`], carrying symbol slices, path diagnostics, and git overlay warnings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SymbolReadResult {
    pub slices: Vec<SymbolSlice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_warning: Option<String>,
}

/// Output of [`trace_impact_with_options`], carrying graph hops, budget truncation info, path diagnostics, and git overlay warnings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct TraceResult {
    pub hops: Vec<TraceHop>,
    #[serde(default)]
    pub omitted_edges: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_warning: Option<String>,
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
    search_symbols_with_options(
        repo_root,
        db_path,
        custom_ignores,
        query,
        kind,
        limit,
        None,
    )
    .map(|res| res.hits)
}

/// Searches indexed + dirty symbols with an optional `path_filter`, returning an explicit
/// diagnostic note when the path filter is outside the indexed root or matches zero indexed files.
pub fn search_symbols_with_options(
    repo_root: &Path,
    db_path: &Path,
    custom_ignores: &[String],
    query: &str,
    kind: Option<&str>,
    limit: usize,
    path_filter: Option<&Path>,
) -> Result<SearchResult, FaggioError> {
    let trimmed = query.trim();
    if trimmed.is_empty() || limit == 0 {
        return Ok(SearchResult::default());
    }
    let effective_limit = limit.clamp(1, MAX_SEARCH_LIMIT);

    let started = Instant::now();
    let registry = LanguageRegistry::default();
    let conn = store::open_db(db_path)?;
    let overlay = load_overlay_for_conn(&conn, repo_root, &registry, custom_ignores)?;

    let rel_prefix = match path_filter {
        Some(pf) => match resolve_path_filter(repo_root, &conn, &overlay, pf)? {
            PathFilterResolution::WholeRoot => None,
            PathFilterResolution::Subpath(prefix) => Some(prefix),
            PathFilterResolution::Diagnostic(note) => {
                store::record_event(
                    db_path,
                    NewEvent {
                        source: current_event_source().to_string(),
                        level: "warn".to_string(),
                        event_type: "search".to_string(),
                        summary: format!("query={trimmed:?} path_diag={note}"),
                        raw_bytes: 0,
                        served_bytes: note.len(),
                        latency_us: started.elapsed().as_micros() as u64,
                    },
                );
                return Ok(SearchResult {
                    hits: Vec::new(),
                    total_matches: 0,
                    diagnostic: Some(note),
                    overlay_warning: overlay.overlay_warning,
                });
            }
        },
        None => None,
    };

    let sql_fetch_limit = effective_limit.saturating_mul(10).max(500);
    let sqlite_resp = query_sqlite_search(
        &conn,
        trimmed,
        kind,
        sql_fetch_limit,
        rel_prefix.as_deref(),
        &overlay.shadowed_paths,
    )?;

    let mut merged: Vec<SymbolHit> = Vec::new();
    for hit in sqlite_resp.hits {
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

    let mut overlay_match_count = 0usize;
    for (idx, sym) in overlay.symbols.iter().enumerate() {
        if let Some(ref prefix) = rel_prefix {
            if !matches_rel_prefix(&sym.rel_path, prefix) {
                continue;
            }
        }
        if let Some(k) = kind {
            if sym.kind != k {
                continue;
            }
        }
        if overlay_symbol_matches(sym, &q_lower, &terms) {
            overlay_match_count += 1;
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
        let a_rank = search_match_rank(a, trimmed, &q_lower);
        let b_rank = search_match_rank(b, trimmed, &q_lower);

        a_rank
            .cmp(&b_rank)
            .then(b.is_dirty.cmp(&a.is_dirty))
            .then(a.short_name.len().cmp(&b.short_name.len()))
            .then(a.fqn.cmp(&b.fqn))
            .then(a.rel_path.cmp(&b.rel_path))
    });

    let total_matches = match sqlite_resp.exact_unshadowed_total {
        Some(sql_total) => sql_total.saturating_add(overlay_match_count).max(merged.len()),
        None => merged.len(),
    };
    merged.truncate(effective_limit);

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
            summary: format!("query={trimmed:?} hits={} total={}", merged.len(), total_matches),
            raw_bytes: raw_bytes.max(served_bytes),
            served_bytes,
            latency_us: started.elapsed().as_micros() as u64,
        },
    );

    Ok(SearchResult {
        hits: merged,
        total_matches,
        diagnostic: None,
        overlay_warning: overlay.overlay_warning,
    })
}

/// Reads exact `start_byte..end_byte` source slices from disk for `fqn_or_name`
/// across [`HotOverlay`] and non-shadowed SQLite symbols using [`DEFAULT_MIN_CONFIDENCE`].
pub fn read_symbol(
    repo_root: &Path,
    db_path: &Path,
    custom_ignores: &[String],
    fqn_or_name: &str,
    include_callees: bool,
) -> Result<Vec<SymbolSlice>, FaggioError> {
    read_symbol_with_options(
        repo_root,
        db_path,
        custom_ignores,
        fqn_or_name,
        include_callees,
        DEFAULT_MIN_CONFIDENCE,
        None,
    )
    .map(|res| res.slices)
}

/// Reads exact disk byte slices with configurable `min_confidence` (`0..=100`) for callee
/// expansion, soft ~12 KB callee output budgeting, and optional `path_filter` diagnostics.
pub fn read_symbol_with_options(
    repo_root: &Path,
    db_path: &Path,
    custom_ignores: &[String],
    fqn_or_name: &str,
    include_callees: bool,
    min_confidence: i32,
    path_filter: Option<&Path>,
) -> Result<SymbolReadResult, FaggioError> {
    let target = fqn_or_name.trim();
    if target.is_empty() {
        return Ok(SymbolReadResult::default());
    }

    let started = Instant::now();
    let registry = LanguageRegistry::default();
    let conn = store::open_db(db_path)?;
    let overlay = load_overlay_for_conn(&conn, repo_root, &registry, custom_ignores)?;
    let clamped_min_conf = min_confidence.clamp(0, 100);

    let rel_prefix = match path_filter {
        Some(pf) => match resolve_path_filter(repo_root, &conn, &overlay, pf)? {
            PathFilterResolution::WholeRoot => None,
            PathFilterResolution::Subpath(prefix) => Some(prefix),
            PathFilterResolution::Diagnostic(note) => {
                store::record_event(
                    db_path,
                    NewEvent {
                        source: current_event_source().to_string(),
                        level: "warn".to_string(),
                        event_type: "symbol".to_string(),
                        summary: format!("target={target:?} path_diag={note}"),
                        raw_bytes: 0,
                        served_bytes: note.len(),
                        latency_us: started.elapsed().as_micros() as u64,
                    },
                );
                return Ok(SymbolReadResult {
                    slices: Vec::new(),
                    diagnostic: Some(note),
                    overlay_warning: overlay.overlay_warning,
                });
            }
        },
        None => None,
    };

    let mut matched = find_matching_symbols(&conn, &overlay, target)?;
    if let Some(ref prefix) = rel_prefix {
        matched.retain(|sym| matches_rel_prefix(&sym.rel_path, prefix));
    }
    sort_matched_symbols(&mut matched, target);

    let mut slices = Vec::with_capacity(matched.len());
    let mut file_sizes_counted: HashSet<String> = HashSet::new();
    let mut total_raw_bytes = 0usize;
    let mut total_served_bytes = 0usize;
    let mut used_response_chars = 0usize;
    let mut overload_budget_exceeded = false;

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

        let raw_source = String::from_utf8(bytes[sym.start_byte..sym.end_byte].to_vec())
            .map_err(|e| {
                FaggioError::InvalidUtf8(format!(
                    "symbol slice '{}' in '{}' is not valid UTF-8: {e}",
                    sym.fqn, sym.rel_path
                ))
            })?;

        let behavior_len = sym.effects.len() + sym.mutates.len() + sym.transforms.len() + 32;
        let header_len = sym.fqn.len() + sym.kind.len() + sym.rel_path.len() + behavior_len + 64;
        let is_first = slices.is_empty();
        let (source_text, truncated, expand_callees) = if overload_budget_exceeded {
            (
                format!(
                    "{} // [truncated; read {}:{}-{}]",
                    sym.signature, sym.rel_path, sym.start_line, sym.end_line
                ),
                true,
                false,
            )
        } else if raw_source.len() > SOFT_OUTPUT_BUDGET_BYTES {
            if is_first {
                overload_budget_exceeded = true;
                (
                    truncate_large_symbol_body(
                        &raw_source,
                        &sym.rel_path,
                        sym.start_line,
                        sym.end_line,
                    ),
                    true,
                    include_callees,
                )
            } else {
                overload_budget_exceeded = true;
                (
                    format!(
                        "{} // [truncated; read {}:{}-{}]",
                        sym.signature, sym.rel_path, sym.start_line, sym.end_line
                    ),
                    true,
                    false,
                )
            }
        } else if is_first
            || used_response_chars + header_len + raw_source.len() <= SOFT_OUTPUT_BUDGET_BYTES
        {
            (raw_source, false, include_callees)
        } else {
            overload_budget_exceeded = true;
            (
                format!(
                    "{} // [truncated; read {}:{}-{}]",
                    sym.signature, sym.rel_path, sym.start_line, sym.end_line
                ),
                true,
                false,
            )
        };

        let (callees, callees_omitted, callees_truncation_note) = if expand_callees {
            let remaining_under_mcp_cap =
                15_000usize.saturating_sub(total_served_bytes + header_len + source_text.len());
            let callee_budget = SOFT_OUTPUT_BUDGET_BYTES.min(remaining_under_mcp_cap);
            resolve_callees_merged(&conn, &overlay, &sym, clamped_min_conf, callee_budget)?
        } else {
            (Vec::new(), 0, None)
        };

        let callee_bytes = callees
            .iter()
            .map(|c| format_callee_line(c).len() + 1)
            .sum::<usize>()
            + callees_truncation_note.as_ref().map_or(0, String::len);
        total_served_bytes += source_text.len() + callee_bytes;
        used_response_chars += header_len + source_text.len() + callee_bytes + 1;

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
            effects: sym.effects,
            mutates: sym.mutates,
            transforms: sym.transforms,
            fan_in: sym.fan_in,
            fan_out: sym.fan_out,
            callees,
            callees_omitted,
            callees_truncation_note,
            truncated,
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
                "target={target:?} slices={} callees={include_callees} min_conf={clamped_min_conf}",
                slices.len()
            ),
            raw_bytes: total_raw_bytes,
            served_bytes: total_served_bytes,
            latency_us: started.elapsed().as_micros() as u64,
        },
    );

    Ok(SymbolReadResult {
        slices,
        diagnostic: None,
        overlay_warning: overlay.overlay_warning,
    })
}

/// Traverses upstream callers/routes/interfaces and/or downstream callees/implementations
/// across the union of [`HotOverlay`] edges and non-shadowed SQLite edges using a cycle-safe,
/// hop-by-hop BFS bounded to `1..=5` hops and [`DEFAULT_MIN_CONFIDENCE`].
pub fn trace_impact(
    repo_root: &Path,
    db_path: &Path,
    custom_ignores: &[String],
    fqn_or_name: &str,
    direction: TraceDirection,
    max_hops: usize,
) -> Result<Vec<TraceHop>, FaggioError> {
    trace_impact_with_options(
        repo_root,
        db_path,
        custom_ignores,
        fqn_or_name,
        direction,
        max_hops,
        DEFAULT_MIN_CONFIDENCE,
        None,
    )
    .map(|res| res.hops)
}

/// Traverses impact paths with configurable `min_confidence` (`0..=100`), soft ~12 KB
/// output budget truncation, and optional `path_filter` diagnostics.
#[allow(clippy::too_many_arguments)]
pub fn trace_impact_with_options(
    repo_root: &Path,
    db_path: &Path,
    custom_ignores: &[String],
    fqn_or_name: &str,
    direction: TraceDirection,
    max_hops: usize,
    min_confidence: i32,
    path_filter: Option<&Path>,
) -> Result<TraceResult, FaggioError> {
    let target = fqn_or_name.trim();
    if target.is_empty() || max_hops == 0 {
        return Ok(TraceResult::default());
    }

    let started = Instant::now();
    let registry = LanguageRegistry::default();
    let conn = store::open_db(db_path)?;
    let overlay = load_overlay_for_conn(&conn, repo_root, &registry, custom_ignores)?;
    let hops_limit = max_hops.clamp(1, 5);
    let clamped_min_conf = min_confidence.clamp(0, 100);

    if let Some(pf) = path_filter {
        if let PathFilterResolution::Diagnostic(note) =
            resolve_path_filter(repo_root, &conn, &overlay, pf)?
        {
            store::record_event(
                db_path,
                NewEvent {
                    source: current_event_source().to_string(),
                    level: "warn".to_string(),
                    event_type: "trace".to_string(),
                    summary: format!("target={target:?} path_diag={note}"),
                    raw_bytes: 0,
                    served_bytes: note.len(),
                    latency_us: started.elapsed().as_micros() as u64,
                },
            );
            return Ok(TraceResult {
                hops: Vec::new(),
                omitted_edges: 0,
                truncation_note: None,
                diagnostic: Some(note),
                overlay_warning: overlay.overlay_warning,
            });
        }
    }

    let graph = MergedGraph::build(&conn, &overlay, clamped_min_conf)?;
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
        return Ok(TraceResult {
            overlay_warning: overlay.overlay_warning,
            ..TraceResult::default()
        });
    }

    let (mut hops, omitted_edges) = run_budgeted_bfs(
        &graph,
        &seed_indices,
        direction,
        hops_limit,
        clamped_min_conf,
        SOFT_OUTPUT_BUDGET_BYTES,
    );

    hops.sort_by(|a, b| {
        a.direction
            .cmp(&b.direction)
            .then(a.hop.cmp(&b.hop))
            .then(Reverse(a.confidence).cmp(&Reverse(b.confidence)))
            .then(a.target_fqn.cmp(&b.target_fqn))
            .then(a.source_fqn.cmp(&b.source_fqn))
            .then(a.edge_type.cmp(&b.edge_type))
    });

    let truncation_note = if omitted_edges > 0 {
        let hint = if clamped_min_conf < DEFAULT_MIN_CONFIDENCE {
            format!("pass min_confidence: {DEFAULT_MIN_CONFIDENCE} or hops: 1 to narrow")
        } else if clamped_min_conf < 100 {
            "pass min_confidence: 100 or hops: 1 to narrow".to_string()
        } else {
            "pass hops: 1 or a more specific fqn to narrow".to_string()
        };
        let edge_desc = if clamped_min_conf < DEFAULT_MIN_CONFIDENCE {
            "low-confidence edges"
        } else {
            "edges"
        };
        Some(format!(
            "... [truncated: {omitted_edges} additional {edge_desc} omitted; {hint}]"
        ))
    } else {
        None
    };

    let mut touched_files: HashSet<&str> = HashSet::new();
    for &idx in &seed_indices {
        touched_files.insert(graph.nodes[idx].rel_path.as_str());
    }
    let mut served_bytes = truncation_note.as_ref().map_or(0, String::len);
    for h in &hops {
        touched_files.insert(h.rel_path.as_str());
        served_bytes += format_trace_hop_line(h).len() + 1;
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
                "target={target:?} dir={direction:?} max_hops={hops_limit} min_conf={clamped_min_conf} hops={} omitted={omitted_edges}",
                hops.len()
            ),
            raw_bytes: raw_bytes.max(served_bytes),
            served_bytes,
            latency_us: started.elapsed().as_micros() as u64,
        },
    );

    Ok(TraceResult {
        hops,
        omitted_edges,
        truncation_note,
        diagnostic: None,
        overlay_warning: overlay.overlay_warning,
    })
}

fn load_overlay_for_conn(
    conn: &Connection,
    repo_root: &Path,
    registry: &LanguageRegistry,
    custom_ignores: &[String],
) -> Result<HotOverlay, FaggioError> {
    let indexed_head_sha = store::get_meta(conn, "indexed_head_sha")?
        .or(store::get_meta(conn, "last_indexed_sha")?);
    build_hot_overlay_with_head(
        repo_root,
        registry,
        custom_ignores,
        indexed_head_sha.as_deref(),
    )
}

fn floor_char_boundary(s: &str, max_byte: usize) -> usize {
    let mut idx = max_byte.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn truncate_large_symbol_body(
    raw_source: &str,
    rel_path: &str,
    start_line: usize,
    end_line: usize,
) -> String {
    let max_bytes = SINGLE_SYMBOL_TRUNCATE_BYTES.min(raw_source.len());
    let char_cap = floor_char_boundary(raw_source, max_bytes);
    let prefix = &raw_source[..char_cap];
    let cut = prefix.rfind('\n').unwrap_or(char_cap);
    let kept = raw_source[..cut].trim_end_matches('\r');
    let kept_newlines = kept.bytes().filter(|&b| b == b'\n').count();
    let trunc_line = (start_line + kept_newlines + 1).min(end_line);
    format!(
        "{kept}\n// ... [truncated at line {trunc_line} of {end_line}; read {rel_path}:{trunc_line}-{end_line} for remainder]"
    )
}

fn is_test_rel_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.contains("/test/")
        || lower.starts_with("test/")
        || lower.contains("/tests/")
        || lower.starts_with("tests/")
        || lower.ends_with("test.java")
        || lower.ends_with("tests.java")
}

fn sort_matched_symbols(matched: &mut [ResolvedSymbol], target: &str) {
    matched.sort_by(|a, b| {
        let a_exact_fqn = a.fqn == target;
        let b_exact_fqn = b.fqn == target;
        let a_exact_short = a.short_name == target;
        let b_exact_short = b.short_name == target;
        let a_sig_match = a.signature.contains(target);
        let b_sig_match = b.signature.contains(target);
        let a_is_test = is_test_rel_path(&a.rel_path);
        let b_is_test = is_test_rel_path(&b.rel_path);

        b_exact_fqn
            .cmp(&a_exact_fqn)
            .then(b_exact_short.cmp(&a_exact_short))
            .then(b_sig_match.cmp(&a_sig_match))
            .then(b.is_dirty.cmp(&a.is_dirty))
            .then(a_is_test.cmp(&b_is_test))
            .then(a.rel_path.len().cmp(&b.rel_path.len()))
            .then(a.rel_path.cmp(&b.rel_path))
            .then(a.start_byte.cmp(&b.start_byte))
    });
}

/// Formats a single [`CalleeSignature`] line consistently across MCP, CLI, and budget calculations.
pub fn format_callee_line(c: &CalleeSignature) -> String {
    match (&c.resolved_fqn, &c.signature, &c.rel_path, c.start_line) {
        (Some(rfqn), Some(sig), Some(rel), Some(line)) => {
            format!(
                "  [{} conf={}] {} ({}:{}) :: {}",
                c.edge_type, c.confidence, rfqn, rel, line, sig
            )
        }
        _ => {
            format!("  [{} conf={}] {}", c.edge_type, c.confidence, c.target_ref)
        }
    }
}

/// Formats a single [`TraceHop`] line consistently across MCP, CLI, and budget calculations.
pub fn format_trace_hop_line(hop: &TraceHop) -> String {
    let dirty = if hop.is_dirty { " [dirty]" } else { "" };
    format!(
        "[hop {} {} | {} conf={}]{dirty} {} -> {} [{}] ({}:{})",
        hop.hop,
        hop.direction,
        hop.edge_type,
        hop.confidence,
        hop.source_fqn,
        hop.target_fqn,
        hop.target_kind,
        hop.rel_path,
        hop.start_line
    )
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

enum PathFilterResolution {
    WholeRoot,
    Subpath(String),
    Diagnostic(String),
}

fn resolve_path_filter(
    repo_root: &Path,
    conn: &Connection,
    overlay: &HotOverlay,
    path_filter: &Path,
) -> Result<PathFilterResolution, FaggioError> {
    let raw_str = path_filter.to_string_lossy();
    let trimmed = raw_str.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Ok(PathFilterResolution::WholeRoot);
    }

    let norm_root = if repo_root.exists() {
        strip_windows_verbatim(std::fs::canonicalize(repo_root)?)
    } else {
        lexical_normalize(repo_root)
    };

    let resolved = if path_filter.is_absolute() {
        if path_filter.exists() {
            strip_windows_verbatim(std::fs::canonicalize(path_filter)?)
        } else {
            lexical_normalize(path_filter)
        }
    } else {
        let under_root = repo_root.join(path_filter);
        if under_root.exists() {
            strip_windows_verbatim(std::fs::canonicalize(&under_root)?)
        } else if path_filter.exists() {
            strip_windows_verbatim(std::fs::canonicalize(path_filter)?)
        } else {
            lexical_normalize(&under_root)
        }
    };

    let rel = match resolved.strip_prefix(&norm_root) {
        Ok(r) => r,
        Err(_) => {
            return Ok(PathFilterResolution::Diagnostic(format!(
                "Note: path '{}' is not under the indexed root ({}); no symbols indexed here",
                trimmed,
                norm_root.display()
            )));
        }
    };

    if rel.as_os_str().is_empty() {
        return Ok(PathFilterResolution::WholeRoot);
    }

    let rel_unix = rel
        .to_string_lossy()
        .replace('\\', "/")
        .trim_matches('/')
        .to_string();
    if rel_unix.is_empty() {
        return Ok(PathFilterResolution::WholeRoot);
    }

    if count_indexed_files_under(conn, overlay, &rel_unix)? == 0 {
        return Ok(PathFilterResolution::Diagnostic(format!(
            "Note: path '{}' matched 0 indexed files under the indexed root ({}); no symbols indexed here",
            trimmed,
            norm_root.display()
        )));
    }

    Ok(PathFilterResolution::Subpath(rel_unix))
}

fn count_indexed_files_under(
    conn: &Connection,
    overlay: &HotOverlay,
    rel_prefix: &str,
) -> Result<usize, FaggioError> {
    let prefix_pat = format!("{}/%", escape_like(rel_prefix));
    let mut stmt = conn.prepare(
        "SELECT rel_path FROM files WHERE rel_path = ?1 OR rel_path LIKE ?2 ESCAPE '\\'",
    )?;
    let rows = stmt.query_map(params![rel_prefix, prefix_pat], |row| row.get::<_, String>(0))?;
    let mut count = 0usize;
    for row in rows {
        let rel_path = row?;
        if !overlay.shadowed_paths.contains(&rel_path) {
            count += 1;
        }
    }
    if count == 0
        && overlay
            .symbols
            .iter()
            .any(|sym| matches_rel_prefix(&sym.rel_path, rel_prefix))
    {
        count += 1;
    }
    Ok(count)
}

fn matches_rel_prefix(rel_path: &str, prefix: &str) -> bool {
    if rel_path == prefix {
        return true;
    }
    rel_path
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    Some(Component::Prefix(_) | Component::RootDir) | None
                ) {
                    out.pop();
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

fn search_match_rank(hit: &SymbolHit, query: &str, q_lower: &str) -> u8 {
    if hit.short_name == query || hit.fqn == query {
        0
    } else if hit.short_name.eq_ignore_ascii_case(query) || hit.fqn.eq_ignore_ascii_case(query) {
        1
    } else if hit.short_name.starts_with(query) {
        2
    } else if hit.short_name.to_ascii_lowercase().starts_with(q_lower) {
        3
    } else if hit.short_name.contains(query) {
        4
    } else if hit.short_name.to_ascii_lowercase().contains(q_lower)
        || hit.fqn.to_ascii_lowercase().contains(q_lower)
    {
        5
    } else {
        6
    }
}

struct SqliteSearchResponse {
    hits: Vec<SymbolHit>,
    exact_unshadowed_total: Option<usize>,
}

fn query_sqlite_search(
    conn: &Connection,
    trimmed: &str,
    kind: Option<&str>,
    limit: usize,
    rel_prefix: Option<&str>,
    shadowed_paths: &HashSet<String>,
) -> Result<SqliteSearchResponse, FaggioError> {
    let has_punctuation = !trimmed
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c.is_whitespace());
    let has_whitespace = trimmed.chars().any(char::is_whitespace);
    let prefix_like = rel_prefix.map(|p| format!("{}/%", escape_like(p)));
    let escaped_trimmed = escape_like(trimmed);
    let sym_prefix_pat = format!("{escaped_trimmed}%");
    let like_pat = format!("%{escaped_trimmed}%");

    let mut hits = Vec::new();
    let mut seen_ids = HashSet::new();

    // 1. Always fetch exact/prefix candidates first via indexed columns so BM25 caps never hide them.
    {
        let mut exact_stmt = conn.prepare(
            "SELECT s.id, s.fqn, s.short_name, s.kind, s.signature, f.rel_path, s.start_line, s.end_line
             FROM symbols s
             JOIN files f ON f.id = s.file_id
             WHERE (s.short_name = ?1 OR s.fqn = ?1
                    OR s.short_name LIKE ?2 ESCAPE '\\' OR s.fqn LIKE ?2 ESCAPE '\\'
                    OR s.short_name LIKE ?3 ESCAPE '\\')
               AND (?4 IS NULL OR s.kind = ?4)
               AND (?5 IS NULL OR f.rel_path = ?5 OR f.rel_path LIKE ?6 ESCAPE '\\')
             ORDER BY
               CASE
                 WHEN s.short_name = ?1 OR s.fqn = ?1 THEN 0
                 WHEN s.short_name LIKE ?2 ESCAPE '\\' OR s.fqn LIKE ?2 ESCAPE '\\' THEN 1
                 ELSE 2
               END,
               s.fqn
             LIMIT ?7",
        )?;
        let rows = exact_stmt.query_map(
            params![
                trimmed,
                escaped_trimmed,
                sym_prefix_pat,
                kind,
                rel_prefix,
                prefix_like,
                limit as i64
            ],
            map_symbol_hit,
        )?;
        for row in rows {
            let hit = row?;
            if seen_ids.insert(hit.id) {
                hits.push(hit);
            }
        }
    }

    if !has_punctuation {
        if let Some(fts_expr) = build_fts5_query(trimmed) {
            let fts_count_opt = {
                let mut stmt = conn.prepare(
                    "SELECT s.id, s.fqn, s.short_name, s.kind, s.signature, f.rel_path, s.start_line, s.end_line
                     FROM symbols_fts fts
                     JOIN symbols s ON s.id = fts.rowid
                     JOIN files f ON f.id = s.file_id
                     WHERE symbols_fts MATCH ?1
                       AND (?2 IS NULL OR s.kind = ?2)
                       AND (?4 IS NULL OR f.rel_path = ?4 OR f.rel_path LIKE ?5 ESCAPE '\\')
                     ORDER BY bm25(symbols_fts), s.fqn
                     LIMIT ?3",
                )?;
                let mut count_res = None;
                if let Ok(rows) = stmt.query_map(
                    params![fts_expr.clone(), kind, limit as i64, rel_prefix, prefix_like],
                    map_symbol_hit,
                ) {
                    let mut fts_count = 0usize;
                    for row in rows {
                        fts_count += 1;
                        let hit = row?;
                        if seen_ids.insert(hit.id) {
                            hits.push(hit);
                        }
                    }
                    count_res = Some(fts_count);
                }
                count_res
            };

            if let Some(fts_count) = fts_count_opt {
                let mut hit_cap = fts_count >= limit;

                // For single-token queries, also check substring LIKE unless FTS5 saturated
                // to ensure camelCase substrings like `getStartDate` are surfaced.
                if !has_whitespace && !hit_cap {
                    let like_count = collect_sqlite_like_hits(
                        conn,
                        &like_pat,
                        kind,
                        trimmed,
                        limit,
                        rel_prefix,
                        prefix_like.as_deref(),
                        &mut seen_ids,
                        &mut hits,
                    )?;
                    if like_count >= limit {
                        hit_cap = true;
                    }
                }

                let exact_unshadowed_total = if hit_cap {
                    if has_whitespace {
                        Some(count_fts_unshadowed(
                            conn,
                            &fts_expr,
                            kind,
                            rel_prefix,
                            prefix_like.as_deref(),
                            shadowed_paths,
                        )?)
                    } else {
                        let like_tot = count_like_unshadowed(
                            conn,
                            &like_pat,
                            kind,
                            rel_prefix,
                            prefix_like.as_deref(),
                            shadowed_paths,
                        )?;
                        let fts_tot = count_fts_unshadowed(
                            conn,
                            &fts_expr,
                            kind,
                            rel_prefix,
                            prefix_like.as_deref(),
                            shadowed_paths,
                        )?;
                        Some(like_tot.max(fts_tot))
                    }
                } else {
                    None
                };

                return Ok(SqliteSearchResponse {
                    hits,
                    exact_unshadowed_total,
                });
            }
        }
    }

    let like_count = collect_sqlite_like_hits(
        conn,
        &like_pat,
        kind,
        trimmed,
        limit,
        rel_prefix,
        prefix_like.as_deref(),
        &mut seen_ids,
        &mut hits,
    )?;
    let exact_unshadowed_total = if like_count >= limit {
        Some(count_like_unshadowed(
            conn,
            &like_pat,
            kind,
            rel_prefix,
            prefix_like.as_deref(),
            shadowed_paths,
        )?)
    } else {
        None
    };

    Ok(SqliteSearchResponse {
        hits,
        exact_unshadowed_total,
    })
}

#[allow(clippy::too_many_arguments)]
fn collect_sqlite_like_hits(
    conn: &Connection,
    like_pat: &str,
    kind: Option<&str>,
    trimmed: &str,
    limit: usize,
    rel_prefix: Option<&str>,
    prefix_like: Option<&str>,
    seen_ids: &mut HashSet<i64>,
    hits: &mut Vec<SymbolHit>,
) -> Result<usize, FaggioError> {
    let mut stmt = conn.prepare(
        "SELECT s.id, s.fqn, s.short_name, s.kind, s.signature, f.rel_path, s.start_line, s.end_line
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE (s.fqn LIKE ?1 ESCAPE '\\' OR s.short_name LIKE ?1 ESCAPE '\\' OR s.signature LIKE ?1 ESCAPE '\\')
           AND (?2 IS NULL OR s.kind = ?2)
           AND (?5 IS NULL OR f.rel_path = ?5 OR f.rel_path LIKE ?6 ESCAPE '\\')
         ORDER BY
           CASE WHEN s.fqn = ?3 OR s.short_name = ?3 THEN 0 ELSE 1 END,
           s.fqn
         LIMIT ?4",
    )?;
    let rows = stmt.query_map(
        params![like_pat, kind, trimmed, limit as i64, rel_prefix, prefix_like],
        map_symbol_hit,
    )?;
    let mut count = 0usize;
    for row in rows {
        count += 1;
        let hit = row?;
        if seen_ids.insert(hit.id) {
            hits.push(hit);
        }
    }
    Ok(count)
}

fn count_fts_unshadowed(
    conn: &Connection,
    fts_expr: &str,
    kind: Option<&str>,
    rel_prefix: Option<&str>,
    prefix_like: Option<&str>,
    shadowed_paths: &HashSet<String>,
) -> Result<usize, FaggioError> {
    if shadowed_paths.is_empty() {
        let total: i64 = conn.query_row(
            "SELECT COUNT(*)
             FROM symbols_fts fts
             JOIN symbols s ON s.id = fts.rowid
             JOIN files f ON f.id = s.file_id
             WHERE symbols_fts MATCH ?1
               AND (?2 IS NULL OR s.kind = ?2)
               AND (?3 IS NULL OR f.rel_path = ?3 OR f.rel_path LIKE ?4 ESCAPE '\\')",
            params![fts_expr, kind, rel_prefix, prefix_like],
            |row| row.get(0),
        )?;
        return Ok(total.max(0) as usize);
    }

    let mut stmt = conn.prepare(
        "SELECT f.rel_path
         FROM symbols_fts fts
         JOIN symbols s ON s.id = fts.rowid
         JOIN files f ON f.id = s.file_id
         WHERE symbols_fts MATCH ?1
           AND (?2 IS NULL OR s.kind = ?2)
           AND (?3 IS NULL OR f.rel_path = ?3 OR f.rel_path LIKE ?4 ESCAPE '\\')",
    )?;
    let rows = stmt.query_map(params![fts_expr, kind, rel_prefix, prefix_like], |row| {
        row.get::<_, String>(0)
    })?;
    let mut count = 0usize;
    for r in rows {
        if !shadowed_paths.contains(&r?) {
            count += 1;
        }
    }
    Ok(count)
}

fn count_like_unshadowed(
    conn: &Connection,
    like_pat: &str,
    kind: Option<&str>,
    rel_prefix: Option<&str>,
    prefix_like: Option<&str>,
    shadowed_paths: &HashSet<String>,
) -> Result<usize, FaggioError> {
    if shadowed_paths.is_empty() {
        let total: i64 = conn.query_row(
            "SELECT COUNT(*)
             FROM symbols s
             JOIN files f ON f.id = s.file_id
             WHERE (s.fqn LIKE ?1 ESCAPE '\\' OR s.short_name LIKE ?1 ESCAPE '\\' OR s.signature LIKE ?1 ESCAPE '\\')
               AND (?2 IS NULL OR s.kind = ?2)
               AND (?3 IS NULL OR f.rel_path = ?3 OR f.rel_path LIKE ?4 ESCAPE '\\')",
            params![like_pat, kind, rel_prefix, prefix_like],
            |row| row.get(0),
        )?;
        return Ok(total.max(0) as usize);
    }

    let mut stmt = conn.prepare(
        "SELECT f.rel_path
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE (s.fqn LIKE ?1 ESCAPE '\\' OR s.short_name LIKE ?1 ESCAPE '\\' OR s.signature LIKE ?1 ESCAPE '\\')
           AND (?2 IS NULL OR s.kind = ?2)
           AND (?3 IS NULL OR f.rel_path = ?3 OR f.rel_path LIKE ?4 ESCAPE '\\')",
    )?;
    let rows = stmt.query_map(params![like_pat, kind, rel_prefix, prefix_like], |row| {
        row.get::<_, String>(0)
    })?;
    let mut count = 0usize;
    for r in rows {
        if !shadowed_paths.contains(&r?) {
            count += 1;
        }
    }
    Ok(count)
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
    effects: String,
    mutates: String,
    transforms: String,
    fan_in: usize,
    fan_out: usize,
    is_dirty: bool,
}

impl ResolvedSymbol {
    fn from_overlay(sym: &OverlaySymbol, overlay: &HotOverlay) -> Self {
        let fan_out = overlay
            .edges
            .iter()
            .filter(|e| e.source_fqn == sym.fqn && e.source_rel_path == sym.rel_path)
            .count();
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
            effects: sym.effects.clone(),
            mutates: sym.mutates.clone(),
            transforms: sym.transforms.clone(),
            fan_in: 0,
            fan_out,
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
                           s.start_byte, s.end_byte, s.start_line, s.end_line,
                           s.effects, s.mutates, s.transforms, s.fan_in, s.fan_out
                    FROM symbols s
                    JOIN files f ON f.id = s.file_id";

    // Tier 1: exact FQN
    let mut combined: Vec<ResolvedSymbol> = overlay
        .symbols
        .iter()
        .filter(|s| s.fqn == target)
        .map(|s| ResolvedSymbol::from_overlay(s, overlay))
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
        .map(|s| ResolvedSymbol::from_overlay(s, overlay))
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

    // Tier 3: suffix FQN match (e.g. "ClassName.methodName" or "web.xml:Filter:/*")
    let dot_suffix = format!(".{target}");
    let slash_suffix = format!("/{target}");
    let colon_suffix = format!(":{target}");
    let mut suffix_combined: Vec<ResolvedSymbol> = overlay
        .symbols
        .iter()
        .filter(|s| {
            s.fqn.ends_with(&dot_suffix)
                || s.fqn.ends_with(&slash_suffix)
                || s.fqn.ends_with(&colon_suffix)
        })
        .map(|s| ResolvedSymbol::from_overlay(s, overlay))
        .collect();
    let escaped = escape_like(target);
    let dot_pat = format!("%.{escaped}");
    let slash_pat = format!("%/{escaped}");
    let colon_pat = format!("%:{escaped}");
    let mut suffix_stmt = conn.prepare(&format!(
        "{base_sql} WHERE (s.fqn LIKE ?1 ESCAPE '\\' OR s.fqn LIKE ?2 ESCAPE '\\' OR s.fqn LIKE ?3 ESCAPE '\\') ORDER BY f.rel_path, s.start_byte"
    ))?;
    for row in collect_sqlite_symbols(
        &mut suffix_stmt,
        [dot_pat.as_str(), slash_pat.as_str(), colon_pat.as_str()],
    )? {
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
            effects: row.get(10)?,
            mutates: row.get(11)?,
            transforms: row.get(12)?,
            fan_in: row.get::<_, i64>(13)?.max(0) as usize,
            fan_out: row.get::<_, i64>(14)?.max(0) as usize,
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
    min_confidence: i32,
    callee_budget_bytes: usize,
) -> Result<(Vec<CalleeSignature>, usize, Option<String>), FaggioError> {
    let mut raw_edges: Vec<(String, String, i32)> = Vec::new();

    if sym.is_dirty {
        for e in &overlay.edges {
            if e.source_fqn == sym.fqn
                && e.source_rel_path == sym.rel_path
                && e.confidence >= min_confidence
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
               AND edge_type IN ('CALLS', 'IMPLEMENTS', 'XML_MAPS_TO')
               AND confidence >= ?2",
        )?;
        let rows = stmt.query_map(params![sym_id, min_confidence], |row| {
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

    raw_edges.sort_by(|a, b| {
        Reverse(a.2)
            .cmp(&Reverse(b.2))
            .then(a.0.cmp(&b.0))
            .then(a.1.cmp(&b.1))
    });

    let mut out = Vec::new();
    let mut omitted = 0usize;
    let mut used_callee_bytes = 0usize;
    let total_raw = raw_edges.len();

    for (idx, (edge_type, target_ref, confidence)) in raw_edges.into_iter().enumerate() {
        let (mut targets, skipped_in_edge) = lookup_target_signatures_budgeted(
            conn,
            overlay,
            &edge_type,
            &target_ref,
            confidence,
            &mut used_callee_bytes,
            callee_budget_bytes,
            !out.is_empty(),
        )?;
        if targets.is_empty() && skipped_in_edge == 0 {
            let fallback = CalleeSignature {
                edge_type,
                target_ref,
                resolved_fqn: None,
                signature: None,
                rel_path: None,
                start_line: None,
                confidence,
            };
            let line_len = format_callee_line(&fallback).len() + 1;
            if (!out.is_empty() || callee_budget_bytes == 0)
                && used_callee_bytes + line_len > callee_budget_bytes
            {
                omitted += 1 + total_raw.saturating_sub(idx + 1);
                break;
            }
            used_callee_bytes += line_len;
            out.push(fallback);
        } else {
            out.append(&mut targets);
            if skipped_in_edge > 0 {
                omitted += skipped_in_edge + total_raw.saturating_sub(idx + 1);
                break;
            }
        }
    }

    out.sort_by(|a, b| {
        Reverse(a.confidence)
            .cmp(&Reverse(b.confidence))
            .then(a.edge_type.cmp(&b.edge_type))
            .then(a.target_ref.cmp(&b.target_ref))
            .then(a.resolved_fqn.cmp(&b.resolved_fqn))
    });

    let note = if omitted > 0 {
        if min_confidence < DEFAULT_MIN_CONFIDENCE {
            Some(format!(
                "... [truncated: {omitted} additional low-confidence edges omitted; pass min_confidence: {DEFAULT_MIN_CONFIDENCE} to narrow]"
            ))
        } else {
            Some(format!(
                "... [truncated: {omitted} additional callee edges omitted; narrow the target symbol to reduce fan-out]"
            ))
        }
    } else {
        None
    };

    Ok((out, omitted, note))
}

#[allow(clippy::too_many_arguments)]
fn lookup_target_signatures_budgeted(
    conn: &Connection,
    overlay: &HotOverlay,
    edge_type: &str,
    target_ref: &str,
    confidence: i32,
    used_callee_bytes: &mut usize,
    callee_budget_bytes: usize,
    already_has_any: bool,
) -> Result<(Vec<CalleeSignature>, usize), FaggioError> {
    struct BudgetAccumulator<'a> {
        results: Vec<CalleeSignature>,
        skipped: usize,
        budget_hit: bool,
        used_callee_bytes: &'a mut usize,
        callee_budget_bytes: usize,
        already_has_any: bool,
    }

    impl<'a> BudgetAccumulator<'a> {
        fn push(&mut self, candidate: CalleeSignature) {
            if self.budget_hit {
                self.skipped += 1;
                return;
            }
            let line_len = format_callee_line(&candidate).len() + 1;
            if (self.already_has_any || !self.results.is_empty() || self.callee_budget_bytes == 0)
                && *self.used_callee_bytes + line_len > self.callee_budget_bytes
            {
                self.skipped += 1;
                self.budget_hit = true;
            } else {
                *self.used_callee_bytes += line_len;
                self.results.push(candidate);
            }
        }
    }

    let mut acc = BudgetAccumulator {
        results: Vec::new(),
        skipped: 0,
        budget_hit: false,
        used_callee_bytes,
        callee_budget_bytes,
        already_has_any,
    };

    for sym in &overlay.symbols {
        if sym.fqn == target_ref {
            acc.push(CalleeSignature {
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

    {
        let mut stmt = conn.prepare(
            "SELECT s.fqn, s.signature, f.rel_path, s.start_line
             FROM symbols s
             JOIN files f ON f.id = s.file_id
             WHERE s.fqn = ?1
             ORDER BY f.rel_path, s.start_line",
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
                acc.push(CalleeSignature {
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

    if acc.results.is_empty() && !acc.budget_hit && edge_type == "CALLS" && confidence < 100 {
        for sym in &overlay.symbols {
            if sym.short_name == target_ref && matches!(sym.kind.as_str(), "method" | "constructor")
            {
                acc.push(CalleeSignature {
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
             WHERE s.short_name = ?1 AND s.kind IN ('method', 'constructor')
             ORDER BY s.fqn, f.rel_path, s.start_line",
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
                acc.push(CalleeSignature {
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

    Ok((acc.results, acc.skipped))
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
    fn build(conn: &Connection, overlay: &HotOverlay, min_confidence: i32) -> Result<Self, FaggioError> {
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
            if confidence < min_confidence {
                continue;
            }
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

            // 3. web.xml XML_MAPS_TO class target -> standard lifecycle entry methods of that class
            if edge_type == "XML_MAPS_TO" {
                if let Some(methods) = methods_by_type_fqn.get(&target_ref) {
                    for &m_idx in methods {
                        if nodes[m_idx].kind == "method"
                            && is_xml_lifecycle_method(&nodes[m_idx].short_name)
                        {
                            add_link(src_idx, m_idx, &edge_type, confidence, edge_is_dirty);
                        }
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
        let dot_suffix = format!(".{target}");
        let slash_suffix = format!("/{target}");
        let colon_suffix = format!(":{target}");
        let mut out = Vec::new();
        for (idx, node) in self.nodes.iter().enumerate() {
            if node.fqn.ends_with(&dot_suffix)
                || node.fqn.ends_with(&slash_suffix)
                || node.fqn.ends_with(&colon_suffix)
            {
                out.push(idx);
            }
        }
        out
    }
}

fn is_xml_lifecycle_method(name: &str) -> bool {
    XML_LIFECYCLE_METHODS.contains(&name)
}

struct DirectionBfs {
    is_down: bool,
    dir_label: &'static str,
    visited: HashSet<usize>,
    frontier: Vec<usize>,
}

fn run_budgeted_bfs(
    graph: &MergedGraph,
    seeds: &[usize],
    direction: TraceDirection,
    max_hops: usize,
    min_confidence: i32,
    budget_bytes: usize,
) -> (Vec<TraceHop>, usize) {
    let mut dirs = Vec::new();
    if direction.includes_down() {
        dirs.push(DirectionBfs {
            is_down: true,
            dir_label: "down",
            visited: seeds.iter().copied().collect(),
            frontier: seeds.to_vec(),
        });
    }
    if direction.includes_up() {
        dirs.push(DirectionBfs {
            is_down: false,
            dir_label: "up",
            visited: seeds.iter().copied().collect(),
            frontier: seeds.to_vec(),
        });
    }

    let mut out = Vec::new();
    let mut seen_hops: HashSet<(&'static str, String, String, String, usize)> = HashSet::new();
    let mut used_bytes = 0usize;
    let mut omitted_edges = 0usize;
    let mut budget_hit = false;

    for hop in 1..=max_hops {
        if dirs.iter().all(|d| d.frontier.is_empty()) {
            break;
        }

        for dir in &mut dirs {
            if dir.frontier.is_empty() {
                continue;
            }

            let mut candidates: Vec<(usize, TraceHop)> = Vec::new();
            for &cur_idx in &dir.frontier {
                let mut step_links: Vec<GraphLink> = if dir.is_down {
                    graph.adj_down[cur_idx].clone()
                } else {
                    graph.adj_up[cur_idx].clone()
                };

                // When starting downstream trace on a type symbol, also enter its methods/constructors at hop 1.
                if dir.is_down && hop == 1 {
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
                    if link.confidence < min_confidence {
                        continue;
                    }
                    let (from_idx, to_idx) = if dir.is_down {
                        (link.src, link.dst)
                    } else {
                        (link.dst, link.src)
                    };

                    if dir.visited.contains(&to_idx) {
                        continue;
                    }

                    let from_node = &graph.nodes[from_idx];
                    let to_node = &graph.nodes[to_idx];
                    let dedup_key = (
                        dir.dir_label,
                        from_node.fqn.clone(),
                        to_node.fqn.clone(),
                        link.edge_type.clone(),
                        hop,
                    );
                    if seen_hops.insert(dedup_key) {
                        candidates.push((
                            to_idx,
                            TraceHop {
                                hop,
                                direction: dir.dir_label.to_string(),
                                source_fqn: from_node.fqn.clone(),
                                target_fqn: to_node.fqn.clone(),
                                target_kind: to_node.kind.clone(),
                                edge_type: link.edge_type,
                                confidence: link.confidence,
                                rel_path: to_node.rel_path.clone(),
                                start_line: to_node.start_line,
                                is_dirty: link.edge_is_dirty || to_node.is_dirty,
                            },
                        ));
                    }
                }
            }

            candidates.sort_by(|(_, a), (_, b)| {
                Reverse(a.confidence)
                    .cmp(&Reverse(b.confidence))
                    .then(a.target_fqn.cmp(&b.target_fqn))
                    .then(a.source_fqn.cmp(&b.source_fqn))
                    .then(a.edge_type.cmp(&b.edge_type))
            });

            if budget_hit {
                omitted_edges += candidates.len();
                dir.frontier.clear();
                continue;
            }

            let mut next_frontier_set: HashSet<usize> = HashSet::new();
            let mut next_frontier: Vec<usize> = Vec::new();
            let total_candidates = candidates.len();

            for (idx, (to_idx, trace_hop)) in candidates.into_iter().enumerate() {
                let line_len = format_trace_hop_line(&trace_hop).len() + 1;
                if !out.is_empty() && used_bytes + line_len > budget_bytes {
                    budget_hit = true;
                    omitted_edges += total_candidates - idx;
                    break;
                }
                used_bytes += line_len;
                out.push(trace_hop);
                if next_frontier_set.insert(to_idx) {
                    next_frontier.push(to_idx);
                }
            }

            dir.visited.extend(next_frontier.iter().copied());
            dir.frontier = if budget_hit {
                Vec::new()
            } else {
                next_frontier
            };
        }

        if budget_hit {
            break;
        }
    }

    (out, omitted_edges)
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

pub(crate) fn build_fts5_query(raw: &str) -> Option<String> {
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

pub(crate) fn escape_like(input: &str) -> String {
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
