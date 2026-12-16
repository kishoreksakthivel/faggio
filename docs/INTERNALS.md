# faggio Architecture & Contributor Internals

This document explains the internal design, persistence schema, query/overlay algorithms, security model, and extension points across `src/` and `Cargo.toml`.

---

## 1. System Topology

All core logic lives in the library crate (`src/lib.rs` and submodules), returning `serde::Serialize` data structures and structured `FaggioError` variants (`src/error.rs`). Three thin entrypoints sit over the library: CLI (`src/main.rs`), stdio MCP server (`src/mcp.rs`), and localhost HTTP/1.1 UI server (`src/ui_server.rs`).

```text
  +--------------------+   +------------------------+   +------------------------+
  | CLI (src/main.rs)  |   | MCP Server (src/mcp.rs)|   | HTTP UI (ui_server.rs) |
  | clap + anyhow      |   | stdio JSON-RPC 2.0     |   | 127.0.0.1 TcpListener  |
  | EventSource="cli"  |   | dual framing (\n | CL) |   | X-Faggio-Token auth    |
  +---------+----------+   | EventSource="mcp"      |   | EventSource="ui"       |
            |              +-----------+------------+   +-----------+------------+
            |                          |                            |
            +--------------------------+----------------------------+
                                       |
                                       v
                        +-----------------------------+
                        |  Core Library (src/lib.rs)  |
                        +--------------+--------------+
                                       |
         +-----------------------------+-----------------------------+
         |                             |                             |
         v                             v                             v
+------------------+        +---------------------+       +----------------------+
| CacheStore       |        | Index Engine        |       | Query & Overlay      |
| (registry.rs)    |        | (index_engine.rs)   |       | (query.rs /          |
| - registry.lock  |        | - git diff -z HEAD  |       |  overlay.rs)         |
| - registry.json  |        | - walker.rs (xxh3)  |       | - FTS5 / LIKE search |
+--------+---------+        +----------+----------+       | - byte-slice reads   |
         |                             |                  | - git status overlay |
         |                             v                  | - 1..=5 hop BFS      |
         |                  +---------------------+       +----------+-----------+
         |                  | LanguageRegistry    |                  |
         |                  | (src/lang/)         |                  |
         |                  | - Java (Tree-sitter)|                  |
         |                  |   + MaD Sinks       |                  |
         |                  | - XML (quick-xml)   |                  |
         |                  +----------+----------+                  |
         |                             |                             |
         +-----------------------------+-----------------------------+
                                       |
                                       v
                    +-------------------------------------+
                    | SQLite Graph & Telemetry (store.rs) |
                    | <base_dir>/repos/<repo_hash>.db     |
                    | WAL + v2 schema + post-index pass   |
                    | FTS5 (triggers) + event_log         |
                    +-------------------------------------+
```

---

## 2. Path Normalization & Global Registry Concurrency

