//! The transform functions of DuckDB's `transform_checkpoint.cpp`.

use super::prelude::*;

impl PegTransformer {
    /// `TransformCheckpointStatement`: `FORCE? CHECKPOINT [db]` is `CALL
    /// system.main.[force_]checkpoint([db])`.
    pub(super) fn transform_checkpoint_statement(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<SqlStatement> {
        let list = parse_result.list()?;
        let checkpoint_name = if list.has(0)? {
            "force_checkpoint"
        } else {
            "checkpoint"
        };
        let mut arguments = Vec::new();
        if let Some(catalog_name) = list.optional(2)? {
            arguments.push(FunctionArgument::new(ParsedExpression::string_constant(
                catalog_name.identifier()?,
            )));
        }
        let function = ParsedExpression::function_with_arguments(
            ast::QualifiedName::from_parts("system", &ast::SchemaKey::new("main"), checkpoint_name),
            arguments,
        );
        Ok(SqlStatement::new(SqlStatementKind::Call(CallStatement {
            function: Box::new(function),
        })))
    }
}
