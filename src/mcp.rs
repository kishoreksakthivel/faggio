use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::path::Path;
use std::time::Instant;

use serde_json::{json, Value};

use crate::error::FaggioError;
use crate::index_engine::index_repository;
use crate::lang::LanguageRegistry;
use crate::query::{read_symbol, search_symbols, trace_impact, TraceDirection};
use crate::registry::CacheStore;
use crate::store::{record_event, EventSourceGuard, NewEvent};
use crate::{ensure_indexed, generate_skeletons_with_telemetry, lookup_repo};

const PROTOCOL_VERSION: &str = "2024-11-05";
const MAX_TOOL_OUTPUT_CHARS: usize = 16_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    Newline,
    ContentLength,
}

/// Runs the synchronous MCP JSON-RPC 2.0 server over `reader` and `writer`.
///
/// Automatically detects newline-delimited JSON (`{...}\n`) vs `Content-Length` framing
/// (`Content-Length: N\r\n\r\n...`), responds using matching framing, and exits cleanly
/// with `Ok(())` on EOF.
pub fn serve_mcp<R: BufRead, W: Write>(
    store: &CacheStore,
    mut reader: R,
    mut writer: W,
) -> Result<(), FaggioError> {
    while let Some(msg) = read_next_message(&mut reader)? {
        match msg {
            IncomingMessage::Frame { body, framing } => {
                let parsed: Value = match serde_json::from_str(&body) {
                    Ok(v) => v,
                    Err(err) => {
                        let resp = jsonrpc_error(
                            Value::Null,
                            -32700,
                            format!("Parse error: {err}"),
                        );
                        write_response(&mut writer, framing, &resp)?;
                        continue;
                    }
                };

                if let Some(resp) = handle_jsonrpc_message(store, &parsed) {
                    write_response(&mut writer, framing, &resp)?;
                }
            }
            IncomingMessage::InvalidHeader { message, framing } => {
                let resp = jsonrpc_error(Value::Null, -32700, message);
                write_response(&mut writer, framing, &resp)?;
            }
        }
    }

    Ok(())
}

enum IncomingMessage {
    Frame { body: String, framing: Framing },
    InvalidHeader { message: String, framing: Framing },
}

fn read_next_message<R: BufRead>(reader: &mut R) -> Result<Option<IncomingMessage>, FaggioError> {
    let mut first_line = String::new();
    loop {
        first_line.clear();
        let bytes_read = reader.read_line(&mut first_line)?;
        if bytes_read == 0 {
            return Ok(None);
        }
        let trimmed = first_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if trimmed.starts_with('{') {
            return Ok(Some(IncomingMessage::Frame {
                body: trimmed.to_string(),
                framing: Framing::Newline,
            }));
        }

        if trimmed.as_bytes()[0].eq_ignore_ascii_case(&b'c') && trimmed.contains(':') {
            let mut content_length: Option<usize> = parse_content_length_header(trimmed);
            let mut header_line = String::new();
            loop {
                header_line.clear();
                let n = reader.read_line(&mut header_line)?;
                if n == 0 {
                    return Ok(None);
                }
                let h_trimmed = header_line.trim();
                if h_trimmed.is_empty() {
                    break;
                }
                if let Some(len) = parse_content_length_header(h_trimmed) {
                    content_length = Some(len);
                }
            }

            let Some(len) = content_length else {
                return Ok(Some(IncomingMessage::InvalidHeader {
                    message: "Missing Content-Length header".to_string(),
                    framing: Framing::ContentLength,
                }));
            };

            let mut buf = vec![0u8; len];
            if let Err(err) = reader.read_exact(&mut buf) {
                if err.kind() == std::io::ErrorKind::UnexpectedEof {
                    return Ok(None);
                }
                return Err(FaggioError::Io(err));
            }
            let body = String::from_utf8(buf).map_err(|e| {
                FaggioError::InvalidUtf8(format!("invalid UTF-8 in MCP payload: {e}"))
            })?;
            return Ok(Some(IncomingMessage::Frame {
                body,
                framing: Framing::ContentLength,
            }));
        }

        return Ok(Some(IncomingMessage::InvalidHeader {
            message: format!("Unexpected input framing: {trimmed}"),
            framing: Framing::Newline,
        }));
    }
}

fn parse_content_length_header(line: &str) -> Option<usize> {
    let (name, val) = line.split_once(':')?;
    if name.trim().eq_ignore_ascii_case("content-length") {
        val.trim().parse::<usize>().ok()
    } else {
        None
    }
}

