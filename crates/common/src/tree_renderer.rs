//! Rendering of operator trees for `EXPLAIN` (DuckDB's `common/render_tree.cpp` and
//! `common/tree_renderer/*`).
//!
//! A [`RenderTree`] is a grid of [`RenderTreeNode`]s built from a logical plan, a physical
//! plan or a profiling tree; a renderer turns the grid into text. The box-drawing text
//! renderer and the JSON renderer reproduce DuckDB's output byte for byte.

mod formats;
pub use formats::{HtmlQueryMetrics, render_html_with};
pub mod text;
pub(crate) mod unicode;

pub use text::{PlanPresenter, RenderedText, TextTreeRendererConfig, TreeRenderType, render_text};

use crate::{ByteString, Error, OrderedMap, Result};

/// The key-value lines of a node (DuckDB's `InsertionOrderPreservingMap<string>`).
#[derive(Clone, Debug, Default)]
pub struct RenderParams(OrderedMap<ByteString, ByteString>);
impl RenderParams {
    pub const fn new() -> Self {
        Self(OrderedMap::new())
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&ByteString, &ByteString)> {
        self.0.iter()
    }
    pub fn get(&self, key: impl AsRef<[u8]>) -> Option<&ByteString> {
        self.0
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key.as_ref()))
            .map(|(_, value)| value)
    }
    pub fn get_mut(&mut self, key: impl AsRef<[u8]>) -> Option<&mut ByteString> {
        self.0
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(key.as_ref()))
            .map(|(_, value)| value)
    }
    pub fn contains_key(&self, key: impl AsRef<[u8]>) -> bool {
        self.get(key).is_some()
    }
    /// C++ insertion keeps the first value of an ASCII-case-insensitive key.
    pub fn insert(&mut self, key: impl Into<ByteString>, value: impl Into<ByteString>) -> Option<ByteString> {
        let key = key.into();
        if let Some(existing) = self.get(&key) {
            return Some(existing.clone());
        }
        self.0.push(key, value.into());
        None
    }
    pub fn push(&mut self, key: impl Into<ByteString>, value: impl Into<ByteString>) {
        self.0.push(key.into(), value.into());
    }
}
impl<K: Into<ByteString>, V: Into<ByteString>> FromIterator<(K, V)> for RenderParams {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let mut result = Self::new();
        for (key, value) in iter {
            result.insert(key, value);
        }
        result
    }
}
impl IntoIterator for RenderParams {
    type Item = (ByteString, ByteString);
    type IntoIter = <OrderedMap<ByteString, ByteString> as IntoIterator>::IntoIter;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

/// One box of the rendered tree (DuckDB's `RenderTreeNode`).
#[derive(Clone, Debug, Default)]
pub struct RenderTreeNode {
    pub name: ByteString,
    pub extra_text: RenderParams,
    /// The grid positions of the node's children.
    pub child_positions: Vec<(usize, usize)>,
}

impl RenderTreeNode {
    /// The key of the true cardinality (`RenderTreeNode::CARDINALITY`).
    pub const CARDINALITY: &'static str = "__cardinality__";
    /// The key of the estimated cardinality (`RenderTreeNode::ESTIMATED_CARDINALITY`).
    pub const ESTIMATED_CARDINALITY: &'static str = "__estimated_cardinality__";
    /// The key of the timing (`RenderTreeNode::TIMING`).
    pub const TIMING: &'static str = "__timing__";

