//! Paths of the Hugging Face hub, `hf://`: files over HTTP, and globs by walking the tree of a
//! repository.
use std::io::Read;
use std::sync::Arc;

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::registered_files::{FileHandle, FileSystem, OpenFlags};
use ureq::http::Method;

use crate::file::{self, Plain};
use crate::io_error;
use crate::parameters::Parameters;
use crate::request::{Request, Response, Session, status_error};
use crate::retry::Budget;

const ENDPOINT: &str = "https://huggingface.co";
pub const SECRET_RESOLVER_KEY: &str = "roastedduck.huggingface_secret_resolver";

pub trait ResolveSecret: std::fmt::Debug + Send + Sync {
    fn token(&self, path: &str) -> Result<Option<String>>;
}
#[derive(Debug)]
pub struct SecretResolver(pub Arc<dyn ResolveSecret>);

/// A parsed `hf://` URL.
#[derive(Debug, PartialEq, Eq)]
struct Parsed<'a> {
    /// `datasets`, `spaces` or `buckets`.
    kind: &'a str,
    repository: &'a str,
    /// `None` for a bucket, which has no revisions.
    revision: Option<&'a str>,
    /// The rest, from its slash on.
    path: &'a str,
}

impl<'a> Parsed<'a> {
    fn parse(url: &'a str) -> Result<Self> {
        let malformed = || {
            io_error(format!(
                "Failed to parse '{url}'. Please format url like: 'hf://datasets/my-username/my-dataset/path/to/file.parquet'"
            ))
        };
        let rest = url
            .strip_prefix("hf://")
            .ok_or_else(|| Error::internal("Not an hf url"))?;
        let (kind, rest) = rest.split_once('/').ok_or_else(malformed)?;
        if !matches!(kind, "datasets" | "spaces" | "buckets") {
            return Err(io_error(format!(
                "Failed to parse: '{url}'. Currently DuckDB only supports querying datasets, spaces, or buckets, so the url should start with 'hf://datasets', 'hf://spaces', or 'hf://buckets'"
            )));
        }
        let owner = rest.find('/').ok_or_else(malformed)? + 1;
        let end = owner + rest[owner..].find('/').ok_or_else(malformed)?;
        let (repository, path) = rest.split_at(end);
        let at = repository[owner..].find('@').map(|at| owner + at);
        let bucket = kind == "buckets";
        if bucket && at.is_some() {
            return Err(io_error(format!(
                "Hugging Face buckets do not support revisions: '{url}'"
            )));
        }
        Ok(Self {
            kind,
            repository: &repository[..at.unwrap_or(end)],
            revision: (!bucket).then(|| at.map_or("main", |at| &repository[at + 1..])),
            path,
        })
    }

    fn file_url(&self) -> String {
        let Self {
            kind,
            repository,
            path,
            ..
        } = self;
        let revision = self
            .revision
            .map_or_else(String::new, |revision| format!("/{revision}"));
        format!("{ENDPOINT}/{kind}/{repository}/resolve{revision}{path}")
    }

    /// The first page of what is in `directory`.
    fn tree_url(&self, directory: &str, limit: u64) -> String {
        let Self { kind, repository, .. } = self;
        let revision = self
            .revision
            .map_or_else(String::new, |revision| format!("/{revision}"));
        let mut url = format!("{ENDPOINT}/api/{kind}/{repository}/tree{revision}{directory}");
        let mut separator = '?';
        if self.revision.is_none() {
            // The tree of a bucket is flat unless told otherwise.
            url.push_str("?recursive=false");
            separator = '&';
        }
        if limit > 0 {
            url.push(separator);
            url.push_str("limit=");
            url.push_str(&limit.to_string());
        }
        url
    }

    /// The URL of another file.
    fn url_of(&self, path: &str) -> String {
        let Self { kind, repository, .. } = self;
        match self.revision {
            None | Some("main") => format!("hf://{kind}/{repository}{path}"),
            Some(revision) => format!("hf://{kind}/{repository}@{revision}{path}"),
        }
    }
}

fn parameters_of(path: &str) -> Result<Parameters> {
    let mut parameters = Parameters::current(path)?;
    let token = roastedduck_function::file_system::opener()
        .and_then(|client| client.object_cache())
        .and_then(|cache| cache.get::<SecretResolver>(SECRET_RESOLVER_KEY))
        .map_or(Ok(None), |resolver| resolver.0.token(path))?;
    if let Some(token) = token {
        parameters.bearer_token = token;
    }
    Ok(parameters)
}

/// The URL of the next page in a `Link` header.
fn next_link(header: &str) -> Result<String> {
    for entry in header.split(',') {
        let parts: Vec<_> = entry.split(';').collect();
        if parts.len() != 2 {
            return Err(io_error(format!(
                "Unexpected link header for huggingface pagination: {header}"
            )));
        }
        if parts[1].trim() == "rel=\"next\"" {
            let url = parts[0].trim();
            if !url.starts_with('<') || !url.ends_with('>') {
                return Err(io_error(format!(
                    "Unexpected link header for huggingface pagination: {header}"
                )));
            }
            return Ok(url[1..url.len() - 1].into());
        }
    }
    Err(io_error(
        "Failed to parse Link header for paginated response, pagination support",
    ))
}

