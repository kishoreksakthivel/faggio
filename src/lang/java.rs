use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet};

use tree_sitter::{Node, Parser, Tree, TreeCursor};

use crate::error::FaggioError;
use crate::lang::{
    ExtractedGraph, LanguageSupport, RawEdge, RawSymbol, SkeletonResult, SkeletonSymbolSpan,
};
use crate::mad_sinks::classify_sink;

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
        let mut edges_map: EdgeMap = HashMap::new();

        let mut cursor = root.walk();
        for child in root.children(&mut cursor) {
            if is_type_declaration(child.kind()) {
                extract_type_decl(child, src, &ctx, None, &mut symbols, &mut edges_map);
            }
        }

        let mut edges: Vec<RawEdge> = edges_map
            .into_iter()
            .map(|((source_fqn, target_ref, edge_type), val)| {
                let mut tokens: Vec<String> = val.flow_meta_tokens.into_iter().collect();
                tokens.sort_by(|a, b| compare_arg_slots(a, b));
                RawEdge {
                    source_fqn,
                    target_ref,
                    edge_type,
                    flow_kind: val.flow_kind,
                    flow_meta: tokens.join(","),
                    confidence: val.confidence,
                }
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

struct EdgeValue {
    confidence: i32,
    flow_kind: String,
    flow_meta_tokens: BTreeSet<String>,
}

type EdgeMap = HashMap<(String, String, String), EdgeValue>;

fn compare_arg_slots(a: &str, b: &str) -> std::cmp::Ordering {
    match (
        a.strip_prefix("arg").and_then(|s| s.parse::<usize>().ok()),
        b.strip_prefix("arg").and_then(|s| s.parse::<usize>().ok()),
    ) {
        (Some(na), Some(nb)) => na.cmp(&nb),
        _ => a.cmp(b),
    }
}

fn extract_type_decl(
    node: Node<'_>,
    src: &[u8],
    ctx: &FileContext,
    outer_fqn: Option<&str>,
    symbols: &mut Vec<RawSymbol>,
    edges: &mut EdgeMap,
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
    let mut declared_fields: HashSet<String> = HashSet::new();
    let mut record_params: Vec<(String, String)> = Vec::new();
    if node.kind() == "record_declaration" {
        if let Some(params_node) = node.child_by_field_name("parameters") {
            collect_parameter_types(params_node, src, ctx, &mut record_params);
            for (pname, ptype) in &record_params {
                declared_fields.insert(pname.clone());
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
                            declared_fields.insert(field_name.clone());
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

                let sym_idx = symbols.len();
                symbols.push(make_symbol(
                    member_fqn.clone(),
                    short_name,
                    kind.to_string(),
                    sig,
                    member,
                ));

                let mut var_types = member_fields.clone();
                let mut param_slots: HashMap<String, (usize, String)> = HashMap::new();
                if let Some(params_node) = member.child_by_field_name("parameters") {
                    let slots = collect_param_slots(params_node, src, ctx);
                    for (idx, (pname, resolved_type, declared_type)) in slots.into_iter().enumerate() {
                        if let Some(rt) = resolved_type {
                            var_types.insert(pname.clone(), rt);
                        }
                        param_slots.insert(pname, (idx, declared_type));
                    }
                } else if member.kind() == "compact_constructor_declaration" {
                    for (idx, (pname, resolved_type)) in record_params.iter().enumerate() {
                        var_types.insert(pname.clone(), resolved_type.clone());
                        let declared = resolved_type
                            .rsplit('.')
                            .next()
                            .unwrap_or(resolved_type)
                            .to_string();
                        param_slots.insert(pname.clone(), (idx, declared));
                    }
                }

                let return_type = if member.kind() == "method_declaration" {
                    member
                        .child_by_field_name("type")
                        .and_then(|t| extract_declared_type_text(t, src))
                        .filter(|rt| rt != "void")
                } else {
                    None
                };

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
                        declared_fields: &declared_fields,
                        member_fqn: &member_fqn,
                    };
                    let mut state = MethodScanState::new(var_types, param_slots);
                    scan_calls_in_body(body, &call_ctx, &mut state, edges);
                    let (effects, mutates, transforms) = state.into_behavioral_fields(return_type.as_deref());
                    symbols[sym_idx].effects = effects;
                    symbols[sym_idx].mutates = mutates;
                    symbols[sym_idx].transforms = transforms;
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
    declared_fields: &'a HashSet<String>,
    member_fqn: &'a str,
}

struct ScopeFrame {
    declared_locals: HashSet<String>,
    prev_var_types: HashMap<String, Option<String>>,
    prev_lineage: HashMap<String, Option<BTreeSet<usize>>>,
}

impl ScopeFrame {
    fn new() -> Self {
        Self {
            declared_locals: HashSet::new(),
            prev_var_types: HashMap::new(),
            prev_lineage: HashMap::new(),
        }
    }
}

struct MethodScanState {
    var_types: HashMap<String, String>,
    param_slots: HashMap<String, (usize, String)>,
    local_scopes: Vec<ScopeFrame>,
    local_param_lineage: HashMap<String, BTreeSet<usize>>,
    effects: BTreeSet<&'static str>,
    mutates: BTreeSet<String>,
    return_param_slots: BTreeSet<usize>,
}

impl MethodScanState {
    fn new(
        var_types: HashMap<String, String>,
        param_slots: HashMap<String, (usize, String)>,
    ) -> Self {
        Self {
            var_types,
            param_slots,
            local_scopes: vec![ScopeFrame::new()],
            local_param_lineage: HashMap::new(),
            effects: BTreeSet::new(),
            mutates: BTreeSet::new(),
            return_param_slots: BTreeSet::new(),
        }
    }

    fn push_scope(&mut self) {
        self.local_scopes.push(ScopeFrame::new());
    }

    fn pop_scope(&mut self) {
        if let Some(frame) = self.local_scopes.pop() {
            for (name, prev) in frame.prev_var_types {
                match prev {
                    Some(v) => {
                        self.var_types.insert(name, v);
                    }
                    None => {
                        self.var_types.remove(&name);
                    }
                }
            }
            for (name, prev) in frame.prev_lineage {
                match prev {
                    Some(v) => {
                        self.local_param_lineage.insert(name, v);
                    }
                    None => {
                        self.local_param_lineage.remove(&name);
                    }
                }
            }
        }
    }

    fn declare_local(
        &mut self,
        name: String,
        resolved_type: Option<String>,
        lineage: Option<BTreeSet<usize>>,
    ) {
        if let Some(frame) = self.local_scopes.last_mut() {
            frame.declared_locals.insert(name.clone());
            if !frame.prev_var_types.contains_key(&name) {
                frame
                    .prev_var_types
                    .insert(name.clone(), self.var_types.get(&name).cloned());
            }
            if !frame.prev_lineage.contains_key(&name) {
                frame
                    .prev_lineage
                    .insert(name.clone(), self.local_param_lineage.get(&name).cloned());
            }
        }
        if let Some(ty) = resolved_type {
            self.var_types.insert(name.clone(), ty);
        }
        if let Some(slots) = lineage {
            if !slots.is_empty() {
                self.local_param_lineage.insert(name, slots);
            }
        }
    }

    fn is_local_var(&self, ident: &str) -> bool {
        self.local_scopes
            .iter()
            .any(|f| f.declared_locals.contains(ident))
    }

    fn is_unqualified_class_field(&self, ident: &str, ctx: &CallScanContext<'_>) -> bool {
        !self.param_slots.contains_key(ident)
            && !self.is_local_var(ident)
            && ctx.declared_fields.contains(ident)
    }

    fn into_behavioral_fields(self, return_type: Option<&str>) -> (String, String, String) {
        let effects = self.effects.into_iter().collect::<Vec<_>>().join(",");
        let mutates = self.mutates.into_iter().collect::<Vec<_>>().join(",");
        let transforms = if let Some(ret_ty) = return_type {
            let mut slot_types: HashMap<usize, &str> = HashMap::new();
            for (idx, pty) in self.param_slots.values() {
                slot_types.entry(*idx).or_insert(pty.as_str());
            }
            let mut pairs = Vec::new();
            let mut seen = HashSet::new();
            for slot_idx in self.return_param_slots {
                if let Some(&pty) = slot_types.get(&slot_idx) {
                    let entry = format!("{pty}->{ret_ty}");
                    if seen.insert(entry.clone()) {
                        pairs.push(entry);
                    }
                }
            }
            pairs.join(",")
        } else {
            String::new()
        };
        (effects, mutates, transforms)
    }
}

fn is_scoped_container(kind: &str) -> bool {
    matches!(
        kind,
        "block"
            | "enhanced_for_statement"
            | "for_statement"
            | "catch_clause"
            | "try_with_resources_statement"
            | "lambda_expression"
    )
}

fn scan_calls_in_body(
    node: Node<'_>,
    ctx: &CallScanContext<'_>,
    state: &mut MethodScanState,
    edges: &mut EdgeMap,
) {
    // Do not cross into nested local/anonymous class declarations as part of this method's body
    if is_type_declaration(node.kind()) {
        return;
    }

    let pushed_scope = is_scoped_container(node.kind());
    if pushed_scope {
        state.push_scope();
    }

    match node.kind() {
        "local_variable_declaration" => {
            let explicit_type = node
                .child_by_field_name("type")
                .and_then(|t| extract_type_name(t, ctx.src))
                .map(|raw| ctx.file_ctx.resolve_type(&raw));
            let is_var = node
                .child_by_field_name("type")
                .is_some_and(|t| node_text(ctx.src, t).trim() == "var");

            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "variable_declarator" {
                    if let Some(name_node) = child.child_by_field_name("name") {
                        let var_name = node_text(ctx.src, name_node).to_string();
                        let val_node = child.child_by_field_name("value");
                        let resolved = explicit_type.clone().or_else(|| {
                            if is_var {
                                val_node.and_then(|v| infer_expr_type(v, ctx, state))
                            } else {
                                None
                            }
                        });
                        let lineage = val_node.map(|v| collect_param_lineage_in_expr(v, ctx, state));
                        state.declare_local(var_name, resolved, lineage);
                    }
                }
            }
        }
        "resource" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let var_name = node_text(ctx.src, name_node).to_string();
                let type_node = node.child_by_field_name("type");
                let explicit_type = type_node
                    .and_then(|t| extract_type_name(t, ctx.src))
                    .map(|raw| ctx.file_ctx.resolve_type(&raw));
                let is_var = type_node.is_some_and(|t| node_text(ctx.src, t).trim() == "var");
                let val_node = node.child_by_field_name("value");
                let resolved = explicit_type.or_else(|| {
                    if is_var {
                        val_node.and_then(|v| infer_expr_type(v, ctx, state))
                    } else {
                        None
                    }
                });
                let lineage = val_node.map(|v| collect_param_lineage_in_expr(v, ctx, state));
                state.declare_local(var_name, resolved, lineage);
            }
        }
        "enhanced_for_statement" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let resolved = node
                    .child_by_field_name("type")
                    .and_then(|t| extract_type_name(t, ctx.src))
                    .map(|raw| ctx.file_ctx.resolve_type(&raw));
                state.declare_local(node_text(ctx.src, name_node).to_string(), resolved, None);
            }
        }
        "catch_formal_parameter" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let resolved = find_first_child_of_kinds(node, &["catch_type"])
                    .and_then(|ct| extract_first_type_in_subtree(ct, ctx.src))
                    .map(|raw| ctx.file_ctx.resolve_type(&raw));
                state.declare_local(node_text(ctx.src, name_node).to_string(), resolved, None);
            }
        }
        "lambda_expression" => {
            if let Some(params_node) = node.child_by_field_name("parameters") {
                match params_node.kind() {
                    "identifier" => {
                        state.declare_local(
                            node_text(ctx.src, params_node).to_string(),
                            None,
                            None,
                        );
                    }
                    "inferred_parameters" => {
                        let mut pcur = params_node.walk();
                        for child in params_node.children(&mut pcur) {
                            if child.kind() == "identifier" {
                                state.declare_local(
                                    node_text(ctx.src, child).to_string(),
                                    None,
                                    None,
                                );
                            }
                        }
                    }
                    "formal_parameters" => {
                        for (pname, resolved, _) in
                            collect_param_slots(params_node, ctx.src, ctx.file_ctx)
                        {
                            state.declare_local(pname, resolved, None);
                        }
                    }
                    _ => {}
                }
            }
        }
        "assignment_expression" => {
            if let Some(left) = node.child_by_field_name("left") {
                match left.kind() {
                    "field_access" => {
                        if let (Some(obj), Some(field)) = (
                            left.child_by_field_name("object"),
                            left.child_by_field_name("field"),
                        ) {
                            if obj.kind() == "this" {
                                let field_name = node_text(ctx.src, field);
                                record_field_write(field_name, ctx, state, edges);
                            } else if obj.kind() == "identifier" {
                                let ident = node_text(ctx.src, obj);
                                if let Some(&(slot_idx, _)) = state.param_slots.get(ident) {
                                    state.mutates.insert(format!("arg{slot_idx}"));
                                }
                            }
                        }
                    }
                    "identifier" => {
                        let ident = node_text(ctx.src, left);
                        if state.is_unqualified_class_field(ident, ctx) {
                            record_field_write(ident, ctx, state, edges);
                        } else if state.is_local_var(ident) {
                            if let Some(right) = node.child_by_field_name("right") {
                                let slots = collect_param_lineage_in_expr(right, ctx, state);
                                if !slots.is_empty() {
                                    state
                                        .local_param_lineage
                                        .entry(ident.to_string())
                                        .or_default()
                                        .extend(slots);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        "update_expression" => {
            if let Some(target) = find_first_child_of_kinds(node, &["field_access", "identifier"]) {
                match target.kind() {
                    "field_access" => {
                        if let (Some(obj), Some(field)) = (
                            target.child_by_field_name("object"),
                            target.child_by_field_name("field"),
                        ) {
                            if obj.kind() == "this" {
                                let field_name = node_text(ctx.src, field);
                                record_field_write(field_name, ctx, state, edges);
                            }
                        }
                    }
                    "identifier" => {
                        let ident = node_text(ctx.src, target);
                        if state.is_unqualified_class_field(ident, ctx) {
                            record_field_write(ident, ctx, state, edges);
                        }
                    }
                    _ => {}
                }
            }
        }
        "method_invocation" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let method_name = node_text(ctx.src, name_node);
                let object_node = node.child_by_field_name("object");
                let (target_ref, confidence, receiver_type) =
                    resolve_call_target_and_receiver(object_node, method_name, ctx, state);

                if let Some(ref recv_ty) = receiver_type {
                    if let Some(effect) = classify_sink(recv_ty, method_name) {
                        state.effects.insert(effect);
                    }
                }

                if is_mutating_method_name(method_name) {
                    if let Some(obj) = object_node {
                        match obj.kind() {
                            "identifier" => {
                                let ident = node_text(ctx.src, obj);
                                if let Some(&(slot_idx, _)) = state.param_slots.get(ident) {
                                    state.mutates.insert(format!("arg{slot_idx}"));
                                } else if state.is_unqualified_class_field(ident, ctx) {
                                    state.mutates.insert(format!("this.{ident}"));
                                } else if state.is_local_var(ident) {
                                    if let Some(args_node) = node.child_by_field_name("arguments") {
                                        let arg_slots =
                                            collect_param_lineage_in_expr(args_node, ctx, state);
                                        if !arg_slots.is_empty() {
                                            state
                                                .local_param_lineage
                                                .entry(ident.to_string())
                                                .or_default()
                                                .extend(arg_slots);
                                        }
                                    }
                                }
                            }
                            "field_access" => {
                                if let (Some(base), Some(field)) = (
                                    obj.child_by_field_name("object"),
                                    obj.child_by_field_name("field"),
                                ) {
                                    if base.kind() == "this" {
                                        let field_name = node_text(ctx.src, field);
                                        state.mutates.insert(format!("this.{field_name}"));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }

                let arg_flow_tokens = node
                    .child_by_field_name("arguments")
                    .map(|args| collect_call_arg_param_slots(args, ctx.src, &state.param_slots))
                    .unwrap_or_default();

                if !(confidence < 100 && is_java_object_method(method_name)) {
                    record_edge_with_flow(
                        edges,
                        ctx.member_fqn,
                        &target_ref,
                        "CALLS",
                        "CALLS",
                        &arg_flow_tokens,
                        confidence,
                    );
                }
            }
        }
        "return_statement" => {
            if let Some(ret_expr) = find_return_expr(node) {
                let mut idents = HashSet::new();
                collect_expr_identifiers(ret_expr, ctx.src, &mut idents);
                for ident in idents {
                    if let Some(&(slot_idx, _)) = state.param_slots.get(&ident) {
                        state.return_param_slots.insert(slot_idx);
                    } else if let Some(slots) = state.local_param_lineage.get(&ident) {
                        state.return_param_slots.extend(slots.iter().copied());
                    }
                }
            }
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        scan_calls_in_body(child, ctx, state, edges);
    }

    if pushed_scope {
        state.pop_scope();
    }
}

fn record_field_write(
    field_name: &str,
    ctx: &CallScanContext<'_>,
    state: &mut MethodScanState,
    edges: &mut EdgeMap,
) {
    if field_name.is_empty() {
        return;
    }
    state.mutates.insert(format!("this.{field_name}"));
    let field_fqn = format!("{}.{field_name}", ctx.enclosing_type_fqn);
    record_edge(edges, ctx.member_fqn, &field_fqn, "WRITES_FIELD", 100);
}

fn is_mutating_method_name(name: &str) -> bool {
    name.starts_with("set")
        || matches!(
            name,
            "put" | "add" | "append" | "putAll" | "remove" | "clear"
        )
}

fn collect_call_arg_param_slots(
    args_node: Node<'_>,
    src: &[u8],
    param_slots: &HashMap<String, (usize, String)>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = args_node.walk();
    for (arg_idx, arg) in args_node.named_children(&mut cursor).enumerate() {
        let unwrapped = unwrap_expr(arg);
        if unwrapped.kind() == "identifier" {
            let ident = node_text(src, unwrapped);
            if param_slots.contains_key(ident) {
                out.push(format!("arg{arg_idx}"));
            }
        }
    }
    out
}

fn unwrap_expr(mut node: Node<'_>) -> Node<'_> {
    loop {
        match node.kind() {
            "parenthesized_expression" => {
                let inner = {
                    let mut cur = node.walk();
                    let found = node.named_children(&mut cur).next();
                    found
                };
                if let Some(inner) = inner {
                    node = inner;
                } else {
                    break;
                }
            }
            "cast_expression" => {
                if let Some(inner) = node.child_by_field_name("value") {
                    node = inner;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    node
}

fn find_return_expr(return_node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = return_node.walk();
    let found = return_node.named_children(&mut cursor).next();
    found
}

fn collect_param_lineage_in_expr(
    expr: Node<'_>,
    ctx: &CallScanContext<'_>,
    state: &MethodScanState,
) -> BTreeSet<usize> {
    let mut idents = HashSet::new();
    collect_expr_identifiers(expr, ctx.src, &mut idents);
    let mut slots = BTreeSet::new();
    for ident in idents {
        if let Some(&(slot_idx, _)) = state.param_slots.get(&ident) {
            slots.insert(slot_idx);
        }
    }
    slots
}

fn collect_expr_identifiers(node: Node<'_>, src: &[u8], out: &mut HashSet<String>) {
    match node.kind() {
        "identifier" => {
            out.insert(node_text(src, node).to_string());
        }
        "field_access" => {
            if let Some(obj) = node.child_by_field_name("object") {
                if obj.kind() != "this" {
                    collect_expr_identifiers(obj, src, out);
                }
            }
        }
        "method_invocation" => {
            if let Some(obj) = node.child_by_field_name("object") {
                collect_expr_identifiers(obj, src, out);
            }
            if let Some(args) = node.child_by_field_name("arguments") {
                collect_expr_identifiers(args, src, out);
            }
        }
        "type_identifier" | "scoped_type_identifier" | "type_arguments" => {}
        _ => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if node.kind() == "object_creation_expression"
                    && matches!(child.kind(), "type_identifier" | "scoped_type_identifier" | "generic_type")
                {
                    continue;
                }
                collect_expr_identifiers(child, src, out);
            }
        }
    }
}

fn infer_expr_type(
    expr: Node<'_>,
    ctx: &CallScanContext<'_>,
    state: &MethodScanState,
) -> Option<String> {
    let unwrapped = unwrap_expr(expr);
    match unwrapped.kind() {
        "object_creation_expression" => unwrapped
            .child_by_field_name("type")
            .and_then(|t| extract_type_name(t, ctx.src))
            .map(|raw| ctx.file_ctx.resolve_type(&raw)),
        "identifier" => state.var_types.get(node_text(ctx.src, unwrapped)).cloned(),
        "method_invocation" => {
            let method_name = unwrapped
                .child_by_field_name("name")
                .map(|n| node_text(ctx.src, n))?;
            if let Some(obj) = unwrapped.child_by_field_name("object") {
                if obj.kind() == "identifier" {
                    let ident = node_text(ctx.src, obj);
                    if ident.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                        && matches!(method_name, "newHttpClient" | "create")
                    {
                        return Some(ctx.file_ctx.resolve_type(ident));
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn resolve_call_target_and_receiver(
    object_node: Option<Node<'_>>,
    method_name: &str,
    ctx: &CallScanContext<'_>,
    state: &MethodScanState,
) -> (String, i32, Option<String>) {
    let Some(obj) = object_node else {
        if ctx.enclosing_methods.contains(method_name) {
            return (
                format!("{}.{method_name}", ctx.enclosing_type_fqn),
                100,
                Some(ctx.enclosing_type_fqn.to_string()),
            );
        }
        return (method_name.to_string(), 70, None);
    };

    match obj.kind() {
        "this" => (
            format!("{}.{method_name}", ctx.enclosing_type_fqn),
            100,
            Some(ctx.enclosing_type_fqn.to_string()),
        ),
        "super" => {
            if let Some(super_fqn) = ctx.superclass_fqn {
                (
                    format!("{super_fqn}.{method_name}"),
                    100,
                    Some(super_fqn.to_string()),
                )
            } else {
                (method_name.to_string(), 70, None)
            }
        }
        "identifier" => {
            let ident = node_text(ctx.src, obj);
            if let Some(var_type) = state.var_types.get(ident) {
                return (
                    format!("{var_type}.{method_name}"),
                    100,
                    Some(var_type.clone()),
                );
            }
            if ident.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                let resolved = ctx.file_ctx.resolve_type(ident);
                return (format!("{resolved}.{method_name}"), 100, Some(resolved));
            }
            (method_name.to_string(), 70, None)
        }
        "field_access" => {
            if let (Some(base), Some(field)) = (
                obj.child_by_field_name("object"),
                obj.child_by_field_name("field"),
            ) {
                if base.kind() == "this" {
                    let field_name = node_text(ctx.src, field);
                    if let Some(field_type) = state.var_types.get(field_name) {
                        return (
                            format!("{field_type}.{method_name}"),
                            100,
                            Some(field_type.clone()),
                        );
                    }
                } else {
                    let full = node_text(ctx.src, obj).trim();
                    if is_qualified_type_expr(full) {
                        return (
                            format!("{full}.{method_name}"),
                            100,
                            Some(full.to_string()),
                        );
                    }
                }
            }
            (method_name.to_string(), 70, None)
        }
        "object_creation_expression" => {
            if let Some(created_ty) = obj
                .child_by_field_name("type")
                .and_then(|t| extract_type_name(t, ctx.src))
            {
                let resolved = ctx.file_ctx.resolve_type(&created_ty);
                return (format!("{resolved}.{method_name}"), 100, Some(resolved));
            }
            (method_name.to_string(), 70, None)
        }
        _ => (method_name.to_string(), 70, None),
    }
}

fn is_qualified_type_expr(text: &str) -> bool {
    let mut parts = text.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    if first.is_empty() || !first.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
        return false;
    }
    let Some(last) = text.rsplit('.').next() else {
        return false;
    };
    !last.is_empty() && last.chars().next().is_some_and(|c| c.is_ascii_uppercase())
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

fn collect_param_slots(
    params_node: Node<'_>,
    src: &[u8],
    ctx: &FileContext,
) -> Vec<(String, Option<String>, String)> {
    let mut out = Vec::new();
    let mut cursor = params_node.walk();
    for child in params_node.children(&mut cursor) {
        match child.kind() {
            "formal_parameter" => {
                if let (Some(type_node), Some(name_node)) = (
                    child.child_by_field_name("type"),
                    child.child_by_field_name("name"),
                ) {
                    let resolved = extract_type_name(type_node, src).map(|r| ctx.resolve_type(&r));
                    let declared = extract_declared_type_text(type_node, src)
                        .unwrap_or_else(|| "Object".to_string());
                    out.push((node_text(src, name_node).to_string(), resolved, declared));
                }
            }
            "spread_parameter" => {
                let raw_type = child
                    .children(&mut child.walk())
                    .find_map(|c| extract_type_name(c, src));
                let declared = child
                    .children(&mut child.walk())
                    .find_map(|c| extract_declared_type_text(c, src))
                    .map(|t| format!("{t}[]"))
                    .unwrap_or_else(|| "Object[]".to_string());
                let name_node = find_first_child_of_kinds(child, &["variable_declarator"])
                    .and_then(|vd| vd.child_by_field_name("name"))
                    .or_else(|| find_first_child_of_kinds(child, &["identifier"]));
                if let Some(nn) = name_node {
                    out.push((
                        node_text(src, nn).to_string(),
                        raw_type.map(|rt| ctx.resolve_type(&rt)),
                        declared,
                    ));
                }
            }
            _ => {}
        }
    }
    out
}

fn extract_declared_type_text(node: Node<'_>, src: &[u8]) -> Option<String> {
    match node.kind() {
        "void_type" | "integral_type" | "floating_point_type" | "boolean_type" => {
            Some(node_text(src, node).trim().to_string())
        }
        "type_identifier" | "identifier" => {
            let text = node_text(src, node).trim();
            if text.is_empty() || text == "var" {
                None
            } else {
                Some(text.to_string())
            }
        }
        "scoped_type_identifier" | "scoped_identifier" => {
            let mut parts = Vec::new();
            collect_scoped_type_parts(node, src, &mut parts);
            parts.into_iter().last()
        }
        "generic_type" => {
            let mut base_name: Option<String> = None;
            let mut type_args: Option<String> = None;
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "type_arguments" {
                    let mut args = Vec::new();
                    let mut acur = child.walk();
                    for arg_child in child.named_children(&mut acur) {
                        if let Some(arg_txt) = extract_declared_type_text(arg_child, src) {
                            args.push(arg_txt);
                        } else {
                            let raw = collapse_whitespace(node_text(src, arg_child).trim());
                            if !raw.is_empty() {
                                args.push(raw);
                            }
                        }
                    }
                    if !args.is_empty() {
                        type_args = Some(format!("<{}>", args.join(",")));
                    }
                } else if base_name.is_none() {
                    base_name = extract_declared_type_text(child, src);
                }
            }
            match (base_name, type_args) {
                (Some(b), Some(a)) => Some(format!("{b}{a}")),
                (Some(b), None) => Some(b),
                _ => None,
            }
        }
        "array_type" => node
            .child_by_field_name("element")
            .and_then(|el| extract_declared_type_text(el, src))
            .map(|el| format!("{el}[]")),
        "annotated_type" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() != "marker_annotation" && child.kind() != "annotation" {
                    if let Some(inner) = extract_declared_type_text(child, src) {
                        return Some(inner);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn collect_parameter_types(
    params_node: Node<'_>,
    src: &[u8],
    ctx: &FileContext,
    out: &mut Vec<(String, String)>,
) {
    for (pname, resolved, _) in collect_param_slots(params_node, src, ctx) {
        if let Some(rt) = resolved {
            out.push((pname, rt));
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
        effects: String::new(),
        mutates: String::new(),
        transforms: String::new(),
    }
}

fn record_edge(
    edges: &mut EdgeMap,
    source_fqn: &str,
    target_ref: &str,
    edge_type: &str,
    confidence: i32,
) {
    record_edge_with_flow(
        edges,
        source_fqn,
        target_ref,
        edge_type,
        edge_type,
        &[],
        confidence,
    );
}

fn record_edge_with_flow(
    edges: &mut EdgeMap,
    source_fqn: &str,
    target_ref: &str,
    edge_type: &str,
    flow_kind: &str,
    flow_meta_tokens: &[String],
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
            if confidence > prev.confidence {
                prev.confidence = confidence;
            }
            for tok in flow_meta_tokens {
                prev.flow_meta_tokens.insert(tok.clone());
            }
        })
        .or_insert_with(|| EdgeValue {
            confidence,
            flow_kind: flow_kind.to_string(),
            flow_meta_tokens: flow_meta_tokens.iter().cloned().collect(),
        });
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_behavioral_mutations_field_writes_transforms_and_sinks() {
        let src = r#"package com.acme.billing;

import java.sql.Connection;
import java.sql.PreparedStatement;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.nio.file.Files;
import java.nio.file.Path;
import com.fasterxml.jackson.databind.ObjectMapper;

public class OrderProcessor {
    private String lastOrderId;
    private int processedCount;
    private Connection conn;
    private HttpClient httpClient;

    public void processOrder(Order order, int attempt) throws Exception {
        this.lastOrderId = order.getId();
        processedCount++;
        order.setStatus("PROCESSED");

        // Local variables must NOT emit WRITES_FIELD or appear in mutates
        int localTotal = 0;
        localTotal += attempt;
        StringBuilder sb = new StringBuilder();
        sb.append(localTotal);

        // Pass arg0 (order) into helper call -> flow_meta = "arg0"
        enrichOrder(order);

        // External sinks: DB_IO + HTTP_OUT
        try (PreparedStatement ps = conn.prepareStatement("UPDATE orders SET status = ?")) {
            ps.executeUpdate();
        }
        httpClient.send(null, null);
    }

    public void shadowFieldWithLocal(int attempt) {
        // Local variable shadowing a class field must NOT emit WRITES_FIELD
        int processedCount = 0;
        processedCount = 10 + attempt;
    }

    public void enrichOrder(Order target) {
        target.setStatus("ENRICHED");
    }

    public void updateWithOffset(int id, Order target) {
        target.setStatus("OFFSET");
    }

    public OrderDto mapDirect(OrderEntity entity) {
        return new OrderDto(entity.getId());
    }

    public OrderDto mapOneHop(OrderEntity entity) {
        OrderDto dto = new OrderDto();
        dto.setId(entity.getId());
        return dto;
    }

    public String writeAudit(String payload, Path outPath) throws Exception {
        var mapper = new ObjectMapper();
        String json = mapper.writeValueAsString(payload);
        Files.writeString(outPath, json);
        return json;
    }
}
"#;

        let graph = JavaSupport
            .extract_graph("src/com/acme/billing/OrderProcessor.java", src.as_bytes())
            .expect("extract_graph");

        let find_sym = |name: &str| {
            graph
                .symbols
                .iter()
                .find(|s| s.short_name == name)
                .unwrap_or_else(|| panic!("missing symbol {name}"))
        };

        let proc_sym = find_sym("processOrder");
        assert!(
            proc_sym.mutates.contains("arg0"),
            "expected arg0 in mutates: {}",
            proc_sym.mutates
        );
        assert!(
            proc_sym.mutates.contains("this.lastOrderId"),
            "expected this.lastOrderId in mutates: {}",
            proc_sym.mutates
        );
        assert!(
            proc_sym.mutates.contains("this.processedCount"),
            "expected this.processedCount in mutates: {}",
            proc_sym.mutates
        );
        assert!(
            !proc_sym.mutates.contains("localTotal") && !proc_sym.mutates.contains("sb"),
            "local variables must not appear in mutates: {}",
            proc_sym.mutates
        );
        assert_eq!(proc_sym.effects, "DB_IO,HTTP_OUT");

        // WRITES_FIELD only for class fields, never for local variables
        let writes: Vec<&str> = graph
            .edges
            .iter()
            .filter(|e| {
                e.source_fqn == "com.acme.billing.OrderProcessor.processOrder"
                    && e.edge_type == "WRITES_FIELD"
            })
            .map(|e| e.target_ref.as_str())
            .collect();
        assert!(writes.contains(&"com.acme.billing.OrderProcessor.lastOrderId"));
        assert!(writes.contains(&"com.acme.billing.OrderProcessor.processedCount"));
        assert_eq!(writes.len(), 2, "unexpected WRITES_FIELD edges: {writes:?}");

        // CALLS edge passing ParamSlot records flow_meta without duplicating the edge
        let enrich_edges: Vec<&RawEdge> = graph
            .edges
            .iter()
            .filter(|e| {
                e.source_fqn == "com.acme.billing.OrderProcessor.processOrder"
                    && e.target_ref == "com.acme.billing.OrderProcessor.enrichOrder"
            })
            .collect();
        assert_eq!(enrich_edges.len(), 1);
        assert_eq!(enrich_edges[0].edge_type, "CALLS");
        assert_eq!(enrich_edges[0].flow_kind, "CALLS");
        assert_eq!(enrich_edges[0].flow_meta, "arg0");

        // Primitive arg0 does not shift arg1
        let offset_sym = find_sym("updateWithOffset");
        assert_eq!(offset_sym.mutates, "arg1");

        // Direct and 1-hop transforms
        let map_direct = find_sym("mapDirect");
        assert_eq!(map_direct.transforms, "OrderEntity->OrderDto");
        let map_one_hop = find_sym("mapOneHop");
        assert_eq!(map_one_hop.transforms, "OrderEntity->OrderDto");

        // FILE_IO + XML_IO sinks and String->String 1-hop transform
        let audit_sym = find_sym("writeAudit");
        assert_eq!(audit_sym.effects, "FILE_IO,XML_IO");
        assert_eq!(audit_sym.transforms, "String->String");

        // Shadowed local variable with same name as class field emits zero WRITES_FIELD edges
        let shadow_sym = find_sym("shadowFieldWithLocal");
        assert_eq!(shadow_sym.mutates, "");
        assert!(!graph.edges.iter().any(|e| {
            e.source_fqn == "com.acme.billing.OrderProcessor.shadowFieldWithLocal"
                && e.edge_type == "WRITES_FIELD"
        }));
    }
}