fn write_response<W: Write>(
    writer: &mut W,
    framing: Framing,
    payload: &Value,
) -> Result<(), FaggioError> {
    let json_text = serde_json::to_string(payload)?;
    match framing {
        Framing::Newline => {
            writer.write_all(json_text.as_bytes())?;
            writer.write_all(b"\n")?;
        }
        Framing::ContentLength => {
            write!(
                writer,
                "Content-Length: {}\r\n\r\n{}",
                json_text.len(),
                json_text
            )?;
        }
    }
    writer.flush()?;
    Ok(())
}

fn handle_jsonrpc_message(store: &CacheStore, msg: &Value) -> Option<Value> {
    let Some(obj) = msg.as_object() else {
        return Some(jsonrpc_error(
            Value::Null,
            -32600,
            "Invalid Request: JSON-RPC message must be an object".to_string(),
        ));
    };

    // Notifications omit the `id` field and must not produce a response.
    let req_id = obj.get("id").cloned()?;

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(jsonrpc_error(
            req_id,
            -32600,
            "Invalid Request: missing string 'method'".to_string(),
        ));
    };

    let params = obj.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "initialize" => Some(jsonrpc_result(
            req_id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "faggio",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )),
        "ping" => Some(jsonrpc_result(req_id, json!({}))),
        "tools/list" => Some(jsonrpc_result(req_id, json!({ "tools": tool_definitions() }))),
        "tools/call" => Some(handle_tools_call(store, req_id, &params)),
        _ => Some(jsonrpc_error(
            req_id,
            -32601,
            format!("Method not found: {method}"),
        )),
    }
}

fn handle_tools_call(store: &CacheStore, req_id: Value, params: &Value) -> Value {
    let Some(params_obj) = params.as_object() else {
        return jsonrpc_error(
            req_id,
            -32602,
            "Invalid params: 'params' must be an object".to_string(),
        );
    };

    let Some(tool_name) = params_obj.get("name").and_then(Value::as_str) else {
        return jsonrpc_error(
            req_id,
            -32602,
            "Invalid params: missing tool 'name'".to_string(),
        );
    };

    let args = params_obj
        .get("arguments")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let _source_guard = EventSourceGuard::enter("mcp");
    let started = Instant::now();

    let result = match tool_name {
        "faggio_skeleton" => exec_skeleton(store, &args),
        "faggio_search" => exec_search(store, &args),
        "faggio_symbol" => exec_symbol(store, &args),
        "faggio_trace" => exec_trace(store, &args),
        "faggio_index" => exec_index(store, &args),
        _ => {
            record_mcp_error_if_repo(
                store,
                &args,
                tool_name,
                &format!("Unknown tool: {tool_name}"),
                started.elapsed().as_micros() as u64,
            );
            return jsonrpc_error(
                req_id,
                -32601,
                format!("Unknown tool: {tool_name}"),
            );
        }
    };

    match result {
        Ok(text) => jsonrpc_result(
            req_id,
            json!({
                "content": [{ "type": "text", "text": truncate_output(text) }],
                "isError": false
            }),
        ),
        Err(err) => {
            let msg = err.to_string();
            // `read_symbol` / `trace_impact` already log missing symbols with `level = "warn"`,
            // so record tool-level error events when other errors (e.g. invalid args/IO) occur.
            if !msg.ends_with("not found") {
                record_mcp_error_if_repo(
                    store,
                    &args,
                    tool_name,
                    &msg,
                    started.elapsed().as_micros() as u64,
                );
            }
            jsonrpc_result(
                req_id,
                json!({
                    "content": [{ "type": "text", "text": truncate_output(msg) }],
                    "isError": true
                }),
            )
        }
    }
}

fn record_mcp_error_if_repo(
    store: &CacheStore,
    args: &serde_json::Map<String, Value>,
    tool_name: &str,
    message: &str,
    latency_us: u64,
) {
    let path_str = args.get("path").and_then(Value::as_str).unwrap_or(".");
    if let Ok(reg) = lookup_repo(store, Path::new(path_str)) {
        if reg.db_path.exists() {
            record_event(
                &reg.db_path,
                NewEvent {
                    source: "mcp".to_string(),
                    level: "error".to_string(),
                    event_type: tool_name.to_string(),
                    summary: message.to_string(),
                    raw_bytes: 0,
                    served_bytes: 0,
                    latency_us,
                },
            );
        }
    }
}

