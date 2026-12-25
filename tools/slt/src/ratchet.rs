//! The conformance ratchet protects Rust passes and skips that match the C++ reason.
//! The list in `conformance/passing.txt` may only grow.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::Path;

use crate::outcome::{FileResult, Status};

/// Whether a Rust result counts as passing: it passed, or it was skipped for the same reason the
/// C++ reference skipped it (e.g. both lack the same optional extension). The dashboard reports
/// the passes on both engines, the Rust passes of files C++ skipped and the shared skips apart.
pub fn is_passing(rust: &FileResult, cpp: Option<&FileResult>) -> bool {
    match rust.status {
        Status::Pass => true,
        Status::Skip => cpp.is_some_and(|cpp| cpp.status == Status::Skip && cpp.reason == rust.reason),
        _ => false,
    }
}

/// All files that count as passing in `rust`, given the C++ reference results.
pub fn passing_files(rust: &[FileResult], cpp: &[FileResult]) -> BTreeSet<String> {
    let cpp_by_file: HashMap<&str, &FileResult> = cpp.iter().map(|r| (r.file.as_str(), r)).collect();
    rust.iter()
        .filter(|result| is_passing(result, cpp_by_file.get(result.file.as_str()).copied()))
        .map(|result| result.file.clone())
        .collect()
}

/// Validate a fresh corpus run before checking or updating the tracked list.
/// A missing test must not be supplied by an older run, even if it never passed.
pub fn validate_corpus(rust: &[FileResult], cpp: &[FileResult], partial: bool) -> Result<(), String> {
    let reference: BTreeSet<_> = cpp.iter().map(|r| r.file.as_str()).collect();
    let observed: BTreeSet<_> = rust.iter().map(|r| r.file.as_str()).collect();
    if reference.is_empty() || observed.is_empty() {
        return Err("empty conformance run or reference".into());
    }
    if observed.len() != rust.len() || reference.len() != cpp.len() {
        return Err("duplicate test file in conformance run or reference".into());
    }
    if let Some(file) = observed.difference(&reference).next() {
        return Err(format!("test absent from C++ reference: {file}"));
    }
    if !partial && let Some(file) = reference.difference(&observed).next() {
        return Err(format!("incomplete full run, missing {file}"));
    }
    Ok(())
}

/// Reads a ratchet list (one file per line; `#` comments and blank lines ignored). A missing file
/// is an empty list.
pub fn read_list(path: &Path) -> io::Result<BTreeSet<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_owned)
            .collect()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(error) => Err(error),
    }
}

/// Writes a ratchet list, sorted, with a short header.
pub fn write_list(path: &Path, files: &BTreeSet<String>) -> io::Result<()> {
    let mut text = String::from(
        "# Protected results include Rust passes and files both engines skip for the same reason.\n\
         # Check with scripts/conformance.sh before updating the list.\n\
         # Update the full list with slt ratchet update --full <rust-results.jsonl>\n",
    );
    for file in files {
        text.push_str(file);
        text.push('\n');
    }
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, text)
}

/// The outcome of checking results against the ratchet list.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RatchetReport {
    /// Listed files that no longer pass, with their current verdict.
    pub regressions: Vec<(String, String)>,
    /// Passing files that are not listed yet.
    pub newly_passing: Vec<String>,
}

/// Compares the current passing set against the ratchet list.
pub fn check(listed: &BTreeSet<String>, rust: &[FileResult], cpp: &[FileResult]) -> RatchetReport {
    check_run(listed, rust, cpp, false)
}

