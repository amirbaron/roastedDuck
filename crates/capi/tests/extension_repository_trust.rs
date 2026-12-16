//! Which keys an extension's signature is checked against (DuckDB 2.0.1's
//! `ExtensionHelper::GetTrustedPublicKeys` and `ResolveTrustedSignatureOrigin`), end to end:
//! a minimal `C_STRUCT` extension is compiled, signed with synthetic test keys and served
//! from local repositories. Every expected answer is C++ 2.0.1's (the review's
//! `xr/repo_sec.py` matrix and `tmp/m3c-fixes/xr/repo_sec2.py`).
//!
//! Needs a C compiler (`cc`).
#![allow(
    clippy::too_many_lines,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic
)]

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use roastedduck::{Config, Database, Value};
use rsa::pkcs8::{DecodePrivateKey, EncodePublicKey};
use rsa::{Pkcs1v15Sign, PrivateKey as RsaPrivateKey};
use sha2::{Digest, Sha256};

/// Synthetic signing keys, for this test only: the repositories pin K1, never K2.
const K1: &str = include_str!("data/repository-test-k1.pem");
const K2: &str = include_str!("data/repository-test-k2.pem");

const EXTENSION_C: &str = r#"
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>

struct access {
	void (*set_error)(void *info, const char *error);
	void *(*get_database)(void *info);
	const void *(*get_api)(void *info, const char *version);
};

/* Each initialization appends a line to $RVX_MARKER: its code ran. */
__attribute__((visibility("default"))) bool rvx_init_c_api(void *info, struct access *access) {
	access->get_api(info, "v1.2.0");
	const char *marker = getenv("RVX_MARKER");
	FILE *f = marker ? fopen(marker, "a") : NULL;
	if (f) {
		fputs("rvx initialized\n", f);
		fclose(f);
	}
	return true;
}
"#;

fn platform() -> &'static str {
    roastedduck::external_extensions::platform()
}

/// The extension: the compiled library with DuckDB's footer (`C_STRUCT`, C API v1.2.0) and a
/// zero signature.
fn build_extension(directory: &Path) -> Vec<u8> {
    let source = directory.join("rvx.c");
    let library = directory.join("rvx.so");
    std::fs::write(&source, EXTENSION_C).unwrap();
    let status = Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .arg(&library)
        .arg(&source)
        .status()
        .expect("this test needs a C compiler (cc)");
    assert!(status.success(), "cc failed");
    let mut bytes = std::fs::read(&library).unwrap();
    bytes.extend_from_slice(b"\x00\x93\x04\x10duckdb_signature\x80\x04");
    for field in ["", "", "", "C_STRUCT", "v0.0.1", "v1.2.0", platform(), "4"] {
        let mut padded = [0u8; 32];
        padded[..field.len()].copy_from_slice(field.as_bytes());
        bytes.extend_from_slice(&padded);
    }
    bytes.extend_from_slice(&[0; 256]);
    bytes
}

/// Signs an extension as DuckDB does: SHA-256 of each 1 MiB chunk, SHA-256 of the
/// concatenated digests, RSA PKCS#1 v1.5 over that, in the last 256 bytes.
fn sign(unsigned: &[u8], private_key: &str) -> Vec<u8> {
    let body = &unsigned[..unsigned.len() - 256];
    let mut outer = Sha256::new();
    for chunk in body.chunks(1024 * 1024) {
        outer.update(Sha256::digest(chunk));
    }
    let key = RsaPrivateKey::from_pkcs8_pem(private_key).unwrap();
    let signature = key
        .sign(Pkcs1v15Sign::new::<Sha256>(), &outer.finalize())
        .unwrap();
    assert_eq!(signature.len(), 256);
    [body, &signature].concat()
}

/// The compact public key (the base64 body of its PEM form) and its `sha256:` fingerprint.
fn public_key(private_key: &str) -> (String, String) {
    let key = RsaPrivateKey::from_pkcs8_pem(private_key).unwrap();
    let der = key.to_public_key().to_public_key_der().unwrap();
    let compact = key
        .to_public_key()
        .to_public_key_pem(rsa::pkcs8::LineEnding::default())
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect::<String>();
    let fingerprint =
        Sha256::digest(der.as_bytes())
            .iter()
            .fold(String::from("sha256:"), |mut text, byte| {
                let _ = write!(text, "{byte:02x}");
                text
            });
    (compact, fingerprint)
}

struct Harness {
    root: PathBuf,
    marker: PathBuf,
}

