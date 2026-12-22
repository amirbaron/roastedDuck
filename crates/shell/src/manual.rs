//! .manual and -manual render live catalog entries grouped by overload.
use std::fmt::Write;

use roastedduck::{MaterializedResult, QueryResult, Result, Streaming, Value};
use roastedduck_common::{ByteString, CaseInsensitiveMap};
use unicode_width::UnicodeWidthStr;

use crate::highlight::{self, HighlightMode, PrintColor, PrintIntensity};
use crate::shell::{Shell, parse_qualified_name_components};
use crate::state::{MetadataResult, ShellState};

const LOOKUP: &str = "
SELECT function_name, function_type, return_type, parameters, parameter_types, varargs,
       description, examples, database_name, schema_name
FROM duckdb_functions()
WHERE database_name ILIKE ? AND schema_name ILIKE ? AND function_name ILIKE ?
ORDER BY function_name, function_type, database_name, schema_name, length(parameter_types), parameter_types";

const SUGGEST: &str = "
SELECT name FROM (
  SELECT min(function_name) AS name, max(jaro_winkler_similarity(lower(function_name), lower(?))) AS score
  FROM duckdb_functions()
  WHERE database_name ILIKE ? AND schema_name ILIKE ?
  GROUP BY lower(function_name)
)
WHERE score >= 0.7 ORDER BY score DESC, name LIMIT 5";

fn lookup(shell: &mut Shell, sql: &str, args: [&ByteString; 3]) -> Result<MaterializedResult> {
    let conn = shell.conn()?;
    let prepared = conn.prepare(sql)?;
    let mut params: CaseInsensitiveMap<Value> = CaseInsensitiveMap::default();
    for (i, value) in args.iter().enumerate() {
        params.insert((i + 1).to_string(), Value::try_varchar(value.as_bytes())?);
    }
    match conn.execute_prepared(&prepared, &params, Streaming::Off)? {
        QueryResult::Materialized(result) => Ok(result),
        QueryResult::Stream(stream) => conn.materialize(&stream),
    }
}

fn text(value: &Value) -> Result<String> {
    if value.is_null() {
        Ok(String::new())
    } else {
        value.to_varchar()
    }
}

fn list(value: &Value) -> Result<Vec<String>> {
    value.children().unwrap_or_default().iter().map(text).collect()
}

struct Entry {
    name: String,
    path: String,
    kind: String,
    overloads: Vec<Overload>,
}

struct Overload {
    signature: String,
    description: String,
    examples: Vec<String>,
}

fn entries(rows: &MaterializedResult) -> Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = Vec::new();
    for r in 0..rows.row_count() {
        let field = |i| text(&rows.value(i, r));
        let name = field(0)?;
        let kind = format!("{} function", field(1)?.replace('_', " "));
        let path = format!("{}.{}", field(8)?, field(9)?);
        let ret = field(2)?;
        let names = list(&rows.value(3, r))?;
        let types = list(&rows.value(4, r))?;
        let varargs = field(5)?;
        let mut args = Vec::new();
        for (i, ty) in types.iter().enumerate() {
            let mut arg = names
                .get(i)
                .filter(|name| !name.is_empty())
                .cloned()
                .unwrap_or_else(|| format!("col{i}"));
            if !ty.is_empty() {
                let _ = write!(arg, " {ty}");
            }
            args.push(arg);
        }
        if !varargs.is_empty() {
            args.push(format!("{varargs}..."));
        }
        let mut signature = format!("{name}({})", args.join(", "));
        if !ret.is_empty() {
            let _ = write!(signature, " -> {ret}");
        }
        let overload = Overload {
            signature,
            description: field(6)?,
            examples: list(&rows.value(7, r))?,
        };
        if let Some(entry) = entries.last_mut()
            && entry.name == name
            && entry.kind == kind
            && entry.path == path
        {
            entry.overloads.push(overload);
        } else {
            entries.push(Entry {
                name,
                path,
                kind,
                overloads: vec![overload],
            });
        }
    }
    Ok(entries)
}

