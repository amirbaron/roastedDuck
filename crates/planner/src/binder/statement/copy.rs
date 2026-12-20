//! `COPY ... TO` / `COPY ... FROM` (DuckDB 2.0.1's `bind_copy.cpp` and `bind_helpers.cpp`).

use roastedduck_ast::{
    AggregateHandling, CommonTableExpressionMap, CopyInfo, ExpressionType, InsertColumnOrder,
    InsertStatement, ParsedExpression, ParsedExpressionKind, QueryNode, QueryNodeKind, SelectNode,
    StarExpression, TableRef, TableRefKind,
};
use roastedduck_buffer::parse_memory_limit;
use roastedduck_catalog::{CatalogType, EntryKind};
use roastedduck_common::string_util::candidates_message_bytes;
use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, ErrorKind, Result};
use roastedduck_function::cast::{ValueCast, implicit_cast_cost};
use roastedduck_function::copy::{CopyFromBindInput, CopyFunctionBindInput, CopyToSelectInput, CopyToType};
use roastedduck_function::{CopyFunction, CopyOption, CopyOptionMode};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use super::modify::bind_insert;
use crate::binder::BindScope;
use crate::binder::BoundStatement;
use crate::binder::query_node::bind_node;
use crate::binder::tableref::deduplicate_columns;
use crate::expression::{BoundOrderByNode, Expression, ExpressionKind};
use crate::expression_binder::{
    ExpressionBinder, PartitionPathBinder, RelationBinder, TableFunctionBinder, parameter_not_resolved,
};
use crate::operator::{
    ColumnIndex, CopyFunctionReturnType, CopyOverwriteMode, FilenamePattern, LogicalCopyToFile, LogicalGet,
    LogicalKind, LogicalOperator,
};
use crate::prepared::StatementReturnType;

/// `GetBooleanArg`.
fn boolean_arg(scope: &BindScope<'_>, values: &[Value]) -> Result<bool> {
    let Some(value) = values.first() else {
        return Ok(true);
    };
    let value = value.try_cast_as(&scope.context.casts, &LogicalType::BOOLEAN, false)?;
    Ok(value.as_bool().unwrap_or(false))
}

/// `BindCopyOption`: evaluates one option to its values. A column list option
/// (`IdentifierConversionPolicy::ALLOW`) reads bare names as names, also those that spell a
/// SQL value function such as `user`.
fn bind_copy_option(
    scope: &mut BindScope<'_>,
    name: &[u8],
    expr: Option<&ParsedExpression>,
    column_list: bool,
) -> Result<Vec<Value>> {
    let Some(expr) = expr else {
        return Ok(Vec::new());
    };
    if expr.expression_type == ExpressionType::Star
        && let ParsedExpressionKind::Star(star) = &expr.kind
        && star.relation_name.is_empty()
        && star.exclude_list.is_empty()
        && star.replace_list.is_empty()
        && star.rename_list.is_empty()
        && star.expr.is_none()
        && !star.columns
    {
        return Ok(vec![Value::varchar("*")]);
    }
    let mut expr = expr.clone();
    let bound = {
        let (inner, outer) = scope.split();
        let mut binder = TableFunctionBinder::new(inner, outer, "Copy", "Copy options");
        if column_list {
            binder.accept_sql_value_functions = false;
        }
        binder.bind(&mut expr, true)?
    };
    if bound.has_parameter() {
        return Err(parameter_not_resolved());
    }
    let value = scope.context.evaluator.evaluate_scalar(&bound)?;
    if value.is_null() {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "NULL is not supported as a valid option for COPY option \"{name}\""
        )));
    }
    let ty = value.logical_type();
    // A TUPLE of option values (`(a, b)`) is a list of them.
    if ty.id() == LogicalTypeId::Tuple {
        return Ok(value.children().unwrap_or_default().to_vec());
    }
    Ok(vec![value])
}

/// `ExtractFormat`: the format implied by the file extension.
#[allow(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "the path is lowercased"
)]
fn extract_format(file_path: &[u8]) -> ByteString {
    let mut format = file_path.to_ascii_lowercase();
    if format.ends_with(b".gz") {
        format.truncate(format.len() - 3);
    } else if format.ends_with(b".zst") {
        format.truncate(format.len() - 4);
    }
    match format.iter().rposition(|byte| *byte == b'.') {
        Some(dot) if dot + 1 < format.len() => format[dot + 1..].into(),
        _ => ByteString::new(),
    }
}

/// `Binder::BindCopyFormat`: evaluates the file name and the FORMAT option.
pub(super) fn bind_copy_format(scope: &mut BindScope<'_>, info: &mut CopyInfo) -> Result<()> {
    if let Some(expr) = info.file_path_expression.take() {
        let inputs = bind_copy_option(scope, b"filename", Some(&expr), false)?;
        if inputs.len() != 1 || inputs[0].logical_type().id() != LogicalTypeId::Varchar {
            return Err(Error::binder(
                "Unsupported parameter type for filename: expected e.g. TARGET 'file.parquet'",
            ));
        }
        if !info.file_path.is_empty() {
            return Err(Error::internal(
                "Both a file path and a file path expression were provided for COPY - only one of the two can be provided",
            ));
        }
        info.file_path = inputs[0].to_varchar_bytes()?;
    }
    let format_key = info
        .parsed_options
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(b"format"))
        .map(|(name, _)| name.clone());
    if let Some(key) = format_key {
        let expr = info.parsed_options.remove(&key).flatten();
        let inputs = bind_copy_option(scope, b"format", expr.as_ref(), false)?;
        if inputs.len() != 1 || inputs[0].logical_type().id() != LogicalTypeId::Varchar {
            return Err(Error::parser(
                "Unsupported parameter type for FORMAT: expected e.g. FORMAT 'csv', 'parquet'",
            ));
        }
        info.format = inputs[0].to_varchar_bytes()?.to_ascii_lowercase();
        info.is_format_auto_detected = false;
    }
    if info.is_format_auto_detected && info.format.is_empty() {
        info.format = extract_format(&info.file_path);
    }
    Ok(())
}

