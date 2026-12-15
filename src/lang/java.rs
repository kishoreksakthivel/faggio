use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use tree_sitter::{Node, Parser, Tree, TreeCursor};

use crate::error::FaggioError;
use crate::lang::{ExtractedGraph, LanguageSupport, RawEdge, RawSymbol, SkeletonResult};

const BODY_PLACEHOLDER: &[u8] = b"{ ... }";

thread_local! {
    static JAVA_PARSER: RefCell<Result<Parser, String>> = RefCell::new({
        let mut parser = Parser::new();
        let res = parser
            .set_language(&tree_sitter_java::LANGUAGE.into())
            .map_err(|e| format!("failed to load tree-sitter Java grammar: {e}"));
        res.map(|()| parser)
    });
}

/// Tree-sitter-based AST skeletonizer and symbol/edge extractor for Java source files.
#[derive(Debug, Default, Clone, Copy)]
pub struct JavaSupport;

impl JavaSupport {
    fn parse_tree(&self, rel_path: &str, src: &[u8]) -> Result<Tree, FaggioError> {
        std::str::from_utf8(src).map_err(|e| {
            FaggioError::InvalidUtf8(format!("invalid UTF-8 in Java file '{rel_path}': {e}"))
        })?;

        JAVA_PARSER.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let parser = match borrow.as_mut() {
                Ok(p) => p,
                Err(msg) => return Err(FaggioError::ParseFailure(msg.clone())),
            };
            parser.parse(src, None).ok_or_else(|| {
                FaggioError::ParseFailure(format!("tree-sitter failed to parse '{rel_path}'"))
            })
        })
    }
}

impl LanguageSupport for JavaSupport {
    fn id(&self) -> &'static str {
        "java"
    }

    fn extensions(&self) -> &[&'static str] {
        &["java"]
    }

    fn skeletonize(&self, rel_path: &str, src: &[u8]) -> Result<SkeletonResult, FaggioError> {
        let tree = self.parse_tree(rel_path, src)?;
        let root = tree.root_node();
        let has_parse_errors = root.has_error();

        let mut spans: Vec<(usize, usize)> = Vec::new();
        let mut cursor = root.walk();
        collect_body_spans(&mut cursor, None, &mut spans);
        spans.sort_by_key(|&(start, end)| (start, std::cmp::Reverse(end)));

        let mut out = Vec::with_capacity(src.len());
        let mut byte_cursor = 0usize;

        for (start, end) in spans {
            if start < byte_cursor || end > src.len() || start >= end {
                continue;
            }
            out.extend_from_slice(&src[byte_cursor..start]);
            out.extend_from_slice(BODY_PLACEHOLDER);
            byte_cursor = end;
        }

        if byte_cursor < src.len() {
            out.extend_from_slice(&src[byte_cursor..]);
        }

        let skeleton_text = String::from_utf8(out).map_err(|e| {
            FaggioError::InvalidUtf8(format!(
                "skeleton output is not valid UTF-8 for '{rel_path}': {e}"
            ))
        })?;

        Ok(SkeletonResult::new(
            rel_path,
            self.id(),
            skeleton_text,
            src.len(),
            has_parse_errors,
        ))
    }

    fn extract_graph(&self, rel_path: &str, src: &[u8]) -> Result<ExtractedGraph, FaggioError> {
        let tree = self.parse_tree(rel_path, src)?;
        let root = tree.root_node();

        let ctx = FileContext::from_root(root, src);
        let mut symbols = Vec::new();
        let mut edges_map: HashMap<(String, String, String), i32> = HashMap::new();

        let mut cursor = root.walk();
        for child in root.children(&mut cursor) {
            if is_type_declaration(child.kind()) {
                extract_type_decl(child, src, &ctx, None, &mut symbols, &mut edges_map);
            }
        }

        let mut edges: Vec<RawEdge> = edges_map
            .into_iter()
            .map(|((source_fqn, target_ref, edge_type), confidence)| RawEdge {
                source_fqn,
                target_ref,
                edge_type,
                confidence,
            })
            .collect();
        edges.sort_by(|a, b| {
            a.source_fqn
                .cmp(&b.source_fqn)
                .then(a.edge_type.cmp(&b.edge_type))
                .then(a.target_ref.cmp(&b.target_ref))
        });

        Ok(ExtractedGraph { symbols, edges })
    }
}

