//! Build real loadable extensions against both ends of the public v1 table.
//! Requires a C compiler, no DuckDB library or network access.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use roastedduck::{Config, Connection, Database, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

fn compile(root: &Path, minor: u8, patch: u8) -> Vec<u8> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let library = root.join(format!("probe-{minor}.so"));
    let status = Command::new("cc")
        .args(["-std=c11", "-shared", "-fPIC", "-Wall", "-Werror", "-I"])
        .arg(manifest.join("../../include"))
        .arg("-DDUCKDB_EXTENSION_NAME=v1probe")
        .arg("-DDUCKDB_EXTENSION_API_VERSION_MAJOR=1")
        .arg(format!("-DDUCKDB_EXTENSION_API_VERSION_MINOR={minor}"))
        .arg(format!("-DDUCKDB_EXTENSION_API_VERSION_PATCH={patch}"))
        .arg(manifest.join("tests/extension_v1.c"))
        .arg("-o")
        .arg(&library)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::read(library).unwrap()
}

fn package(dir: &Path, library: &[u8], abi: &str, version: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join("v1probe.duckdb_extension");
    let mut bytes = library.to_vec();
    bytes.extend_from_slice(b"\x00\x93\x04\x10duckdb_signature\x80\x04");
    let platform = roastedduck::external_extensions::platform();
    for field in ["", "", "", abi, "v0.0.3", version, platform, "4"] {
        let mut padded = [0; 32];
        padded[..field.len()].copy_from_slice(field.as_bytes());
        bytes.extend_from_slice(&padded);
    }
    bytes.extend_from_slice(&[0; 256]);
    std::fs::write(&path, bytes).unwrap();
    path
}

fn database(root: &Path, mismatch: bool) -> Database {
    let mut config = Config::default();
    for (name, value) in [
        (
            "extension_directory",
            Value::varchar(root.join("install").to_string_lossy()),
        ),
        ("allow_unsigned_extensions", Value::boolean(true)),
        ("allow_extensions_metadata_mismatch", Value::boolean(mismatch)),
        ("autoload_known_extensions", Value::boolean(false)),
        ("autoinstall_known_extensions", Value::boolean(false)),
    ] {
        config.set_option_by_name(name, value).unwrap();
    }
    Database::open(":memory:", &config).unwrap()
}

fn quoted(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "''"))
}

fn check_callback(db: &Database) {
    let mut con = db.connect().unwrap();
    let result = con
        .query("SELECT sum(v1probe(i))::BIGINT FROM range(4097) t(i)")
        .unwrap();
    assert_eq!(result.value(0, 0), Value::bigint(8_390_656));
}

#[test]
fn stable_table_for_direct_and_installed_extensions() {
    duckdb::register_extension_loader();
    let root = std::env::temp_dir().join(format!("roastedduck-v1-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    for (minor, patch) in [(2, 0), (5, 6)] {
        let binary = compile(&root, minor, patch);
        let dir = root.join(format!("v1.{minor}.{patch}"));
        let path = package(&dir, &binary, "C_STRUCT", &format!("v1.{minor}.{patch}"));
        {
            let db = database(&dir, false);
            let mut con = db.connect().unwrap();
            con.query(format!("LOAD {}", quoted(&path))).unwrap();
            con.query(format!("LOAD {}", quoted(&path))).unwrap();
            drop(con);
            check_callback(&db);
        }
        {
            let db = database(&dir, false);
            db.connect()
                .unwrap()
                .query(format!("INSTALL {}", quoted(&path)))
                .unwrap();
            assert!(!db.external_extensions().contains(b"v1probe"));
        }
        let db = database(&dir, false);
        db.connect().unwrap().query("LOAD v1probe").unwrap();
        check_callback(&db);
    }
    std::fs::remove_dir_all(root).unwrap();
}

/// `LOAD ... AS`: the extension is known by its alias, and can be loaded again under another.
#[test]
fn an_extension_loads_under_an_alias() {
    duckdb::register_extension_loader();
    let root = std::env::temp_dir().join(format!("roastedduck-alias-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let path = package(&root, &compile(&root, 2, 0), "C_STRUCT", "v1.2.0");
    let db = database(&root, false);
    let mut con = db.connect().unwrap();
    let load = |con: &mut Connection, alias: &str| {
        con.query(format!("LOAD {}{alias}", quoted(&path)))
            .map(|_| ())
            .map_err(|error| error.to_string())
    };
    load(&mut con, " AS demo").unwrap();
    check_callback(&db);
    let taken = load(&mut con, " AS Demo").unwrap_err();
    assert!(
        taken.contains("Alias \"Demo\" already exists for extension 'v1probe'"),
        "{taken}"
    );
    let known = load(&mut con, "").unwrap_err();
    assert!(
        known.contains("Extension 'v1probe' already exists under alias 'demo'"),
        "{known}"
    );
    con.query(format!("INSTALL {}", quoted(&path))).unwrap();
    let rows = con
        .query(
            "SELECT string_agg(extension_name || loaded || installed, ' ' ORDER BY extension_name) \
             FROM duckdb_extensions() WHERE extension_name IN ('demo', 'v1probe')",
        )
        .unwrap();
    assert_eq!(rows.value(0, 0), Value::varchar("demotruefalse v1probefalsetrue"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn wrong_abi_never_invokes_the_v1_entrypoint() {
    duckdb::register_extension_loader();
    let root = std::env::temp_dir().join(format!("roastedduck-abi-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let binary = compile(&root, 5, 6);
    for (abi, version, mismatch, reason) in [
        ("C_STRUCT", "v1.5.7", false, "v1.5.6' and lower"),
        ("C_STRUCT", "v2.0.0", false, "no stable surface"),
        ("C_STRUCT", "v2.0.0", true, "v1probe_init_c_api_v2"),
        ("C_STRUCT_UNSTABLE", "v2.0.1", false, "v1probe_init_c_api_v2"),
        ("C_STRUCT_UNSTABLE", "v1.5.6", false, "built specifically"),
        ("CPP", "v1.5.6", false, "built specifically"),
    ] {
        let dir = root.join(format!("{abi}-{version}-{mismatch}"));
        let path = package(&dir, &binary, abi, version);
        let db = database(&dir, mismatch);
        let mut con = db.connect().unwrap();
        let err = con.query(format!("LOAD {}", quoted(&path))).unwrap_err();
        assert!(err.to_string().contains(reason), "{abi} {version}: {err}");
        assert!(!db.external_extensions().contains(b"v1probe"));
        assert!(con.query("SELECT v1probe(1)").is_err());
    }
    std::fs::remove_dir_all(root).unwrap();
}
