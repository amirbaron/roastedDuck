//! The test environment (port of the default `TestConfiguration` and the path helpers in
//! `test/helpers/test_helpers.cpp` and `test/sqlite/test_sqllogictest.cpp` of DuckDB 2.0.1).
//!
//! The harness always runs DuckDB's default configuration: no `--test-config` file, no
//! `DUCKDB_TEST_*` overrides, no `--env-passthrough`. What remains is the temporary directory
//! tree, the test variables (`{TEST_DIR}`, `{DATA_DIR}`, ...) and the `--require` list. Explicit
//! runner-only overrides can bound memory/threads or isolate a service fixture's
//! persistent-secret directory; ordinary corpus runs retain their defaults.
//!
//! Every `slt exec` worker is one `unittest` invocation: it has its own `RUN_ID` and runs one
//! test, so its tree is
//!
//! ```text
//! duckdb_unittest_tempdir/<RUN_ID>/<TEST_ID>   TEMP_DIR / {TEST_DIR} of the test
//! duckdb_unittest_tempdir/<RUN_ID>-home        HOME of the worker (~/.duckdb is sandboxed)
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;

/// Name of the temporary directory tree root (`$ROOT`), relative to the working directory.
pub const TESTING_DIRECTORY_NAME: &str = "duckdb_unittest_tempdir";

