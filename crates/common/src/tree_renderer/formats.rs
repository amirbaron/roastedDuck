//! The HTML, Graphviz, YAML and Mermaid tree renderers (DuckDB's
//! `HTMLTreeRenderer`, `GRAPHVIZTreeRenderer`, `YAMLTreeRenderer` and
//! `MermaidTreeRenderer`).

use crate::{ByteString, byte_format, byte_write};

use super::{RenderTree, RenderTreeNode, split_newlines};

/// Escapes text for a JSON string (DuckDB's `QueryProfiler::JSONSanitize`).
pub(super) fn json_sanitize(text: &[u8]) -> ByteString {
    let mut result = ByteString::new();
    for &c in text {
        match c {
            8 => result.push_bytes("\\b"),
            12 => result.push_bytes("\\f"),
            b'\n' => result.push_bytes("\\n"),
            b'\r' => result.push_bytes("\\r"),
            b'\t' => result.push_bytes("\\t"),
            b'"' => result.push_bytes("\\\""),
            b'\\' => result.push_bytes("\\\\"),
            c => result.push(c),
        }
    }
    result
}

/// `RenderTree` as a Graphviz digraph (DuckDB's `GRAPHVIZTreeRenderer::ToStreamInternal`).
pub(super) fn render_graphviz(tree: &RenderTree) -> ByteString {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for y in 0..tree.height {
        for x in 0..tree.width {
            let Some(node) = tree.node(x, y) else {
                continue;
            };
            let mut body = vec![node.name.clone()];
            for (key, value) in node.extra_text.iter() {
                body.push(byte_format!("{key}:\\n{}", json_sanitize(value)));
            }
            nodes.push(byte_format!(
                "    node_{x}_{y} [label=\"{}\"];",
                ByteString::join(&body, "\\n───\\n")
            ));
            for (child_x, child_y) in &node.child_positions {
                edges.push(byte_format!("    node_{x}_{y} -> node_{child_x}_{child_y};"));
            }
        }
    }
    byte_format!(
        "\ndigraph G {{\n    node [shape=box, style=rounded, fontname=\"Courier New\", fontsize=10];\n{}\n{}\n}}\n\t",
        ByteString::join(&nodes, b"\n"),
        ByteString::join(&edges, b"\n")
    )
}

/// A string as a double-quoted YAML scalar (DuckDB's `EscapedString`).
fn yaml_escaped(text: &[u8]) -> ByteString {
    let mut out = ByteString::new();
    out.push(b'"');
    for &c in text {
        match c {
            8 => out.push_bytes("\\b"),
            12 => out.push_bytes("\\f"),
            b'\n' => out.push_bytes("\\n"),
            b'\r' => out.push_bytes("\\r"),
            b'\t' => out.push_bytes("\\t"),
            b'"' => out.push_bytes("\\\""),
            b'\\' => out.push_bytes("\\\\"),
            c if (c as u32) < 0x20 => {
                out.push_bytes(format!("\\u{c:04x}"));
            }
            c => out.push(c),
        }
    }
    out.push(b'"');
    out
}

fn render_yaml_node(tree: &RenderTree, out: &mut ByteString, indent: usize, x: usize, y: usize) {
    let Some(node) = tree.node(x, y) else {
        return;
    };
    let _ = byte_write!(
        out,
        "{}- name: {}\n",
        " ".repeat(indent),
        yaml_escaped(&node.name)
    );
    let indent = indent + 2;
    for (key, value) in node.extra_text.iter() {
        let splits: Vec<&[u8]> = split_newlines(value);
        let _ = byte_write!(out, "{}{}:", " ".repeat(indent), yaml_escaped(key));
        if splits.len() > 1 {
            out.push(b'\n');
            for split in splits {
                let _ = byte_write!(out, "{}- {}\n", " ".repeat(indent + 2), yaml_escaped(split));
            }
        } else {
            let _ = byte_write!(out, " {}\n", yaml_escaped(value));
        }
    }
    if !node.child_positions.is_empty() {
        let _ = byte_write!(out, "{}children: \n", " ".repeat(indent));
        for &(child_x, child_y) in &node.child_positions {
            render_yaml_node(tree, out, indent + 2, child_x, child_y);
        }
    }
}

/// `RenderTree` as YAML (DuckDB's `YAMLTreeRenderer::ToStreamInternal`).
pub(super) fn render_yaml(tree: &RenderTree) -> ByteString {
    let mut out = ByteString::new();
    render_yaml_node(tree, &mut out, 0, 0, 0);
    out
}

/// Escapes text for a Mermaid label (DuckDB's `SanitizeMermaidLabel`).
fn sanitize_mermaid_label(text: &[u8]) -> ByteString {
    let mut result = ByteString::new();
    let mut chars = text.iter().copied().peekable();
    while let Some(c) = chars.next() {
        match c {
            b'`' => result.push_bytes("\\`"),
            b'"' => result.push_bytes("\\\""),
            b'\\' if chars.peek() == Some(&b'n') => {
                chars.next();
                result.push_bytes("\n\t");
            }
            c => result.push(c),
        }
    }
    result
}