/// `Binder::BindCopyOptions`: evaluates the options other than FORMAT; `PARTITION_PATH` stays
/// unbound, it is bound later against the partition columns.
pub(super) fn bind_copy_parsed_options(
    scope: &mut BindScope<'_>,
    info: &mut CopyInfo,
    function: &CopyFunction,
) -> Result<()> {
    let copy_options = if function.options.is_empty() {
        CaseInsensitiveMap::default()
    } else {
        full_copy_options_list(function)
    };
    let parsed = std::mem::take(&mut info.parsed_options);
    for (name, expr) in parsed.iter() {
        if name.eq_ignore_ascii_case(b"partition_path") {
            if expr.is_none() {
                return Err(Error::binder("PARTITION_PATH expects an expression"));
            }
            info.parsed_options.insert(name.to_owned(), expr.clone());
            continue;
        }
        // Column list options accept bare column names, also ones that spell a SQL value
        // function such as `user`.
        let column_list = copy_options
            .get(name)
            .is_some_and(|option| option.ty == LogicalType::list(LogicalType::VARCHAR));
        let inputs = bind_copy_option(scope, name, expr.as_ref(), column_list)?;
        info.options.insert(name.to_owned(), inputs);
    }
    Ok(())
}

/// `BindCopyFormat` and `BindCopyOptions` for a statement whose format is known up front
/// (EXPORT DATABASE).
pub(super) fn bind_copy_options(scope: &mut BindScope<'_>, info: &mut CopyInfo) -> Result<()> {
    bind_copy_format(scope, info)?;
    let function = copy_function(scope, &info.format.clone(), true)?;
    match function {
        Some(function) => bind_copy_parsed_options(scope, info, &function),
        None => bind_copy_parsed_options(scope, info, &CopyFunction::new("")),
    }
}

/// `IsFormatExtensionKnown`.
fn format_extension_error(format: &[u8]) -> Option<Error> {
    const POSTFIXES: [(&str, &str); 9] = [
        ("parquet", "parquet"),
        ("json", "json"),
        ("jsonl", "json"),
        ("ndjson", "json"),
        ("shp", "spatial"),
        ("gpkg", "spatial"),
        ("fgb", "spatial"),
        ("xlsx", "excel"),
        ("avro", "avro"),
    ];
    POSTFIXES.iter().find(|(name, _)| name.as_bytes() == format).map(|(name, extension)| {
        Error::catalog(roastedduck_common::byte_format!(
            "Copy Function with name \"{name}\" is not in the catalog, but it exists in the {extension} extension."
        ))
    })
}

/// Looks up a COPY format in the system catalog.
pub(super) fn copy_function(
    scope: &BindScope<'_>,
    format: &[u8],
    if_exists: bool,
) -> Result<Option<CopyFunction>> {
    let found = scope.context.get_entry(
        "system",
        &roastedduck_ast::SchemaKey::main(),
        CatalogType::CopyFunction,
        format,
        if_exists,
    )?;
    Ok(found.and_then(|found| match &found.entry.kind {
        EntryKind::CopyFunction(function) => Some((**function).clone()),
        _ => None,
    }))
}

/// `GetFullCopyOptionsList`: the format's options with the generic write options.
fn full_copy_options_list(function: &CopyFunction) -> CaseInsensitiveMap<CopyOption> {
    let mut options = CaseInsensitiveMap::default();
    for (name, option) in &function.options {
        options.insert(name.clone(), option.clone());
    }
    let write = |ty: LogicalType| CopyOption::new(ty, CopyOptionMode::WriteOnly);
    for (name, ty) in [
        ("use_tmp_file", LogicalType::BOOLEAN),
        ("overwrite_or_ignore", LogicalType::BOOLEAN),
        ("overwrite", LogicalType::BOOLEAN),
        ("append", LogicalType::BOOLEAN),
        ("filename_pattern", LogicalType::VARCHAR),
        ("file_extension", LogicalType::VARCHAR),
        ("per_thread_output", LogicalType::BOOLEAN),
        ("row_group_size", LogicalType::UBIGINT),
        ("row_group_size_bytes", LogicalType::ANY),
        ("row_groups_per_file", LogicalType::UBIGINT),
        ("file_size_bytes", LogicalType::ANY),
        ("partition_by", LogicalType::list(LogicalType::VARCHAR)),
        ("order_by", LogicalType::ANY),
        ("return_files", LogicalType::BOOLEAN),
        ("preserve_order", LogicalType::BOOLEAN),
        ("return_stats", LogicalType::BOOLEAN),
        ("return_column_types", LogicalType::BOOLEAN),
        ("write_partition_columns", LogicalType::BOOLEAN),
        ("write_empty_file", LogicalType::BOOLEAN),
        ("hive_file_pattern", LogicalType::BOOLEAN),
    ] {
        options.insert(name.to_owned(), write(ty));
    }
    options
}

/// Checks the options against the format's list and casts them to the option types.
fn check_copy_options(scope: &BindScope<'_>, function: &CopyFunction, info: &mut CopyInfo) -> Result<()> {
    let copy_mode = if info.is_from {
        CopyOptionMode::ReadOnly
    } else {
        CopyOptionMode::WriteOnly
    };
    let copy_options = full_copy_options_list(function);
    let mut options = std::mem::take(&mut info.options);
    for (provided_option, values) in options.iter_mut() {
        let Some(copy_option) = copy_options.get(provided_option) else {
            let candidates: Vec<String> = copy_options.iter().map(|(name, _)| name.to_owned()).collect();
            let candidate_str = candidates_message_bytes(
                &roastedduck_common::string_util::top_n_jaro_winkler(&candidates, provided_option),
                b"Candidate options",
            );
            return Err(Error::not_implemented(roastedduck_common::byte_format!(
                "Unrecognized option \"{provided_option}\" for {}\n{candidate_str}",
                info.format
            )));
        };
        if copy_option.mode != CopyOptionMode::ReadWrite && copy_option.mode != copy_mode {
            let (doing, only) = if info.is_from {
                ("reading", "writing")
            } else {
                ("writing", "reading")
            };
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "Option \"{provided_option}\" is not supported for {doing} - only for {only}"
            )));
        }
        if matches!(copy_option.ty.id(), LogicalTypeId::Any | LogicalTypeId::List) {
            continue;
        }
        if values.is_empty() {
            if copy_option.ty.id() == LogicalTypeId::Boolean {
                continue;
            }
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "Copy option \"{provided_option}\" requires an argument of type {}",
                copy_option.ty
            )));
        }
        if values.len() > 1 {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "Copy option \"{provided_option}\" did not expect a list as argument"
            )));
        }
        let original = &values[0];
        if original.is_null() {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "NULL is not supported as a valid option for COPY option \"{provided_option}\""
            )));
        }
        if *original.logical_type() == copy_option.ty {
            continue;
        }
        let original_type = original.logical_type().clone();
        let mut can_cast = implicit_cast_cost(&original_type, &copy_option.ty) >= 0;
        if !can_cast {
            if copy_option.ty.is_numeric() {
                can_cast = original_type.is_numeric();
            } else if copy_option.ty.id() == LogicalTypeId::Boolean {
                can_cast = original_type.is_integral();
            }
            if original_type.id() == LogicalTypeId::Varchar {
                can_cast = true;
            }
        }
        let cast = if can_cast {
            original
                .try_cast_as(&scope.context.casts, &copy_option.ty, false)
                .ok()
        } else {
            None
        };
        let Some(new_value) = cast else {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "Copy option \"{provided_option}\" expected an argument of type {} - the argument \"{}\" of type {original_type} could not be cast as this type",
                copy_option.ty,
                original.to_varchar().unwrap_or_default()
            )));
        };
        values[0] = new_value;
    }
    info.options = options;
    Ok(())
}

