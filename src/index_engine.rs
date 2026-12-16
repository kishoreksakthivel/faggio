use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rayon::prelude::*;
use rusqlite::TransactionBehavior;
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

use crate::error::FaggioError;
use crate::lang::{ExtractedGraph, LanguageRegistry};
use crate::path_norm::to_rel_unix;
use crate::registry::{normalize_ignores, CacheStore, RegisteredRepo};
use crate::store;
use crate::walker::{walk_repo, WalkOptions, DEFAULT_IGNORED_DIRS, SKIPPED_GIT_FILES};

/// Summary returned after indexing or incrementally updating a repository graph.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexReport {
    pub repo: RegisteredRepo,
    pub mode: String,
    pub files_parsed: usize,
    pub files_deleted: usize,
    pub files_unchanged: usize,
    pub total_symbols: usize,
    pub total_edges: usize,
    pub elapsed_ms: u128,
    pub file_count: usize,
    pub per_language_counts: BTreeMap<String, usize>,
}

struct ParsedFileRecord {
    rel_path: String,
    xxhash: String,
    language: String,
    raw_bytes: usize,
    graph: ExtractedGraph,
}

/// Registers (or looks up) a repository and incrementally updates its SQLite WAL + FTS5
/// graph database using `git diff --name-status -z` when available, automatically falling
/// back to streaming `xxh3` hash-diffing or full re-indexing.
pub fn index_repository(
    store: &CacheStore,
    start_path: &Path,
    extra_ignores: &[String],
    full: bool,
) -> Result<IndexReport, FaggioError> {
    let registry = LanguageRegistry::default();
    index_repository_with_registry(store, start_path, extra_ignores, full, &registry)
}

