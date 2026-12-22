//! DuckDB 2.0.1's text tree renderer (`text_tree_renderer.cpp`): every operator is a
//! rounded box with its name in the top border, `Key: value` details and its row count;
//! the first child stacks below its parent and further children hang off a bus to the
//! right. Connectors thicken with the share of the plan's rows an edge carries (actual
//! counts only, so plain `EXPLAIN` plans stay light), and under `EXPLAIN ANALYZE` cheap
//! operators can be condensed (`expand_all = false`).

use std::sync::Arc;

use crate::ByteString;

use super::{RenderTree, RenderTreeNode, unicode};

/// The kind of a piece of rendered text, which a terminal may color (DuckDB's
/// `TreeRenderType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeRenderType {
    Layout,
    /// The title of a box that is not an operator, such as the summary of a profile.
    Header,
    NodeName,
    NodeNameScan,
    NodeNameJoin,
    NodeNameAggregate,
    NodeNameOrder,
    Key,
    Value,
    Rows,
    TimingLow,
    TimingModerate,
    TimingHigh,
    TimingCritical,
}

/// The options of the text renderer (DuckDB's `TextTreeRendererConfig`, set through
/// `profiling_renderer_settings`).
#[derive(Clone, Debug)]
pub struct TextTreeRendererConfig {
    pub maximum_render_width: usize,
    pub max_extra_lines: usize,
    /// `None` renders counts without separators.
    pub thousand_separator: Option<u8>,
    pub decimal_separator: u8,
    /// Render every operator as a full box (no folding of cheap operators).
    pub expand_all: bool,
    /// Operator names as they are (`HASH_JOIN`) rather than title-cased (`Hash Join`).
    pub upper_case_operators: bool,
    /// Shows plans in the client's own formats, if it has any.
    pub presenter: Option<Arc<dyn PlanPresenter>>,
}

/// The formats a client adds to those of the engine (DuckDB's `ProfilerExtension`s). The
/// shell colors plans and opens them in a browser this way.
pub trait PlanPresenter: std::fmt::Debug + Send + Sync {
    /// The value `EXPLAIN` returns for a plan or profile (`shell_explain_printer`).
    fn console_text(&self, plan: &RenderedText) -> ByteString;

    /// Writes the profile of a query that finished to the client's error stream
    /// (`query_tree` with `enable_profiling`).
    fn print_profile(&self, profile: &RenderedText);

    /// The query as the page of its profile shows it.
    fn format_sql(&self, sql: &str) -> String;

    /// Opens the page of a plan or profile (`web`). The client reports a failure itself, as
    /// the statement did not fail.
    fn open_page(&self, page: &[u8]);
}

impl Default for TextTreeRendererConfig {
    fn default() -> Self {
        Self {
            maximum_render_width: 240,
            max_extra_lines: 30,
            thousand_separator: Some(b','),
            decimal_separator: b'.',
            expand_all: true,
            upper_case_operators: false,
            presenter: None,
        }
    }
}

/// The rendered text, with the kind of each piece (DuckDB's `BaseTreeRenderer` output).
#[derive(Clone, Debug, Default)]
pub struct RenderedText {
    pub spans: Vec<(ByteString, TreeRenderType)>,
    /// Whether the rendering condensed operators (a full render would show more).
    pub hidden_content: bool,
    /// The width of the widest line.
    pub max_render_width: usize,
}

impl RenderedText {
    /// The text without its kinds.
    pub fn to_bytes(&self) -> ByteString {
        let mut out = ByteString::new();
        for (text, _) in &self.spans {
            out.push_bytes(text);
        }
        out
    }

    /// Adds `other` below this text.
    pub fn append(&mut self, other: Self) {
        self.spans.extend(other.spans);
        self.hidden_content |= other.hidden_content;
        self.max_render_width = self.max_render_width.max(other.max_render_width);
    }
}

// ------------------------------------------------------------------------------------
// Render-width helpers (UTF-8 aware)
// ------------------------------------------------------------------------------------

/// `Utf8Proc::RenderWidth`: the width of the first codepoint of every grapheme cluster.
pub fn render_length(text: &[u8]) -> usize {
    let mut width = 0;
    let mut offset = 0;
    while offset < text.len() {
        match unicode::cluster(text, offset) {
            Ok((next, cluster_width)) if next > offset => {
                width += cluster_width;
                offset = next;
            }
            _ => {
                width += 1;
                offset += 1;
            }
        }
    }
    width
}

/// Whether the byte starts a codepoint (is not a UTF-8 continuation byte).
const fn is_character(byte: u8) -> bool {
    byte & 0xC0 != 0x80
}

/// The end of the codepoint starting at `start`.
fn character_end(text: &[u8], start: usize) -> usize {
    let mut next = start + 1;
    while next < text.len() && !is_character(text[next]) {
        next += 1;
    }
    next
}

fn repeat(text: &str, count: usize) -> ByteString {
    ByteString::from(text.repeat(count))
}

fn spaces(count: usize) -> ByteString {
    ByteString::from(vec![b' '; count])
}

fn concat(parts: &[&[u8]]) -> ByteString {
    let mut out = ByteString::new();
    for part in parts {
        out.push_bytes(part);
    }
    out
}

// ------------------------------------------------------------------------------------
// Styled text primitives
// ------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Span {
    text: ByteString,
    kind: TreeRenderType,
    width: usize,
}

impl Span {
    fn new(text: impl Into<ByteString>, kind: TreeRenderType) -> Self {
        let text = text.into();
        let width = render_length(&text);
        Self { text, kind, width }
    }

    fn set_text(&mut self, text: ByteString) {
        self.width = render_length(&text);
        self.text = text;
    }
}

type Line = Vec<Span>;

/// A rectangle of rendered lines; `spine` is the column at which a parent connects down
/// into it.
#[derive(Clone, Debug, Default)]
struct Block {
    lines: Vec<Line>,
    width: usize,
    spine: usize,
    /// The rows the block's root passes to its parent (drives the connector's weight).
    output_rows: Option<u64>,
}

fn line_width(line: &Line) -> usize {
    line.iter().map(|span| span.width).sum()
}

fn offset_line(line: &mut Line, offset: usize) {
    if offset > 0 {
        line.insert(0, Span::new(spaces(offset), TreeRenderType::Layout));
    }
}

