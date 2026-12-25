//! DuckDB 2.0.1's `Path` (`src/common/path.cpp`): a parsed, normalized file path or URI path
//! (`scheme://authority/segments`), as `path_join` and the file system join and normalize
//! them. Only the non-Windows forms are ported (no drives, no UNC prefixes).

use crate::{Error, Result};

/// `IsPathSeparator`: both separator kinds.
fn is_separator(c: u8) -> bool {
    c == b'/' || c == b'\\'
}

/// `MaybeAppendSegment`: appends normal segments, skips `.`, and lets `..` consume the
/// previous segment.
fn maybe_append_segment(segments: &mut Vec<Vec<u8>>, segment: &[u8]) {
    if segment.is_empty() || segment == b"." {
        return;
    }
    if segment == b".." && segments.last().is_some_and(|last| last != b"..") {
        segments.pop();
    } else {
        segments.push(segment.to_vec());
    }
}

/// `SegmentAndNormalizePath`.
fn segment_and_normalize(path: &[u8], segments: &mut Vec<Vec<u8>>) {
    let mut previous = 0;
    for (pos, &c) in path.iter().enumerate() {
        if is_separator(c) {
            maybe_append_segment(segments, &path[previous..pos]);
            previous = pos + 1;
        }
    }
    maybe_append_segment(segments, &path[previous..]);
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// A parsed path (DuckDB's `Path`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Path {
    scheme: Vec<u8>,
    authority: Vec<u8>,
    anchor: Vec<u8>,
    segments: Vec<Vec<u8>>,
    separator: u8,
    has_trailing_separator: bool,
    is_absolute: bool,
}

impl Default for Path {
    fn default() -> Self {
        Self {
            scheme: Vec::new(),
            authority: Vec::new(),
            anchor: Vec::new(),
            segments: Vec::new(),
            separator: b'/',
            has_trailing_separator: false,
            is_absolute: false,
        }
    }
}

impl Path {
    /// `Path::FromString`.
    pub fn from_string(raw: &[u8]) -> Result<Self> {
        let mut parsed = Self::default();
        let first_slash = raw.iter().position(|&c| c == b'/');
        let scheme_pos = find(raw, b"://");
        parsed.separator = first_slash.map_or(b'/', |pos| raw[pos]);
        let path_offset = if raw.starts_with(b"file:/") {
            Self::parse_file_schemes(raw, &mut parsed)?
        } else if let Some(scheme_pos) = scheme_pos
            && scheme_pos > 1
            && first_slash.is_none_or(|slash| scheme_pos < slash)
        {
            Self::parse_uri_scheme(raw, &mut parsed)
        } else {
            Self::parse_file_path_tail(raw, 0, &mut parsed)
        };
        parsed.normalize_segments(raw, path_offset);
        if raw.last().is_some_and(|&c| is_separator(c)) {
            parsed.has_trailing_separator = true;
        }
        Ok(parsed)
    }

