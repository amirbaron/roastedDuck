//! XLSX workbooks: the round trip, COPY's options, MODE append and replace, and worksheets
//! other programs write. The expected answers are those of the excel extension of DuckDB 2.0.1.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use roastedduck::{Connection, Database};
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

/// A new directory below the temporary directory, removed when dropped, and a connection with
/// the extension loaded.
struct Fixture {
    directory: PathBuf,
    connection: Connection,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let directory = std::env::temp_dir().join(format!("excel-{name}-{}", std::process::id()));
        std::fs::create_dir(&directory).expect("the test directory is new");
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        connection.query("LOAD excel").unwrap();
        Self {
            directory,
            connection,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.join(name)
    }

    /// The statement with `@` replaced by the directory.
    fn sql(&self, sql: &str) -> String {
        sql.replace('@', self.directory.to_str().expect("a UTF-8 path"))
    }

    fn run(&mut self, sql: &str) {
        let sql = self.sql(sql);
        if let Err(error) = self.connection.query(&sql) {
            panic!("{sql}: {error}");
        }
    }

    /// The result's rows, their values separated by `|`.
    fn rows(&mut self, sql: &str) -> Vec<String> {
        let sql = self.sql(sql);
        let result = self
            .connection
            .query(&sql)
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        (0..result.row_count())
            .map(|row| {
                (0..result.column_count())
                    .map(|column| match result.value(column, row) {
                        value if value.is_null() => "NULL".to_owned(),
                        value => value.to_varchar().unwrap(),
                    })
                    .collect::<Vec<_>>()
                    .join("|")
            })
            .collect()
    }

    fn error(&mut self, sql: &str) -> String {
        let sql = self.sql(sql);
        match self.connection.query(&sql) {
            Ok(_) => panic!("{sql} succeeded"),
            Err(error) => error.to_string().replace(self.directory.to_str().unwrap(), "@"),
        }
    }

