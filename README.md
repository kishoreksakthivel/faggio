# faggio (`v1.2.0`)

**Cross-platform Rust AST skeletonizer, SQLite WAL + FTS5 symbol/behavioral graph engine, dirty working-tree overlay, MCP `stdio` server, and localhost interactive graph explorer.**

`faggio` lets coding agents and developers navigate large multi-language repositories (Java and XML) without dumping entire files into context windows. Instead of full-file reads or unindexed text scans, `faggio` delivers ~75–90% token reduction on typical class bodies via byte-exact Tree-sitter AST pruning, SQLite full-text search, byte-offset symbol slicing, single-pass behavioral data-flow & external I/O sink extraction, and bounded multi-hop dependency tracing.

---

## Core Value Proposition

| Technique | What `faggio` Does | Why It Saves Tokens & Time |
|---|---|---|
| **AST & XML Skeletonization** | Strips Java method, constructor, compact record constructor, and `static { ... }` blocks down to `{ ... }` over raw UTF-8 bytes; compresses verbose XML down to element hierarchy + routing/identity attributes. | Preserves signatures, types, fields, Javadoc/comments, and routing wiring at a fraction of the token cost (~75–90% reduction on multi-method classes). |
| **Byte-Exact Symbol Slicing** | Stores `start_byte..end_byte` spans per symbol in SQLite and slices exact raw bytes directly from disk (`read_symbol` / `faggio_symbol`), with optional 1-line callee/interface/XML target signatures and compact behavioral annotations (`effects`, `mutates`, `transforms`, `fan_in`, `fan_out`). | Agents read only the 15-line method they need and immediately see its side effects and I/O sinks instead of reading an entire 800-line file. |
| **Bounded Dispatch & Behavioral Graph** | Links `web.xml` servlets/filters/listeners (`XML_MAPS_TO`), inheritance (`IMPLEMENTS`, `EXTENDS`), fields (`FIELD_TYPE`, `WRITES_FIELD`), calls (`CALLS`), and in-place promoted argument mutations (`MUTATES_PARAM`) across clean and dirty files using cycle-safe BFS (`1..=5` hops for CLI/MCP traces, `1..=3` hops for `/api/graph`). | Answers "what route hits this implementation?", "who mutates this argument?", or "which callers reach DB/HTTP/File sinks?" cleanly without grep cascades. |
| **MaD External I/O Sinks & Lineage** | Single-pass Tree-sitter extraction classifies external sinks (`DB_IO`, `HTTP_OUT`, `FILE_IO`, `XML_IO` via `src/mad_sinks.rs`), class-field writes, container/setter mutations (`arg0`, `this.<field>`), and parameter-to-return `transforms`. | Surfaces architectural boundaries, side effects, and centrality (`fan_in`/`fan_out`) with zero extra disk reads. |
| **Live Dirty Hot Overlay** | Reads `git status --porcelain -z -uall` per query, parses modified/untracked files in parallel in RAM, and shadows stale SQLite rows without mutating the baseline DB. | Edits remain immediately searchable and traceable before running `git commit` or `faggio index`. |
| **Zero-Write External Cache** | Stores `registry.json` and per-repo SQLite WAL databases under the OS user cache directory, never writing `.db` or index artifacts inside target repositories. | Keeps target working trees and `.gitignore` untouched across clean and shared checkouts. |

---

## Feature Matrix

| Capability | Details | Surface |
|---|---|---|
| **Supported Languages** | Java (`.java` via `tree-sitter-java`), XML & `web.xml` dispatch (`.xml` via `quick-xml`) | Library, CLI, MCP, UI |
| **Incremental Indexing** | Git commit delta (`git diff --name-status -z`) with automatic streaming 64 KB `xxh3` hash-diff fallback (`--full` optional) | `faggio index`, `faggio_index`, UI |
| **Graph Persistence** | SQLite `WAL` + `NORMAL`, `PRAGMA user_version = 2` (behavioral columns, covering flow indexes, post-index SQL pass), and external-content FTS5 (`unicode61`) synced via triggers | `src/store.rs` |
| **Behavioral Extraction** | Single-pass Java behavioral analyzer + Models-as-Data I/O sink lookup (`DB_IO`, `HTTP_OUT`, `FILE_IO`, `XML_IO`), `WRITES_FIELD`, `mutates`, `transforms`, `MUTATES_PARAM` promotion | `src/mad_sinks.rs`, `src/lang/java.rs` |
| **Symbol & Graph Queries** | FTS5 + punctuation `LIKE` fallback, byte-range slicing with CRLF/LF preservation, 1–5 hop `up`/`down`/`both` BFS trace, bounded `/api/graph` query | `faggio search/symbol/trace`, MCP, UI |
| **Agent Integration (MCP)** | Synchronous JSON-RPC 2.0 `stdio` server with automatic newline vs. `Content-Length` framing detection, cold-start auto-indexing, & compact `faggio_symbol` behavioral fields | `faggio mcp` |
| **Web Explorer & Logs** | Hardened `127.0.0.1` HTTP/1.1 UI (single-file offline SPA) with **Swimlane Trace** (4-lane SVG), Neo4j-style **Behavioral Graph** (60 FPS HTML5 `<canvas>` physics + `idea://open` links), telemetry charts, & `event_log` inspector | `faggio ui`, `faggio logs` |

