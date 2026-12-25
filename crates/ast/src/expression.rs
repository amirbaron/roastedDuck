//! Hand-written parsed expressions: those whose C++ (de)serialization is hand-written
//! (`custom_implementation` / `constructor_method` in `parsed_expression.json`) —
//! `CastExpression`, `FunctionExpression`, `WindowExpression`, `OperatorExpression`,
//! `StarExpression` — and `BoundExpression`, which only exists while binding.

use std::any::Any;
use std::fmt;
use std::sync::Arc;

use roastedduck_common::{ByteString, CaseInsensitiveMap, OrderedMap};
use roastedduck_serde::{
    DeserializeObject, Deserializer, Error, Result, SerializeObject, Serializer, StorageVersion,
};
use roastedduck_types::{LogicalType, Value};

use crate::{
    ColumnRefExpression, ComparisonExpression, ConjunctionExpression, ExpressionType, FunctionArgument,
    LambdaSyntaxType, OrderByNode, OrderModifier, ParsedExpression, ParsedExpressionKind,
    QualifiedColumnName, QualifiedName, ResultModifier, TypeExpression, WindowBoundary, WindowExcludeMode,
};

impl ColumnRefExpression {
    /// In a table-local expression the first component can be a table
    /// qualifier. Components after the column are nested field names.
    pub fn column_name_index(&self, table: &[u8]) -> usize {
        usize::from(self.column_names.len() > 1 && self.column_names[0].eq_ignore_ascii_case(table))
    }
}

impl ParsedExpression {
    /// Where the expression is in the query text (`GetQueryLocation`).
    pub const fn location(&self) -> roastedduck_common::QueryLocation {
        roastedduck_common::QueryLocation {
            offset: self.query_location,
            length: self.query_location_length,
        }
    }

    pub const fn set_location(&mut self, location: roastedduck_common::QueryLocation) {
        self.query_location = location.offset;
        self.query_location_length = location.length;
    }

    /// An expression without alias or query location.
    pub const fn new(expression_type: ExpressionType, kind: ParsedExpressionKind) -> Self {
        Self {
            expression_type,
            alias: roastedduck_common::ByteString::new(),
            query_location: None,
            query_location_length: 0,
            kind,
        }
    }

    /// A column reference: `column`, `table.column`, ...
    pub fn column_ref<S: Into<roastedduck_common::ByteString>>(names: impl IntoIterator<Item = S>) -> Self {
        Self::new(
            ExpressionType::ColumnRef,
            ParsedExpressionKind::ColumnRef(ColumnRefExpression {
                column_names: names.into_iter().map(Into::into).collect(),
            }),
        )
    }

    /// A call of function `name` with positional arguments
    /// (`FunctionExpression(name, children)`): an alias of a child does not name its argument.
    pub fn function(name: impl AsRef<[u8]>, children: Vec<Self>) -> Self {
        Self::function_with_arguments(
            QualifiedName::new(ByteString::from(name.as_ref())),
            children.into_iter().map(FunctionArgument::new).collect(),
        )
    }

    /// A call of function `name` (`FunctionExpression(qualified_name, arguments)`).
    pub fn function_with_arguments(name: QualifiedName, arguments: Vec<FunctionArgument>) -> Self {
        Self::new(
            ExpressionType::Function,
            ParsedExpressionKind::Function(Box::new(FunctionExpression::new(name, arguments))),
        )
    }

    /// An operator such as `COALESCE` or `IS NOT NULL` (`OperatorExpression`).
    pub fn operator(expression_type: ExpressionType, children: Vec<Self>) -> Self {
        Self::new(
            expression_type,
            ParsedExpressionKind::Operator(OperatorExpression { children }),
        )
    }

    /// A comparison `left <op> right` (`ComparisonExpression`).
    pub fn comparison(expression_type: ExpressionType, left: Self, right: Self) -> Self {
        Self::new(
            expression_type,
            ParsedExpressionKind::Comparison(ComparisonExpression {
                left: Box::new(left),
                right: Box::new(right),
            }),
        )
    }

    /// `left AND right` (`ConjunctionExpression`).
    pub fn and(left: Self, right: Self) -> Self {
        Self::new(
            ExpressionType::ConjunctionAnd,
            ParsedExpressionKind::Conjunction(ConjunctionExpression {
                children: vec![left, right],
            }),
        )
    }