    /// `Path::ToString`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut result = [self.scheme.as_slice(), &self.authority, &self.anchor].concat();
        for (i, segment) in self.segments.iter().enumerate() {
            if i > 0 {
                result.push(self.separator);
            }
            result.extend_from_slice(segment);
        }
        if self.has_trailing_separator && !self.segments.is_empty() {
            result.push(self.separator);
        }
        if result.is_empty() {
            result.push(b'.');
        }
        result
    }

    pub fn is_absolute(&self) -> bool {
        self.is_absolute
    }

    /// `Path::IsLocal`.
    pub fn is_local(&self) -> bool {
        !self.is_absolute || self.scheme.is_empty() || self.scheme.starts_with(b"file:")
    }

    /// `Path::Join`: a relative `rhs` is appended (resolving `..`, never above the root of
    /// an absolute path); an absolute one must extend this path.
    pub fn join(&self, rhs: &Self) -> Result<Self> {
        let mut lhs = self.clone();
        let auth_is_eq = lhs.authority == rhs.authority;
        let seg_prefix = rhs.segments.len() >= lhs.segments.len()
            && lhs.segments.iter().zip(&rhs.segments).all(|(a, b)| a == b);
        if !rhs.is_absolute {
            let mut result: Vec<Vec<u8>> = Vec::with_capacity(lhs.segments.len() + rhs.segments.len());
            for segment in lhs.segments.drain(..).chain(rhs.segments.iter().cloned()) {
                if segment == b".." && result.last().is_some_and(|last| last != b"..") {
                    result.pop();
                } else {
                    result.push(segment);
                }
            }
            if lhs.is_absolute {
                let leading = result.iter().take_while(|segment| *segment == b"..").count();
                result.drain(..leading);
            }
            lhs.segments = result;
        } else if auth_is_eq && seg_prefix && lhs.scheme == rhs.scheme && lhs.anchor == rhs.anchor {
            if lhs.segments.len() < rhs.segments.len() {
                lhs.segments.clone_from(&rhs.segments);
            }
        } else {
            return Err(Error::invalid_input(crate::byte_format!(
                "Path: cannot join incompatible paths: \"{}\" onto \"{}\"",
                crate::ByteString::from(rhs.to_bytes()),
                crate::ByteString::from(self.to_bytes())
            )));
        }
        lhs.has_trailing_separator = rhs.has_trailing_separator;
        Ok(lhs)
    }

    /// `Path::Join(const string &)`.
    pub fn join_str(&self, rhs: &[u8]) -> Result<Self> {
        self.join(&Self::from_string(rhs)?)
    }

    /// `Path::NormalizeSegments`.
    fn normalize_segments(&mut self, raw: &[u8], path_offset: usize) {
        if self.scheme.first().is_some_and(|&c| !is_separator(c)) {
            self.scheme.make_ascii_lowercase();
        }
        if !self.anchor.is_empty() {
            let mut normal = Vec::new();
            if is_separator(self.anchor[0]) {
                normal.push(self.separator);
            }
            if let Some(&drive) = self.anchor.iter().find(|&&c| !is_separator(c)) {
                normal.push(drive.to_ascii_uppercase());
                normal.push(b':');
                if self.anchor.last().is_some_and(|&c| is_separator(c)) {
                    normal.push(self.separator);
                }
            }
            self.anchor = normal;
        }
        let mut raw_segments = Vec::new();
        segment_and_normalize(&raw[path_offset..], &mut raw_segments);
        self.segments.clear();
        for segment in raw_segments {
            // Leading ".." of absolute paths are dropped (nothing is above the root).
            if self.is_absolute && self.segments.is_empty() && segment == b".." {
                continue;
            }
            self.segments.push(segment);
        }
    }

    /// `Path::ParseURIScheme`: `proto://authority/path`; URI paths are absolute.
    fn parse_uri_scheme(input: &[u8], parsed: &mut Self) -> usize {
        parsed.is_absolute = true;
        let auth_begin = find(input, b"://").map_or(0, |pos| pos + 3);
        parsed.scheme = input[..auth_begin].to_vec();
        let path_begin = input[auth_begin..]
            .iter()
            .position(|&c| c == b'/')
            .map(|pos| pos + auth_begin);
        parsed.authority = input[auth_begin..path_begin.unwrap_or(input.len())].to_vec();
        parsed.anchor = b"/".to_vec();
        path_begin.map_or(input.len(), |pos| pos + 1)
    }

    /// `Path::ParseFilePathTail`: the root of an absolute local path.
    fn parse_file_path_tail(input: &[u8], start: usize, parsed: &mut Self) -> usize {
        let mut pos = start;
        if input.len() > pos && is_separator(input[pos]) {
            parsed.anchor.push(parsed.separator);
            parsed.is_absolute = true;
            pos += 1;
        }
        pos
    }

    /// `Path::ParseFileSchemes`: `file:/path`, `file:///path` and `file://localhost/path`.
    fn parse_file_schemes(input: &[u8], parsed: &mut Self) -> Result<usize> {
        parsed.is_absolute = true;
        let path_begin = if input.len() >= 8 && input[6] == b'/' && input[7] == b'/' {
            parsed.scheme = b"file://".to_vec();
            parsed.anchor = b"/".to_vec();
            8
        } else if input.len() >= 7 && input[6] == b'/' {
            let path_begin = Self::parse_uri_scheme(input, parsed);
            if !parsed.authority.eq_ignore_ascii_case(b"localhost") {
                return Err(Error::invalid_input(crate::byte_format!(
                    "Path: file:// scheme only supports localhost authority, got: {}",
                    crate::ByteString::from(parsed.authority.clone())
                )));
            }
            path_begin
        } else {
            parsed.scheme = b"file:".to_vec();
            parsed.anchor = b"/".to_vec();
            6
        };
        Ok(Self::parse_file_path_tail(input, path_begin, parsed))
    }
}

