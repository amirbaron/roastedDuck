//! The transform functions of DuckDB's `transform_create_index.cpp`: `CREATE INDEX` and
//! the `WITH (name = value, ...)` option lists.

use crate::hash_order::CiHashMap;

use super::create_table::{base_table_ref, create_info, on_create_conflict};
use super::prelude::*;

impl PegTransformer {
    /// `TransformCreateIndexStmt`: `[UNIQUE] INDEX [IF NOT EXISTS] name ON table
    /// [(columns)] [USING type] [(expressions)] [WITH (...)] [WHERE ...]`.
    pub(super) fn transform_create_index_stmt(&mut self, parse_result: &ParseResult) -> Result<CreateInfo> {
        let list = parse_result.list()?;
        let unique = list.has(0)?;
        let constraint_type = if unique {
            IndexConstraintType::Unique
        } else {
            IndexConstraintType::None
        };
        let if_not_exists = list.has(3)?;
        let Some(index_name) = list.optional(4)? else {
            return Err(Error::not_implemented(
                "Please provide an index name, e.g., CREATE INDEX my_name ...",
            ));
        };
        let index_name = index_name.identifier()?.to_owned();
        let table = base_table_ref(self.transform_child(list, 6)?)?;
        let mut index_info = CreateIndexInfo {
            name: index_name.into(),
            table: table.table_name().clone().clone(),
            constraint_type,
            parsed_expressions: Vec::new(),
            scan_types: Vec::new(),
            names: Vec::new(),
            column_ids: Vec::new(),
            options: CaseInsensitiveMap::default(),
            index_type_name: "ART".to_owned().into(),
        };
        let index_type: Option<String> = self.transform_optional(list, 7)?;
        for index_element in list.child(8)?.parens_content()?.list_elements()? {
            let mut expr: ParsedExpression = self.transform(index_element)?;
            // without USING, an unqualified column is qualified with the table
            if index_type.is_none()
                && let ParsedExpressionKind::ColumnRef(column_ref) = &expr.kind
                && column_ref.column_names.len() == 1
            {
                // a new expression, without the location of the original (as in C++)
                expr = ParsedExpression::column_ref(vec![
                    table.table_name().clone(),
                    column_ref.column_names[0].clone(),
                ]);
            }
            if expr.expression_type == ExpressionType::Collate {
                return Err(Error::not_implemented("Index with collation not supported yet!"));
            }
            index_info.parsed_expressions.push(expr);
        }
        if let Some(index_type) = index_type {
            index_info.index_type_name = index_type.into();
        }
        if let Some(with_list) = list.optional(9)? {
            let options_expr: CaseInsensitiveMap<ParsedExpression, ByteString> = self.transform(with_list)?;
            // `index_info->options` is a `case_insensitive_map_t`, filled in the
            // iteration order of the options.
            let mut options: CiHashMap<Value, ByteString> = CiHashMap::default();
            for (name, expr) in options_expr.iter() {
                let ParsedExpressionKind::Constant(const_expr) = &expr.kind else {
                    return Err(Error::invalid_input(
                        "Create index option must be a constant value",
                    ));
                };
                options.set(name.to_owned(), const_expr.value()?.clone());
            }
            index_info.options = options.into_ordered().into_iter().collect();
        }
        if list.has(10)? {
            return Err(Error::not_implemented(
                "Creating partial indexes is not supported currently",
            ));
        }
        let mut info = create_info(
            table.schema_name().clone(),
            CreateInfoKind::Index(Box::new(index_info)),
        );
        info.catalog = table.catalog_name().clone();
        info.on_conflict = on_create_conflict(if_not_exists);
        Ok(info)
    }

    /// `TransformIndexType`: `USING name`.
    pub(super) fn transform_index_type(&mut self, parse_result: &ParseResult) -> Result<String> {
        Ok(parse_result.list()?.identifier(1)?.to_owned())
    }

    /// `TransformIndexElement`: the expression; `ASC` / `DESC` and `NULLS` are ignored.
    pub(super) fn transform_index_element(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        self.transform_child(parse_result.list()?, 0)
    }

