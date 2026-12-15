use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use ignore::{WalkBuilder, WalkState};
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::Xxh3;

use crate::error::FaggioError;
use crate::lang::LanguageRegistry;
use crate::path_norm::{strip_windows_verbatim, to_rel_unix};
use crate::registry::normalize_ignores;

/// Default directory names pruned during repository traversal.
pub const DEFAULT_IGNORED_DIRS: &[&str] = &[
    "build",
    "gradle",
    ".gradle",
    "target",
    "out",
    "bin",
    ".git",
    ".idea",
    ".settings",
    ".vscode",
    "node_modules",
];

/// Git metadata files skipped during traversal even when hidden files are enabled.
pub const SKIPPED_GIT_FILES: &[&str] = &[".gitignore", ".gitattributes", ".gitmodules"];

/// Options controlling repository directory traversal.
#[derive(Debug, Clone, Default)]
pub struct WalkOptions {
    pub custom_ignores: Vec<String>,
    pub threads: Option<usize>,
}

/// Metadata and streaming hash for a single supported source file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IndexedFile {
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub language: String,
    pub size_bytes: u64,
    pub xxh3_64: u64,
}

/// Aggregated result of walking and hashing a repository.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WalkSummary {
    pub files: Vec<IndexedFile>,
    pub per_language_counts: BTreeMap<String, usize>,
    pub total_bytes: u64,
}

/// Computes the `xxh3_64` hash and byte length of `path` using a 64 KB stack buffer
/// without loading the entire file into memory.
pub fn hash_file_streaming(path: &Path) -> Result<(u64, u64), FaggioError> {
    let mut file = File::open(path)?;
    let mut hasher = Xxh3::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total_bytes: u64 = 0;

    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total_bytes += n as u64;
    }

    Ok((hasher.digest(), total_bytes))
}

/// Walks `root` in parallel, pruning ignored directories, filtering to supported
/// extensions, and computing streaming `xxh3_64` hashes for every matched file.
pub fn walk_repo(
    root: &Path,
    options: &WalkOptions,
    registry: &LanguageRegistry,
) -> Result<WalkSummary, FaggioError> {
    let files = run_parallel_walk(root, options, registry, true)?;

    let mut per_language_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut total_bytes: u64 = 0;

    for file in &files {
        *per_language_counts
            .entry(file.language.clone())
            .or_insert(0) += 1;
        total_bytes += file.size_bytes;
    }

    Ok(WalkSummary {
        files,
        per_language_counts,
        total_bytes,
    })
}

/// Walks `target` in parallel and collects matching supported files without hashing contents.
pub(crate) fn collect_supported_files(
    target: &Path,
    options: &WalkOptions,
    registry: &LanguageRegistry,
) -> Result<Vec<IndexedFile>, FaggioError> {
    run_parallel_walk(target, options, registry, false)
}