/// Same as [`index_repository`], parameterized by a custom [`LanguageRegistry`].
pub fn index_repository_with_registry(
    store: &CacheStore,
    start_path: &Path,
    extra_ignores: &[String],
    full: bool,
    registry: &LanguageRegistry,
) -> Result<IndexReport, FaggioError> {
    let start = Instant::now();
    let registered = store.register_or_get(start_path)?;

    let mut combined_ignores = registered.custom_ignores.clone();
    combined_ignores.extend(extra_ignores.iter().cloned());
    let merged_ignores = normalize_ignores(&combined_ignores);
    let ignores_changed = merged_ignores != registered.custom_ignores;

    let mut conn = store::open_db(&registered.db_path)?;
    let last_indexed_sha = store::get_meta(&conn, "indexed_head_sha")?
        .or(store::get_meta(&conn, "last_indexed_sha")?);
    let head_sha = git_head_sha(&registered.root_path);
    let now_unix = current_unix_i64();

    // Try fast git-diff incremental path when eligible.
    let git_plan = if !full && !ignores_changed {
        match (&last_indexed_sha, &head_sha) {
            (Some(prev_sha), Some(_curr_sha)) => {
                git_diff_changes(&registered.root_path, prev_sha)
            }
            _ => None,
        }
    } else {
        None
    };

    let (
        mode,
        files_parsed,
        files_deleted,
        files_unchanged,
        total_files,
        total_symbols,
        total_edges,
        parsed_raw_bytes,
    ) =
        if let Some(changes) = git_plan {
            let existing_hashes = store::load_file_hashes(&conn)?;
            let mut delete_set: HashSet<String> = HashSet::new();
            let mut upsert_candidates: Vec<String> = Vec::new();
            let mut seen_upserts: HashSet<String> = HashSet::new();

            for path in changes.deletes {
                delete_set.insert(path);
            }

            for rel in changes.upserts {
                if !seen_upserts.insert(rel.clone()) {
                    continue;
                }
                if !is_indexable_rel_path(&rel, &merged_ignores, registry) {
                    if existing_hashes.contains_key(&rel) {
                        delete_set.insert(rel);
                    }
                    continue;
                }
                let abs = rel_to_abs(&registered.root_path, &rel);
                if abs.is_file() {
                    delete_set.remove(&rel);
                    upsert_candidates.push(rel);
                } else {
                    delete_set.insert(rel);
                }
            }

            let parsed_records: Vec<ParsedFileRecord> = upsert_candidates
                .par_iter()
                .map(|rel| parse_file_at(&registered.root_path, rel, registry))
                .collect::<Result<Vec<_>, FaggioError>>()?;

            let mut existing_touched: usize = 0;
            for rec in &parsed_records {
                if existing_hashes.contains_key(&rec.rel_path) {
                    existing_touched += 1;
                }
            }

            let mut actual_deleted = 0usize;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for del_rel in &delete_set {
                let removed = store::delete_file(&tx, del_rel)?;
                if removed > 0 {
                    actual_deleted += removed;
                    if existing_hashes.contains_key(del_rel) {
                        existing_touched += 1;
                    }
                }
            }

            for rec in &parsed_records {
                store::upsert_file_graph(
                    &tx,
                    &rec.rel_path,
                    &rec.xxhash,
                    &rec.language,
                    now_unix,
                    &rec.graph.symbols,
                    &rec.graph.edges,
                )?;
            }

            if actual_deleted > 0 || !parsed_records.is_empty() {
                store::run_post_index_pass(&tx)?;
            }

            if let Some(ref sha) = head_sha {
                store::set_meta(&tx, "last_indexed_sha", sha)?;
                store::set_meta(&tx, "indexed_head_sha", sha)?;
            } else {
                store::delete_meta(&tx, "last_indexed_sha")?;
                store::delete_meta(&tx, "indexed_head_sha")?;
            }

            let (total_files, total_symbols, total_edges) = store::count_totals(&tx)?;
            tx.commit()?;

            let parsed_raw_bytes: usize = parsed_records.iter().map(|r| r.raw_bytes).sum();
            let unchanged = existing_hashes.len().saturating_sub(existing_touched);
            (
                "git_diff".to_string(),
                parsed_records.len(),
                actual_deleted,
                unchanged,
                total_files,
                total_symbols,
                total_edges,
                parsed_raw_bytes,
            )
        } else {
            let mode_label = if full { "full" } else { "hash_diff" };
            let walk_summary = walk_repo(
                &registered.root_path,
                &WalkOptions {
                    custom_ignores: merged_ignores.clone(),
                    threads: None,
                },
                registry,
            )?;

            let existing_hashes = store::load_file_hashes(&conn)?;
            let current_rel_set: HashSet<&str> = walk_summary
                .files
                .iter()
                .map(|f| f.rel_path.as_str())
                .collect();

            let mut to_delete: Vec<String> = existing_hashes
                .keys()
                .filter(|rel| !current_rel_set.contains(rel.as_str()))
                .cloned()
                .collect();
            to_delete.sort();

            let mut to_parse = Vec::new();
            let mut unchanged = 0usize;
            for file in &walk_summary.files {
                let hex_hash = format!("{:016x}", file.xxh3_64);
                if !full && existing_hashes.get(&file.rel_path) == Some(&hex_hash) {
                    unchanged += 1;
                } else {
                    to_parse.push((file, hex_hash));
                }
            }

            let parsed_records: Vec<ParsedFileRecord> = to_parse
                .par_iter()
                .map(|(file, hex_hash)| {
                    let lang = registry.for_path(&file.abs_path).ok_or_else(|| {
                        FaggioError::UnsupportedLanguage(file.language.clone())
                    })?;
                    let bytes = std::fs::read(&file.abs_path)?;
                    let graph = lang.extract_graph(&file.rel_path, &bytes)?;
                    Ok(ParsedFileRecord {
                        rel_path: file.rel_path.clone(),
                        xxhash: hex_hash.clone(),
                        language: file.language.clone(),
                        raw_bytes: bytes.len(),
                        graph,
                    })
                })
                .collect::<Result<Vec<_>, FaggioError>>()?;

            let mut actual_deleted = 0usize;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for del_rel in &to_delete {
                actual_deleted += store::delete_file(&tx, del_rel)?;
            }

            for rec in &parsed_records {
                store::upsert_file_graph(
                    &tx,
                    &rec.rel_path,
                    &rec.xxhash,
                    &rec.language,
                    now_unix,
                    &rec.graph.symbols,
                    &rec.graph.edges,
                )?;
            }

            if actual_deleted > 0 || !parsed_records.is_empty() {
                store::run_post_index_pass(&tx)?;
            }

            if let Some(ref sha) = head_sha {
                store::set_meta(&tx, "last_indexed_sha", sha)?;
                store::set_meta(&tx, "indexed_head_sha", sha)?;
            } else {
                store::delete_meta(&tx, "last_indexed_sha")?;
                store::delete_meta(&tx, "indexed_head_sha")?;
            }

            let (total_files, total_symbols, total_edges) = store::count_totals(&tx)?;
            tx.commit()?;

            let parsed_raw_bytes: usize = parsed_records.iter().map(|r| r.raw_bytes).sum();
            (
                mode_label.to_string(),
                parsed_records.len(),
                actual_deleted,
                unchanged,
                total_files,
                total_symbols,
                total_edges,
                parsed_raw_bytes,
            )
        };

    let per_language_counts = query_language_counts(&conn)?;
    let updated_repo = store.update_stats(&registered.repo_hash, total_files, &merged_ignores)?;
    let elapsed_us = start.elapsed().as_micros() as u64;
    let elapsed_ms = (elapsed_us / 1000) as u128;

    store::record_event(
        &updated_repo.db_path,
        store::NewEvent {
            source: "indexer".to_string(),
            level: "info".to_string(),
            event_type: "index".to_string(),
            summary: format!(
                "mode={mode} parsed={files_parsed} deleted={files_deleted} unchanged={files_unchanged} files={total_files} symbols={total_symbols} edges={total_edges}"
            ),
            raw_bytes: parsed_raw_bytes,
            served_bytes: 0,
            latency_us: elapsed_us,
        },
    );

    Ok(IndexReport {
        repo: updated_repo,
        mode,
        files_parsed,
        files_deleted,
        files_unchanged,
        total_symbols,
        total_edges,
        elapsed_ms,
        file_count: total_files,
        per_language_counts,
    })
}