    fn files(&self) -> Vec<String> {
        let mut files: Vec<_> = std::fs::read_dir(&self.directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        files
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn write_package(path: &Path, parts: &[(&str, &str)]) {
    let mut archive = ZipWriter::new(File::create(path).unwrap());
    for (name, contents) in parts {
        archive.start_file(*name, SimpleFileOptions::default()).unwrap();
        archive.write_all(contents.as_bytes()).unwrap();
    }
    archive.finish().unwrap();
}

fn part(path: &Path, name: &str) -> String {
    let mut archive = ZipArchive::new(File::open(path).unwrap()).unwrap();
    let mut contents = String::new();
    archive
        .by_name(name)
        .unwrap()
        .read_to_string(&mut contents)
        .unwrap();
    contents
}

const MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const RELATIONSHIPS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const PACKAGE_RELATIONSHIPS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";

/// A workbook with the sheet `S`, a shared string table and the styles general, `m/d/yyyy`
/// and `h:mm`.
fn write_workbook(path: &Path, sheet_data: &str) {
    let workbook = format!(
        r#"<workbook xmlns="{MAIN}" xmlns:r="{RELATIONSHIPS}"><sheets><sheet name="S" sheetId="1" r:id="rId1"/></sheets></workbook>"#
    );
    let relations = format!(
        r#"<Relationships xmlns="{PACKAGE_RELATIONSHIPS}"><Relationship Id="rId1" Type="{RELATIONSHIPS}/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="{RELATIONSHIPS}/styles" Target="styles.xml"/><Relationship Id="rId3" Type="{RELATIONSHIPS}/sharedStrings" Target="sharedStrings.xml"/></Relationships>"#
    );
    let sheet = format!(r#"<worksheet xmlns="{MAIN}">{sheet_data}</worksheet>"#);
    let styles = format!(
        r#"<styleSheet xmlns="{MAIN}"><cellXfs count="3"><xf numFmtId="0"/><xf numFmtId="14"/><xf numFmtId="20"/></cellXfs></styleSheet>"#
    );
    let strings = format!(
        r#"<sst xmlns="{MAIN}"><si><t>plain</t></si><si><r><t>ri</t></r><r><t>ch</t></r></si></sst>"#
    );
    write_package(
        path,
        &[
            (
                "[Content_Types].xml",
                r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#,
            ),
            ("xl/workbook.xml", &workbook),
            ("xl/_rels/workbook.xml.rels", &relations),
            ("xl/worksheets/sheet1.xml", &sheet),
            ("xl/styles.xml", &styles),
            ("xl/sharedStrings.xml", &strings),
        ],
    );
}

#[test]
fn values_and_types_survive_a_round_trip() {
    let mut fixture = Fixture::new("round-trip");
    fixture.run(
        "CREATE TABLE a AS SELECT i AS id, i % 3 = 0 AS b, 'v' || i AS s, DATE '2024-01-01' + i::INT AS d, \
         TIMESTAMP '2024-01-01 10:11:12.345678' + INTERVAL (i) MINUTE AS ts, TIME '10:11:12.5' AS t \
         FROM range(5000) r(i)",
    );
    fixture.run("COPY a TO '@/a.xlsx' (HEADER true)");
    assert_eq!(
        fixture.rows("SELECT column_name, column_type FROM (DESCRIBE FROM '@/a.xlsx')"),
        [
            "id|DOUBLE",
            "b|BOOLEAN",
            "s|VARCHAR",
            "d|DATE",
            "ts|TIMESTAMP",
            "t|TIME"
        ]
    );
    // The serial number of a timestamp holds it to about a microsecond.
    assert_eq!(
        fixture.rows(
            "SELECT count(*), sum(id), count_if(b), max(s), max(d), min(ts), max(ts), min(t) FROM '@/a.xlsx'"
        ),
        [
            "5000|12497500.0|1667|v999|2037-09-08|2024-01-01 10:11:12.345678|2024-01-04 21:30:12.345677|10:11:12.5"
        ]
    );
    fixture.run("CREATE TABLE b AS FROM a LIMIT 0; COPY b FROM '@/a.xlsx' (HEADER true)");
    assert_eq!(
        fixture.rows("SELECT count(*) FROM a JOIN b USING (id, b, s, d, t)"),
        ["5000"]
    );
}

#[test]
fn text_keeps_its_markup_characters_and_outer_whitespace() {
    let mut fixture = Fixture::new("text");
    fixture.run(
        "COPY (SELECT NULL::INT AS x, 'a&b<c>\"d''e' AS \"h&<>\", '' AS e, E'\\tx\\ny ' AS ws, 'é漢😀' AS u, \
         'in side' AS i) TO '@/b.xlsx' (HEADER true, SHEET 'S & \"x\"')",
    );
    assert_eq!(
        fixture.rows("SELECT * FROM read_xlsx('@/b.xlsx', sheet = 'S & \"x\"')"),
        ["NULL|a&b<c>\"d'e||\tx\ny |é漢😀|in side"]
    );
    let sheet = part(&fixture.path("b.xlsx"), "xl/worksheets/sheet1.xml");
    assert_eq!(sheet.matches("xml:space=\"preserve\"").count(), 1);
}

/// DuckDB writes the character itself, and no program can open the workbook.
#[test]
fn control_characters_leave_the_workbook_readable() {
    let mut fixture = Fixture::new("control");
    fixture.run("COPY (SELECT 'a' || chr(1) || 'b' AS c) TO '@/c.xlsx' (HEADER true)");
    assert_eq!(fixture.rows("FROM '@/c.xlsx'"), ["a_x0001_b"]);
}

#[test]
fn a_failed_copy_leaves_no_file() {
    let mut fixture = Fixture::new("limit");
    let error = fixture.error("COPY (FROM range(10)) TO '@/l.xlsx' (SHEET_ROW_LIMIT 9)");
    assert!(
        error.contains("XLSX: Sheet row limit of '9' rows exceeded!"),
        "{error}"
    );
    let error = fixture.error("COPY (FROM range(1048577)) TO '@/l.xlsx'");
    assert!(
        error.contains("generally have a limit of '1048576' rows"),
        "{error}"
    );
    assert!(fixture.files().is_empty());
    fixture.run("COPY (FROM range(10)) TO '@/l.xlsx' (SHEET_ROW_LIMIT 10)");
    assert_eq!(fixture.files(), ["l.xlsx"]);
}

#[test]
fn append_and_replace_change_one_sheet() {
    let mut fixture = Fixture::new("append");
    for sql in [
        "COPY (SELECT 1 i) TO '@/m.xlsx' (MODE 'append', SHEET 'A')",
        "COPY (SELECT 2 i, DATE '2024-02-03' d, true b) TO '@/m.xlsx' (MODE 'APPEND', SHEET 'B', HEADER true)",
        "COPY (SELECT 3 i) TO '@/m.xlsx' (MODE append, SHEET 'C&D')",
        "COPY (SELECT 'new' i) TO '@/m.xlsx' (MODE replace, SHEET 'a')",
        "COPY (SELECT 'c2' i) TO '@/m.xlsx' (MODE replace, SHEET 'C&D', USE_TMP_FILE false)",
        "COPY (SELECT 'd' i) TO '@/m.xlsx' (MODE append, SHEET 'D', USE_TMP_FILE false)",
    ] {
        fixture.run(sql);
    }
    for (sheet, header, expected) in [
        ("A", false, "new"),
        ("B", true, "2.0|2024-02-03|true"),
        ("C&D", false, "c2"),
        ("D", false, "d"),
    ] {
        assert_eq!(
            fixture.rows(&format!(
                "FROM read_xlsx('@/m.xlsx', sheet = '{sheet}', header = {header})"
            )),
            [expected],
            "{sheet}"
        );
    }
    for (sql, expected) in [
        (
            "COPY (SELECT 3 i) TO '@/m.xlsx' (MODE append, SHEET 'b')",
            "Sheet 'b' already exists in '@/m.xlsx' (use REPLACE to overwrite)",
        ),
        (
            "COPY (SELECT 3 i) TO '@/m.xlsx' (MODE replace, SHEET 'zz')",
            "Sheet 'zz' not found in '@/m.xlsx' (REPLACE)",
        ),
        (
            "FROM read_xlsx('@/m.xlsx', sheet = 'E')",
            "Did you mean: \"A\", \"B\", \"C&D\", \"D\"",
        ),
        (
            "COPY (SELECT 3 i) TO 's3://b/m.xlsx' (FORMAT xlsx, MODE append)",
            "XLSX MODE 'append' is only supported for local files",
        ),
    ] {
        let error = fixture.error(sql);
        assert!(error.contains(expected), "{sql}: {error}");
    }
    assert_eq!(fixture.files(), ["m.xlsx"]);
}

/// The dates of an appended sheet need styles the workbook lacks; the sheets it has keep theirs.
#[test]
fn append_keeps_the_sheets_of_another_program() {
    let mut fixture = Fixture::new("foreign");
    let path = fixture.path("f.xlsx");
    write_workbook(
        &path,
        r#"<sheetData><row r="1"><c r="A1" s="1"><v>45292</v></c><c r="B1" t="s"><v>1</v></c></row></sheetData>"#,
    );
    let sheet = part(&path, "xl/worksheets/sheet1.xml");
    fixture.run(
        "COPY (SELECT TIMESTAMP '2024-01-02 03:04:05' ts, 1.5 n) TO '@/f.xlsx' (MODE append, SHEET 'T')",
    );
    assert_eq!(part(&path, "xl/worksheets/sheet1.xml"), sheet);
    assert_eq!(fixture.rows("FROM '@/f.xlsx'"), ["2024-01-01|rich"]);
    assert_eq!(
        fixture.rows("FROM read_xlsx('@/f.xlsx', sheet = 'T')"),
        ["2024-01-02 03:04:05|1.5"]
    );
}

#[test]
fn append_obeys_the_file_access_settings() {
    let mut fixture = Fixture::new("access");
    fixture.run("COPY (SELECT 1 i) TO '@/m.xlsx' (SHEET 'A')");
    let before = std::fs::read(fixture.path("m.xlsx")).unwrap();
    fixture.run("SET enable_external_access = false");
    let error = fixture.error("COPY (SELECT 1 i) TO '@/m.xlsx' (FORMAT xlsx, MODE append, SHEET 'B')");
    assert!(error.contains("Permission Error"), "{error}");
    assert_eq!(std::fs::read(fixture.path("m.xlsx")).unwrap(), before);
}

#[test]
fn cells_without_references_follow_each_other() {
    let mut fixture = Fixture::new("references");
    write_workbook(
        &fixture.path("r.xlsx"),
        r#"<sheetData><row><c t="s"><v>0</v></c><c><v>1</v></c></row><row><c t="s"><v>1</v></c><c s="2"><v>0.5</v></c></row></sheetData>"#,
    );
    assert_eq!(
        fixture.rows("FROM read_xlsx('@/r.xlsx', header = false, all_varchar = true)"),
        ["plain|1", "rich|0.5"]
    );
}

#[test]
fn a_damaged_workbook_is_an_error() {
    let mut fixture = Fixture::new("damaged");
    write_workbook(
        &fixture.path("index.xlsx"),
        r#"<sheetData><row r="1"><c r="A1" t="s"><v>99</v></c></row></sheetData>"#,
    );
    write_workbook(&fixture.path("cut.xlsx"), r#"<sheetData><row r="1"><c r="A1">"#);
    write_workbook(&fixture.path("none.xlsx"), "<sheetData/>");
    std::fs::write(fixture.path("text.xlsx"), "a,b\n1,2\n").unwrap();
    std::fs::write(fixture.path("empty.xlsx"), "").unwrap();
    for (name, expected) in [
        ("index", "IO Error"),
        ("cut", "IO Error"),
        ("none", "No rows found in xlsx file"),
        ("text", "Failed to open zip for reading"),
        ("empty", "Failed to open zip for reading"),
    ] {
        let error = fixture.error(&format!("FROM read_xlsx('@/{name}.xlsx')"));
        assert!(error.contains(expected), "{name}: {error}");
    }
}

#[test]
fn ranges_and_empty_rows_bound_the_table() {
    let mut fixture = Fixture::new("ranges");
    write_workbook(
        &fixture.path("g.xlsx"),
        r#"<sheetData><row r="2"><c r="B2"><v>1</v></c><c r="C2"><v>2</v></c></row><row r="4"><c r="B4"><v>3</v></c></row></sheetData>"#,
    );
    for (options, expected) in [
        ("", vec!["1.0|2.0"]),
        (
            ", stop_at_empty = false",
            vec!["1.0|2.0", "NULL|NULL", "3.0|NULL"],
        ),
        (
            ", range = 'B2:C5'",
            vec!["1.0|2.0", "NULL|NULL", "3.0|NULL", "NULL|NULL"],
        ),
        (", range = 'B2:C5', stop_at_empty = true", vec!["1.0|2.0"]),
        (", range = 'C2:C2'", vec!["2.0"]),
    ] {
        assert_eq!(
            fixture.rows(&format!("FROM read_xlsx('@/g.xlsx'{options})")),
            expected,
            "{options}"
        );
    }
}

/// `last_modified` of `read_blob` and `read_text` has the microseconds of the file system.
#[test]
fn files_report_the_fraction_of_their_modification_time() {
    let mut fixture = Fixture::new("modified");
    let path = fixture.path("t.txt");
    std::fs::write(&path, "x").unwrap();
    let modified = std::time::UNIX_EPOCH + std::time::Duration::from_micros(1_700_000_000_123_456);
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    for function in ["read_text", "read_blob"] {
        assert_eq!(
            fixture.rows(&format!(
                "SELECT epoch_us(last_modified) FROM {function}('@/t.txt')"
            )),
            ["1700000000123456"],
            "{function}"
        );
    }
}
