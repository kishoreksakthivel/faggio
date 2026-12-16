# faggio Setup & Usage Guide

This guide walks through building `faggio` from source, placing the binary on your `PATH`, indexing repositories, running CLI queries, configuring global MCP integration across coding assistants, and troubleshooting common setups.

---

## 1. Building & Installing `faggio`

### Requirements
- **Rust toolchain** (`rustc` and `cargo`, edition `2021`)
- **Git** installed on `PATH` (recommended for commit-diff incremental updates and live dirty-file overlays; `faggio` falls back to `xxh3` file hashing without Git)

### Step 1: Build the Optimized Release Binary

From the repository root:

**macOS & Linux:**
```bash
cargo build --release
```
Output binary: `./target/release/faggio`

**Windows (PowerShell):**
```powershell
cargo build --release
```
Output binary: `.\target\release\faggio.exe`

> **Windows Apostrophe Path Workaround:**
> If the repository lives inside a folder containing an apostrophe (such as `C:\Kishore's Files\...`), MinGW `gcc`/`collect2` may fail expanding response files when compiling proc-macros. Set `CARGO_TARGET_DIR` to an apostrophe-free folder first:
> ```powershell
> $env:CARGO_TARGET_DIR = "C:\winlibs\faggio-target"
> cargo build --release
> ```
> In that case, the release binary is produced at `C:\winlibs\faggio-target\release\faggio.exe`.

### Step 2: Add `faggio` to Your System `PATH`

Copy the release executable into a stable directory already in your `PATH` (or add its folder to `PATH`):

**macOS & Linux:**
```bash
mkdir -p ~/.local/bin
cp ./target/release/faggio ~/.local/bin/faggio
# Ensure ~/.local/bin is in PATH (e.g. ~/.zshrc or ~/.bashrc):
export PATH="$HOME/.local/bin:$PATH"
```

**Windows (PowerShell):**
```powershell
New-Item -ItemType Directory -Force -Path "$env:USERPROFILE\bin" | Out-Null
Copy-Item "C:\winlibs\faggio-target\release\faggio.exe" "$env:USERPROFILE\bin\faggio.exe"
# Add once to your User PATH (takes effect in new terminals):
$current = [Environment]::GetEnvironmentVariable("Path", "User")
if ($current -notlike "*$env:USERPROFILE\bin*") {
    [Environment]::SetEnvironmentVariable("Path", "$current;$env:USERPROFILE\bin", "User")
}
```

### Step 3: Verify Installation

```bash
faggio --help
faggio --version
# Expected version: faggio 1.2.0
```

You should see the nine subcommands: `index`, `repos`, `skeleton`, `search`, `symbol`, `trace`, `mcp`, `ui`, and `logs`.

---

## 2. Core CLI Workflows

`faggio` stores all index metadata and SQLite databases outside your source repositories under your system cache directory:
- **Windows:** `%LOCALAPPDATA%\faggio\`
- **macOS:** `~/Library/Caches/faggio/`
- **Linux:** `$XDG_CACHE_HOME/faggio/` (or `~/.cache/faggio/`)

### Indexing Repositories (`faggio index`)

```bash
# Index the current repository incrementally
faggio index

# Index a specific path and persist custom ignored directories
faggio index /path/to/repo --ignore generated --ignore vendor/legacy

# Force a full re-parse of all indexed files
faggio index /path/to/repo --full
```

`faggio index` prints the canonical repository path, 16-character `repo_hash`, cache SQLite `db_path`, indexing mode (`git_diff`, `hash_diff`, or `full`), elapsed milliseconds, parsed/deleted/unchanged counts, symbol/edge counts, and per-language file totals. On each indexing commit (`git_diff`, `hash_diff`, or `full`), `faggio` also runs a transactional post-index SQL pass computing `fan_in`, `fan_out`, and `is_entrypoint` (`1` for `XML_MAPS_TO` targets) and promoting `CALLS` edges to `MUTATES_PARAM` when passed arguments match mutated callee parameters.

Custom `--ignore` entries are stored in `registry.json` and reused by subsequent queries and overlays. Note that adding new `--ignore` patterns triggers a `hash_diff` walk on that run so newly excluded paths are cleanly removed.

### Listing Registered Repositories (`faggio repos`)

```bash
faggio repos
```

Displays every cached repository's `repo_hash`, canonical `root_path`, indexed file count, Unix timestamp of last index, saved `custom_ignores`, and `db_path`.

### Generating Token-Reduced AST Skeletons (`faggio skeleton`)

```bash
# Generate skeletons for a whole directory
faggio skeleton ./src