fn exec_skeleton(
    store: &CacheStore,
    args: &serde_json::Map<String, Value>,
) -> Result<String, FaggioError> {
    let path_str = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| FaggioError::InvalidPath("missing required 'path' argument".to_string()))?;
    let stats_only = args
        .get("stats_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let registry = LanguageRegistry::default();
    let report = generate_skeletons_with_telemetry(store, Path::new(path_str), &registry)?;

    let mut out = String::new();
    for file in &report.files {
        let err_tag = if file.has_parse_errors {
            ", parse_errors=true"
        } else {
            ""
        };
        if stats_only {
            let _ = writeln!(
                out,
                "{} [{}]: {} -> {} tok ({:.1}% reduction{err_tag})",
                file.rel_path,
                file.language,
                file.est_raw_tokens,
                file.est_skeleton_tokens,
                file.reduction_pct
            );
        } else {
            let _ = writeln!(
                out,
                "=== {} [{}] ({} -> {} tok, {:.1}% reduction{err_tag}) ===",
                file.rel_path,
                file.language,
                file.est_raw_tokens,
                file.est_skeleton_tokens,
                file.reduction_pct
            );
            out.push_str(&file.skeleton_text);
            if !file.skeleton_text.ends_with('\n') {
                out.push('\n');
            }
        }
    }

    let _ = write!(
        out,
        "Total ({} files): {} -> {} tok ({:.1}% reduction)",
        report.file_count,
        report.total_est_raw_tokens,
        report.total_est_skeleton_tokens,
        report.total_reduction_pct
    );

    Ok(out)
}

fn exec_search(
    store: &CacheStore,
    args: &serde_json::Map<String, Value>,
) -> Result<String, FaggioError> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| FaggioError::GraphError("missing required 'query' argument".to_string()))?;
    let kind = args.get("kind").and_then(Value::as_str);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(20);
    let path_str = args.get("path").and_then(Value::as_str).unwrap_or(".");

    let repo = ensure_indexed(store, Path::new(path_str))?;
    let hits = search_symbols(
        &repo.root_path,
        &repo.db_path,
        &repo.custom_ignores,
        query,
        kind,
        limit,
    )?;

    if hits.is_empty() {
        return Ok(format!("No symbols matched '{query}'."));
    }

    let mut out = String::new();
    for hit in hits {
        let dirty = if hit.is_dirty { " [dirty]" } else { "" };
        let _ = writeln!(
            out,
            "[{}]{dirty} {} ({}:{}-{}) | {}",
            hit.kind, hit.fqn, hit.rel_path, hit.start_line, hit.end_line, hit.signature
        );
    }
    Ok(out.trim_end().to_string())
}

fn exec_symbol(
    store: &CacheStore,
    args: &serde_json::Map<String, Value>,
) -> Result<String, FaggioError> {
    let fqn = args
        .get("fqn")
        .and_then(Value::as_str)
        .ok_or_else(|| FaggioError::GraphError("missing required 'fqn' argument".to_string()))?;
    let callees = args
        .get("callees")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let path_str = args.get("path").and_then(Value::as_str).unwrap_or(".");

    let repo = ensure_indexed(store, Path::new(path_str))?;
    let slices = read_symbol(
        &repo.root_path,
        &repo.db_path,
        &repo.custom_ignores,
        fqn,
        callees,
    )?;

    if slices.is_empty() {
        return Err(FaggioError::GraphError(format!(
            "symbol '{fqn}' not found"
        )));
    }

    let mut out = String::new();
    for slice in slices {
        let dirty = if slice.is_dirty { " [dirty]" } else { "" };
        let _ = writeln!(
            out,
            "=== {} [{}]{dirty} ({}:{}-{}) ===",
            slice.fqn, slice.kind, slice.rel_path, slice.start_line, slice.end_line
        );
        out.push_str(&slice.source_text);
        if !slice.source_text.ends_with('\n') {
            out.push('\n');
        }
        if callees && !slice.callees.is_empty() {
            out.push_str("Callees:\n");
            for c in &slice.callees {
                match (&c.resolved_fqn, &c.signature, &c.rel_path, c.start_line) {
                    (Some(rfqn), Some(sig), Some(rel), Some(line)) => {
                        let _ = writeln!(
                            out,
                            "  [{} conf={}] {} ({}:{}) :: {}",
                            c.edge_type, c.confidence, rfqn, rel, line, sig
                        );
                    }
                    _ => {
                        let _ = writeln!(
                            out,
                            "  [{} conf={}] {}",
                            c.edge_type, c.confidence, c.target_ref
                        );
                    }
                }
            }
        }
    }

    Ok(out.trim_end().to_string())
}

