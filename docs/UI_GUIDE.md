# faggio Web Explorer UI Guide (`faggio ui`)

`faggio` (`v1.2.0`) bundles a single-file, offline-ready web explorer (`src/ui/index.html`) embedded via `include_str!("ui/index.html")` and served over a hardened localhost HTTP/1.1 server (`src/ui_server.rs`). All UI assets render at `100%` offline parity with zero external CDN requests or npm build steps in a matte green-and-black palette (`#0a0f0d` background, `#111a16` surfaces, `#34d399` / `#10b981` emerald accents, `#a3e635` uncommitted dirty highlights, `#f59e0b` amber / `#ef4444` coral I/O sink highlights, and `#06b6d4` cyan transform highlights).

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
- The HTTP server binds strictly to `127.0.0.1`, validates localhost `Host` headers (`403 Forbidden` otherwise), injects the running version badge (`v1.2.0` from `env!("CARGO_PKG_VERSION")`) and a per-session 16-character `xxh3_64` token into `GET /` (`window.__FAGGIO_TOKEN__`), and requires that token in the `X-Faggio-Token` header on every `/api/*` request (`401 Unauthorized` otherwise).

---

## 2. Interface Tour

### Top Header Bar
- **Brand & Version:** Displays `faggio // graph` alongside the active build version pill (`v1.2.0`).
- **Repo Switcher Dropdown:** Switch instantly between any repository registered in `registry.json` (`<tail> (<8-char hash>)`).
- **Baseline & Dirty Counters:** Displays the indexed Git `sha` prefix (`no-git` if unversioned), `files`, `symbols`, `edges`, and live uncommitted `dirty` file count from `HotOverlay`.
- **View Mode Switcher & Tabs:**
  - Toggle cleanly between **`Swimlane Trace`** (4-lane SVG dependency trace) and **`Behavioral Graph`** (interactive Neo4j-style HTML5 `<canvas>` physics explorer), sharing the left search rail so switching modes immediately renders the active symbol.
  - Switch to **`Token Telemetry`** or **`Event Logs`** at any time.
- **Re-Index Button:** Sends `POST /api/index` to checkpoint incremental `git_diff` / `hash_diff` updates (including post-index behavioral promotion and `fan_in` / `fan_out` computation) into SQLite and immediately refreshes the search list, counters, and telemetry.

### Left Search Rail & Keyboard Shortcuts
- **Instant Symbol Search:** Filters symbols in real time (`GET /api/search`). Supports FTS5 prefix terms (`ChargeServlet`) as well as punctuation paths/routes (`/charge`, `com.acme.web`). When the search box is empty, `faggio` browses top routes, contracts, types, and any active `[dirty]` symbols.
- **Kind Filter Pills:** Narrow results to `all`, `xml_endpoint`, `interface`, `class`, `method`, or `field`.
- **`[dirty]` Badges:** Uncommitted modifications and untracked working-tree symbols appear at the top with bright chartreuse `[dirty]` tags while stale baseline versions from modified or deleted files are hidden.
- **Keyboard Navigation:**
  - `/` — Focus and select the search input from anywhere outside text inputs.
  - `ArrowDown` / `ArrowUp` — Move selection through search hits.
  - `Enter` — Load the selected symbol into the active graph view (**Swimlane Trace** or **Behavioral Graph**) and open it in the right inspector drawer.

---

## 3. GitUp-Style 4-Lane Swimlane Graph (`Swimlane Trace`)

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

## 4. Neo4j-Style Interactive Behavioral Graph (`Behavioral Graph`)

Clicking **Behavioral Graph** switches the center canvas to a bounded, 60 FPS HTML5 `<canvas>` force-directed graph powered by `GET /api/graph` and a vanilla-JS Barnes-Hut quadtree repulsion physics loop.

### Canvas Controls & Physics Interactions
- **Drag Node to Pin:** Dragging a node moves it smoothly and marks `pinned = true` so physics forces keep it anchored.
- **Single-Click Node:** Selects the node, highlights its direct 1-hop incoming/outgoing neighborhood while dimming unrelated nodes and edges, and populates the Right Inspector Drawer.
- **Double-Click Node:** Calls `GET /api/graph?symbol=<node.id>&hops=1`, merges newly discovered nodes and edges live into the running simulation (preserving existing pinned node coordinates), and releases any pin on the clicked node.
- **Pan & Zoom:** Drag empty canvas space to pan, scroll wheel to zoom toward the cursor, or use the bottom-right zoom buttons (**`-`**, **`Fit`**, **`+`**).

