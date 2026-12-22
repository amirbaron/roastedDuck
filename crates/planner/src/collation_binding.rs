//! Collations (DuckDB's `planner/collation_binding.cpp`): expressions that must compare,
//! group and sort by a normalised form get wrapped in a function computing it.
//!
//! VARCHAR collations (`nocase`, `noaccent`, `nfc`) wrap the string in the collation's
//! function; TIME WITH TIME ZONE compares through `timetz_byte_comparable` and INTERVAL
//! through `normalized_interval`, so `1 month = 30 days` also holds for grouping, sorting
//! and joins.

use roastedduck_catalog::{CatalogType, EntryKind};
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_types::{LogicalType, LogicalTypeId, TypeInfo};

use crate::context::ClientContext;
use crate::expression::{Expression, ExpressionKind};
use crate::function_binder::FunctionBinder;

/// Which collations to apply (DuckDB's `CollationType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollationType {
    /// Every collation.
    AllCollations,
    /// Only collations that can be combined with others (for functions such as `like`).
    CombinableCollations,
}

/// A builtin collation (DuckDB's `CollateCatalogEntry`, registered by
/// `BuiltinFunctions::AddCollation`).
#[derive(Debug)]
struct Collation {
    name: &'static str,
    /// The scalar function computing the collated value.
    function: &'static str,
    /// Whether the collation can be combined with other collations.
    combinable: bool,
}

/// `BuiltinFunctions::Initialize`: `nocase`, `noaccent` and `nfc`.
const COLLATIONS: &[Collation] = &[
    Collation {
        name: "nocase",
        function: "lower",
        combinable: true,
    },
    Collation {
        name: "noaccent",
        function: "strip_accents",
        combinable: true,
    },
    Collation {
        name: "nfc",
        function: "nfc_normalize",
        combinable: false,
    },
];

/// The names of the builtin collations, which are entries of the system catalog's main
/// schema in DuckDB.
pub(crate) fn builtin_collation_names() -> impl Iterator<Item = &'static str> {
    COLLATIONS.iter().map(|collation| collation.name)
}

/// The collation of a VARCHAR type (`StringType::GetCollation`), empty without one.
fn type_collation(ty: &LogicalType) -> &[u8] {
    match ty.info() {
        Some(TypeInfo::String(info)) => &info.collation,
        _ => b"",
    }
}

/// A collation entry, with built-in definitions as a fallback for standalone contexts.
#[derive(Clone, Debug)]
enum ResolvedCollation {
    Builtin(&'static Collation),
    Catalog {
        name: ByteString,
        entry: Box<roastedduck_catalog::CollationEntry>,
    },
}

impl ResolvedCollation {
    fn name(&self) -> &[u8] {
        match self {
            Self::Builtin(collation) => collation.name.as_bytes(),
            Self::Catalog { name, .. } => name,
        }
    }