# Summarize raw vs. skeleton tokens without printing code
faggio skeleton ./src --stats-only

# Skeletonize a single Java or XML file
faggio skeleton ./src/main/webapp/WEB-INF/web.xml
```

Java method, constructor, compact record constructor, and `static { ... }` bodies collapse to `{ ... }`, while XML collapses repetitive text/CDATA payloads to `...` and retains structural tags plus key routing/identity attributes (`id`, `name`, `class`, `type`, `path`, `url-pattern`, `servlet-name`, `servlet-class`, `bean`, `ref`).

If the target file lives inside a registered repository, `faggio skeleton` automatically records raw vs. served byte telemetry in that repository's `event_log`.

### Searching Symbols (`faggio search`)

```bash
# Full-text prefix search via SQLite FTS5
faggio search ChargeServlet --repo .

# Punctuation queries (URLs, FQNs) fall back to escaped SQL LIKE automatically
faggio search "/charge" --repo .

# Filter by kind (class, interface, record, enum, constructor, method, field, xml_endpoint, xml_listener)
faggio search charge --kind method --limit 10 --repo .
```

Uncommitted edits and untracked files appear in results immediately with a `[dirty]` marker, while committed symbols inside modified or deleted files are shadowed cleanly.

### Reading Exact Source Slices (`faggio symbol`)

```bash
# Look up by FQN, short name, or Type.member suffix
faggio symbol com.acme.web.ChargeServlet.doPost --repo .

# Include outgoing CALLS, IMPLEMENTS, and XML_MAPS_TO target signatures
faggio symbol doPost --callees --repo .
```

Reads exact `start_byte..end_byte` ranges directly from disk (preserving both `\r\n` and `\n` line endings) without loading unrelated code. In MCP responses (`faggio_symbol`), methods with extracted behavioral attributes include a compact summary line ahead of the source slice (for example `effects=DB_IO,HTTP_OUT mutates=arg0,this.status transforms=OrderRequest->Receipt fan_in=3 fan_out=4`), omitting any empty or zero fields to minimize tokens.

### Tracing Multi-Hop Dependencies (`faggio trace`)

```bash
# Trace downstream from a web.xml endpoint across servlet -> interface -> implementation
faggio trace /charge --direction down --hops 3 --repo .

# Trace upstream callers and XML routes hitting an implementation method
faggio trace StripePayment.charge --direction up --hops 4 --repo .

# Explore both directions (default: direction=both, hops=2, max=5)
faggio trace PaymentInterface.charge --repo .
```

`faggio trace` traverses the merged baseline + `[dirty]` overlay graph across `XML_MAPS_TO`, `CALLS`, `MUTATES_PARAM`, `WRITES_FIELD`, `IMPLEMENTS`, `EXTENDS`, `FIELD_TYPE`, and hop-1 class `MEMBER` links, bounded cleanly between `1` and `5` hops without infinite loops on recursive calls.

### Inspecting Telemetry & Event Logs (`faggio logs`)

```bash
# View the latest 50 events for a repository
faggio logs .

