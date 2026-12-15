# faggio Web Explorer UI Guide (`faggio ui`)

`faggio` bundles a self-contained, offline-ready web explorer (`src/ui/index.html`) served over a hardened localhost HTTP/1.1 server (`src/ui_server.rs`). All UI assets render with zero external CDN requests in a matte green and black theme (`#0b0e0c` canvas, `#111613` surfaces, `#3ddc84` phosphor green accents, `#a3e635` uncommitted dirty highlights).

---

## 1. Launching the Web UI

Start the server against the current directory or an explicit repository path:

```bash
# Index (if needed) and serve the current directory on the default port (7842)
faggio ui . --port 7842

# Target a specific repository
faggio ui /path/to/repo --port 7842

# Let the OS assign an ephemeral available port (printed to stderr)
faggio ui . --port 0
```

Look for the listening URL printed to `stderr`:
```text
faggio UI listening on http://127.0.0.1:7842/
```

Open `http://127.0.0.1:7842/` in your browser. Press `Ctrl+C` in the terminal to stop the server.

### Startup Behavior & Session Security
- When launched with `[path]` (or without `[path]` when `.git` is present, `.` is already indexed, or no repositories are registered yet), `faggio ui` runs `ensure_indexed` automatically so graphs appear immediately on first load.
- The HTTP server binds strictly to `127.0.0.1`, validates localhost `Host` headers (`403 Forbidden` otherwise), injects a per-session 16-character `xxh3_64` token into `GET /` (`window.__FAGGIO_TOKEN__`), and requires that token in the `X-Faggio-Token` header on every `/api/*` request (`401 Unauthorized` otherwise).

---

## 2. Interface Tour

### Top Header Bar
- **Repo Switcher Dropdown:** Switch instantly between any repository registered in `registry.json` (`<tail> (<8-char hash>)`).
- **Baseline & Dirty Counters:** Displays the indexed Git `sha` prefix (`no-git` if unversioned), `files`, `symbols`, `edges`, and live uncommitted `dirty` file count from `HotOverlay`.
- **View Switcher Tabs:** Switch between **Graph Explorer**, **Token Telemetry**, and **Event Logs**.
- **Re-Index Button:** Sends `POST /api/index` to checkpoint incremental `git_diff` / `hash_diff` updates into SQLite and immediately refreshes the search list, counters, and telemetry.

### Left Search Rail & Keyboard Shortcuts
- **Instant Symbol Search:** Filters symbols in real time (`GET /api/search`). Supports FTS5 prefix terms (`ChargeServlet`) as well as punctuation paths/routes (`/charge`, `com.acme.web`). When the search box is empty, `faggio` browses top routes, contracts, types, and any active `[dirty]` symbols.
- **Kind Filter Pills:** Narrow results to `all`, `xml_endpoint`, `interface`, `class`, or `method`.
- **`[dirty]` Badges:** Uncommitted modifications and untracked working-tree symbols appear at the top with bright chartreuse `[dirty]` tags while stale baseline versions from modified or deleted files are hidden.
- **Keyboard Navigation:**
  - `/` — Focus and select the search input from anywhere outside text inputs.
  - `ArrowDown` / `ArrowUp` — Move selection through search hits.
  - `Enter` — Trace the selected symbol in the swimlane graph and load it into the inspector.

---

## 3. GitUp-Style 4-Lane Swimlane Graph (`Graph Explorer`)

Selecting a hit from the search rail (or clicking an outgoing target in the inspector) calls `GET /api/trace` and renders an SVG directed dependency graph organized into **four deterministic vertical swimlanes**:

| Lane | Title | What Appears Here |
|---|---|---|
| **Lane 0** | **XML Routes** | Clean `web.xml` symbols (`xml_endpoint` URL patterns and `xml_listener` entries). |
| **Lane 1** | **Contracts (Interfaces / Base)** | Clean `interface` declarations and clean superclasses/contracts referenced via `IMPLEMENTS` or `EXTENDS`. |
| **Lane 2** | **Concrete Classes & Methods** | Clean concrete `class`/`record`/`enum` types, constructors, methods, fields, and unresolved external call targets. |
| **Lane 3** | **Uncommitted `[dirty]` Overlay** | Any symbol residing in a modified or untracked working-tree file—even before `git commit` or `faggio index`. |

