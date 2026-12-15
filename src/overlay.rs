use std::collections::HashSet;
use std::path::Path;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::error::FaggioError;
use crate::index_engine::{is_indexable_rel_path, rel_to_abs, run_git};
use crate::lang::LanguageRegistry;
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
}

/// A directed edge extracted in-memory from an uncommitted or untracked working-tree file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OverlayEdge {
    pub source_fqn: String,
    pub source_rel_path: String,
    pub target_ref: String,
    pub edge_type: String,
    pub confidence: i32,
}

/// Ephemeral in-memory overlay representing dirty working-tree changes that shadow
/// stale SQLite rows without mutating the baseline database.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HotOverlay {
    pub shadowed_paths: HashSet<String>,
    pub symbols: Vec<OverlaySymbol>,
    pub edges: Vec<OverlayEdge>,
}

/// Detects uncommitted working-tree modifications, additions, untracked files, renames,
/// and deletions via `git status --porcelain -z -uall`, building an in-memory graph overlay.
///
/// Degrades gracefully to an empty [`HotOverlay`] when `repo_root` is not a Git repository
/// or when `git` returns non-zero.
pub fn build_hot_overlay(
    repo_root: &Path,
    registry: &LanguageRegistry,
    custom_ignores: &[String],
) -> Result<HotOverlay, FaggioError> {
    if !repo_root.join(".git").exists() {
        return Ok(HotOverlay::default());
    }

    let Ok(output) = run_git(
        repo_root,
        &["-c", "core.quotepath=false", "status", "--porcelain", "-z", "-uall"],
    ) else {
        return Ok(HotOverlay::default());
    };

    if !output.status.success() {
        return Ok(HotOverlay::default());
    }

    let normalized_ignores = normalize_ignores(custom_ignores);
    let tokens: Vec<&str> = output
        .stdout
        .split(|&b| b == 0)
        .filter_map(|slice| std::str::from_utf8(slice).ok())
        .collect();

    let mut shadowed_paths = HashSet::new();
    let mut to_parse: Vec<String> = Vec::new();
    let mut seen_parse: HashSet<String> = HashSet::new();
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
        let primary_rel = entry[3..].replace('\\', "/");

        if x == 'R' || y == 'R' || x == 'C' || y == 'C' {
            let old_rel = tokens.get(i + 1).map(|s| s.replace('\\', "/"));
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
                if y != 'D' {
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
                if x != 'D' && y != 'D' {
                    let abs = rel_to_abs(repo_root, &primary_rel);
                    if abs.is_file() && seen_parse.insert(primary_rel.clone()) {
                        to_parse.push(primary_rel);
                    }
                }
            }
        }
    }

    if to_parse.is_empty() {
        return Ok(HotOverlay {
            shadowed_paths,
            symbols: Vec::new(),
            edges: Vec::new(),
        });
    }

    let parsed_per_file: Vec<(Vec<OverlaySymbol>, Vec<OverlayEdge>)> = to_parse
        .par_iter()
        .map(|rel_path| {
            let abs = rel_to_abs(repo_root, rel_path);
            let lang = registry.for_path(&abs).ok_or_else(|| {
                FaggioError::UnsupportedLanguage(rel_path.clone())
            })?;
            let bytes = std::fs::read(&abs)?;
            let graph = lang.extract_graph(rel_path, &bytes)?;

            let syms = graph
                .symbols
                .into_iter()
                .map(|s| OverlaySymbol {
                    rel_path: rel_path.clone(),
                    fqn: s.fqn,
                    short_name: s.short_name,
                    kind: s.kind,
                    signature: s.signature,
                    start_byte: s.start_byte,
                    end_byte: s.end_byte,
                    start_line: s.start_line,
                    end_line: s.end_line,
                })
                .collect();

            let edges = graph
                .edges
                .into_iter()
                .map(|e| OverlayEdge {
                    source_fqn: e.source_fqn,
                    source_rel_path: rel_path.clone(),
                    target_ref: e.target_ref,
                    edge_type: e.edge_type,
                    confidence: e.confidence,
                })
                .collect();

            Ok((syms, edges))
        })
        .collect::<Result<Vec<_>, FaggioError>>()?;

    let mut symbols = Vec::new();
    let mut edges = Vec::new();
    for (syms, es) in parsed_per_file {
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
    })
}