    pub fn new(name: impl Into<ByteString>, extra_text: RenderParams) -> Self {
        Self {
            name: name.into(),
            extra_text,
            child_positions: Vec::new(),
        }
    }
}

/// A handle to a tree whose nodes can be rendered (DuckDB's `TreeChildrenIterator` +
/// `CreateNode`), usually a reference.
pub trait RenderSource: Sized {
    /// The node of this operator.
    fn render_node(&self) -> RenderTreeNode;
    /// The operator's children, in rendering order.
    fn render_children(&self) -> Vec<Self>;
}

/// A grid of nodes: a node's first child is right below it, further children to the
/// right of the first child's subtree (DuckDB's `RenderTree`).
#[derive(Clone, Debug)]
pub struct RenderTree {
    nodes: Vec<Option<RenderTreeNode>>,
    pub width: usize,
    pub height: usize,
}

impl RenderTree {
    /// An empty grid.
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            nodes: vec![None; (width + 1) * (height + 1)],
            width,
            height,
        }
    }

    /// The grid of a tree (DuckDB's `RenderTree::CreateRenderTree`).
    pub fn create<T: RenderSource>(root: &T) -> Self {
        let (width, height) = tree_width_height(root);
        let mut tree = Self::new(width, height);
        tree.create_recursive(root, 0, 0);
        tree
    }

    fn create_recursive<T: RenderSource>(&mut self, op: &T, x: usize, y: usize) -> usize {
        let mut node = op.render_node();
        let children = op.render_children();
        if children.is_empty() {
            self.set_node(x, y, node);
            return 1;
        }
        let mut width = 0;
        for child in children {
            let child_x = x + width;
            let child_y = y + 1;
            node.child_positions.push((child_x, child_y));
            width += self.create_recursive(&child, child_x, child_y);
        }
        self.set_node(x, y, node);
        width
    }

    fn position(&self, x: usize, y: usize) -> usize {
        y * self.width + x
    }

    /// The node at a grid position.
    pub fn node(&self, x: usize, y: usize) -> Option<&RenderTreeNode> {
        if x >= self.width || y >= self.height {
            return None;
        }
        self.nodes[self.position(x, y)].as_ref()
    }

    /// Whether a grid position holds a node.
    pub fn has_node(&self, x: usize, y: usize) -> bool {
        self.node(x, y).is_some()
    }

    /// Places a node.
    pub fn set_node(&mut self, x: usize, y: usize, node: RenderTreeNode) {
        let position = self.position(x, y);
        self.nodes[position] = Some(node);
    }

    /// Turns internal key names (`__estimated_cardinality__`) into titles
    /// (`Estimated Cardinality`) for renderers that show keys verbatim
    /// (DuckDB's `RenderTree::SanitizeKeyNames`).
    pub fn sanitize_key_names(&mut self) {
        for node in self.nodes.iter_mut().flatten() {
            let mut sanitized = RenderParams::new();
            for (key, value) in std::mem::take(&mut node.extra_text) {
                let key = if key.starts_with(b"__") {
                    title(&sanitize_internal_key(&key))
                } else {
                    key
                };
                if !sanitized.contains_key(&key) {
                    sanitized.push(key, value);
                }
            }
            node.extra_text = sanitized;
        }
    }
}

/// DuckDB's `StringUtil::Title`: the first letter of every word upper case, the rest
/// lower case.
fn sanitize_internal_key(key: &[u8]) -> ByteString {
    let mut result = ByteString::new();
    let mut offset = 0;
    while offset < key.len() {
        if key[offset..].starts_with(b"__") {
            offset += 2;
            continue;
        }
        result.push(if key[offset] == b'_' { b' ' } else { key[offset] });
        offset += 1;
    }
    result
}
fn title(text: &[u8]) -> ByteString {
    let mut result = ByteString::new();
    let mut uppercase_next = true;
    for &c in text {
        if c.is_ascii_alphabetic() {
            result.push(if uppercase_next {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            });
            uppercase_next = false;
        } else {
            uppercase_next = true;
            result.push(c);
        }
    }
    result
}

fn tree_width_height<T: RenderSource>(op: &T) -> (usize, usize) {
    let children = op.render_children();
    if children.is_empty() {
        return (1, 1);
    }
    let mut width = 0;
    let mut height = 0;
    for child in children {
        let (child_width, child_height) = tree_width_height(&child);
        width += child_width;
        height = height.max(child_height);
    }
    (width, height + 1)
}

/// The output format of `EXPLAIN` (DuckDB's `ExplainFormat` as rendered).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RendererKind {
    Text,
    Json,
    Html,
    Graphviz,
    Yaml,
    Mermaid,
    /// One line per operator (DuckDB 2.0.1's `CompactTreeRenderer`).
    Compact,
    /// Nothing (the `no_output` format has no renderer).
    NoOutput,
    /// The text of [`PlanPresenter::console_text`].
    Console,
    /// Nothing, as [`PlanPresenter::open_page`] shows the plan.
    Web,
}