### Graph Controls & Visual Cues
- **Toolbar Controls:** Choose traversal direction (**Dir:** `both`, `down`, `up`) and hop limit (**Hops:** `1`..`5`), or click **Trace** to refresh the current seed.
- **Edge Connectors:** Curved cubic Bézier paths link nodes across lanes with inline edge labels:
  - `XML_MAPS_TO` (bright green `#3ddc84`) — maps `web.xml` routes/listeners to Java target classes and entry methods.
  - `IMPLEMENTS` / `EXTENDS` / `CALLS` / `FIELD_TYPE` / `MEMBER` (forest green `#238636` for clean edges; chartreuse `#a3e635` when crossing `[dirty]` overlay changes).
- **Seed & Node Borders:** The active `seed_fqn` node is outlined in bright green (`#3ddc84`), while dirty nodes are highlighted in `#a3e635`.
- **Inspect vs. Recenter:** Clicking **any node in the swimlane SVG** loads that node's source slice, skeleton, and outgoing targets into the Right Inspector Drawer without discarding your current trace. Clicking a target inside **Outgoing Targets** in the inspector centers a fresh trace on that target.

---

## 4. Right Inspector Drawer

Shows detailed code for the currently inspected symbol (`GET /api/symbol?...&callees=true&skeleton=true`):
- **Header Metadata:** Full `fqn`, optional `[dirty]` badge, `rel_path:start_line..end_line`, and symbol `kind`.
- **Exact Source Slice vs. AST Skeleton Toggle:**
  - **Exact Source Slice:** Displays the raw `start_byte..end_byte` slice read directly from disk (preserving original `\r\n` / `\n` formatting) and shows percentage saved compared to reading the entire source file (`% vs file`).
  - **AST Skeleton:** Displays the full-file stripped skeleton (`{ ... }` method bodies for Java, collapsed `...` text for XML) along with exact token reduction (`-X.X% tok`).
- **Outgoing Targets:** Lists outgoing `CALLS`, `IMPLEMENTS`, and `XML_MAPS_TO` edges with confidence scores (`conf=100` vs `conf=70`), resolved FQNs, and one-line signatures. Click any entry to jump and trace downstream from that symbol.

---

## 5. Token Telemetry Dashboard (`Token Telemetry`)

Aggregates live measurements persisted in SQLite `event_log` across CLI, MCP, UI, and indexer runs:
- **KPI Cards:** Total **Raw Tokens**, **Served Tokens**, cumulative **% Saved** (`((raw - served) / raw) * 100`), **Avg Latency** (`µs`), and **Total Events** (bounded up to the newest 5,000 events).
- **Per-Tool SVG Chart:** Grouped bar chart comparing Raw Tokens (`#238636`) vs. Served Tokens (`#3ddc84`) for each instrumented operation (`skeleton`, `symbol`, `trace`, `search`, `index`), labeled with per-tool reduction `%`.
- **Recent Token-Saving Queries Table:** Shows timestamp, caller `source`, tool/event type, query summary, `Raw -> Served` token counts, `%` saved, and latency in microseconds (`µs`).

---

## 6. Event Logs Inspector (`Event Logs`)

Provides a filterable view of `GET /api/logs` backed by SQLite `event_log`:
- **Source Filter Pills:** `all`, `mcp`, `cli`, `ui`, `indexer`.
- **Severity Filter Pills:** `all`, `info` (normal operations), `warn` (e.g., symbol or trace target not found), `error` (e.g., invalid MCP tool arguments or unknown tool requests).
- **Text Filter:** Client-side substring filtering against event summaries and event types.
- **Auto (2s) & Refresh:** Toggle automatic 2-second polling when actively debugging live agent MCP tool calls (`faggio mcp`) alongside the UI.