struct FileContext {
    package_name: String,
    imports: HashMap<String, String>,
    local_types: HashMap<String, String>,
}

impl FileContext {
    fn from_root(root: Node<'_>, src: &[u8]) -> Self {
        let mut package_name = String::new();
        let mut imports = HashMap::new();
        let mut local_types = HashMap::new();

        let mut cursor = root.walk();
        for child in root.children(&mut cursor) {
            match child.kind() {
                "package_declaration" => {
                    if let Some(name_node) = find_first_child_of_kinds(
                        child,
                        &["scoped_identifier", "identifier"],
                    ) {
                        package_name = node_text(src, name_node).to_string();
                    }
                }
                "import_declaration" => {
                    let has_wildcard = has_child_kind(child, "asterisk");
                    let has_static = has_child_kind(child, "static");
                    if !has_wildcard && !has_static {
                        if let Some(name_node) = find_first_child_of_kinds(
                            child,
                            &["scoped_identifier", "identifier"],
                        ) {
                            let fqn = node_text(src, name_node);
                            if let Some(short) = fqn.rsplit('.').next() {
                                imports.insert(short.to_string(), fqn.to_string());
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        let mut scan_cursor = root.walk();
        for child in root.children(&mut scan_cursor) {
            if is_type_declaration(child.kind()) {
                collect_declared_types(child, src, &package_name, None, &mut local_types);
            }
        }

        Self {
            package_name,
            imports,
            local_types,
        }
    }

    fn resolve_type(&self, raw: &str) -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return String::new();
        }
        if let Some((head, tail)) = trimmed.split_once('.') {
            if let Some(fqn) = self.local_types.get(head).or_else(|| self.imports.get(head)) {
                return format!("{fqn}.{tail}");
            }
            return trimmed.to_string();
        }
        if let Some(fqn) = self.local_types.get(trimmed) {
            return fqn.clone();
        }
        if let Some(fqn) = self.imports.get(trimmed) {
            return fqn.clone();
        }
        if is_java_lang_builtin(trimmed) {
            return format!("java.lang.{trimmed}");
        }
        if !self.package_name.is_empty()
            && trimmed.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        {
            return format!("{}.{trimmed}", self.package_name);
        }
        trimmed.to_string()
    }
}

fn collect_declared_types(
    node: Node<'_>,
    src: &[u8],
    package_name: &str,
    outer_fqn: Option<&str>,
    local_types: &mut HashMap<String, String>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let short_name = node_text(src, name_node);
    let fqn = match outer_fqn {
        Some(outer) => format!("{outer}.{short_name}"),
        None if !package_name.is_empty() => format!("{package_name}.{short_name}"),
        None => short_name.to_string(),
    };
    local_types.entry(short_name.to_string()).or_insert_with(|| fqn.clone());

    if let Some(body) = node.child_by_field_name("body") {
        let mut cursor = body.walk();
        for child in body.children(&mut cursor) {
            if is_type_declaration(child.kind()) {
                collect_declared_types(child, src, package_name, Some(&fqn), local_types);
            } else if child.kind() == "enum_body_declarations" {
                let mut inner_cursor = child.walk();
                for inner in child.children(&mut inner_cursor) {
                    if is_type_declaration(inner.kind()) {
                        collect_declared_types(inner, src, package_name, Some(&fqn), local_types);
                    }
                }
            }
        }
    }
}

fn extract_type_decl(
    node: Node<'_>,
    src: &[u8],
    ctx: &FileContext,
    outer_fqn: Option<&str>,
    symbols: &mut Vec<RawSymbol>,
    edges: &mut HashMap<(String, String, String), i32>,
) {
    let Some(kind_str) = type_kind_label(node.kind()) else {
        return;
    };
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let short_name = node_text(src, name_node).to_string();
    let type_fqn = match outer_fqn {
        Some(outer) => format!("{outer}.{short_name}"),
        None if !ctx.package_name.is_empty() => format!("{}.{short_name}", ctx.package_name),
        None => short_name.clone(),
    };

    let signature = extract_signature(
        src,
        node,
        &["class_body", "interface_body", "enum_body"],
    );
    symbols.push(make_symbol(
        type_fqn.clone(),
        short_name,
        kind_str.to_string(),
        signature,
        node,
    ));

    // Inheritance edges: EXTENDS and IMPLEMENTS
    let mut superclass_fqn: Option<String> = None;
    if let Some(super_node) = node
        .child_by_field_name("superclass")
        .or_else(|| find_first_child_of_kinds(node, &["superclass"]))
    {
        if let Some(target_type) = extract_first_type_in_subtree(super_node, src) {
            let resolved = ctx.resolve_type(&target_type);
            superclass_fqn = Some(resolved.clone());
            record_edge(edges, &type_fqn, &resolved, "EXTENDS", 100);
        }
    }

    if node.kind() == "interface_declaration" {
        if let Some(ext_node) = find_first_child_of_kinds(node, &["extends_interfaces"]) {
            for target_type in extract_type_list(ext_node, src) {
                let resolved = ctx.resolve_type(&target_type);
                record_edge(edges, &type_fqn, &resolved, "EXTENDS", 100);
            }
        }
    }

    if let Some(ifaces_node) = node
        .child_by_field_name("interfaces")
        .or_else(|| find_first_child_of_kinds(node, &["super_interfaces"]))
    {
        for target_type in extract_type_list(ifaces_node, src) {
            let resolved = ctx.resolve_type(&target_type);
            record_edge(edges, &type_fqn, &resolved, "IMPLEMENTS", 100);
        }
    }

    // Collect record component parameter types if this is a record_declaration
    let mut member_fields: HashMap<String, String> = HashMap::new();
    let mut record_params: Vec<(String, String)> = Vec::new();
    if node.kind() == "record_declaration" {
        if let Some(params_node) = node.child_by_field_name("parameters") {
            collect_parameter_types(params_node, src, ctx, &mut record_params);
            for (pname, ptype) in &record_params {
                member_fields.insert(pname.clone(), ptype.clone());
            }
        }
    }

    let Some(body_node) = node.child_by_field_name("body") else {
        return;
    };

    let member_nodes = collect_direct_member_nodes(body_node);
    let mut enclosing_methods: HashSet<String> = HashSet::new();

    // Pass 1: fields and method names for accurate receiver/self-call resolution
    for &member in &member_nodes {
        match member.kind() {
            "field_declaration" => {
                let field_type = member
                    .child_by_field_name("type")
                    .and_then(|t| extract_type_name(t, src))
                    .map(|raw| ctx.resolve_type(&raw));

                let sig = extract_signature(src, member, &[]);
                let mut fcursor = member.walk();
                for child in member.children(&mut fcursor) {
                    if child.kind() == "variable_declarator" {
                        if let Some(vname_node) = child.child_by_field_name("name") {
                            let field_name = node_text(src, vname_node).to_string();
                            let field_fqn = format!("{type_fqn}.{field_name}");
                            symbols.push(make_symbol(
                                field_fqn.clone(),
                                field_name.clone(),
                                "field".to_string(),
                                sig.clone(),
                                member,
                            ));
                            if let Some(ref resolved_type) = field_type {
                                member_fields.insert(field_name, resolved_type.clone());
                                record_edge(
                                    edges,
                                    &field_fqn,
                                    resolved_type,
                                    "FIELD_TYPE",
                                    100,
                                );
                            }
                        }
                    }
                }
            }
            "method_declaration" => {
                if let Some(mname) = member.child_by_field_name("name") {
                    enclosing_methods.insert(node_text(src, mname).to_string());
                }
            }
            _ => {}
        }
    }

    // Pass 2: constructors, methods, and nested types
    for &member in &member_nodes {
        match member.kind() {
            "method_declaration"
            | "constructor_declaration"
            | "compact_constructor_declaration" => {
                let Some(name_node) = member.child_by_field_name("name") else {
                    continue;
                };
                let short_name = node_text(src, name_node).to_string();
                let member_fqn = format!("{type_fqn}.{short_name}");
                let kind = if member.kind() == "method_declaration" {
                    "method"
                } else {
                    "constructor"
                };
                let sig = extract_signature(src, member, &["block", "constructor_body"]);

                symbols.push(make_symbol(
                    member_fqn.clone(),
                    short_name,
                    kind.to_string(),
                    sig,
                    member,
                ));

                let mut var_types = member_fields.clone();
                if let Some(params_node) = member.child_by_field_name("parameters") {
                    let mut method_params = Vec::new();
                    collect_parameter_types(params_node, src, ctx, &mut method_params);
                    for (pname, ptype) in method_params {
                        var_types.insert(pname, ptype);
                    }
                }

                if let Some(body) = member
                    .child_by_field_name("body")
                    .or_else(|| find_first_child_of_kinds(member, &["block", "constructor_body"]))
                {
                    let call_ctx = CallScanContext {
                        src,
                        file_ctx: ctx,
                        enclosing_type_fqn: &type_fqn,
                        superclass_fqn: superclass_fqn.as_deref(),
                        enclosing_methods: &enclosing_methods,
                        member_fqn: &member_fqn,
                    };
                    scan_calls_in_body(body, &call_ctx, &mut var_types, edges);
                }
            }
            kind if is_type_declaration(kind) => {
                extract_type_decl(member, src, ctx, Some(&type_fqn), symbols, edges);
            }
            _ => {}
        }
    }
}

struct CallScanContext<'a> {
    src: &'a [u8],
    file_ctx: &'a FileContext,
    enclosing_type_fqn: &'a str,
    superclass_fqn: Option<&'a str>,
    enclosing_methods: &'a HashSet<String>,
    member_fqn: &'a str,
}

fn scan_calls_in_body(
    node: Node<'_>,
    ctx: &CallScanContext<'_>,
    var_types: &mut HashMap<String, String>,
    edges: &mut HashMap<(String, String, String), i32>,
) {
    match node.kind() {
        "local_variable_declaration" => {
            if let Some(type_node) = node.child_by_field_name("type") {
                if let Some(raw_type) = extract_type_name(type_node, ctx.src) {
                    let resolved = ctx.file_ctx.resolve_type(&raw_type);
                    let mut cursor = node.walk();
                    for child in node.children(&mut cursor) {
                        if child.kind() == "variable_declarator" {
                            if let Some(name_node) = child.child_by_field_name("name") {
                                var_types.insert(
                                    node_text(ctx.src, name_node).to_string(),
                                    resolved.clone(),
                                );
                            }
                        }
                    }
                }
            }
        }
        "enhanced_for_statement" => {
            if let (Some(type_node), Some(name_node)) = (
                node.child_by_field_name("type"),
                node.child_by_field_name("name"),
            ) {
                if let Some(raw_type) = extract_type_name(type_node, ctx.src) {
                    var_types.insert(
                        node_text(ctx.src, name_node).to_string(),
                        ctx.file_ctx.resolve_type(&raw_type),
                    );
                }
            }
        }
        "catch_formal_parameter" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                if let Some(catch_type) = find_first_child_of_kinds(node, &["catch_type"]) {
                    if let Some(raw_type) = extract_first_type_in_subtree(catch_type, ctx.src) {
                        var_types.insert(
                            node_text(ctx.src, name_node).to_string(),
                            ctx.file_ctx.resolve_type(&raw_type),
                        );
                    }
                }
            }
        }
        "method_invocation" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let method_name = node_text(ctx.src, name_node);
                let (target_ref, confidence) = resolve_call_target(
                    node.child_by_field_name("object"),
                    method_name,
                    ctx,
                    var_types,
                );
                record_edge(edges, ctx.member_fqn, &target_ref, "CALLS", confidence);
            }
        }
        _ => {}
    }

    // Do not cross into nested local/anonymous class declarations as part of this method's body variables
    if is_type_declaration(node.kind()) {
        return;
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        scan_calls_in_body(child, ctx, var_types, edges);
    }
}