fn pad_line(line: &mut Line, width: usize) {
    let current = line_width(line);
    if current < width {
        line.push(Span::new(spaces(width - current), TreeRenderType::Layout));
    }
}

fn leading_spaces(line: &Line) -> usize {
    let mut count = 0;
    for span in line {
        for &byte in span.text.as_bytes() {
            if byte != b' ' {
                return count;
            }
            count += 1;
        }
    }
    count
}

/// Appends `source` to `target` so that the first non-space character of `source` lands
/// at render column `content_column`.
fn append_at(target: &mut Line, source: &Line, content_column: usize) {
    pad_line(target, content_column);
    let to_skip = leading_spaces(source);
    let mut skipped = 0;
    for span in source {
        if skipped >= to_skip {
            target.push(span.clone());
            continue;
        }
        let bytes = span.text.as_bytes();
        let mut i = 0;
        while i < bytes.len() && bytes[i] == b' ' && skipped < to_skip {
            i += 1;
            skipped += 1;
        }
        if i < bytes.len() {
            let mut trimmed = span.clone();
            trimmed.set_text(ByteString::from(&bytes[i..]));
            target.push(trimmed);
        }
    }
}

/// Whether the (single-width) codepoint at render column `column` is `expected`.
fn render_char_equals(line: &Line, column: usize, expected: &str) -> bool {
    let mut column_offset = 0;
    for span in line {
        if column >= column_offset + span.width {
            column_offset += span.width;
            continue;
        }
        let bytes = span.text.as_bytes();
        let mut char_index = 0;
        for (i, &byte) in bytes.iter().enumerate() {
            if is_character(byte) {
                if char_index == column - column_offset {
                    let end = character_end(bytes, i);
                    return &bytes[i..end] == expected.as_bytes();
                }
                char_index += 1;
            }
        }
        return false;
    }
    false
}

/// Replaces the (single-width) codepoint at render column `column` with `replacement`.
fn set_layout_char(line: &mut Line, column: usize, replacement: &str) {
    let mut column_offset = 0;
    for span in line.iter_mut() {
        if column >= column_offset + span.width {
            column_offset += span.width;
            continue;
        }
        let bytes = span.text.as_bytes();
        let mut char_index = 0;
        let mut byte_start = 0;
        let mut byte_end = bytes.len();
        for (i, &byte) in bytes.iter().enumerate() {
            if is_character(byte) {
                if char_index == column - column_offset {
                    byte_start = i;
                } else if char_index == column - column_offset + 1 {
                    byte_end = i;
                    break;
                }
                char_index += 1;
            }
        }
        let text = concat(&[&bytes[..byte_start], replacement.as_bytes(), &bytes[byte_end..]]);
        span.set_text(text);
        return;
    }
}

/// The variant of a light routing glyph with a heavy downward stroke.
fn thick_down_variant(glyph: &'static str) -> &'static str {
    match glyph {
        "┬" => "┰",
        "╮" => "┒",
        "╭" => "┎",
        "├" => "┟",
        "┤" => "┧",
        "┼" => "╁",
        other => other,
    }
}

/// The cap where a tier-`tier` connector meets a free box border: `top` on the parent
/// side, `right` for the second column of a wide pipe.
const fn tier_cap(tier: usize, top: bool, right: bool) -> &'static str {
    match tier {
        0 => {
            if top {
                "┬"
            } else {
                "┴"
            }
        }
        1 => {
            if top {
                "┰"
            } else {
                "┸"
            }
        }
        _ => match (top, right) {
            (true, true) => "┎",
            (true, false) => "┒",
            (false, true) => "┖",
            (false, false) => "┚",
        },
    }
}

// ------------------------------------------------------------------------------------
// Plan tree
// ------------------------------------------------------------------------------------

#[derive(Debug, Default)]
struct TreeNode {
    name: ByteString,
    details: Vec<(ByteString, Vec<ByteString>)>,
    rows: Option<u64>,
    estimated_rows: Option<u64>,
    timing: f64,
    children: Vec<TreeNode>,
    subtree_time: f64,
    subtree_count: usize,
}

fn compute_subtree_stats(node: &mut TreeNode) {
    node.subtree_time = node.timing.max(0.0);
    node.subtree_count = 1;
    for child in &mut node.children {
        compute_subtree_stats(child);
        node.subtree_time += child.subtree_time;
        node.subtree_count += child.subtree_count;
    }
}

/// The rows that scale a connector: only actual counts (`EXPLAIN ANALYZE`).
const fn node_rows(node: &TreeNode) -> Option<u64> {
    node.rows
}

fn max_node_rows(node: &TreeNode) -> u64 {
    node.children
        .iter()
        .map(max_node_rows)
        .fold(node_rows(node).unwrap_or(0), u64::max)
}

/// `StringUtil::Title`: the first letter of every word upper case, the rest lower case.
fn title(text: &[u8]) -> ByteString {
    let mut result = ByteString::new();
    let mut start_of_word = true;
    for &byte in text {
        if byte.is_ascii_alphabetic() {
            result.push(if start_of_word {
                byte.to_ascii_uppercase()
            } else {
                byte.to_ascii_lowercase()
            });
            start_of_word = false;
        } else {
            result.push(byte);
            start_of_word = true;
        }
    }
    result
}

fn replace(text: &[u8], from: &[u8], to: &[u8]) -> ByteString {
    let mut result = ByteString::new();
    let mut i = 0;
    while i < text.len() {
        if !from.is_empty() && text[i..].starts_with(from) {
            result.push_bytes(to);
            i += from.len();
        } else {
            result.push(text[i]);
            i += 1;
        }
    }
    result
}

fn contains(text: &[u8], needle: &[u8]) -> bool {
    text.windows(needle.len()).any(|window| window == needle)
}

/// The operator name of a box title: `HASH_JOIN` becomes `Hash Join` unless names are
/// kept upper case.
fn display_name(name: &[u8], upper_case: bool) -> ByteString {
    if upper_case {
        return name.into();
    }
    let result = title(&replace(name, b"_", b" "));
    let result = replace(&result, b"Cte", b"CTE");
    replace(&result, b"Ie Join", b"IE Join")
}