    fn combinable(&self) -> bool {
        match self {
            Self::Builtin(collation) => collation.combinable,
            Self::Catalog { entry, .. } => entry.combinable,
        }
    }
}

/// Wraps `source` in the single overload of the system function `name`.
fn wrap(context: &ClientContext, name: &str, source: Expression) -> Result<Expression> {
    let entry = context
        .get_entry(
            "system",
            &roastedduck_ast::SchemaKey::main(),
            CatalogType::ScalarFunction,
            name,
            true,
        )?
        .ok_or_else(|| Error::internal(format!("collation function {name} is missing")))?;
    let EntryKind::ScalarFunction(functions) = &entry.entry.kind else {
        return Err(Error::internal(format!("{name} is not a scalar function")));
    };
    let [function] = functions.functions.as_slice() else {
        return Err(Error::internal(format!(
            "{name} should only have a single overload"
        )));
    };
    FunctionBinder::new(context).bind_scalar_overload(function.clone(), vec![source], false)
}

/// `PushVarcharCollation`.
fn push_varchar_collation(
    context: &ClientContext,
    source: Expression,
    ty: &LogicalType,
    kind: CollationType,
) -> Result<(Expression, bool)> {
    if ty.id() != LogicalTypeId::Varchar {
        return Ok((source, false));
    }
    let collation = match type_collation(ty) {
        b"" => context.config.default_collation.as_bytes(),
        collation => collation,
    }
    .to_ascii_lowercase();
    // `Catalog::GetEntry<CollateCatalogEntry>`: a missing collation fails with the
    // catalog's missing-entry error.
    let entries = resolve_collations(&collation, |argument| {
        let entry = context.get_entry(
            "system",
            &roastedduck_ast::SchemaKey::main(),
            CatalogType::Collation,
            argument,
            false,
        )?;
        Ok(entry.and_then(|entry| match &entry.entry.kind {
            EntryKind::Collation(collation) => Some(collation.clone()),
            _ => None,
        }))
    })?;
    if entries.is_empty() {
        return Ok((source, false));
    }
    let alias = source.alias.clone();
    let mut source = source;
    let mut pushed = false;
    for entry in entries {
        if !entry.combinable() && kind == CollationType::CombinableCollations {
            // only apply the (preceding) combinable collations
            break;
        }
        pushed = true;
        source = match entry {
            ResolvedCollation::Builtin(collation) => {
                // The collation's own function object (`CollateCatalogEntry::function`),
                // not the catalog's.
                let mut collated = wrap(context, collation.function, source)?;
                if let ExpressionKind::Function(function) = &mut collated.kind {
                    function.function.clear_catalog_entry();
                }
                collated
            }
            ResolvedCollation::Catalog { entry, .. } => {
                FunctionBinder::new(context).bind_scalar_overload(entry.function, vec![source], false)?
            }
        };
        source.alias.clone_from(&alias);
    }
    Ok((source, pushed))
}

/// Checks that `collation` names collations that can be combined (the check
/// `ExpressionBinder::TestCollation` makes for `SET default_collation`); `extensions` are
/// the collations extensions registered, with whether they are combinable.
pub fn test_collation(collation: &str, extensions: &[(roastedduck_common::ByteString, bool)]) -> Result<()> {
    resolve_collations(&collation.as_bytes().to_ascii_lowercase(), |argument| {
        let extension = extensions.iter().find(|(name, _)| name.as_bytes() == argument);
        if extension.is_none() && !COLLATIONS.iter().any(|entry| entry.name.as_bytes() == argument) {
            return Err(missing_collation(argument, extensions));
        }
        Ok(extension
            .map(|(_, combinable)| roastedduck_catalog::CollationEntry {
                function: roastedduck_function::ScalarFunction::new(
                    "",
                    vec![],
                    LogicalType::VARCHAR,
                    |_, _, _| Ok(()),
                ),
                combinable: *combinable,
                not_required_for_equality: false,
            }))
    })
    .map(|_| ())
}

/// The catalog's error for a collation that does not exist, with the most similar name.
fn missing_collation(name: &[u8], extensions: &[(roastedduck_common::ByteString, bool)]) -> Error {
    let mut names: Vec<&[u8]> = builtin_collation_names().map(str::as_bytes).collect();
    names.extend(extensions.iter().map(|(name, _)| name.as_bytes()));
    names.sort_unstable();
    let mut best = (0.0, None);
    for candidate in names {
        let score = roastedduck_common::string_util::similarity_rating(candidate, name);
        if score > best.0 {
            best = (score, Some(candidate));
        }
    }
    let hint = best.1.map_or_else(roastedduck_common::ByteString::new, |similar| {
        roastedduck_common::byte_format!("\nDid you mean \"{similar}\"?")
    });
    let error = Error::catalog(roastedduck_common::byte_format!(
        "Collation with name {name} does not exist!{hint}"
    ))
        .with_subtype("MISSING_ENTRY")
        .with_extra_info("name", name)
        .with_extra_info("type", "Collation");
    match best.1 {
        Some(similar) => error.with_extra_info("candidates", similar),
        None => error,
    }
}

/// The collations a lowercase `a.b.c` collation applies, combinable ones first;
/// none for the binary collations. `lookup` finds the collations extensions registered.
fn resolve_collations(
    collation: &[u8],
    lookup: impl Fn(&[u8]) -> Result<Option<roastedduck_catalog::CollationEntry>>,
) -> Result<Vec<ResolvedCollation>> {
    if collation.is_empty() || matches!(collation, b"binary" | b"c" | b"posix") {
        return Ok(Vec::new());
    }
    let mut entries: Vec<ResolvedCollation> = Vec::new();
    let mut seen: Vec<&[u8]> = Vec::new();
    for argument in collation.split(|&byte| byte == b'.') {
        if seen.contains(&argument) {
            continue;
        }
        let entry = match lookup(argument)? {
            Some(entry) => ResolvedCollation::Catalog {
                name: argument.into(),
                entry: Box::new(entry),
            },
            None => match COLLATIONS.iter().find(|entry| entry.name.as_bytes() == argument) {
                Some(entry) => ResolvedCollation::Builtin(entry),
                None => {
                    return Err(missing_collation(argument, &[]));
                }
            },
        };
        if entry.combinable() {
            entries.insert(0, entry);
        } else {
            if let Some(last) = entries.last()
                && !last.combinable()
            {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Cannot combine collation types \"{}\" and \"{}\"",
                    last.name(),
                    entry.name()
                )));
            }
            entries.push(entry);
        }
        seen.push(argument);
    }
    Ok(entries)
}