/// Reads the entries of a page of the tree, and leaves all but their type and path aside. The
/// hub writes no spaces into its JSON.
struct EntryReader<'a> {
    text: &'a [u8],
    position: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Tree {
    files: Vec<String>,
    directories: Vec<String>,
}

impl EntryReader<'_> {
    fn read(text: &[u8], tree: &mut Tree) -> Result<()> {
        let mut reader = EntryReader { text, position: 0 };
        while reader.consume_until(b'{') {
            reader.read_entry(tree)?;
        }
        Ok(())
    }

    fn consume_until(&mut self, byte: u8) -> bool {
        let found = self.text[self.position..].iter().position(|next| *next == byte);
        self.position = found.map_or(self.text.len(), |found| self.position + found + 1);
        found.is_some()
    }

    fn consume(&mut self, token: &str) -> bool {
        let found = self.text[self.position..].starts_with(token.as_bytes());
        if found {
            self.position += token.len();
        }
        found
    }

    fn read_entry(&mut self, tree: &mut Tree) -> Result<()> {
        let mut nested = 0;
        let mut directory = None;
        let mut path = None;
        while self.position < self.text.len() {
            if self.consume("{") {
                nested += 1;
            } else if self.consume("}") {
                if nested > 0 {
                    nested -= 1;
                    continue;
                }
                let (Some(directory), Some(path)) = (directory, path) else {
                    return Err(io_error("Failed to parse list result"));
                };
                let entries = if directory {
                    &mut tree.directories
                } else {
                    &mut tree.files
                };
                entries.push(format!("/{path}"));
                return Ok(());
            } else if nested > 0 {
                self.position += 1;
            } else if self.consume("\"type\":\"directory\"") {
                directory = Some(true);
            } else if self.consume("\"type\":\"file\"") {
                directory = Some(false);
            } else if self.consume("\"path\":\"") {
                path = Some(self.read_string()?);
            } else {
                self.position += 1;
            }
        }
        Ok(())
    }

    /// The rest of a string. Only quotes and backslashes are expected to be escaped.
    fn read_string(&mut self) -> Result<String> {
        let mut result = Vec::new();
        while let Some(&byte) = self.text.get(self.position) {
            self.position += 1;
            match (byte, self.text.get(self.position)) {
                (b'"', _) => break,
                (b'\\', Some(&escaped @ (b'"' | b'\\'))) => {
                    result.push(escaped);
                    self.position += 1;
                }
                _ => result.push(byte),
            }
        }
        String::from_utf8(result).map_err(io_error)
    }
}

/// Lists directories, page by page.
struct Lister<'a> {
    session: Session,
    parameters: Parameters,
    /// The path that access is granted for.
    path: &'a str,
}

impl Lister<'_> {
    /// The body of the page at `url`, and the URL of the next one.
    fn page(&self, url: &str) -> Result<(Vec<u8>, Option<String>)> {
        let fragment = url.strip_prefix(ENDPOINT).unwrap_or(url);
        let slash = if fragment.starts_with('/') { "" } else { "/" };
        let mut headers = Vec::new();
        self.parameters.configure(&mut headers);
        let request = Request {
            method: Method::GET,
            url: &format!("{ENDPOINT}{slash}{fragment}"),
            access: Some(self.path),
            headers,
            body: &[],
        };
        let failure = |response: &Response| status_error(response, &Method::GET, "listing", url, "");
        let mut content = Vec::new();
        let mut receive = |response: &Response, body: &mut dyn Read| {
            if response.status >= 400 {
                return Err(failure(response));
            }
            content.clear();
            body.read_to_end(&mut content).map(drop).map_err(io_error)
        };
        let mut budget = Budget::new(self.parameters.retry);
        let response = self
            .session
            .send(&self.parameters, &request, &mut budget, Some(&mut receive))?
            .or_error()?;
        if response.status != 200 {
            return Err(failure(&response));
        }
        let link = response.header("link").filter(|link| !link.is_empty());
        let next = link.map(next_link).transpose()?;
        Ok((content, next))
    }
}

fn components(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|component| !component.is_empty())
        .collect()
}

#[derive(Debug, Default)]
pub struct HuggingFaceFileSystem;

impl HuggingFaceFileSystem {
    fn open_file(path: &[u8], buffered: bool) -> Result<Arc<dyn FileHandle>> {
        let path = std::str::from_utf8(path).map_err(io_error)?;
        let url = Parsed::parse(path)?.file_url();
        let service = Plain::new(path, url, parameters_of(path)?);
        file::open("HuggingFaceFileSystem", path, Arc::new(service), buffered)
    }
}