impl Harness {
    /// A local repository directory serving `extension` as `rvx`.
    fn serve(&self, name: &str, extension: &[u8]) -> String {
        let root = self.root.join("served").join(name);
        let directory = root.join(format!("v2.0.1/{}", platform()));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("rvx.duckdb_extension"), extension).unwrap();
        root.to_string_lossy().into_owned()
    }

    /// The extension directory of database `tag`, with the version and platform.
    fn extensions(&self, tag: &str) -> String {
        format!("{}/{tag}/ext/v2.0.1/{}", self.root.to_string_lossy(), platform())
    }

    fn open(&self, tag: &str, options: &[(&str, &str)]) -> Database {
        let base = self.root.join(tag);
        let mut config = Config::default();
        for (name, value) in [
            (
                "extension_directory",
                base.join("ext").to_string_lossy().into_owned(),
            ),
            (
                "extension_repository_directory",
                base.join("repos").to_string_lossy().into_owned(),
            ),
            ("temp_directory", base.join("tmp").to_string_lossy().into_owned()),
            ("autoinstall_known_extensions", "false".to_owned()),
            ("autoload_known_extensions", "false".to_owned()),
        ]
        .into_iter()
        .chain(options.iter().map(|(name, value)| (*name, (*value).to_owned())))
        {
            config.set_option_by_name(name, Value::varchar(value)).unwrap();
        }
        Database::open(":memory:", &config).unwrap()
    }

    fn markers(&self) -> usize {
        std::fs::read_to_string(&self.marker).map_or(0, |text| text.lines().count())
    }
}

