use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use xxhash_rust::xxh3::xxh3_64;

use crate::ensure_indexed;
use crate::error::FaggioError;
use crate::index_engine::{index_repository, rel_to_abs, IndexReport};
use crate::lang::{LanguageRegistry, SkeletonResult};
use crate::overlay::{build_hot_overlay_with_head, HotOverlay};
use crate::path_norm::canonical_root;
use crate::query::{
    build_fts5_query, escape_like, read_symbol, search_symbols, trace_impact, SymbolHit,
    SymbolSlice, TraceDirection, TraceHop,
};
use crate::registry::{CacheStore, RegisteredRepo};
use crate::store::{
    count_totals, get_meta, load_telemetry_summary, open_db, query_events, record_event,
    EventRecord, EventSourceGuard, NewEvent, TelemetrySummary,
};

const INDEX_HTML: &str = include_str!("ui/index.html");
const TOKEN_PLACEHOLDER: &str = "__FAGGIO_SESSION_TOKEN__";
const VERSION_PLACEHOLDER: &str = "__FAGGIO_VERSION__";
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;

static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub target: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl HttpRequest {
    pub fn new(method: &str, target: &str) -> Self {
        let (path, query) = split_target(target);
        let mut headers = BTreeMap::new();
        headers.insert("host".to_string(), "127.0.0.1:7842".to_string());
        Self {
            method: method.to_ascii_uppercase(),
            target: target.to_string(),
            path,
            query,
            headers,
            body: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers
            .insert(name.to_ascii_lowercase(), value.to_string());
        self
    }

    pub fn without_header(mut self, name: &str) -> Self {
        self.headers.remove(&name.to_ascii_lowercase());
        self
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(|s| s.as_str())
    }

    pub fn query_param(&self, key: &str) -> Option<&str> {
        self.query.get(key).map(|s| s.as_str())
    }

    pub fn parse_from_stream(stream: &mut TcpStream) -> Result<Option<Self>, FaggioError> {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let mut reader = BufReader::new(stream);

        let mut request_line = String::new();
        let n = reader.read_line(&mut request_line)?;
        if n == 0 {
            return Ok(None);
        }

        let trimmed_req = request_line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed_req.is_empty() {
            return Ok(None);
        }

        let mut parts = trimmed_req.split_whitespace();
        let method = parts
            .next()
            .ok_or_else(|| FaggioError::InvalidPath("Empty HTTP method".to_string()))?
            .to_ascii_uppercase();
        let target = parts
            .next()
            .ok_or_else(|| FaggioError::InvalidPath("Missing HTTP target".to_string()))?
            .to_string();

        let (path, query) = split_target(&target);

        let mut headers = BTreeMap::new();
        let mut total_header_bytes = request_line.len();
        loop {
            let mut line = String::new();
            let read_len = reader.read_line(&mut line)?;
            if read_len == 0 {
                break;
            }
            total_header_bytes += read_len;
            if total_header_bytes > MAX_HEADER_BYTES {
                return Err(FaggioError::InvalidPath(
                    "HTTP headers exceed 64 KiB limit".to_string(),
                ));
            }
            let line_trimmed = line.trim_end_matches(&['\r', '\n'][..]);
            if line_trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = line_trimmed.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }

        let content_length = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0)
            .min(MAX_BODY_BYTES);

        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body)?;
        }

        Ok(Some(Self {
            method,
            target,
            path,
            query,
            headers,
            body,
        }))
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub reason: &'static str,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn html(status: u16, reason: &'static str, body: String) -> Self {
        Self {
            status,
            reason,
            content_type: "text/html; charset=utf-8",
            body: body.into_bytes(),
        }
    }

    pub fn json<T: Serialize>(status: u16, reason: &'static str, payload: &T) -> Self {
        match serde_json::to_vec(payload) {
            Ok(bytes) => Self {
                status,
                reason,
                content_type: "application/json; charset=utf-8",
                body: bytes,
            },
            Err(err) => Self::json_error(
                500,
                "Internal Server Error",
                &format!("JSON serialization failed: {err}"),
            ),
        }
    }

    pub fn json_error(status: u16, reason: &'static str, message: &str) -> Self {
        let body = serde_json::to_vec(&serde_json::json!({ "error": message }))
            .unwrap_or_else(|_| b"{\"error\":\"internal error\"}".to_vec());
        Self {
            status,
            reason,
            content_type: "application/json; charset=utf-8",
            body,
        }
    }

    pub fn body_text(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.body)
    }

    pub fn write_to<W: Write>(&self, writer: &mut W) -> std::io::Result<()> {
        write!(
            writer,
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
            self.status,
            self.reason,
            self.content_type,
            self.body.len()
        )?;
        writer.write_all(&self.body)?;
        writer.flush()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReposApiResponse {
    pub repos: Vec<RegisteredRepo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatsApiResponse {
    pub repo_hash: String,
    pub root_path: String,
    pub head_sha: Option<String>,
    pub file_count: usize,
    pub symbol_count: usize,
    pub edge_count: usize,
    pub dirty_files: usize,
    pub dirty_symbols: usize,
    pub telemetry: TelemetrySummary,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchApiResponse {
    pub hits: Vec<SymbolHit>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SwimlaneNode {
    pub fqn: String,
    pub short_name: String,
    pub kind: String,
    pub rel_path: String,
    pub start_line: usize,
    pub is_dirty: bool,
    pub lane: u8,
}

#[derive(Debug, Clone, Serialize)]
pub struct SwimlaneEdge {
    pub source_fqn: String,
    pub target_fqn: String,
    pub edge_type: String,
    pub confidence: i64,
    pub hop: usize,
    pub direction: String,
    pub is_dirty: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TraceApiResponse {
    pub seed_fqn: String,
    pub direction: String,
    pub max_hops: usize,
    pub hops: Vec<TraceHop>,
    pub nodes: Vec<SwimlaneNode>,
    pub edges: Vec<SwimlaneEdge>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SymbolApiResponse {
    pub slices: Vec<SymbolSlice>,
    pub skeleton: Option<SkeletonResult>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogsApiResponse {
    pub events: Vec<EventRecord>,
}

#[derive(Debug, Clone, Serialize)]
pub struct IndexApiResponse {
    pub report: IndexReport,
}

#[derive(Debug, Clone, Serialize)]
pub struct GraphNodeDto {
    pub id: String,
    pub fqn: String,
    pub short_name: String,
    pub kind: String,
    pub rel_path: String,
    pub start_line: usize,
    pub effects: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derived_effects: Vec<String>,
    pub mutates: String,
    pub transforms: String,
    pub fan_in: usize,
    pub fan_out: usize,
    pub is_entrypoint: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct GraphLinkDto {
    pub source: String,
    pub target: String,
    pub edge_type: String,
    pub flow_kind: String,
    pub flow_meta: String,
    pub confidence: i32,
    pub hop: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct GraphApiResponse {
    pub root_id: String,
    pub truncated: bool,
    pub nodes: Vec<GraphNodeDto>,
    pub links: Vec<GraphLinkDto>,
}

pub fn generate_session_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let seed = format!("{nanos}:{pid}:{seq}");
    format!("{:016x}", xxh3_64(seed.as_bytes()))
}

pub fn handle_http_request(
    store: &CacheStore,
    session_token: &str,
    req: &HttpRequest,
) -> HttpResponse {
    if !is_localhost_host_header(req.header("host")) {
        return HttpResponse::json_error(
            403,
            "Forbidden",
            "Forbidden: non-localhost Host header rejected",
        );
    }

    if req.path == "/" || req.path == "/index.html" {
        if req.method != "GET" {
            return HttpResponse::json_error(405, "Method Not Allowed", "Expected GET");
        }
        let html = INDEX_HTML
            .replace(TOKEN_PLACEHOLDER, session_token)
            .replace(VERSION_PLACEHOLDER, env!("CARGO_PKG_VERSION"));
        return HttpResponse::html(200, "OK", html);
    }

    if req.path == "/api" || req.path.starts_with("/api/") {
        match req.header("x-faggio-token") {
            Some(tok) if constant_time_eq(tok.as_bytes(), session_token.as_bytes()) => {}
            _ => {
                return HttpResponse::json_error(
                    401,
                    "Unauthorized",
                    "Unauthorized: missing or invalid X-Faggio-Token",
                );
            }
        }

        let _ui_source = EventSourceGuard::enter("ui");
        return dispatch_api(store, req);
    }

    HttpResponse::json_error(404, "Not Found", &format!("Unknown route: {}", req.path))
}

pub fn serve_ui(store: &CacheStore, default_path: Option<&Path>, port: u16) -> Result<(), FaggioError> {
    if let Some(path) = default_path {
        let _ = ensure_indexed(store, path)?;
    }

    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let bound_port = listener.local_addr()?.port();
    let session_token = Arc::new(generate_session_token());
    let shared_store = Arc::new(CacheStore::with_base_dir(store.base_dir().to_path_buf()));

    eprintln!("faggio UI listening on http://127.0.0.1:{bound_port}/");

    for incoming in listener.incoming() {
        let mut stream = match incoming {
            Ok(s) => s,
            Err(_) => continue,
        };
        let store_ref = Arc::clone(&shared_store);
        let token_ref = Arc::clone(&session_token);
        std::thread::spawn(move || {
            let response = match HttpRequest::parse_from_stream(&mut stream) {
                Ok(Some(req)) => handle_http_request(&store_ref, &token_ref, &req),
                Ok(None) => return,
                Err(err) => HttpResponse::json_error(400, "Bad Request", &err.to_string()),
            };
            let _ = response.write_to(&mut stream);
        });
    }

    Ok(())
}

fn dispatch_api(store: &CacheStore, req: &HttpRequest) -> HttpResponse {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/repos") => match store.list_repos() {
            Ok(repos) => HttpResponse::json(200, "OK", &ReposApiResponse { repos }),
            Err(err) => error_to_response(err),
        },
        ("GET", "/api/stats") => handle_stats(store, req),
        ("GET", "/api/search") => handle_search(store, req),
        ("GET", "/api/trace") => handle_trace(store, req),
        ("GET", "/api/graph") => handle_graph(store, req),
        ("GET", "/api/symbol") => handle_symbol(store, req),
        ("GET", "/api/logs") => handle_logs(store, req),
        ("POST", "/api/index") => handle_index(store, req),
        _ => HttpResponse::json_error(404, "Not Found", &format!("Unknown API endpoint: {} {}", req.method, req.path)),
    }
}

fn handle_stats(store: &CacheStore, req: &HttpRequest) -> HttpResponse {
    let repo = match resolve_repo_for_request(store, req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let db_path = repo.db_path.clone();
    let root_path = repo.root_path.clone();
    let custom_ignores = repo.custom_ignores.clone();

    let (head_sha, file_count, symbol_count, edge_count) = match open_db(&db_path) {
        Ok(conn) => {
            let sha = get_meta(&conn, "indexed_head_sha")
                .unwrap_or(None)
                .or_else(|| get_meta(&conn, "last_indexed_sha").unwrap_or(None));
            let totals = count_totals(&conn).unwrap_or((0, 0, 0));
            (sha, totals.0, totals.1, totals.2)
        }
        Err(err) => return error_to_response(err),
    };

    let registry = LanguageRegistry::default();
    let overlay = match build_hot_overlay_with_head(
        &root_path,
        &registry,
        &custom_ignores,
        head_sha.as_deref(),
    ) {
        Ok(ov) => ov,
        Err(err) => return error_to_response(err),
    };

    let telemetry = match load_telemetry_summary(&db_path) {
        Ok(t) => t,
        Err(err) => return error_to_response(err),
    };

    let resp = StatsApiResponse {
        repo_hash: repo.repo_hash,
        root_path: root_path.to_string_lossy().replace('\\', "/"),
        head_sha,
        file_count,
        symbol_count,
        edge_count,
        dirty_files: overlay.shadowed_paths.len(),
        dirty_symbols: overlay.symbols.len(),
        telemetry,
    };
    HttpResponse::json(200, "OK", &resp)
}

fn handle_search(store: &CacheStore, req: &HttpRequest) -> HttpResponse {
    let repo = match resolve_repo_for_request(store, req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let query = req.query_param("query").unwrap_or("").trim().to_string();
    let kind = req
        .query_param("kind")
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all");
    let limit = req
        .query_param("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(40)
        .clamp(1, 200);

    if query.is_empty() {
        return match browse_symbols(&repo, kind, limit) {
            Ok(hits) => HttpResponse::json(200, "OK", &SearchApiResponse { hits }),
            Err(err) => error_to_response(err),
        };
    }

    match search_symbols(
        &repo.root_path,
        &repo.db_path,
        &repo.custom_ignores,
        &query,
        kind,
        limit,
    ) {
        Ok(hits) => HttpResponse::json(200, "OK", &SearchApiResponse { hits }),
        Err(err) => error_to_response(err),
    }
}

fn browse_symbols(
    repo: &RegisteredRepo,
    kind: Option<&str>,
    limit: usize,
) -> Result<Vec<SymbolHit>, FaggioError> {
    let registry = LanguageRegistry::default();
    let conn = open_db(&repo.db_path)?;
    let head_sha = get_meta(&conn, "indexed_head_sha")
        .unwrap_or(None)
        .or_else(|| get_meta(&conn, "last_indexed_sha").unwrap_or(None));
    let overlay = build_hot_overlay_with_head(
        &repo.root_path,
        &registry,
        &repo.custom_ignores,
        head_sha.as_deref(),
    )?;

    let mut hits = Vec::new();
    for sym in &overlay.symbols {
        if let Some(k) = kind {
            if !sym.kind.eq_ignore_ascii_case(k) {
                continue;
            }
        }
        hits.push(SymbolHit {
            id: 0,
            fqn: sym.fqn.clone(),
            short_name: sym.short_name.clone(),
            kind: sym.kind.clone(),
            signature: sym.signature.clone(),
            rel_path: sym.rel_path.clone(),
            start_line: sym.start_line,
            end_line: sym.end_line,
            is_dirty: true,
        });
    }

    let mut stmt = conn.prepare(
        "SELECT s.id, s.fqn, s.short_name, s.kind, s.signature, f.rel_path, s.start_line, s.end_line
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE (?1 IS NULL OR lower(s.kind) = lower(?1))
         ORDER BY
           CASE
             WHEN s.kind LIKE 'xml_%' THEN 0
             WHEN s.kind IN ('interface', 'class', 'record', 'enum') THEN 1
             ELSE 2
           END,
           s.fqn ASC
         LIMIT ?2",
    )?;
    let fetch_cap = (limit + overlay.shadowed_paths.len() + 10) as i64;
    let rows = stmt.query_map(params![kind, fetch_cap], |row| {
        Ok(SymbolHit {
            id: row.get(0)?,
            fqn: row.get(1)?,
            short_name: row.get(2)?,
            kind: row.get(3)?,
            signature: row.get(4)?,
            rel_path: row.get(5)?,
            start_line: row.get::<_, i64>(6)? as usize,
            end_line: row.get::<_, i64>(7)? as usize,
            is_dirty: false,
        })
    })?;

    for row in rows {
        let hit = row?;
        if overlay.shadowed_paths.contains(&hit.rel_path) {
            continue;
        }
        hits.push(hit);
        if hits.len() >= limit {
            break;
        }
    }

    hits.truncate(limit);
    Ok(hits)
}

fn handle_graph(store: &CacheStore, req: &HttpRequest) -> HttpResponse {
    let repo = match resolve_repo_for_request(store, req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let symbol_query = req.query_param("symbol").unwrap_or("").trim().to_string();
    if symbol_query.is_empty() {
        return HttpResponse::json_error(
            400,
            "Bad Request",
            "Missing required 'symbol' query param",
        );
    }

    let hops = req
        .query_param("hops")
        .and_then(|s| s.trim().parse::<i64>().ok())
        .map(|n| n.clamp(1, 3) as usize)
        .unwrap_or(2);

    let dir_raw = req.query_param("direction").unwrap_or("both").trim();
    let (include_in, include_out) = match dir_raw.to_ascii_lowercase().as_str() {
        "" | "both" => (true, true),
        "in" => (true, false),
        "out" => (false, true),
        other => {
            return HttpResponse::json_error(
                400,
                "Bad Request",
                &format!("Invalid direction '{other}': expected in, out, or both"),
            );
        }
    };

    let only_behavioral = parse_bool_param(req.query_param("only_behavioral"));
    let bubble_effects = parse_bool_param(req.query_param("bubble_effects"));
    let limit = req
        .query_param("limit")
        .and_then(|s| s.trim().parse::<i64>().ok())
        .map(|n| n.clamp(10, 300) as usize)
        .unwrap_or(150);

    let conn = match open_db(&repo.db_path) {
        Ok(c) => c,
        Err(err) => return error_to_response(err),
    };

    match query_bounded_graph(
        &conn,
        &symbol_query,
        hops,
        include_in,
        include_out,
        only_behavioral,
        bubble_effects,
        limit,
    ) {
        Ok(resp) => HttpResponse::json(200, "OK", &resp),
        Err(err) => error_to_response(err),
    }
}

#[allow(clippy::too_many_arguments)]
fn query_bounded_graph(
    conn: &Connection,
    symbol_query: &str,
    hops: usize,
    include_in: bool,
    include_out: bool,
    only_behavioral: bool,
    bubble_effects: bool,
    limit: usize,
) -> Result<GraphApiResponse, FaggioError> {
    let Some(root_node) = resolve_graph_root(conn, symbol_query)? else {
        return Ok(GraphApiResponse {
            root_id: String::new(),
            truncated: false,
            nodes: Vec::new(),
            links: Vec::new(),
        });
    };

    let root_id = root_node.fqn.clone();
    let mut nodes = vec![root_node];
    let mut node_index: HashMap<String, usize> = HashMap::new();
    node_index.insert(root_id.clone(), 0);

    let mut links: Vec<GraphLinkDto> = Vec::new();
    let mut seen_links: HashSet<(String, String, String)> = HashSet::new();
    let mut truncated = false;
    let max_links = limit.saturating_mul(4);

    let out_sql = if only_behavioral {
        "SELECT e.source_fqn, e.target_fqn, e.edge_type, e.flow_kind, e.flow_meta, e.confidence
         FROM edges e
         WHERE e.source_fqn = ?1
           AND (
               e.flow_kind IN ('MUTATES_PARAM', 'TRANSFORMS_TO', 'WRITES_FIELD', 'XML_MAPS_TO')
               OR (
                   e.flow_kind = 'CALLS'
                   AND EXISTS (
                       SELECT 1 FROM symbols t
                       WHERE t.fqn = e.target_fqn AND t.effects != ''
                   )
               )
           )
         ORDER BY e.confidence DESC, e.flow_kind ASC, e.target_fqn ASC"
    } else {
        "SELECT e.source_fqn, e.target_fqn, e.edge_type, e.flow_kind, e.flow_meta, e.confidence
         FROM edges e
         WHERE e.source_fqn = ?1
         ORDER BY e.confidence DESC, e.flow_kind ASC, e.target_fqn ASC"
    };

    let in_sql = if only_behavioral {
        "SELECT e.source_fqn, e.target_fqn, e.edge_type, e.flow_kind, e.flow_meta, e.confidence
         FROM edges e
         WHERE e.target_fqn = ?1
           AND (
               e.flow_kind IN ('MUTATES_PARAM', 'TRANSFORMS_TO', 'WRITES_FIELD', 'XML_MAPS_TO')
               OR (
                   e.flow_kind = 'CALLS'
                   AND EXISTS (
                       SELECT 1 FROM symbols t
                       WHERE t.fqn = e.target_fqn AND t.effects != ''
                   )
               )
           )
         ORDER BY e.confidence DESC, e.flow_kind ASC, e.source_fqn ASC"
    } else {
        "SELECT e.source_fqn, e.target_fqn, e.edge_type, e.flow_kind, e.flow_meta, e.confidence
         FROM edges e
         WHERE e.target_fqn = ?1
         ORDER BY e.confidence DESC, e.flow_kind ASC, e.source_fqn ASC"
    };

    let mut out_stmt = conn.prepare(out_sql)?;
    let mut in_stmt = conn.prepare(in_sql)?;
    let mut node_stmt = conn.prepare(
        "SELECT s.fqn, s.short_name, s.kind, f.rel_path, s.start_line,
                s.effects, s.mutates, s.transforms, s.fan_in, s.fan_out, s.is_entrypoint
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE s.fqn = ?1
         ORDER BY f.rel_path, s.start_line
         LIMIT 1",
    )?;

    let mut frontier: Vec<String> = vec![root_id.clone()];

    for hop in 1..=hops {
        if frontier.is_empty() {
            break;
        }
        let mut next_frontier: Vec<String> = Vec::new();
        let mut next_frontier_seen: HashSet<String> = HashSet::new();

        for cur_fqn in &frontier {
            let mut candidates: Vec<(String, String, String, String, String, i32)> = Vec::new();
            if include_out {
                collect_graph_edge_rows(&mut out_stmt, cur_fqn, &mut candidates)?;
            }
            if include_in {
                collect_graph_edge_rows(&mut in_stmt, cur_fqn, &mut candidates)?;
            }

            for (src_fqn, dst_fqn, edge_type, flow_kind, flow_meta, confidence) in candidates {
                let neighbor = if src_fqn == *cur_fqn {
                    &dst_fqn
                } else {
                    &src_fqn
                };

                if !node_index.contains_key(neighbor) {
                    if nodes.len() >= limit {
                        truncated = true;
                        continue;
                    }
                    let node_dto = fetch_or_synthesize_node(&mut node_stmt, neighbor)?;
                    let idx = nodes.len();
                    node_index.insert(neighbor.clone(), idx);
                    nodes.push(node_dto);
                    if next_frontier_seen.insert(neighbor.clone()) {
                        next_frontier.push(neighbor.clone());
                    }
                }

                if seen_links.insert((src_fqn.clone(), dst_fqn.clone(), edge_type.clone())) {
                    if links.len() >= max_links {
                        truncated = true;
                        continue;
                    }
                    links.push(GraphLinkDto {
                        source: src_fqn,
                        target: dst_fqn,
                        edge_type,
                        flow_kind,
                        flow_meta,
                        confidence,
                        hop,
                    });
                }
            }
        }

        frontier = next_frontier;
    }

    if bubble_effects {
        apply_bubble_effects(&mut nodes, &node_index, &links);
    }

    Ok(GraphApiResponse {
        root_id,
        truncated,
        nodes,
        links,
    })
}

fn collect_graph_edge_rows(
    stmt: &mut rusqlite::Statement<'_>,
    fqn: &str,
    out: &mut Vec<(String, String, String, String, String, i32)>,
) -> Result<(), FaggioError> {
    let rows = stmt.query_map(params![fqn], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i32>(5)?,
        ))
    })?;
    for row in rows {
        out.push(row?);
    }
    Ok(())
}

fn map_graph_node_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<GraphNodeDto> {
    let fqn: String = row.get(0)?;
    Ok(GraphNodeDto {
        id: fqn.clone(),
        fqn,
        short_name: row.get(1)?,
        kind: row.get(2)?,
        rel_path: row.get(3)?,
        start_line: row.get::<_, i64>(4)?.max(0) as usize,
        effects: row.get(5)?,
        derived_effects: Vec::new(),
        mutates: row.get(6)?,
        transforms: row.get(7)?,
        fan_in: row.get::<_, i64>(8)?.max(0) as usize,
        fan_out: row.get::<_, i64>(9)?.max(0) as usize,
        is_entrypoint: row.get::<_, i64>(10)? != 0,
    })
}

fn fetch_or_synthesize_node(
    node_stmt: &mut rusqlite::Statement<'_>,
    fqn: &str,
) -> Result<GraphNodeDto, FaggioError> {
    if let Some(found) = node_stmt.query_row(params![fqn], map_graph_node_row).optional()? {
        return Ok(found);
    }
    let short_name = fqn
        .rsplit(['.', ':'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(fqn)
        .to_string();
    let kind = if fqn.contains(":listener:") {
        "xml_listener".to_string()
    } else if fqn.starts_with("web.xml:") || fqn.contains(".xml:") || fqn.starts_with('/') {
        "xml_endpoint".to_string()
    } else {
        "external".to_string()
    };
    Ok(GraphNodeDto {
        id: fqn.to_string(),
        fqn: fqn.to_string(),
        short_name,
        kind,
        rel_path: String::new(),
        start_line: 0,
        effects: String::new(),
        derived_effects: Vec::new(),
        mutates: String::new(),
        transforms: String::new(),
        fan_in: 0,
        fan_out: 0,
        is_entrypoint: false,
    })
}

fn resolve_graph_root(
    conn: &Connection,
    symbol_query: &str,
) -> Result<Option<GraphNodeDto>, FaggioError> {
    let base_select = "SELECT s.fqn, s.short_name, s.kind, f.rel_path, s.start_line,
                              s.effects, s.mutates, s.transforms, s.fan_in, s.fan_out, s.is_entrypoint
                       FROM symbols s
                       JOIN files f ON f.id = s.file_id";

    // 1. Exact FQN match
    if let Some(node) = conn
        .query_row(
            &format!("{base_select} WHERE s.fqn = ?1 ORDER BY f.rel_path, s.start_line LIMIT 1"),
            params![symbol_query],
            map_graph_node_row,
        )
        .optional()?
    {
        return Ok(Some(node));
    }

    // 2. Exact short_name match
    if let Some(node) = conn
        .query_row(
            &format!(
                "{base_select} WHERE s.short_name = ?1 ORDER BY f.rel_path, s.start_line LIMIT 1"
            ),
            params![symbol_query],
            map_graph_node_row,
        )
        .optional()?
    {
        return Ok(Some(node));
    }

    // 3. FTS5 fallback when query has no punctuation
    let has_punctuation = !symbol_query
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c.is_whitespace());
    if !has_punctuation {
        if let Some(fts_expr) = build_fts5_query(symbol_query) {
            let fts_sql = "SELECT s.fqn, s.short_name, s.kind, f.rel_path, s.start_line,
                                  s.effects, s.mutates, s.transforms, s.fan_in, s.fan_out, s.is_entrypoint
                           FROM symbols_fts fts
                           JOIN symbols s ON s.id = fts.rowid
                           JOIN files f ON f.id = s.file_id
                           WHERE symbols_fts MATCH ?1
                           ORDER BY bm25(symbols_fts), s.fqn
                           LIMIT 1";
            if let Ok(Some(node)) = conn
                .query_row(fts_sql, params![fts_expr], map_graph_node_row)
                .optional()
            {
                return Ok(Some(node));
            }
        }
    }

    // 4. Suffix and substring LIKE fallback (e.g. "Class.method" or "/charge")
    let escaped = escape_like(symbol_query);
    let dot_pat = format!("%.{escaped}");
    let slash_pat = format!("%/{escaped}");
    let colon_pat = format!("%:{escaped}");
    if let Some(node) = conn
        .query_row(
            &format!(
                "{base_select} WHERE (s.fqn LIKE ?1 ESCAPE '\\' OR s.fqn LIKE ?2 ESCAPE '\\' OR s.fqn LIKE ?3 ESCAPE '\\')
                 ORDER BY f.rel_path, s.start_line LIMIT 1"
            ),
            params![dot_pat, slash_pat, colon_pat],
            map_graph_node_row,
        )
        .optional()?
    {
        return Ok(Some(node));
    }

    let like_pat = format!("%{escaped}%");
    let found = conn
        .query_row(
            &format!(
                "{base_select} WHERE (s.fqn LIKE ?1 ESCAPE '\\' OR s.short_name LIKE ?1 ESCAPE '\\' OR s.signature LIKE ?1 ESCAPE '\\')
                 ORDER BY s.fqn LIMIT 1"
            ),
            params![like_pat],
            map_graph_node_row,
        )
        .optional()?;
    Ok(found)
}

fn apply_bubble_effects(
    nodes: &mut [GraphNodeDto],
    node_index: &HashMap<String, usize>,
    links: &[GraphLinkDto],
) {
    let direct: Vec<BTreeSet<String>> = nodes
        .iter()
        .map(|n| {
            n.effects
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .collect();

    let mut callers_of: Vec<Vec<usize>> = vec![Vec::new(); nodes.len()];
    for link in links {
        if matches!(link.edge_type.as_str(), "WRITES_FIELD" | "FIELD_TYPE") {
            continue;
        }
        if let (Some(&src_idx), Some(&dst_idx)) =
            (node_index.get(&link.source), node_index.get(&link.target))
        {
            if src_idx != dst_idx {
                callers_of[dst_idx].push(src_idx);
            }
        }
    }

    // Hop 1: direct target effects -> immediate callers
    let mut hop1_derived: Vec<BTreeSet<String>> = vec![BTreeSet::new(); nodes.len()];
    for (target_idx, target_effects) in direct.iter().enumerate() {
        if target_effects.is_empty() {
            continue;
        }
        for &caller_idx in &callers_of[target_idx] {
            for eff in target_effects {
                if !direct[caller_idx].contains(eff) {
                    hop1_derived[caller_idx].insert(eff.clone());
                }
            }
        }
    }

    // Hop 2: hop-1 derived (plus direct) -> 2-hop callers
    let mut all_derived = hop1_derived.clone();
    for (mid_idx, mid_hop1) in hop1_derived.iter().enumerate() {
        if mid_hop1.is_empty() && direct[mid_idx].is_empty() {
            continue;
        }
        for &grandcaller_idx in &callers_of[mid_idx] {
            for eff in mid_hop1.iter().chain(direct[mid_idx].iter()) {
                if !direct[grandcaller_idx].contains(eff) {
                    all_derived[grandcaller_idx].insert(eff.clone());
                }
            }
        }
    }

    for (idx, derived_set) in all_derived.into_iter().enumerate() {
        if derived_set.is_empty() {
            continue;
        }
        let tags: Vec<String> = derived_set.into_iter().map(|e| format!("~{e}")).collect();
        let mut combined: Vec<String> = direct[idx].iter().cloned().collect();
        combined.extend(tags.iter().cloned());
        nodes[idx].effects = combined.join(",");
        nodes[idx].derived_effects = tags;
    }
}

fn handle_trace(store: &CacheStore, req: &HttpRequest) -> HttpResponse {
    let repo = match resolve_repo_for_request(store, req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let fqn = req.query_param("fqn").unwrap_or("").trim().to_string();
    if fqn.is_empty() {
        return HttpResponse::json_error(400, "Bad Request", "Missing required 'fqn' query param");
    }

    let dir_str = req.query_param("direction").unwrap_or("both").trim();
    let direction = match dir_str.to_ascii_lowercase().as_str() {
        "" | "both" => TraceDirection::Both,
        "up" => TraceDirection::Up,
        "down" => TraceDirection::Down,
        other => {
            return HttpResponse::json_error(
                400,
                "Bad Request",
                &format!("Invalid direction '{other}': expected up, down, or both"),
            );
        }
    };

    let max_hops = req
        .query_param("hops")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(1, 5);

    let hops = match trace_impact(
        &repo.root_path,
        &repo.db_path,
        &repo.custom_ignores,
        &fqn,
        direction,
        max_hops,
    ) {
        Ok(h) => h,
        Err(err) => return error_to_response(err),
    };

    let conn = match open_db(&repo.db_path) {
        Ok(c) => c,
        Err(err) => return error_to_response(err),
    };
    let head_sha = get_meta(&conn, "indexed_head_sha")
        .unwrap_or(None)
        .or_else(|| get_meta(&conn, "last_indexed_sha").unwrap_or(None));

    let registry = LanguageRegistry::default();
    let overlay = match build_hot_overlay_with_head(
        &repo.root_path,
        &registry,
        &repo.custom_ignores,
        head_sha.as_deref(),
    ) {
        Ok(ov) => ov,
        Err(err) => return error_to_response(err),
    };

    let (resolved_seed, nodes, edges) = build_swimlane_graph(&conn, &overlay, &fqn, &hops);
    let resp = TraceApiResponse {
        seed_fqn: resolved_seed,
        direction: dir_str.to_ascii_lowercase(),
        max_hops,
        hops,
        nodes,
        edges,
    };
    HttpResponse::json(200, "OK", &resp)
}

#[derive(Clone)]
struct NodeMeta {
    fqn: String,
    short_name: String,
    kind: String,
    rel_path: String,
    start_line: usize,
    is_dirty: bool,
}

fn build_swimlane_graph(
    conn: &rusqlite::Connection,
    overlay: &HotOverlay,
    seed_input: &str,
    hops: &[TraceHop],
) -> (String, Vec<SwimlaneNode>, Vec<SwimlaneEdge>) {
    let mut overlay_by_fqn: HashMap<&str, &crate::overlay::OverlaySymbol> = HashMap::new();
    for sym in &overlay.symbols {
        overlay_by_fqn.entry(sym.fqn.as_str()).or_insert(sym);
    }

    let mut edges = Vec::with_capacity(hops.len());
    let mut all_fqns: Vec<String> = Vec::new();
    let mut seen_fqn: HashSet<String> = HashSet::new();
    let mut contract_fqns: HashSet<String> = HashSet::new();
    let mut edge_dirty_fqns: HashSet<String> = HashSet::new();

    // Seed resolution: prefer exact FQN in overlay or clean SQLite; fallback to hop 1 matching short_name or seed_input.
    let seed_fqns = resolve_seed_fqns(conn, overlay, seed_input);
    let primary_seed = if seed_fqns.len() == 1 {
        seed_fqns[0].clone()
    } else {
        seed_input.to_string()
    };
    if seed_fqns.is_empty() {
        if seen_fqn.insert(seed_input.to_string()) {
            all_fqns.push(seed_input.to_string());
        }
    } else {
        for sf in seed_fqns {
            if seen_fqn.insert(sf.clone()) {
                all_fqns.push(sf);
            }
        }
    }

    for hop in hops {
        if hop.is_dirty {
            if overlay_by_fqn.contains_key(hop.source_fqn.as_str()) {
                edge_dirty_fqns.insert(hop.source_fqn.clone());
            }
            if overlay_by_fqn.contains_key(hop.target_fqn.as_str()) {
                edge_dirty_fqns.insert(hop.target_fqn.clone());
            }
        }
        if hop.edge_type == "IMPLEMENTS" || hop.edge_type == "EXTENDS" {
            contract_fqns.insert(hop.target_fqn.clone());
        }
        if seen_fqn.insert(hop.source_fqn.clone()) {
            all_fqns.push(hop.source_fqn.clone());
        }
        if seen_fqn.insert(hop.target_fqn.clone()) {
            all_fqns.push(hop.target_fqn.clone());
        }
        edges.push(SwimlaneEdge {
            source_fqn: hop.source_fqn.clone(),
            target_fqn: hop.target_fqn.clone(),
            edge_type: hop.edge_type.clone(),
            confidence: i64::from(hop.confidence),
            hop: hop.hop,
            direction: hop.direction.clone(),
            is_dirty: hop.is_dirty,
        });
    }

    let mut nodes = Vec::with_capacity(all_fqns.len());
    for fqn in all_fqns {
        let meta = lookup_node_meta(conn, overlay, &overlay_by_fqn, &fqn);
        let is_dirty = meta.is_dirty || edge_dirty_fqns.contains(&meta.fqn);
        let is_contract = meta.kind == "interface" || contract_fqns.contains(&meta.fqn);
        let lane = if is_dirty {
            3
        } else if meta.kind.starts_with("xml_") {
            0
        } else if is_contract {
            1
        } else {
            2
        };

        nodes.push(SwimlaneNode {
            fqn: meta.fqn,
            short_name: meta.short_name,
            kind: meta.kind,
            rel_path: meta.rel_path,
            start_line: meta.start_line,
            is_dirty,
            lane,
        });
    }

    (primary_seed, nodes, edges)
}

fn resolve_seed_fqns(
    conn: &rusqlite::Connection,
    overlay: &HotOverlay,
    seed_input: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for sym in &overlay.symbols {
        if sym.fqn == seed_input && seen.insert(sym.fqn.clone()) {
            out.push(sym.fqn.clone());
        }
    }
    if let Ok(mut stmt) = conn.prepare(
        "SELECT s.fqn, f.rel_path FROM symbols s JOIN files f ON f.id = s.file_id WHERE s.fqn = ?1",
    ) {
        if let Ok(rows) = stmt.query_map(params![seed_input], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            for row in rows.flatten() {
                if !overlay.shadowed_paths.contains(&row.1) && seen.insert(row.0.clone()) {
                    out.push(row.0);
                }
            }
        }
    }
    if !out.is_empty() {
        return out;
    }

    for sym in &overlay.symbols {
        if sym.short_name == seed_input && seen.insert(sym.fqn.clone()) {
            out.push(sym.fqn.clone());
        }
    }
    if let Ok(mut stmt) = conn.prepare(
        "SELECT s.fqn, f.rel_path FROM symbols s JOIN files f ON f.id = s.file_id WHERE s.short_name = ?1",
    ) {
        if let Ok(rows) = stmt.query_map(params![seed_input], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            for row in rows.flatten() {
                if !overlay.shadowed_paths.contains(&row.1) && seen.insert(row.0.clone()) {
                    out.push(row.0);
                }
            }
        }
    }
    out
}

fn lookup_node_meta(
    conn: &rusqlite::Connection,
    overlay: &HotOverlay,
    overlay_by_fqn: &HashMap<&str, &crate::overlay::OverlaySymbol>,
    fqn: &str,
) -> NodeMeta {
    if let Some(sym) = overlay_by_fqn.get(fqn) {
        return NodeMeta {
            fqn: sym.fqn.clone(),
            short_name: sym.short_name.clone(),
            kind: sym.kind.clone(),
            rel_path: sym.rel_path.clone(),
            start_line: sym.start_line,
            is_dirty: true,
        };
    }

    if let Ok(mut stmt) = conn.prepare(
        "SELECT s.fqn, s.short_name, s.kind, f.rel_path, s.start_line
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE s.fqn = ?1",
    ) {
        if let Ok(rows) = stmt.query_map(params![fqn], |row| {
            Ok(NodeMeta {
                fqn: row.get(0)?,
                short_name: row.get(1)?,
                kind: row.get(2)?,
                rel_path: row.get(3)?,
                start_line: row.get::<_, i64>(4)? as usize,
                is_dirty: false,
            })
        }) {
            for row in rows.flatten() {
                if !overlay.shadowed_paths.contains(&row.rel_path) {
                    return row;
                }
            }
        }
    }

    let short = fqn
        .rsplit(['.', ':'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(fqn)
        .to_string();
    let kind = if fqn.contains(":listener:") {
        "xml_listener".to_string()
    } else if fqn.starts_with("web.xml:") || fqn.contains(".xml:") || fqn.starts_with('/') {
        "xml_endpoint".to_string()
    } else {
        "external".to_string()
    };

    NodeMeta {
        fqn: fqn.to_string(),
        short_name: short,
        kind,
        rel_path: String::new(),
        start_line: 0,
        is_dirty: false,
    }
}

fn handle_symbol(store: &CacheStore, req: &HttpRequest) -> HttpResponse {
    let repo = match resolve_repo_for_request(store, req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let fqn = req.query_param("fqn").unwrap_or("").trim().to_string();
    if fqn.is_empty() {
        return HttpResponse::json_error(400, "Bad Request", "Missing required 'fqn' query param");
    }

    let callees = parse_bool_param(req.query_param("callees"));
    let want_skeleton = parse_bool_param(req.query_param("skeleton"));

    let slices = match read_symbol(
        &repo.root_path,
        &repo.db_path,
        &repo.custom_ignores,
        &fqn,
        callees,
    ) {
        Ok(s) => s,
        Err(err) => return error_to_response(err),
    };

    let skeleton = if want_skeleton {
        compute_file_skeleton(&repo, &slices)
    } else {
        None
    };

    HttpResponse::json(200, "OK", &SymbolApiResponse { slices, skeleton })
}

fn compute_file_skeleton(repo: &RegisteredRepo, slices: &[SymbolSlice]) -> Option<SkeletonResult> {
    let first = slices.first()?;
    if first.rel_path.is_empty() {
        return None;
    }
    let abs = rel_to_abs(&repo.root_path, &first.rel_path);
    let registry = LanguageRegistry::default();
    let lang = registry.for_path(&abs)?;
    let started = std::time::Instant::now();
    let src = std::fs::read(&abs).ok()?;
    let res = lang.skeletonize(&first.rel_path, &src).ok()?;
    let elapsed_us = started.elapsed().as_micros() as u64;
    record_event(
        &repo.db_path,
        NewEvent {
            source: "ui".to_string(),
            level: "info".to_string(),
            event_type: "skeleton".to_string(),
            summary: format!(
                "UI skeleton {} ({} -> {}B)",
                first.rel_path, res.raw_bytes, res.skeleton_bytes
            ),
            raw_bytes: res.raw_bytes,
            served_bytes: res.skeleton_bytes,
            latency_us: elapsed_us,
        },
    );
    Some(res)
}

fn handle_logs(store: &CacheStore, req: &HttpRequest) -> HttpResponse {
    let repo = match resolve_repo_for_request(store, req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let source = req
        .query_param("source")
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all");
    let level = req
        .query_param("level")
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all");
    let limit = req
        .query_param("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100)
        .clamp(1, 500);

    match query_events(&repo.db_path, source, level, limit) {
        Ok(events) => HttpResponse::json(200, "OK", &LogsApiResponse { events }),
        Err(err) => error_to_response(err),
    }
}

fn handle_index(store: &CacheStore, req: &HttpRequest) -> HttpResponse {
    let repo = match resolve_repo_for_request(store, req) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let full = parse_bool_param(req.query_param("full"));

    match index_repository(store, &repo.root_path, &repo.custom_ignores, full) {
        Ok(report) => HttpResponse::json(200, "OK", &IndexApiResponse { report }),
        Err(err) => error_to_response(err),
    }
}

fn resolve_repo_for_request(
    store: &CacheStore,
    req: &HttpRequest,
) -> Result<RegisteredRepo, HttpResponse> {
    let repos = store.list_repos().map_err(error_to_response)?;
    if repos.is_empty() {
        return Err(HttpResponse::json_error(
            404,
            "Not Found",
            "No repositories indexed yet",
        ));
    }

    if let Some(hash) = req.query_param("repo").map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(found) = repos.iter().find(|r| r.repo_hash == hash) {
            return Ok(found.clone());
        }
        // Fallback: allow passing a filesystem path if it resolves to a registered canonical root.
        if let Ok(canon) = canonical_root(Path::new(hash)) {
            if let Some(found) = repos.iter().find(|r| r.root_path == canon) {
                return Ok(found.clone());
            }
        }
        return Err(HttpResponse::json_error(
            404,
            "Not Found",
            &format!("Repository not found: {hash}"),
        ));
    }

    Ok(repos.into_iter().next().expect("checked non-empty"))
}

fn error_to_response(err: FaggioError) -> HttpResponse {
    match err {
        FaggioError::RepoNotRegistered(_) => {
            HttpResponse::json_error(404, "Not Found", &err.to_string())
        }
        FaggioError::InvalidPath(_) | FaggioError::UnsupportedLanguage(_) => {
            HttpResponse::json_error(400, "Bad Request", &err.to_string())
        }
        other => HttpResponse::json_error(500, "Internal Server Error", &other.to_string()),
    }
}

fn parse_bool_param(val: Option<&str>) -> bool {
    matches!(
        val.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

fn split_target(target: &str) -> (String, BTreeMap<String, String>) {
    match target.split_once('?') {
        Some((path, qs)) => {
            let mut query = BTreeMap::new();
            for pair in qs.split('&') {
                if pair.is_empty() {
                    continue;
                }
                if let Some((k, v)) = pair.split_once('=') {
                    query.insert(percent_decode(k), percent_decode(v));
                } else {
                    query.insert(percent_decode(pair), String::new());
                }
            }
            (percent_decode(path), query)
        }
        None => (percent_decode(target), BTreeMap::new()),
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_localhost_host_header(host: Option<&str>) -> bool {
    let Some(raw) = host else {
        return false;
    };
    let h = raw.trim().to_ascii_lowercase();
    if h.is_empty() {
        return false;
    }
    if h == "localhost" || h == "127.0.0.1" || h == "[::1]" || h == "::1" {
        return true;
    }
    if let Some(port) = h.strip_prefix("localhost:") {
        return !port.is_empty() && port.parse::<u16>().is_ok();
    }
    if let Some(port) = h.strip_prefix("127.0.0.1:") {
        return !port.is_empty() && port.parse::<u16>().is_ok();
    }
    if let Some(port) = h.strip_prefix("[::1]:") {
        return !port.is_empty() && port.parse::<u16>().is_ok();
    }
    false
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn api_graph_clamps_hops_limits_filters_behavioral_and_bubbles_effects() {
        let cache_dir = TempDir::new().expect("cache dir");
        let repo_dir = TempDir::new().expect("repo dir");
        let root = repo_dir.path();
        fs::create_dir_all(root.join("src/com/acme")).expect("src dir");

        fs::write(
            root.join("src/com/acme/Chain.java"),
            r#"package com.acme;

import java.sql.Connection;

public class Chain {
    private Connection conn;
    private int writeCounter;

    public void entryHandler(Order order) {
        midService(order);
        pureHelper(order);
    }

    public void midService(Order order) {
        mutateArg(order);
        sinkSave(order);
        pureHelper(order);
    }

    public void mutateArg(Order target) {
        target.setStatus("OK");
    }

    public void pureHelper(Order ignored) {
        leafPure();
    }

    public void leafPure() {}

    public void sinkSave(Order order) throws Exception {
        this.writeCounter++;
        conn.prepareStatement("INSERT INTO orders VALUES (?)");
    }

    public void callerHop3(Order order) {
        entryHandler(order);
    }
}
"#,
        )
        .expect("write Chain.java");

        let store_handle = CacheStore::with_base_dir(cache_dir.path());
        let report = index_repository(&store_handle, root, &[], true).expect("index repo");
        let token = generate_session_token();

        // 1. hop clamping: hops=0 -> 1, hops=99 -> 3
        let req_hop0 = HttpRequest::new(
            "GET",
            &format!(
                "/api/graph?repo={}&symbol=com.acme.Chain.callerHop3&direction=out&hops=0",
                report.repo.repo_hash
            ),
        )
        .with_header("X-Faggio-Token", &token);
        let resp_hop0 = handle_http_request(&store_handle, &token, &req_hop0);
        assert_eq!(resp_hop0.status, 200);
        let json_hop0: serde_json::Value = serde_json::from_slice(&resp_hop0.body).unwrap();
        assert_eq!(json_hop0["root_id"], "com.acme.Chain.callerHop3");
        // Clamped to 1 hop: callerHop3 -> entryHandler only (not midService)
        let links_hop0 = json_hop0["links"].as_array().unwrap();
        assert_eq!(links_hop0.len(), 1);
        assert_eq!(links_hop0[0]["hop"], 1);
        assert_eq!(links_hop0[0]["target"], "com.acme.Chain.entryHandler");

        let req_hop99 = HttpRequest::new(
            "GET",
            &format!(
                "/api/graph?repo={}&symbol=com.acme.Chain.callerHop3&direction=out&hops=99",
                report.repo.repo_hash
            ),
        )
        .with_header("X-Faggio-Token", &token);
        let resp_hop99 = handle_http_request(&store_handle, &token, &req_hop99);
        assert_eq!(resp_hop99.status, 200);
        let json_hop99: serde_json::Value = serde_json::from_slice(&resp_hop99.body).unwrap();
        let max_hop = json_hop99["links"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["hop"].as_u64().unwrap())
            .max()
            .unwrap_or(0);
        assert_eq!(max_hop, 3, "hops must clamp to 3");
        // 4th hop (mutateArg / sinkSave -> writeCounter) must NOT be reached from callerHop3
        let node_ids: HashSet<&str> = json_hop99["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].as_str().unwrap())
            .collect();
        assert!(node_ids.contains("com.acme.Chain.sinkSave"));
        assert!(!node_ids.contains("com.acme.Chain.writeCounter"));

        // 2. only_behavioral=true filters out plain CALLS (pureHelper) while keeping MUTATES_PARAM, WRITES_FIELD, and effectful CALLS
        let req_beh = HttpRequest::new(
            "GET",
            &format!(
                "/api/graph?repo={}&symbol=midService&direction=out&hops=3&only_behavioral=true",
                report.repo.repo_hash
            ),
        )
        .with_header("X-Faggio-Token", &token);
        let resp_beh = handle_http_request(&store_handle, &token, &req_beh);
        assert_eq!(resp_beh.status, 200);
        let json_beh: serde_json::Value = serde_json::from_slice(&resp_beh.body).unwrap();
        assert_eq!(json_beh["root_id"], "com.acme.Chain.midService");
        let beh_links = json_beh["links"].as_array().unwrap();
        assert!(!beh_links
            .iter()
            .any(|l| l["target"] == "com.acme.Chain.pureHelper"));
        assert!(beh_links
            .iter()
            .any(|l| l["target"] == "com.acme.Chain.mutateArg" && l["flow_kind"] == "MUTATES_PARAM"));
        assert!(beh_links
            .iter()
            .any(|l| l["target"] == "com.acme.Chain.sinkSave" && l["flow_kind"] == "CALLS"));
        assert!(beh_links
            .iter()
            .any(|l| l["target"] == "com.acme.Chain.writeCounter" && l["flow_kind"] == "WRITES_FIELD"));

        // 3. bubble_effects=true attaches ~DB_IO up to 2 hops without mutating SQLite
        let req_bub = HttpRequest::new(
            "GET",
            &format!(
                "/api/graph?repo={}&symbol=entryHandler&direction=out&hops=3&bubble_effects=true",
                report.repo.repo_hash
            ),
        )
        .with_header("X-Faggio-Token", &token);
        let resp_bub = handle_http_request(&store_handle, &token, &req_bub);
        assert_eq!(resp_bub.status, 200);
        let json_bub: serde_json::Value = serde_json::from_slice(&resp_bub.body).unwrap();
        let bub_nodes = json_bub["nodes"].as_array().unwrap();
        let mid_node = bub_nodes
            .iter()
            .find(|n| n["id"] == "com.acme.Chain.midService")
            .expect("midService node");
        assert!(mid_node["effects"].as_str().unwrap().contains("~DB_IO"));
        let entry_node = bub_nodes
            .iter()
            .find(|n| n["id"] == "com.acme.Chain.entryHandler")
            .expect("entryHandler node");
        assert!(entry_node["effects"].as_str().unwrap().contains("~DB_IO"));

        let conn = open_db(&report.repo.db_path).expect("open db");
        let db_entry_eff: String = conn
            .query_row(
                "SELECT effects FROM symbols WHERE fqn = 'com.acme.Chain.entryHandler'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(db_entry_eff, "", "bubble_effects must not mutate SQLite");
    }

    #[test]
    fn api_graph_clamps_limit_and_reports_truncated() {
        let cache_dir = TempDir::new().expect("cache dir");
        let repo_dir = TempDir::new().expect("repo dir");
        let root = repo_dir.path();
        fs::create_dir_all(root.join("src/com/acme")).expect("src dir");

        let mut methods = String::new();
        let mut calls = String::new();
        for i in 0..18 {
            methods.push_str(&format!("    public void target{i:02}() {{}}\n"));
            calls.push_str(&format!("        target{i:02}();\n"));
        }
        fs::write(
            root.join("src/com/acme/Hub.java"),
            format!(
                "package com.acme;\npublic class Hub {{\n    public void start() {{\n{calls}    }}\n{methods}}}\n"
            ),
        )
        .expect("write Hub.java");

        let store_handle = CacheStore::with_base_dir(cache_dir.path());
        let report = index_repository(&store_handle, root, &[], true).expect("index repo");
        let token = generate_session_token();

        // limit=2 must clamp up to 10, leaving truncated=true when 19 nodes exist
        let req = HttpRequest::new(
            "GET",
            &format!(
                "/api/graph?repo={}&symbol=com.acme.Hub.start&direction=out&hops=1&limit=2",
                report.repo.repo_hash
            ),
        )
        .with_header("X-Faggio-Token", &token);
        let resp = handle_http_request(&store_handle, &token, &req);
        assert_eq!(resp.status, 200);
        let json: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(json["truncated"], true);
        assert_eq!(json["nodes"].as_array().unwrap().len(), 10);
    }

    #[test]
    fn ui_serves_embedded_behavioral_graph_explorer_and_swimlane_offline() {
        let cache_dir = TempDir::new().expect("cache dir");
        let store_handle = CacheStore::with_base_dir(cache_dir.path());
        let token = generate_session_token();

        let req = HttpRequest::new("GET", "/");
        let resp = handle_http_request(&store_handle, &token, &req);
        assert_eq!(resp.status, 200);
        let html = resp.body_text().expect("utf8 html");
        assert!(html.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))));
        assert!(!html.contains(VERSION_PLACEHOLDER));

        for expected in [
            "modeSwimlaneBtn",
            "modeBehavioralBtn",
            "behCanvas",
            "/api/graph",
            "idea://open",
            "Only Behavioral Edges",
            "Highlight I/O Sinks",
            "Bubble Effects",
            "Reset Layout",
            "Unpin All",
            "MUTATES_PARAM",
            "TRANSFORMS_TO",
            "WRITES_FIELD",
            "XML_MAPS_TO",
        ] {
            assert!(
                html.contains(expected),
                "embedded UI HTML missing expected token/feature: {expected}"
            );
        }

        // Offline invariant: zero external CDN scripts or stylesheets
        let lower = html.to_ascii_lowercase();
        assert!(!lower.contains("<script src=\"http"));
        assert!(!lower.contains("<link rel=\"stylesheet\" href=\"http"));
    }
}