impl FileSystem for HuggingFaceFileSystem {
    fn name(&self) -> &'static str {
        "HuggingFaceFileSystem"
    }
    fn is_remote(&self) -> bool {
        true
    }
    fn handles(&self, path: &[u8]) -> bool {
        path.starts_with(b"hf://")
    }
    fn open(&self, path: &[u8], write: bool) -> Result<Arc<dyn FileHandle>> {
        if write {
            return Err(Error::not_implemented("Writing to HTTP files not implemented"));
        }
        Self::open_file(path, true)
    }
    fn open_read_direct(&self, path: &[u8]) -> Result<Arc<dyn FileHandle>> {
        Self::open_file(path, false)
    }
    fn open_with_flags(&self, path: &[u8], flags: OpenFlags) -> Result<Arc<dyn FileHandle>> {
        crate::open_with_flags(self, path, flags)
    }
    fn open_if_exists(&self, path: &[u8], flags: OpenFlags) -> Result<Option<Arc<dyn FileHandle>>> {
        crate::unless_missing(self.open_with_flags(path, flags))
    }
    fn glob(&self, path: &[u8]) -> Result<Vec<ByteString>> {
        let url = std::str::from_utf8(path).map_err(io_error)?;
        let parsed = Parsed::parse(url)?;
        let Some(wildcard) = parsed.path.find(['*', '[', '\\']) else {
            return Ok(vec![path.into()]);
        };
        let shared = parsed.path[..wildcard].rfind('/').unwrap_or(0);
        let lister = Lister {
            session: Session::current(),
            parameters: parameters_of(url)?,
            path: url,
        };
        let limit = roastedduck_function::file_system::opener()
            .and_then(|client| client.settings())
            .and_then(|settings| settings.current_setting("hf_max_per_page").ok())
            .and_then(|limit| limit.as_u64())
            .unwrap_or(0);
        let mut tree = Tree {
            directories: vec![parsed.path[..shared].to_owned()],
            ..Tree::default()
        };
        while let Some(directory) = tree.directories.pop() {
            let mut next = Some(parsed.tree_url(&directory, limit));
            while let Some(url) = next {
                let page;
                (page, next) = lister.page(&url)?;
                EntryReader::read(&page, &mut tree)?;
            }
        }
        let pattern = components(parsed.path);
        let matching = tree
            .files
            .iter()
            .filter(|file| crate::s3::path_matches(&components(file), &pattern, true));
        Ok(matching.map(|file| parsed.url_of(file).into()).collect())
    }
    fn is_file(&self, path: &[u8]) -> Result<bool> {
        Ok(self.open(path, false).is_ok())
    }
    fn is_dir(&self, _: &[u8]) -> Result<bool> {
        Ok(false)
    }
    fn mkdir(&self, _: &[u8]) -> Result<()> {
        Err(Error::not_implemented("HTTP directories are not supported"))
    }
    fn remove(&self, _: &[u8]) -> Result<()> {
        Err(Error::not_implemented("Removing HTTP files is not supported"))
    }
    fn rename(&self, _: &[u8], _: &[u8]) -> Result<()> {
        Err(Error::not_implemented("Moving HTTP files is not supported"))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn urls_name_a_repository_and_a_path() {
        let parsed = Parsed::parse("hf://datasets/me/data@v2/dir/a.parquet").unwrap();
        assert_eq!(
            parsed.file_url(),
            "https://huggingface.co/datasets/me/data/resolve/v2/dir/a.parquet"
        );
        assert_eq!(
            parsed.tree_url("/dir", 0),
            "https://huggingface.co/api/datasets/me/data/tree/v2/dir"
        );
        assert_eq!(parsed.url_of("/dir/b"), "hf://datasets/me/data@v2/dir/b");
        let parsed = Parsed::parse("hf://spaces/me/data/a@b.csv").unwrap();
        assert_eq!((parsed.revision, parsed.path), (Some("main"), "/a@b.csv"));
        assert_eq!(parsed.url_of("/c"), "hf://spaces/me/data/c");
    }

    #[test]
    fn buckets_have_no_revision() {
        let parsed = Parsed::parse("hf://buckets/me/data/dir/a.parquet").unwrap();
        assert_eq!(
            parsed.file_url(),
            "https://huggingface.co/buckets/me/data/resolve/dir/a.parquet"
        );
        assert_eq!(
            parsed.tree_url("/dir", 10),
            "https://huggingface.co/api/buckets/me/data/tree/dir?recursive=false&limit=10"
        );
        assert_eq!(
            Parsed::parse("hf://buckets/me/data@v2/a")
                .unwrap_err()
                .raw_message(),
            "Hugging Face buckets do not support revisions: 'hf://buckets/me/data@v2/a'"
        );
    }

    #[test]
    fn pages_are_read_past_what_is_nested() {
        let mut tree = Tree::default();
        let page =
            br#"[{"type":"file","path":"a \"b\\.csv","lfs":{"path":"x"}},{"type":"directory","path":"dir"}]"#;
        EntryReader::read(page, &mut tree).unwrap();
        assert_eq!(tree.files, [r#"/a "b\.csv"#]);
        assert_eq!(tree.directories, ["/dir"]);
        assert!(EntryReader::read(br#"[{"path":"a"}]"#, &mut tree).is_err());
    }
}