/// Check types first. Repeatedly binding extracts from a wide struct is
/// expensive and most structs contain no fields that change comparison.
fn needs_nested_key(context: &ClientContext, ty: &LogicalType) -> bool {
    let mut pending = vec![ty];
    while let Some(ty) = pending.pop() {
        match ty.id() {
            LogicalTypeId::Varchar
                if !type_collation(ty).is_empty() || !context.config.default_collation.is_empty() =>
            {
                return true;
            }
            LogicalTypeId::TimeTz | LogicalTypeId::Bit | LogicalTypeId::Interval | LogicalTypeId::Variant => {
                return true;
            }
            LogicalTypeId::Struct | LogicalTypeId::Tuple if ty.alias().is_none() => {
                pending.extend(
                    ty.struct_children()
                        .unwrap_or_default()
                        .iter()
                        .map(|(_, child)| child),
                );
            }
            LogicalTypeId::List | LogicalTypeId::Array if ty.alias().is_none() => {
                pending.extend(ty.child_type());
            }
            _ => {}
        }
    }
    false
}

/// Binds a call of the built-in scalar function `name`.
pub fn call(context: &ClientContext, name: &str, arguments: Vec<Expression>) -> Result<Expression> {
    let found = context
        .get_entry(
            "system",
            &roastedduck_ast::SchemaKey::main(),
            CatalogType::ScalarFunction,
            name,
            false,
        )?
        .ok_or_else(|| Error::internal(format!("Missing collation helper {name}")))?;
    let EntryKind::ScalarFunction(functions) = &found.entry.kind else {
        return Err(Error::internal(format!("Expected a scalar function for {name}")));
    };
    FunctionBinder::new(context)
        .bind_scalar_function(functions, arguments, false)?
        .map_err(|error| error.error)
}

/// Bind a single-parameter lambda over the source. The body uses slot zero,
/// so captures and outer query references never need to be evaluated twice.
fn key_lambda(
    context: &ClientContext,
    source: Expression,
    body: Expression,
    list: bool,
) -> Result<(Expression, bool)> {
    let name = if list { "list_transform" } else { "invoke" };
    let Some(found) = context.get_entry(
        "system",
        &roastedduck_ast::SchemaKey::main(),
        CatalogType::ScalarFunction,
        name,
        true,
    )?
    else {
        if list {
            return Ok((source, false));
        }
        return Err(Error::internal("Missing invoke for nested collation"));
    };
    let EntryKind::ScalarFunction(functions) = &found.entry.kind else {
        return Err(Error::internal("Expected a scalar lambda function"));
    };
    let alias = source.alias.clone();
    let lambda_input = roastedduck_function::LambdaInput {
        parameter_names: vec!["x".into()],
        parameter_count: 1,
        return_type: body.return_type.clone(),
    };
    let lambda = Expression::new(
        crate::ExpressionType::Lambda,
        LogicalType::simple(LogicalTypeId::Lambda),
        ExpressionKind::Lambda(Box::new(crate::expression::BoundLambdaExpression {
            parameter_count: 1,
            parameter_names: vec!["x".into()],
            captures: Vec::new(),
            lambda_expr: body,
        })),
    );
    let children = if list {
        vec![source, lambda]
    } else {
        vec![lambda, source]
    };
    let mut bound = FunctionBinder::new(context)
        .with_lambda(lambda_input)
        .bind_scalar_function(functions, children, false)?
        .map_err(|error| error.error)?;
    if let ExpressionKind::Function(function) = &mut bound.kind {
        let index = usize::from(list);
        if function.children.len() <= index {
            return Err(Error::internal("Missing collation lambda argument"));
        }
        let child = function.children.remove(index);
        let ExpressionKind::Lambda(lambda) = child.kind else {
            return Err(Error::internal("Expected a bound collation lambda"));
        };
        if function
            .bind_info
            .as_ref()
            .and_then(|data| {
                data.as_any()
                    .downcast_ref::<roastedduck_function::ListLambdaBindData>()
            })
            .is_none_or(|data| data.has_lambda)
        {
            function.lambda = Some(Box::new(lambda.lambda_expr));
        }
    }
    bound.alias = alias;
    Ok((bound, true))
}