fn resolve_call_target(
    object_node: Option<Node<'_>>,
    method_name: &str,
    ctx: &CallScanContext<'_>,
    var_types: &HashMap<String, String>,
) -> (String, i32) {
    let Some(obj) = object_node else {
        if ctx.enclosing_methods.contains(method_name) {
            return (format!("{}.{method_name}", ctx.enclosing_type_fqn), 100);
        }
        return (method_name.to_string(), 70);
    };

    match obj.kind() {
        "this" => (format!("{}.{method_name}", ctx.enclosing_type_fqn), 100),
        "super" => {
            if let Some(super_fqn) = ctx.superclass_fqn {
                (format!("{super_fqn}.{method_name}"), 100)
            } else {
                (method_name.to_string(), 70)
            }
        }
        "identifier" => {
            let ident = node_text(ctx.src, obj);
            if let Some(var_type) = var_types.get(ident) {
                return (format!("{var_type}.{method_name}"), 100);
            }
            if ident.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                let resolved = ctx.file_ctx.resolve_type(ident);
                return (format!("{resolved}.{method_name}"), 100);
            }
            (method_name.to_string(), 70)
        }
        "field_access" => {
            if let (Some(base), Some(field)) = (
                obj.child_by_field_name("object"),
                obj.child_by_field_name("field"),
            ) {
                if base.kind() == "this" {
                    let field_name = node_text(ctx.src, field);
                    if let Some(field_type) = var_types.get(field_name) {
                        return (format!("{field_type}.{method_name}"), 100);
                    }
                }
            }
            (method_name.to_string(), 70)
        }
        _ => (method_name.to_string(), 70),
    }
}

