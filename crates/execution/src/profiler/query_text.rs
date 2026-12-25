//! The query's text in the HTML profile (`QueryProfiler::GetQuerySQL` and the SQL
//! highlighting of DuckDB's `HTMLTreeRenderer`).

use roastedduck_common::tree_renderer::PlanPresenter;

/// The query a profile is of, without the `EXPLAIN ANALYZE` around it, highlighted as HTML.
/// A client that has a formatter for SQL lays it out.
pub(super) fn to_html(query: &[u8], presenter: Option<&dyn PlanPresenter>) -> String {
    let mut sql = strip_explain_prefix(&String::from_utf8_lossy(query));
    if let Some(presenter) = presenter {
        sql = presenter.format_sql(&sql);
    }
    highlight_sql(&sql)
}

/// `StripExplainPrefix`: the query without its leading `EXPLAIN [ANALYZE] [(...)]`.
fn strip_explain_prefix(sql: &str) -> String {
    let rest = sql.trim_start_matches([' ', '\t', '\n', '\r']);
    if !rest.to_uppercase().starts_with("EXPLAIN") {
        return sql.to_owned();
    }
    let bytes = rest.as_bytes();
    let is_space = |byte: u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r');
    let mut pos = 7;
    while pos < bytes.len() && is_space(bytes[pos]) {
        pos += 1;
    }
    if rest[pos..].to_uppercase().starts_with("ANALYZE") {
        pos += 7;
        while pos < bytes.len() && is_space(bytes[pos]) {
            pos += 1;
        }
    }
    if pos < bytes.len() && bytes[pos] == b'(' {
        let mut depth = 0_usize;
        while pos < bytes.len() {
            let byte = bytes[pos];
            pos += 1;
            if byte == b'(' {
                depth += 1;
            } else if byte == b')' {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
        }
        while pos < bytes.len() && is_space(bytes[pos]) {
            pos += 1;
        }
    }
    // `GetQuerySQL`: a statement that is only the wrapper is shown as it is.
    let stripped = &rest[pos..];
    if stripped.is_empty() {
        sql.to_owned()
    } else {
        stripped.to_owned()
    }
}

/// `AppendEscapedHTML`.
fn escape_html(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
}

/// `HighlightSQL`: the SQL as HTML with keyword, constant and comment spans.
fn highlight_sql(sql: &str) -> String {
    use roastedduck_parser::SimplifiedTokenType as T;
    let mut out = String::new();
    if sql.is_empty() {
        return out;
    }
    let tokens = roastedduck_parser::tokenize(sql);
    let mut pos = 0;
    for (index, token) in tokens.iter().enumerate() {
        let start = token.start;
        if start > sql.len() {
            break;
        }
        let end = tokens
            .get(index + 1)
            .map_or(sql.len(), |next| next.start)
            .min(sql.len());
        if start > pos {
            escape_html(&mut out, &sql[pos..start]);
        }
        if end <= start {
            pos = start;
            continue;
        }
        let class = match token.kind {
            T::Keyword => Some("sql-kw"),
            T::NumericConstant => Some("sql-num"),
            T::StringConstant => Some("sql-str"),
            T::Comment => Some("sql-comment"),
            _ => None,
        };
        match class {
            Some(class) => {
                out.push_str("<span class=\"");
                out.push_str(class);
                out.push_str("\">");
                escape_html(&mut out, &sql[start..end]);
                out.push_str("</span>");
            }
            None => escape_html(&mut out, &sql[start..end]),
        }
        pos = end;
    }
    if pos < sql.len() {
        escape_html(&mut out, &sql[pos..]);
    }
    out
}