    /// `CAST(child AS cast_type)` to a resolved type (`CastExpression(LogicalType, child)`:
    /// the target is written back as a type expression).
    pub fn cast(child: Self, cast_type: impl std::borrow::Borrow<LogicalType>) -> Self {
        Self::cast_to(child, Self::type_of(cast_type.borrow()), false)
    }

    /// `CAST(child AS target)` / `TRY_CAST` (`CastExpression(target, child, try_cast)`);
    /// `target` is a `TYPE` expression.
    pub fn cast_to(child: Self, target: Self, try_cast: bool) -> Self {
        Self::new(
            ExpressionType::OperatorCast,
            ParsedExpressionKind::Cast(CastExpression {
                child: Box::new(child),
                cast_type: Box::new(target),
                try_cast,
            }),
        )
    }

    /// The `TYPE` expression of a (resolved or UNBOUND) type
    /// (`TypeExpression::FromLogicalType`); an UNBOUND type keeps its query location.
    pub fn type_of(ty: &LogicalType) -> Self {
        if let Some(roastedduck_types::TypeInfo::Unbound(info)) = ty.info()
            && let Ok(expression) = crate::type_expression_from_unbound(info)
        {
            let mut result = Self::type_expression(expression);
            result.query_location = info.query_location;
            result.query_location_length = info.query_location_length;
            return result;
        }
        let target = TypeExpression::from_logical_type(ty)
            .unwrap_or_else(|_| TypeExpression::new(ty.to_string(), Vec::new()));
        Self::type_expression(target)
    }

    /// The type expression of a `TYPE` expression.
    pub fn as_type_expression(&self) -> Option<&TypeExpression> {
        match &self.kind {
            ParsedExpressionKind::Type(ty) => Some(ty),
            _ => None,
        }
    }

    /// A type expression as a parsed expression.
    pub fn type_expression(target: TypeExpression) -> Self {
        Self::new(ExpressionType::Type, ParsedExpressionKind::Type(Box::new(target)))
    }

    /// `*` (`StarExpression`).
    pub fn star() -> Self {
        Self::new(
            ExpressionType::Star,
            ParsedExpressionKind::Star(Box::new(StarExpression {
                relation_name: roastedduck_common::ByteString::new(),
                exclude_list: Vec::new(),
                replace_list: CaseInsensitiveMap::default(),
                rename_list: OrderedMap::default(),
                columns: false,
                expr: None,
            })),
        )
    }

    /// The same expression under an alias (`expr AS alias`).
    #[must_use]
    pub fn with_alias(mut self, alias: impl Into<roastedduck_common::ByteString>) -> Self {
        self.alias = alias.into();
        self
    }

    /// `OperatorExpression::EmptySliceBound`: an omitted bound of `x[a:b]` is the empty
    /// list `list_value()`.
    pub fn empty_slice_bound() -> Self {
        Self::function("list_value", Vec::new())
    }

    /// Whether this is an omitted slice bound (`list_value()`).
    pub fn is_empty_slice_bound(&self) -> bool {
        matches!(&self.kind, ParsedExpressionKind::Function(function)
            if function.qualified_name.name().as_bytes() == b"list_value" && function.arguments.is_empty())
    }
}

/// A sub-tree of a parsed expression that the binder has already bound (DuckDB's
/// `BoundExpression`).
///
/// The binder replaces parsed nodes with their bound form in place, so that when binding
/// fails in a subquery and is retried in an enclosing query, the parts that did bind keep
/// their inner binding. The payload is the binder's own representation, which this crate
/// cannot name; it is never serialized.
#[derive(Clone)]
pub struct BoundExpression {
    /// The binder's bound expression.
    pub payload: Arc<dyn Any + Send + Sync>,
    /// How the bound expression prints (its `ToString`).
    pub text: roastedduck_common::ByteString,
}

impl BoundExpression {
    pub fn new(payload: impl Any + Send + Sync, text: impl Into<roastedduck_common::ByteString>) -> Self {
        Self {
            payload: Arc::new(payload),
            text: text.into(),
        }
    }
}

impl fmt::Debug for BoundExpression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("BoundExpression").field(&self.text).finish()
    }
}

impl PartialEq for BoundExpression {
    /// Bound sub-trees are only equal to themselves.
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.payload, &other.payload)
    }
}