fn collect_direct_member_nodes(body: Node<'_>) -> Vec<Node<'_>> {
    let mut out = Vec::new();
    let mut cursor = body.walk();
    for child in body.children(&mut cursor) {
        if child.kind() == "enum_body_declarations" {
            let mut inner_cursor = child.walk();
            for inner in child.children(&mut inner_cursor) {
                out.push(inner);
            }
        } else {
            out.push(child);
        }
    }
    out
}

fn collect_parameter_types(
    params_node: Node<'_>,
    src: &[u8],
    ctx: &FileContext,
    out: &mut Vec<(String, String)>,
) {
    let mut cursor = params_node.walk();
    for child in params_node.children(&mut cursor) {
        match child.kind() {
            "formal_parameter" => {
                if let (Some(type_node), Some(name_node)) = (
                    child.child_by_field_name("type"),
                    child.child_by_field_name("name"),
                ) {
                    if let Some(raw_type) = extract_type_name(type_node, src) {
                        out.push((
                            node_text(src, name_node).to_string(),
                            ctx.resolve_type(&raw_type),
                        ));
                    }
                }
            }
            "spread_parameter" => {
                let raw_type = child
                    .children(&mut child.walk())
                    .find_map(|c| extract_type_name(c, src));
                let name_node = find_first_child_of_kinds(child, &["variable_declarator"])
                    .and_then(|vd| vd.child_by_field_name("name"))
                    .or_else(|| find_first_child_of_kinds(child, &["identifier"]));
                if let (Some(rt), Some(nn)) = (raw_type, name_node) {
                    out.push((node_text(src, nn).to_string(), ctx.resolve_type(&rt)));
                }
            }
            _ => {}
        }
    }
}

fn extract_type_list(container: Node<'_>, src: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = container.walk();
    for child in container.children(&mut cursor) {
        if child.kind() == "type_list" {
            let mut list_cursor = child.walk();
            for t in child.children(&mut list_cursor) {
                if let Some(name) = extract_type_name(t, src) {
                    out.push(name);
                }
            }
        } else if let Some(name) = extract_type_name(child, src) {
            out.push(name);
        }
    }
    out
}

fn extract_first_type_in_subtree(container: Node<'_>, src: &[u8]) -> Option<String> {
    let mut cursor = container.walk();
    for child in container.children(&mut cursor) {
        if let Some(t) = extract_type_name(child, src) {
            return Some(t);
        }
    }
    None
}

fn extract_type_name(node: Node<'_>, src: &[u8]) -> Option<String> {
    match node.kind() {
        "type_identifier" | "identifier" => {
            let text = node_text(src, node);
            if text == "var" {
                None
            } else {
                Some(text.to_string())
            }
        }
        "scoped_type_identifier" | "scoped_identifier" => {
            let mut parts = Vec::new();
            collect_scoped_type_parts(node, src, &mut parts);
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("."))
            }
        }
        "generic_type" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() != "type_arguments" {
                    if let Some(inner) = extract_type_name(child, src) {
                        return Some(inner);
                    }
                }
            }
            None
        }
        "array_type" => node
            .child_by_field_name("element")
            .and_then(|el| extract_type_name(el, src)),
        "annotated_type" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() != "marker_annotation" && child.kind() != "annotation" {
                    if let Some(inner) = extract_type_name(child, src) {
                        return Some(inner);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn collect_scoped_type_parts(node: Node<'_>, src: &[u8], parts: &mut Vec<String>) {
    match node.kind() {
        "scoped_type_identifier" | "scoped_identifier" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() != "type_arguments" {
                    collect_scoped_type_parts(child, src, parts);
                }
            }
        }
        "type_identifier" | "identifier" => {
            parts.push(node_text(src, node).to_string());
        }
        "generic_type" => {
            if let Some(name) = extract_type_name(node, src) {
                parts.push(name);
            }
        }
        _ => {}
    }
}