/// `ParseColumnsOrdered`: the positions of the named columns, in the given order.
fn parse_columns_ordered(values: &[Value], names: &[ByteString], option: &str) -> Result<Vec<usize>> {
    // A single list argument: its elements (`ConvertVectorToValue`).
    let flattened: Vec<Value>;
    let values = if let [value] = values
        && value.logical_type().id() == LogicalTypeId::List
    {
        flattened = value.children().unwrap_or_default().to_vec();
        flattened.as_slice()
    } else {
        values
    };
    if values.len() == 1 && values[0].as_str() == Some("*") {
        return Ok((0..names.len()).collect());
    }
    if values.is_empty() {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "\"{option}\" expects a column list or * as parameter"
        )));
    }
    let mut texts: Vec<ByteString> = Vec::with_capacity(values.len());
    for value in values {
        let text = value.to_varchar_bytes()?;
        if texts.iter().any(|seen| seen.eq_ignore_ascii_case(&text)) {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "\"{option}\" does now allow duplicate columns (found: {text})"
            )));
        }
        texts.push(text);
    }
    let mut result = Vec::with_capacity(texts.len());
    for text in &texts {
        let Some(index) = names.iter().position(|name| name.eq_ignore_ascii_case(text)) else {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "\"{option}\" expected to find {text}, but it was not found in the table"
            )));
        };
        result.push(index);
    }
    Ok(result)
}

/// `ParseOrderByColumns`: the `ORDER_BY` option, parsed as an ORDER BY list and bound against
/// the query's columns (`BindOrderByNodes` with a `RelationBinder`); column references
/// become references to the query's columns.
fn parse_order_by_columns(
    scope: &mut BindScope<'_>,
    values: &[Value],
    names: &[ByteString],
    types: &[LogicalType],
) -> Result<Vec<BoundOrderByNode>> {
    let mut terms = Vec::with_capacity(values.len());
    for value in values {
        terms.push(value.to_varchar()?);
    }
    let clause = terms.join(", ");
    let options = crate::binder::tableref::client_parser_options(&scope.context);
    let parsed = roastedduck_parser::parse_order_list(&clause, &options)?;
    let table_index = scope.generate_table_index();
    let mut child = scope.binder.child()?;
    child
        .bind_context
        .add_generic_binding(table_index, "__copy_input", names.to_vec(), types.to_vec())?;
    let mut bound_orders = Vec::with_capacity(parsed.len());
    for mut order in parsed {
        let order_type = scope.context.config.resolve_order(order.order_type);
        let null_order = scope.context.config.resolve_null_order(order_type, order.null_order);
        let expression = {
            let mut child_scope = BindScope {
                binder: &mut child,
                outer: Some(scope as &mut dyn crate::binder::Scope),
            };
            let (inner, outer) = child_scope.split();
            let mut binder = RelationBinder::new(inner, outer, "ORDER_BY");
            binder.bind(&mut order.expression, true)?
        };
        let return_type = expression.return_type.clone();
        let expression = crate::collation_binding::push_collation(&scope.context, expression, &return_type)?;
        bound_orders.push(BoundOrderByNode {
            order_type,
            null_order,
            expression,
        });
    }
    // The referenced columns, each once, in order of first reference.
    let mut referenced: Vec<u64> = Vec::new();
    for order in &bound_orders {
        collect_column_refs(&order.expression, table_index, &mut referenced);
    }
    let name_set: Vec<Value> = referenced
        .iter()
        .map(|&column| Value::try_varchar(&names[column as usize]))
        .collect::<Result<_>>()?;
    parse_columns_ordered(&name_set, names, "order_by")?;
    for order in &mut bound_orders {
        replace_column_refs(&mut order.expression, table_index, names);
    }
    Ok(bound_orders)
}

/// The columns of `table_index` an expression references, appended once each.
fn collect_column_refs(expression: &Expression, table_index: u64, result: &mut Vec<u64>) {
    if let ExpressionKind::ColumnRef(column) = &expression.kind
        && column.binding.table_index == table_index
    {
        if !result.contains(&column.binding.column_index) {
            result.push(column.binding.column_index);
        }
        return;
    }
    for child in expression.children() {
        collect_column_refs(child, table_index, result);
    }
}

/// Replaces the column references of `table_index` by references to the input's columns.
fn replace_column_refs(expression: &mut Expression, table_index: u64, names: &[ByteString]) {
    if let ExpressionKind::ColumnRef(column) = &expression.kind
        && column.binding.table_index == table_index
    {
        let index = column.binding.column_index;
        let return_type = expression.return_type.clone();
        *expression = Expression::reference(names[index as usize].clone(), return_type, index);
        return;
    }
    expression.for_each_child_mut(|child| replace_column_refs(child, table_index, names));
}

/// The `DBConfig::ParseMemoryLimit` / UBIGINT value of a byte size option (`ParseBytesArg`).
fn parse_bytes_arg(scope: &BindScope<'_>, name: &[u8], value: &Value) -> Result<u64> {
    let upper = name.to_ascii_uppercase();
    if value.is_null() {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "NULL is not supported as a valid option for COPY option \"{upper}\""
        )));
    }
    let result = if value.logical_type().id() == LogicalTypeId::Varchar {
        let bytes = parse_memory_limit(&value.to_varchar()?)?;
        (bytes != u64::MAX).then_some(bytes)
    } else {
        let Ok(cast) = value.try_cast_as(&scope.context.casts, &LogicalType::UBIGINT, false) else {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Unable to parse bytes from \"{}\" for copy option \"{upper}\" ",
                value.to_varchar().unwrap_or_default()
            )));
        };
        cast.as_u64().filter(|&bytes| bytes != u64::MAX)
    };
    result.ok_or_else(|| {
        Error::binder(roastedduck_common::byte_format!(
            "Copy option \"{upper}\" must be a valid size, not \"{}\"",
            value.to_varchar().unwrap_or_default()
        ))
    })
}