/// `LambdaExpression::FinalizeDeserialization`: arrow lambdas stored before v2.0.0 keep
/// binding (like those stored before v1.3.0), whatever `lambda_syntax` says.
pub(crate) fn finalize_lambda_syntax(
    syntax_type: LambdaSyntaxType,
    deserializer: &dyn Deserializer,
) -> LambdaSyntaxType {
    match (syntax_type, deserializer.storage_version()) {
        (LambdaSyntaxType::SingleArrow, Some(version)) if version < StorageVersion::V2_0_0 => {
            LambdaSyntaxType::SingleArrowStorage
        }
        _ => syntax_type,
    }
}

/// DuckDB's `CastExpression`: `CAST(child AS type)` / `TRY_CAST`.
#[derive(Clone, Debug, PartialEq)]
pub struct CastExpression {
    /// `child` (property 200).
    pub child: Box<ParsedExpression>,
    /// The target: a `TYPE` expression (`type_expr`, property 203, from v2.0.0; a
    /// `LogicalType` as `cast_type`, property 201, before).
    pub cast_type: Box<ParsedExpression>,
    /// `try_cast` (property 202).
    pub try_cast: bool,
}

impl CastExpression {
    /// The target as roastedDuck's UNBOUND type (with the target's query location), which
    /// the binder resolves.
    pub fn target_logical_type(&self) -> roastedduck_common::Result<LogicalType> {
        self.target_type().to_unbound_type_at(
            self.cast_type.query_location,
            self.cast_type.query_location_length,
        )
    }

    /// `TargetType()`: the type expression cast to.
    pub fn target_type(&self) -> &TypeExpression {
        static INVALID: std::sync::OnceLock<TypeExpression> = std::sync::OnceLock::new();
        self.cast_type
            .as_type_expression()
            .unwrap_or_else(|| INVALID.get_or_init(|| TypeExpression::new("INVALID", Vec::new())))
    }
}

impl SerializeObject for CastExpression {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property_with_default(200, "child", &Some(self.child.clone()))?;
        if !serializer.should_serialize(StorageVersion::V2_0_0) {
            // Older versions store the target as a LogicalType: built-in types are
            // resolved, so that a named modifier (a VARCHAR collation) survives.
            let ty = self.target_type().try_default_bind_at(
                self.cast_type.query_location,
                self.cast_type.query_location_length,
            )?;
            serializer.write_property(201, "cast_type", &ty)?;
        }
        serializer.write_property_with_default(202, "try_cast", &self.try_cast)?;
        if serializer.should_serialize(StorageVersion::V2_0_0) {
            serializer.write_property_with_default(203, "type_expr", &Some(self.cast_type.clone()))?;
        }
        Ok(())
    }
}

impl DeserializeObject for CastExpression {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let child: Option<Box<ParsedExpression>> = deserializer.read_property_with_default(200, "child")?;
        let cast_type: LogicalType =
            deserializer.read_property_with_explicit_default(201, "cast_type", LogicalType::INVALID)?;
        let try_cast: bool = deserializer.read_property_with_default(202, "try_cast")?;
        let type_expression: Option<Box<ParsedExpression>> =
            deserializer.read_property_with_default(203, "type_expr")?;
        let child =
            child.ok_or_else(|| Error::serialization("Failed to deserialize CAST expression: no child"))?;
        let cast_type = if let Some(expression) = type_expression {
            if !matches!(expression.kind, ParsedExpressionKind::Type(_)) {
                return Err(Error::serialization(
                    "Failed to deserialize CAST expression: the target is not a type expression",
                ));
            }
            expression
        } else {
            // written by a version that stored the target as a LogicalType
            if cast_type == LogicalType::INVALID {
                return Err(Error::serialization(
                    "Failed to deserialize CAST expression: missing target type",
                ));
            }
            Box::new(ParsedExpression::type_expression(
                TypeExpression::from_logical_type(&cast_type)
                    .map_err(|e| Error::serialization(e.to_string()))?,
            ))
        };
        Ok(Self {
            child,
            cast_type,
            try_cast,
        })
    }
}

/// The arguments of the legacy `children` (named arguments carry their name as alias),
/// else those read from `arguments` (property `arguments_id`); and whether they are
/// legacy.
fn read_arguments(
    deserializer: &mut dyn Deserializer,
    arguments_id: u16,
    children: Vec<ParsedExpression>,
) -> Result<(Vec<FunctionArgument>, bool)> {
    if !children.is_empty() {
        let arguments = children
            .into_iter()
            .map(|child| FunctionArgument::named(child.alias.clone(), child))
            .collect();
        return Ok((arguments, true));
    }
    let arguments: Vec<FunctionArgument> =
        deserializer.read_property_with_default(arguments_id, "arguments")?;
    Ok((arguments, false))
}