fn extract_signature(src: &[u8], node: Node<'_>, body_kinds: &[&str]) -> String {
    let mut end = node.end_byte();
    if let Some(body) = node.child_by_field_name("body") {
        if body_kinds.is_empty() || body_kinds.contains(&body.kind()) {
            end = body.start_byte();
        }
    } else if !body_kinds.is_empty() {
        if let Some(body) = find_first_child_of_kinds(node, body_kinds) {
            end = body.start_byte();
        }
    }

    let slice = &src[node.start_byte()..end.min(src.len()).max(node.start_byte())];
    let text = std::str::from_utf8(slice).unwrap_or("");
    let cleaned = text.trim().trim_end_matches(';').trim();
    collapse_whitespace(cleaned)
}

fn make_symbol(
    fqn: String,
    short_name: String,
    kind: String,
    signature: String,
    node: Node<'_>,
) -> RawSymbol {
    RawSymbol {
        fqn,
        short_name,
        kind,
        signature,
        start_byte: node.start_byte(),
        end_byte: node.end_byte(),
        start_line: node.start_position().row + 1,
        end_line: node.end_position().row + 1,
    }
}

fn record_edge(
    edges: &mut HashMap<(String, String, String), i32>,
    source_fqn: &str,
    target_ref: &str,
    edge_type: &str,
    confidence: i32,
) {
    if target_ref.is_empty() {
        return;
    }
    let key = (
        source_fqn.to_string(),
        target_ref.to_string(),
        edge_type.to_string(),
    );
    edges
        .entry(key)
        .and_modify(|prev| {
            if confidence > *prev {
                *prev = confidence;
            }
        })
        .or_insert(confidence);
}

