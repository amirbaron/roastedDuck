//! What COPY ... (FORMAT json) writes for column names of all kinds: the files, and the errors,
//! of DuckDB 2.0.1 (`tools/cpp-records`, `json-copy`).

use roastedduck::Database;

fn unhex(hex: &str) -> Vec<u8> {
    let (pairs, _) = hex.as_bytes().as_chunks::<2>();
    pairs
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect()
}

#[test]
fn json_copy_writes_what_duckdb_writes() {
    let path = std::env::temp_dir().join(format!("roastedduck-json-copy-names-{}.json", std::process::id()));
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for record in include_str!("data/json_copy_names_2.0.1.tsv").lines() {
        let fields: Vec<&str> = record.split('\t').collect();
        let value = match fields[0] {
            "integer" => "1",
            "date" => "DATE '2020-01-02'",
            _ => "TIMESTAMP '2020-01-02 03:04:05'",
        };
        let mut query = format!("COPY (SELECT {value} AS \"").into_bytes();
        for byte in unhex(fields[1]) {
            query.push(byte);
            if byte == b'"' {
                query.push(byte);
            }
        }
        query.extend_from_slice(
            format!(
                "\") TO '{}' (FORMAT json, DATEFORMAT '%Y''%m', TIMESTAMPFORMAT '%d''%H')",
                path.display().to_string().replace('\'', "''")
            )
            .as_bytes(),
        );
        let (kind, expected) = fields[2].split_once(':').unwrap();
        let expected = unhex(expected);
        match connection.query(query) {
            Ok(_) => {
                assert_eq!(kind, "OK", "{record}");
                let written = std::fs::read(&path).unwrap();
                std::fs::remove_file(&path).unwrap();
                assert_eq!(
                    written.escape_ascii().to_string(),
                    expected.escape_ascii().to_string(),
                    "{record}"
                );
            }
            Err(error) => {
                assert_eq!(kind, "ERR", "{record}: {error}");
                let message = error.raw_message();
                let message = message.split("\n\nLINE ").next().unwrap();
                assert_eq!(message.as_bytes(), expected, "{record}: {message}");
            }
        }
    }
}