/// Runs `sql`: `Ok(rows)` with the values tab-separated, or `Err(message)`; and whether the
/// extension's code ran.
fn run(
    harness: &Harness,
    connection: &mut roastedduck::Connection,
    sql: &str,
) -> (Result<String, String>, bool) {
    let before = harness.markers();
    let result = connection.query(sql).map(|result| {
        (0..result.row_count())
            .map(|row| {
                (0..result.column_count())
                    .map(|column| {
                        let value = result.value(column, row);
                        if value.is_null() {
                            "NULL".to_owned()
                        } else {
                            value.to_varchar().unwrap()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\t")
            })
            .collect::<Vec<_>>()
            .join("\n")
    });
    (
        result.map_err(|error| error.to_string()),
        harness.markers() > before,
    )
}

fn ok(harness: &Harness, connection: &mut roastedduck::Connection, sql: &str) -> String {
    match run(harness, connection, sql) {
        (Ok(rows), _) => rows,
        (Err(error), _) => panic!("{sql}: {error}"),
    }
}

fn fails(harness: &Harness, connection: &mut roastedduck::Connection, sql: &str) -> String {
    match run(harness, connection, sql) {
        (Err(error), ran) => {
            assert!(!ran, "{sql}: the extension's code ran");
            error
        }
        (Ok(rows), _) => panic!("{sql}: succeeded with {rows:?}"),
    }
}

const ROWS: &str = "SELECT extension_name, loaded, installed, install_mode, installed_from, \
                    signature_key_fingerprint FROM duckdb_extensions() WHERE extension_name = 'rvx' ORDER BY ALL";
const INVALID_INSTALL: &str = "IO Error: Attempting to install an extension file that doesn't have a valid signature, \
                               see https://duckdb.org/docs/current/operations_manual/securing_duckdb/securing_extensions";

#[test]
fn repositories_trust_only_their_pinned_keys() {
    duckdb::register_extension_loader();
    let root = std::env::temp_dir().join(format!("roastedduck-repository-trust-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let marker = root.join("markers.txt");
    // SAFETY: set before any extension runs; this test is the only one in its binary.
    unsafe { std::env::set_var("RVX_MARKER", &marker) };
    let harness = Harness {
        root: root.clone(),
        marker,
    };
    let unsigned = build_extension(&root);
    let signed_k1 = sign(&unsigned, K1);
    let signed_k2 = sign(&unsigned, K2);
    let (k1, k1_fingerprint) = public_key(K1);
    let unsigned_load = |path: &str| {
        format!(
            "IO Error: Extension \"{path}\" could not be loaded because its signature is either missing or invalid \
             and unsigned extensions are disabled by configuration (allow_unsigned_extensions)"
        )
    };

    // Signed by the pinned key, from a directory and from a file:// prefix: installed into the
    // repository's folder, loaded only from it, its code runs.
    for scheme in ["dir", "file"] {
        let tag = format!("k1-{scheme}");
        let served = harness.serve(&tag, &signed_k1);
        let prefix = if scheme == "dir" {
            served
        } else {
            format!("file://{served}")
        };
        let database = harness.open(&tag, &[("allow_extension_repositories", "allowed")]);
        let mut connection = database.connect().unwrap();
        ok(
            &harness,
            &mut connection,
            &format!("CREATE EXTENSION REPOSITORY r1 WITH PREFIX '{prefix}' USING PUBLIC KEY '{k1}'"),
        );
        ok(&harness, &mut connection, "INSTALL rvx FROM r1");
        assert_eq!(
            ok(&harness, &mut connection, ROWS),
            format!("rvx\tfalse\ttrue\tREPOSITORY\tr1\t{k1_fingerprint}")
        );
        let extensions = harness.extensions(&tag);
        assert_eq!(
            fails(&harness, &mut connection, "LOAD rvx"),
            format!(
                "IO Error: Extension \"{extensions}/rvx.duckdb_extension\" not found.\nNote: extension 'rvx' exists \
                 in one or more user-provided repositories.\nConsider `LOAD rvx FROM <repo_name>`\nCandidate \
                 repositories: \"r1\""
            )
        );
        assert_eq!(
            run(&harness, &mut connection, "LOAD rvx FROM r1"),
            (Ok(String::new()), true)
        );
        assert_eq!(
            ok(&harness, &mut connection, ROWS),
            format!("rvx\ttrue\ttrue\tREPOSITORY\tr1\t{k1_fingerprint}")
        );
        // Loaded: a second load from anywhere is a no-op.
        assert_eq!(
            run(&harness, &mut connection, "LOAD rvx FROM community"),
            (Ok(String::new()), false)
        );
    }

    // Signed by a key the repository does not pin, or not signed: refused at install.
    for (tag, extension) in [("k2", &signed_k2), ("unsigned", &unsigned)] {
        let served = harness.serve(tag, extension);
        let database = harness.open(tag, &[("allow_extension_repositories", "allowed")]);
        let mut connection = database.connect().unwrap();
        ok(
            &harness,
            &mut connection,
            &format!("CREATE EXTENSION REPOSITORY r1 WITH PREFIX '{served}' USING PUBLIC KEY '{k1}'"),
        );
        assert_eq!(
            fails(&harness, &mut connection, "INSTALL rvx FROM r1"),
            INVALID_INSTALL
        );
        assert_eq!(ok(&harness, &mut connection, ROWS), "");
        assert!(
            !Path::new(&harness.extensions(tag))
                .join("repositories/r1/rvx.duckdb_extension")
                .exists()
        );
    }

    // The origin `.info` records: a load FROM another repository, core or community is refused;
    // a bare load of a user-provided repository's extension (moved into the flat layout) is
    // checked against the core keys only.
    let served = harness.serve("origin", &signed_k1);
    let database = harness.open("origin", &[("allow_extension_repositories", "allowed")]);
    let mut connection = database.connect().unwrap();
    for repository in ["r1", "r2"] {
        ok(
            &harness,
            &mut connection,
            &format!(
                "CREATE EXTENSION REPOSITORY {repository} WITH PREFIX '{served}' USING PUBLIC KEY '{k1}'"
            ),
        );
    }
    ok(&harness, &mut connection, "INSTALL rvx FROM r1");
    let extensions = harness.extensions("origin");
    std::fs::create_dir_all(format!("{extensions}/repositories/r2")).unwrap();
    for suffix in ["", ".info"] {
        let installed = format!("{extensions}/repositories/r1/rvx.duckdb_extension{suffix}");
        std::fs::copy(
            &installed,
            format!("{extensions}/repositories/r2/rvx.duckdb_extension{suffix}"),
        )
        .unwrap();
        std::fs::copy(&installed, format!("{extensions}/rvx.duckdb_extension{suffix}")).unwrap();
    }
    for repository in ["r2", "core", "community"] {
        assert_eq!(
            fails(&harness, &mut connection, &format!("LOAD rvx FROM {repository}")),
            format!("IO Error: Extension 'rvx' was not installed from repository '{repository}'")
        );
    }
    assert_eq!(
        fails(&harness, &mut connection, "LOAD rvx"),
        "IO Error: Extension 'rvx' was installed from a user-provided repository; a plain LOAD only loads core and \
         community extensions. Load it explicitly from its repository."
    );
    std::fs::remove_file(format!("{extensions}/rvx.duckdb_extension.info")).unwrap();
    for sql in ["LOAD rvx", "LOAD rvx FROM core"] {
        assert_eq!(
            fails(&harness, &mut connection, sql),
            unsigned_load(&format!("{extensions}/rvx.duckdb_extension"))
        );
    }
    drop(connection);
    drop(database);

    // A repository added by prefix is not trusted under hosts_only, nor any under forbidden;
    // 'hosts' trusts the existing ones.
    let database = harness.open("origin", &[("allow_extension_repositories", "hosts")]);
    let mut connection = database.connect().unwrap();
    assert_eq!(
        run(&harness, &mut connection, "LOAD rvx FROM r1"),
        (Ok(String::new()), true)
    );
    drop(connection);
    drop(database);
    for mode in ["hosts_only", "forbidden"] {
        let database = harness.open("origin", &[("allow_extension_repositories", mode)]);
        let mut connection = database.connect().unwrap();
        assert_eq!(
            fails(&harness, &mut connection, "LOAD rvx FROM r1"),
            unsigned_load(&format!("{extensions}/repositories/r1/rvx.duckdb_extension"))
        );
        assert_eq!(
            fails(&harness, &mut connection, "INSTALL rvx FROM r1"),
            format!(
                "Permission Error: Installing extensions from the user-provided repository 'r1' is not permitted \
                 while allow_extension_repositories='{mode}'"
            )
        );
    }

    // Keys re-pinned after the install: the old signature no longer loads.
    let served = harness.serve("rekey", &signed_k1);
    let (k2, _) = public_key(K2);
    let database = harness.open("rekey", &[("allow_extension_repositories", "allowed")]);
    let mut connection = database.connect().unwrap();
    ok(
        &harness,
        &mut connection,
        &format!("CREATE EXTENSION REPOSITORY r1 WITH PREFIX '{served}' USING PUBLIC KEY '{k1}'"),
    );
    ok(&harness, &mut connection, "INSTALL rvx FROM r1");
    ok(
        &harness,
        &mut connection,
        &format!("CREATE OR REPLACE EXTENSION REPOSITORY r1 WITH PREFIX '{served}' USING PUBLIC KEY '{k2}'"),
    );
    assert_eq!(
        fails(&harness, &mut connection, "LOAD rvx FROM r1"),
        unsigned_load(&format!(
            "{}/repositories/r1/rvx.duckdb_extension",
            harness.extensions("rekey")
        ))
    );
    drop(connection);
    drop(database);

    // INSTALL AND LOAD from a repository loads from it.
    let served = harness.serve("and-load", &signed_k1);
    let database = harness.open("and-load", &[("allow_extension_repositories", "allowed")]);
    let mut connection = database.connect().unwrap();
    ok(
        &harness,
        &mut connection,
        &format!("CREATE EXTENSION REPOSITORY r1 WITH PREFIX '{served}' USING PUBLIC KEY '{k1}'"),
    );
    assert_eq!(
        run(&harness, &mut connection, "INSTALL AND LOAD rvx FROM r1"),
        (Ok(String::new()), true)
    );
    assert_eq!(
        ok(&harness, &mut connection, ROWS),
        format!("rvx\ttrue\ttrue\tREPOSITORY\tr1\t{k1_fingerprint}")
    );
    drop(connection);
    drop(database);

    // The file by its path, or a url that is not a user repository: only the core keys.
    let direct = root.join("direct");
    std::fs::create_dir_all(&direct).unwrap();
    let path = direct.join("rvx.duckdb_extension").to_string_lossy().into_owned();
    std::fs::write(&path, &signed_k1).unwrap();
    let database = harness.open("direct", &[]);
    let mut connection = database.connect().unwrap();
    for sql in [
        format!("INSTALL '{path}'"),
        format!("INSTALL 'file://{path}'"),
        format!(
            "FORCE INSTALL AND LOAD rvx FROM '{}'",
            harness.serve("url", &signed_k1)
        ),
    ] {
        assert_eq!(fails(&harness, &mut connection, &sql), INVALID_INSTALL);
    }
    for sql in [format!("LOAD '{path}'"), format!("LOAD 'file://{path}'")] {
        assert_eq!(fails(&harness, &mut connection, &sql), unsigned_load(&path));
    }
    drop(connection);
    drop(database);
    std::fs::remove_dir_all(&root).unwrap();
}