/// The options of `COPY ... TO` the operator handles (DuckDB's `CopyToParsedOptions`).
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct CopyToParsedOptions {
    use_tmp_file: Option<bool>,
    overwrite_mode: Option<CopyOverwriteMode>,
    filename_pattern: Option<FilenamePattern>,
    per_thread_output: Option<bool>,
    batch_size: Option<u64>,
    batch_size_bytes: Option<u64>,
    file_size_bytes: Option<u64>,
    batches_per_file: Option<u64>,
    partition_cols: Vec<usize>,
    order_columns: Vec<BoundOrderByNode>,
    write_partition_columns: Option<bool>,
    write_empty_file: Option<bool>,
    hive_file_pattern: Option<bool>,
    preserve_order: Option<bool>,
    return_type: Option<CopyFunctionReturnType>,
    return_column_types: Option<bool>,
    partition_path: Option<ParsedExpression>,
}

impl CopyToParsedOptions {
    fn per_thread_output(&self) -> bool {
        self.per_thread_output.unwrap_or(false)
    }
    fn write_empty_file(&self) -> bool {
        self.write_empty_file.unwrap_or(true)
    }
    fn overwrite_mode(&self) -> CopyOverwriteMode {
        self.overwrite_mode.unwrap_or(CopyOverwriteMode::ErrorOnConflict)
    }
    fn filename_pattern(&self) -> FilenamePattern {
        self.filename_pattern.clone().unwrap_or_default()
    }
    fn return_type(&self) -> CopyFunctionReturnType {
        let result = self.return_type.unwrap_or(CopyFunctionReturnType::ChangedRows);
        if self.return_column_types.unwrap_or(false) {
            result.with_column_types()
        } else {
            result
        }
    }
    fn set_filename_pattern(&mut self, pattern: impl AsRef<[u8]>) {
        let mut result = FilenamePattern::default();
        result.set_pattern(pattern);
        self.filename_pattern = Some(result);
    }
    fn set_return_type(&mut self, return_type: CopyFunctionReturnType) -> Result<()> {
        if self.return_type.is_some_and(|current| current != return_type) {
            return Err(Error::binder("Can only set one of RETURN_FILES or RETURN_STATS for COPY"));
        }
        self.return_type = Some(return_type);
        Ok(())
    }
    fn rotate(&self) -> bool {
        self.file_size_bytes.is_some() || self.batches_per_file.is_some()
    }
    fn partitioned(&self) -> bool {
        !self.partition_cols.is_empty()
    }
    fn partitioned_or_ordered(&self) -> bool {
        self.partitioned() || !self.order_columns.is_empty()
    }
}

/// `ResolveUseTmpFile`.
fn resolve_use_tmp_file(file_path: &[u8], options: &CopyToParsedOptions) -> Result<bool> {
    if roastedduck_function::file_system::is_remote_file(file_path) {
        return Ok(false);
    }
    if let Some(use_tmp_file) = options.use_tmp_file {
        return Ok(use_tmp_file);
    }
    let is_file_and_exists = if let Some(fs) = roastedduck_function::registered_files::lookup(file_path) {
        fs.is_file(file_path)?
    } else {
        roastedduck_function::file_system::native_path(file_path)?.is_file()
    };
    if options.rotate() || options.per_thread_output() || options.partitioned_or_ordered() {
        return Ok(false);
    }
    if file_path == b"/dev/stdout" {
        return Ok(false);
    }
    Ok(is_file_and_exists)
}

/// `ValidateCopyToOptionCombinations`.
fn validate_copy_to_options(
    options: &CopyToParsedOptions,
    function: &CopyFunction,
    format: &[u8],
) -> Result<()> {
    let user_set_tmp = options.use_tmp_file.is_some();
    if options.overwrite_mode() == CopyOverwriteMode::Append && !options.filename_pattern().has_uuid() {
        return Err(Error::binder(
            "APPEND mode requires a {uuid} label in filename_pattern",
        ));
    }
    let not_implemented = |message: &str| Err(Error::not_implemented(message.to_owned()));
    if user_set_tmp && options.per_thread_output() {
        return not_implemented("Can't combine USE_TMP_FILE and PER_THREAD_OUTPUT for COPY");
    }
    if user_set_tmp && options.rotate() {
        return not_implemented("Can't combine USE_TMP_FILE and FILE_SIZE_BYTES/BATCHES_PER_FILE for COPY");
    }
    if user_set_tmp && options.partitioned() {
        return not_implemented("Can't combine USE_TMP_FILE and PARTITIONED BY for COPY");
    }
    if user_set_tmp && !options.order_columns.is_empty() {
        return not_implemented("Can't combine USE_TMP_FILE and ORDER BY for COPY");
    }
    if options.per_thread_output() && options.partitioned() {
        return not_implemented("Can't combine PER_THREAD_OUTPUT and PARTITIONED BY for COPY");
    }
    if options.per_thread_output() && !options.order_columns.is_empty() {
        return not_implemented("Can't combine PER_THREAD_OUTPUT and ORDER BY for COPY");
    }
    if options.rotate() && (function.prepare_batch.is_none() || function.flush_batch.is_none()) {
        return Err(Error::not_implemented(roastedduck_common::byte_format!(
            "Can't use file rotation (e.g., ROW_GROUPS_PER_FILE) with FORMAT {}",
            &*function.name
        )));
    }
    if !options.write_empty_file() {
        if options.per_thread_output() {
            return not_implemented("Can't combine WRITE_EMPTY_FILE false with PER_THREAD_OUTPUT");
        }
        if options.partitioned() {
            return not_implemented("Can't combine WRITE_EMPTY_FILE false with PARTITIONED BY");
        }
        if !options.order_columns.is_empty() {
            return not_implemented("Can't combine WRITE_EMPTY_FILE false with ORDER BY");
        }
    }
    if options.partition_path.is_some() {
        if !options.partitioned() {
            return Err(Error::binder("PARTITION_PATH requires PARTITION_BY"));
        }
        if options.hive_file_pattern.is_some() {
            return Err(Error::binder(
                "Can't combine HIVE_FILE_PATTERN and PARTITION_PATH for COPY",
            ));
        }
    }
    if options.return_type().base() == CopyFunctionReturnType::WrittenFileStatistics
        && function.copy_to_get_written_statistics.is_none()
    {
        return Err(Error::not_implemented(roastedduck_common::byte_format!(
            "RETURN_STATS is not supported for the \"{format}\" copy format"
        )));
    }
    Ok(())
}

