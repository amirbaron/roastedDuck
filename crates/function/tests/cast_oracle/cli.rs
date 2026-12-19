//! DuckDB reference shared by the cast matrix and the cast benchmark.
use std::path::{Path, PathBuf};
use std::process::Command;

pub const VERSION: &str = "v2.0.1";
pub const REVISION: &str = "8d78114e";

pub fn path() -> PathBuf {
    if let Some(path) = std::env::var_os("DUCKDB_ORACLE") {
        return PathBuf::from(path);
    }
    let root = std::env::var_os("REF").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.context/artifacts/duckdb-src/duckdb-2.0.1"),
        PathBuf::from,
    );
    root.join("build/release/duckdb")
}

pub fn verify(cli: &Path) -> Result<(), String> {
    let output = Command::new(cli)
        .args(["-no-agent", "-no-init", "--version"])
        .output()
        .map_err(|e| format!("cannot run {}: {e} (set DUCKDB_ORACLE)", cli.display()))?;
    let version = String::from_utf8_lossy(&output.stdout);
    if output.status.success()
        && version.split_whitespace().next() == Some(VERSION)
        && version
            .split_whitespace()
            .last()
            .is_some_and(|id| id.starts_with(REVISION))
    {
        Ok(())
    } else {
        Err(format!(
            "expected DuckDB {VERSION} {REVISION}, got {} from {} (set DUCKDB_ORACLE)",
            version.trim(),
            cli.display()
        ))
    }
}
