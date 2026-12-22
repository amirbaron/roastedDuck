//! Globs on S3 (`S3GlobResult`): pages of keys, or directory by directory with several requests
//! at a time.
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::registered_files::GlobResult;
use roastedduck_types::Timestamp;

use super::auth::{Auth, Reading};
use super::provider::version_parameter;
use super::request::{Call, Operation, Requester};
use super::settings::LEGACY_URL_HINT;
use super::url::{self, ObjectUrl};
use super::{path_matches, setting, xml};
use crate::metadata_cache::{Cache, Entry};
use crate::{io_error, logging};

fn components(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|component| !component.is_empty())
        .collect()
}

#[derive(Debug)]
struct File {
    key: String,
    /// What the listing says about it, if that is all one needs to open it.
    entry: Option<Entry>,
}

/// A directory still to be listed.
#[derive(Debug)]
struct Directory {
    prefix: String,
    continuation: String,
    /// A page that was asked for ahead of its turn.
    page: Option<Result<Page>>,
    /// Whether the page was asked for again after the server had throttled it.
    repeated: bool,
}

#[derive(Debug)]
enum Item {
    File(File),
    Directory(Directory),
}

impl Item {
    fn key(&self) -> &str {
        match self {
            Self::File(file) => &file.key,
            Self::Directory(directory) => &directory.prefix,
        }
    }
}

#[derive(Debug)]
struct Page {
    listing: xml::Listing,
    /// Whether the server refused the first attempts.
    throttled: bool,
}

impl Page {
    fn files(&self) -> Result<Vec<File>> {
        let malformed = |object: &xml::Object, error: &Error| {
            io_error(format!(
                "Malformed S3 list response for key \"{}\": {error}",
                object.key
            ))
        };
        let read = |object: &xml::Object| -> Result<Option<File>> {
            let key = url::decode(&object.key)?;
            if key.is_empty() || key.ends_with('/') {
                return Ok(None);
            }
            let modified = match object.last_modified.as_str() {
                "" => None,
                text => Some(modification_time(text)?),
            };
            let size = match object.size.as_str() {
                "" => None,
                text => Some(text.trim().parse().map_err(|_| {
                    Error::conversion(format!("Could not convert string '{text}' to UINT64"))
                })?),
            };
            let entry = modified.zip(size).filter(|_| !object.etag.is_empty());
            Ok(Some(File {
                key,
                entry: entry.map(|(modified, size)| Entry {
                    size,
                    modified,
                    etag: object.etag.clone(),
                    ..Entry::default()
                }),
            }))
        };
        let objects = self.listing.objects.iter();
        objects
            .filter_map(|object| {
                read(object)
                    .map_err(|error| malformed(object, &error))
                    .transpose()
            })
            .collect()
    }
}

/// Microseconds since the epoch.
fn modification_time(text: &str) -> Result<i64> {
    let parsed = Timestamp::parse(text.as_bytes(), true);
    parsed
        .map(|(time, _)| time.0)
        .map_err(|error| Error::conversion(error.message(text.as_bytes())))
}

/// Which pages the top level is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Strategy {
    Unknown,
    /// All keys.
    Flat,
    /// The files of one directory at a time.
    Hierarchical,
}

/// Several requests at a time: more of them as long as the server keeps up.
#[derive(Debug)]
struct Window {
    size: usize,
    most: usize,
}

impl Window {
    /// Notes how the last requests went. Returns the size before if it shrank.
    fn adapt(&mut self, throttled: bool) -> Option<usize> {
        let previous = self.size;
        self.size = if throttled {
            (previous / 2).max(1)
        } else {
            (previous + 1).min(self.most)
        };
        (self.size < previous).then_some(previous)
    }
}

#[derive(Debug)]
pub(super) struct S3Glob {
    requester: Requester,
    pattern: String,
    url: ObjectUrl,
    /// What precedes the first wildcard, and its key.
    shared: String,
    shared_key: String,
    continuation: String,
    /// What was found and not yet returned, the next item last.
    items: Vec<Item>,
    /// How many directories have a page.
    fetched: usize,
    window: Window,
    strategy: Strategy,
    finished: bool,
}

fn is_throttled(error: &Error) -> bool {
    error
        .extra_info()
        .iter()
        .any(|(name, value)| *name == "status_code" && matches!(*value, b"429" | b"503"))
}