fn references(numbers: &[usize]) -> String {
    let mut pieces = Vec::new();
    let mut i = 0;
    while i < numbers.len() {
        let start = i;
        i += 1;
        while i < numbers.len() && numbers[i] == numbers[i - 1] + 1 {
            i += 1;
        }
        if i - start > 5 {
            pieces.push(format!("{}-{}.", numbers[start], numbers[i - 1]));
        } else {
            pieces.extend(numbers[start..i].iter().map(|n| format!("{n}.")));
        }
    }
    pieces.join(" ")
}

/// Preserve the first appearance of each distinct description or example list.
fn groups<'a>(entries: &'a [Overload], examples: bool) -> Vec<(&'a [String], Vec<usize>)> {
    let mut groups: Vec<(&[String], Vec<usize>)> = Vec::new();
    for (i, item) in entries.iter().enumerate() {
        let content = if examples {
            item.examples.as_slice()
        } else if item.description.is_empty() {
            continue;
        } else {
            std::slice::from_ref(&item.description)
        };
        if content.is_empty() {
            continue;
        }
        if let Some((_, indexes)) = groups.iter_mut().find(|(key, _)| *key == content) {
            indexes.push(i + 1);
        } else {
            groups.push((content, vec![i + 1]));
        }
    }
    groups
}

fn body(page: &mut String, content: &str, width: usize, marker: Option<usize>, example: bool, color: bool) {
    let mut prefix = marker.map_or_else(|| "        ".to_owned(), |n| format!("    {n}.  "));
    for line in content.lines() {
        let mut used = prefix.len();
        page.push_str(&prefix);
        if example {
            if color {
                let tokens = crate::linenoise::highlighting::tokenize(line.as_bytes(), false);
                let bytes =
                    crate::linenoise::highlighting::highlight_text(line.as_bytes(), 0, line.len(), &tokens);
                page.push_str(&String::from_utf8_lossy(&bytes));
            } else {
                page.push_str(line);
            }
        } else {
            for (i, word) in line.split_whitespace().enumerate() {
                let len = word.width();
                if i > 0 && used + 1 + len > width {
                    page.push_str("\n        ");
                    used = 8;
                } else if i > 0 {
                    page.push(' ');
                    used += 1;
                }
                page.push_str(word);
                used += len;
            }
        }
        page.push('\n');
        prefix = "        ".to_owned();
    }
    page.push('\n');
}