fn run_parallel_walk(
    root: &Path,
    options: &WalkOptions,
    registry: &LanguageRegistry,
    compute_hashes: bool,
) -> Result<Vec<IndexedFile>, FaggioError> {
    if !root.exists() {
        return Err(FaggioError::InvalidPath(format!(
            "walk target does not exist: {}",
            root.display()
        )));
    }
    if !root.is_dir() {
        return Err(FaggioError::InvalidPath(format!(
            "walk target is not a directory: {}",
            root.display()
        )));
    }

    let canon_root = strip_windows_verbatim(std::fs::canonicalize(root)?);
    let custom_ignores = normalize_ignores(&options.custom_ignores);
    let supported_exts: HashSet<&'static str> = registry.supported_extensions();

    let mut builder = WalkBuilder::new(&canon_root);
    builder
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .hidden(false);

    // If neither `canon_root` nor any ancestor is a Git repository, still honor
    // local `.gitignore` files inside `canon_root` without walking parent dirs above it.
    if !has_ancestor_git(&canon_root) {
        builder.require_git(false).parents(false);
    }

    if let Some(threads) = options.threads {
        builder.threads(threads);
    }

    let walker = builder.build_parallel();
    let (tx, rx) = mpsc::channel::<Result<IndexedFile, FaggioError>>();

    walker.run(|| {
        let tx = tx.clone();
        let canon_root = canon_root.clone();
        let custom_ignores = custom_ignores.clone();
        let supported_exts = supported_exts.clone();

        Box::new(move |entry_res| {
            let entry = match entry_res {
                Ok(entry) => entry,
                Err(err) => {
                    let _ = tx.send(Err(FaggioError::Io(std::io::Error::other(
                        err.to_string(),
                    ))));
                    return WalkState::Continue;
                }
            };

            let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
            if is_dir {
                if entry.depth() > 0 {
                    let name = entry.file_name().to_string_lossy();
                    if should_prune_dir(&canon_root, entry.path(), &name, &custom_ignores) {
                        return WalkState::Skip;
                    }
                }
                return WalkState::Continue;
            }

            let is_file = entry.file_type().is_some_and(|ft| ft.is_file());
            if !is_file {
                return WalkState::Continue;
            }

            let file_name = entry.file_name().to_string_lossy();
            if SKIPPED_GIT_FILES.contains(&file_name.as_ref()) {
                return WalkState::Continue;
            }

            let Some(ext) = entry.path().extension().and_then(|e| e.to_str()) else {
                return WalkState::Continue;
            };
            let ext_lower = ext.to_ascii_lowercase();
            if !supported_exts.contains(ext_lower.as_str()) {
                return WalkState::Continue;
            }

            let Some(lang) = registry.for_extension(&ext_lower) else {
                return WalkState::Continue;
            };

            let rel_path = match to_rel_unix(&canon_root, entry.path()) {
                Ok(rel) => rel,
                Err(err) => {
                    let _ = tx.send(Err(err));
                    return WalkState::Continue;
                }
            };

            let abs_path = strip_windows_verbatim(entry.path().to_path_buf());
            let (xxh3_64, size_bytes) = if compute_hashes {
                match hash_file_streaming(&abs_path) {
                    Ok(pair) => pair,
                    Err(err) => {
                        let _ = tx.send(Err(err));
                        return WalkState::Continue;
                    }
                }
            } else {
                match std::fs::metadata(&abs_path) {
                    Ok(meta) => (0, meta.len()),
                    Err(err) => {
                        let _ = tx.send(Err(FaggioError::Io(err)));
                        return WalkState::Continue;
                    }
                }
            };

            let _ = tx.send(Ok(IndexedFile {
                rel_path,
                abs_path,
                language: lang.id().to_string(),
                size_bytes,
                xxh3_64,
            }));

            WalkState::Continue
        })
    });

    drop(tx);

    let mut files = Vec::new();
    for item in rx {
        files.push(item?);
    }
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(files)
}

fn has_ancestor_git(start: &Path) -> bool {
    let mut current: Option<&Path> = Some(start);
    while let Some(dir) = current {
        if dir.join(".git").exists() {
            return true;
        }
        current = dir.parent();
    }
    false
}

fn should_prune_dir(root: &Path, dir_path: &Path, dir_name: &str, custom_ignores: &[String]) -> bool {
    if DEFAULT_IGNORED_DIRS.contains(&dir_name) {
        return true;
    }

    if custom_ignores.is_empty() {
        return false;
    }

    let mut rel_unix: Option<String> = None;
    for ignore in custom_ignores {
        if !ignore.contains('/') {
            if dir_name == ignore {
                return true;
            }
        } else {
            let rel = rel_unix.get_or_insert_with(|| {
                to_rel_unix(root, dir_path).unwrap_or_default()
            });
            if rel == ignore || rel.starts_with(&format!("{ignore}/")) {
                return true;
            }
        }
    }

    false
}
