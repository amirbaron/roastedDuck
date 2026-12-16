//! Exact native function/window/collation/LOAD metadata and SQL against C++ 1.5.6.
use roastedduck_ast::{
    CollateExpression, ExpressionType, FunctionExpression, LoadInfo, LoadType, OrderModifier, ParseInfo,
    ParsedExpression, ParsedExpressionKind, WindowBoundary, WindowExcludeMode, WindowExpression,
};
use roastedduck_common::{ByteString, Error, Result, byte_format};
use roastedduck_serde::binary::BinarySerializer;
use roastedduck_serde::{SerializationOptions, Serialize, Serializer};
use roastedduck_types::{LogicalType, LogicalTypeId, StringTypeInfo, TypeInfo, Value};
use std::io::{self, BufRead};
fn decode(hex: &str) -> Result<Vec<u8>> {
    let (pairs, rest) = hex.as_bytes().as_chunks::<2>();
    if !rest.is_empty() {
        return Err(Error::invalid_input("odd hex length"));
    }
    pairs
        .iter()
        .map(
            |p| match (char::from(p[0]).to_digit(16), char::from(p[1]).to_digit(16)) {
                (Some(a), Some(b)) => Ok((a * 16 + b) as u8),
                _ => Err(Error::invalid_input("invalid hex")),
            },
        )
        .collect()
}
/// The frozen wires are DuckDB 1.5.6's, which DuckDB 2.0.1 reproduces at storage version
/// v1.5.0.
fn wire<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let mut writer = BinarySerializer::new(SerializationOptions {
        compatibility: roastedduck_serde::StorageCompatibility::from_version_name("v1.5.0")?,
        ..SerializationOptions::default()
    });
    writer.begin();
    (&mut writer as &mut dyn Serializer).write_property(100, "payload", value)?;
    writer.end();
    Ok(writer.bytes().to_vec())
}
fn outcome(mode: &str, name: ByteString) -> Result<(Vec<u8>, ByteString)> {
    if mode == "string-type" {
        let ty = LogicalType::with_info(
            LogicalTypeId::Varchar,
            TypeInfo::String(StringTypeInfo { collation: name }),
        );
        return Ok((wire(&ty)?, ty.to_bytes()));
    }
    if mode.starts_with("load-") {
        let mut load = LoadInfo {
            filename: "ext".into(),
            repository: "repo".into(),
            version: "v1".into(),
            load_type: LoadType::Install,
            repo_is_alias: false,
            alias: roastedduck_common::ByteString::new(),
            repository_url: String::new(),
            public_keys: Vec::new(),
            on_conflict: roastedduck_ast::OnCreateConflict::ErrorOnConflict,
            missing_ok: false,
            load_after_install: false,
        };
        match mode {
            "load-file" => load.filename = name,
            "load-repository" => load.repository = name,
            "load-version" => load.version = name,
            _ => return Err(Error::invalid_input("unknown load mode")),
        }
        let sql = load.to_sql_bytes();
        let info = Box::new(ParseInfo::Load(Box::new(load)));
        return Ok((wire(&info)?, sql));
    }
    let expr = if mode.starts_with("window-") {
        let qualified_name = match mode {
            "window-name" => roastedduck_ast::QualifiedName::new(name),
            "window-catalog" => {
                roastedduck_ast::QualifiedName::from_parts(name, &roastedduck_ast::SchemaKey::default(), "fn")
            }
            "window-schema" => {
                roastedduck_ast::QualifiedName::from_parts("", &roastedduck_ast::SchemaKey::new(&name), "fn")
            }
            _ => return Err(Error::invalid_input("unknown window mode")),
        };
        let window = WindowExpression {
            qualified_name,
            arguments: Vec::new(),
            partitions: Vec::new(),
            orders: Vec::new(),
            start: WindowBoundary::UnboundedPreceding,
            end: WindowBoundary::CurrentRowRange,
            start_expr: None,
            end_expr: None,
            has_ignore_nulls: false,
            ignore_nulls: false,
            filter_expr: None,
            exclude_clause: WindowExcludeMode::NoOther,
            distinct: false,
            arg_orders: Vec::new(),
            is_legacy_function_call: false,
        };
        ParsedExpression::new(
            ExpressionType::WindowAggregate,
            ParsedExpressionKind::Window(Box::new(window)),
        )
    } else if mode == "collate" {
        ParsedExpression::new(
            ExpressionType::Collate,
            ParsedExpressionKind::Collate(CollateExpression {
                collation: name,
                child: Box::new(ParsedExpression::constant(Value::integer(1))),
            }),
        )
    } else {
        let arguments = vec![roastedduck_ast::FunctionArgument::new(
            ParsedExpression::constant(Value::integer(1)),
        )];
        let mut function = FunctionExpression {
            qualified_name: roastedduck_ast::QualifiedName::new("fn"),
            arguments,
            filter: None,
            order_bys: OrderModifier { orders: Vec::new() },
            distinct: false,
            is_operator: false,
            export_state: false,
            is_legacy_function_call: false,
        };
        match mode {
            "function-name" => function.qualified_name = roastedduck_ast::QualifiedName::new(name),
            "function-catalog" => {
                function.qualified_name = roastedduck_ast::QualifiedName::from_parts(
                    name,
                    &roastedduck_ast::SchemaKey::default(),
                    "fn",
                );
            }
            "function-schema" => {
                function.qualified_name = roastedduck_ast::QualifiedName::from_parts(
                    "",
                    &roastedduck_ast::SchemaKey::new(&name),
                    "fn",
                );
            }
            "postfix" => {
                let mut name = name;
                name.push_bytes("__postfix__postfix");
                function.qualified_name = roastedduck_ast::QualifiedName::new(name);
                function.is_operator = true;
            }
            _ => return Err(Error::invalid_input("unknown function mode")),
        }
        ParsedExpression::new(
            ExpressionType::Function,
            ParsedExpressionKind::Function(Box::new(function)),
        )
    };
    let expr = Box::new(expr);
    Ok((wire(&expr)?, byte_format!("{expr}")))
}
pub fn compare(line: &str) -> Result<()> {
    let f: Vec<_> = line.split('\t').collect();
    if f.len() != 5 {
        return Err(Error::invalid_input("invalid function oracle record"));
    }
    let result = outcome(f[0], decode(f[1])?.into());
    match result {
        Ok((bytes, sql)) if f[3] == "ok" && bytes == decode(f[2])? && sql.as_bytes() == decode(f[4])? => {
            Ok(())
        }
        Err(error) if f[3] == "error" && error.raw_message_bytes() == decode(f[4])? => Ok(()),
        result => Err(Error::internal(format!(
            "function/window mismatch {} name {}: {result:?}",
            f[0], f[1]
        ))),
    }
}
fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let mut count = 0;
    for line in io::stdin().lock().lines() {
        compare(&line?)?;
        count += 1;
    }
    println!("{count} C++ function/window/collation/LOAD comparisons passed");
    Ok(())
}