fn parse_file_at(
    repo_root: &Path,
    rel_path: &str,
    registry: &LanguageRegistry,
) -> Result<ParsedFileRecord, FaggioError> {
    let abs = rel_to_abs(repo_root, rel_path);
    let lang = registry.for_path(&abs).ok_or_else(|| {
        FaggioError::UnsupportedLanguage(rel_path.to_string())
    })?;
    let bytes = std::fs::read(&abs)?;
    let hash_hex = format!("{:016x}", xxh3_64(&bytes));
    let norm_rel = to_rel_unix(repo_root, &abs).unwrap_or_else(|_| rel_path.replace('\\', "/"));
    let graph = lang.extract_graph(&norm_rel, &bytes)?;

    Ok(ParsedFileRecord {
        rel_path: norm_rel,
        xxhash: hash_hex,
        language: lang.id().to_string(),
        raw_bytes: bytes.len(),
        graph,
    })
}

struct GitDiffChanges {
    upserts: Vec<String>,
    deletes: Vec<String>,
}

pub(crate) fn run_git(repo_root: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_root).args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.output()
}

fn git_head_sha(repo_root: &Path) -> Option<String> {
    let output = run_git(repo_root, &["rev-parse", "--verify", "HEAD"]).ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8(output.stdout).ok()?;
    let trimmed = sha.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn git_diff_changes(repo_root: &Path, prev_sha: &str) -> Option<GitDiffChanges> {
    let output = run_git(
        repo_root,
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "--name-status",
            "-z",
            prev_sha,
            "HEAD",
        ],
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }

    let tokens: Vec<&str> = output
        .stdout
        .split(|&b| b == 0)
        .map(|slice| std::str::from_utf8(slice).ok())
        .collect::<Option<Vec<_>>>()?;

    let mut upserts = Vec::new();
    let mut deletes = Vec::new();
    let mut i = 0usize;

    while i < tokens.len() {
        let status = tokens[i];
        if status.is_empty() {
            i += 1;
            continue;
        }
        if status.starts_with('R') || status.starts_with('C') {
            let &old_raw = tokens.get(i + 1)?;
            let &new_raw = tokens.get(i + 2)?;
            i += 3;
            if status.starts_with('R') {
                deletes.push(old_raw.replace('\\', "/"));
            }
            upserts.push(new_raw.replace('\\', "/"));
        } else {
            let &path_raw = tokens.get(i + 1)?;
            i += 2;
            let norm = path_raw.replace('\\', "/");
            if status == "D" {
                deletes.push(norm);
            } else {
                upserts.push(norm);
            }
        }
    }

    Some(GitDiffChanges { upserts, deletes })
}

pub(crate) fn is_indexable_rel_path(
    rel_path: &str,
    custom_ignores: &[String],
    registry: &LanguageRegistry,
) -> bool {
    let norm = rel_path.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return false;
    }

    let file_name = *parts.last().unwrap_or(&"");
    if SKIPPED_GIT_FILES.contains(&file_name) {
        return false;
    }

    // Prune if any parent directory segment matches default or custom ignores.
    let dir_parts = &parts[..parts.len().saturating_sub(1)];
    for &dir in dir_parts {
        if DEFAULT_IGNORED_DIRS.contains(&dir) {
            return false;
        }
        if custom_ignores.iter().any(|ign| !ign.contains('/') && ign == dir) {
            return false;
        }
    }

    for ign in custom_ignores {
        if ign.contains('/') && (norm == *ign || norm.starts_with(&format!("{ign}/"))) {
            return false;
        }
    }

    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    let Some(ext_lower) = ext else {
        return false;
    };
    registry.supported_extensions().contains(ext_lower.as_str())
}

pub(crate) fn rel_to_abs(repo_root: &Path, rel_unix: &str) -> std::path::PathBuf {
    let mut pb = repo_root.to_path_buf();
    for segment in rel_unix.split('/').filter(|s| !s.is_empty()) {
        pb.push(segment);
    }
    pb
}

fn query_language_counts(conn: &rusqlite::Connection) -> Result<BTreeMap<String, usize>, FaggioError> {
    let mut stmt = conn.prepare("SELECT language, COUNT(*) FROM files GROUP BY language")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut map = BTreeMap::new();
    for row in rows {
        let (lang, count) = row?;
        map.insert(lang, count as usize);
    }
    Ok(map)
}

fn current_unix_i64() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