### Canonical Roots, Relative Unix Paths & Hashing (`src/path_norm.rs`)
- **`canonical_root(start_path)`**: Strips Windows `\\?\` and `\\?\UNC\` verbatim prefixes via `strip_windows_verbatim`, resolves `start_path` (or its parent directory if `start_path` is a file), and walks upward until `.git` is found. Non-Git folders fall back to the resolved start directory.
- **`to_rel_unix(root, target)`**: Strips the canonical root prefix, validates UTF-8, and converts `\` to `/`. All stored `rel_path` strings use forward slashes across Windows, macOS, and Linux.
- **`repo_hash(canonical_root)`**: Normalizes the canonical root to a forward-slash UTF-8 string with trailing slashes stripped (preserving filesystem root `/` and Windows drive roots like `C:/`), then computes a 16-character lowercase hex `xxh3_64` digest.

### `CacheStore` Dependency Injection & Locking (`src/registry.rs`)
- **Zero-Write Repository Guarantee:** Index data never lives inside target repositories. Every persistence operation receives a `CacheStore`:
  - `CacheStore::default_system()` resolves `dirs::cache_dir()/faggio/` with a fallback to `~/.cache/faggio/`.
  - `CacheStore::with_base_dir(dir)` lets unit/integration tests and library embedders isolate caches completely in temporary folders.
- **On-Disk Cache Layout (`<base_dir>/`):**
  - `registry.json`: Pretty JSON `BTreeMap<repo_hash, RepoEntry>` tracking `root_path`, `db_path`, `last_indexed_unix`, `file_count`, and normalized `custom_ignores`.
  - `registry.lock`: Persistent lock file managed via `fs2` (`lock_exclusive()` for `register_or_get` and `update_stats`; `lock_shared()` for `list_repos`). The lock file is intentionally **never unlinked on drop** to prevent inode-replacement races between concurrent processes.
  - `repos/<repo_hash>.db`: Per-repository SQLite database.
- **Atomic Writes (`write_registry_atomic`):** While holding the exclusive advisory lock, writes serialized JSON to `.registry.json.tmp.<pid>.<seq>`, calls `sync_all()`, closes the handle, and atomically renames over `registry.json` before releasing the lock.

---

## 3. Parallel Streaming Walker (`src/walker.rs`)

`walk_repo` scans repositories via `ignore::WalkBuilder` configured with:
- `.git_ignore(true)`, `.git_global(true)`, `.git_exclude(true)`, and `.hidden(false)`
- If no ancestor directory contains `.git` (`!has_ancestor_git`), sets `.require_git(false)` and `.parents(false)` so local `.gitignore` rules still apply without leaking parent ignore files above the root.

During `.build_parallel()`:
- **Directory Pruning (`WalkState::Skip`):** Skips subdirectories matching `DEFAULT_IGNORED_DIRS` (`build`, `gradle`, `.gradle`, `target`, `out`, `bin`, `.git`, `.idea`, `.settings`, `.vscode`, `node_modules`) or normalized `custom_ignores` (either single segment name matches or relative Unix path prefixes).
- **File Filtering:** Ignores Git metadata files (`SKIPPED_GIT_FILES`: `.gitignore`, `.gitattributes`, `.gitmodules`) and filters extensions against `LanguageRegistry::supported_extensions()`.
- **Streaming `xxh3_64` Hashing (`hash_file_streaming`):** Reads each matched file in `64 KB` stack-buffered chunks (`[u8; 64 * 1024]`) into `Xxh3::update`, hashing multi-megabyte repositories without loading full files into RAM.

---

## 4. Pluggable Language Engine (`src/lang/`)

### The `LanguageSupport` Trait (`src/lang/mod.rs`)
Every supported language implements:
```rust
pub trait LanguageSupport: Send + Sync {
    fn id(&self) -> &'static str;
    fn extensions(&self) -> &[&'static str];
    fn skeletonize(&self, rel_path: &str, src: &[u8]) -> Result<SkeletonResult, FaggioError>;
    fn extract_graph(&self, rel_path: &str, src: &[u8]) -> Result<ExtractedGraph, FaggioError>;
}
```
Token estimates use `bytes / 4`, and `SkeletonResult::reduction_pct` computes `((raw_bytes - skeleton_bytes) / raw_bytes) * 100.0`.

### `JavaSupport` (`src/lang/java.rs`)
- **Thread-Local Parser:** Each `rayon` worker thread reuses its own `tree_sitter::Parser` configured with `tree_sitter_java::LANGUAGE` via `thread_local!`.
- **Byte-Exact Skeletonization:** Walks the Tree-sitter CST recursively (`collect_body_spans`) and replaces body spans with `{ ... }` directly over raw `&[u8]` slices (completely CRLF/LF safe) when:
  - A `block` node's parent is `method_declaration`, `compact_constructor_declaration`, `static_initializer`, or directly `class_body` (instance initializers), or
  - A `constructor_body` node's parent is `constructor_declaration`.
  - Package declarations, imports, annotations, type headers, fields, Javadoc/comments, and signatures remain intact; `has_parse_errors` reflects `root.has_error()`.
- **Symbol & Edge Graph Extraction (`extract_graph`):**
  - Resolves `FileContext` (`package_declaration`, explicit non-static/non-wildcard `import_declaration` mappings, declared local and nested types, and common `java.lang.*` builtins).
  - Extracts `class`, `interface`, `record`, and `enum` types (including nested declarations and `enum_body_declarations`) plus `field`, `constructor`, and `method` symbols with exact `start_byte..end_byte` and 1-based line numbers (`start_position().row + 1`).
  - Emits `EXTENDS`, `IMPLEMENTS`, and `FIELD_TYPE` edges (`confidence = 100`).
  - Scans method/constructor/compact-constructor bodies in the **same single Tree-sitter walk** (`zero extra file reads`) for calls and v1.2 behavioral signals:
    - **Parameter Slots & Call Argument Lineage:** Maps formal parameters to `arg0`, `arg1`, ... (`ParamSlot`) and records `flow_meta = "arg{i}"` (comma-joined cleanly without duplicating edges) when a tracked `ParamSlot` is passed to an outgoing `CALLS` invocation.
    - **Class Field Writes (`WRITES_FIELD`):** Detects assignments/compound writes (`this.<field> = ...` or resolved class field mutation, ignoring local variables even when shadowing a field name), records `this.<field>` in `mutates`, and emits a `WRITES_FIELD` edge (`confidence = 100`).
    - **Setter & Container Mutations:** Detects `.set*(`, `.put(`, `.add(`, `.append(`, `.putAll(`, `.remove(`, and `.clear(` calls on tracked parameters or class fields, recording `arg{i}` or `this.<field>` in `mutates`.
    - **Parameter-to-Return Transforms (`transforms`):** Tracks direct or 1-hop local variable parameter lineage returned from a method, recording `"{ParamType}->{ReturnType}"` when matched.
    - **Call Receiver Tracking & Resolution:** Tracks receiver types across fields, record components, parameters, local declarations, enhanced-`for` headers, and `catch` formal parameters (`<ResolvedTypeFQN>.<method>` at `confidence = 100`, or unqualified `<method>` at `confidence = 70`).

### Models-as-Data External Sink Classifier (`src/mad_sinks.rs`)
During the Java body walk, each resolved receiver type and method name is matched against `classify_sink(receiver_type, method_name)` (stripping generic parameters and package prefixes):
- **`DB_IO`**: `executeQuery`, `executeUpdate`, `prepareStatement`, `persist`, `merge`, `save` on `*Connection`, `*Statement`, `*EntityManager`, `*Repository`, `*Dao`, `*DAO`.
- **`HTTP_OUT`**: `execute`, `send`, `postForEntity`, `exchange`, `openConnection`, `getWriter`, `getOutputStream` on `*HttpClient`, `*RestTemplate`, `*WebClient`, `URL`, `HttpServletResponse` (`*HttpServletResponse`).
- **`FILE_IO`**: `write`, `writeString`, `newOutputStream`, `newBufferedWriter`, `delete` on `Files`, `*FileOutputStream`, `*FileWriter`.
- **`XML_IO`**: `marshal`, `transform`, `writeValueAsString` on `*Marshaller`, `*Transformer`, `*ObjectMapper`.

Matched categories populate the enclosing method's `effects` column as a deduplicated comma-separated list.

### `XmlSupport` (`src/lang/xml.rs`)
- **Structural Skeletonizer:** Uses streaming `quick_xml::Reader` (`trim_text(true)`, `check_end_names = true`), preserving tag hierarchy and `KEY_ATTRIBUTES` (`id`, `name`, `class`, `type`, `path`, `url-pattern`, `servlet-name`, `servlet-class`, `bean`, `ref`) while collapsing text, CDATA, and general entity payloads to `...`. Flags `has_parse_errors = true` on malformed syntax, mismatched end tags, attribute decoding errors, or unclosed stack elements at EOF.
- **Two-Pass `web.xml` Dispatch Extractor (`extract_graph`):**
  - **Pass 1:** Maps `<servlet>` (`servlet-name -> servlet-class`) and `<filter>` (`filter-name -> filter-class`), normalizing namespace prefixes with `local_tag_name`.
  - **Pass 2:** Emits an `xml_endpoint` symbol (`fqn = "web.xml:<component_name>:<url-pattern>"`, `short_name = "<url-pattern>"`) per `<url-pattern>` inside `<servlet-mapping>` / `<filter-mapping>` with an `XML_MAPS_TO` edge (`confidence = 100`) to the mapped Java class FQN, and emits `xml_listener` (`fqn = "web.xml:listener:<class>"`) with `XML_MAPS_TO` (`confidence = 100`) for `<listener><listener-class>`.

---

## 5. SQLite Graph & Telemetry Schema v2 (`src/store.rs`)

`open_db` enables `PRAGMA journal_mode = WAL`, `PRAGMA synchronous = NORMAL`, `PRAGMA foreign_keys = ON`, and `PRAGMA busy_timeout = 5000`. Fresh databases execute `SCHEMA_SQL` directly (`PRAGMA user_version = 2`); existing databases with `PRAGMA user_version < 2` run `migrate_v1_to_v2` inside a single `TransactionBehavior::Immediate` transaction (adding missing columns idempotently via `PRAGMA table_info`, backfilling `edges.source_fqn`, `target_fqn`, and `flow_kind`, recreating `symbols_au`, creating v2 covering indexes, running `run_post_index_pass`, and setting `schema_version = '2'` + `PRAGMA user_version = 2`):

- **`meta`**: `(key TEXT PRIMARY KEY, value TEXT NOT NULL)` — stores `schema_version = '2'`, `indexed_head_sha`, and `last_indexed_sha`.
- **`files`**: `(id INTEGER PRIMARY KEY, rel_path TEXT NOT NULL UNIQUE, xxhash TEXT NOT NULL, language TEXT NOT NULL, indexed_at INTEGER NOT NULL)`.
- **`symbols`**: `(id, file_id REFERENCES files(id) ON DELETE CASCADE, fqn, short_name, kind, signature, start_byte, end_byte, start_line, end_line, effects, mutates, transforms, fan_in, fan_out, is_entrypoint)` with indexes `idx_symbols_fqn`, `idx_symbols_short_name`, `idx_symbols_file_id`, and partial index `idx_symbols_effects ON symbols(effects) WHERE effects != ''`.
- **`edges`**: `(source_id REFERENCES symbols(id) ON DELETE CASCADE, source_fqn, target_ref, target_fqn, edge_type, flow_kind, flow_meta, confidence, PRIMARY KEY (source_id, target_ref, edge_type))` with `idx_edges_source_id`, `idx_edges_target_ref`, and covering indexes `idx_edges_src_flow ON edges(source_fqn, flow_kind, confidence)` and `idx_edges_dst_flow ON edges(target_fqn, flow_kind, confidence)`. Note that `flow_kind` carries `'CALLS' | 'MUTATES_PARAM' | 'TRANSFORMS_TO' | 'WRITES_FIELD' | 'XML_MAPS_TO' | ...` and `flow_meta` records comma-joined parameter slots (`arg0`, `arg1`, ...).
- **`symbols_fts`**: External-content FTS5 virtual table `(fqn, signature, content='symbols', content_rowid='id', tokenize='unicode61')`, synced by `AFTER INSERT` (`symbols_ai`), `AFTER DELETE` (`symbols_ad`), and `AFTER UPDATE OF fqn, signature` (`symbols_au`) triggers. Note that `delete_file` explicitly executes `DELETE FROM symbols WHERE file_id IN ...` before `DELETE FROM files` so `AFTER DELETE` FTS5 triggers always fire reliably across SQLite builds.
- **`event_log`**: `(id, ts_unix, source, level, event_type, summary, raw_bytes, served_bytes, latency_us)` indexed by `idx_event_log_ts ON event_log(ts_unix DESC)` and pruned to the newest `5,000` rows inside `record_event` (non-fatal if the database is read-only or unavailable).

### Post-Index SQL Pass (`run_post_index_pass`)
At the end of every indexing transaction (`git_diff`, `hash_diff`, or `full`) and during v1->v2 migration, `run_post_index_pass` runs two set-based SQL updates without adding duplicate edges:
1. **In-place `MUTATES_PARAM` promotion/demotion:** Updates `edges.flow_kind` from `'CALLS'` to `'MUTATES_PARAM'` when `edge_type = 'CALLS'`, `flow_meta != ''`, and any passed slot (`arg0`, `arg1`, ...) appears in the callee symbol's comma-separated `mutates` list (and demotes back to `'CALLS'` if a callee edit removes the mutation).
2. **Graph degree & entrypoint flags:** Updates changed rows on `symbols` with exact `fan_out` (`COUNT(*)` by `source_id`), `fan_in` (`COUNT(*)` by `target_fqn`), and `is_entrypoint = 1` where an incoming edge has `flow_kind = 'XML_MAPS_TO'`.

### Why `edges.target_ref` Is an Indexed String (Not a Foreign Key)
`edges.source_id` references `symbols(id) ON DELETE CASCADE`, whereas `edges.target_ref` stores a `TEXT` FQN or unqualified method name without a foreign key constraint. This design ensures:
1. **Incremental Indexing Independence:** Files can be indexed or deleted in any order—even in parallel—without foreign-key violations when `A.java` calls `B.java` before `B.java` is inserted or after `B.java` is temporarily replaced.
2. **External & Third-Party Targets Preserved:** Calls to JDK/library types (`java.lang.String`, `println`) and unresolved framework bindings remain inspectable (`unknown` targets do not get dropped).
3. **Dirty Overlay Stitching:** Uncommitted working-tree edges (`OverlayEdge`) join seamlessly against committed SQLite target FQNs (and vice versa) inside `MergedGraph` at query time.

---

## 6. Cadence-Agnostic Indexing, Hot Overlay & Query Engine

### Incremental Indexing (`src/index_engine.rs`)
- Subprocesses invoke `git` directly via `Command::new("git")` (never `sh` or `cmd`), applying Windows `CREATE_NO_WINDOW` (`0x0800_0000`) so IDE/MCP hosts never flash console windows.
- **Mode Selection:**
  1. **`git_diff`:** Used when `!full`, `!ignores_changed`, `meta['last_indexed_sha']` is set, and `git -C <repo> -c core.quotepath=false diff --name-status -z <prev_sha> HEAD` exits 0. Parses NUL-delimited `A`, `M`, `D`, `R<score>`, `C<score>` entries, parses only modified/added/renamed indexable files in parallel via `rayon`, and applies deletes + upserts atomically inside a single `TransactionBehavior::Immediate` SQLite transaction.
  2. **`hash_diff`:** Triggered automatically on initial index, in non-Git directories, when `custom_ignores` change, or if `git diff` fails (e.g., force-push or rebased SHA). Walks the repo with `walk_repo`, compares hex `xxh3_64` digests against `files.xxhash`, and parses only added or hash-changed files while deleting missing paths.
  3. **`full`:** Re-parses every matched file (`--full`).

### In-Memory Dirty Hot Overlay (`src/overlay.rs`)
Before executing `search_symbols`, `read_symbol`, `trace_impact`, `/api/stats`, or `/api/trace`, `build_hot_overlay`:
1. Runs `git -C <repo> -c core.quotepath=false status --porcelain -z -uall` (degrading cleanly to an empty `HotOverlay` in non-Git repositories or on non-zero `git` exit).
2. Records every changed, untracked (`??`), renamed (old & new paths), or deleted indexable file path into `shadowed_paths` so stale baseline SQLite rows are hidden without ever mutating the SQLite database.
3. Parses dirty and untracked on-disk files (`status != 'D'`) in parallel with `rayon` into `HotOverlay { shadowed_paths, symbols, edges }`.

### Search, Byte Slicing & Cycle-Safe Multi-Hop BFS (`src/query.rs`)
- **`search_symbols`:** Uses `symbols_fts MATCH '"term"*'` ordered by `bm25(symbols_fts)` when the query contains only alphanumerics/`_`/whitespace, falling back to escaped `SQL LIKE` on `fqn`/`short_name`/`signature` whenever punctuation (`/`, `.`, `:`) is present. Excludes `shadowed_paths`, merges matching `OverlaySymbol` entries, ranks exact -> prefix -> dirty -> FQN, and truncates to `limit`.
- **`read_symbol`:** Resolves matches across three precedence tiers (exact `fqn`, exact `short_name`, `.target` FQN suffix), slices exact `start_byte..end_byte` bytes from disk (CRLF/LF-safe), and when `include_callees` is true resolves `CALLS`, `IMPLEMENTS`, and `XML_MAPS_TO` target signatures across both `HotOverlay` and non-shadowed SQLite symbols.
- **`trace_impact`:** Constructs `MergedGraph` over non-shadowed SQLite symbols/edges + `HotOverlay` symbols/edges, resolving:
  1. Exact FQN-to-FQN links,
  2. Low-confidence (`< 100`) unqualified `CALLS` short-name links to methods/constructors,
  3. `XML_MAPS_TO` class links expanded into entry methods of the target servlet/filter class,
  4. Polymorphic `IMPLEMENTS` / `EXTENDS` links expanded between matching interface/superclass methods and implementing/subclass methods, and
  5. Hop-1 type-to-method `MEMBER` links when tracing downstream (`down`/`both`) from a `class`, `interface`, `record`, or `enum`.
  Executes a visited-set-guarded BFS bounded to `1..=5` hops (`visited` tracks node indices per direction, eliminating infinite loops on mutual recursion).

---

## 7. MCP Protocol & Hardened Localhost HTTP Server

### Stdio MCP Server (`src/mcp.rs`)
- **Dual-Framing Auto-Detection (`read_next_message`):** Skips empty lines and inspects the first non-whitespace byte of each message: `{` triggers newline-delimited JSON; `Content-Length:` triggers HTTP-header framing (`\r\n\r\n` + exact `N` UTF-8 bytes). Responses always mirror the incoming frame format. Notifications (messages omitting `"id"`) emit no reply per JSON-RPC 2.0.
- **Zero-Config Cold Start & Compact Behavioral Slicing:** Tool invocations call `ensure_indexed` automatically, run inside `EventSourceGuard::enter("mcp")` so all `event_log` entries carry `source = "mcp"`, and truncate plain-text outputs at `16,000` characters (`MAX_TOOL_OUTPUT_CHARS`). When `faggio_symbol` returns a method slice with non-empty behavioral data, `format_symbol_behavior_line` prepends non-empty/non-zero fields (`effects=... mutates=... transforms=... fan_in=... fan_out=...`) directly above the slice. `stdout` carries strictly JSON-RPC frames.

### Hardened Localhost HTTP Server (`src/ui_server.rs`)
- **Pure Testable Router:** `handle_http_request(store, session_token, req) -> HttpResponse` is completely decoupled from `TcpListener` accept threads in `serve_ui`, allowing integration tests to verify security, HTML embedding, and API contracts in memory.
- **Security & Version Injection:**
  - `serve_ui` binds strictly to `127.0.0.1:<port>` (`--port 0` supported).
  - Requests lacking a localhost `Host` header (`localhost`, `127.0.0.1`, `[::1]`, `::1`, with optional numeric port) are rejected with `403 Forbidden`.
  - `GET /` injects a process-unique 16-hex `xxh3_64` `session_token` (`__FAGGIO_SESSION_TOKEN__` -> `window.__FAGGIO_TOKEN__`) and the crate version (`__FAGGIO_VERSION__` -> `env!("CARGO_PKG_VERSION")`) into `include_str!("ui/index.html")`.
  - All `/api/*` routes verify `X-Faggio-Token` via constant-time byte comparison (`401 Unauthorized` on mismatch/absence) and tag telemetry with `EventSourceGuard::enter("ui")`.
- **Swimlane Assignment (`build_swimlane_graph`):**
  - Lane `0`: Clean `xml_*` nodes (`xml_endpoint`, `xml_listener`).
  - Lane `1`: Clean `interface` nodes and clean superclasses/targets of `IMPLEMENTS` / `EXTENDS` edges.
  - Lane `2`: Concrete clean classes, constructors, methods, fields, or external symbols.
  - Lane `3`: Any node where `is_dirty == true` (modified, untracked, or touching a dirty overlay edge).
- **Bounded Behavioral Graph Endpoint (`GET /api/graph`):**
  - Resolves `symbol` cleanly by exact `fqn`, short-name SQL fallback, or `symbols_fts` prefix lookup (`400 Bad Request` if `symbol` is empty).
  - Bounds traversal cleanly: `hops` defaults to `2` (clamped `1..=3`), `direction` accepts `in | out | both` (default `both`), `limit` defaults to `150` (clamped `10..=300`, `max_links = limit * 4`, setting `truncated = true` when exceeded).
  - Supports `only_behavioral=true` (filters out plain `CALLS` edges unless targeting a node with `effects != ''`) and `bubble_effects=true` (runs a 2-hop upstream in-memory pass attaching derived `~EFFECT` tags into `derived_effects` and `effects` in the JSON response without mutating SQLite).
  - Queries use prepared SQLite statements backed by `idx_edges_src_flow` and `idx_edges_dst_flow`, returning `{ root_id, truncated, nodes, links }`.

---

## 8. Contributor Guide: Adding a New Language (e.g., Python or TypeScript)

`faggio` isolates parsing and graph extraction behind [`LanguageSupport`](../src/lang/mod.rs). Follow these four steps to add a new language:

1. **Add the Grammar Dependency in `Cargo.toml`**
   Add the Tree-sitter grammar crate (e.g. `tree-sitter-python` or `tree-sitter-typescript`) under `[dependencies]` alongside `tree-sitter = "0.25"`.

2. **Create `src/lang/<lang>.rs` Implementing `LanguageSupport`**
   - Implement `id(&self) -> &'static str` (lowercase identifier, e.g. `"python"`) and `extensions(&self) -> &[&'static str]` (lowercase without dots, e.g. `&["py"]`).
   - Initialize a `thread_local!` `tree_sitter::Parser` so `rayon` worker threads avoid re-allocating parsers.
   - Implement `skeletonize(&self, rel_path: &str, src: &[u8])`: collect body byte ranges `(node.start_byte(), node.end_byte())` for function/method/class/lambda bodies as appropriate, splice `{ ... }` (or `# ...`) directly over `&[u8]` slices (never split on `\n`), and report `root.has_error()` in `SkeletonResult`.
   - Implement `extract_graph(&self, rel_path: &str, src: &[u8])`: emit `RawSymbol` entries with exact `start_byte..end_byte` and 1-based `start_line..end_line`, plus `RawEdge` entries (`CALLS`, `EXTENDS`, `IMPLEMENTS`, `FIELD_TYPE`, etc.) using `confidence = 100` when resolved and `confidence = 70` when ambiguous/unqualified.

3. **Register the Language in `src/lang/mod.rs`**
   Declare `pub mod <lang>;` in `src/lang/mod.rs` and register it inside `LanguageRegistry::default()`:
   ```rust
   registry.register(Box::new(<Lang>Support));
   ```
   Once registered, `walk_repo`, `index_repository`, `build_hot_overlay`, `generate_skeletons`, `faggio mcp`, and `faggio ui` pick up the new extensions automatically.

4. **Add Tests in `tests/integration.rs`**
   Add unit/integration tests using `TempDir` and `CacheStore::with_base_dir` covering:
   - AST skeleton reduction and `\r\n` + syntax-error handling,
   - Symbol/edge extraction and SQLite + FTS5 persistence,
   - `read_symbol` byte slicing and `trace_impact` graph traversal (including dirty working-tree edits).