/// Renders a tree in the given format (DuckDB's `TreeRenderer::CreateRenderer` +
/// `ToStream`); `config` holds the text renderer's options.
pub fn render(kind: RendererKind, mut tree: RenderTree, config: &TextTreeRendererConfig) -> Result<ByteString> {
    // The text and compact renderers read the raw key names (`UsesRawKeyNames`).
    if kind == RendererKind::Text {
        return Ok(render_text(&tree, config).to_bytes());
    }
    if kind == RendererKind::Compact {
        return Ok(render_compact(&tree));
    }
    if kind == RendererKind::Html {
        return Ok(render_html_with(&tree, None));
    }
    if kind == RendererKind::Console {
        return Ok(config.presenter()?.console_text(&render_text(&tree, config)));
    }
    if kind == RendererKind::Web {
        config.presenter()?.open_page(&render_html_with(&tree, None));
        return Ok(ByteString::new());
    }
    tree.sanitize_key_names();
    Ok(match kind {
        RendererKind::Json => return render_json(&tree),
        RendererKind::Graphviz => formats::render_graphviz(&tree),
        RendererKind::Yaml => formats::render_yaml(&tree),
        RendererKind::Mermaid => formats::render_mermaid(&tree),
        RendererKind::NoOutput => ByteString::new(),
        RendererKind::Text
        | RendererKind::Html
        | RendererKind::Compact
        | RendererKind::Console
        | RendererKind::Web => unreachable!("rendered from the raw tree"),
    })
}

impl TextTreeRendererConfig {
    /// The client's presenter. The statement or setting that asked for one of its formats
    /// was refused if there is none.
    pub fn presenter(&self) -> Result<&dyn PlanPresenter> {
        self.presenter
            .as_deref()
            .ok_or_else(|| Error::internal("a plan format of the client without a presenter"))
    }
}

// StringUtil::Split(string, string) omits empty pieces, and preserves the input
// as one piece when every piece is empty.
/// `CompactTreeRenderer::ToStreamInternal`: an operator per line, indented by depth, its
/// counts and timing in parentheses and its other properties on one line.
pub fn render_compact(tree: &RenderTree) -> ByteString {
    fn render_node(tree: &RenderTree, out: &mut ByteString, depth: usize, x: usize, y: usize) {
        let Some(node) = tree.node(x, y) else {
            return;
        };
        let mut stats: Vec<ByteString> = Vec::new();
        let mut properties: Vec<ByteString> = Vec::new();
        for (key, value) in node.extra_text.iter() {
            if value.is_empty() {
                continue;
            }
            let key = key.as_bytes();
            let mut entry = |label: &str| {
                let mut stat = ByteString::from(label);
                stat.push_bytes(value);
                stats.push(stat);
            };
            if key == RenderTreeNode::CARDINALITY.as_bytes() {
                entry("rows=");
            } else if key == RenderTreeNode::ESTIMATED_CARDINALITY.as_bytes() {
                entry("est=");
            } else if key == RenderTreeNode::TIMING.as_bytes() {
                entry("time=");
            } else {
                let display_key = if key.starts_with(b"__") {
                    let cleaned: Vec<u8> = String::from_utf8_lossy(key)
                        .replace("__", "")
                        .replace('_', " ")
                        .into_bytes();
                    title(&cleaned)
                } else {
                    key.into()
                };
                // `CompactValue`: the value's non-empty trimmed lines, joined.
                let parts: Vec<&[u8]> = split_newlines(value)
                    .into_iter()
                    .map(<[u8]>::trim_ascii)
                    .filter(|part| !part.is_empty())
                    .collect();
                let mut property = display_key;
                property.push_bytes(": ");
                property.push_bytes(ByteString::join(&parts, b", "));
                properties.push(property);
            }
        }
        out.push_bytes(" ".repeat(depth * 2));
        out.push_bytes(&node.name);
        if !stats.is_empty() {
            out.push_bytes(" (");
            out.push_bytes(ByteString::join(&stats, b", "));
            out.push(b')');
        }
        if !properties.is_empty() {
            out.push(b' ');
            out.push_bytes(ByteString::join(&properties, b"; "));
        }
        out.push(b'\n');
        for &(child_x, child_y) in &node.child_positions {
            render_node(tree, out, depth + 1, child_x, child_y);
        }
    }
    let mut out = ByteString::new();
    render_node(tree, &mut out, 0, 0, 0);
    out
}

fn split_newlines(text: &[u8]) -> Vec<&[u8]> {
    let parts: Vec<_> = text
        .split(|byte| *byte == b'\n')
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() { vec![text] } else { parts }
}