fn exec_trace(
    store: &CacheStore,
    args: &serde_json::Map<String, Value>,
) -> Result<String, FaggioError> {
    let fqn = args
        .get("fqn")
        .and_then(Value::as_str)
        .ok_or_else(|| FaggioError::GraphError("missing required 'fqn' argument".to_string()))?;
    let dir_str = args
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("both");
    let direction = match dir_str.to_ascii_lowercase().as_str() {
        "up" => TraceDirection::Up,
        "down" => TraceDirection::Down,
        "both" => TraceDirection::Both,
        other => {
            return Err(FaggioError::GraphError(format!(
                "invalid trace direction '{other}': expected up, down, or both"
            )))
        }
    };
    let hops = args
        .get("hops")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(2);
    let path_str = args.get("path").and_then(Value::as_str).unwrap_or(".");

    let repo = ensure_indexed(store, Path::new(path_str))?;
    let trace = trace_impact(
        &repo.root_path,
        &repo.db_path,
        &repo.custom_ignores,
        fqn,
        direction,
        hops,
    )?;

    if trace.is_empty() {
        return Ok(format!("No trace paths found for '{fqn}'."));
    }

    let mut out = String::new();
    for hop in trace {
        let dirty = if hop.is_dirty { " [dirty]" } else { "" };
        let _ = writeln!(
            out,
            "[hop {} {} | {} conf={}]{dirty} {} -> {} [{}] ({}:{})",
            hop.hop,
            hop.direction,
            hop.edge_type,
            hop.confidence,
            hop.source_fqn,
            hop.target_fqn,
            hop.target_kind,
            hop.rel_path,
            hop.start_line
        );
    }
    Ok(out.trim_end().to_string())
}

fn exec_index(
    store: &CacheStore,
    args: &serde_json::Map<String, Value>,
) -> Result<String, FaggioError> {
    let path_str = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let full = args.get("full").and_then(Value::as_bool).unwrap_or(false);
    let ignores: Vec<String> = args
        .get("ignore")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let report = index_repository(store, Path::new(path_str), &ignores, full)?;

    Ok(format!(
        "Indexed {} (mode={}, elapsed={}ms): files={} (parsed={}, deleted={}, unchanged={}), symbols={}, edges={}",
        report.repo.root_path.display(),
        report.mode,
        report.elapsed_ms,
        report.file_count,
        report.files_parsed,
        report.files_deleted,
        report.files_unchanged,
        report.total_symbols,
        report.total_edges
    ))
}

fn truncate_output(text: String) -> String {
    if text.chars().count() <= MAX_TOOL_OUTPUT_CHARS {
        return text;
    }
    let notice =
        "\n... [truncated to 16,000 chars; refine query or target a specific symbol/file]";
    let keep = MAX_TOOL_OUTPUT_CHARS.saturating_sub(notice.chars().count());
    let mut out: String = text.chars().take(keep).collect();
    out.push_str(notice);
    out
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i32, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "faggio_skeleton",
            "description": "Returns AST/XML skeletons with method bodies stripped ({ ... }), reducing tokens by ~75-90%.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File or directory path to skeletonize" },
                    "stats_only": { "type": "boolean", "description": "Return token statistics only", "default": false }
                },
                "required": ["path"]
            }
        },
        {
            "name": "faggio_search",
            "description": "Full-text and identifier search across indexed + uncommitted dirty symbols.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query text or identifier" },
                    "kind": { "type": "string", "description": "Optional symbol kind filter (class, interface, method, field, xml_endpoint)" },
                    "limit": { "type": "integer", "description": "Maximum number of hits", "default": 20 },
                    "path": { "type": "string", "description": "Repository path (defaults to '.')", "default": "." }
                },
                "required": ["query"]
            }
        },
        {
            "name": "faggio_symbol",
            "description": "Reads exact source bytes of a class, method, field, or XML endpoint from disk, optionally appending callee signatures.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "fqn": { "type": "string", "description": "Fully qualified name or short symbol name" },
                    "callees": { "type": "boolean", "description": "Include outgoing callee/interface/XML target signatures", "default": false },
                    "path": { "type": "string", "description": "Repository path (defaults to '.')", "default": "." }
                },
                "required": ["fqn"]
            }
        },
        {
            "name": "faggio_trace",
            "description": "Traces multi-hop call, inheritance, and web.xml dispatch paths across clean and dirty code.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "fqn": { "type": "string", "description": "Fully qualified name or short symbol name" },
                    "direction": { "type": "string", "enum": ["up", "down", "both"], "description": "Traversal direction", "default": "both" },
                    "hops": { "type": "integer", "description": "Maximum hops (1..=5)", "default": 2 },
                    "path": { "type": "string", "description": "Repository path (defaults to '.')", "default": "." }
                },
                "required": ["fqn"]
            }
        },
        {
            "name": "faggio_index",
            "description": "Runs cadence-agnostic incremental (git diff / xxhash) or full repository indexing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Repository path (defaults to '.')", "default": "." },
                    "full": { "type": "boolean", "description": "Force full re-index", "default": false },
                    "ignore": { "type": "array", "items": { "type": "string" }, "description": "Additional directory ignores" }
                }
            }
        }
    ])
}