fn push_nested(
    context: &ClientContext,
    source: Expression,
    ty: &LogicalType,
    kind: CollationType,
) -> Result<(Expression, bool)> {
    if !needs_nested_key(context, ty) {
        return Ok((source, false));
    }
    if let Some(child) = ty
        .child_type()
        .or_else(|| ty.array_child().map(|(child, _)| child))
    {
        let parameter = Expression::reference("x", child.clone(), 0);
        let (body, pushed) = push_collation_with(context, parameter, child, kind)?;
        return if pushed {
            key_lambda(context, source, body, true)
        } else {
            Ok((source, false))
        };
    }
    // Rebuild the struct using the transformed field types. A whole NULL
    // struct is distinct from an existing struct whose fields are all NULL.
    let parameter = Expression::reference("x", ty.clone(), 0);
    let tuple = ty.is_unnamed_struct();
    let extract = if tuple {
        "struct_extract"
    } else {
        "struct_extract_at"
    };
    let mut fields = Vec::new();
    let mut pushed = false;
    for (i, (name, child)) in ty.struct_children().unwrap_or_default().iter().enumerate() {
        let index = Expression::constant(roastedduck_types::Value::bigint(i as i64 + 1));
        let field = call(context, extract, vec![parameter.clone(), index])?;
        let (field, changed) = push_collation_with(context, field, child, kind)?;
        pushed |= changed;
        fields.push(field.with_alias(name.clone()));
    }
    if !pushed {
        return Ok((source, false));
    }
    let result = call(context, if tuple { "row" } else { "struct_pack" }, fields)?;
    let case = crate::expression::BoundCaseExpression {
        case_checks: vec![crate::expression::BoundCaseCheck {
            when_expr: Expression::operator(
                crate::ExpressionType::OperatorIsNull,
                LogicalType::BOOLEAN,
                vec![parameter],
            ),
            then_expr: Expression::constant(roastedduck_types::Value::null(result.return_type.clone())),
        }],
        else_expr: result,
    };
    let body = Expression::new(
        crate::ExpressionType::CaseExpr,
        case.else_expr.return_type.clone(),
        ExpressionKind::Case(Box::new(case)),
    );
    key_lambda(context, source, body, false)
}

/// Collations shared by function arguments at corresponding string
/// leaves. A list and its search needle share a level, whereas separate
/// struct fields can legitimately have different collations.
#[derive(Default)]
pub(crate) struct FunctionCollations {
    name: ByteString,
    fields: std::collections::HashMap<Vec<u8>, Self>,
}

impl FunctionCollations {
    pub fn is_empty(&self) -> bool {
        self.name.is_empty() && self.fields.is_empty()
    }

    fn key(ty: &LogicalType, index: usize, name: &ByteString) -> Vec<u8> {
        if ty.is_unnamed_struct() {
            index.to_string().into_bytes()
        } else {
            name.as_bytes().to_ascii_lowercase()
        }
    }

