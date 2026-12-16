use std::collections::HashSet;
use std::path::Path;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::error::FaggioError;
use crate::index_engine::{is_indexable_rel_path, rel_to_abs, run_git};
use crate::lang::LanguageRegistry;
use crate::path_norm::to_rel_unix;
use crate::registry::normalize_ignores;

/// A symbol parsed in-memory from an uncommitted or untracked working-tree file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OverlaySymbol {
    pub rel_path: String,
    pub fqn: String,
    pub short_name: String,
    pub kind: String,
    pub signature: String,
    pub start_byte: usize,
    pub end_byte: usize,
    pub start_line: usize,
    pub end_line: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub effects: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mutates: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub transforms: String,
}

fn default_overlay_flow_kind() -> String {
    "CALLS".to_string()
}

/// A directed edge extracted in-memory from an uncommitted or untracked working-tree file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OverlayEdge {
    pub source_fqn: String,
    pub source_rel_path: String,
    pub target_ref: String,
    pub edge_type: String,
    #[serde(default = "default_overlay_flow_kind")]
    pub flow_kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub flow_meta: String,
    pub confidence: i32,
}

/// Ephemeral in-memory overlay representing dirty working-tree changes and `HEAD` drift
/// that shadow stale SQLite rows without mutating the baseline database.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HotOverlay {
    pub shadowed_paths: HashSet<String>,
    pub symbols: Vec<OverlaySymbol>,
    pub edges: Vec<OverlayEdge>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_warning: Option<String>,
}

/// Detects uncommitted working-tree modifications, additions, untracked files, renames,
/// and deletions via `git status --porcelain -z -uall`, building an in-memory graph overlay.
///
/// Degrades gracefully when `repo_root` is not a Git repository or when `git` returns
/// non-zero (attaching `overlay_warning`).
pub fn build_hot_overlay(
    repo_root: &Path,
    registry: &LanguageRegistry,
    custom_ignores: &[String],
) -> Result<HotOverlay, FaggioError> {
    build_hot_overlay_with_head(repo_root, registry, custom_ignores, None)
}