/// The arguments as the legacy `children`: each argument's name as its alias.
fn legacy_children(arguments: &[FunctionArgument]) -> Vec<ParsedExpression> {
    arguments
        .iter()
        .map(|argument| (*argument.expression).clone().with_alias(argument.name.clone()))
        .collect()
}

/// DuckDB's `FunctionExpression`: a function call.
#[derive(Clone, Debug, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the flags of DuckDB's FunctionExpression"
)]
pub struct FunctionExpression {
    /// The function's name with its (possibly nested) schema qualification.
    pub qualified_name: QualifiedName,
    /// The arguments, each with an optional name (`name := expr`).
    pub arguments: Vec<FunctionArgument>,
    /// `FILTER (WHERE ...)`.
    pub filter: Option<Box<ParsedExpression>>,
    /// `ORDER BY` of an ordered aggregate.
    pub order_bys: OrderModifier,
    pub distinct: bool,
    pub is_operator: bool,
    pub export_state: bool,
    /// Read from the pre-2.0 `children` (named arguments as aliases).
    pub is_legacy_function_call: bool,
}

impl FunctionExpression {
    /// `FunctionName()`.
    pub fn function_name(&self) -> &ByteString {
        self.qualified_name.name()
    }

    /// The schema qualification as a schema key (the whole schema path of a function of a
    /// nested schema), or empty.
    pub fn schema(&self) -> crate::SchemaKey {
        self.qualified_name.schema_key()
    }

    /// The catalog qualification, or empty.
    pub fn catalog(&self) -> &ByteString {
        self.qualified_name.catalog()
    }

    /// `SetFunctionName`: another name, the same qualification.
    pub fn set_function_name(&mut self, name: impl Into<ByteString>) {
        self.qualified_name = self.qualified_name.with_name(name);
    }

    /// The argument expressions, in order.
    pub fn children(&self) -> impl ExactSizeIterator<Item = &ParsedExpression> + '_ {
        self.arguments.iter().map(|argument| &*argument.expression)
    }

    /// The argument expressions, mutably.
    pub fn children_mut(&mut self) -> impl ExactSizeIterator<Item = &mut ParsedExpression> + '_ {
        self.arguments
            .iter_mut()
            .map(|argument| &mut *argument.expression)
    }

    /// `IsLambdaFunction`: the first lambda argument (except for `->>`).
    pub fn lambda_argument(&self) -> Option<&ParsedExpression> {
        if self.qualified_name.name().as_bytes() == b"->>" {
            return None;
        }
        self.children()
            .find(|child| matches!(child.kind, ParsedExpressionKind::Lambda(_)))
    }
}

impl SerializeObject for FunctionExpression {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        let v2 = serializer.should_serialize(StorageVersion::V2_0_0);
        serializer.write_property_with_default(200, "function_name", self.qualified_name.name())?;
        serializer.write_property_with_default(201, "schema", self.qualified_name.schema())?;
        if !v2 {
            serializer.write_property_with_default(202, "children", &legacy_children(&self.arguments))?;
        }
        serializer.write_property_with_default(203, "filter", &self.filter)?;
        let order_bys = Some(Box::new(ResultModifier::Order(self.order_bys.clone())));
        serializer.write_property_with_default(204, "order_bys", &order_bys)?;
        serializer.write_property_with_default(205, "distinct", &self.distinct)?;
        serializer.write_property_with_default(206, "is_operator", &self.is_operator)?;
        serializer.write_property_with_default(207, "export_state", &self.export_state)?;
        serializer.write_property_with_default(208, "catalog", self.qualified_name.catalog())?;
        if v2 {
            serializer.write_property_with_default(209, "arguments", &self.arguments)?;
        }
        if v2 || self.qualified_name.path.len() > 3 {
            // the catalog/schema properties cannot represent a nested schema path
            serializer.write_property(210, "qualified_name", &self.qualified_name)?;
        }
        if v2 {
            serializer.write_property_with_default(
                211,
                "is_legacy_function_call",
                &self.is_legacy_function_call,
            )?;
        }
        Ok(())
    }
}