/// Whether `path` is the file (or a WAL file) of an attached database
/// (`DatabaseManager::IsAttachedDatabaseFile`).
fn is_attached_database_file(scope: &BindScope<'_>, path: &[u8]) -> bool {
    fn canonical(path: &[u8]) -> Option<std::path::PathBuf> {
        let path = roastedduck_function::file_system::native_path(path).ok()?;
        if let Ok(resolved) = std::fs::canonicalize(&path) {
            return Some(resolved);
        }
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => std::path::PathBuf::from("."),
        };
        Some(std::fs::canonicalize(parent).ok()?.join(path.file_name()?))
    }
    let Some(target) = canonical(path) else {
        return false;
    };
    let target_bytes = target.as_os_str().as_encoded_bytes().to_vec();
    let mut candidates = vec![target_bytes.clone()];
    for suffix in [b".wal".as_slice(), b".wal.checkpoint", b".wal.recovery"] {
        if let Some(stripped) = target_bytes.strip_suffix(suffix) {
            candidates.push(stripped.to_vec());
        }
    }
    scope.context.catalogs.iter().any(|catalog| {
        let Some(info) = catalog.attach_info() else {
            return false;
        };
        if info.path.is_empty() || info.path.as_bytes() == b":memory:" {
            return false;
        }
        canonical(info.path.as_bytes()).is_some_and(|attached| {
            let attached = attached.as_os_str().as_encoded_bytes();
            candidates.iter().any(|candidate| candidate.as_slice() == attached)
        })
    })
}
/// `SELECT * FROM table` (or the listed columns) for `COPY table TO ...`.
fn table_select(info: &CopyInfo) -> QueryNode {
    let select_list = if info.select_list.is_empty() {
        vec![ParsedExpression::new(
            ExpressionType::Star,
            ParsedExpressionKind::Star(Box::new(StarExpression {
                relation_name: ByteString::new(),
                exclude_list: Vec::new(),
                replace_list: CaseInsensitiveMap::default(),
                rename_list: roastedduck_common::OrderedMap::default(),
                columns: false,
                expr: None,
            })),
        )]
    } else {
        info.select_list
            .iter()
            .map(|name| ParsedExpression::column_ref([name.clone()]))
            .collect()
    };
    QueryNode {
        modifiers: Vec::new(),
        cte_map: CommonTableExpressionMap::default(),
        kind: QueryNodeKind::Select(Box::new(SelectNode {
            select_list,
            from_table: Box::new(TableRef {
                external_dependency: roastedduck_ast::ExternalDependency::default(),
                alias: ByteString::new(),
                sample: None,
                query_location: None,
                kind: TableRefKind::BaseTable(Box::new(roastedduck_ast::BaseTableRef {
                    column_name_alias: Vec::new(),
                    at_clause: None,
                    qualified_name: info.qualified_name.clone(),
                })),
                query_location_length: 0,
            }),
            where_clause: None,
            group_expressions: Vec::new(),
            group_sets: Vec::new(),
            aggregate_handling: AggregateHandling::StandardHandling,
            having: None,
            sample: None,
            qualify: None,
        })),
    }
}

/// `Binder::Bind(CopyStatement &)`.
pub fn bind_copy(scope: &mut BindScope<'_>, info: &mut CopyInfo) -> Result<BoundStatement> {
    bind_copy_as(scope, info, CopyToType::CopyToFile)
}

/// `Binder::Bind(CopyStatement &, CopyToType)`: a COPY, or a table of EXPORT DATABASE.
pub fn bind_copy_as(
    scope: &mut BindScope<'_>,
    info: &mut CopyInfo,
    copy_to_type: CopyToType,
) -> Result<BoundStatement> {
    bind_copy_format(scope, info)?;
    if info.is_from
        && info
            .parsed_options
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(b"partition_path"))
    {
        return Err(Error::invalid_input(
            "Option partition_path is not supported for reading - only for writing",
        ));
    }
    if !info.is_from && info.select_statement.is_none() {
        info.select_statement = Some(Box::new(table_select(info)));
    }
    let function = if let Some(function) =
        copy_function(scope, &info.format.clone(), info.is_format_auto_detected)?
    {
        function
    } else {
        if let Some(error) = format_extension_error(&info.format) {
            return Err(error);
        }
        copy_function(scope, b"csv", false)?.ok_or_else(|| Error::internal("csv copy function missing"))?
    };
    bind_copy_parsed_options(scope, info, &function)?;
    // Formats without an option list (DuckDB's `copy_options == nullptr`) check their
    // options themselves.
    if !function.options.is_empty() {
        check_copy_options(scope, &function, info)?;
    }
    scope.with_properties(|properties| properties.return_type = StatementReturnType::ChangedRows);
    if info.is_from {
        return bind_copy_from(scope, info, &function);
    }
    if let Some(plan) = function.plan.clone() {
        return bind_copy_plan(scope, info, &plan, copy_to_type);
    }
    bind_copy_to(scope, info, &function, copy_to_type)
}