impl S3Glob {
    /// `None` when `pattern` names a file.
    pub(super) fn new(pattern: &str, reading: Reading) -> Result<Option<Self>> {
        let auth = Auth::resolve(pattern, reading)?;
        if auth.url.compatibility {
            return Ok(None);
        }
        let url = ObjectUrl::parse(pattern, &auth)?;
        let display = url::display(pattern, &auth);
        let Some(wildcard) = display.find(['*', '[', '\\']) else {
            return Ok(None);
        };
        if let Some(version) = &url.version {
            return Err(Error::not_implemented(format!(
                "The {} parameter cannot be used with glob patterns",
                version_parameter(version)
            )));
        }
        let shared = display[..wildcard].to_owned();
        let number =
            |name: &str, default: i64| setting(name).and_then(|value| value.as_i64()).unwrap_or(default);
        let threads = usize::try_from(number("async_threads", 0)).unwrap_or(0) + 1;
        let most = setting("s3_list_concurrency")
            .and_then(|value| value.as_u64())
            .unwrap_or(256);
        let most = threads.min(usize::try_from(most).unwrap_or(usize::MAX)).max(1);
        let recursive = super::flag("s3_allow_recursive_globbing", true);
        Ok(Some(Self {
            shared_key: ObjectUrl::parse(&shared, &auth)?.key,
            requester: Requester::new(pattern, auth)?,
            pattern: pattern.to_owned(),
            url,
            shared,
            continuation: String::new(),
            items: Vec::new(),
            fetched: 0,
            window: Window { size: most, most },
            strategy: if recursive {
                Strategy::Unknown
            } else {
                Strategy::Flat
            },
            finished: false,
        }))
    }

    /// Asks for a page of the keys that start with `prefix`.
    fn request(&self, url: &str, prefix: &str, continuation: &str, hierarchical: bool) -> Result<Page> {
        if let Some(client) = roastedduck_function::file_system::opener() {
            client.interrupt_check()?;
        }
        let mut call = Call::new(Operation::List, url);
        call.notice = Some("Ran S3 glob");
        if !continuation.is_empty() {
            call.query.push(("continuation-token", continuation.to_owned()));
        }
        if hierarchical {
            call.query.push(("delimiter", "/".into()));
        }
        call.query.push(("encoding-type", "url".into()));
        call.query.push(("list-type", "2".into()));
        call.query.push(("prefix", prefix.to_owned()));
        let mut listing = None;
        let answer = self
            .requester
            .run_checked(&call, None, |response| {
                listing = None;
                if response.status != 200 {
                    return true;
                }
                listing = xml::parse_listing(&response.body);
                listing.is_some()
            })?
            .or_error()?;
        if answer.response.status != 200 {
            return Err(answer.error());
        }
        let listing = listing.ok_or_else(|| {
            io_error(format!(
                "Malformed S3 list response for \"{}\"",
                answer.display_url
            ))
        })?;
        Ok(Page {
            listing,
            throttled: answer.throttled_retries > 0,
        })
    }

    fn list_top_level(&mut self) -> Result<()> {
        let request =
            |hierarchical| self.request(&self.shared, &self.shared_key, &self.continuation, hierarchical);
        let mut page = request(self.strategy == Strategy::Hierarchical)?;
        if self.strategy == Strategy::Unknown && !page.listing.continuation.is_empty() {
            if self.is_dense(&page.files()?) {
                page = request(true)?;
                self.strategy = Strategy::Hierarchical;
            } else {
                self.strategy = Strategy::Flat;
            }
        }
        self.continuation = std::mem::take(&mut page.listing.continuation);
        self.append(&page)
    }

    /// Whether there are so many files in each directory that going through the directories
    /// takes fewer requests, or requests that can be made at the same time.
    fn is_dense(&self, files: &[File]) -> bool {
        let directories: HashSet<_> = files
            .iter()
            .map(|file| file.key.rfind('/').map_or("", |slash| &file.key[..=slash]))
            .collect();
        directories.len() * 100 < files.len()
            || !files.is_empty() && directories.len() * 1000 <= files.len().saturating_mul(self.window.most)
    }

