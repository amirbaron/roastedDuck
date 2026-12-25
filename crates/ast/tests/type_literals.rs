//! SQL reconstruction of TYPE values uses a typed NULL as the argument of `get_type`.
use roastedduck_ast::{ParsedExpression, ParsedExpressionKind};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

#[test]
fn type_value_uses_the_represented_type() -> roastedduck_common::Result<()> {
    for ty in [
        LogicalType::INTEGER,
        LogicalType::list(LogicalType::VARCHAR),
        LogicalType::simple(LogicalTypeId::Type),
    ] {
        let expr = ParsedExpression::from_value(&Value::type_value(ty.clone()))?;
        let ParsedExpressionKind::Function(call) = expr.kind else {
            panic!("expected get_type");
        };
        assert_eq!(call.qualified_name.path.last().unwrap().as_bytes(), b"get_type");
        assert_eq!(call.arguments.len(), 1);
        assert_eq!(
            *call.arguments[0].expression,
            ParsedExpression::cast(ParsedExpression::null_constant(), ty)
        );
    }
    Ok(())
}

#[test]
fn empty_enum_has_no_inline_sql_constructor() {
    let empty = LogicalType::enum_type(vec![]);
    let nested = LogicalType::map(LogicalType::INTEGER, LogicalType::list(empty.clone()));
    for ty in [empty, nested] {
        for value in [Value::null(ty.clone()), Value::type_value(ty)] {
            let error = ParsedExpression::from_value(&value).unwrap_err();
            assert_eq!(
                error.raw_message(),
                "The nested value type has no SQL constructor"
            );
        }
    }
}