// StringUtil::RTrim tests plain C++ char > 0 before keeping a trailing byte.
// Follow the target C ABI, including removal of trailing non-ASCII bytes on macOS.
fn trim_mermaid_name(mut text: &[u8]) -> &[u8] {
    while text.first().is_some_and(u8::is_ascii_whitespace) {
        text = &text[1..];
    }
    while text
        .last()
        .is_some_and(|byte| (*byte as std::ffi::c_char as i32) <= 0 || byte.is_ascii_whitespace())
    {
        text = &text[..text.len() - 1];
    }
    text
}

/// `RenderTree` as a Mermaid flowchart (DuckDB's `MermaidTreeRenderer::ToStreamInternal`).
pub(super) fn render_mermaid(tree: &RenderTree) -> ByteString {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for y in 0..tree.height {
        for x in 0..tree.width {
            let Some(node) = tree.node(x, y) else {
                continue;
            };
            let mut extra_info = ByteString::new();
            for (key, value) in node.extra_text.iter() {
                let _ = byte_write!(
                    extra_info,
                    "\n\t{key}: {}",
                    sanitize_mermaid_label(&json_sanitize(value))
                );
            }
            nodes.push(byte_format!(
                "    node_{x}_{y}[\"`**{}**{extra_info}`\"]",
                sanitize_mermaid_label(trim_mermaid_name(&node.name))
            ));
            for (child_x, child_y) in &node.child_positions {
                edges.push(byte_format!("    node_{x}_{y} --> node_{child_x}_{child_y}"));
            }
        }
    }
    let mut out = ByteString::from("flowchart TD\n");
    for node in nodes {
        out.push_bytes(&node);
        out.push_bytes("\n\n");
    }
    for edge in edges {
        out.push_bytes(&edge);
        out.push(b'\n');
    }
    out
}

/// DuckDB 2.0.1's single-page plan viewer (`html_template.html`); the plan's JSON replaces
/// `__PLAN_JSON__`.
const HTML_TEMPLATE: &str = include_str!("../../data/html_template.html");

/// The query-wide figures of a profile shown by the HTML viewer (`HTMLTreeRenderer`'s
/// `RenderProfiler`).
#[derive(Clone, Debug, Default)]
pub struct HtmlQueryMetrics {
    pub real_time: f64,
    pub cpu_time: f64,
    pub bytes_read: u64,
    pub bytes_written: u64,
    /// The query's SQL, formatted and highlighted as HTML.
    pub sql_html: String,
    /// The phase timings, by metric name.
    pub timings: Vec<(String, f64)>,
}

/// `ClassifyKind`: the color group of an operator in the viewer.
fn classify_kind(name: &[u8], is_leaf: bool, node: &RenderTreeNode) -> &'static str {
    let has = |needle: &[u8]| name.windows(needle.len()).any(|window| window == needle);
    if has(b"CTE") {
        "cte"
    } else if has(b"SCAN") || has(b"GET") {
        "scan"
    } else if has(b"JOIN") || name == b"CROSS_PRODUCT" {
        "join"
    } else if has(b"WINDOW") {
        "window"
    } else if has(b"AGGREGATE") || has(b"GROUP_BY") || has(b"DISTINCT") {
        "aggregate"
    } else if has(b"ORDER_BY") || has(b"TOP_N") {
        "order"
    } else if has(b"PROJECTION") {
        "projection"
    } else if has(b"UNION") {
        "union"
    } else if has(b"FILTER") {
        "filter"
    } else if is_leaf
        && node
            .extra_text
            .iter()
            .any(|(key, _)| key.as_bytes() == b"Table" || key.as_bytes() == b"Function")
    {
        "scan"
    } else {
        "generic"
    }
}

