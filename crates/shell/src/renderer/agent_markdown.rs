//! Streaming compact Markdown for the CLI's agent mode.
use std::collections::VecDeque;

use roastedduck_common::hash::{hash_bytes, murmur_hash64};

use super::{
    Connection, LogicalTypeId, PagerMode, PrintStream, RendererSettings, RenderingQueryResult, Result,
    ResultSource, ShellRenderer, ShellState, SuccessState, interrupt,
};

const NULL_HASH: u64 = 0x9e37_79b9_7f4a_7c15;
const LOOKAHEAD: usize = 100_000;
const SAMPLE: usize = 20;

#[derive(Debug)]
pub(super) struct AgentMarkdown {
    settings: RendererSettings,
    rows: usize,
    bytes: usize,
    cell: usize,
}

/// Truncate at UTF-8 character boundaries before escaping pipes. As in the
/// native shell, raw names can contain non-UTF-8 bytes.
fn cell(out: &mut Vec<u8>, input: &[u8], limit: usize) {
    let mut chars = 0;
    let mut cut = input.len();
    if limit > 0 {
        for (i, &byte) in input.iter().enumerate() {
            if byte & 0xc0 != 0x80 {
                if chars == limit {
                    cut = i;
                }
                chars += 1;
            }
        }
    }
    for &byte in &input[..cut] {
        if byte == b'|' {
            out.push(b'\\');
        }
        out.push(byte);
    }
    if cut < input.len() {
        out.extend_from_slice(format!("…(+{} chars)", chars - limit).as_bytes());
    }
}

impl AgentMarkdown {
    pub(super) fn new(state: &ShellState) -> Self {
        Self {
            settings: RendererSettings::new(state),
            rows: state.max_rows,
            bytes: state.agent.max_bytes,
            cell: state.agent.max_cell,
        }
    }

    fn header(&self, result: &RenderingQueryResult, out: &mut dyn PrintStream) {
        let mut line = b"| ".to_vec();
        let meta = &result.metadata;
        for (i, (name, ty)) in meta.column_names.iter().zip(&meta.types).enumerate() {
            if i > 0 {
                line.extend_from_slice(b" | ");
            }
            cell(&mut line, name, self.cell);
            line.push(b':');
            if ty.id() == LogicalTypeId::SqlNull {
                line.extend_from_slice(b"NULL");
            } else {
                line.extend_from_slice(ty.to_string().as_bytes());
            }
        }
        line.extend_from_slice(b" |\n");
        for _ in &meta.types {
            line.extend_from_slice(b"|---");
        }
        if !meta.types.is_empty() {
            line.push(b'|');
        }
        line.push(b'\n');
        out.print_bytes(&line);
    }
}

impl ShellRenderer for AgentMarkdown {
    fn settings(&self) -> &RendererSettings {
        &self.settings
    }
    fn settings_mut(&mut self) -> &mut RendererSettings {
        &mut self.settings
    }
    fn require_materialized_result(&self) -> bool {
        false
    }
    pager_only_when_on!();

    fn remove_render_limits(&mut self) {
        self.rows = usize::MAX;
        self.bytes = 0;
        self.cell = 0;
    }