    /// Adds what a page has in the order of its keys, whatever of it can match.
    fn append(&mut self, page: &Page) -> Result<()> {
        let mut items: Vec<_> = page.files()?.into_iter().map(Item::File).collect();
        let pattern = components(&self.url.key);
        for prefix in &page.listing.prefixes {
            let prefix = url::decode(prefix)?;
            if path_matches(&components(&prefix), &pattern, false) {
                items.push(Item::Directory(Directory {
                    prefix,
                    continuation: String::new(),
                    page: None,
                    repeated: false,
                }));
            }
        }
        items.sort_by(|left, right| right.key().cmp(left.key()));
        self.items.append(&mut items);
        Ok(())
    }

    /// Lists the next directory, and with it some of those that follow.
    fn list_directory(&mut self) -> Result<()> {
        loop {
            let Some(Item::Directory(directory)) = self.items.last_mut() else {
                return Ok(());
            };
            match directory.page.take() {
                None => {
                    let most = self.window.most;
                    self.fetch(most)?;
                }
                // The request ran out of retries among many others. Alone it has another chance.
                Some(Err(error)) if is_throttled(&error) && !directory.repeated => {
                    directory.repeated = true;
                    self.fetched -= 1;
                    self.fetch(1)?;
                }
                Some(page) => {
                    self.fetched -= 1;
                    let mut page = page?;
                    let continuation = std::mem::take(&mut page.listing.continuation);
                    if continuation.is_empty() {
                        self.items.pop();
                    } else {
                        directory.continuation = continuation;
                    }
                    return self.append(&page);
                }
            }
        }
    }

    /// Lists as many of the next directories as the window has room for, up to `most`.
    fn fetch(&mut self, most: usize) -> Result<()> {
        let room = self.window.size.min(most).saturating_sub(self.fetched).max(1);
        let pending: Vec<_> = self
            .items
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(index, item)| match item {
                Item::Directory(directory) if directory.page.is_none() => Some((index, directory)),
                _ => None,
            })
            .take(room)
            .collect();
        let bucket = format!("{}{}/", self.url.prefix, self.url.bucket);
        let list =
            |directory: &Directory| self.request(&bucket, &directory.prefix, &directory.continuation, true);
        let pages = match pending[..] {
            [(index, directory)] => vec![(index, Ok(list(directory)?))],
            _ => in_parallel(&pending, |&(index, directory)| (index, list(directory))),
        };
        let throttled = pages.iter().any(|(_, page)| match page {
            Ok(page) => page.throttled,
            Err(error) => is_throttled(error),
        });
        if let Some(previous) = self.window.adapt(throttled) {
            logging::warn(&format!(
                "S3 throttled listing requests for glob \"{}\" - reducing concurrent list requests from {previous} to {}",
                self.pattern, self.window.size
            ))?;
        }
        self.fetched += pages.len();
        for (index, page) in pages {
            if let Item::Directory(directory) = &mut self.items[index] {
                directory.page = Some(page);
            }
        }
        Ok(())
    }

    /// The path of a file, if it matches.
    fn matching_path(&self, pattern: &[&str], file: File) -> Option<ByteString> {
        if !path_matches(&components(&file.key), pattern, true) {
            return None;
        }
        let ObjectUrl {
            prefix,
            bucket,
            query,
            ..
        } = &self.url;
        let mut path = format!("{prefix}{bucket}/{}", file.key);
        if !query.is_empty() {
            path.push('?');
            path.push_str(query);
        }
        if let Some((entry, listing)) = file.entry.zip(Cache::listing()) {
            let region = self.requester.redirected_region();
            listing.insert(&path, Entry { region, ..entry });
        }
        Some(path.into())
    }
}

impl GlobResult for S3Glob {
    fn expand_next(&mut self) -> Result<Option<Vec<ByteString>>> {
        if self.finished {
            return Ok(None);
        }
        match self.items.last() {
            None => self.list_top_level()?,
            Some(Item::Directory(_)) => self.list_directory()?,
            Some(Item::File(_)) => {}
        }
        let mut files = Vec::new();
        while let Some(item) = self.items.pop() {
            match item {
                Item::File(file) => files.push(file),
                directory @ Item::Directory(_) => {
                    self.items.push(directory);
                    break;
                }
            }
        }
        self.finished = self.continuation.is_empty() && self.items.is_empty();
        let pattern = components(&self.url.key);
        let paths = files
            .into_iter()
            .filter_map(|file| self.matching_path(&pattern, file));
        Ok(Some(paths.collect()))
    }
}

