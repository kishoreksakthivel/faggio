pub mod error;
pub mod index_engine;
pub mod lang;
pub mod mad_sinks;
pub mod mcp;
pub mod overlay;
pub mod path_norm;
pub mod query;
pub mod registry;
pub mod store;
pub mod ui_server;
pub mod walker;

use std::path::Path;
use std::time::Instant;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

pub use error::FaggioError;
pub use index_engine::{index_repository, index_repository_with_registry, IndexReport};
pub use lang::{
    ExtractedGraph, LanguageRegistry, LanguageSupport, RawEdge, RawSymbol, SkeletonResult,
    SkeletonSymbolSpan,
};
pub use mcp::serve_mcp;
pub use overlay::{
    build_hot_overlay, build_hot_overlay_with_head, HotOverlay, OverlayEdge, OverlaySymbol,
};
pub use path_norm::{canonical_root, repo_hash, to_rel_unix};
pub use query::{
    format_callee_line, format_trace_hop_line, read_symbol, read_symbol_with_options,
    search_symbols, search_symbols_with_options, trace_impact, trace_impact_with_options,
    CalleeSignature, SearchResult, SymbolHit, SymbolReadResult, SymbolSlice, TraceDirection,
    TraceHop, TraceResult, DEFAULT_MIN_CONFIDENCE, DEFAULT_SEARCH_LIMIT, MAX_SEARCH_LIMIT,
    SOFT_OUTPUT_BUDGET_BYTES,
};
pub use registry::{CacheStore, RegisteredRepo, RepoEntry};
pub use mad_sinks::classify_sink;
pub use ui_server::{
    generate_session_token, handle_http_request, serve_ui, GraphApiResponse, GraphLinkDto,
    GraphNodeDto, HttpRequest, HttpResponse, IndexApiResponse, LogsApiResponse, ReposApiResponse,
    SearchApiResponse, StatsApiResponse, SwimlaneEdge, SwimlaneNode, SymbolApiResponse,
    TraceApiResponse,
};
pub use store::{
    load_telemetry_summary, query_events, record_event, EventRecord, EventSourceGuard, NewEvent,
    TelemetrySummary, ToolTelemetry,
};
pub use walker::{
    hash_file_streaming, walk_repo, IndexedFile, WalkOptions, WalkSummary, DEFAULT_IGNORED_DIRS,
    SKIPPED_GIT_FILES,
};

use crate::path_norm::strip_windows_verbatim;
use crate::walker::collect_supported_files;

/// Aggregated skeletonization report for a file or directory target.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkeletonReport {
    pub target: String,
    pub files: Vec<SkeletonResult>,
    pub file_count: usize,
    pub total_raw_bytes: usize,
    pub total_skeleton_bytes: usize,
    pub total_est_raw_tokens: usize,
    pub total_est_skeleton_tokens: usize,
    pub total_reduction_pct: f64,
}

/// Resolves an already-registered repository from `start_path` without mutating the registry.
pub fn lookup_repo(store: &CacheStore, start_path: &Path) -> Result<RegisteredRepo, FaggioError> {
    let root = canonical_root(start_path)?;
    let hash = repo_hash(&root);
    let repos = store.list_repos()?;
    repos
        .into_iter()
        .find(|r| r.repo_hash == hash)
        .ok_or_else(|| {
            FaggioError::RepoNotRegistered(format!(
                "{} (hash {}; run `faggio index` first)",
                root.display(),
                hash
            ))
        })
}

/// Ensures the repository containing `target_path` is registered and indexed,
/// automatically running incremental indexing if unregistered or missing its SQLite DB.
pub fn ensure_indexed(store: &CacheStore, target_path: &Path) -> Result<RepoEntry, FaggioError> {
    match lookup_repo(store, target_path) {
        Ok(reg) if reg.db_path.exists() => Ok(RepoEntry::from(reg)),
        Ok(_) | Err(FaggioError::RepoNotRegistered(_)) => {
            let report = index_repository(store, target_path, &[], false)?;
            Ok(RepoEntry::from(report.repo))
        }
        Err(err) => Err(err),
    }
}