impl DeserializeObject for FunctionExpression {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let function_name: ByteString = deserializer.read_property_with_default(200, "function_name")?;
        let schema: ByteString = deserializer.read_property_with_default(201, "schema")?;
        let children: Vec<ParsedExpression> = deserializer.read_property_with_default(202, "children")?;
        let filter = deserializer.read_property_with_default(203, "filter")?;
        let order_bys: Option<Box<ResultModifier>> =
            deserializer.read_property_with_default(204, "order_bys")?;
        let order_bys = match order_bys.map(|modifier| *modifier) {
            None => return Err(Error::serialization("Failed to deserialize FUNCTION expression: missing ORDER BY modifier")),
            Some(ResultModifier::Order(order)) => order,
            Some(_) => {
                return Err(Error::serialization(
                    "Failed to deserialize FUNCTION expression: order_bys is not an ORDER BY modifier",
                ));
            }
        };
        let distinct = deserializer.read_property_with_default(205, "distinct")?;
        let is_operator = deserializer.read_property_with_default(206, "is_operator")?;
        let export_state = deserializer.read_property_with_default(207, "export_state")?;
        let catalog: ByteString = deserializer.read_property_with_default(208, "catalog")?;
        let (arguments, legacy) = read_arguments(deserializer, 209, children)?;
        let qualified_name: QualifiedName = deserializer.read_property_with_explicit_default(
            210,
            "qualified_name",
            QualifiedName::default(),
        )?;
        let qualified_name = qualified_name.or_parts(catalog, schema, function_name);
        let is_legacy: bool = deserializer.read_property_with_default(211, "is_legacy_function_call")?;
        Ok(Self {
            qualified_name,
            arguments,
            filter,
            order_bys,
            distinct,
            is_operator,
            export_state,
            is_legacy_function_call: legacy || is_legacy,
        })
    }
}

/// DuckDB's `WindowExpression`: a window function call.
#[derive(Clone, Debug, PartialEq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the flags of DuckDB's WindowExpression"
)]
pub struct WindowExpression {
    /// The function's name with its qualification.
    pub qualified_name: QualifiedName,
    /// The arguments (2.0: the offset and default of `lead`/`lag` are arguments too).
    pub arguments: Vec<FunctionArgument>,
    /// `PARTITION BY`.
    pub partitions: Vec<ParsedExpression>,
    /// `ORDER BY` of the window.
    pub orders: Vec<OrderByNode>,
    /// `FILTER (WHERE ...)`.
    pub filter_expr: Option<Box<ParsedExpression>>,
    /// Whether `IGNORE NULLS` / `RESPECT NULLS` was written.
    pub has_ignore_nulls: bool,
    pub ignore_nulls: bool,
    pub distinct: bool,
    pub start: WindowBoundary,
    pub end: WindowBoundary,
    pub exclude_clause: WindowExcludeMode,
    pub start_expr: Option<Box<ParsedExpression>>,
    pub end_expr: Option<Box<ParsedExpression>>,
    /// `ORDER BY` of the arguments.
    pub arg_orders: Vec<OrderByNode>,
    /// Read from the pre-2.0 `children`.
    pub is_legacy_function_call: bool,
}

impl WindowExpression {
    /// `FunctionName()`.
    pub fn function_name(&self) -> &ByteString {
        self.qualified_name.name()
    }

    /// The argument expressions, in order.
    pub fn children(&self) -> impl ExactSizeIterator<Item = &ParsedExpression> + '_ {
        self.arguments.iter().map(|argument| &*argument.expression)
    }

    /// The argument expressions, mutably.
    pub fn children_mut(&mut self) -> impl ExactSizeIterator<Item = &mut ParsedExpression> + '_ {
        self.arguments
            .iter_mut()
            .map(|argument| &mut *argument.expression)
    }

    fn is_lead_or_lag(&self) -> bool {
        matches!(self.qualified_name.name().as_bytes(), b"lead" | b"lag")
    }

    /// `SerializedChildren`: before v2.0.0, `lead`/`lag` keep their offset and default in
    /// properties 210 and 211.
    fn serialized_children(&self) -> Vec<ParsedExpression> {
        let count = if self.is_lead_or_lag() {
            self.arguments.len().min(1)
        } else {
            self.arguments.len()
        };
        legacy_children(&self.arguments[..count])
    }

    fn serialized_lead_lag_argument(&self, index: usize) -> Option<Box<ParsedExpression>> {
        (self.is_lead_or_lag() && self.arguments.len() > index)
            .then(|| self.arguments[index].expression.clone())
    }
}