fn render(state: &ShellState, entries: &[Entry]) -> String {
    let width = state.max_render_width().clamp(40, 98);
    let available = width - 2;
    let color = state.stdin_is_interactive && state.stdout_is_console && highlight::is_enabled();
    let title = |label: &str| {
        if !color {
            return label.to_owned();
        }
        let fg = if state.highlight_mode.get() == HighlightMode::LightMode {
            PrintColor::from_code(0)
        } else {
            PrintColor::from_code(7)
        };
        format!(
            "{}{label}{}",
            highlight::terminal_code(fg, PrintIntensity::Bold),
            highlight::RESET_TERMINAL_CODE
        )
    };
    let mut page = String::new();
    for (index, entry) in entries.iter().enumerate() {
        let count = if entries.len() > 1 {
            format!(" {} / {} ", index + 1, entries.len())
        } else {
            String::new()
        };
        let left = (available - count.len()) / 2;
        let _ = writeln!(
            page,
            "  {}{count}{}",
            "─".repeat(left),
            "─".repeat(available - left - count.len())
        );
        let center = available.saturating_sub(entry.name.width()) / 2;
        let right = available.saturating_sub(entry.kind.width());
        if entry.path.width() + 4 <= center && center + entry.name.width() + 4 <= right {
            let _ = writeln!(
                page,
                "  {}{}{}{}{}\n",
                entry.path,
                " ".repeat(center - entry.path.width()),
                title(&entry.name),
                " ".repeat(right - center - entry.name.width()),
                entry.kind
            );
        } else {
            for line in [&entry.path, &entry.name, &entry.kind] {
                let _ = writeln!(
                    page,
                    "  {}{}",
                    " ".repeat(available.saturating_sub(line.width()) / 2),
                    line
                );
            }
            page.push('\n');
        }
        let descriptions = groups(&entry.overloads, false);
        let examples = groups(&entry.overloads, true);
        let needs_numbers = |groups: &[(&[String], Vec<usize>)]| {
            !groups.is_empty() && (groups.len() != 1 || groups[0].1.len() != entry.overloads.len())
        };
        let numbered =
            entry.overloads.len() > 1 && (needs_numbers(&descriptions) || needs_numbers(&examples));
        let _ = writeln!(page, "  {}\n", title("SIGNATURE"));
        for (i, item) in entry.overloads.iter().enumerate() {
            body(
                &mut page,
                &item.signature,
                width,
                numbered.then_some(i + 1),
                false,
                color,
            );
        }
        for (heading, groups, example) in [("DESCRIPTION", descriptions, false), ("EXAMPLES", examples, true)]
        {
            if groups.is_empty() {
                continue;
            }
            let _ = writeln!(page, "  {}\n", title(heading));
            let refs = needs_numbers(&groups);
            for (content, numbers) in groups {
                if refs && numbers.len() > 1 {
                    let _ = writeln!(page, "    {}\n", references(&numbers));
                }
                for (i, part) in content.iter().enumerate() {
                    let marker = (refs && numbers.len() == 1 && i == 0).then_some(numbers[0]);
                    body(&mut page, part, width, marker, example, color);
                }
            }
        }
    }
    page
}

pub fn display<S: AsRef<[u8]>>(shell: &mut Shell, args: &[S]) -> Result<MetadataResult> {
    let [_, input] = args else {
        return Ok(MetadataResult::PrintUsage);
    };
    let input = input.as_ref();
    let parsed = parse_qualified_name_components(input);
    let any = ByteString::from("%");
    let (database, schema, name) = match parsed.as_deref() {
        Ok([name]) => (&any, &any, name),
        Ok([schema, name]) => (&any, schema, name),
        Ok([database, schema, name]) => (database, schema, name),
        _ => {
            shell.state.print_err(roastedduck_common::byte_format!(
                "'{input}' is not a valid function name - expected NAME, SCHEMA.NAME or DATABASE.SCHEMA.NAME\n"
            ));
            return Ok(MetadataResult::Fail);
        }
    };
    let items = entries(&lookup(shell, LOOKUP, [database, schema, name])?)?;
    if items.is_empty() {
        shell.state.print_err(roastedduck_common::byte_format!(
            "No function matches '{input}'\n"
        ));
        if let Ok(rows) = lookup(shell, SUGGEST, [name, database, schema])
            && rows.row_count() > 0
        {
            shell.state.print_err("\nDid you mean:\n");
            for r in 0..rows.row_count() {
                shell.state.print_err(format!("\t{}\n", text(&rows.value(0, r))?));
            }
        }
        return Ok(MetadataResult::Success);
    }
    shell.state.detect_dark_light_mode();
    let page = render(&shell.state, &items);
    let pager = shell.state.should_use_pager_for_lines(page.lines().count()) && shell.state.setup_pager();
    shell.state.print(page);
    if pager {
        shell.state.finish_pager();
    }
    Ok(MetadataResult::Success)
}

pub fn command(shell: &mut Shell, args: &[ByteString]) -> MetadataResult {
    shell.state.read_stdin = false;
    display(shell, args).unwrap_or_else(|error| {
        shell.print_database_error(error.to_bytes());
        MetadataResult::Fail
    })
}