    /// `TransformWithList`: `WITH (options)`.
    pub(super) fn transform_with_list(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<CaseInsensitiveMap<ParsedExpression, ByteString>> {
        self.transform_child(parse_result.list()?, 1)
    }

    /// `TransformRelOptionOrOids`.
    pub(super) fn transform_rel_option_or_oids(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<CaseInsensitiveMap<ParsedExpression, ByteString>> {
        self.transform(parse_result.list()?.choice(0)?)
    }

    /// `TransformRelOptionList`: `(name [= value], ...)`, a `case_insensitive_map_t` in
    /// its libc++ iteration order; the first of duplicate names wins.
    pub(super) fn transform_rel_option_list(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<CaseInsensitiveMap<ParsedExpression, ByteString>> {
        let rel_option_list = parse_result.list()?.child(0)?.parens_content()?.list_elements()?;
        let mut result: CiHashMap<ParsedExpression> = CiHashMap::new();
        for rel_option in rel_option_list {
            let (name, value): (String, ParsedExpression) = self.transform(rel_option)?;
            if result.contains_key(&name) {
                return Err(Error::parser(format!("Duplicate option \"{name}\" in WITH clause")));
            }
            result.insert(name, value);
        }
        Ok(result.into_ordered().into_iter().collect())
    }

    /// `TransformOids`: `WITH | WITHOUT OIDS` is not supported.
    pub(super) fn transform_oids(
        &mut self,
        _parse_result: &ParseResult,
    ) -> Result<CaseInsensitiveMap<ParsedExpression, ByteString>> {
        Err(Error::not_implemented("OIDS for index are not yet implemented."))
    }

    /// `TransformRelOptionName`: a dotted name or a string.
    pub(super) fn transform_rel_option_name(&mut self, parse_result: &ParseResult) -> Result<String> {
        self.transform(parse_result.list()?.choice(0)?)
    }

    /// `TransformDottedColLabel`: `ColLabel (. ColLabel)*`, joined by dots.
    pub(super) fn transform_dotted_col_label(&mut self, parse_result: &ParseResult) -> Result<String> {
        let list = parse_result.list()?;
        let mut parts: Vec<String> = vec![self.transform_child(list, 0)?];
        if let Some(labels) = list.optional(1)? {
            for label in labels.repeat()? {
                parts.push(self.transform_child(label.list()?, 1)?);
            }
        }
        Ok(parts.join("."))
    }

    /// `TransformRelOptionArgumentOpt`: `= value`; keywords and strings are string
    /// constants, `NULL` / `NONE` a NULL.
    pub(super) fn transform_rel_option_argument_opt(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        self.transform_child(parse_result.list()?, 1)
    }

    /// `TransformDefArgNull` and `TransformNoneLiteral`: a NULL constant.
    pub(super) fn transform_def_arg_null(&mut self, _parse_result: &ParseResult) -> Result<ParsedExpression> {
        Ok(ParsedExpression::constant(Value::default()))
    }

    /// `TransformDefArgKeyword`: a reserved keyword as a string constant.
    pub(super) fn transform_def_arg_keyword(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let keyword = super::names::name_text(parse_result.list()?.child(0)?)?;
        Ok(ParsedExpression::constant(Value::varchar(keyword)))
    }

    /// `TransformDefArgStringLiteral`: a string constant.
    pub(super) fn transform_def_arg_string_literal(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let text: String = self.transform_child(parse_result.list()?, 0)?;
        Ok(ParsedExpression::constant(Value::varchar(text)))
    }

    /// `TransformRelOption`: `name [= value]`; without a value, NULL.
    pub(super) fn transform_rel_option(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<(String, ParsedExpression)> {
        let list = parse_result.list()?;
        let option_name: String = self.transform_child(list, 0)?;
        let Some(argument) = list.optional(1)? else {
            return Ok((option_name, ParsedExpression::constant(Value::default())));
        };
        let value = self.transform(argument)?;
        Ok((option_name, value))
    }

    /// `TransformIndexName`.
    pub(super) fn transform_index_name(&mut self, parse_result: &ParseResult) -> Result<String> {
        Ok(parse_result.list()?.identifier(0)?.to_owned())
    }
}