/// Like [`build_hot_overlay`], additionally comparing current `git rev-parse HEAD` against
/// `indexed_head_sha` to shadow and re-parse files changed across committed branch switches.
pub fn build_hot_overlay_with_head(
    repo_root: &Path,
    registry: &LanguageRegistry,
    custom_ignores: &[String],
    indexed_head_sha: Option<&str>,
) -> Result<HotOverlay, FaggioError> {
    if !repo_root.join(".git").exists() {
        return Ok(HotOverlay::default());
    }

    let normalized_ignores = normalize_ignores(custom_ignores);
    let mut shadowed_paths = HashSet::new();
    let mut to_parse: Vec<String> = Vec::new();
    let mut seen_parse: HashSet<String> = HashSet::new();
    let mut deleted_in_worktree: HashSet<String> = HashSet::new();
    let mut warnings: Vec<String> = Vec::new();

    match run_git(
        repo_root,
        &[
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain",
            "-z",
            "-uall",
        ],
    ) {
        Ok(output) if output.status.success() => {
            let tokens: Vec<&str> = output
                .stdout
                .split(|&b| b == 0)
                .filter_map(|slice| std::str::from_utf8(slice).ok())
                .collect();

            let mut i = 0usize;
            while i < tokens.len() {
                let entry = tokens[i];
                if entry.is_empty() {
                    i += 1;
                    continue;
                }
                let bytes = entry.as_bytes();
                if bytes.len() < 4 || bytes[2] != b' ' {
                    i += 1;
                    continue;
                }

                let x = bytes[0] as char;
                let y = bytes[1] as char;
                let primary_rel = normalize_rel_unix(&entry[3..]);

                if x == 'R' || y == 'R' || x == 'C' || y == 'C' {
                    let old_rel = tokens.get(i + 1).map(|s| normalize_rel_unix(s));
                    i += 2;

                    if x == 'R' || y == 'R' {
                        if let Some(old_path) = old_rel {
                            if is_indexable_rel_path(&old_path, &normalized_ignores, registry) {
                                shadowed_paths.insert(old_path);
                            }
                        }
                    }

                    if is_indexable_rel_path(&primary_rel, &normalized_ignores, registry) {
                        shadowed_paths.insert(primary_rel.clone());
                        if y == 'D' {
                            deleted_in_worktree.insert(primary_rel);
                        } else {
                            let abs = rel_to_abs(repo_root, &primary_rel);
                            if abs.is_file() && seen_parse.insert(primary_rel.clone()) {
                                to_parse.push(primary_rel);
                            }
                        }
                    }
                } else {
                    i += 1;
                    if is_indexable_rel_path(&primary_rel, &normalized_ignores, registry) {
                        shadowed_paths.insert(primary_rel.clone());
                        if x == 'D' || y == 'D' {
                            deleted_in_worktree.insert(primary_rel);
                        } else {
                            let abs = rel_to_abs(repo_root, &primary_rel);
                            if abs.is_file() && seen_parse.insert(primary_rel.clone()) {
                                to_parse.push(primary_rel);
                            }
                        }
                    }
                }
            }
        }
        Ok(output) => {
            warnings.push(format_git_failure("git status", &output));
        }
        Err(err) => {
            warnings.push(format!("git status failed: {err}"));
        }
    }

    if let Some(base_sha) = indexed_head_sha
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match run_git(repo_root, &["rev-parse", "HEAD"]) {
            Ok(head_out) if head_out.status.success() => {
                let curr_head = String::from_utf8_lossy(&head_out.stdout)
                    .trim()
                    .to_string();
                if !curr_head.is_empty() && curr_head != base_sha {
                    match run_git(
                        repo_root,
                        &[
                            "-c",
                            "core.quotepath=false",
                            "diff",
                            "--name-only",
                            base_sha,
                            "HEAD",
                        ],
                    ) {
                        Ok(diff_out) if diff_out.status.success() => {
                            let diff_text = String::from_utf8_lossy(&diff_out.stdout);
                            for raw_line in diff_text.lines() {
                                let norm_rel = normalize_rel_unix(raw_line);
                                if norm_rel.is_empty() {
                                    continue;
                                }
                                if is_indexable_rel_path(&norm_rel, &normalized_ignores, registry) {
                                    shadowed_paths.insert(norm_rel.clone());
                                    if !deleted_in_worktree.contains(&norm_rel) {
                                        let abs = rel_to_abs(repo_root, &norm_rel);
                                        if abs.is_file() && seen_parse.insert(norm_rel.clone()) {
                                            to_parse.push(norm_rel);
                                        }
                                    }
                                }
                            }
                        }
                        Ok(diff_out) => {
                            warnings.push(format_git_failure(
                                &format!("git diff --name-only {base_sha} HEAD"),
                                &diff_out,
                            ));
                        }
                        Err(err) => {
                            warnings.push(format!(
                                "git diff --name-only {base_sha} HEAD failed: {err}"
                            ));
                        }
                    }
                }
            }
            Ok(head_out) => {
                warnings.push(format_git_failure("git rev-parse HEAD", &head_out));
            }
            Err(err) => {
                warnings.push(format!("git rev-parse HEAD failed: {err}"));
            }
        }
    }

    let overlay_warning = if warnings.is_empty() {
        None
    } else {
        Some(warnings.join("; "))
    };

    if to_parse.is_empty() {
        return Ok(HotOverlay {
            shadowed_paths,
            symbols: Vec::new(),
            edges: Vec::new(),
            overlay_warning,
        });
    }

    let parsed_per_file: Vec<(String, Vec<OverlaySymbol>, Vec<OverlayEdge>)> = to_parse
        .par_iter()
        .map(|rel_path| {
            let abs = rel_to_abs(repo_root, rel_path);
            let norm_rel = to_rel_unix(repo_root, &abs)
                .map(|r| normalize_rel_unix(&r))
                .unwrap_or_else(|_| normalize_rel_unix(rel_path));
            let lang = registry
                .for_path(&abs)
                .ok_or_else(|| FaggioError::UnsupportedLanguage(norm_rel.clone()))?;
            let bytes = std::fs::read(&abs)?;
            let graph = lang.extract_graph(&norm_rel, &bytes)?;

            let syms = graph
                .symbols
                .into_iter()
                .map(|s| OverlaySymbol {
                    rel_path: norm_rel.clone(),
                    fqn: s.fqn,
                    short_name: s.short_name,
                    kind: s.kind,
                    signature: s.signature,
                    start_byte: s.start_byte,
                    end_byte: s.end_byte,
                    start_line: s.start_line,
                    end_line: s.end_line,
                    effects: s.effects,
                    mutates: s.mutates,
                    transforms: s.transforms,
                })
                .collect();

            let edges = graph
                .edges
                .into_iter()
                .map(|e| OverlayEdge {
                    source_fqn: e.source_fqn,
                    source_rel_path: norm_rel.clone(),
                    target_ref: e.target_ref,
                    edge_type: e.edge_type,
                    flow_kind: e.flow_kind,
                    flow_meta: e.flow_meta,
                    confidence: e.confidence,
                })
                .collect();

            Ok((norm_rel, syms, edges))
        })
        .collect::<Result<Vec<_>, FaggioError>>()?;

    let mut symbols = Vec::new();
    let mut edges = Vec::new();
    for (norm_rel, syms, es) in parsed_per_file {
        shadowed_paths.insert(norm_rel);
        symbols.extend(syms);
        edges.extend(es);
    }

    symbols.sort_by(|a, b| {
        a.rel_path
            .cmp(&b.rel_path)
            .then(a.start_byte.cmp(&b.start_byte))
            .then(a.fqn.cmp(&b.fqn))
    });
    edges.sort_by(|a, b| {
        a.source_rel_path
            .cmp(&b.source_rel_path)
            .then(a.source_fqn.cmp(&b.source_fqn))
            .then(a.edge_type.cmp(&b.edge_type))
            .then(a.target_ref.cmp(&b.target_ref))
    });

    Ok(HotOverlay {
        shadowed_paths,
        symbols,
        edges,
        overlay_warning,
    })
}

fn normalize_rel_unix(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let mut parts = Vec::new();
    for seg in replaced.split('/') {
        if !seg.is_empty() && seg != "." {
            parts.push(seg);
        }
    }
    parts.join("/")
}

fn format_git_failure(cmd: &str, output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if stderr.is_empty() {
        format!("{cmd} exited with {}", output.status)
    } else {
        format!("{cmd} exited with {}: {stderr}", output.status)
    }
}
