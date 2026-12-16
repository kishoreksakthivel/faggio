use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use tree_sitter::{Node, Parser, Tree, TreeCursor};

use crate::error::FaggioError;
use crate::lang::{
    ExtractedGraph, LanguageSupport, RawEdge, RawSymbol, SkeletonResult, SkeletonSymbolSpan,
};

const BODY_PLACEHOLDER: &[u8] = b"{ ... }";
const FIELD_VALUE_MAX_CHARS: usize = 120;
const SKELETON_BUDGET_BYTES: usize = 8 * 1024;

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
        let src_str = std::str::from_utf8(src).map_err(|e| {
            FaggioError::InvalidUtf8(format!(
                "skeleton input is not valid UTF-8 for '{rel_path}': {e}"
            ))
        })?;

        let skeleton_text = if !has_parse_errors {
            if let Some(structured) = build_structured_java_skeleton(root, src, src_str) {
                structured
            } else {
                fallback_span_skeleton(root, src, rel_path)?
            }
        } else {
            fallback_span_skeleton(root, src, rel_path)?
        };

        let graph = self.extract_graph(rel_path, src)?;
        let symbol_spans: Vec<SkeletonSymbolSpan> = graph
            .symbols
            .into_iter()
            .map(|s| SkeletonSymbolSpan {
                fqn: s.fqn,
                short_name: s.short_name,
                kind: s.kind,
                start_line: s.start_line,
                end_line: s.end_line,
            })
            .collect();

        Ok(SkeletonResult::new(
            rel_path,
            self.id(),
            skeleton_text,
            src.len(),
            has_parse_errors,
        )
        .with_symbols(symbol_spans))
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
            "field_declaration" | "constant_declaration" => {
                let field_type = member
                    .child_by_field_name("type")
                    .and_then(|t| extract_type_name(t, src))
                    .map(|raw| ctx.resolve_type(&raw));

                let mut fcursor = member.walk();
                for child in member.children(&mut fcursor) {
                    if child.kind() == "variable_declarator" {
                        if let Some(vname_node) = child.child_by_field_name("name") {
                            let field_name = node_text(src, vname_node).to_string();
                            let field_fqn = format!("{type_fqn}.{field_name}");
                            let sig = extract_field_signature(src, member, child);
                            symbols.push(make_symbol(
                                field_fqn.clone(),
                                field_name.clone(),
                                "field".to_string(),
                                sig,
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
                if !(confidence < 100 && is_java_object_method(method_name)) {
                    record_edge(edges, ctx.member_fqn, &target_ref, "CALLS", confidence);
                }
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

fn is_java_object_method(name: &str) -> bool {
    matches!(
        name,
        "equals"
            | "hashCode"
            | "toString"
            | "clone"
            | "finalize"
            | "notify"
            | "notifyAll"
            | "wait"
            | "getClass"
    )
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

fn extract_field_signature(src: &[u8], member: Node<'_>, declarator: Node<'_>) -> String {
    let mut first_decl_start = declarator.start_byte();
    let mut cursor = member.walk();
    for child in member.children(&mut cursor) {
        if child.kind() == "variable_declarator" {
            first_decl_start = first_decl_start.min(child.start_byte());
            break;
        }
    }

    let prefix_slice = &src[member.start_byte()..first_decl_start.min(src.len()).max(member.start_byte())];
    let prefix = collapse_whitespace(std::str::from_utf8(prefix_slice).unwrap_or("").trim());

    let decl_sig = if let Some(val_node) = declarator.child_by_field_name("value") {
        let lhs_end = val_node
            .start_byte()
            .min(src.len())
            .max(declarator.start_byte());
        let lhs_raw = std::str::from_utf8(&src[declarator.start_byte()..lhs_end]).unwrap_or("");
        let lhs = collapse_whitespace(lhs_raw.trim().trim_end_matches('=').trim());
        let val_compact = collapse_whitespace(node_text(src, val_node).trim());
        let val_bounded = truncate_chars_compact(&val_compact, FIELD_VALUE_MAX_CHARS);
        format!("{lhs} = {val_bounded}")
    } else {
        collapse_whitespace(node_text(src, declarator).trim())
    };

    if prefix.is_empty() {
        decl_sig
    } else {
        format!("{prefix} {decl_sig}")
    }
}

fn truncate_chars_compact(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = input.chars().take(keep).collect();
    out.push_str("...");
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MemberVisibility {
    Public,
    PackageOrProtected,
    Private,
}

struct SkeletonMemberItem {
    start_line: usize,
    end_line: usize,
    is_constant: bool,
    rendered: String,
}

struct TypeSkeleton {
    start_line: usize,
    end_line: usize,
    short_name: String,
    indent: String,
    header_block: String,
    fields: Vec<SkeletonMemberItem>,
    constructors: Vec<SkeletonMemberItem>,
    public_methods: Vec<SkeletonMemberItem>,
    package_protected_methods: Vec<SkeletonMemberItem>,
    private_methods: Vec<SkeletonMemberItem>,
    nested_types: Vec<TypeSkeleton>,
}

#[derive(Clone, Copy)]
struct SkeletonTrimLimits {
    max_imports: usize,
    max_private_methods: usize,
    max_pkg_prot_methods: usize,
    include_nested: bool,
    constants_only_fields: bool,
    max_constructors: usize,
    max_public_methods: usize,
}

fn fallback_span_skeleton(
    root: Node<'_>,
    src: &[u8],
    rel_path: &str,
) -> Result<String, FaggioError> {
    let mut edits: Vec<(usize, usize, Vec<u8>)> = Vec::new();
    let mut cursor = root.walk();
    collect_skeleton_edits(&mut cursor, None, src, &mut edits);
    edits.sort_by_key(|(start, end, _)| (*start, std::cmp::Reverse(*end)));

    let mut out = Vec::with_capacity(src.len());
    let mut byte_cursor = 0usize;

    for (start, end, replacement) in edits {
        if start < byte_cursor || end > src.len() || start > end {
            continue;
        }
        out.extend_from_slice(&src[byte_cursor..start]);
        out.extend_from_slice(&replacement);
        byte_cursor = end;
    }

    if byte_cursor < src.len() {
        out.extend_from_slice(&src[byte_cursor..]);
    }

    let full = String::from_utf8(out).map_err(|e| {
        FaggioError::InvalidUtf8(format!(
            "skeleton output is not valid UTF-8 for '{rel_path}': {e}"
        ))
    })?;
    Ok(cap_text_at_line_boundary(&full, SKELETON_BUDGET_BYTES))
}

fn cap_text_at_line_boundary(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let total_lines = text.lines().count();
    let reserve = 96usize;
    let target = max_bytes.saturating_sub(reserve);
    let mut cut = 0usize;
    for (idx, ch) in text.char_indices() {
        if idx > target {
            break;
        }
        if ch == '\n' {
            cut = idx + 1;
        }
    }
    if cut == 0 {
        // Guarantee forward progress even on a huge single line
        for (idx, _) in text.char_indices() {
            if idx <= target {
                cut = idx;
            } else {
                break;
            }
        }
    }
    let prefix = text[..cut].trim_end_matches(&['\r', '\n'][..]);
    let kept_lines = prefix.lines().count();
    let omitted = total_lines.saturating_sub(kept_lines);
    format!("{prefix}{nl}// ... {omitted} lines omitted at 8 KB skeleton budget{nl}")
}

fn build_structured_java_skeleton(
    root: Node<'_>,
    src: &[u8],
    src_str: &str,
) -> Option<String> {
    let nl = if src_str.contains("\r\n") { "\r\n" } else { "\n" };
    let mut package_line: Option<String> = None;
    let mut imports: Vec<String> = Vec::new();
    let mut top_types: Vec<TypeSkeleton> = Vec::new();

    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        match child.kind() {
            "package_declaration" => {
                let text = collapse_whitespace(node_text(src, child).trim());
                if !text.is_empty() {
                    package_line = Some(text);
                }
            }
            "import_declaration" => {
                let text = collapse_whitespace(node_text(src, child).trim());
                if !text.is_empty() {
                    imports.push(text);
                }
            }
            kind if is_type_declaration(kind) => {
                if let Some(skel) = extract_type_skeleton(child, src, nl, 0) {
                    top_types.push(skel);
                }
            }
            _ => {}
        }
    }

    if top_types.is_empty() {
        return None;
    }

    let total_private: usize = top_types.iter().map(TypeSkeleton::count_private).sum();
    let total_pkg_prot: usize = top_types.iter().map(TypeSkeleton::count_pkg_prot).sum();
    let total_constructors: usize = top_types.iter().map(TypeSkeleton::count_constructors).sum();
    let total_public: usize = top_types.iter().map(TypeSkeleton::count_public).sum();

    // Ensure class header (extends/implements) stays at the very top even if a file has dozens of imports.
    let initial_imports = imports.len().min(15);
    let full = render_structured_skeleton(
        package_line.as_deref(),
        &imports,
        &top_types,
        nl,
        &SkeletonTrimLimits {
            max_imports: initial_imports,
            max_private_methods: total_private,
            max_pkg_prot_methods: total_pkg_prot,
            include_nested: true,
            constants_only_fields: false,
            max_constructors: total_constructors,
            max_public_methods: total_public,
        },
    );
    if full.len() <= SKELETON_BUDGET_BYTES {
        return Some(full);
    }

    // Progressive priority trimming: keep header (extends/implements), constants, and public API first.
    let mut limits = SkeletonTrimLimits {
        max_imports: imports.len().min(8),
        max_private_methods: total_private,
        max_pkg_prot_methods: total_pkg_prot,
        include_nested: true,
        constants_only_fields: false,
        max_constructors: total_constructors,
        max_public_methods: total_public,
    };

    let candidate = render_structured_skeleton(
        package_line.as_deref(),
        &imports,
        &top_types,
        nl,
        &limits,
    );
    if candidate.len() <= SKELETON_BUDGET_BYTES {
        return Some(candidate);
    }

    // 1. Trim private methods from tail
    if total_private > 0 {
        limits.max_private_methods = find_max_fitting(total_private, |k| {
            let probe = SkeletonTrimLimits {
                max_private_methods: k,
                ..limits
            };
            render_structured_skeleton(package_line.as_deref(), &imports, &top_types, nl, &probe)
                .len()
                <= SKELETON_BUDGET_BYTES
        });
        let probe_out = render_structured_skeleton(
            package_line.as_deref(),
            &imports,
            &top_types,
            nl,
            &limits,
        );
        if probe_out.len() <= SKELETON_BUDGET_BYTES {
            return Some(probe_out);
        }
    }

    // 2. Trim imports completely before touching protected/public/constants
    limits.max_imports = 0;
    let probe_out =
        render_structured_skeleton(package_line.as_deref(), &imports, &top_types, nl, &limits);
    if probe_out.len() <= SKELETON_BUDGET_BYTES {
        return Some(probe_out);
    }

    // 3. Trim package/protected methods
    if total_pkg_prot > 0 {
        limits.max_pkg_prot_methods = find_max_fitting(total_pkg_prot, |k| {
            let probe = SkeletonTrimLimits {
                max_pkg_prot_methods: k,
                ..limits
            };
            render_structured_skeleton(package_line.as_deref(), &imports, &top_types, nl, &probe)
                .len()
                <= SKELETON_BUDGET_BYTES
        });
        let probe_out = render_structured_skeleton(
            package_line.as_deref(),
            &imports,
            &top_types,
            nl,
            &limits,
        );
        if probe_out.len() <= SKELETON_BUDGET_BYTES {
            return Some(probe_out);
        }
    }

    // 4. Summarize nested types
    limits.include_nested = false;
    let probe_out =
        render_structured_skeleton(package_line.as_deref(), &imports, &top_types, nl, &limits);
    if probe_out.len() <= SKELETON_BUDGET_BYTES {
        return Some(probe_out);
    }

    // 5. Keep constants only (drop mutable instance fields)
    limits.constants_only_fields = true;
    let probe_out =
        render_structured_skeleton(package_line.as_deref(), &imports, &top_types, nl, &limits);
    if probe_out.len() <= SKELETON_BUDGET_BYTES {
        return Some(probe_out);
    }

    // 6. Last resort: trim trailing constructors / public methods while keeping class header + constants
    if total_constructors > 0 {
        limits.max_constructors = find_max_fitting(total_constructors, |k| {
            let probe = SkeletonTrimLimits {
                max_constructors: k,
                ..limits
            };
            render_structured_skeleton(package_line.as_deref(), &imports, &top_types, nl, &probe)
                .len()
                <= SKELETON_BUDGET_BYTES
        });
        let probe_out = render_structured_skeleton(
            package_line.as_deref(),
            &imports,
            &top_types,
            nl,
            &limits,
        );
        if probe_out.len() <= SKELETON_BUDGET_BYTES {
            return Some(probe_out);
        }
    }

    if total_public > 0 {
        limits.max_public_methods = find_max_fitting(total_public, |k| {
            let probe = SkeletonTrimLimits {
                max_public_methods: k,
                ..limits
            };
            render_structured_skeleton(package_line.as_deref(), &imports, &top_types, nl, &probe)
                .len()
                <= SKELETON_BUDGET_BYTES
        });
    }

    Some(render_structured_skeleton(
        package_line.as_deref(),
        &imports,
        &top_types,
        nl,
        &limits,
    ))
}

fn find_max_fitting<F>(max_count: usize, fits: F) -> usize
where
    F: Fn(usize) -> bool,
{
    let mut lo = 0usize;
    let mut hi = max_count;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

impl TypeSkeleton {
    fn count_private(&self) -> usize {
        self.private_methods.len()
            + self.nested_types.iter().map(Self::count_private).sum::<usize>()
    }

    fn count_pkg_prot(&self) -> usize {
        self.package_protected_methods.len()
            + self
                .nested_types
                .iter()
                .map(Self::count_pkg_prot)
                .sum::<usize>()
    }

    fn count_constructors(&self) -> usize {
        self.constructors.len()
            + self
                .nested_types
                .iter()
                .map(Self::count_constructors)
                .sum::<usize>()
    }

    fn count_public(&self) -> usize {
        self.public_methods.len()
            + self.nested_types.iter().map(Self::count_public).sum::<usize>()
    }
}

fn extract_type_skeleton(
    node: Node<'_>,
    src: &[u8],
    nl: &str,
    depth: usize,
) -> Option<TypeSkeleton> {
    let name_node = node.child_by_field_name("name")?;
    let body_node = node.child_by_field_name("body")?;
    let short_name = node_text(src, name_node).to_string();
    let start_line = node.start_position().row + 1;
    let end_line = node.end_position().row + 1;
    let indent = "    ".repeat(depth);
    let member_indent = "    ".repeat(depth + 1);

    let header_block = build_type_header_block(node, body_node, src, nl, &indent, start_line, end_line);
    let type_kind = node.kind();

    let mut fields = Vec::new();
    let mut constructors = Vec::new();
    let mut public_methods = Vec::new();
    let mut package_protected_methods = Vec::new();
    let mut private_methods = Vec::new();
    let mut nested_types = Vec::new();

    for member in collect_direct_member_nodes(body_node) {
        let mstart = member.start_position().row + 1;
        let mend = member.end_position().row + 1;
        match member.kind() {
            "enum_constant" => {
                let raw = match member.child_by_field_name("body") {
                    Some(cb) => {
                        let head = std::str::from_utf8(
                            &src[member.start_byte()..cb.start_byte().min(src.len())],
                        )
                        .unwrap_or("")
                        .trim();
                        format!("{head} {{ ... }}")
                    }
                    None => collapse_whitespace(node_text(src, member).trim()),
                };
                if !raw.is_empty() {
                    fields.push(SkeletonMemberItem {
                        start_line: mstart,
                        end_line: mend,
                        is_constant: true,
                        rendered: format!("{member_indent}{raw} // L{mstart}-L{mend}"),
                    });
                }
            }
            "field_declaration" | "constant_declaration" => {
                let sig = render_field_skeleton_text(src, member);
                let is_const =
                    type_kind == "interface_declaration" || has_static_final_modifiers(member, src);
                fields.push(SkeletonMemberItem {
                    start_line: mstart,
                    end_line: mend,
                    is_constant: is_const,
                    rendered: format!("{member_indent}{sig}; // L{mstart}-L{mend}"),
                });
            }
            "static_initializer" => {
                constructors.push(SkeletonMemberItem {
                    start_line: mstart,
                    end_line: mend,
                    is_constant: false,
                    rendered: format!("{member_indent}static {{ ... }} // L{mstart}-L{mend}"),
                });
            }
            "block" => {
                constructors.push(SkeletonMemberItem {
                    start_line: mstart,
                    end_line: mend,
                    is_constant: false,
                    rendered: format!("{member_indent}{{ ... }} // L{mstart}-L{mend}"),
                });
            }
            "constructor_declaration" | "compact_constructor_declaration" => {
                constructors.push(SkeletonMemberItem {
                    start_line: mstart,
                    end_line: mend,
                    is_constant: false,
                    rendered: render_callable_skeleton(
                        member,
                        src,
                        nl,
                        &member_indent,
                        mstart,
                        mend,
                    ),
                });
            }
            "method_declaration" => {
                let item = SkeletonMemberItem {
                    start_line: mstart,
                    end_line: mend,
                    is_constant: false,
                    rendered: render_callable_skeleton(
                        member,
                        src,
                        nl,
                        &member_indent,
                        mstart,
                        mend,
                    ),
                };
                match classify_method_visibility(member, type_kind, src) {
                    MemberVisibility::Public => public_methods.push(item),
                    MemberVisibility::PackageOrProtected => package_protected_methods.push(item),
                    MemberVisibility::Private => private_methods.push(item),
                }
            }
            kind if is_type_declaration(kind) => {
                if let Some(nested) = extract_type_skeleton(member, src, nl, depth + 1) {
                    nested_types.push(nested);
                }
            }
            _ => {}
        }
    }

    Some(TypeSkeleton {
        start_line,
        end_line,
        short_name,
        indent,
        header_block,
        fields,
        constructors,
        public_methods,
        package_protected_methods,
        private_methods,
        nested_types,
    })
}

fn build_type_header_block(
    node: Node<'_>,
    body_node: Node<'_>,
    src: &[u8],
    nl: &str,
    indent: &str,
    start_line: usize,
    end_line: usize,
) -> String {
    let mut lines: Vec<String> = Vec::new();
    if let Some(prev) = node.prev_sibling() {
        if prev.kind() == "block_comment" {
            let doc = node_text(src, prev).trim();
            if doc.starts_with("/**") {
                for line in doc.lines() {
                    let trimmed = line.trim();
                    if trimmed.starts_with('*') {
                        lines.push(format!("{indent} {trimmed}"));
                    } else {
                        lines.push(format!("{indent}{trimmed}"));
                    }
                }
            }
        }
    }

    let raw_hdr = std::str::from_utf8(
        &src[node.start_byte()..body_node.start_byte().min(src.len()).max(node.start_byte())],
    )
    .unwrap_or("")
    .trim();

    let (anno_lines, decl_lines) = split_leading_annotations(raw_hdr);
    for anno in anno_lines {
        lines.push(format!("{indent}{anno}"));
    }
    let decl_sig = collapse_whitespace(&decl_lines.join(" "));
    if !decl_sig.is_empty() {
        lines.push(format!("{indent}{decl_sig} {{ // L{start_line}-L{end_line}"));
    } else {
        lines.push(format!("{indent}{{ // L{start_line}-L{end_line}"));
    }
    lines.join(nl)
}

fn split_leading_annotations(raw: &str) -> (Vec<String>, Vec<String>) {
    let mut annos = Vec::new();
    let mut rest = Vec::new();
    let mut in_header_annos = true;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if in_header_annos && trimmed.starts_with('@') {
            annos.push(trimmed.to_string());
        } else {
            in_header_annos = false;
            rest.push(trimmed.to_string());
        }
    }
    (annos, rest)
}

fn render_field_skeleton_text(src: &[u8], member: Node<'_>) -> String {
    let mut declarators = Vec::new();
    let mut first_decl_start: Option<usize> = None;
    let mut cursor = member.walk();
    for child in member.children(&mut cursor) {
        if child.kind() == "variable_declarator" {
            if first_decl_start.is_none() {
                first_decl_start = Some(child.start_byte());
            }
            if let Some(val_node) = child.child_by_field_name("value") {
                let lhs_end = val_node.start_byte().min(src.len()).max(child.start_byte());
                let lhs_raw =
                    std::str::from_utf8(&src[child.start_byte()..lhs_end]).unwrap_or("");
                let lhs = collapse_whitespace(lhs_raw.trim().trim_end_matches('=').trim());
                let val_compact = collapse_whitespace(node_text(src, val_node).trim());
                let val_bounded = truncate_chars_compact(&val_compact, FIELD_VALUE_MAX_CHARS);
                declarators.push(format!("{lhs} = {val_bounded}"));
            } else {
                declarators.push(collapse_whitespace(node_text(src, child).trim()));
            }
        }
    }

    if let Some(decl_start) = first_decl_start {
        let prefix = collapse_whitespace(
            std::str::from_utf8(&src[member.start_byte()..decl_start.min(src.len())])
                .unwrap_or("")
                .trim(),
        );
        let rhs = declarators.join(", ");
        if prefix.is_empty() {
            rhs
        } else {
            format!("{prefix} {rhs}")
        }
    } else {
        extract_signature(src, member, &[])
    }
}

fn render_callable_skeleton(
    member: Node<'_>,
    src: &[u8],
    nl: &str,
    indent: &str,
    start_line: usize,
    end_line: usize,
) -> String {
    let body = member
        .child_by_field_name("body")
        .or_else(|| find_first_child_of_kinds(member, &["block", "constructor_body"]));
    let head_end = body
        .map_or(member.end_byte(), |b| b.start_byte())
        .min(src.len())
        .max(member.start_byte());
    let raw_head = std::str::from_utf8(&src[member.start_byte()..head_end])
        .unwrap_or("")
        .trim();

    let (annos, sig_parts) = split_leading_annotations(raw_head);
    let mut lines: Vec<String> = annos.into_iter().map(|a| format!("{indent}{a}")).collect();
    let sig_collapsed = collapse_whitespace(&sig_parts.join(" "));
    let suffix = if body.is_some() {
        format!(" {{ ... }} // L{start_line}-L{end_line}")
    } else {
        format!("; // L{start_line}-L{end_line}")
    };
    let clean_sig = sig_collapsed.trim_end_matches(';').trim();
    lines.push(format!("{indent}{clean_sig}{suffix}"));
    lines.join(nl)
}

fn has_static_final_modifiers(member: Node<'_>, src: &[u8]) -> bool {
    let Some(mods) = find_first_child_of_kinds(member, &["modifiers"]) else {
        return false;
    };
    let text = node_text(src, mods);
    let has_static = text.split_whitespace().any(|t| t == "static");
    let has_final = text.split_whitespace().any(|t| t == "final");
    has_static && has_final
}

fn classify_method_visibility(
    member: Node<'_>,
    enclosing_type_kind: &str,
    src: &[u8],
) -> MemberVisibility {
    if let Some(mods) = find_first_child_of_kinds(member, &["modifiers"]) {
        let mut cursor = mods.walk();
        for child in mods.children(&mut cursor) {
            if matches!(child.kind(), "annotation" | "marker_annotation") {
                continue;
            }
            match node_text(src, child).trim() {
                "public" => return MemberVisibility::Public,
                "private" => return MemberVisibility::Private,
                "protected" => return MemberVisibility::PackageOrProtected,
                _ => {}
            }
        }
    }
    if enclosing_type_kind == "interface_declaration" {
        MemberVisibility::Public
    } else {
        MemberVisibility::PackageOrProtected
    }
}

fn render_structured_skeleton(
    package_line: Option<&str>,
    imports: &[String],
    top_types: &[TypeSkeleton],
    nl: &str,
    limits: &SkeletonTrimLimits,
) -> String {
    let mut out = String::new();
    if let Some(pkg) = package_line {
        out.push_str(pkg);
        out.push_str(nl);
    }

    if !imports.is_empty() {
        let keep_imp = limits.max_imports.min(imports.len());
        if keep_imp > 0 {
            for imp in &imports[..keep_imp] {
                out.push_str(imp);
                out.push_str(nl);
            }
        }
        if keep_imp < imports.len() {
            let omitted = imports.len() - keep_imp;
            out.push_str(&format!("// ... {omitted} imports omitted{nl}"));
        }
    }

    let mut rem_priv = limits.max_private_methods;
    let mut rem_pkg = limits.max_pkg_prot_methods;
    let mut rem_ctor = limits.max_constructors;
    let mut rem_pub = limits.max_public_methods;

    for ty in top_types {
        render_type_with_limits(
            ty,
            nl,
            limits,
            &mut rem_priv,
            &mut rem_pkg,
            &mut rem_ctor,
            &mut rem_pub,
            &mut out,
        );
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn render_type_with_limits(
    ty: &TypeSkeleton,
    nl: &str,
    limits: &SkeletonTrimLimits,
    rem_priv: &mut usize,
    rem_pkg: &mut usize,
    rem_ctor: &mut usize,
    rem_pub: &mut usize,
    out: &mut String,
) {
    out.push_str(&ty.header_block);
    out.push_str(nl);

    let member_indent = format!("{}    ", ty.indent);
    let non_empty_groups = [
        !ty.fields.is_empty(),
        !ty.constructors.is_empty(),
        !ty.public_methods.is_empty(),
        !ty.package_protected_methods.is_empty() || !ty.private_methods.is_empty(),
    ]
    .into_iter()
    .filter(|&b| b)
    .count();
    let total_members = ty.fields.len()
        + ty.constructors.len()
        + ty.public_methods.len()
        + ty.package_protected_methods.len()
        + ty.private_methods.len();
    let show_group_headers = (non_empty_groups >= 2 && total_members >= 3) || total_members >= 4;

    if !ty.fields.is_empty() {
        let active_fields: Vec<&SkeletonMemberItem> = ty
            .fields
            .iter()
            .filter(|f| !limits.constants_only_fields || f.is_constant)
            .collect();
        let skipped_fields: Vec<&SkeletonMemberItem> = if limits.constants_only_fields {
            ty.fields.iter().filter(|f| !f.is_constant).collect()
        } else {
            Vec::new()
        };
        if show_group_headers && (!active_fields.is_empty() || !skipped_fields.is_empty()) {
            out.push_str(&format!("{member_indent}// Fields / Constants{nl}"));
        }
        for f in &active_fields {
            out.push_str(&f.rendered);
            out.push_str(nl);
        }
        if !skipped_fields.is_empty() {
            let start = skipped_fields.iter().map(|m| m.start_line).min().unwrap_or(0);
            let end = skipped_fields.iter().map(|m| m.end_line).max().unwrap_or(start);
            out.push_str(&format!(
                "{member_indent}// ... {} fields omitted (L{start}-L{end}){nl}",
                skipped_fields.len()
            ));
        }
    }

    if !ty.constructors.is_empty() {
        let take = (*rem_ctor).min(ty.constructors.len());
        *rem_ctor -= take;
        if show_group_headers {
            out.push_str(&format!("{member_indent}// Constructors{nl}"));
        }
        for c in &ty.constructors[..take] {
            out.push_str(&c.rendered);
            out.push_str(nl);
        }
        if take < ty.constructors.len() {
            let omitted = &ty.constructors[take..];
            let start = omitted.iter().map(|m| m.start_line).min().unwrap_or(0);
            let end = omitted.iter().map(|m| m.end_line).max().unwrap_or(start);
            out.push_str(&format!(
                "{member_indent}// ... {} constructors omitted (L{start}-L{end}){nl}",
                omitted.len()
            ));
        }
    }

    if !ty.public_methods.is_empty() {
        let take = (*rem_pub).min(ty.public_methods.len());
        *rem_pub -= take;
        if show_group_headers {
            out.push_str(&format!("{member_indent}// Public Methods{nl}"));
        }
        for m in &ty.public_methods[..take] {
            out.push_str(&m.rendered);
            out.push_str(nl);
        }
        if take < ty.public_methods.len() {
            let omitted = &ty.public_methods[take..];
            let start = omitted.iter().map(|m| m.start_line).min().unwrap_or(0);
            let end = omitted.iter().map(|m| m.end_line).max().unwrap_or(start);
            out.push_str(&format!(
                "{member_indent}// ... {} public methods omitted (L{start}-L{end}){nl}",
                omitted.len()
            ));
        }
    }

    if !ty.package_protected_methods.is_empty() || !ty.private_methods.is_empty() {
        if show_group_headers {
            out.push_str(&format!(
                "{member_indent}// Package/Protected/Private Methods{nl}"
            ));
        }
        let take_pkg = (*rem_pkg).min(ty.package_protected_methods.len());
        *rem_pkg -= take_pkg;
        for m in &ty.package_protected_methods[..take_pkg] {
            out.push_str(&m.rendered);
            out.push_str(nl);
        }
        if take_pkg < ty.package_protected_methods.len() {
            let omitted = &ty.package_protected_methods[take_pkg..];
            let start = omitted.iter().map(|m| m.start_line).min().unwrap_or(0);
            let end = omitted.iter().map(|m| m.end_line).max().unwrap_or(start);
            out.push_str(&format!(
                "{member_indent}// ... {} package/protected methods omitted (L{start}-L{end}){nl}",
                omitted.len()
            ));
        }

        let take_priv = (*rem_priv).min(ty.private_methods.len());
        *rem_priv -= take_priv;
        for m in &ty.private_methods[..take_priv] {
            out.push_str(&m.rendered);
            out.push_str(nl);
        }
        if take_priv < ty.private_methods.len() {
            let omitted = &ty.private_methods[take_priv..];
            let start = omitted.iter().map(|m| m.start_line).min().unwrap_or(0);
            let end = omitted.iter().map(|m| m.end_line).max().unwrap_or(start);
            out.push_str(&format!(
                "{member_indent}// ... {} private methods omitted (L{start}-L{end}){nl}",
                omitted.len()
            ));
        }
    }

    if !ty.nested_types.is_empty() {
        if limits.include_nested {
            for nested in &ty.nested_types {
                render_type_with_limits(
                    nested,
                    nl,
                    limits,
                    rem_priv,
                    rem_pkg,
                    rem_ctor,
                    rem_pub,
                    out,
                );
            }
        } else {
            for nested in &ty.nested_types {
                out.push_str(&format!(
                    "{member_indent}// ... nested {} omitted (L{}-L{}){nl}",
                    nested.short_name, nested.start_line, nested.end_line
                ));
            }
        }
    }

    out.push_str(&format!("{}}}{nl}", ty.indent));
}

fn format_line_tag(src: &[u8], pos: usize, start_line: usize, end_line: usize) -> Vec<u8> {
    let mut i = pos;
    let mut at_eol = true;
    while i < src.len() {
        match src[i] {
            b' ' | b'\t' | b'\r' => i += 1,
            b'\n' => break,
            _ => {
                at_eol = false;
                break;
            }
        }
    }
    if at_eol {
        format!(" // L{start_line}-L{end_line}").into_bytes()
    } else {
        format!(" /* L{start_line}-L{end_line} */").into_bytes()
    }
}

fn collect_skeleton_edits(
    cursor: &mut TreeCursor<'_>,
    parent_kind: Option<&str>,
    src: &[u8],
    edits: &mut Vec<(usize, usize, Vec<u8>)>,
) {
    let node = cursor.node();
    let kind = node.kind();

    if !node.is_missing() {
        if is_type_declaration(kind) {
            if let Some(body) = node.child_by_field_name("body") {
                if body.start_byte() < body.end_byte() && body.start_byte() < src.len() {
                    let start_line = node.start_position().row + 1;
                    let end_line = node.end_position().row + 1;
                    let insert_pos = body.start_byte() + 1;
                    edits.push((
                        insert_pos,
                        insert_pos,
                        format_line_tag(src, insert_pos, start_line, end_line),
                    ));
                }
            }
        } else if kind == "field_declaration"
            || (matches!(
                kind,
                "method_declaration" | "constructor_declaration" | "compact_constructor_declaration"
            ) && node.child_by_field_name("body").is_none()
                && find_first_child_of_kinds(node, &["block", "constructor_body"]).is_none())
        {
            let start_line = node.start_position().row + 1;
            let end_line = node.end_position().row + 1;
            let insert_pos = node.end_byte();
            edits.push((
                insert_pos,
                insert_pos,
                format_line_tag(src, insert_pos, start_line, end_line),
            ));
            return;
        }
    }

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
            let mut replacement = BODY_PLACEHOLDER.to_vec();
            if matches!(
                parent_kind,
                Some(
                    "method_declaration"
                        | "constructor_declaration"
                        | "compact_constructor_declaration"
                )
            ) {
                if let Some(parent) = node.parent() {
                    let start_line = parent.start_position().row + 1;
                    let end_line = parent.end_position().row + 1;
                    replacement.extend_from_slice(&format_line_tag(
                        src,
                        node.end_byte(),
                        start_line,
                        end_line,
                    ));
                }
            }
            edits.push((node.start_byte(), node.end_byte(), replacement));
        }
        return;
    }

    if cursor.goto_first_child() {
        loop {
            collect_skeleton_edits(cursor, Some(kind), src, edits);
            if !cursor.goto_next_sibling() {
                break;
            }
        }
        cursor.goto_parent();
    }
}