/// `function.plan(binder, stmt)`: binds the COPY the format rewrites `COPY ... TO` into.
fn bind_copy_plan(
    scope: &mut BindScope<'_>,
    info: &CopyInfo,
    plan: &roastedduck_function::copy::CopyPlan,
    copy_to_type: CopyToType,
) -> Result<BoundStatement> {
    let original = info
        .select_statement
        .clone()
        .ok_or_else(|| Error::internal("COPY TO without a query"))?;
    // Bind the query in a separate binder to learn its columns.
    let mut node = original.clone();
    let mut child = scope.binder.child()?;
    let bound = {
        let mut child_scope = BindScope {
            binder: &mut child,
            outer: Some(scope as &mut dyn crate::binder::Scope),
        };
        bind_node(&mut child_scope, &mut node)?
    };
    // Use the field names the subquery exposes after disambiguation,
    // both in the generated struct_pack and in RETURN_COLUMN_TYPES.
    let mut names = bound.names.clone();
    deduplicate_columns(&mut names);
    let rewrite = plan(&roastedduck_function::copy::CopyPlanInput {
        names: &names,
        types: &bound.types,
        options: &info.options,
    })?;
    let select_list = rewrite.select_list;
    let subquery = TableRef {
        external_dependency: roastedduck_ast::ExternalDependency::default(),
        alias: ByteString::new(),
        sample: None,
        query_location: None,
        kind: TableRefKind::Subquery(roastedduck_ast::SubqueryRef {
            subquery: Box::new(roastedduck_ast::SelectStatement {
                node: original,
                named_param_map: CaseInsensitiveMap::default(),
            }),
            column_name_alias: Vec::new(),
        }),
        query_location_length: 0,
    };
    let mut rewritten = info.clone();
    rewritten.format = rewrite.format;
    rewritten.is_format_auto_detected = false;
    rewritten.options = rewrite.options;
    rewritten.select_statement = Some(Box::new(QueryNode {
        modifiers: Vec::new(),
        cte_map: CommonTableExpressionMap::default(),
        kind: QueryNodeKind::Select(Box::new(SelectNode {
            select_list,
            from_table: Box::new(subquery),
            where_clause: None,
            group_expressions: Vec::new(),
            group_sets: Vec::new(),
            aggregate_handling: AggregateHandling::StandardHandling,
            having: None,
            sample: None,
            qualify: None,
        })),
    }));
    let mut result = bind_copy_as(scope, &mut rewritten, copy_to_type)?;
    // A rewrite that re-binds the COPY consumes PARTITION_PATH.
    if rewritten
        .parsed_options
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case(b"partition_path"))
    {
        return Err(Error::not_implemented(roastedduck_common::byte_format!(
            "PARTITION_PATH is not supported for FORMAT \"{}\"",
            info.format
        )));
    }
    // JSON COPY needs the resolved types inside the struct_pack. Rebind
    // only the generated payload call, leaving partition keys untouched.
    if let Some((writer, constants)) = rewrite.payload_writer {
        let payload = result
            .plan
            .children
            .first_mut()
            .and_then(|projection| projection.expressions.first_mut())
            .ok_or_else(|| Error::internal("Missing COPY payload projection"))?;
        let ExpressionKind::Function(call) = &mut payload.kind else {
            return Err(Error::internal("Expected a function in COPY payload projection"));
        };
        let mut children = std::mem::take(&mut call.children);
        children.extend(constants.into_iter().map(Expression::constant));
        let mut bound_payload = crate::function_binder::FunctionBinder::new(&scope.context)
            .bind_scalar_overload(writer, children, false)?;
        bound_payload.alias.clone_from(&payload.alias);
        *payload = bound_payload;
    }
    // `RETURN_COLUMN_TYPES` describes the query the rewrite wraps (`SetJSONCopyQueryColumns`).
    if let LogicalKind::CopyToFile(copy) = &mut result.plan.kind
        && copy.return_type.returns_column_types()
    {
        copy.query_names = names;
        copy.query_types.clone_from(&bound.types);
    }
    Ok(result)
}