/// `FileSystem::JoinPath`: `b` joined onto `a` as normalized [`Path`]s. A remote URL's
/// `?query` suffix (an object version, an SSE-C key, ...) stays at the very end.
pub fn join_path(a: &[u8], b: &[u8]) -> Result<Vec<u8>> {
    if let Some(scheme) = find(a, b"://")
        && let Some(query) = a[scheme + 3..].iter().position(|&c| c == b'?')
    {
        let query = scheme + 3 + query;
        let mut joined = Path::from_string(&a[..query])?.join_str(b)?.to_bytes();
        joined.extend_from_slice(&a[query..]);
        return Ok(joined);
    }
    Ok(Path::from_string(a)?.join_str(b)?.to_bytes())
}

/// `Path::AddSuffixToPath`: `path` with `suffix`, before the `?` of a URL's parameters. The
/// `?` of a long Windows path (`\\\\?\\`) is not one.
pub fn with_suffix(path: &[u8], suffix: &str) -> crate::ByteString {
    let query = if path.starts_with(br"\\?\") {
        None
    } else {
        path.iter().position(|byte| *byte == b'?')
    };
    let (path, query) = path.split_at(query.unwrap_or(path.len()));
    crate::byte_format!("{path}{suffix}{query}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suffixes_go_before_the_query() {
        assert_eq!(with_suffix(b"a.db", ".wal"), "a.db.wal");
        assert_eq!(with_suffix(b"http://h/a.db?x=1?2", ".wal"), "http://h/a.db.wal?x=1?2");
        assert_eq!(with_suffix(br"\\?\C:\a.db", ".wal"), r"\\?\C:\a.db.wal");
    }

    #[test]
    fn join_path_keeps_the_query_last() {
        assert_eq!(join_path(b"dir/", b"data_0.csv").unwrap(), b"dir/data_0.csv");
        assert_eq!(join_path(b"./out", b"data_0.csv").unwrap(), b"out/data_0.csv");
        assert_eq!(
            join_path(b"s3://bucket/dir?versionId=1", b"f.parquet").unwrap(),
            b"s3://bucket/dir/f.parquet?versionId=1"
        );
    }

    fn join(parts: &[&str]) -> String {
        let mut path = Path::from_string(parts[0].as_bytes()).unwrap();
        for part in &parts[1..] {
            path = path.join_str(part.as_bytes()).unwrap();
        }
        String::from_utf8(path.to_bytes()).unwrap()
    }

    #[test]
    fn joins_like_duckdb() {
        assert_eq!(join(&["dir//subdir/", "./file"]), "dir/subdir/file");
        assert_eq!(join(&["dir/subdir", "../sibling"]), "dir/sibling");
        assert_eq!(join(&["dir///", "nested///child"]), "dir/nested/child");
        assert_eq!(join(&["dir/..", "../.."]), "../..");
        assert_eq!(join(&["/usr/local", "../.."]), "/");
        assert_eq!(join(&["/", "usr/local"]), "/usr/local");
        assert_eq!(join(&["file:/usr/local", "../bin"]), "file:/usr/bin");
        assert_eq!(join(&["s3://foo", "bar/baz"]), "s3://foo/bar/baz");
        assert_eq!(join(&["s3://foo", ".."]), "s3://foo/");
        assert_eq!(join(&[""]), ".");
        assert!(
            Path::from_string(b"dir")
                .unwrap()
                .join_str(b"/abs/path")
                .is_err()
        );
        assert!(
            Path::from_string(b"s3://foo")
                .unwrap()
                .join_str(b"az://foo")
                .is_err()
        );
    }
}