# Filter by source (mcp, cli, ui, indexer) and severity (info, warn, error)
faggio logs . --source mcp --level info --limit 100
faggio logs . --level warn --limit 20
```

### Launching the Web UI (`faggio ui`)

```bash
faggio ui . --port 7842
```

Starts the hardened offline web UI featuring both the **Swimlane Trace** view and the Neo4j-style interactive **Behavioral Graph** explorer (`/api/graph`). See [docs/UI_GUIDE.md](UI_GUIDE.md) for full details on using the web explorer.

---

## 3. Global MCP Configuration for AI Coding Assistants

Running `faggio mcp` starts a synchronous JSON-RPC 2.0 server over `stdin`/`stdout` with automatic framing detection (line-delimited JSON and `Content-Length` headers). Tool calls automatically invoke `ensure_indexed`, so agents work immediately even in repositories you have not manually indexed beforehand.

Available MCP tools:
1. `faggio_skeleton` — File/directory AST/XML skeletons or token statistics (`path`, optional `stats_only`).
2. `faggio_search` — Hybrid FTS5 + dirty-overlay symbol search (`query`, optional `kind`, `limit`, `path`).
3. `faggio_symbol` — Exact disk source slices with optional callee/target signatures (`fqn`, optional `callees`, `min_confidence`, `path`), plus compact behavioral metadata (`effects`, `mutates`, `transforms`, `fan_in`, `fan_out`) when non-empty.
4. `faggio_trace` — Multi-hop `up`/`down`/`both` call, inheritance, and `web.xml` dispatch trace (`fqn`, optional `direction`, `hops`, `path`).
5. `faggio_index` — On-demand incremental (`git_diff` / `hash_diff`) or `--full` re-index (`path`, `full`, `ignore`).

### Claude Code

Register `faggio` globally (user scope) using the Claude Code CLI:

```bash
claude mcp add --scope user faggio -- faggio mcp
```

*(On Windows, if `faggio.exe` is not on your global `PATH`, supply the full executable path, e.g. `C:\winlibs\faggio-target\release\faggio.exe`.)*

### Cursor (`~/.cursor/mcp.json`)

Add `faggio` to `~/.cursor/mcp.json` (on Windows: `%USERPROFILE%\.cursor\mcp.json`):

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

### Antigravity (`~/.gemini/antigravity/mcp_config.json`)

Add `faggio` to `~/.gemini/antigravity/mcp_config.json` (on Windows: `%USERPROFILE%\.gemini\antigravity\mcp_config.json`):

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

### Claude Desktop

Edit `claude_desktop_config.json`:
- **macOS:** `~/Library/Application Support/Claude/claude_desktop_config.json`
- **Windows:** `%APPDATA%\Claude\claude_desktop_config.json`
- **Linux:** `~/.config/Claude/claude_desktop_config.json`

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

> **Windows Path Tip for JSON Configs:**
> If you pass an explicit Windows path instead of relying on `PATH`, double backslashes or use forward slashes in JSON:
> `"command": "C:\\Users\\YourName\\bin\\faggio.exe"`

---

## 4. Recommended Agent Rule Snippet

Drop this snippet into your `CLAUDE.md`, `.cursorrules`, or global Antigravity instructions to steer coding assistants toward surgical `faggio_*` calls before reading full files:

```markdown
## Code Navigation with faggio MCP

When exploring Java or XML (`web.xml`) codebases where the `faggio` MCP server is available:
1. Run `faggio_search` to locate routes, interfaces, classes, or methods instead of broad directory globs.
2. Run `faggio_skeleton` before opening unfamiliar large `.java` or `.xml` files so you inspect structure without wasting tokens on implementation bodies.
3. Run `faggio_trace` (with `direction: "up" | "down" | "both"`, `hops: 2..5`) to trace `web.xml` URL patterns to servlets/filters, interface contracts, concrete implementations, and call chains (including uncommitted `[dirty]` edits).
4. Run `faggio_symbol` with `callees: true` to fetch exact source bytes only for the target class/method you need to modify, along with compact behavioral fields (`effects`, `mutates`, `transforms`, `fan_in`, `fan_out`) and one-line signatures of its callees.
5. Run `faggio_index` only if you want to commit new baseline ignores or checkpoint incremental changes after major branch switches (`faggio_search`/`faggio_symbol`/`faggio_trace` auto-index on cold start).
```

---

## 5. Troubleshooting

### Build Fails on Windows With MinGW/GCC Linker Error (`No such file or directory`)
If your project path contains an apostrophe (`'`), MinGW fails while reading linker response files. Set `CARGO_TARGET_DIR` outside that directory:
```powershell
$env:CARGO_TARGET_DIR = "C:\winlibs\faggio-target"
cargo test --offline
cargo build --release --offline
```

### `faggio` Falls Back to `hash_diff` Instead of `git_diff` (or Dirty Overlay Is Empty)
- `faggio` invokes `git` directly via `Command::new("git")` (never `sh` or `cmd`). Verify `git --version` works in the environment launching `faggio` / MCP.
- `git_diff` also intentionally falls back to `hash_diff` when:
  - It is the repository's first index (`last_indexed_sha` not set yet),
  - New `--ignore` directories were supplied,
  - `--full` was passed, or
  - History was rewritten (e.g., rebase/force-push) so the stored `last_indexed_sha` no longer resolves cleanly.

### Missing `tree-sitter` or Build Dependencies Offline
Ensure `Cargo.lock` dependencies are cached locally (`~/.cargo`) and run with `--offline` once fetched, or run `cargo build --release` online once to populate the Cargo cache.

### Resetting a Repository's Index Cache
All cached state for a repo lives externally under the cache folder shown by `faggio repos` (`db_path` and `registry.json`):
1. Run `faggio repos` to check the `repo_hash` and `db_path`.
2. Delete that `<repo_hash>.db` (along with `-wal` / `-shm` sidecar files if present) or re-run `faggio index <path> --full` to rebuild every table cleanly in place.
