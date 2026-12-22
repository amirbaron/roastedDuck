//! The queries that read the server's catalog. What the server's log shows of them is that of
//! the C++ extension.
use super::super::version::Version;
use super::super::{literal, literals};

fn fill(query: &str, condition: &str) -> String {
    query.replace("${CONDITION}", condition)
}

/// `keyword column IN (schemas)`, or nothing for all schemas.
fn in_schemas(keyword: &str, column: &str, schemas: &[String]) -> String {
    if schemas.is_empty() {
        String::new()
    } else {
        format!("{keyword} {column} IN ({})", literals(schemas))
    }
}

/// Reads everything that schemas have, in one round trip: the schemas themselves, their
/// tables, enums, composite types and indexes. The later results are sorted like the first
/// and start with its key, so that each schema has a range of rows in them.
pub(super) fn catalog(version: Version, schemas: &[String]) -> String {
    let mut sql = fill(SCHEMAS, &in_schemas("WHERE", "pg_namespace.nspname", schemas));
    sql += &tables(version, schemas, None);
    if version.before(8, 3) {
        sql += NO_ENUMS;
    } else {
        sql += &fill(ENUMS, &in_schemas("WHERE", "n.nspname", schemas));
    }
    sql += &fill(COMPOSITE_TYPES, &in_schemas("AND", "n.nspname", schemas));
    sql += &fill(INDEXES, &in_schemas("WHERE", "pg_namespace.nspname", schemas));
    sql
}

/// As [`catalog`], for servers that have the SQL standard's views only. How they describe
/// types and indexes differs.
pub(super) fn standard_catalog(schemas: &[String]) -> String {
    let mut sql = fill(STANDARD_SCHEMAS, &in_schemas("AND", "schema_name", schemas));
    sql += &standard_tables(schemas, None);
    sql += "SELECT NULL, NULL, NULL, NULL LIMIT 0;\n";
    sql += "SELECT NULL, NULL, NULL, NULL, NULL LIMIT 0;\n";
    sql += "SELECT NULL, NULL, NULL LIMIT 0;\n";
    sql
}

/// The columns and unique constraints of tables, those of a table one after the other.
pub(super) fn tables(version: Version, schemas: &[String], table: Option<&str>) -> String {
    let mut condition = in_schemas("AND", "pg_namespace.nspname", schemas);
    if let Some(table) = table {
        condition += &format!("AND relname={}", literal(table));
    }
    let views = if version.redshift() {
        LATE_BINDING_VIEWS
    } else {
        ""
    };
    let query = TABLES
        .replace("${COLUMN_DEFAULT}", &column_default(version))
        .replace("${LATE_BINDING_VIEWS}", views);
    fill(&query, &condition)
}

pub(super) fn standard_tables(schemas: &[String], table: Option<&str>) -> String {
    let mut condition = in_schemas("AND", "table_schema", schemas);
    if let Some(table) = table {
        condition += &format!(" AND table_name={}", literal(table));
    }
    fill(STANDARD_TABLES, &condition)
}

/// 'g' for a generated column, 'd' for one that gets a value if none is inserted.
fn column_default(version: Version) -> String {
    let mut case = String::from("CASE");
    if !version.before(12, 0) {
        case += " WHEN pg_attribute.attgenerated <> '' THEN 'g'";
    }
    if !version.before(10, 0) {
        case += " WHEN pg_attribute.attidentity <> '' THEN 'd'";
    }
    case + " WHEN pg_attribute.atthasdef THEN 'd' END"
}

const SCHEMAS: &str = "
SELECT oid, nspname
FROM pg_namespace
${CONDITION}
ORDER BY oid;
";

const STANDARD_SCHEMAS: &str = "
SELECT schema_name
FROM information_schema.schemata
WHERE schema_name NOT IN ('information_schema', 'pg_catalog', 'pg_toast')
${CONDITION}
ORDER BY schema_name;
";

const TABLES: &str = "
SELECT pg_namespace.oid AS namespace_id, relname, relpages, attname,
    pg_type.typname type_name, atttypmod type_modifier, pg_attribute.attndims ndim,
    attnum, pg_attribute.attnotnull AS notnull, NULL constraint_id,
    NULL constraint_type, NULL constraint_key, type_ns.nspname AS type_schema,
    col_desc.description AS column_comment,
    tbl_desc.description AS table_comment,
    ${COLUMN_DEFAULT} AS column_default
FROM pg_class
JOIN pg_namespace ON relnamespace = pg_namespace.oid
JOIN pg_attribute ON pg_class.oid=pg_attribute.attrelid
JOIN pg_type ON atttypid=pg_type.oid
JOIN pg_namespace type_ns ON pg_type.typnamespace = type_ns.oid
LEFT JOIN pg_description col_desc ON col_desc.objoid=pg_class.oid AND col_desc.objsubid=pg_attribute.attnum
LEFT JOIN pg_description tbl_desc ON tbl_desc.objoid=pg_class.oid AND tbl_desc.objsubid=0
WHERE attnum > 0 AND relkind IN ('r', 'v', 'm', 'f', 'p') ${CONDITION}${LATE_BINDING_VIEWS}
UNION ALL
SELECT pg_namespace.oid AS namespace_id, relname, NULL relpages, NULL attname, NULL type_name,
    NULL type_modifier, NULL ndim, NULL attnum, NULL AS notnull,
    pg_constraint.oid AS constraint_id, contype AS constraint_type,
    conkey AS constraint_key, NULL AS type_schema,
    NULL AS column_comment, NULL AS table_comment, NULL AS column_default