/// `Binder::BindCopyTo`.
#[allow(clippy::too_many_lines)]
fn bind_copy_to(
    scope: &mut BindScope<'_>,
    info: &mut CopyInfo,
    function: &CopyFunction,
    copy_to_type: CopyToType,
) -> Result<BoundStatement> {
    let mut node = info
        .select_statement
        .clone()
        .ok_or_else(|| Error::internal("COPY TO without a query"))?;
    let mut select_node = bind_node(scope, &mut node)?;
    let Some(copy_to_bind) = function.copy_to_bind.clone() else {
        return Err(Error::not_implemented(roastedduck_common::byte_format!(
            "COPY TO is not supported for FORMAT \"{}\"",
            info.format
        )));
    };
    let mut parsed = CopyToParsedOptions::default();
    let partition_path_key = info
        .parsed_options
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(b"partition_path"))
        .map(|(name, _)| name.clone());
    if let Some(key) = partition_path_key {
        parsed.partition_path = info.parsed_options.remove(&key).flatten();
    }
    let mut file_extension = function.extension.clone();
    let original_options = std::mem::take(&mut info.options);
    for (name, values) in original_options.iter() {
        let lower = name.to_ascii_lowercase();
        match lower.as_bytes() {
            b"use_tmp_file" => parsed.use_tmp_file = Some(boolean_arg(scope, values)?),
            loption @ (b"overwrite_or_ignore" | b"overwrite" | b"append") => {
                if parsed.overwrite_mode.is_some() {
                    return Err(Error::binder(
                        "Can only set one of OVERWRITE_OR_IGNORE, OVERWRITE or APPEND",
                    ));
                }
                if boolean_arg(scope, values)? {
                    parsed.overwrite_mode = Some(match loption {
                        b"overwrite_or_ignore" => CopyOverwriteMode::OverwriteOrIgnore,
                        b"overwrite" => CopyOverwriteMode::Overwrite,
                        _ => {
                            if parsed.filename_pattern.is_none() {
                                parsed.set_filename_pattern("{uuid}");
                            }
                            CopyOverwriteMode::Append
                        }
                    });
                } else {
                    parsed.overwrite_mode = Some(CopyOverwriteMode::ErrorOnConflict);
                }
            }
            b"filename_pattern" => {
                let Some(value) = values.first() else {
                    return Err(Error::new(ErrorKind::Io, "FILENAME_PATTERN cannot be empty"));
                };
                let value = value.try_cast_as(&scope.context.casts, &LogicalType::VARCHAR, false)?;
                parsed.set_filename_pattern(value.to_varchar_bytes()?);
            }
            b"file_extension" => {
                let Some(value) = values.first() else {
                    return Err(Error::new(ErrorKind::Io, "FILE_EXTENSION cannot be empty"));
                };
                file_extension = value.to_varchar()?;
            }
            b"per_thread_output" => parsed.per_thread_output = Some(boolean_arg(scope, values)?),
            b"batch_size" | b"row_group_size" => {
                let Some(value) = values.first() else {
                    return Err(Error::binder("BATCH_SIZE/ROW_GROUP_SIZE cannot be empty"));
                };
                let batch_size = value
                    .try_cast_as(&scope.context.casts, &LogicalType::UBIGINT, false)?
                    .as_u64()
                    .unwrap_or(0);
                if batch_size == u64::MAX {
                    return Err(Error::binder(roastedduck_common::byte_format!(
                        "BATCH_SIZE/ROW_GROUP_SIZE value {batch_size} is too large"
                    )));
                }
                parsed.batch_size = Some(batch_size);
            }
            b"batch_size_bytes" | b"row_group_size_bytes" => {
                let Some(value) = values.first() else {
                    return Err(Error::binder(
                        "BATCH_SIZE_BYTES/ROW_GROUP_SIZE_BYTES cannot be empty",
                    ));
                };
                parsed.batch_size_bytes = Some(parse_bytes_arg(scope, name.as_bytes(), value)?);
            }
            b"file_size_bytes" => {
                let Some(value) = values.first() else {
                    return Err(Error::binder("FILE_SIZE_BYTES cannot be empty"));
                };
                if function.copy_to_file_size.is_none() {
                    return Err(Error::binder(roastedduck_common::byte_format!(
                        "FILE_SIZE_BYTES not implemented for {}",
                        &*function.name
                    )));
                }
                parsed.file_size_bytes = Some(parse_bytes_arg(scope, name.as_bytes(), value)?);
            }
            b"batches_per_file" | b"row_groups_per_file" => {
                let Some(value) = values.first() else {
                    return Err(Error::binder(
                        "BATCHES_PER_FILE/ROW_GROUPS_PER_FILE cannot be empty",
                    ));
                };
                let batches = value
                    .try_cast_as(&scope.context.casts, &LogicalType::UBIGINT, false)?
                    .as_u64()
                    .unwrap_or(0);
                if batches == 0 || batches == u64::MAX {
                    return Err(Error::binder(
                        "BATCHES_PER_FILE/ROW_GROUPS_PER_FILE must be a positive number",
                    ));
                }
                parsed.batches_per_file = Some(batches);
            }
            b"partition_by" => {
                parsed.partition_cols = parse_columns_ordered(values, &select_node.names, "partition_by")?;
            }
            b"order_by" => {
                parsed.order_columns =
                    parse_order_by_columns(scope, values, &select_node.names, &select_node.types)?;
            }
            b"return_files" => {
                if boolean_arg(scope, values)? {
                    parsed.set_return_type(CopyFunctionReturnType::ChangedRowsAndFileList)?;
                }
            }
            b"preserve_order" => parsed.preserve_order = Some(boolean_arg(scope, values)?),
            b"return_stats" => {
                if boolean_arg(scope, values)? {
                    parsed.set_return_type(CopyFunctionReturnType::WrittenFileStatistics)?;
                }
            }
            b"return_column_types" => parsed.return_column_types = Some(boolean_arg(scope, values)?),
            b"write_partition_columns" => parsed.write_partition_columns = Some(boolean_arg(scope, values)?),
            b"write_empty_file" => parsed.write_empty_file = Some(boolean_arg(scope, values)?),
            b"hive_file_pattern" => parsed.hive_file_pattern = Some(boolean_arg(scope, values)?),
            _ => {
                info.options.insert(name.to_owned(), values.clone());
            }
        }
    }
    validate_copy_to_options(&parsed, function, &info.format)?;
    let use_tmp_file = resolve_use_tmp_file(&info.file_path, &parsed)?;
    let return_type = parsed.return_type();
    let write_partition_columns = parsed.write_partition_columns.unwrap_or(false);
    // RETURN_COLUMN_TYPES describes the query before the copy function can change its types
    // (e.g., CSV casts every column to VARCHAR), with the names the copy writes.
    let (query_names, query_types) = if return_type.returns_column_types() {
        let mut names = select_node.names.clone();
        deduplicate_columns(&mut names);
        (names, select_node.types.clone())
    } else {
        (Vec::new(), Vec::new())
    };
    // The format may cast columns it cannot write (`copy_to_select`): a projection on
    // top of the query.
    if let Some(copy_to_select) = &function.copy_to_select {
        let input = CopyToSelectInput {
            names: &select_node.names,
            types: &select_node.types,
            options: &info.options,
            copy_to_type,
            binder: Some(scope.context.as_ref() as &dyn std::any::Any),
        };
        if let Some(new_types) = copy_to_select(&input)? {
            let bindings = select_node.plan.column_bindings();
            let mut select_list = Vec::with_capacity(new_types.len());
            for (((name, source), target), binding) in select_node
                .names
                .iter()
                .zip(&select_node.types)
                .zip(&new_types)
                .zip(bindings)
            {
                let column = Expression::column_ref(name.clone(), source.clone(), binding, 0);
                select_list.push(
                    crate::function_binder::add_cast_to_type(&scope.context, column, target, false)?
                        .with_alias(name.clone()),
                );
            }
            let plan = std::mem::replace(
                &mut select_node.plan,
                LogicalOperator::new(LogicalKind::DummyScan { table_index: 0 }),
            );
            select_node.plan = LogicalOperator::projection(scope.generate_table_index(), select_list, plan);
            select_node.types = new_types;
        }
    }
    let mut unique_column_names = select_node.names.clone();
    deduplicate_columns(&mut unique_column_names);
    let file_path = info.file_path.clone();
    if !file_path.is_empty()
        && !roastedduck_function::file_system::is_remote_file(&file_path)
        && is_attached_database_file(scope, &file_path)
    {
        // Writing to the file of an attached database would corrupt it.
        return Err(Error::binder(roastedduck_common::byte_format!(
            "Cannot COPY to \"{file_path}\": the file belongs to an attached database"
        )));
    }
    // `ValidateCopyToOutputColumns`.
    if !write_partition_columns && parsed.partition_cols.len() == select_node.names.len() {
        return Err(Error::not_implemented(
            "No column to write as all columns are specified as partition columns. WRITE_PARTITION_COLUMNS option can be used to write partition columns.",
        ));
    }
    let names_to_write =
        LogicalCopyToFile::without_partitions(&unique_column_names, &parsed.partition_cols, write_partition_columns);
    let types_to_write =
        LogicalCopyToFile::without_partitions(&select_node.types, &parsed.partition_cols, write_partition_columns);
    let mut bind_input = CopyFunctionBindInput {
        options: &info.options,
        file_path: &info.file_path,
        format: &info.format,
        file_extension,
        binder: Some(scope.context.as_ref() as &dyn std::any::Any),
    };
    let bind_data = copy_to_bind(&mut bind_input, &names_to_write, &types_to_write)?;
    let file_extension = bind_input.file_extension;
    let partition_path_expression = match parsed.partition_path.take() {
        Some(mut expr) => {
            let bound = {
                let (inner, outer) = scope.split();
                let mut binder = PartitionPathBinder::new(
                    inner,
                    outer,
                    &select_node.names,
                    &select_node.types,
                    &parsed.partition_cols,
                );
                binder.bind(&mut expr, true)?
            };
            if bound.has_parameter() {
                return Err(parameter_not_resolved());
            }
            Some(bound)
        }
        None => None,
    };
    let rotate = parsed.rotate();
    let partition_output = parsed.partitioned_or_ordered();
    // This must be set.
    let batch_size = parsed.batch_size.or_else(|| {
        function
            .desired_batch_size
            .as_ref()
            .map(|size| size(bind_data.as_ref()))
            .filter(|&size| size != 0)
    });
    let copy = LogicalCopyToFile {
        table_index: scope.generate_table_index(),
        function: function.clone(),
        bind_data,
        file_path,
        use_tmp_file,
        overwrite_mode: parsed.overwrite_mode(),
        filename_pattern: parsed.filename_pattern(),
        file_extension,
        per_thread_output: parsed.per_thread_output(),
        file_size_bytes: parsed.file_size_bytes,
        batch_size,
        batch_size_bytes: parsed.batch_size_bytes,
        batches_per_file: parsed.batches_per_file,
        rotate,
        partition_output,
        write_partition_columns,
        partition_columns: std::mem::take(&mut parsed.partition_cols),
        order_columns: std::mem::take(&mut parsed.order_columns),
        partition_path_expression,
        write_empty_file: parsed.write_empty_file(),
        hive_file_pattern: parsed.hive_file_pattern.unwrap_or(true),
        preserve_order: parsed.preserve_order,
        return_type,
        query_names,
        query_types,
        names: unique_column_names,
        expected_types: select_node.types.clone(),
        copy_info: Box::new(info.clone()),
    };
    scope.with_properties(|properties| {
        properties.return_type = if return_type == CopyFunctionReturnType::ChangedRows {
            StatementReturnType::ChangedRows
        } else {
            StatementReturnType::QueryResult
        };
    });
    let plan =
        LogicalOperator::new(LogicalKind::CopyToFile(Box::new(copy))).with_children(vec![select_node.plan]);
    Ok(BoundStatement::new(
        plan,
        return_type.names(),
        return_type.types(),
    ))
}