/// Generates skeletons like [`generate_skeletons`] and records a `"skeleton"` telemetry
/// event in the repository's SQLite `event_log` if registered in `store`.
pub fn generate_skeletons_with_telemetry(
    store: &CacheStore,
    target: &Path,
    registry: &LanguageRegistry,
) -> Result<SkeletonReport, FaggioError> {
    let started = Instant::now();
    let report = generate_skeletons(target, registry)?;
    let latency_us = started.elapsed().as_micros() as u64;
    if let Ok(reg) = lookup_repo(store, target) {
        if reg.db_path.exists() {
            record_event(
                &reg.db_path,
                NewEvent {
                    source: store::current_event_source().to_string(),
                    level: "info".to_string(),
                    event_type: "skeleton".to_string(),
                    summary: format!(
                        "target={} files={} reduction={:.1}%",
                        report.target, report.file_count, report.total_reduction_pct
                    ),
                    raw_bytes: report.total_raw_bytes,
                    served_bytes: report.total_skeleton_bytes,
                    latency_us,
                },
            );
        }
    }
    Ok(report)
}

/// Generates token-reduced AST/structural skeletons for a single file or recursively
/// across a directory in parallel using `rayon`.
pub fn generate_skeletons(
    target: &Path,
    registry: &LanguageRegistry,
) -> Result<SkeletonReport, FaggioError> {
    if !target.exists() {
        return Err(FaggioError::InvalidPath(format!(
            "target does not exist: {}",
            target.display()
        )));
    }

    let canon_target = strip_windows_verbatim(std::fs::canonicalize(target)?);
    let target_display = canon_target.to_string_lossy().replace('\\', "/");

    let mut results = if canon_target.is_file() {
        let ext = canon_target
            .extension()
            .and_then(|e| e.to_str())
            .ok_or_else(|| {
                FaggioError::UnsupportedLanguage(canon_target.to_string_lossy().into_owned())
            })?;
        let lang = registry
            .for_extension(ext)
            .ok_or_else(|| FaggioError::UnsupportedLanguage(ext.to_string()))?;

        let rel_path = match canonical_root(&canon_target)
            .and_then(|root| to_rel_unix(&root, &canon_target))
        {
            Ok(rel) if !rel.is_empty() => rel,
            _ => canon_target
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| target_display.clone()),
        };

        let bytes = std::fs::read(&canon_target)?;
        vec![lang.skeletonize(&rel_path, &bytes)?]
    } else if canon_target.is_dir() {
        let entries = collect_supported_files(&canon_target, &WalkOptions::default(), registry)?;
        let mut parsed: Vec<SkeletonResult> = entries
            .par_iter()
            .map(|entry| {
                let lang = registry.for_path(&entry.abs_path).ok_or_else(|| {
                    FaggioError::UnsupportedLanguage(entry.language.clone())
                })?;
                let bytes = std::fs::read(&entry.abs_path)?;
                lang.skeletonize(&entry.rel_path, &bytes)
            })
            .collect::<Result<Vec<_>, FaggioError>>()?;
        parsed.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        parsed
    } else {
        return Err(FaggioError::InvalidPath(format!(
            "target is neither a file nor a directory: {}",
            target.display()
        )));
    };

    results.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let total_raw_bytes: usize = results.iter().map(|r| r.raw_bytes).sum();
    let total_skeleton_bytes: usize = results.iter().map(|r| r.skeleton_bytes).sum();
    let total_est_raw_tokens: usize = results.iter().map(|r| r.est_raw_tokens).sum();
    let total_est_skeleton_tokens: usize = results.iter().map(|r| r.est_skeleton_tokens).sum();
    let total_reduction_pct = if total_raw_bytes == 0 {
        0.0
    } else {
        ((total_raw_bytes as f64 - total_skeleton_bytes as f64) / total_raw_bytes as f64) * 100.0
    };

    Ok(SkeletonReport {
        target: target_display,
        file_count: results.len(),
        files: results,
        total_raw_bytes,
        total_skeleton_bytes,
        total_est_raw_tokens,
        total_est_skeleton_tokens,
        total_reduction_pct,
    })
}