impl SerializeObject for WindowExpression {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        let v2 = serializer.should_serialize(StorageVersion::V2_0_0);
        serializer.write_property_with_default(200, "function_name", self.qualified_name.name())?;
        serializer.write_property_with_default(201, "schema", self.qualified_name.schema())?;
        serializer.write_property_with_default(202, "catalog", self.qualified_name.catalog())?;
        if !v2 {
            serializer.write_property_with_default(203, "children", &self.serialized_children())?;
        }
        serializer.write_property_with_default(204, "partitions", &self.partitions)?;
        serializer.write_property_with_default(205, "orders", &self.orders)?;
        serializer.write_property(206, "start", &self.start)?;
        serializer.write_property(207, "end", &self.end)?;
        serializer.write_property_with_default(208, "start_expr", &self.start_expr)?;
        serializer.write_property_with_default(209, "end_expr", &self.end_expr)?;
        let (offset, default) = if v2 {
            (None, None)
        } else {
            (
                self.serialized_lead_lag_argument(1),
                self.serialized_lead_lag_argument(2),
            )
        };
        serializer.write_property_with_default(210, "offset_expr", &offset)?;
        serializer.write_property_with_default(211, "default_expr", &default)?;
        serializer.write_property_with_default(212, "ignore_nulls", &self.ignore_nulls)?;
        serializer.write_property_with_default(213, "filter_expr", &self.filter_expr)?;
        serializer.write_property_with_explicit_default(
            214,
            "exclude_clause",
            &self.exclude_clause,
            &WindowExcludeMode::NoOther,
        )?;
        serializer.write_property_with_default(215, "distinct", &self.distinct)?;
        serializer.write_property_with_default(216, "arg_orders", &self.arg_orders)?;
        if v2 {
            serializer.write_property_with_default(217, "has_ignore_nulls", &self.has_ignore_nulls)?;
            serializer.write_property_with_default(218, "arguments", &self.arguments)?;
        }
        if v2 || self.qualified_name.path.len() > 3 {
            serializer.write_property(219, "qualified_name", &self.qualified_name)?;
        }
        if v2 {
            serializer.write_property_with_default(
                220,
                "is_legacy_function_call",
                &self.is_legacy_function_call,
            )?;
        }
        Ok(())
    }
}

impl DeserializeObject for WindowExpression {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let function_name: ByteString = deserializer.read_property_with_default(200, "function_name")?;
        let schema: ByteString = deserializer.read_property_with_default(201, "schema")?;
        let catalog: ByteString = deserializer.read_property_with_default(202, "catalog")?;
        let children: Vec<ParsedExpression> = deserializer.read_property_with_default(203, "children")?;
        let legacy = !children.is_empty();
        let mut arguments: Vec<FunctionArgument> = children
            .into_iter()
            .map(|child| FunctionArgument::named(child.alias.clone(), child))
            .collect();
        let partitions = deserializer.read_property_with_default(204, "partitions")?;
        let orders = deserializer.read_property_with_default(205, "orders")?;
        let start = deserializer.read_property(206, "start")?;
        let end = deserializer.read_property(207, "end")?;
        let start_expr = deserializer.read_property_with_default(208, "start_expr")?;
        let end_expr = deserializer.read_property_with_default(209, "end_expr")?;
        // v1.x stores the offset and default of lead and lag here, 2.0 as arguments
        let offset: Option<Box<ParsedExpression>> =
            deserializer.read_property_with_default(210, "offset_expr")?;
        if let Some(offset) = offset {
            arguments.push(FunctionArgument::new(*offset));
        }
        let default: Option<Box<ParsedExpression>> =
            deserializer.read_property_with_default(211, "default_expr")?;
        if let Some(default) = default {
            arguments.push(FunctionArgument::new(*default));
        }
        let ignore_nulls = deserializer.read_property_with_default(212, "ignore_nulls")?;
        let filter_expr = deserializer.read_property_with_default(213, "filter_expr")?;
        let exclude_clause = deserializer.read_property_with_explicit_default(
            214,
            "exclude_clause",
            WindowExcludeMode::NoOther,
        )?;
        let distinct = deserializer.read_property_with_default(215, "distinct")?;
        let arg_orders = deserializer.read_property_with_default(216, "arg_orders")?;
        let has_ignore_nulls = deserializer.read_property_with_default(217, "has_ignore_nulls")?;
        if legacy {
            let _: Vec<FunctionArgument> = deserializer.read_property_with_default(218, "arguments")?;
        } else {
            let new_arguments: Vec<FunctionArgument> =
                deserializer.read_property_with_default(218, "arguments")?;
            if !new_arguments.is_empty() {
                arguments = new_arguments;
            }
        }
        let qualified_name: QualifiedName = deserializer.read_property_with_explicit_default(
            219,
            "qualified_name",
            QualifiedName::default(),
        )?;
        let qualified_name = qualified_name.or_parts(catalog, schema, function_name);
        let is_legacy: bool = deserializer.read_property_with_default(220, "is_legacy_function_call")?;
        Ok(Self {
            qualified_name,
            arguments,
            partitions,
            orders,
            filter_expr,
            has_ignore_nulls,
            ignore_nulls,
            distinct,
            start,
            end,
            exclude_clause,
            start_expr,
            end_expr,
            arg_orders,
            is_legacy_function_call: legacy || is_legacy,
        })
    }
}