/// `Binder::BindCopyFrom`: an `INSERT INTO table SELECT * FROM <empty rows>` is bound (with
/// the table's triggers, which fire for a COPY as for an INSERT), and the source of the empty
/// rows is replaced by the format's reader.
fn bind_copy_from(
    scope: &mut BindScope<'_>,
    info: &CopyInfo,
    function: &CopyFunction,
) -> Result<BoundStatement> {
    if info.table().clone().is_empty() {
        return Err(Error::parser("COPY FROM requires a table name to be specified"));
    }
    let (Some(copy_from_bind), Some(copy_from_function)) = (
        function.copy_from_bind.clone(),
        function.copy_from_function.clone(),
    ) else {
        return Err(Error::not_implemented(roastedduck_common::byte_format!(
            "COPY FROM is not supported for FORMAT \"{}\"",
            info.format
        )));
    };
    // The table to copy into, and the columns the file fills.
    let found = super::table::find_table(scope, info.catalog(), &info.schema(), info.table())?;
    let EntryKind::Table(table) = &found.entry.kind else {
        return Err(Error::internal("COPY FROM target is not a table"));
    };
    let columns = super::modify::bind_insert_column_list(table, found.entry.name(), &info.select_list, false)?;
    let expected_types = columns.expected_types.clone();
    let expected_names: Vec<ByteString> = columns
        .named_column_map
        .iter()
        .map(|&logical| table.columns[logical].name.clone())
        .collect();
    // `INSERT INTO table (columns) SELECT * FROM <empty rows> AS __copy_from`.
    let empty = roastedduck_types::ColumnDataCollection::new(expected_types.clone(), Vec::new());
    let source = std::sync::Arc::clone(empty.chunks());
    let mut select = crate::binder::query_node::build::select_node();
    select.select_list.push(crate::binder::query_node::build::star());
    let mut from = crate::binder::query_node::build::table_ref(roastedduck_ast::TableRefKind::ColumnData(
        roastedduck_ast::ColumnDataRef {
            expected_names: expected_names.clone(),
            collection: Some(Box::new(empty)),
        },
    ));
    from.alias = ByteString::from("__copy_from");
    *select.from_table = from;
    let mut insert = InsertStatement {
        select_statement: Some(Box::new(roastedduck_ast::SelectStatement {
            node: Box::new(crate::binder::query_node::build::query_node(
                roastedduck_ast::QueryNodeKind::Select(Box::new(select)),
            )),
            named_param_map: CaseInsensitiveMap::default(),
        })),
        columns: expected_names.clone(),
        catalog: found.catalog.clone(),
        schema: found.schema.clone(),
        table: found.entry.name().clone(),
        table_ref: None,
        returning_list: Vec::new(),
        on_conflict_info: None,
        cte_map: CommonTableExpressionMap::default(),
        default_values: false,
        column_order: InsertColumnOrder::InsertByPosition,
    };
    let mut bound = bind_insert(scope, &mut insert)?;
    let input = CopyFromBindInput {
        options: &info.options,
        file_path: &info.file_path,
        format: &info.format,
        binder: Some(scope.context.as_ref() as &dyn std::any::Any),
    };
    let bind_data = copy_from_bind(&input, &expected_names, &expected_types)?;
    // `FindCopySource`: the reader takes the place (and the table index) of the empty rows.
    let source = find_copy_source(&mut bound.plan, &source)
        .ok_or_else(|| Error::internal("Failed to find the source operator for COPY FROM"))?;
    let LogicalKind::ChunkGet { table_index, .. } = source.kind else {
        return Err(Error::internal("Failed to find the source operator for COPY FROM"));
    };
    let get = LogicalGet {
        table_index,
        function: copy_from_function,
        bind_data: Some(bind_data),
        returned_types: expected_types.clone(),
        names: expected_names,
        column_ids: (0..expected_types.len() as u64).map(ColumnIndex::new).collect(),
        projection_ids: Vec::new(),
        parameters: Vec::new(),
        named_parameters: Vec::new(),
        input_table_types: Vec::new(),
        input_table_names: Vec::new(),
        projected_input: Vec::new(),
        ordinality_index: None,
        shared_column_ids: None,
        scan_transaction: std::sync::Weak::new(),
        table: None,
        table_schema: None,
        table_filters: roastedduck_storage::TableFilterSet::default(),
        dynamic_filters: None,
        sample_options: None,
        file_filters: crate::operator::FileFilterInfo::default(),
        row_group_order: None,
        is_create_index: false,
    };
    *source = LogicalOperator::new(LogicalKind::Get(Box::new(get)));
    scope.with_properties(|properties| properties.return_type = StatementReturnType::ChangedRows);
    Ok(BoundStatement::new(
        bound.plan,
        vec!["Count".into()],
        vec![LogicalType::BIGINT],
    ))
}

/// `FindCopySource`: the scan of the empty rows `source` in `op`.
fn find_copy_source<'a>(
    op: &'a mut LogicalOperator,
    source: &std::sync::Arc<[roastedduck_types::DataChunk]>,
) -> Option<&'a mut LogicalOperator> {
    let found = matches!(&op.kind, LogicalKind::ChunkGet { collection, .. } if std::sync::Arc::ptr_eq(collection, source));
    if found {
        return Some(op);
    }
    op.children
        .iter_mut()
        .find_map(|child| find_copy_source(child, source))
}