fn is_type_declaration(kind: &str) -> bool {
    matches!(
        kind,
        "class_declaration" | "interface_declaration" | "record_declaration" | "enum_declaration"
    )
}

fn type_kind_label(kind: &str) -> Option<&'static str> {
    match kind {
        "class_declaration" => Some("class"),
        "interface_declaration" => Some("interface"),
        "record_declaration" => Some("record"),
        "enum_declaration" => Some("enum"),
        _ => None,
    }
}

fn find_first_child_of_kinds<'a>(node: Node<'a>, kinds: &[&str]) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    let found = node
        .children(&mut cursor)
        .find(|child| kinds.contains(&child.kind()));
    found
}

fn has_child_kind(node: Node<'_>, kind: &str) -> bool {
    let mut cursor = node.walk();
    let has = node.children(&mut cursor).any(|c| c.kind() == kind);
    has
}

fn node_text<'a>(src: &'a [u8], node: Node<'_>) -> &'a str {
    std::str::from_utf8(&src[node.start_byte()..node.end_byte()]).unwrap_or("")
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_ws = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !in_ws && !out.is_empty() {
                out.push(' ');
            }
            in_ws = true;
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn is_java_lang_builtin(name: &str) -> bool {
    matches!(
        name,
        "Boolean"
            | "Byte"
            | "Character"
            | "CharSequence"
            | "Class"
            | "Comparable"
            | "Double"
            | "Enum"
            | "Error"
            | "Exception"
            | "Float"
            | "IllegalArgumentException"
            | "IllegalStateException"
            | "Integer"
            | "Iterable"
            | "Long"
            | "Math"
            | "Number"
            | "Object"
            | "Override"
            | "Runnable"
            | "RuntimeException"
            | "Short"
            | "String"
            | "StringBuffer"
            | "StringBuilder"
            | "System"
            | "Thread"
            | "Throwable"
            | "Void"
    )
}

fn collect_body_spans(
    cursor: &mut TreeCursor<'_>,
    parent_kind: Option<&str>,
    spans: &mut Vec<(usize, usize)>,
) {
    let node = cursor.node();
    let kind = node.kind();

    let is_target_body = !node.is_missing()
        && matches!(
            (parent_kind, kind),
            (
                Some(
                    "method_declaration"
                        | "compact_constructor_declaration"
                        | "static_initializer"
                        | "class_body"
                ),
                "block"
            ) | (Some("constructor_declaration"), "constructor_body")
        );

    if is_target_body {
        if node.start_byte() < node.end_byte() {
            spans.push((node.start_byte(), node.end_byte()));
        }
        return;
    }

    if cursor.goto_first_child() {
        loop {
            collect_body_spans(cursor, Some(kind), spans);
            if !cursor.goto_next_sibling() {
                break;
            }
        }
        cursor.goto_parent();
    }
}