### Behavioral Filters & Hop Toolbar
- **`Hops: [1] [2] [3]`:** Sets the bounded BFS radius requested from `/api/graph` (default `2`, clamped `1..=3`).
- **`Direction: [Both] [Incoming] [Outgoing]`:** Switches between bidirectional, callers-only (`in`), and callees/writes-only (`out`) traversal.
- **`nodes / links` Counter Badge:** Shows the current node and edge count loaded in the canvas simulation.
- **`Only Behavioral Edges`:** Passes `only_behavioral=true` so plain `CALLS` edges are hidden unless they hit a symbol with non-empty `effects`, surfacing only `MUTATES_PARAM`, `TRANSFORMS_TO`, `WRITES_FIELD`, `XML_MAPS_TO`, and sink-targeting edges.
- **`Highlight I/O Sinks`:** Emphasizes nodes carrying external I/O effects (`DB_IO`, `HTTP_OUT`, `FILE_IO`, `XML_IO`, or derived `~EFFECT` tags) and dims non-sink nodes unless connected to the selection.
- **`Bubble Effects`:** Passes `bubble_effects=true` to run an in-memory 2-hop upstream propagation on `/api/graph`, attaching derived `~EFFECT` badges (such as `~DB_IO`) to callers without mutating SQLite.
- **`Unpin All` & `Reset Layout`:** Releases all `pinned` nodes or clears pins, recenters the camera, and restarts layout velocity cleanly.

### Visual Encoding & Legend
- **Node Shape & Size:**
  - Radius scales logarithmically with `fan_in` so high-fan-in orchestrators and shared services stand out without drowning the graph.
  - **Hexagonal outline + bright emerald ring:** Methods/classes targeted by `XML_MAPS_TO` (`is_entrypoint == true`).
  - **Amber / Coral outer ring + mini pill label:** Nodes with direct external I/O `effects` (coral `#ef4444` for direct sinks, amber `#f59e0b` for derived `~EFFECT` sinks or field-writing behavior).
- **Directed Edge Flows:**
  - `CALLS`: Subtle slate-green line (`#264036`) with directional arrowhead.
  - `MUTATES_PARAM`: Thick emerald dashed line (`#10b981`) with animated moving flow dots toward the mutated callee and label (`mutates arg0`, etc.).
  - `TRANSFORMS_TO`: Solid cyan arrow (`#06b6d4`) labeled with the parameter-to-return `transforms` signature.
  - `WRITES_FIELD`: Dotted amber arrow (`#f59e0b`) targeting mutated class fields (`WRITES_FIELD`).
  - `XML_MAPS_TO`: Bright emerald double-line (`#34d399`) linking `web.xml` endpoints/listeners to servlets and filters.

---

## 5. Right Inspector Drawer

Shows detailed code, metrics, and edge flows for the currently selected symbol (`GET /api/symbol?...&callees=true&skeleton=true`, merged with live `/api/graph` behavioral metadata):
- **Header Metadata & IDE Deep-Link:** Displays full `fqn`, optional `[dirty]` badge, `rel_path:start_line..end_line`, symbol `kind`, and a clickable **`Open in IDEA`** link (`idea://open?file=<absolute_path>&line=<start_line>`) to jump straight to that file and line in IntelliJ IDEA.
- **Behavioral Profile Cards & Badges:** In Behavioral Graph mode (or whenever behavioral metadata is available), shows metric cards (`fan_in`, `fan_out`, `kind`) plus pill badges for `effects` (direct and bubbled `~EFFECT`), `mutates` (`arg*`, `this.<field>`), and `transforms` (`ParamType->ReturnType`).
- **Exact Source Slice vs. AST Skeleton Toggle:**
  - **Exact Source Slice:** Displays the raw `start_byte..end_byte` slice read directly from disk (preserving original `\r\n` / `\n` formatting) and shows percentage saved compared to reading the entire source file (`% vs file`).
  - **AST Skeleton:** Displays the full-file stripped skeleton (`{ ... }` method bodies for Java, collapsed `...` text for XML) along with exact token reduction (`-X.X% tok`).
- **Incoming & Outgoing Edge Breakdown:** Lists incoming callers/routes and outgoing mutations, field writes, transforms, and sinks from the loaded behavioral neighborhood, alongside SQLite/Overlay **Outgoing Targets** (`CALLS`, `IMPLEMENTS`, `XML_MAPS_TO` with confidence scores and one-line signatures).

---

## 6. Token Telemetry Dashboard (`Token Telemetry`)

Aggregates live measurements persisted in SQLite `event_log` across CLI, MCP, UI, and indexer runs:
- **KPI Cards:** Total **Raw Tokens**, **Served Tokens**, cumulative **% Saved** (`((raw - served) / raw) * 100`), **Avg Latency** (`µs`), and **Total Events** (bounded up to the newest 5,000 events).
- **Per-Tool SVG Chart:** Grouped bar chart comparing Raw Tokens (`#238636`) vs. Served Tokens (`#3ddc84`) for each instrumented operation (`skeleton`, `symbol`, `trace`, `search`, `index`), labeled with per-tool reduction `%`.
- **Recent Token-Saving Queries Table:** Shows timestamp, caller `source`, tool/event type, query summary, `Raw -> Served` token counts, `%` saved, and latency in microseconds (`µs`).

---

## 7. Event Logs Inspector (`Event Logs`)

Provides a filterable view of `GET /api/logs` backed by SQLite `event_log`:
- **Source Filter Pills:** `all`, `mcp`, `cli`, `ui`, `indexer`.
- **Severity Filter Pills:** `all`, `info` (normal operations), `warn` (e.g., symbol or trace target not found), `error` (e.g., invalid MCP tool arguments or unknown tool requests).
- **Text Filter:** Client-side substring filtering against event summaries and event types.
- **Auto (2s) & Refresh:** Toggle automatic 2-second polling when actively debugging live agent MCP tool calls (`faggio mcp`) alongside the UI.