/// Appends a JSON string literal the way yyjson writes it.
fn json_string(out: &mut ByteString, text: &[u8]) -> Result<()> {
    let text = text.split(|b| *b == 0).next().unwrap_or_default();
    if std::str::from_utf8(text).is_err() {
        return Err(Error::internal(
            "The plan could not be rendered as JSON, yyjson failed",
        ));
    }
    out.push(b'"');
    for &c in text {
        match c {
            b'"' => out.push_bytes(b"\\\""),
            b'\\' => out.push_bytes(b"\\\\"),
            b'\n' => out.push_bytes(b"\\n"),
            b'\r' => out.push_bytes(b"\\r"),
            b'\t' => out.push_bytes(b"\\t"),
            8 => out.push_bytes(b"\\b"),
            12 => out.push_bytes(b"\\f"),
            c if c < 0x20 => {
                out.push_bytes(format!("\\u{c:04X}"));
            }
            c => out.push(c),
        }
    }
    out.push(b'"');
    Ok(())
}

fn indent(out: &mut ByteString, level: usize) {
    out.push_bytes("    ".repeat(level));
}

fn render_json_node(tree: &RenderTree, x: usize, y: usize, out: &mut ByteString, level: usize) -> Result<()> {
    let Some(node) = tree.node(x, y) else {
        out.push_bytes("{}");
        return Ok(());
    };
    out.push_bytes("{\n");
    indent(out, level + 1);
    out.push_bytes("\"name\": ");
    json_string(out, &node.name)?;
    out.push_bytes(",\n");
    indent(out, level + 1);
    out.push_bytes("\"children\": ");
    if node.child_positions.is_empty() {
        out.push_bytes("[]");
    } else {
        out.push_bytes("[\n");
        for (i, &(child_x, child_y)) in node.child_positions.iter().enumerate() {
            indent(out, level + 2);
            render_json_node(tree, child_x, child_y, out, level + 2)?;
            if i + 1 < node.child_positions.len() {
                out.push(b',');
            }
            out.push(b'\n');
        }
        indent(out, level + 1);
        out.push(b']');
    }
    out.push_bytes(",\n");
    indent(out, level + 1);
    out.push_bytes("\"extra_info\": ");
    if node.extra_text.is_empty() {
        out.push_bytes("{}");
    } else {
        out.push_bytes("{\n");
        let count = node.extra_text.len();
        for (i, (key, value)) in node.extra_text.iter().enumerate() {
            indent(out, level + 2);
            json_string(out, key)?;
            out.push_bytes(": ");
            let splits: Vec<&[u8]> = split_newlines(value);
            if splits.len() > 1 {
                out.push_bytes("[\n");
                for (j, split) in splits.iter().enumerate() {
                    indent(out, level + 3);
                    json_string(out, split)?;
                    if j + 1 < splits.len() {
                        out.push(b',');
                    }
                    out.push(b'\n');
                }
                indent(out, level + 2);
                out.push(b']');
            } else {
                json_string(out, value)?;
            }
            if i + 1 < count {
                out.push(b',');
            }
            out.push(b'\n');
        }
        indent(out, level + 1);
        out.push(b'}');
    }
    out.push(b'\n');
    indent(out, level);
    out.push(b'}');
    Ok(())
}