/// Does `work` for all of `inputs` on this thread and the helpers that are free.
fn in_parallel<T: Sync, R: Send>(inputs: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(inputs.len()));
    let run = || {
        while let Some(input) = inputs.get(next.fetch_add(1, Ordering::Relaxed)) {
            let result = work(input);
            results
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(result);
        }
    };
    let opener = roastedduck_function::file_system::opener();
    std::thread::scope(|scope| {
        for _ in 1..inputs.len() {
            let Some(permit) = roastedduck_common::threads::HELPER_THREADS.try_acquire() else {
                break;
            };
            let opener = opener.clone();
            let run = &run;
            let helper = std::thread::Builder::new()
                .name("roastedduck-s3-list".into())
                .spawn_scoped(scope, move || {
                    let _permit = permit;
                    let _opener = opener.map(roastedduck_function::file_system::activate_opener);
                    run();
                });
            if helper.is_err() {
                break;
            }
        }
        run();
    });
    results.into_inner().unwrap_or_else(PoisonError::into_inner)
}

/// All files below `directory` (`ListFilesExtended`).
pub(super) fn files_below(directory: &str) -> Result<Vec<ByteString>> {
    let reading = Reading::current();
    let base = format!("{}/", directory.trim_end_matches('/'));
    let pattern = roastedduck_common::path::join_path(base.trim_end_matches('/').as_bytes(), b"**")?;
    if !reading.parameters && pattern != format!("{base}**").as_bytes() {
        let hint = if directory.contains('?') {
            LEGACY_URL_HINT
        } else {
            ""
        };
        return Err(io_error(format!(
            "S3 directory path cannot be represented literally by filesystem path joining; use a directory without '?' or path normalization{hint}"
        )));
    }
    let pattern = String::from_utf8(pattern).map_err(io_error)?;
    let Some(mut glob) = S3Glob::new(&pattern, reading)? else {
        return Ok(vec![pattern.into()]);
    };
    let mut files = Vec::new();
    while let Some(page) = glob.expand_next()? {
        files.extend(page);
    }
    for file in &files {
        let Some(relative) = file.as_bytes().strip_prefix(base.as_bytes()) else {
            let file = String::from_utf8_lossy(file.as_bytes());
            return Err(Error::invalid_input(format!(
                "Globbed directory \"{directory}\", but found file \"{file}\" that does not start with base path \"{base}\""
            )));
        };
        if roastedduck_common::path::join_path(directory.as_bytes(), relative)? != file.as_bytes() {
            return Err(io_error(
                "S3 directory entry cannot be represented without changing its path; filesystem path normalization changes the listed object key",
            ));
        }
    }
    Ok(files)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_window_shrinks_fast_and_grows_slowly() {
        let mut window = Window { size: 8, most: 8 };
        assert_eq!(window.adapt(false), None);
        assert_eq!((window.adapt(true), window.size), (Some(8), 4));
        assert_eq!((window.adapt(false), window.size), (None, 5));
        window.size = 1;
        assert_eq!((window.adapt(true), window.size), (None, 1));
    }

    #[test]
    fn a_page_leaves_directories_out_and_names_broken_keys() {
        let object = |key: &str, size: &str| xml::Object {
            key: key.into(),
            last_modified: "2026-01-02T03:04:05.000Z".into(),
            etag: "\"e\"".into(),
            size: size.into(),
        };
        let page = |objects| Page {
            listing: xml::Listing {
                objects,
                ..xml::Listing::default()
            },
            throttled: false,
        };
        let files = page(vec![object("a%20b", "7"), object("dir/", "0"), object("c", "")])
            .files()
            .unwrap();
        assert_eq!(
            files.iter().map(|file| file.key.as_str()).collect::<Vec<_>>(),
            ["a b", "c"]
        );
        assert_eq!(files[0].entry.as_ref().unwrap().size, 7);
        assert!(files[1].entry.is_none());
        let error = page(vec![object("k", "x")]).files().unwrap_err();
        assert_eq!(
            error.raw_message(),
            "Malformed S3 list response for key \"k\": Conversion Error: Could not convert string 'x' to UINT64"
        );
    }

    #[test]
    fn work_is_done_once_for_each_input() {
        let inputs: Vec<_> = (0..100).collect();
        let mut results = in_parallel(&inputs, |input| input * 2);
        results.sort_unstable();
        assert_eq!(results, (0..100).map(|input| input * 2).collect::<Vec<_>>());
    }
}
