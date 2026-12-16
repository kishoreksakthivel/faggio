use std::collections::HashMap;
use std::fmt::Write as _;

use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use quick_xml::XmlVersion;

use crate::error::FaggioError;
use crate::lang::{
    ExtractedGraph, LanguageSupport, RawEdge, RawSymbol, SkeletonResult, SkeletonSymbolSpan,
};

const KEY_ATTRIBUTES: &[&str] = &[
    "id",
    "name",
    "class",
    "type",
    "path",
    "url-pattern",
    "servlet-name",
    "servlet-class",
    "bean",
    "ref",
];

#[derive(Debug, Clone)]
struct OpenElement {
    tag: String,
    attrs: Vec<(String, String)>,
    has_text: bool,
    opening_emitted: bool,
}

/// Streaming pull-parser skeletonizer and `web.xml` dispatch mapper for XML files.
#[derive(Debug, Default, Clone, Copy)]
pub struct XmlSupport;

impl LanguageSupport for XmlSupport {
    fn id(&self) -> &'static str {
        "xml"
    }

    fn extensions(&self) -> &[&'static str] {
        &["xml"]
    }

    fn skeletonize(&self, rel_path: &str, src: &[u8]) -> Result<SkeletonResult, FaggioError> {
        let raw_str = std::str::from_utf8(src).map_err(|e| {
            FaggioError::InvalidUtf8(format!("invalid UTF-8 in XML file '{rel_path}': {e}"))
        })?;
        let xml_str = raw_str.strip_prefix('\u{feff}').unwrap_or(raw_str);

        let mut reader = Reader::from_str(xml_str);
        reader.config_mut().trim_text(true);
        reader.config_mut().check_end_names = true;

        let mut out = String::with_capacity(xml_str.len() / 2);
        let mut stack: Vec<OpenElement> = Vec::new();
        let mut has_parse_errors = false;
        let mut saw_element = false;

        loop {
            match reader.read_event() {
                Ok(Event::Start(e)) => {
                    saw_element = true;
                    flush_parent_before_child(&mut stack, &mut out);
                    let attrs = extract_key_attrs(&e, &mut has_parse_errors);
                    stack.push(OpenElement {
                        tag: e.name().as_ref().to_string(),
                        attrs,
                        has_text: false,
                        opening_emitted: false,
                    });
                }
                Ok(Event::Empty(e)) => {
                    saw_element = true;
                    flush_parent_before_child(&mut stack, &mut out);
                    let attrs = extract_key_attrs(&e, &mut has_parse_errors);
                    let depth = stack.len();
                    write_indent(&mut out, depth);
                    write_open_tag(&mut out, e.name().as_ref(), &attrs, true);
                    out.push('\n');
                }
                Ok(Event::Text(t)) => {
                    if !t.trim().is_empty() {
                        if let Some(top) = stack.last_mut() {
                            top.has_text = true;
                        } else {
                            has_parse_errors = true;
                        }
                    }
                }
                Ok(Event::CData(c)) => {
                    if !c.trim().is_empty() {
                        if let Some(top) = stack.last_mut() {
                            top.has_text = true;
                        } else {
                            has_parse_errors = true;
                        }
                    }
                }
                Ok(Event::GeneralRef(_)) => {
                    if let Some(top) = stack.last_mut() {
                        top.has_text = true;
                    } else {
                        has_parse_errors = true;
                    }
                }
                Ok(Event::End(e)) => {
                    if let Some(elem) = stack.pop() {
                        let end_qname = e.name();
                        let end_name = end_qname.as_ref();
                        if elem.tag != end_name {
                            has_parse_errors = true;
                        }
                        let depth = stack.len();
                        if !elem.opening_emitted {
                            write_indent(&mut out, depth);
                            if elem.has_text {
                                write_open_tag(&mut out, &elem.tag, &elem.attrs, false);
                                let _ = writeln!(out, "...</{}>", elem.tag);
                            } else {
                                write_open_tag(&mut out, &elem.tag, &elem.attrs, true);
                                out.push('\n');
                            }
                        } else {
                            if elem.has_text {
                                write_indent(&mut out, depth + 1);
                                out.push_str("...\n");
                            }
                            write_indent(&mut out, depth);
                            let _ = writeln!(out, "</{}>", elem.tag);
                        }
                    } else {
                        has_parse_errors = true;
                    }
                }
                Ok(Event::Eof) => break,
                Ok(Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_)) => {}
                Err(_) => {
                    has_parse_errors = true;
                    break;
                }
            }
        }

        if !stack.is_empty() {
            has_parse_errors = true;
            while let Some(elem) = stack.pop() {
                let depth = stack.len();
                if !elem.opening_emitted {
                    write_indent(&mut out, depth);
                    write_open_tag(&mut out, &elem.tag, &elem.attrs, false);
                    if elem.has_text {
                        let _ = writeln!(out, "...</{}>", elem.tag);
                    } else {
                        let _ = writeln!(out, "</{}>", elem.tag);
                    }
                } else {
                    if elem.has_text {
                        write_indent(&mut out, depth + 1);
                        out.push_str("...\n");
                    }
                    write_indent(&mut out, depth);
                    let _ = writeln!(out, "</{}>", elem.tag);
                }
            }
        }

        if !saw_element && !xml_str.trim().is_empty() {
            has_parse_errors = true;
        }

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

        let skeleton_text = annotate_xml_skeleton_lines(out.trim_end_matches('\n'), &symbol_spans);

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
        let raw_str = std::str::from_utf8(src).map_err(|e| {
            FaggioError::InvalidUtf8(format!("invalid UTF-8 in XML file '{rel_path}': {e}"))
        })?;
        let xml_str = raw_str.strip_prefix('\u{feff}').unwrap_or(raw_str);
        let bom_len = raw_str.len() - xml_str.len();

        let (servlets, filters) = pass1_collect_components(xml_str);
        let graph = pass2_extract_mappings(rel_path, xml_str, src, bom_len, &servlets, &filters);
        Ok(graph)
    }
}

