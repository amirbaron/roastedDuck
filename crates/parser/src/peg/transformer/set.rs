//! The transform functions of DuckDB's `transform_set.cpp`: `SET` and `RESET`.

use crate::build;

use super::prelude::*;

/// `GetSettingScope`: the scope written before the setting, or `AUTOMATIC`.
fn setting_scope(scope: Option<SetScope>) -> SetScope {
    scope.unwrap_or(SetScope::Automatic)
}

/// A `ResetVariableStatement`: a `SET` without a value.
fn reset_variable(name: impl Into<ByteString>, scope: SetScope) -> SetStatement {
    SetStatement {
        name: name.into(),
        scope,
        value: None,
        from_pragma: false,
    }
}

/// A `SetVariableStatement`.
fn set_variable(name: impl Into<ByteString>, value: ParsedExpression, scope: SetScope) -> SetStatement {
    SetStatement {
        name: name.into(),
        scope,
        value: Some(Box::new(value)),
        from_pragma: false,
    }
}

impl PegTransformer {
    /// The optional `SettingScope` child `index` of `list` (`LOCAL`, `SESSION` or
    /// `GLOBAL`).
    fn optional_setting_scope(list: List<'_>, index: usize) -> Result<Option<SetScope>> {
        list.optional(index)?
            .map(|scope| Self::transform_enum(scope.list()?.choice(0)?))
            .transpose()
    }

    /// `TransformResetStatement`: `RESET ResetTarget`.
    pub(super) fn transform_reset_statement(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let statement: SetStatement = self.transform_child(parse_result.list()?, 1)?;
        Ok(SqlStatement::new(SqlStatementKind::Set(statement)))
    }

    /// `TransformResetTimeZone`: `SettingScope? TIME ZONE`.
    pub(super) fn transform_reset_time_zone(&mut self, parse_result: &ParseResult) -> Result<SetStatement> {
        let scope = Self::optional_setting_scope(parse_result.list()?, 0)?;
        if scope == Some(SetScope::Local) {
            return Err(Error::not_implemented("RESET LOCAL is not implemented."));
        }
        Ok(reset_variable("timezone", setting_scope(scope)))
    }