fn operator_type(node: &TreeNode) -> TreeRenderType {
    let name = node.name.as_bytes();
    if contains(name, b"SCAN") || contains(name, b"GET") {
        return TreeRenderType::NodeNameScan;
    }
    if contains(name, b"JOIN") || name == b"CROSS_PRODUCT" {
        return TreeRenderType::NodeNameJoin;
    }
    if contains(name, b"AGGREGATE")
        || contains(name, b"GROUP_BY")
        || contains(name, b"DISTINCT")
        || contains(name, b"WINDOW")
    {
        return TreeRenderType::NodeNameAggregate;
    }
    if contains(name, b"ORDER_BY") || contains(name, b"TOP_N") {
        return TreeRenderType::NodeNameOrder;
    }
    if node.children.is_empty()
        && node
            .details
            .iter()
            .any(|(key, _)| key.as_bytes() == b"Table" || key.as_bytes() == b"Function")
    {
        return TreeRenderType::NodeNameScan;
    }
    TreeRenderType::NodeName
}

/// Removes redundant outer parentheses wrapping an expression (`(a >= 1)` -> `a >= 1`).
fn strip_outer_parens(text: &[u8]) -> &[u8] {
    let mut text = text;
    while text.len() >= 2 && text[0] == b'(' && text[text.len() - 1] == b')' {
        let mut depth = 0_usize;
        let mut in_quote = false;
        let mut wraps = true;
        for (i, &c) in text.iter().enumerate() {
            if c == b'\'' {
                in_quote = !in_quote;
                continue;
            }
            if in_quote {
                continue;
            }
            if c == b'(' {
                depth += 1;
            } else if c == b')' {
                if depth == 0 {
                    wraps = false;
                    break;
                }
                depth -= 1;
                if depth == 0 && i + 1 != text.len() {
                    wraps = false;
                    break;
                }
            }
        }
        if !wraps || depth != 0 || in_quote {
            break;
        }
        text = &text[1..text.len() - 1];
    }
    text
}

/// `strtoull` of the leading digits (0 when there are none).
fn parse_unsigned(text: &[u8]) -> Option<u64> {
    let trimmed: Vec<u8> = text
        .iter()
        .copied()
        .skip_while(u8::is_ascii_whitespace)
        .take_while(u8::is_ascii_digit)
        .collect();
    if trimmed.is_empty() {
        return Some(0);
    }
    // An out-of-range value saturates to the invalid sentinel, which means unknown.
    std::str::from_utf8(&trimmed)
        .ok()
        .and_then(|digits| digits.parse::<u64>().ok())
        .filter(|value| *value != u64::MAX)
}

/// `strtod` of the leading number.
fn parse_double(text: &[u8]) -> f64 {
    let text = String::from_utf8_lossy(text);
    let text = text.trim_start();
    let end = text
        .char_indices()
        .take_while(|(i, c)| c.is_ascii_digit() || *c == '.' || (*i == 0 && (*c == '-' || *c == '+')) || *c == 'e')
        .map(|(i, c)| i + c.len_utf8())
        .last()
        .unwrap_or(0);
    let mut candidate = &text[..end];
    while !candidate.is_empty() {
        if let Ok(value) = candidate.parse::<f64>() {
            return value;
        }
        candidate = &candidate[..candidate.len() - 1];
    }
    0.0
}

/// `BuildExplainTree`: maps the render tree's metadata onto names, details, rows and
/// timings.
fn build_tree(tree: &RenderTree, x: usize, y: usize) -> Option<TreeNode> {
    let render_node = tree.node(x, y)?;
    let mut node = TreeNode {
        name: render_node.name.clone(),
        timing: -1.0,
        subtree_count: 1,
        ..TreeNode::default()
    };
    for (key, value) in render_node.extra_text.iter() {
        if value.is_empty() {
            continue;
        }
        let key = key.as_bytes();
        if key == RenderTreeNode::CARDINALITY.as_bytes() {
            node.rows = parse_unsigned(value.as_bytes());
            continue;
        }
        if key == RenderTreeNode::ESTIMATED_CARDINALITY.as_bytes() {
            node.estimated_rows = parse_unsigned(value.as_bytes());
            continue;
        }
        if key == RenderTreeNode::TIMING.as_bytes() {
            node.timing = parse_double(value.as_bytes());
            continue;
        }
        let values: Vec<ByteString> = value
            .as_bytes()
            .split(|&byte| byte == b'\n')
            .map(|line| ByteString::from(strip_outer_parens(line)))
            .collect();
        // Internal keys are cleaned up for display: `__projections__` -> `Projections`.
        let display_key = if key.starts_with(b"__") {
            title(&replace(&replace(key, b"__", b""), b"_", b" "))
        } else {
            key.into()
        };
        node.details.push((display_key, values));
    }
    for &(child_x, child_y) in &render_node.child_positions {
        if let Some(child) = build_tree(tree, child_x, child_y) {
            node.children.push(child);
        }
    }
    Some(node)
}

fn sum_operator_timings(node: &TreeNode) -> f64 {
    node.timing.max(0.0) + node.children.iter().map(sum_operator_timings).sum::<f64>()
}

// ------------------------------------------------------------------------------------
// Formatting helpers
// ------------------------------------------------------------------------------------

fn format_count(count: u64, thousand_separator: Option<u8>) -> ByteString {
    let digits = count.to_string();
    let Some(separator) = thousand_separator else {
        return digits.into();
    };
    let mut formatted = ByteString::new();
    let mut until_separator = if digits.len().is_multiple_of(3) { 3 } else { digits.len() % 3 };
    for &digit in digits.as_bytes() {
        if until_separator == 0 {
            formatted.push(separator);
            until_separator = 3;
        }
        formatted.push(digit);
        until_separator -= 1;
    }
    formatted
}

fn format_rows(rows: u64, separator: Option<u8>, estimate: bool) -> ByteString {
    let mut text = ByteString::new();
    if estimate {
        text.push(b'~');
    }
    text.push_bytes(format_count(rows, separator));
    text.push_bytes(if rows == 1 { " row" } else { " rows" });
    text
}

fn format_timing(seconds: f64) -> ByteString {
    if seconds >= 1.0 {
        format!("{seconds:.2}s").into()
    } else if seconds >= 0.001 {
        format!("{:.1}ms", seconds * 1000.0).into()
    } else {
        format!("{:.0}µs", seconds * 1_000_000.0).into()
    }
}