/// DuckDB's `OperatorExpression`: `NOT`, `IS NULL`, `COALESCE`, `IN`, array access, ...
#[derive(Clone, Debug, PartialEq)]
pub struct OperatorExpression {
    /// `children` (property 200).
    pub children: Vec<ParsedExpression>,
}

impl OperatorExpression {
    /// Members after those of `ParsedExpression`: before v2.0.0 an omitted bound of an
    /// `ARRAY_SLICE` is written as the legacy constant `INTEGER[] []`.
    pub(crate) fn serialize_with_type(
        &self,
        expression_type: ExpressionType,
        serializer: &mut dyn Serializer,
    ) -> Result<()> {
        if serializer.should_serialize(StorageVersion::V2_0_0)
            || expression_type != ExpressionType::ArraySlice
        {
            return serializer.write_property_with_default(200, "children", &self.children);
        }
        serializer.write_list_property(200, "children", self.children.len(), |serializer, i| {
            let child = &self.children[i];
            if (i == 1 || i == 2) && child.is_empty_slice_bound() {
                // `LegacyEmptySliceBound`: a constant with only its class, type and value
                serializer.on_nullable_begin(true);
                serializer.write_object_with(|serializer| {
                    serializer.write_property(100, "class", &crate::ExpressionClass::Constant)?;
                    serializer.write_property(101, "type", &ExpressionType::ValueConstant)?;
                    serializer.write_property(200, "value", &legacy_empty_slice_bound_value())
                })?;
                serializer.on_nullable_end();
                Ok(())
            } else {
                roastedduck_serde::Serialize::serialize(child, serializer)
            }
        })
    }

    /// `OperatorExpression::Deserialize`: the legacy empty slice bound becomes
    /// `list_value()` again.
    pub(crate) fn deserialize_with_type(
        expression_type: ExpressionType,
        deserializer: &mut dyn Deserializer,
    ) -> Result<Self> {
        let mut children: Vec<ParsedExpression> = deserializer.read_property_with_default(200, "children")?;
        if expression_type == ExpressionType::ArraySlice {
            let legacy = ParsedExpression::from_value(&legacy_empty_slice_bound_value())
                .map_err(|e| Error::serialization(e.to_string()))?;
            for (i, child) in children.iter_mut().enumerate() {
                if (i == 1 || i == 2) && child.kind == legacy.kind {
                    *child = ParsedExpression::empty_slice_bound();
                }
            }
        }
        Ok(Self { children })
    }
}

/// The pre-2.0 encoding of an omitted slice bound: the value `INTEGER[] []`
/// (`LegacyEmptySliceBoundValue`).
fn legacy_empty_slice_bound_value() -> Value {
    Value::list(LogicalType::INTEGER, Vec::new())
}

/// `*`, `t.*`, `COLUMNS(...)` and their `EXCLUDE` / `REPLACE` / `RENAME` clauses
/// (DuckDB's `StarExpression`).
#[derive(Clone, Debug, PartialEq)]
pub struct StarExpression {
    /// The table in `t.*`, or empty.
    pub relation_name: roastedduck_common::ByteString,
    /// `EXCLUDE (...)`: plain and qualified column names, in order.
    pub exclude_list: Vec<QualifiedColumnName>,
    /// `REPLACE (expr AS name, ...)`.
    pub replace_list: CaseInsensitiveMap<ParsedExpression, roastedduck_common::ByteString>,
    /// `RENAME (old AS new, ...)`.
    pub rename_list: OrderedMap<QualifiedColumnName, roastedduck_common::ByteString>,
    /// `COLUMNS(...)` rather than `*`.
    pub columns: bool,
    /// The argument of `COLUMNS(expr)`.
    pub expr: Option<Box<ParsedExpression>>,
}

