# faggio

**Cross-platform Rust AST skeletonizer, SQLite WAL + FTS5 symbol/dispatch graph engine, dirty working-tree overlay, MCP `stdio` server, and localhost graph explorer.**

`faggio` lets coding agents and developers navigate large multi-language repositories (Java and XML) without dumping entire files into context windows. Instead of full-file reads or unindexed text scans, `faggio` delivers ~75–90% token reduction on typical class bodies via byte-exact Tree-sitter AST pruning, SQLite full-text search, byte-offset symbol slicing, and bounded multi-hop dependency tracing.

---

## Core Value Proposition

| Technique | What `faggio` Does | Why It Saves Tokens & Time |
|---|---|---|
| **AST & XML Skeletonization** | Strips Java method, constructor, compact record constructor, and `static { ... }` blocks down to `{ ... }` over raw UTF-8 bytes; compresses verbose XML down to element hierarchy + routing/identity attributes. | Preserves signatures, types, fields, Javadoc/comments, and routing wiring at a fraction of the token cost (~75–90% reduction on multi-method classes). |
| **Byte-Exact Symbol Slicing** | Stores `start_byte..end_byte` spans per symbol in SQLite and slices exact raw bytes directly from disk (`read_symbol` / `faggio_symbol`), with optional 1-line callee/interface/XML target signatures. | Agents read only the 15-line method they need instead of an entire 800-line source file. |
| **Bounded Dispatch & Call Graph** | Links `web.xml` servlets/filters/listeners (`XML_MAPS_TO`), inheritance (`IMPLEMENTS`, `EXTENDS`), fields (`FIELD_TYPE`), and resolved calls (`CALLS`) across clean and dirty files using cycle-safe BFS (`1..=5` hops). | Answers "what route hits this implementation?" or "who calls this interface method?" cleanly without combinatorial grep cascades. |
| **Live Dirty Hot Overlay** | Reads `git status --porcelain -z -uall` per query, parses modified/untracked files in parallel in RAM, and shadows stale SQLite rows without mutating the baseline DB. | Edits remain immediately searchable and traceable before running `git commit` or `faggio index`. |
| **Zero-Write External Cache** | Stores `registry.json` and per-repo SQLite WAL databases under the OS user cache directory, never writing `.db` or index artifacts inside target repositories. | Keeps target working trees and `.gitignore` untouched across clean and shared checkouts. |

---

## Feature Matrix

| Capability | Details | Surface |
|---|---|---|
| **Supported Languages** | Java (`.java` via `tree-sitter-java`), XML & `web.xml` dispatch (`.xml` via `quick-xml`) | Library, CLI, MCP, UI |
| **Incremental Indexing** | Git commit delta (`git diff --name-status -z`) with automatic streaming 64 KB `xxh3` hash-diff fallback (`--full` optional) | `faggio index`, `faggio_index`, UI |
| **Graph Persistence** | SQLite `WAL` + `NORMAL` + external-content FTS5 (`unicode61`) kept synced via `AFTER INSERT/DELETE/UPDATE` triggers | `src/store.rs` |
| **Symbol & Graph Queries** | FTS5 + punctuation `LIKE` fallback, byte-range slicing with CRLF/LF preservation, 1–5 hop `up`/`down`/`both` BFS trace | `faggio search/symbol/trace`, MCP, UI |
| **Agent Integration (MCP)** | Synchronous JSON-RPC 2.0 `stdio` server with automatic newline vs. `Content-Length` framing detection & cold-start auto-indexing | `faggio mcp` |
| **Web Explorer & Logs** | Hardened `127.0.0.1` HTTP/1.1 UI (matte green & black SPA) with 4-lane swimlane SVG graph, token telemetry charts, & `event_log` inspector | `faggio ui`, `faggio logs` |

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
- **[Localhost Web UI Manual](docs/UI_GUIDE.md)** — Launching `faggio ui`, navigating the 4-lane GitUp-style swimlane graph, inspecting source slices vs. AST skeletons, token telemetry charts, event logs, and keyboard shortcuts.
- **[Architecture & Contributor Internals](docs/INTERNALS.md)** — System topology, `fs2` locking & atomic registry writes, `xxh3` streaming walker, `LanguageSupport` trait internals, SQLite FTS5 schema & triggers, incremental indexing, dirty overlay resolution, MCP dual framing, HTTP session security, and adding a new language.