/// `TestNameToId`: the full test name as one filesystem- and shell-safe path component (every
/// character outside `[A-Za-z0-9_-]` becomes `_`).
pub fn test_name_to_id(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `$ROOT/$RUN_ID`, relative to the working directory.
pub fn run_root(run_id: &str) -> String {
    format!("{TESTING_DIRECTORY_NAME}/{run_id}")
}

/// `GetTempDirHome`: the HOME sandbox, a sibling of the run root, relative to the working directory.
pub fn run_home(run_id: &str) -> String {
    format!("{}-home", run_root(run_id))
}

/// Settings of one worker invocation, shared by the file it runs.
#[derive(Clone, Debug)]
pub struct TestEnvironment {
    working_dir: String,
    run_id: String,
    test_id: String,
    test_dir: String,
    build_dir: String,
    test_uuid: String,
    required: BTreeSet<String>,
}

impl TestEnvironment {
    /// Captures the current working directory (which must be the DuckDB source root). The test
    /// directory is `duckdb_unittest_tempdir/<run_id>/<TEST_ID of test_name>`.
    pub fn new(
        build_dir: &str,
        run_id: &str,
        test_name: &str,
        required: impl IntoIterator<Item = String>,
    ) -> io::Result<Self> {
        let working_dir = std::env::current_dir()?.to_string_lossy().into_owned();
        let test_id = test_name_to_id(test_name);
        Ok(Self {
            working_dir,
            run_id: run_id.to_owned(),
            test_dir: format!("{}/{test_id}", run_root(run_id)),
            test_id,
            build_dir: build_dir.to_owned(),
            test_uuid: uuid::Uuid::new_v4().to_string(),
            required: required.into_iter().map(|r| r.to_ascii_lowercase()).collect(),
        })
    }

    /// `TestDirectoryPath()`: the per-test directory, created on demand.
    pub fn test_directory(&self) -> &str {
        // Errors surface later, when the test touches the directory.
        let _ = fs::create_dir_all(&self.test_dir);
        &self.test_dir
    }

    /// `TestCreatePath(suffix)`.
    pub fn test_path(&self, suffix: &str) -> String {
        format!("{}/{suffix}", self.test_directory())
    }

    /// The absolute working directory (`FileSystem::GetWorkingDirectory()`).
    pub fn working_directory(&self) -> &str {
        &self.working_dir
    }

    pub fn build_directory(&self) -> &str {
        &self.build_dir
    }

    /// `TestMakeAbsolute(path, working directory)`.
    fn absolute(&self, path: &str) -> String {
        if Path::new(path).is_absolute() {
            path.to_owned()
        } else {
            format!("{}/{path}", self.working_dir)
        }
    }

    /// The absolute HOME sandbox of the invocation (`GetTempDirHome`, made absolute by `main`).
    pub fn home_directory(&self) -> String {
        self.absolute(&run_home(&self.run_id))
    }

    /// `PrepareTempDir`: creates `$ROOT/$RUN_ID` and the HOME sandbox.
    pub fn prepare(&self) -> io::Result<()> {
        fs::create_dir_all(run_root(&self.run_id))?;
        fs::create_dir_all(run_home(&self.run_id))
    }

    /// Removes the invocation's directories (`DestroyTempDir`, regardless of the verdict).
    pub fn cleanup(&self) -> io::Result<()> {
        remove_dir_if_exists(Path::new(&run_root(&self.run_id)))?;
        remove_dir_if_exists(Path::new(&run_home(&self.run_id)))
    }

    /// `IsRequired`: whether `--require <name>` was given (case-insensitive).
    pub fn is_required(&self, name: &str) -> bool {
        self.required.contains(&name.to_ascii_lowercase())
    }

    /// `TestConfiguration::GetTestEnvMap()` after `UpdateEnvironment` ran in `main`, before any
    /// test: the `TEMP_DIR` family names the run root here (`test-env` reads these values).
    pub fn test_variables(&self) -> BTreeMap<String, String> {
        let run_root = run_root(&self.run_id);
        let data_dir = format!("{}/data", self.working_dir);
        BTreeMap::from([
            ("TEST_UUID".to_owned(), self.test_uuid.clone()),
            ("BUILD_DIR".to_owned(), self.build_dir.clone()),
            ("WORKING_DIR".to_owned(), self.working_dir.clone()),
            ("DATA_DIR".to_owned(), data_dir.clone()),
            ("LOCAL_DATA_DIR".to_owned(), data_dir),
            ("TEMP_DIR_ABSOLUTE".to_owned(), self.absolute(&run_root)),
            ("TEMP_DIR_ROOT".to_owned(), TESTING_DIRECTORY_NAME.to_owned()),
            ("RUN_ID".to_owned(), self.run_id.clone()),
            ("CATALOG_DIR".to_owned(), format!("{run_root}/{}", self.test_uuid)),
            ("LOCAL_TEMP_DIR".to_owned(), run_root.clone()),
            ("TEMP_DIR".to_owned(), run_root),
        ])
    }

    /// The runner's variables for the test (`RunSQLLogicTest`): the test env map overridden with
    /// the per-test names and directories.
    pub fn runner_variables(&self, test_name: &str) -> BTreeMap<String, String> {
        let mut variables = self.test_variables();
        let test_dir = self.test_directory().to_owned();
        for (name, value) in [
            ("WORKING_DIR", self.working_dir.clone()),
            ("TEST_NAME", test_name.to_owned()),
            ("TEST_NAME__NO_SLASH", test_name.replace('/', "_")),
            ("TEST_ID", self.test_id.clone()),
            ("TEMP_DIR", test_dir.clone()),
            ("LOCAL_TEMP_DIR", test_dir.clone()),
            ("TEMP_DIR_ABSOLUTE", self.absolute(&test_dir)),
            ("CATALOG_DIR", format!("{test_dir}/{}", self.test_uuid)),
        ] {
            variables.insert(name.to_owned(), value);
        }
        variables
    }

    /// `TestConfiguration::ProcessPath`.
    pub fn process_path(&self, path: &str, test_name: &str) -> String {
        let test_dir = self.test_directory();
        path.replace("{TEST_DIR}", test_dir)
            .replace("{WORKING_DIRECTORY}", &self.working_dir)
            .replace("{UUID}", &uuid::Uuid::new_v4().to_string())
            .replace("{TEST_NAME}", test_name)
            .replace("{BASE_TEST_NAME}", &test_name.replace('/', "_"))
            .replace("__TEST_DIR__", test_dir)
            .replace("__WORKING_DIRECTORY__", &self.working_dir)
    }

    /// `SQLLogicTestRunner::ConfigureDefaultInMemoryTemporaryDirectory`'s directory for `test_name`.
    pub fn default_in_memory_temp_directory(&self, test_name: &str) -> String {
        let name = test_name.replace('\\', "/").replace(['/', ':'], "_");
        format!("{}/sqllogic_temp_{name}", self.test_directory())
    }

    /// `DeleteDatabase`: removes a database file and its WAL.
    pub fn delete_database(path: &str) {
        let _ = fs::remove_file(path);
        let _ = fs::remove_file(format!("{path}.wal"));
    }
}

fn remove_dir_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ids_are_one_safe_path_component() {
        assert_eq!(test_name_to_id("test/sql/x.test"), "test_sql_x_test");
        assert_eq!(test_name_to_id("test/a-b/c_d.test_slow"), "test_a-b_c_d_test_slow");
    }

    #[test]
    fn per_test_directories_and_variables() {
        let environment = TestEnvironment::new("/build", "run-1", "test/sql/x.test", Vec::new()).unwrap();
        let cwd = environment.working_directory().to_owned();
        let test_dir = format!("{TESTING_DIRECTORY_NAME}/run-1/test_sql_x_test");
        let run_level = environment.test_variables();
        assert_eq!(run_level["TEMP_DIR"], format!("{TESTING_DIRECTORY_NAME}/run-1"));
        assert_eq!(run_level["RUN_ID"], "run-1");
        assert_eq!(run_level["TEMP_DIR_ROOT"], TESTING_DIRECTORY_NAME);
        let variables = environment.runner_variables("test/sql/x.test");
        assert_eq!(variables["TEMP_DIR"], test_dir);
        assert_eq!(variables["LOCAL_TEMP_DIR"], test_dir);
        assert_eq!(variables["TEMP_DIR_ABSOLUTE"], format!("{cwd}/{test_dir}"));
        assert_eq!(variables["TEST_ID"], "test_sql_x_test");
        assert_eq!(variables["TEST_NAME__NO_SLASH"], "test_sql_x.test");
        assert_eq!(variables["CATALOG_DIR"], format!("{test_dir}/{}", variables["TEST_UUID"]));
        assert_eq!(variables["DATA_DIR"], format!("{cwd}/data"));
        assert_eq!(variables["LOCAL_DATA_DIR"], format!("{cwd}/data"));
        assert_eq!(
            environment.home_directory(),
            format!("{cwd}/{TESTING_DIRECTORY_NAME}/run-1-home")
        );
        assert_eq!(
            environment.process_path("{TEST_DIR}/a {WORKING_DIRECTORY} __TEST_DIR__", "t"),
            format!("{test_dir}/a {cwd} {test_dir}")
        );
        assert_eq!(
            environment.default_in_memory_temp_directory("test/sql/x.test"),
            format!("{test_dir}/sqllogic_temp_test_sql_x.test")
        );
        environment.cleanup().unwrap();
    }
}