/// The timing, heat-colored by its share of the query's total time.
fn timing_span(seconds: f64, total_time: f64) -> Span {
    let fraction = if total_time > 0.0 { seconds / total_time } else { 0.0 };
    let kind = if fraction >= 0.25 {
        TreeRenderType::TimingCritical
    } else if fraction >= 0.10 {
        TreeRenderType::TimingHigh
    } else if fraction >= 0.01 {
        TreeRenderType::TimingModerate
    } else {
        TreeRenderType::TimingLow
    };
    Span::new(format_timing(seconds), kind)
}

fn truncate_text(text: &[u8], max_width: usize) -> ByteString {
    if render_length(text) <= max_width {
        return text.into();
    }
    if max_width <= 1 {
        return "…".into();
    }
    let mut result = ByteString::new();
    let mut width = 0;
    let mut i = 0;
    while i < text.len() {
        let next = character_end(text, i);
        let char_width = render_length(&text[i..next]);
        if width + char_width > max_width - 1 {
            break;
        }
        result.push_bytes(&text[i..next]);
        width += char_width;
        i = next;
    }
    result.push_bytes("…");
    result
}

/// Truncates keeping the tail visible (a qualified name's table).
fn truncate_head(text: &[u8], max_width: usize) -> ByteString {
    if render_length(text) <= max_width {
        return text.into();
    }
    if max_width <= 1 {
        return "…".into();
    }
    let budget = max_width - 1;
    let mut char_starts: Vec<usize> = (0..text.len()).filter(|&i| is_character(text[i])).collect();
    char_starts.push(text.len());
    let n = char_starts.len() - 1;
    let mut width = 0;
    let mut start = n;
    for c in (0..n).rev() {
        let char_width = render_length(&text[char_starts[c]..char_starts[c + 1]]);
        if width + char_width > budget {
            break;
        }
        width += char_width;
        start = c;
    }
    concat(&["…".as_bytes(), &text[char_starts[start]..]])
}

fn cut_to_width(text: &[u8], width: usize) -> ByteString {
    if render_length(text) <= width {
        return text.into();
    }
    let mut result = ByteString::new();
    let mut rendered = 0;
    let mut i = 0;
    while i < text.len() {
        let next = character_end(text, i);
        let char_width = render_length(&text[i..next]);
        if rendered + char_width > width {
            break;
        }
        result.push_bytes(&text[i..next]);
        rendered += char_width;
        i = next;
    }
    result
}