    /// `TransformResetVariableOrSetting`: `SetVariableOrSetting`.
    pub(super) fn transform_reset_variable_or_setting(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<SetStatement> {
        let setting: SettingInfo = self.transform_child(parse_result.list()?, 0)?;
        if setting.scope == SetScope::Local {
            return Err(Error::not_implemented("RESET LOCAL is not implemented."));
        }
        Ok(reset_variable(setting.name, setting.scope))
    }

    /// `TransformSetAssignment`: `VariableAssign VariableList`.
    pub(super) fn transform_set_assignment(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<Vec<ParsedExpression>> {
        self.transform_child(parse_result.list()?, 1)
    }

    /// `TransformSetSetting`: `SettingScope? SettingName`.
    pub(super) fn transform_set_setting(&mut self, parse_result: &ParseResult) -> Result<SettingInfo> {
        let list = parse_result.list()?;
        Ok(SettingInfo {
            name: self.transform_child(list, 1)?,
            scope: setting_scope(Self::optional_setting_scope(list, 0)?),
        })
    }

    /// `TransformSetStatement`: `SET SetAssignmentOrTimeZone`.
    pub(super) fn transform_set_statement(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let statement: SetStatement = self.transform_child(parse_result.list()?, 1)?;
        Ok(SqlStatement::new(SqlStatementKind::Set(statement)))
    }

    /// `TransformSetSchema`: `SettingScope? SCHEMA StringLiteral` sets `schema`.
    pub(super) fn transform_set_schema(&mut self, parse_result: &ParseResult) -> Result<SetStatement> {
        let list = parse_result.list()?;
        let scope = Self::optional_setting_scope(list, 0)?;
        if scope == Some(SetScope::Local) {
            return Err(Error::not_implemented("SET LOCAL is not implemented."));
        }
        let string_literal: String = self.transform_child(list, 2)?;
        Ok(set_variable(
            "schema",
            build::varchar_constant(&string_literal),
            setting_scope(scope),
        ))
    }

    /// `TransformZoneLocal` and `TransformZoneDefault`: `LOCAL` / `DEFAULT` reset the
    /// time zone.
    pub(super) fn transform_zone_default(&mut self, _parse_result: &ParseResult) -> Result<ParsedExpression> {
        Ok(ParsedExpression::new(
            ExpressionType::ValueDefault,
            ParsedExpressionKind::Default,
        ))
    }

    /// `TransformZoneStringLiteral` and `TransformZoneIdentifier`: the zone name as a
    /// string constant.
    pub(super) fn transform_zone_name(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let child = parse_result.list()?.child(0)?;
        let name: String = match &child.kind {
            ParseResultKind::Identifier(identifier) => identifier.to_string(),
            _ => self.transform(child)?,
        };
        Ok(build::varchar_constant(&name))
    }

    /// `TransformZoneIntervalWithInterval` (`INTERVAL 'text' unit?`) and
    /// `TransformZoneIntervalWithPrecision` (`INTERVAL (precision) 'text'`): the string
    /// cast to `INTERVAL`; the unit and precision are ignored.
    pub(super) fn transform_zone_interval(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let index = if parse_result.name == "ZoneIntervalWithPrecision" { 2 } else { 1 };
        let string_literal: String = self.transform_child(list, index)?;
        if parse_result.name == "ZoneIntervalWithInterval"
            && let Some(interval) = list.optional(2)?
        {
            // the unit is checked (e.g. `HOUR TO MINUTE` is not supported), then ignored
            let _: DatePartSpecifier = self.transform(interval)?;
        }
        Ok(build::cast(
            &LogicalType::INTERVAL,
            build::varchar_constant(&string_literal),
            false,
        ))
    }

    /// `TransformSetTimeZone`: `SettingScope? TIME ZONE ZoneValue` sets (or, for `LOCAL`
    /// / `DEFAULT`, resets) `timezone`.
    pub(super) fn transform_set_time_zone(&mut self, parse_result: &ParseResult) -> Result<SetStatement> {
        let list = parse_result.list()?;
        let scope = Self::optional_setting_scope(list, 0)?;
        if scope == Some(SetScope::Local) {
            return Err(Error::not_implemented("SET LOCAL is not implemented."));
        }
        let scope = setting_scope(scope);
        let zone_value: ParsedExpression = self.transform_child(list, 3)?;
        if matches!(zone_value.kind, ParsedExpressionKind::Default) {
            return Ok(reset_variable("timezone", scope));
        }
        Ok(set_variable("timezone", zone_value, scope))
    }

    /// `TransformSetVariable`: `VariableScope Identifier`.
    pub(super) fn transform_set_variable(&mut self, parse_result: &ParseResult) -> Result<SettingInfo> {
        let list = parse_result.list()?;
        let scope = Self::transform_enum(list.child(0)?)?;
        let name = list.identifier(1)?.to_owned();
        Ok(SettingInfo { name, scope })
    }

    /// `TransformStandardAssignment`: `SetVariableOrSetting SetAssignment`; a column is its
    /// name, `DEFAULT` resets.
    pub(super) fn transform_standard_assignment(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<SetStatement> {
        let list = parse_result.list()?;
        let setting: SettingInfo = self.transform_child(list, 0)?;
        if setting.scope == SetScope::Local {
            return Err(Error::not_implemented("SET LOCAL is not implemented."));
        }
        let values: Vec<ParsedExpression> = self.transform_child(list, 1)?;
        if values.len() > 1 {
            return Err(Error::parser("SET can only contain a single value"));
        }
        let Some(mut value) = values.into_iter().next() else {
            return Err(Error::internal("SET without a value"));
        };
        match &value.kind {
            ParsedExpressionKind::ColumnRef(col_ref) => {
                // A SET value cannot be a column reference.
                let text = if col_ref.column_names.len() > 1 {
                    value.to_sql_bytes()
                } else {
                    col_ref.column_names.last().cloned().unwrap_or_default()
                };
                value = ParsedExpression::constant(Value::try_varchar(&text)?);
            }
            ParsedExpressionKind::Default => {
                return Ok(reset_variable(setting.name, setting.scope));
            }
            _ => {}
        }
        Ok(set_variable(setting.name, value, setting.scope))
    }

    /// `TransformVariableList`: `List(Expression)`.
    pub(super) fn transform_variable_list(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<Vec<ParsedExpression>> {
        parse_result
            .list()?
            .child(0)?
            .list_elements()?
            .into_iter()
            .map(|expr| self.transform(expr))
            .collect()
    }
}