impl QualifiedColumnName {
    /// An unqualified column name.
    pub fn column(column: impl Into<roastedduck_common::ByteString>) -> Self {
        Self {
            column: column.into(),
            ..Self::default()
        }
    }

    /// Whether a catalog, schema or table is given (DuckDB's `IsQualified`).
    pub fn is_qualified(&self) -> bool {
        !self.catalog.is_empty() || !self.schema.is_empty() || !self.table.is_empty()
    }
}

impl SerializeObject for StarExpression {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property_with_default(200, "relation_name", &self.relation_name)?;
        // Unqualified exclusions are written as plain names, for backwards compatibility;
        // required (written even when empty) below v2.0.0 (`required_until`).
        let plain: Vec<&[u8]> = self
            .exclude_list
            .iter()
            .filter(|name| !name.is_qualified())
            .map(|name| name.column.as_bytes())
            .collect();
        let write_plain = |serializer: &mut dyn Serializer| {
            serializer.write_list_property(201, "exclude_list", plain.len(), |serializer, i| {
                serializer.write_string_bytes(plain[i]);
                Ok(())
            })
        };
        if serializer.should_serialize(StorageVersion::V2_0_0) {
            if !plain.is_empty() || serializer.options().serialize_default_values {
                write_plain(serializer)?;
            }
        } else {
            write_plain(serializer)?;
        }
        serializer.write_property_with_default(202, "replace_list", &self.replace_list)?;
        serializer.write_property_with_default(203, "columns", &self.columns)?;
        serializer.write_property_with_default(204, "expr", &self.expr)?;
        // `unpacked` (205) is no longer written.
        let qualified: Vec<QualifiedColumnName> = self
            .exclude_list
            .iter()
            .filter(|name| name.is_qualified())
            .cloned()
            .collect();
        serializer.write_property_with_default(206, "qualified_exclude_list", &qualified)?;
        serializer.write_property_with_default(207, "rename_list", &self.rename_list)
    }
}

impl StarExpression {
    /// Reads the members and whether the expression was stored as "unpacked"
    /// (`*COLUMNS(...)` before it became an `OPERATOR_UNPACK` around the star).
    fn deserialize_with_unpacked(deserializer: &mut dyn Deserializer) -> Result<(Self, bool)> {
        let relation_name = deserializer.read_property_with_default(200, "relation_name")?;
        let plain: Vec<roastedduck_common::ByteString> =
            deserializer.read_property_with_default(201, "exclude_list")?;
        let replace_list = deserializer.read_property_with_default(202, "replace_list")?;
        let columns = deserializer.read_property_with_default(203, "columns")?;
        let expr = deserializer.read_property_with_default(204, "expr")?;
        let unpacked = deserializer.read_property_with_explicit_default(205, "unpacked", false)?;
        let qualified: Vec<QualifiedColumnName> =
            deserializer.read_property_with_default(206, "qualified_exclude_list")?;
        let rename_list = deserializer.read_property_with_default(207, "rename_list")?;
        let mut exclude_list: Vec<QualifiedColumnName> =
            plain.into_iter().map(QualifiedColumnName::column).collect();
        exclude_list.extend(qualified);
        let star = Self {
            relation_name,
            exclude_list,
            replace_list,
            rename_list,
            columns,
            expr,
        };
        Ok((star, unpacked))
    }

    /// The deserialization arm of `ParsedExpression` for `STAR`: legacy "unpacked" stars
    /// become `OPERATOR_UNPACK(star)` (DuckDB's `DeserializeStarExpression`).
    pub(crate) fn deserialize_kind(
        deserializer: &mut dyn Deserializer,
        expression_type: &mut ExpressionType,
    ) -> Result<ParsedExpressionKind> {
        let (star, unpacked) = Self::deserialize_with_unpacked(deserializer)?;
        if !unpacked {
            return Ok(ParsedExpressionKind::Star(Box::new(star)));
        }
        *expression_type = ExpressionType::OperatorUnpack;
        let child = ParsedExpression::new(ExpressionType::Star, ParsedExpressionKind::Star(Box::new(star)));
        Ok(ParsedExpressionKind::Operator(OperatorExpression {
            children: vec![child],
        }))
    }
}

impl DeserializeObject for StarExpression {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        Self::deserialize_with_unpacked(deserializer).map(|(star, _)| star)
    }
}