/// A JSON string as yyjson writes it (no escaping of `/` or non-ASCII).
fn json_str(out: &mut String, text: &[u8]) {
    out.push('"');
    for ch in String::from_utf8_lossy(text).chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = std::fmt::Write::write_fmt(out, format_args!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `strtoll` of the leading digits.
fn leading_integer(text: &[u8]) -> i64 {
    let text = String::from_utf8_lossy(text);
    let trimmed = text.trim_start();
    let end = trimmed
        .char_indices()
        .take_while(|(i, c)| c.is_ascii_digit() || (*i == 0 && (*c == '-' || *c == '+')))
        .map(|(i, c)| i + c.len_utf8())
        .last()
        .unwrap_or(0);
    trimmed[..end].parse().unwrap_or(0)
}

/// `strtod` of the leading number.
fn leading_double(text: &[u8]) -> f64 {
    let text = String::from_utf8_lossy(text);
    let trimmed = text.trim_start();
    let mut end = 0;
    for (i, c) in trimmed.char_indices() {
        if c.is_ascii_digit() || c == '.' || c == 'e' || c == 'E' || ((c == '-' || c == '+') && i == 0) {
            end = i + 1;
        } else {
            break;
        }
    }
    let mut candidate = &trimmed[..end];
    while !candidate.is_empty() {
        if let Ok(value) = candidate.parse() {
            return value;
        }
        candidate = &candidate[..candidate.len() - 1];
    }
    0.0
}

/// `BuildNodeJSON`: a node and its children as the viewer's JSON.
fn html_node_json(tree: &RenderTree, x: usize, y: usize, out: &mut String, total_time: &mut f64, has_timing: &mut bool) {
    let Some(node) = tree.node(x, y) else {
        out.push_str("null");
        return;
    };
    out.push_str("{\"name\":");
    json_str(out, &node.name);
    out.push_str(",\"kind\":");
    json_str(
        out,
        classify_kind(&node.name, node.child_positions.is_empty(), node).as_bytes(),
    );
    let mut details = Vec::new();
    for (key, value) in node.extra_text.iter() {
        let key_bytes = key.as_bytes();
        if key_bytes == RenderTreeNode::CARDINALITY.as_bytes() {
            if !value.is_empty() {
                let _ = std::fmt::Write::write_fmt(out, format_args!(",\"cardinality\":{}", leading_integer(value)));
            }
            continue;
        }
        if key_bytes == RenderTreeNode::ESTIMATED_CARDINALITY.as_bytes() {
            if !value.is_empty() {
                let _ = std::fmt::Write::write_fmt(
                    out,
                    format_args!(",\"estimated_cardinality\":{}", leading_integer(value)),
                );
            }
            continue;
        }
        if key_bytes == RenderTreeNode::TIMING.as_bytes() {
            let seconds = leading_double(value);
            out.push_str(",\"timing\":");
            crate::json_number::write_f64(out, seconds);
            *total_time += seconds;
            *has_timing = true;
            continue;
        }
        if value.is_empty() {
            continue;
        }
        details.push((key, value));
    }
    out.push_str(",\"details\":[");
    for (index, (key, value)) in details.into_iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        // `PrettifyKey`: leftover internal keys read as titles.
        let key_bytes = key.as_bytes();
        let pretty: ByteString = if key_bytes.starts_with(b"__") {
            let cleaned = String::from_utf8_lossy(key_bytes).replace("__", "").replace('_', " ");
            super::title(cleaned.as_bytes())
        } else {
            key.clone()
        };
        out.push_str("{\"key\":");
        json_str(out, &pretty);
        out.push_str(",\"values\":[");
        for (line_index, line) in value.as_bytes().split(|&byte| byte == b'\n').enumerate() {
            if line_index > 0 {
                out.push(',');
            }
            json_str(out, line);
        }
        out.push_str("]}");
    }
    out.push_str("],\"children\":[");
    for (index, &(child_x, child_y)) in node.child_positions.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        html_node_json(tree, child_x, child_y, out, total_time, has_timing);
    }
    out.push_str("]}");
}

/// `HTMLTreeRenderer::ToStreamInternal`: the plan (and a profile's query figures) as JSON
/// in the viewer page.
pub fn render_html_with(tree: &RenderTree, query: Option<&HtmlQueryMetrics>) -> ByteString {
    let mut root = String::new();
    let mut total_time = 0.0;
    let mut has_timing = false;
    html_node_json(tree, 0, 0, &mut root, &mut total_time, &mut has_timing);
    let mut json = String::from("{\"analyze\":");
    json.push_str(if has_timing { "true" } else { "false" });
    json.push_str(",\"total_time\":");
    crate::json_number::write_f64(&mut json, total_time);
    if let Some(query) = query {
        json.push_str(",\"query\":{\"real_time\":");
        crate::json_number::write_f64(&mut json, query.real_time);
        json.push_str(",\"cpu_time\":");
        crate::json_number::write_f64(&mut json, query.cpu_time);
        let _ = std::fmt::Write::write_fmt(
            &mut json,
            format_args!(
                ",\"bytes_read\":{},\"bytes_written\":{},\"sql\":",
                query.bytes_read, query.bytes_written
            ),
        );
        json_str(&mut json, query.sql_html.as_bytes());
        json.push_str(",\"timings\":[");
        for (index, (key, seconds)) in query.timings.iter().enumerate() {
            if index > 0 {
                json.push(',');
            }
            json.push_str("{\"key\":");
            json_str(&mut json, key.as_bytes());
            json.push_str(",\"seconds\":");
            crate::json_number::write_f64(&mut json, *seconds);
            json.push('}');
        }
        json.push_str("]}");
    }
    json.push_str(",\"root\":");
    json.push_str(&root);
    json.push('}');
    // The JSON must not break out of the <script> element it is embedded in.
    let json = json.replace('<', "\\u003c").replace('>', "\\u003e");
    HTML_TEMPLATE.replace("__PLAN_JSON__", &json).into()
}