/// Word-wraps one string to lines of `budget` columns, breaking at spaces.
fn word_wrap(text: &[u8], budget: usize) -> Vec<ByteString> {
    let budget = budget.max(2);
    let mut lines = Vec::new();
    let mut line = ByteString::new();
    let mut current_width = 0;
    let mut i = 0;
    while i < text.len() {
        let mut j = i;
        while j < text.len() && text[j] != b' ' {
            j += 1;
        }
        let mut word: ByteString = text[i..j].into();
        i = if j < text.len() { j + 1 } else { j };
        if word.is_empty() {
            continue;
        }
        if render_length(&word) > budget {
            word = truncate_text(&word, budget);
        }
        let word_width = render_length(&word);
        let needed = word_width + usize::from(!line.is_empty());
        if current_width + needed <= budget {
            if !line.is_empty() {
                line.push(b' ');
                current_width += 1;
            }
            line.push_bytes(&word);
            current_width += word_width;
        } else {
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            line = word;
            current_width = word_width;
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// Wraps a list of values to at most `max_lines` lines of `budget` columns.
fn wrap_values(values: &[ByteString], budget: usize, max_lines: usize) -> Vec<ByteString> {
    let budget = budget.max(2);
    let mut lines: Vec<ByteString> = Vec::new();
    let mut current = ByteString::new();
    let mut current_width = 0;
    for (k, value) in values.iter().enumerate() {
        let piece = if k + 1 < values.len() {
            concat(&[value, b","])
        } else {
            value.clone()
        };
        let piece_width = render_length(&piece);
        let separator = usize::from(!current.is_empty());
        if current_width + separator + piece_width <= budget {
            if current.is_empty() {
                current = piece;
            } else {
                current.push(b' ');
                current.push_bytes(&piece);
            }
            current_width += separator + piece_width;
            continue;
        }
        if !current.is_empty() {
            lines.push(std::mem::take(&mut current));
        }
        if piece_width <= budget {
            current = piece;
            current_width = piece_width;
        } else {
            let mut sub = word_wrap(&piece, budget);
            let last = sub.pop().unwrap_or_default();
            lines.extend(sub);
            current_width = render_length(&last);
            current = last;
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        if let Some(last) = lines.last_mut() {
            if render_length(last) + 2 > budget {
                *last = cut_to_width(last, budget.saturating_sub(2));
            }
            last.push_bytes(if last.is_empty() { "…" } else { " …" });
        }
    }
    lines
}

// ------------------------------------------------------------------------------------
// Box layout
// ------------------------------------------------------------------------------------

/// How the plan is laid out horizontally (`ExplainAlignment`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Alignment {
    Left,
    #[allow(dead_code, reason = "DuckDB only lays plans out left-aligned")]
    Center,
}

const HORIZONTAL_GAP: usize = 2;
const MAX_BOX_CONTENT_WIDTH: usize = 48;
const MAX_COMPACT_DETAIL: usize = 40;
const NARROW_MIN_WIDTH: usize = 30;
const MAX_DETAIL_LINES: usize = 5;
const MINIMUM_RENDER_WIDTH: usize = 30;
const METRICS_GAP: usize = 3;
const MAX_TREE_WIDTH: usize = 400;
const FLATTEN_TIME_FRACTION: f64 = 0.01;
const MIN_FLATTEN_NODES: usize = 2;
const MIN_GROUP_NODES: usize = 2;
const SIGNIFICANT_TIME_FRACTION: f64 = 0.05;
const TIER1_FRACTION: f64 = 0.33;
const TIER2_FRACTION: f64 = 0.66;
/// Operators are only merged in plans with at least this many operators.
const MERGE_MIN_NODES: usize = 30;

/// `ExplainBoxRenderer`.
#[allow(clippy::struct_excessive_bools, reason = "mirrors ExplainBoxRenderer's flags")]
struct BoxRenderer {
    thousand_separator: Option<u8>,
    total_time: f64,
    alignment: Alignment,
    layout_width: usize,
    flatten: bool,
    merge: bool,
    upper_case: bool,
    expand_all: bool,
    flatten_threshold: f64,
    significant_threshold: f64,
    tree_content_width: usize,
    hid_content: bool,
    max_edge_rows: u64,
}

/// The left and right halves of a box's metrics line (rows, timing).
#[derive(Default)]
struct BoxMetrics {
    left: Line,
    right: Line,
}

fn longest_value(values: &[ByteString]) -> usize {
    values.iter().map(|value| render_length(value)).max().unwrap_or(0)
}

fn detail_is_narrow(key: &[u8], values: &[ByteString]) -> bool {
    if key == b"Text" || key == b"Table" {
        return false;
    }
    render_length(key) + 2 + longest_value(values) > MAX_COMPACT_DETAIL
}

fn detail_width(key: &[u8], values: &[ByteString], max_content: usize) -> usize {
    let longest = longest_value(values) + usize::from(values.len() > 1);
    if !detail_is_narrow(key, values) {
        let key_width = if key == b"Text" { 0 } else { render_length(key) + 2 };
        return key_width + longest;
    }
    render_length(key)
        .max(longest.min(max_content))
        .max(NARROW_MIN_WIDTH)
}

fn is_essential_detail(key: &[u8]) -> bool {
    key == b"Table"
}

const fn tier_width(tier: usize) -> usize {
    if tier >= 2 { 2 } else { 1 }
}

/// Stamps a connector cap (both columns of a wide pipe) onto a border line.
fn draw_cap(border: &mut Line, column: usize, tier: usize, top: bool) {
    if render_char_equals(border, column, "─") {
        set_layout_char(border, column, tier_cap(tier, top, false));
    }
    if tier_width(tier) == 2 && render_char_equals(border, column + 1, "─") {
        set_layout_char(border, column + 1, tier_cap(tier, top, true));
    }
}

impl BoxRenderer {
    #[allow(clippy::fn_params_excessive_bools, reason = "mirrors ExplainBoxRenderer's constructor")]
    fn new(
        max_width: usize,
        thousand_separator: Option<u8>,
        total_time: f64,
        flatten: bool,
        merge: bool,
        upper_case: bool,
        expand_all: bool,
    ) -> Self {
        Self {
            thousand_separator,
            total_time,
            alignment: Alignment::Left,
            layout_width: max_width.max(MINIMUM_RENDER_WIDTH).max(MAX_TREE_WIDTH),
            flatten,
            merge,
            upper_case,
            expand_all,
            flatten_threshold: total_time * FLATTEN_TIME_FRACTION,
            significant_threshold: total_time * SIGNIFICANT_TIME_FRACTION,
            tree_content_width: 0,
            hid_content: false,
            max_edge_rows: 0,
        }
    }

    const fn max_detail_lines(&self) -> usize {
        if self.expand_all { usize::MAX } else { MAX_DETAIL_LINES }
    }

    fn max_content_width(&self) -> usize {
        let available = if self.layout_width >= 4 {
            self.layout_width - 4
        } else {
            self.layout_width
        };
        if self.expand_all {
            available
        } else {
            available.min(MAX_BOX_CONTENT_WIDTH)
        }
    }

    fn render(&mut self, root: &TreeNode) -> Vec<Line> {
        self.max_edge_rows = max_node_rows(root);
        self.tree_content_width = self.tree_content_width_of(root).max(6);
        let chain = self.chain_width(root);
        self.render_node(root, chain).lines
    }

    fn edge_tier(&self, rows: Option<u64>) -> usize {
        let Some(rows) = rows else {
            return 0;
        };
        if self.max_edge_rows == 0 {
            return 0;
        }
        #[allow(clippy::cast_precision_loss, reason = "a share of the row flow")]
        let fraction = rows as f64 / self.max_edge_rows as f64;
        if fraction >= TIER2_FRACTION {
            2
        } else {
            usize::from(fraction >= TIER1_FRACTION)
        }
    }

    fn edge_tier_at_spine(&self, children: &[Block], spines: &[usize], column: usize) -> usize {
        children
            .iter()
            .zip(spines)
            .find(|(_, spine)| **spine == column)
            .map_or(0, |(child, _)| self.edge_tier(child.output_rows))
    }

    fn is_condensed(&self, node: &TreeNode) -> bool {
        self.flatten && node.timing >= 0.0 && node.timing < self.significant_threshold
    }

    fn box_content_width(&self, node: &TreeNode) -> usize {
        let max_content = self.max_content_width();
        let condensed = self.is_condensed(node);
        let mut width = render_length(&display_name(&node.name, self.upper_case)) + 2;
        for (key, values) in &node.details {
            if condensed && !is_essential_detail(key) {
                continue;
            }
            width = width.max(detail_width(key, values, max_content));
        }
        width = width.max(self.metrics_width(node));
        width.min(max_content).max(6)
    }

    fn tree_content_width_of(&self, node: &TreeNode) -> usize {
        node.children
            .iter()
            .map(|child| self.tree_content_width_of(child))
            .fold(self.box_content_width(node), usize::max)
    }

    fn chain_width(&self, node: &TreeNode) -> usize {
        let mut width = 6;
        let mut current = node;
        loop {
            if self.is_collapsible(current) {
                width = width.max(self.subtree_grouped_width(current));
                break;
            }
            if self.is_groupable(current) {
                width = width.max(self.grouped_row_width(current));
            } else {
                width = width.max(self.box_content_width(current));
            }
            match current.children.first() {
                Some(child) => current = child,
                None => break,
            }
        }
        width
    }

    const fn effective_width(&self, chain_width: usize) -> usize {
        match self.alignment {
            Alignment::Left => chain_width,
            Alignment::Center => self.tree_content_width,
        }
    }

    fn is_collapsible(&self, node: &TreeNode) -> bool {
        self.merge && node.subtree_count >= MIN_FLATTEN_NODES && node.subtree_time < self.flatten_threshold
    }

    fn is_groupable(&self, node: &TreeNode) -> bool {
        self.is_condensed(node) && node.children.len() == 1 && !self.is_collapsible(node)
    }

    fn group_run_length(&self, node: &TreeNode) -> usize {
        let mut count = 0;
        let mut current = node;
        while self.is_groupable(current) {
            count += 1;
            current = &current.children[0];
        }
        count
    }

    fn grouped_metrics(&self, node: &TreeNode) -> Line {
        let mut metrics = Line::new();
        if let Some(rows) = node.rows {
            metrics.push(Span::new(
                format_rows(rows, self.thousand_separator, false),
                TreeRenderType::Rows,
            ));
        } else if let Some(estimate) = node.estimated_rows {
            metrics.push(Span::new(
                format_rows(estimate, self.thousand_separator, true),
                TreeRenderType::Key,
            ));
        }
        if node.timing >= 0.0 {
            if !metrics.is_empty() {
                metrics.push(Span::new(" · ", TreeRenderType::Key));
            }
            metrics.push(timing_span(node.timing, self.total_time));
        }
        metrics
    }

    fn grouped_row_name(&self, node: &TreeNode) -> ByteString {
        let mut name = display_name(&node.name, self.upper_case);
        for (key, values) in &node.details {
            if key.as_bytes() == b"Table"
                && let Some(table) = values.first()
            {
                let table = table.as_bytes();
                let short = match table.iter().rposition(|&byte| byte == b'.') {
                    Some(position) => &table[position + 1..],
                    None => table,
                };
                name.push(b' ');
                name.push_bytes(short);
                return name;
            }
        }
        name
    }

    fn grouped_row_width(&self, node: &TreeNode) -> usize {
        render_length(&self.grouped_row_name(node)) + METRICS_GAP + line_width(&self.grouped_metrics(node))
    }

    fn subtree_grouped_width(&self, node: &TreeNode) -> usize {
        node.children
            .iter()
            .map(|child| self.subtree_grouped_width(child))
            .fold(self.grouped_row_width(node), usize::max)
    }

    fn build_metrics(&self, node: &TreeNode) -> BoxMetrics {
        let mut metrics = BoxMetrics::default();
        if let Some(rows) = node.rows {
            metrics.left.push(Span::new(
                format_rows(rows, self.thousand_separator, false),
                TreeRenderType::Rows,
            ));
        } else if let Some(estimate) = node.estimated_rows {
            metrics.left.push(Span::new(
                format_rows(estimate, self.thousand_separator, true),
                TreeRenderType::Key,
            ));
        }
        if node.timing >= 0.0 {
            metrics.right.push(timing_span(node.timing, self.total_time));
        }
        metrics
    }

    fn metrics_width(&self, node: &TreeNode) -> usize {
        let metrics = self.build_metrics(node);
        let left = line_width(&metrics.left);
        let right = line_width(&metrics.right);
        if left > 0 && right > 0 {
            left + METRICS_GAP + right
        } else {
            left.max(right)
        }
    }

    fn build_box(&mut self, node: &TreeNode, chain_width: usize) -> Block {
        let content_width = self.effective_width(chain_width);
        let mut content: Vec<Line> = Vec::new();
        let condensed = self.is_condensed(node);
        for (key, values) in &node.details {
            let key_bytes = key.as_bytes();
            if condensed && !is_essential_detail(key_bytes) {
                self.hid_content = true;
                continue;
            }
            let has_key = key_bytes != b"Text";
            if key_bytes == b"Table"
                && let Some(table) = values.first()
            {
                // The table name inline, the catalog and schema truncated first.
                let label = "Table: ";
                let label_width = render_length(label.as_bytes());
                content.push(vec![
                    Span::new(label, TreeRenderType::Key),
                    Span::new(
                        truncate_head(table, content_width.saturating_sub(label_width)),
                        TreeRenderType::Value,
                    ),
                ]);
                continue;
            }
            if has_key && detail_is_narrow(key_bytes, values) {
                content.push(vec![Span::new(
                    truncate_text(&concat(&[key_bytes, b":"]), content_width),
                    TreeRenderType::Key,
                )]);
                for value_line in wrap_values(values, content_width, self.max_detail_lines()) {
                    content.push(vec![Span::new(value_line, TreeRenderType::Value)]);
                }
                continue;
            }
            let mut label: ByteString = if has_key {
                concat(&[key_bytes, b": "])
            } else {
                ByteString::new()
            };
            let mut label_width = render_length(&label);
            if has_key && label_width >= content_width {
                label = truncate_text(&label, if content_width >= 1 { content_width - 1 } else { 1 });
                label_width = render_length(&label);
            }
            let value_lines = wrap_values(
                values,
                content_width.saturating_sub(label_width),
                self.max_detail_lines(),
            );
            for (index, value_line) in value_lines.into_iter().enumerate() {
                let mut line = Line::new();
                if index == 0 && has_key {
                    line.push(Span::new(label.clone(), TreeRenderType::Key));
                } else if has_key {
                    line.push(Span::new(spaces(label_width), TreeRenderType::Layout));
                }
                line.push(Span::new(value_line, TreeRenderType::Value));
                content.push(line);
            }
        }
        let metrics = self.build_metrics(node);
        if !metrics.left.is_empty() || !metrics.right.is_empty() {
            let left_width = line_width(&metrics.left);
            let right_width = line_width(&metrics.right);
            let mut line = metrics.left;
            if right_width > 0 {
                let gap = if content_width > left_width + right_width {
                    content_width - left_width - right_width
                } else {
                    1
                };
                line.push(Span::new(spaces(gap), TreeRenderType::Layout));
                line.extend(metrics.right);
            }
            content.push(line);
        }

        let name = truncate_text(
            &display_name(&node.name, self.upper_case),
            if content_width >= 2 { content_width - 2 } else { 1 },
        );
        let name_width = render_length(&name);
        let box_width = content_width + 4;

        let mut block = Block::default();
        let mut top_rule = ByteString::from(" ");
        top_rule.push_bytes(repeat("─", box_width.saturating_sub(5 + name_width)));
        top_rule.push_bytes("╮");
        block.lines.push(vec![
            Span::new("╭─ ", TreeRenderType::Layout),
            Span::new(name, operator_type(node)),
            Span::new(top_rule, TreeRenderType::Layout),
        ]);
        for line in content {
            let width = line_width(&line);
            let mut content_line = vec![Span::new("│ ", TreeRenderType::Layout)];
            content_line.extend(line);
            let padding = content_width.saturating_sub(width);
            let mut end = spaces(padding + 1);
            end.push_bytes("│");
            content_line.push(Span::new(end, TreeRenderType::Layout));
            block.lines.push(content_line);
        }
        let mut bottom = ByteString::from("╰");
        bottom.push_bytes(repeat("─", box_width - 2));
        bottom.push_bytes("╯");
        block.lines.push(vec![Span::new(bottom, TreeRenderType::Layout)]);
        block.width = box_width;
        block.spine = box_width / 2;
        block
    }

    fn add_grouped_row(
        block: &mut Block,
        label: &[u8],
        label_type: TreeRenderType,
        metrics: Line,
        content_width: usize,
    ) {
        let text = truncate_text(label, content_width);
        let name_width = render_length(&text);
        let metrics_width = line_width(&metrics);
        let used = name_width + metrics_width;
        let gap = if content_width > used { content_width - used } else { 1 };
        let mut line = vec![
            Span::new("│ ", TreeRenderType::Layout),
            Span::new(text, label_type),
            Span::new(spaces(gap), TreeRenderType::Layout),
        ];
        line.extend(metrics);
        let line_content = name_width + gap + metrics_width;
        let padding = content_width.saturating_sub(line_content);
        let mut end = spaces(padding + 1);
        end.push_bytes("│");
        line.push(Span::new(end, TreeRenderType::Layout));
        block.lines.push(line);
    }

    fn build_grouped_box(&self, nodes: &[&TreeNode], chain_width: usize) -> Block {
        let content_width = self.effective_width(chain_width);
        let box_width = content_width + 4;
        let mut block = Block::default();
        let mut top = ByteString::from("╭");
        top.push_bytes(repeat("─", box_width - 2));
        top.push_bytes("╮");
        block.lines.push(vec![Span::new(top, TreeRenderType::Layout)]);
        for node in nodes {
            Self::add_grouped_row(
                &mut block,
                &self.grouped_row_name(node),
                operator_type(node),
                self.grouped_metrics(node),
                content_width,
            );
        }
        let mut bottom = ByteString::from("╰");
        bottom.push_bytes(repeat("─", box_width - 2));
        bottom.push_bytes("╯");
        block.lines.push(vec![Span::new(bottom, TreeRenderType::Layout)]);
        block.width = box_width;
        block.spine = box_width / 2;
        block
    }

    fn stack_chain(&self, mut parent: Block, mut child: Block) -> Block {
        let target = parent.spine.max(child.spine);
        let parent_offset = target - parent.spine;
        let child_offset = target - child.spine;
        let tier = self.edge_tier(child.output_rows);
        if let Some(border) = parent.lines.last_mut() {
            draw_cap(border, parent.spine, tier, true);
        }
        if let Some(border) = child.lines.first_mut() {
            draw_cap(border, child.spine, tier, false);
        }
        let mut result = Block::default();
        for mut line in parent.lines {
            offset_line(&mut line, parent_offset);
            result.lines.push(line);
        }
        for mut line in child.lines {
            offset_line(&mut line, child_offset);
            result.lines.push(line);
        }
        result.width = (parent_offset + parent.width).max(child_offset + child.width);
        result.spine = target;
        result
    }

    fn layout_row(&self, children: &mut [Block], row_lines: &mut Vec<Line>, spines: &mut Vec<usize>) -> usize {
        let compact = self.alignment == Alignment::Left;
        let mut offsets = vec![0; children.len()];
        let mut profile: Vec<usize> = Vec::new();
        let mut cumulative = 0;
        for (i, child) in children.iter().enumerate() {
            let lines = &child.lines;
            let mut offset = cumulative;
            if compact {
                offset = 0;
                for (row, line) in lines.iter().enumerate().take(profile.len()) {
                    if profile[row] == 0 {
                        continue;
                    }
                    let need = profile[row] + HORIZONTAL_GAP;
                    let left = leading_spaces(line);
                    if need > left {
                        offset = offset.max(need - left);
                    }
                }
            }
            offsets[i] = offset;
            spines.push(offset + child.spine);
            for (row, line) in lines.iter().enumerate() {
                if row >= profile.len() {
                    profile.resize(row + 1, 0);
                }
                profile[row] = profile[row].max(offset + line_width(line));
            }
            cumulative = offset + child.width + HORIZONTAL_GAP;
        }
        let row_width = profile.iter().copied().max().unwrap_or(0);
        for line_index in 0..profile.len() {
            let mut line = Line::new();
            for (i, child) in children.iter().enumerate() {
                if let Some(child_line) = child.lines.get(line_index) {
                    append_at(&mut line, child_line, offsets[i] + leading_spaces(child_line));
                }
            }
            row_lines.push(line);
        }
        row_width
    }

    fn attach_horizontal(&self, parent: Block, children: &mut [Block]) -> Block {
        match self.alignment {
            Alignment::Left => self.attach_horizontal_left(parent, children),
            Alignment::Center => self.attach_horizontal_centered(parent, children),
        }
    }

    fn attach_horizontal_left(&self, mut parent: Block, children: &mut [Block]) -> Block {
        let mut row_lines = Vec::new();
        let mut spines = Vec::new();
        let row_width = self.layout_row(children, &mut row_lines, &mut spines);

        // The parent connects to the bus over its first child; a wide first pipe widens
        // the junction so both walls rise into the parent.
        let front = spines[0];
        let wide_first =
            tier_width(self.edge_tier(children[0].output_rows)) == 2 && parent.spine == front;
        if let Some(border) = parent.lines.last_mut() {
            if wide_first {
                set_layout_char(border, parent.spine, "┰");
                if render_char_equals(border, parent.spine + 1, "─") {
                    set_layout_char(border, parent.spine + 1, "┰");
                }
            } else {
                set_layout_char(border, parent.spine, "┬");
            }
        }

        let mut bus_end = spines[spines.len() - 1];
        for (i, child) in children.iter().enumerate() {
            let tier = self.edge_tier(child.output_rows);
            if let Some(border) = row_lines.first_mut() {
                draw_cap(border, spines[i], tier, false);
            }
            bus_end = bus_end.max(spines[i] + tier_width(tier) - 1);
        }

        let mut bus: Vec<&'static str> = vec!["─"; bus_end - front + 1];
        for (i, child) in children.iter().enumerate() {
            let spine = spines[i];
            let tier = self.edge_tier(child.output_rows);
            let first = i == 0;
            let last = i + 1 == children.len();
            if tier_width(tier) == 2 {
                if first && wide_first {
                    bus[spine - front] = "┃";
                    bus[spine + 1 - front] = "┠";
                } else if last {
                    bus[spine - front] = "┰";
                    bus[spine + 1 - front] = "┒";
                } else {
                    bus[spine - front] = "┒";
                    bus[spine + 1 - front] = "┎";
                }
                continue;
            }
            let base = if first {
                "├"
            } else if last {
                "╮"
            } else {
                "┬"
            };
            bus[spine - front] = if tier >= 1 { thick_down_variant(base) } else { base };
        }
        let mut routing_line = vec![Span::new(bus.concat(), TreeRenderType::Layout)];
        offset_line(&mut routing_line, front);

        let mut result = Block::default();
        result.lines.extend(parent.lines);
        result.lines.push(routing_line);
        result.lines.extend(row_lines);
        result.width = parent.width.max(row_width).max(bus_end + 1);
        result.spine = parent.spine;
        result
    }

    fn attach_horizontal_centered(&self, mut parent: Block, children: &mut [Block]) -> Block {
        let mut row_lines = Vec::new();
        let mut spines = Vec::new();
        let row_width = self.layout_row(children, &mut row_lines, &mut spines);
        let mut parent_spine = usize::midpoint(spines[0], spines[spines.len() - 1]);
        let mut parent_offset = 0;
        let mut row_offset = 0;
        if parent_spine > parent.spine {
            parent_offset = parent_spine - parent.spine;
        } else {
            row_offset = parent.spine - parent_spine;
            for spine in &mut spines {
                *spine += row_offset;
            }
            parent_spine = parent.spine;
        }
        let direct = spines
            .iter()
            .all(|&spine| spine > parent_offset && spine < parent_offset + parent.width - 1);
        let mut result = Block::default();
        if let Some(border) = parent.lines.last_mut() {
            if direct {
                for (i, child) in children.iter().enumerate() {
                    draw_cap(border, spines[i] - parent_offset, self.edge_tier(child.output_rows), true);
                }
            } else {
                set_layout_char(border, parent.spine, "┬");
            }
        }
        for mut line in parent.lines {
            offset_line(&mut line, parent_offset);
            result.lines.push(line);
        }
        if !direct {
            let mut routing = ByteString::new();
            let (first, last) = (spines[0], spines[spines.len() - 1]);
            for column in first..=last {
                let is_child_spine = spines.contains(&column);
                let mut glyph = if column == first {
                    if is_child_spine && column == parent_spine { "├" } else { "╭" }
                } else if column == last {
                    if is_child_spine && column == parent_spine { "┤" } else { "╮" }
                } else if is_child_spine {
                    if column == parent_spine { "┼" } else { "┬" }
                } else if column == parent_spine {
                    "┴"
                } else {
                    "─"
                };
                if self.edge_tier_at_spine(children, &spines, column) >= 1 {
                    glyph = thick_down_variant(glyph);
                }
                routing.push_bytes(glyph);
            }
            let mut routing_line = vec![Span::new(routing, TreeRenderType::Layout)];
            offset_line(&mut routing_line, first);
            result.lines.push(routing_line);
        }
        for mut line in row_lines {
            offset_line(&mut line, row_offset);
            result.lines.push(line);
        }
        result.width = (parent_offset + parent.width).max(row_offset + row_width);
        result.spine = parent_offset + parent.spine;
        result
    }

    fn render_node(&mut self, node: &TreeNode, chain_width: usize) -> Block {
        let mut block = self.render_node_internal(node, chain_width);
        block.output_rows = node_rows(node);
        block
    }

    fn render_node_internal(&mut self, node: &TreeNode, chain_width: usize) -> Block {
        if self.is_collapsible(node) {
            self.hid_content = true;
            let mut nodes = Vec::new();
            collect_subtree_nodes(node, &mut nodes);
            return self.build_grouped_box(&nodes, chain_width);
        }
        if node.children.len() == 1 {
            let run = self.group_run_length(node);
            if run >= MIN_GROUP_NODES {
                self.hid_content = true;
                let mut nodes = Vec::new();
                let mut after = node;
                for _ in 0..run {
                    nodes.push(after);
                    after = &after.children[0];
                }
                let grouped = self.build_grouped_box(&nodes, chain_width);
                let child = self.render_node(after, chain_width);
                return self.stack_chain(grouped, child);
            }
            let parent = self.build_box(node, chain_width);
            let child = self.render_node(&node.children[0], chain_width);
            return self.stack_chain(parent, child);
        }
        let parent = self.build_box(node, chain_width);
        if node.children.is_empty() {
            return parent;
        }
        let mut children = Vec::with_capacity(node.children.len());
        for (i, child) in node.children.iter().enumerate() {
            let child_chain = if i == 0 { chain_width } else { self.chain_width(child) };
            children.push(self.render_node(child, child_chain));
        }
        self.attach_horizontal(parent, &mut children)
    }
}

fn collect_subtree_nodes<'a>(node: &'a TreeNode, nodes: &mut Vec<&'a TreeNode>) {
    nodes.push(node);
    for child in &node.children {
        collect_subtree_nodes(child, nodes);
    }
}

/// `TextTreeRenderer::ToStreamInternal`.
pub fn render_text(tree: &RenderTree, config: &TextTreeRendererConfig) -> RenderedText {
    let mut result = RenderedText::default();
    let Some(mut plan) = build_tree(tree, 0, 0) else {
        return result;
    };
    // Skip the wrappers of an EXPLAIN ANALYZE plan.
    while (plan.name.as_bytes() == b"EXPLAIN_ANALYZE" || plan.name.as_bytes() == b"RESULT_COLLECTOR")
        && plan.children.len() == 1
    {
        plan = plan.children.remove(0);
    }
    compute_subtree_stats(&mut plan);
    let total_time = sum_operator_timings(&plan);
    let flatten = !config.expand_all && total_time > 0.0;
    let merge = flatten && plan.subtree_count >= MERGE_MIN_NODES;
    let mut renderer = BoxRenderer::new(
        config.maximum_render_width,
        config.thousand_separator,
        total_time,
        flatten,
        merge,
        config.upper_case_operators,
        config.expand_all,
    );
    let lines = renderer.render(&plan);
    result.hidden_content = renderer.hid_content;
    for line in lines {
        result.max_render_width = result.max_render_width.max(line_width(&line));
        for span in line {
            result.spans.push((span.text, span.kind));
        }
        result.spans.push(("\n".into(), TreeRenderType::Layout));
    }
    result
}