---

## Installation & Build

### Prerequisites
- Rust toolchain (Edition 2021, `cargo` and `rustc`)
- `git` on `PATH` (optional; non-Git folders and environments without `git` automatically fall back to streaming `xxh3` hashing)

### Building the Release Binary

The release profile enables full LTO (`lto = true`, `codegen-units = 1`, `strip = true`) in [`Cargo.toml`](Cargo.toml).

**Linux & macOS:**
```bash
cargo build --release
# Binary written to: ./target/release/faggio
```

**Windows (PowerShell):**
```powershell
cargo build --release
# Binary written to: .\target\release\faggio.exe
```

> **Windows Note (Workspace Paths Containing Apostrophes or Spaces):**
> If your workspace path includes an apostrophe (for example `C:\Kishore's Files\...`), MinGW/GCC linkers can fail while expanding `@file` response arguments on proc-macros. Point `CARGO_TARGET_DIR` at an apostrophe-free path before building or testing:
> ```powershell
> $env:CARGO_TARGET_DIR = "C:\winlibs\faggio-target"
> cargo build --release
> ```

See [docs/GUIDE.md](docs/GUIDE.md) for adding `faggio` to your system `PATH` cleanly.

---

## 60-Second CLI Quickstart

```bash
# 1. Index a repository (stores cache outside the repo in your OS cache dir)
faggio index /path/to/java-repo

# 2. Check registered repositories and custom ignores
faggio repos

# 3. Inspect AST token savings on a file or directory
faggio skeleton /path/to/java-repo/src --stats-only
faggio skeleton /path/to/java-repo/src/com/acme/web/ChargeServlet.java

# 4. Search across indexed + uncommitted working-tree symbols
faggio search "charge" --repo /path/to/java-repo

# 5. Slice exact disk bytes of a symbol along with its callee signatures
faggio symbol com.acme.web.ChargeServlet.doPost --callees --repo /path/to/java-repo

# 6. Trace upstream routes or downstream calls/implementations (up to 5 hops)
faggio trace /charge --direction down --hops 3 --repo /path/to/java-repo

# 7. View telemetry & event logs
faggio logs /path/to/java-repo --limit 25

# 8. Launch the localhost Web Explorer UI on http://127.0.0.1:7842
faggio ui /path/to/java-repo --port 7842
```

---

## Quick MCP Setup

Add `faggio mcp` to your AI coding client so agents can call `faggio_search`, `faggio_skeleton`, `faggio_symbol`, `faggio_trace`, and `faggio_index` (all queries auto-index unindexed repositories on first call):

**Claude Code:**
```bash
claude mcp add faggio -- faggio mcp
```

**Cursor (`~/.cursor/mcp.json`) / Antigravity (`~/.gemini/antigravity/mcp_config.json`):**
```json
{
  "mcpServers": {
    "faggio": {
      "command": "faggio",
      "args": ["mcp"]
    }
  }
}
```

For Windows path examples, Claude Desktop setup, and recommended agent prompt instructions, see [docs/GUIDE.md](docs/GUIDE.md).

---

## Documentation Suite

- **[User & MCP Setup Guide](docs/GUIDE.md)** — Installation, `PATH` setup, every CLI subcommand, Claude Code / Cursor / Antigravity / Claude Desktop MCP setup, agent rule snippets, and troubleshooting.
- **[Localhost Web UI Manual](docs/UI_GUIDE.md)** — Launching `faggio ui`, switching between the 4-lane Swimlane Trace and the Neo4j-style Behavioral Graph canvas explorer, behavioral filters & visual encoding, IntelliJ `idea://open` deep-links, telemetry charts, event logs, and keyboard shortcuts.
- **[Architecture & Contributor Internals](docs/INTERNALS.md)** — System topology, `fs2` locking & atomic registry writes, `xxh3` streaming walker, `LanguageSupport` & `mad_sinks` behavioral extraction, SQLite schema v2 migration & post-index pass, dirty overlay resolution, MCP dual framing, bounded `/api/graph` & HTTP session security, and adding a new language.
