use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::params;
use serde::Serialize;
use xxhash_rust::xxh3::xxh3_64;

use crate::ensure_indexed;
use crate::error::FaggioError;
use crate::index_engine::{index_repository, rel_to_abs, IndexReport};
use crate::lang::{LanguageRegistry, SkeletonResult};
use crate::overlay::{build_hot_overlay_with_head, HotOverlay};
use crate::path_norm::canonical_root;
use crate::query::{
    read_symbol, search_symbols, trace_impact, SymbolHit, SymbolSlice, TraceDirection, TraceHop,
};
use crate::registry::{CacheStore, RegisteredRepo};
use crate::store::{
    count_totals, get_meta, load_telemetry_summary, open_db, query_events, record_event,
    EventRecord, EventSourceGuard, NewEvent, TelemetrySummary,
};

const INDEX_HTML: &str = include_str!("ui/index.html");
const TOKEN_PLACEHOLDER: &str = "__FAGGIO_SESSION_TOKEN__";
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
        let html = INDEX_HTML.replace(TOKEN_PLACEHOLDER, session_token);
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