/// Renders the tree as a JSON array holding the root node (DuckDB's `JSONTreeRenderer`).
fn render_json(tree: &RenderTree) -> Result<ByteString> {
    let mut out = ByteString::from("[\n");
    indent(&mut out, 1);
    render_json_node(tree, 0, 0, &mut out, 1)?;
    out.push_bytes("\n]");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Node {
        name: &'static str,
        params: Vec<(&'static str, &'static str)>,
        children: Vec<Node>,
    }

    impl RenderSource for &Node {
        fn render_node(&self) -> RenderTreeNode {
            RenderTreeNode::new(
                self.name,
                self.params
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
            )
        }
        fn render_children(&self) -> Vec<Self> {
            self.children.iter().collect()
        }
    }

    fn node(name: &'static str, params: Vec<(&'static str, &'static str)>, children: Vec<Node>) -> Node {
        Node {
            name,
            params,
            children,
        }
    }

    /// The plan of `SELECT j, sum(i) FROM t JOIN u ON i = k WHERE i > 5 GROUP BY j
    /// ORDER BY j` as DuckDB 2.0.1 explains it, rendered by its CLI.
    #[test]
    fn renders_a_plan_like_duckdb_2_0_1() {
        let projection = |projections, child| {
            node(
                "PROJECTION",
                vec![("__projections__", projections), ("__estimated_cardinality__", "1")],
                vec![child],
            )
        };
        let scan_t = node(
            "SEQ_SCAN",
            vec![
                ("Table", "memory.main.t"),
                ("Type", "Sequential Scan"),
                ("__projections__", "i\nj"),
                ("Filters", "i > 5"),
                ("__estimated_cardinality__", "20"),
            ],
            Vec::new(),
        );
        let scan_u = node(
            "SEQ_SCAN",
            vec![
                ("Table", "memory.main.u"),
                ("Type", "Sequential Scan"),
                ("__projections__", "k"),
                ("Filters", "k > 5"),
                ("__estimated_cardinality__", "2"),
            ],
            Vec::new(),
        );
        let filter = node(
            "FILTER",
            vec![("__expression__", "(i <= 9)"), ("__estimated_cardinality__", "20")],
            vec![scan_t],
        );
        let join = node(
            "HASH_JOIN",
            vec![
                ("Join Type", "INNER"),
                ("Conditions", "i = k"),
                ("__estimated_cardinality__", "1"),
            ],
            vec![filter, scan_u],
        );
        let group = node(
            "PERFECT_HASH_GROUP_BY",
            vec![
                ("Groups", "#0"),
                ("Aggregates", "sum(#1)"),
                ("__estimated_cardinality__", "1"),
            ],
            vec![projection("j\ni", projection("#0\nCAST(#1 AS TINYINT)\n#2", join))],
        );
        let order = node(
            "ORDER_BY",
            vec![("__order_by__", "j ASC"), ("__estimated_cardinality__", "1")],
            vec![projection(
                "CAST(#0 AS TINYINT)\n#1",
                projection("CAST(#0 AS BIGINT)\n#1", group),
            )],
        );
        let tree = RenderTree::create(&&projection("CAST(#0 AS BIGINT)\n#1", order));
        let text = render(RendererKind::Text, tree, &TextTreeRendererConfig::default()).unwrap();
        let expected = "\
╭─ Projection ──────────────────────╮
│ Projections: CAST(#0 AS BIGINT),  │
│              #1                   │
│ ~1 row                            │
╰─────────────────┬─────────────────╯
╭─ Order By ──────┴─────────────────╮
│ Order By: j ASC                   │
│ ~1 row                            │
╰─────────────────┬─────────────────╯
╭─ Projection ────┴─────────────────╮
│ Projections: CAST(#0 AS TINYINT), │
│              #1                   │
│ ~1 row                            │
╰─────────────────┬─────────────────╯
╭─ Projection ────┴─────────────────╮
│ Projections: CAST(#0 AS BIGINT),  │
│              #1                   │
│ ~1 row                            │
╰─────────────────┬─────────────────╯
╭─ Perfect Hash Group By ───────────╮
│ Groups: #0                        │
│ Aggregates: sum(#1)               │
│ ~1 row                            │
╰─────────────────┬─────────────────╯
╭─ Projection ────┴─────────────────╮
│ Projections: j, i                 │
│ ~1 row                            │
╰─────────────────┬─────────────────╯
╭─ Projection ────┴─────────────────╮
│ Projections: #0,                  │
│              CAST(#1 AS TINYINT), │
│              #2                   │
│ ~1 row                            │
╰─────────────────┬─────────────────╯
╭─ Hash Join ─────┴─────────────────╮
│ Join Type: INNER                  │
│ Conditions: i = k                 │
│ ~1 row                            │
╰─────────────────┬─────────────────╯
                  ├────────────────────────────────╮
╭─ Filter ────────┴─────────────────╮  ╭─ Seq Scan ┴───────────╮
│ Expression: i <= 9                │  │ Table: memory.main.u  │
│ ~20 rows                          │  │ Type: Sequential Scan │
╰─────────────────┬─────────────────╯  │ Projections: k        │
╭─ Seq Scan ──────┴─────────────────╮  │ Filters: k > 5        │
│ Table: memory.main.t              │  │ ~2 rows               │
│ Type: Sequential Scan             │  ╰───────────────────────╯
│ Projections: i, j                 │
│ Filters: i > 5                    │
│ ~20 rows                          │
╰───────────────────────────────────╯
";
        assert_eq!(text, expected);
        // `operator_casing = 'upper'` keeps the raw operator names.
        let config = TextTreeRendererConfig {
            upper_case_operators: true,
            ..TextTreeRendererConfig::default()
        };
        let tree = RenderTree::create(&&node("HASH_JOIN", vec![("Join Type", "INNER")], Vec::new()));
        let text = render(RendererKind::Text, tree, &config).unwrap();
        assert_eq!(
            text,
            "╭─ HASH_JOIN ──────╮\n│ Join Type: INNER │\n╰──────────────────╯\n"
        );
    }
}