/// Normalizes a repository-relative XML path to forward slashes for deterministic FQN namespacing.
pub fn normalize_xml_rel_path(rel_path: &str) -> String {
    let replaced = rel_path.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "web.xml".to_string()
    } else {
        parts.join("/")
    }
}

/// Builds a collision-free FQN for a `web.xml` servlet or filter URL mapping.
pub fn xml_endpoint_fqn(rel_path: &str, component_name: &str, pattern: &str) -> String {
    let norm_path = normalize_xml_rel_path(rel_path);
    format!("{norm_path}:{component_name}:{pattern}")
}

/// Builds a collision-free FQN for a `web.xml` `<listener>` entry.
pub fn xml_listener_fqn(rel_path: &str, listener_class: &str) -> String {
    let norm_path = normalize_xml_rel_path(rel_path);
    format!("{norm_path}:listener:{listener_class}")
}

fn annotate_xml_skeleton_lines(skeleton: &str, symbols: &[SkeletonSymbolSpan]) -> String {
    if symbols.is_empty() {
        return skeleton.to_string();
    }
    let mut unique_ranges: Vec<(usize, usize)> = Vec::new();
    for sym in symbols {
        let range = (sym.start_line, sym.end_line);
        if !unique_ranges.contains(&range) {
            unique_ranges.push(range);
        }
    }
    let mut range_iter = unique_ranges.into_iter();
    let mut annotated = String::with_capacity(skeleton.len() + symbols.len() * 16);
    for (idx, line) in skeleton.split('\n').enumerate() {
        if idx > 0 {
            annotated.push('\n');
        }
        annotated.push_str(line);
        let trimmed = line.trim();
        if trimmed.starts_with("</servlet-mapping>")
            || trimmed.starts_with("</filter-mapping>")
            || trimmed.starts_with("</listener>")
        {
            if let Some((start_line, end_line)) = range_iter.next() {
                let _ = write!(annotated, " <!-- L{start_line}-{end_line} -->");
            }
        }
    }
    annotated
}