FROM pg_class
JOIN pg_namespace ON relnamespace = pg_namespace.oid
JOIN pg_constraint ON (pg_class.oid=pg_constraint.conrelid)
WHERE relkind IN ('r', 'v', 'm', 'f', 'p') AND contype IN ('p', 'u') ${CONDITION}
ORDER BY namespace_id, relname, attnum, constraint_id;
";

/// Redshift's views `WITH NO SCHEMA BINDING` have no rows in `pg_attribute`. The function that
/// describes their columns formats the type, as in `numeric(10,2)`, which is taken apart here.
const LATE_BINDING_VIEWS: &str = "
UNION ALL
SELECT pg_namespace.oid AS namespace_id, relname, relpages, lbv.col_name AS attname,
    CASE WHEN lbv.paren > 0 THEN RTRIM(SUBSTRING(lbv.col_type, 1, lbv.paren - 1)) ELSE lbv.col_type END AS type_name,
    CASE
        WHEN lbv.paren = 0 THEN -1
        WHEN lbv.col_type LIKE 'numeric(%' OR lbv.col_type LIKE 'decimal(%'
            THEN SPLIT_PART(lbv.type_args, ',', 1)::INTEGER * 65536
                + COALESCE(NULLIF(TRIM(SPLIT_PART(lbv.type_args, ',', 2)), ''), '0')::INTEGER + 4
        WHEN lbv.col_type LIKE 'character varying(%' OR lbv.col_type LIKE 'character(%'
            THEN lbv.type_args::INTEGER + 4
        ELSE -1
    END AS type_modifier,
    0 AS ndim, lbv.col_num AS attnum, false AS notnull, NULL constraint_id,
    NULL constraint_type, NULL constraint_key, NULL AS type_schema,
    NULL AS column_comment,
    tbl_desc.description AS table_comment,
    NULL AS column_default
FROM (
    SELECT view_schema, view_name, col_name, col_type, col_num, STRPOS(col_type, '(') AS paren,
        CASE WHEN STRPOS(col_type, '(') > 0
            THEN SUBSTRING(col_type, STRPOS(col_type, '(') + 1, STRPOS(col_type, ')') - STRPOS(col_type, '(') - 1)
        END AS type_args
    FROM pg_get_late_binding_view_cols()
        cols(view_schema NAME, view_name NAME, col_name NAME, col_type VARCHAR, col_num INTEGER)
) lbv
JOIN pg_namespace ON pg_namespace.nspname = lbv.view_schema
JOIN pg_class ON pg_class.relnamespace = pg_namespace.oid AND pg_class.relname = lbv.view_name
LEFT JOIN pg_description tbl_desc ON tbl_desc.objoid=pg_class.oid AND tbl_desc.objsubid=0
WHERE relkind = 'v' ${CONDITION}";

const STANDARD_TABLES: &str = "
SELECT table_schema AS namespace_id, table_name AS relname, 0 AS relpages, column_name AS attname,
    data_type AS type_name, -1 AS type_modifier, 0 AS ndim, ordinal_position AS attnum,
    CASE WHEN is_nullable = 'NO' THEN 't' ELSE 'f' END AS notnull,
    NULL AS constraint_id, NULL AS constraint_type, NULL AS constraint_key,
    NULL AS type_schema, NULL AS column_comment, NULL AS table_comment,
    CASE WHEN column_default IS NOT NULL THEN 'd' END AS column_default
FROM information_schema.columns
WHERE table_schema NOT IN ('information_schema', 'pg_catalog', 'pg_toast') ${CONDITION}
ORDER BY table_schema, table_name, ordinal_position;
";

const NO_ENUMS: &str = "
SELECT 0 AS oid, 0 AS enumtypid, '' AS typname, '' AS enumlabel
LIMIT 0;
";

const ENUMS: &str = "
SELECT n.oid, enumtypid, typname, enumlabel
FROM pg_enum e
JOIN pg_type t ON e.enumtypid = t.oid
JOIN pg_namespace AS n ON (typnamespace=n.oid)
${CONDITION}
ORDER BY n.oid, enumtypid, enumsortorder;
";

const COMPOSITE_TYPES: &str = "
SELECT n.oid, t.typrelid AS id, t.typname as type, pg_attribute.attname, sub_type.typname,
       sub_type_ns.nspname AS sub_type_schema
FROM pg_type t
JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
JOIN pg_class ON pg_class.oid = t.typrelid
JOIN pg_attribute ON attrelid=t.typrelid
JOIN pg_type sub_type ON (pg_attribute.atttypid=sub_type.oid)
JOIN pg_catalog.pg_namespace sub_type_ns ON sub_type_ns.oid = sub_type.typnamespace
WHERE pg_class.relkind IN ('c', 'r', 'v', 'm', 'f', 'p')
AND t.typtype='c'
AND pg_attribute.attnum > 0
AND NOT pg_attribute.attisdropped
${CONDITION}
ORDER BY n.oid, t.oid, attrelid, attnum;
";

const INDEXES: &str = "
SELECT pg_namespace.oid, tablename, indexname
FROM pg_indexes
JOIN pg_namespace ON (schemaname=nspname)
${CONDITION}
ORDER BY pg_namespace.oid;
";

/// The tables of a schema with what changes if one of them does.
pub(super) const STALENESS: &str = "
SELECT pg_class.oid, relname, pg_class.xmin
FROM pg_class
JOIN pg_namespace ON relnamespace = pg_namespace.oid
WHERE relkind IN ('r', 'v', 'm', 'f', 'p') AND pg_namespace.nspname = ${SCHEMA}
ORDER BY pg_class.oid;
";