    /// Match by name if both sides have names. Type resolution can
    /// reorder fields or introduce fields absent in one source.
    pub fn extract(&mut self, source: &LogicalType, target: &LogicalType) -> Result<()> {
        use LogicalTypeId as L;
        if source.alias().is_some() || target.alias().is_some() {
            return Ok(());
        }
        match source.id() {
            L::Varchar => {
                let collation = type_collation(source);
                if self.name.is_empty() {
                    self.name = collation.into();
                } else if !collation.is_empty() && self.name.as_bytes() != collation {
                    return Err(Error::binder("Cannot combine types with different collation"));
                }
            }
            L::List | L::Array => {
                if let Some(child) = source.child_type() {
                    let other = if matches!(target.id(), L::List | L::Array) {
                        target.child_type().unwrap_or(child)
                    } else {
                        child
                    };
                    self.extract(child, other)?;
                }
            }
            L::Struct | L::Tuple => {
                let target = if target.is_struct() && target.struct_children().is_some() {
                    target
                } else {
                    source
                };
                let fields = source.struct_children().unwrap_or_default();
                let by_name = !source.is_unnamed_struct() && !target.is_unnamed_struct();
                let mut indices = roastedduck_common::CaseInsensitiveMap::<usize, ByteString>::default();
                if by_name {
                    for (i, (name, _)) in fields.iter().enumerate() {
                        indices.insert(name.clone(), i);
                    }
                }
                for (index, (name, ty)) in target.struct_children().unwrap_or_default().iter().enumerate() {
                    let field = if by_name {
                        indices.get(name).and_then(|&i| fields.get(i))
                    } else {
                        fields.get(index)
                    };
                    if let Some((_, child)) = field {
                        self.fields
                            .entry(Self::key(target, index, name))
                            .or_default()
                            .extract(child, ty)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn apply(&self, ty: &LogicalType) -> LogicalType {
        use LogicalTypeId as L;
        if self.is_empty() || ty.alias().is_some() {
            return ty.clone();
        }
        match ty.id() {
            L::Varchar if !self.name.is_empty() => LogicalType::with_info(
                L::Varchar,
                TypeInfo::String(roastedduck_types::StringTypeInfo { collation: self.name.clone() }),
            ),
            L::List => ty
                .child_type()
                .map_or_else(|| ty.clone(), |child| LogicalType::list(self.apply(child))),
            L::Array => ty.array_child().map_or_else(
                || ty.clone(),
                |(child, len)| LogicalType::array(self.apply(child), len),
            ),
            L::Struct | L::Tuple if !self.fields.is_empty() => {
                let Some(fields) = ty.struct_children() else { return ty.clone() };
                let children = fields.iter().enumerate().map(|(i,(name,ty_child))| {
                    let child = match self.fields.get(&Self::key(ty,i,name)) {
                        Some(field) => field.apply(ty_child),
                        None => ty_child.clone(),
                    };
                    (name.clone(),child)
                }).collect();
                ty.with_struct_children(children)
            }
            _ => ty.clone(),
        }
    }
}

/// Applies the collation `ty` calls for to `source` (DuckDB's
/// `ExpressionBinder::PushCollation`); the flag tells whether one was applied.
pub fn push_collation_with(
    context: &ClientContext,
    source: Expression,
    ty: &LogicalType,
    kind: CollationType,
) -> Result<(Expression, bool)> {
    match ty.id() {
        LogicalTypeId::List | LogicalTypeId::Array | LogicalTypeId::Struct | LogicalTypeId::Tuple
            if ty.alias().is_none() =>
        {
            roastedduck_common::stack::grow(|| push_nested(context, source, ty, kind))
        }
        LogicalTypeId::Varchar => push_varchar_collation(context, source, ty, kind),
        LogicalTypeId::TimeTz => Ok((wrap(context, "timetz_byte_comparable", source)?, true)),
        LogicalTypeId::Bit => Ok((wrap(context, "bitstring_byte_comparable", source)?, true)),
        LogicalTypeId::Interval => Ok((wrap(context, "normalized_interval", source)?, true)),
        LogicalTypeId::Variant => {
            // 2.0.1 `GetVariantCollationFunctions`: VARIANT compares, sorts, groups and hashes
            // through the byte-comparable `variant_comparator` key; `ApplyCollationFunction`
            // keeps the alias of the source.
            let alias = source.alias.clone();
            let mut wrapped = wrap(context, "variant_comparator", source)?;
            wrapped.alias = alias;
            Ok((wrapped, true))
        }
        _ => Ok((source, false)),
    }
}

/// [`push_collation_with`] for every collation, returning only the expression.
pub fn push_collation(context: &ClientContext, source: Expression, ty: &LogicalType) -> Result<Expression> {
    push_collation_with(context, source, ty, CollationType::AllCollations).map(|(expression, _)| expression)
}