fn pass1_collect_components(xml_str: &str) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut servlets: HashMap<String, String> = HashMap::new();
    let mut filters: HashMap<String, String> = HashMap::new();

    let mut reader = Reader::from_str(xml_str);
    reader.config_mut().trim_text(true);

    let mut stack: Vec<String> = Vec::new();
    let mut cur_name = String::new();
    let mut cur_class = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let local = local_tag_name(e.name().as_ref()).to_string();
                if local == "servlet" || local == "filter" {
                    cur_name.clear();
                    cur_class.clear();
                }
                stack.push(local);
            }
            Ok(Event::Text(t)) => {
                if let (Some(parent), Some(leaf)) = (
                    stack.len().checked_sub(2).and_then(|i| stack.get(i)),
                    stack.last(),
                ) {
                    match (parent.as_str(), leaf.as_str()) {
                        ("servlet", "servlet-name") | ("filter", "filter-name") => {
                            cur_name.push_str(&t);
                        }
                        ("servlet", "servlet-class") | ("filter", "filter-class") => {
                            cur_class.push_str(&t);
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                let end_qname = e.name();
                let end_local = local_tag_name(end_qname.as_ref());
                if stack.last().map(String::as_str) == Some(end_local) {
                    stack.pop();
                }
                match end_local {
                    "servlet" => {
                        let name = cur_name.trim();
                        let class = cur_class.trim();
                        if !name.is_empty() && !class.is_empty() {
                            servlets.insert(name.to_string(), class.to_string());
                        }
                        cur_name.clear();
                        cur_class.clear();
                    }
                    "filter" => {
                        let name = cur_name.trim();
                        let class = cur_class.trim();
                        if !name.is_empty() && !class.is_empty() {
                            filters.insert(name.to_string(), class.to_string());
                        }
                        cur_name.clear();
                        cur_class.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    (servlets, filters)
}

fn pass2_extract_mappings(
    rel_path: &str,
    xml_str: &str,
    src: &[u8],
    bom_len: usize,
    servlets: &HashMap<String, String>,
    filters: &HashMap<String, String>,
) -> ExtractedGraph {
    let mut reader = Reader::from_str(xml_str);
    reader.config_mut().trim_text(true);

    let mut symbols = Vec::new();
    let mut edges = Vec::new();
    let mut stack: Vec<String> = Vec::new();

    let mut block_start: usize = 0;
    let mut cur_target_name = String::new();
    let mut cur_pattern = String::new();
    let mut cur_patterns: Vec<String> = Vec::new();
    let mut cur_listener_class = String::new();

    loop {
        let pos_before = reader.buffer_position() as usize;
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let local = local_tag_name(e.name().as_ref()).to_string();
                let tag_start = xml_str.as_bytes()[pos_before..]
                    .iter()
                    .position(|&b| b == b'<')
                    .map(|offset| pos_before + offset)
                    .unwrap_or(pos_before)
                    + bom_len;
                match local.as_str() {
                    "servlet-mapping" | "filter-mapping" => {
                        block_start = tag_start;
                        cur_target_name.clear();
                        cur_patterns.clear();
                    }
                    "url-pattern" => {
                        cur_pattern.clear();
                    }
                    "listener" => {
                        block_start = tag_start;
                        cur_listener_class.clear();
                    }
                    _ => {}
                }
                stack.push(local);
            }
            Ok(Event::Text(t)) => {
                if let (Some(parent), Some(leaf)) = (
                    stack.len().checked_sub(2).and_then(|i| stack.get(i)),
                    stack.last(),
                ) {
                    match (parent.as_str(), leaf.as_str()) {
                        ("servlet-mapping", "servlet-name") | ("filter-mapping", "filter-name") => {
                            cur_target_name.push_str(&t);
                        }
                        ("servlet-mapping" | "filter-mapping", "url-pattern") => {
                            cur_pattern.push_str(&t);
                        }
                        ("listener", "listener-class") => {
                            cur_listener_class.push_str(&t);
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::End(e)) => {
                let end_qname = e.name();
                let end_local = local_tag_name(end_qname.as_ref());
                if stack.last().map(String::as_str) == Some(end_local) {
                    stack.pop();
                }
                match end_local {
                    "url-pattern" => {
                        let p = cur_pattern.trim();
                        if !p.is_empty() {
                            cur_patterns.push(p.to_string());
                        }
                        cur_pattern.clear();
                    }
                    "servlet-mapping" => {
                        let end_byte = ((reader.buffer_position() as usize) + bom_len).min(src.len());
                        let name = cur_target_name.trim().to_string();
                        if !name.is_empty() && !cur_patterns.is_empty() {
                            let resolved = servlets.get(&name);
                            emit_mapping_symbols(
                                rel_path,
                                "servlet-mapping",
                                &name,
                                resolved.map(String::as_str),
                                &cur_patterns,
                                src,
                                block_start,
                                end_byte,
                                &mut symbols,
                                &mut edges,
                            );
                        }
                        cur_target_name.clear();
                        cur_patterns.clear();
                    }
                    "filter-mapping" => {
                        let end_byte = ((reader.buffer_position() as usize) + bom_len).min(src.len());
                        let name = cur_target_name.trim().to_string();
                        if !name.is_empty() && !cur_patterns.is_empty() {
                            let resolved = filters.get(&name);
                            emit_mapping_symbols(
                                rel_path,
                                "filter-mapping",
                                &name,
                                resolved.map(String::as_str),
                                &cur_patterns,
                                src,
                                block_start,
                                end_byte,
                                &mut symbols,
                                &mut edges,
                            );
                        }
                        cur_target_name.clear();
                        cur_patterns.clear();
                    }
                    "listener" => {
                        let end_byte = ((reader.buffer_position() as usize) + bom_len).min(src.len());
                        let listener_class = cur_listener_class.trim().to_string();
                        if !listener_class.is_empty() {
                            let fqn = xml_listener_fqn(rel_path, &listener_class);
                            let start_line = line_at_byte(src, block_start);
                            let end_line = line_at_byte(src, end_byte.saturating_sub(1));
                            symbols.push(RawSymbol {
                                fqn: fqn.clone(),
                                short_name: listener_class.clone(),
                                kind: "xml_listener".to_string(),
                                signature: format!("<listener> {listener_class}"),
                                start_byte: block_start.min(end_byte),
                                end_byte,
                                start_line,
                                end_line,
                                effects: String::new(),
                                mutates: String::new(),
                                transforms: String::new(),
                            });
                            edges.push(RawEdge {
                                source_fqn: fqn,
                                target_ref: listener_class,
                                edge_type: "XML_MAPS_TO".to_string(),
                                flow_kind: "XML_MAPS_TO".to_string(),
                                flow_meta: String::new(),
                                confidence: 100,
                            });
                        }
                        cur_listener_class.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }

    ExtractedGraph { symbols, edges }
}

#[allow(clippy::too_many_arguments)]
fn emit_mapping_symbols(
    rel_path: &str,
    tag_label: &str,
    component_name: &str,
    resolved_class: Option<&str>,
    patterns: &[String],
    src: &[u8],
    start_byte: usize,
    end_byte: usize,
    symbols: &mut Vec<RawSymbol>,
    edges: &mut Vec<RawEdge>,
) {
    let start_line = line_at_byte(src, start_byte);
    let end_line = line_at_byte(src, end_byte.saturating_sub(1));
    for pattern in patterns {
        let fqn = xml_endpoint_fqn(rel_path, component_name, pattern);
        let signature = match resolved_class {
            Some(cls) => format!("<{tag_label}> {pattern} -> {cls}"),
            None => format!("<{tag_label}> {pattern} -> {component_name}"),
        };
        symbols.push(RawSymbol {
            fqn: fqn.clone(),
            short_name: pattern.clone(),
            kind: "xml_endpoint".to_string(),
            signature,
            start_byte: start_byte.min(end_byte),
            end_byte,
            start_line,
            end_line,
            effects: String::new(),
            mutates: String::new(),
            transforms: String::new(),
        });
        if let Some(cls) = resolved_class {
            edges.push(RawEdge {
                source_fqn: fqn,
                target_ref: cls.to_string(),
                edge_type: "XML_MAPS_TO".to_string(),
                flow_kind: "XML_MAPS_TO".to_string(),
                flow_meta: String::new(),
                confidence: 100,
            });
        }
    }
}

fn local_tag_name(raw: &str) -> &str {
    raw.rsplit(':').next().unwrap_or(raw)
}

fn line_at_byte(src: &[u8], byte_idx: usize) -> usize {
    let clamped = byte_idx.min(src.len());
    src[..clamped].iter().filter(|&&b| b == b'\n').count() + 1
}

fn flush_parent_before_child(stack: &mut [OpenElement], out: &mut String) {
    let depth = stack.len();
    if let Some(parent) = stack.last_mut() {
        let parent_depth = depth - 1;
        if !parent.opening_emitted {
            write_indent(out, parent_depth);
            write_open_tag(out, &parent.tag, &parent.attrs, false);
            out.push('\n');
            parent.opening_emitted = true;
        }
        if parent.has_text {
            write_indent(out, parent_depth + 1);
            out.push_str("...\n");
            parent.has_text = false;
        }
    }
}

fn extract_key_attrs(e: &BytesStart<'_>, has_parse_errors: &mut bool) -> Vec<(String, String)> {
    let mut kept = Vec::new();
    for attr_res in e.attributes() {
        match attr_res {
            Ok(attr) => {
                let key = attr.key.as_ref();
                if is_key_attribute(key) {
                    let val = match attr.normalized_value(XmlVersion::Implicit1_0) {
                        Ok(v) => v.into_owned(),
                        Err(_) => {
                            *has_parse_errors = true;
                            attr.value.as_ref().to_string()
                        }
                    };
                    kept.push((key.to_string(), val));
                }
            }
            Err(_) => {
                *has_parse_errors = true;
            }
        }
    }
    kept
}

fn is_key_attribute(key: &str) -> bool {
    let local = key.rsplit(':').next().unwrap_or(key);
    KEY_ATTRIBUTES
        .iter()
        .any(|&candidate| candidate.eq_ignore_ascii_case(local))
}

fn write_indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

fn write_open_tag(out: &mut String, tag: &str, attrs: &[(String, String)], self_closing: bool) {
    out.push('<');
    out.push_str(tag);
    for (k, v) in attrs {
        out.push(' ');
        out.push_str(k);
        out.push_str("=\"");
        write_escaped_attr(out, v);
        out.push('"');
    }
    if self_closing {
        out.push_str("/>");
    } else {
        out.push('>');
    }
}

fn write_escaped_attr(out: &mut String, val: &str) {
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_fqn_helpers_normalize_multi_webapp_paths() {
        assert_eq!(
            xml_endpoint_fqn(
                "accountant\\WEB-INF\\web.xml",
                "AuthorizationFilter",
                "/*"
            ),
            "accountant/WEB-INF/web.xml:AuthorizationFilter:/*"
        );
        assert_eq!(
            xml_endpoint_fqn("./zbooks/WEB-INF/web.xml", "AuthorizationFilter", "/*"),
            "zbooks/WEB-INF/web.xml:AuthorizationFilter:/*"
        );
        assert_eq!(
            xml_endpoint_fqn("web.xml", "ChargeServlet", "/charge"),
            "web.xml:ChargeServlet:/charge"
        );
        assert_eq!(
            xml_listener_fqn("appA/WEB-INF/web.xml", "com.acme.StartupListener"),
            "appA/WEB-INF/web.xml:listener:com.acme.StartupListener"
        );
    }
}
