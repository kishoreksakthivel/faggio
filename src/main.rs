use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};

use faggio::{
    generate_skeletons, generate_skeletons_with_telemetry, index_repository, lookup_repo,
    query_events, read_symbol, search_symbols, serve_mcp, serve_ui, trace_impact, CacheStore,
    LanguageRegistry, TraceDirection,
};

#[derive(Debug, Parser)]
#[command(
    name = "faggio",
    version,
    about = "Cross-platform multi-language repository indexer and AST graph/skeleton tool"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Register and index (or incrementally update) a repository graph.
    Index {
        /// Path inside the target repository (defaults to current directory).
        #[arg(default_value = ".")]
        path: PathBuf,

        /// Additional directory names or relative paths to ignore.
        #[arg(long = "ignore", value_name = "DIR")]
        ignore: Vec<String>,

        /// Force a full re-index instead of incremental git/hash diffing.
        #[arg(long)]
        full: bool,
    },

    /// List all registered repositories in the system cache registry.
    Repos,

    /// Generate token-reduced skeletons for a source file or directory.
    Skeleton {
        /// Target file or directory path.
        target: PathBuf,

        /// Only print token counts and reduction statistics without skeleton contents.
        #[arg(long)]
        stats_only: bool,
    },

    /// Search indexed symbols via FTS5 (with punctuation fallback).
    Search {
        /// Search query string.
        query: String,

        /// Optional symbol kind filter (e.g. class, interface, method, field, xml_endpoint).
        #[arg(long)]
        kind: Option<String>,

        /// Maximum number of results to return.
        #[arg(long, default_value_t = 20)]
        limit: usize,

        /// Path inside the target repository (defaults to current directory).
        #[arg(long, default_value = ".")]
        repo: PathBuf,
    },

    /// Read exact source slice from disk for a symbol by FQN or short name.
    Symbol {
        /// Fully qualified name or short symbol name.
        fqn_or_name: String,

        /// Include outgoing CALLS, IMPLEMENTS, and XML_MAPS_TO target signatures.
        #[arg(long)]
        callees: bool,

        /// Path inside the target repository (defaults to current directory).
        #[arg(long, default_value = ".")]
        repo: PathBuf,
    },

    /// Trace upstream callers/routes or downstream callees/implementations across the graph.
    Trace {
        /// Fully qualified name or short symbol name.
        fqn_or_name: String,

        /// Traversal direction (up, down, or both).
        #[arg(long, value_enum, default_value_t = TraceDirection::Both)]
        direction: TraceDirection,

        /// Maximum traversal depth (1..=5).
        #[arg(long, default_value_t = 2)]
        hops: usize,

        /// Path inside the target repository (defaults to current directory).
        #[arg(long, default_value = ".")]
        repo: PathBuf,
    },

    /// Start the stdio MCP JSON-RPC 2.0 server for coding agents.
    Mcp,

    /// Start the localhost web explorer UI server.
    Ui {
        /// Optional repository path to ensure indexed on startup.
        path: Option<PathBuf>,

        /// Localhost port to bind (0 for ephemeral port assignment).
        #[arg(long, default_value_t = 7842)]
        port: u16,
    },

    /// Show indexed telemetry and event logs for a repository.
    Logs {
        /// Target repository path (defaults to current directory).
        #[arg(default_value = ".")]
        path: PathBuf,

        /// Filter by source (mcp, cli, ui, indexer).
        #[arg(long)]
        source: Option<String>,

        /// Filter by level (info, warn, error).
        #[arg(long)]
        level: Option<String>,

        /// Maximum number of recent events to display.
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Index { path, ignore, full } => {
            let store = CacheStore::default_system()?;
            let report = index_repository(&store, &path, &ignore, full)?;

            println!("Repository : {}", report.repo.root_path.display());
            println!("Repo Hash  : {}", report.repo.repo_hash);
            println!("DB Path    : {}", report.repo.db_path.display());
            println!("Mode       : {}", report.mode);
            println!("Elapsed    : {} ms", report.elapsed_ms);
            println!(
                "Files      : {} total (parsed={}, deleted={}, unchanged={})",
                report.file_count, report.files_parsed, report.files_deleted, report.files_unchanged
            );
            println!(
                "Graph      : {} symbols, {} edges",
                report.total_symbols, report.total_edges
            );
            if !report.repo.custom_ignores.is_empty() {
                println!("Ignores    : {}", report.repo.custom_ignores.join(", "));
            }
            if report.per_language_counts.is_empty() {
                println!("Languages  : none");
            } else {
                println!("Languages  :");
                for (lang, count) in &report.per_language_counts {
                    println!("  {lang:<10} {count}");
                }
            }
        }
        Commands::Repos => {
            let store = CacheStore::default_system()?;
            let repos = store.list_repos()?;
            if repos.is_empty() {
                println!(
                    "No repositories registered (registry: {}).",
                    store.registry_path().display()
                );
            } else {
                for repo in repos {
                    let ignores = if repo.custom_ignores.is_empty() {
                        "-".to_string()
                    } else {
                        repo.custom_ignores.join(", ")
                    };
                    println!(
                        "{} | root={} | files={} | last_indexed={} | ignores=[{}] | db={}",
                        repo.repo_hash,
                        repo.root_path.display(),
                        repo.file_count,
                        repo.last_indexed_unix,
                        ignores,
                        repo.db_path.display()
                    );
                }
            }
        }
        Commands::Skeleton { target, stats_only } => {
            let registry = LanguageRegistry::default();
            let report = match CacheStore::default_system() {
                Ok(store) => generate_skeletons_with_telemetry(&store, &target, &registry)?,
                Err(_) => generate_skeletons(&target, &registry)?,
            };

            if !stats_only {
                for file in &report.files {
                    println!(
                        "=== {} [{}] (raw ~{} tok -> skeleton ~{} tok, {:.1}% reduction{}) ===",
                        file.rel_path,
                        file.language,
                        file.est_raw_tokens,
                        file.est_skeleton_tokens,
                        file.reduction_pct,
                        if file.has_parse_errors {
                            ", parse_errors=true"
                        } else {
                            ""
                        }
                    );
                    println!("{}", file.skeleton_text);
                    println!();
                }
            } else {
                for file in &report.files {
                    println!(
                        "{} [{}]: {} -> {} tokens ({:.1}% reduction{})",
                        file.rel_path,
                        file.language,
                        file.est_raw_tokens,
                        file.est_skeleton_tokens,
                        file.reduction_pct,
                        if file.has_parse_errors {
                            ", parse_errors=true"
                        } else {
                            ""
                        }
                    );
                }
            }

            println!(
                "Total ({} files): {} raw bytes (~{} tokens) -> {} skeleton bytes (~{} tokens), {:.1}% reduction",
                report.file_count,
                report.total_raw_bytes,
                report.total_est_raw_tokens,
                report.total_skeleton_bytes,
                report.total_est_skeleton_tokens,
                report.total_reduction_pct
            );
        }
        Commands::Search {
            query,
            kind,
            limit,
            repo,
        } => {
            let store = CacheStore::default_system()?;
            let reg = lookup_repo(&store, &repo)?;
            let hits = search_symbols(
                &reg.root_path,
                &reg.db_path,
                &reg.custom_ignores,
                &query,
                kind.as_deref(),
                limit,
            )?;
            if hits.is_empty() {
                println!("No symbols matched '{query}'.");
            } else {
                for hit in hits {
                    let dirty = if hit.is_dirty { " [dirty]" } else { "" };
                    println!(
                        "[{}]{} {} ({}:{}-{}) — {}",
                        hit.kind,
                        dirty,
                        hit.fqn,
                        hit.rel_path,
                        hit.start_line,
                        hit.end_line,
                        hit.signature
                    );
                }
            }
        }
        Commands::Symbol {
            fqn_or_name,
            callees,
            repo,
        } => {
            let store = CacheStore::default_system()?;
            let reg = lookup_repo(&store, &repo)?;
            let slices = read_symbol(
                &reg.root_path,
                &reg.db_path,
                &reg.custom_ignores,
                &fqn_or_name,
                callees,
            )?;
            if slices.is_empty() {
                println!("Symbol '{fqn_or_name}' not found.");
            } else {
                for slice in slices {
                    let dirty = if slice.is_dirty { " [dirty]" } else { "" };
                    println!(
                        "=== {} [{}]{} ({}:{}-{}, bytes {}..{}) ===",
                        slice.fqn,
                        slice.kind,
                        dirty,
                        slice.rel_path,
                        slice.start_line,
                        slice.end_line,
                        slice.start_byte,
                        slice.end_byte
                    );
                    println!("{}", slice.source_text);
                    if callees && !slice.callees.is_empty() {
                        println!("--- Outgoing targets ---");
                        for c in &slice.callees {
                            match (&c.resolved_fqn, &c.signature, &c.rel_path, c.start_line) {
                                (Some(fqn), Some(sig), Some(path), Some(line)) => {
                                    println!(
                                        "  [{} conf={}] {} ({}:{}) :: {}",
                                        c.edge_type, c.confidence, fqn, path, line, sig
                                    );
                                }
                                _ => {
                                    println!(
                                        "  [{} conf={}] {}",
                                        c.edge_type, c.confidence, c.target_ref
                                    );
                                }
                            }
                        }
                    }
                    println!();
                }
            }
        }
        Commands::Trace {
            fqn_or_name,
            direction,
            hops,
            repo,
        } => {
            let store = CacheStore::default_system()?;
            let reg = lookup_repo(&store, &repo)?;
            let trace = trace_impact(
                &reg.root_path,
                &reg.db_path,
                &reg.custom_ignores,
                &fqn_or_name,
                direction,
                hops,
            )?;
            if trace.is_empty() {
                println!("No trace edges found for '{fqn_or_name}'.");
            } else {
                for hop in trace {
                    let dirty = if hop.is_dirty { " [dirty]" } else { "" };
                    println!(
                        "[hop {} {} | {} conf={}]{} {} -> {} [{}] ({}:{})",
                        hop.hop,
                        hop.direction,
                        hop.edge_type,
                        hop.confidence,
                        dirty,
                        hop.source_fqn,
                        hop.target_fqn,
                        hop.target_kind,
                        hop.rel_path,
                        hop.start_line
                    );
                }
            }
        }
        Commands::Mcp => {
            let store = CacheStore::default_system()?;
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            serve_mcp(&store, stdin.lock(), stdout.lock())?;
        }
        Commands::Ui { path, port } => {
            let store = CacheStore::default_system()?;
            let default_path = match path {
                Some(p) => Some(p),
                None => {
                    let cwd = PathBuf::from(".");
                    let has_repos = store
                        .list_repos()
                        .map(|r| !r.is_empty())
                        .unwrap_or(false);
                    if !has_repos || cwd.join(".git").exists() || lookup_repo(&store, &cwd).is_ok() {
                        Some(cwd)
                    } else {
                        None
                    }
                }
            };
            serve_ui(&store, default_path.as_deref(), port)?;
        }
        Commands::Logs {
            path,
            source,
            level,
            limit,
        } => {
            let store = CacheStore::default_system()?;
            let repo = lookup_repo(&store, &path)?;
            let events = query_events(
                &repo.db_path,
                source.as_deref(),
                level.as_deref(),
                limit,
            )?;
            if events.is_empty() {
                println!("No events recorded yet for {}", repo.root_path.display());
            } else {
                for ev in events {
                    let bytes_info = if ev.raw_bytes > 0 || ev.served_bytes > 0 {
                        format!(
                            " [raw={}B served={}B latency={}us]",
                            ev.raw_bytes, ev.served_bytes, ev.latency_us
                        )
                    } else {
                        format!(" [latency={}us]", ev.latency_us)
                    };
                    println!(
                        "{} [{:<5}] [{:<7}] {:<10} {}{}",
                        ev.ts_unix,
                        ev.level.to_ascii_uppercase(),
                        ev.source,
                        ev.event_type,
                        ev.summary,
                        bytes_info
                    );
                }
            }
        }
    }

    Ok(())
}