    fn render_query_result(
        &mut self,
        out: &mut dyn PrintStream,
        _state: &mut ShellState,
        result: &mut RenderingQueryResult,
        conn: &mut Connection,
    ) -> Result<SuccessState> {
        self.header(result, out);
        let mut head = Vec::new();
        let mut used = 0;
        let tail_limit = SAMPLE.min(self.rows / 2);
        let mut tail = VecDeque::with_capacity(tail_limit);
        let mut hint = None;
        let mut hash = 0u64;
        let mut count = 0usize;
        // Consume each chunk once. A stream error must propagate before we
        // print rows or claim a complete count and hash.
        let complete = 'chunks: loop {
            let chunk = match &result.source {
                ResultSource::Materialized(scanned) => scanned.fetch()?,
                ResultSource::Stream(stream) => conn.fetch(stream)?,
            };
            let Some(chunk) = chunk else {
                break true;
            };
            let chunk = self.convert_chunk(conn, &chunk)?;
            for row in 0..chunk.len {
                if interrupt::seen_interrupt() {
                    out.print("Interrupt\n");
                    return Ok(SuccessState::Failure);
                }
                let mut line = b"| ".to_vec();
                let mut row_hash = 0;
                for (i, column) in chunk.columns.iter().enumerate() {
                    if i > 0 {
                        line.extend_from_slice(b" | ");
                    }
                    let value_hash = if let Some(value) = &column[row] {
                        cell(&mut line, value.as_bytes(), self.cell);
                        hash_bytes(value.as_bytes())
                    } else {
                        line.extend_from_slice(self.null_value());
                        NULL_HASH
                    };
                    row_hash = murmur_hash64(row_hash ^ value_hash);
                }
                line.extend_from_slice(b" |\n");
                count += 1;
                hash = hash.wrapping_add(row_hash);
                if hint.is_none() {
                    if head.len() >= self.rows {
                        hint = Some(".maxrows -1 for all");
                    } else if self.bytes > 0 && used >= self.bytes && !head.is_empty() {
                        hint = Some(".maxbytes 0 for all");
                    } else {
                        used += line.len();
                        head.push(line.clone());
                    }
                }
                if tail_limit != 0 {
                    if tail.len() == tail_limit {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
                if hint.is_some() && count - head.len() > LOOKAHEAD {
                    // The last chunk has already been fetched, including the
                    // rows after this iterator position.
                    count += chunk.len - row - 1;
                    if let ResultSource::Stream(stream) = &result.source {
                        conn.close_query(stream.id());
                    }
                    break 'chunks false;
                }
            }
        };
        let hint = if let Some(hint) = hint {
            hint
        } else {
            for line in &head {
                out.print_bytes(line);
            }
            if count == 0 || count >= 10 {
                out.print(&format!("{count} rows, hash {hash:016x}\n"));
            }
            return Ok(SuccessState::Success);
        };
        let mut first = 0;
        used = 0;
        for line in head.iter().take(SAMPLE.min(self.rows - tail_limit)) {
            if self.bytes > 0 && first > 0 && used + line.len() > self.bytes / 2 {
                break;
            }
            out.print_bytes(line);
            used += line.len();
            first += 1;
        }
        if !complete {
            out.print(&format!(
                "first {first} of at least {count} rows (query stopped early; {hint})\n"
            ));
            return Ok(SuccessState::Success);
        }
        let mut last = 0;
        used = 0;
        for line in tail.iter().rev().take(count - first) {
            if self.bytes > 0 && used + line.len() > self.bytes / 2 {
                break;
            }
            used += line.len();
            last += 1;
        }
        let omitted = count - first - last;
        if last > 0 {
            if omitted > 0 {
                out.print(&format!("| … {omitted} rows omitted … |\n"));
            }
            for line in tail.iter().skip(tail.len() - last) {
                out.print_bytes(line);
            }
        }
        if omitted > 0 {
            let suffix = if last > 0 {
                format!(" and last {last}")
            } else {
                String::new()
            };
            out.print(&format!(
                "first {first}{suffix} of {count} rows ({hint}), hash {hash:016x}\n"
            ));
        } else if count == 0 || count >= 10 {
            out.print(&format!("{count} rows, hash {hash:016x}\n"));
        }
        Ok(SuccessState::Success)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_count_codepoints_before_escaping_pipes() {
        let mut bytes = Vec::new();
        cell(&mut bytes, "a|ש🍀xyz".as_bytes(), 4);
        assert_eq!(bytes, "a\\|ש🍀…(+3 chars)".as_bytes());
        bytes.clear();
        cell(&mut bytes, b"no|cut", 0);
        assert_eq!(bytes, b"no\\|cut");
    }
}