/// For a targeted check, the verdicts of unselected tests are unknown. Keep them
/// on the list and check only the selected files, including matching skip reasons.
pub fn check_run(
    listed: &BTreeSet<String>,
    rust: &[FileResult],
    cpp: &[FileResult],
    partial: bool,
) -> RatchetReport {
    let passing = passing_files(rust, cpp);
    let rust_by_file: HashMap<&str, &FileResult> = rust.iter().map(|r| (r.file.as_str(), r)).collect();
    let mut regressions: Vec<_> = listed
        .iter()
        .filter(|file| (!partial || rust_by_file.contains_key(file.as_str())) && !passing.contains(*file))
        .map(|file| {
            let verdict = rust_by_file.get(file.as_str()).map_or_else(
                || "missing from results".to_owned(),
                |result| result.status.to_string(),
            );
            (file.clone(), verdict)
        })
        .collect();
    // The previous result for an unlisted file may have been a routine
    // mismatch. A crash, timeout or internal error always needs attention.
    for row in rust.iter().filter(|row| !listed.contains(&row.file)) {
        let verdict = if row.caught_task_panic() {
            "caught task panic".to_owned()
        } else if row.internal_error() {
            "internal error".to_owned()
        } else if matches!(row.status, Status::Crash | Status::Timeout) {
            row.status.to_string()
        } else {
            continue;
        };
        regressions.push((row.file.clone(), verdict));
    }
    regressions.sort();
    let newly_passing = passing.difference(listed).cloned().collect();
    RatchetReport {
        regressions,
        newly_passing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(file: &str, status: Status, reason: Option<&str>) -> FileResult {
        FileResult {
            file: file.to_owned(),
            status,
            reason: reason.map(str::to_owned),
            failure: None,
            duration_ms: 0,
            unset_options: Vec::new(),
        }
    }

    #[test]
    fn skips_pass_only_with_the_same_reason() {
        let rust = result("a", Status::Skip, Some("require icu"));
        assert!(is_passing(
            &rust,
            Some(&result("a", Status::Skip, Some("require icu")))
        ));
        assert!(!is_passing(
            &rust,
            Some(&result("a", Status::Skip, Some("require tpch")))
        ));
        assert!(!is_passing(&rust, Some(&result("a", Status::Pass, None))));
        assert!(!is_passing(&rust, None));
        assert!(is_passing(&result("a", Status::Pass, None), None));
    }

    #[test]
    fn regressions_and_new_files() {
        let listed: BTreeSet<String> = ["a", "b"].map(str::to_owned).into();
        let rust = [
            result("a", Status::Pass, None),
            result("b", Status::Fail, None),
            result("c", Status::Pass, None),
        ];
        let report = check(&listed, &rust, &[]);
        assert_eq!(report.regressions, [("b".to_owned(), "fail".to_owned())]);
        assert_eq!(report.newly_passing, ["c"]);
    }

    #[test]
    fn engine_failures_block_updates_even_when_a_test_never_passed() {
        let mut rows = [
            result("ordinary", Status::Fail, None),
            result("panic", Status::Fail, None),
            result("crash", Status::Crash, None),
            result("timeout", Status::Timeout, None),
            result("internal", Status::Fail, None),
            result("literal", Status::Fail, None),
        ];
        rows[1].failure = Some(crate::outcome::Failure::new(
            "Query failed with an internal error:\nINTERNAL Error: task panicked: capacity overflow",
        ));
        rows[4].failure = Some(crate::outcome::Failure::new(
            "SELECT x\nQuery unexpectedly failed:\nINTERNAL Error: unbound column",
        ));
        rows[5].failure = Some(crate::outcome::Failure::new(
            "SELECT 'INTERNAL Error: example'\nQuery unexpectedly failed:\nBinder Error: x",
        ));
        for partial in [false, true] {
            for listed in [BTreeSet::new(), BTreeSet::from(["crash".to_owned()])] {
                let report = check_run(&listed, &rows, &[], partial);
                assert_eq!(report.regressions.len(), 4);
                assert_eq!(report.regressions[0].0, "crash");
                assert_eq!(report.regressions[1].1, "internal error");
                assert_eq!(report.regressions[2].1, "caught task panic");
                assert_eq!(report.regressions[3].0, "timeout");
            }
        }
    }

    #[test]
    fn full_runs_require_the_exact_corpus_even_for_previous_failures() {
        let cpp = [result("a", Status::Pass, None), result("b", Status::Pass, None)];
        assert!(validate_corpus(&cpp, &cpp, false).is_ok());
        assert!(validate_corpus(&cpp[..1], &cpp, false).is_err());
        assert!(validate_corpus(&cpp[..1], &cpp, true).is_ok());
        assert!(validate_corpus(&[], &cpp, true).is_err());
        assert!(validate_corpus(&cpp, &cpp[..1], true).is_err());
        let duplicates = [result("a", Status::Fail, None), result("a", Status::Pass, None)];
        assert!(validate_corpus(&duplicates, &cpp, true).is_err());
        assert!(validate_corpus(&cpp[..1], &duplicates, false).is_err());
    }

    #[test]
    fn partial_run_checks_only_selected_files() {
        let listed = ["a", "b"].map(str::to_owned).into();
        let rust = [result("b", Status::Crash, None), result("c", Status::Pass, None)];
        let report = check_run(&listed, &rust, &[], true);
        assert_eq!(report.regressions, [("b".into(), "crash".into())]);
        assert_eq!(report.newly_passing, ["c"]);
        assert_eq!(check(&listed, &rust, &[]).regressions.len(), 2);
    }

    #[test]
    fn list_round_trip() {
        let path = std::env::temp_dir().join(format!("slt-ratchet-test-{}.txt", std::process::id()));
        let files: BTreeSet<String> = ["test/b.test", "test/a.test"].map(str::to_owned).into();
        write_list(&path, &files).unwrap();
        assert_eq!(read_list(&path).unwrap(), files);
        let _ = fs::remove_file(path);
    }
}
