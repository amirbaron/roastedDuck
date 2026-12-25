//! Generic functions (DuckDB's `function/scalar/generic` and
//! `core_functions/scalar/generic`): `typeof`, `least`/`greatest`, `hash`, `error`,
//! `constant_or_null`, `create_sort_key`, ...

use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::cast::{CastFunctionSet, CastParameters, cast_vector};
use roastedduck_function::{
    BindInput, FunctionData, NullHandling, ScalarFunction, ScalarFunctionSet, Stability,
};
use roastedduck_row::hash::hash_columns;
use roastedduck_row::sort::{
    NullOrder, OrderModifiers, OrderType, create_sort_keys, decode_sort_key, sort_key_type_for,
};
use roastedduck_types::compare::SqlOrd;
use roastedduck_types::{LogicalType, LogicalTypeId, PhysicalType, StringT, Value, Vector};

use crate::scalar::executor::addressable;
use crate::scalar::nested::all_constant;
use crate::signature::normalize_type;

/// A constant result.
fn constant(result: &mut Vector, value: &Value) -> Result<()> {
    *result = Vector::constant(value)?;
    Ok(())
}

fn set(name: &str, functions: Vec<ScalarFunction>) -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new(name);
    for function in functions {
        set.add(function);
    }
    set
}

/// `typeof(x) -> VARCHAR`: the name of the argument's type.
pub fn typeof_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "typeof",
        vec![LogicalType::ANY],
        LogicalType::VARCHAR,
        |args, _, result| {
            constant(
                result,
                &Value::try_varchar(&args.column(0).logical_type().to_bytes())?,
            )
        },
    )
    .with_fallible_bind_expression(|_, argument_types| {
        let Some(ty) = argument_types.first() else {
            return Ok(None);
        };
        if matches!(ty.id(), LogicalTypeId::Unknown | LogicalTypeId::SqlNull) {
            return Ok(None);
        }
        Ok(Some(Value::try_varchar(&ty.to_bytes())?))
    });
    function.null_handling = NullHandling::Special;
    set("typeof", vec![function])
}

/// `get_type(x) -> TYPE`.
pub fn get_type_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "get_type",
        vec![LogicalType::ANY],
        LogicalType::simple(LogicalTypeId::Type),
        |args, _, result| constant(result, &Value::type_value(args.column(0).logical_type().clone())),
    )
    .with_bind(|function, input| {
        if input.argument_types[0].id() == LogicalTypeId::Unknown {
            return Err(crate::parameter_not_resolved());
        }
        function.arguments[0] = input.argument_types[0].clone();
        Ok(None)
    })
    .with_bind_expression(|_, argument_types| {
        // `BindGetTypeFunctionExpression`.
        let ty = argument_types.first()?;
        (!matches!(ty.id(), LogicalTypeId::Unknown | LogicalTypeId::SqlNull))
            .then(|| Value::type_value(ty.clone()))
    });
    function.null_handling = NullHandling::Special;
    set("get_type", vec![function])
}

/// `alias(x) -> VARCHAR`: the alias of the call, else the name of the argument
/// expression (`AliasFunction`).
pub fn alias_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "alias",
        vec![LogicalType::ANY],
        LogicalType::VARCHAR,
        |_, state, result| {
            let bytes = if state.alias.is_empty() {
                state
                    .bind_data
                    .as_ref()
                    .and_then(|data| data.as_any().downcast_ref::<AliasName>())
                    .map_or(b"".as_slice(), |data| data.0.as_bytes())
            } else {
                state.alias.as_bytes()
            };
            constant(result, &Value::try_varchar(bytes)?)
        },
    )
    .with_bind(|_, input| Ok(Some(Arc::new(AliasName(input.names[0].clone())))));
    function.null_handling = NullHandling::Special;
    set("alias", vec![function])
}

use roastedduck_function::AliasName;

/// A value computed at bind time.
#[derive(Debug, Clone, PartialEq)]
struct ConstantValue(Value);

impl FunctionData for ConstantValue {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `version() -> VARCHAR` (DuckDB's `LibraryVersion`).
pub fn version_functions() -> ScalarFunctionSet {
    set(
        "version",
        vec![ScalarFunction::new(
            "version",
            Vec::new(),
            LogicalType::VARCHAR,
            |_, _, result| constant(result, &Value::varchar(roastedduck_common::LIBRARY_VERSION)),
        )],
    )
}

/// `can_cast_implicitly(source, target) -> BOOLEAN`.
pub fn can_cast_implicitly_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "can_cast_implicitly",
        vec![LogicalType::ANY, LogicalType::ANY],
        LogicalType::BOOLEAN,
        |args, _, result| {
            let cost = CastFunctionSet::new()
                .implicit_cast_cost(args.column(0).logical_type(), args.column(1).logical_type());
            constant(result, &Value::boolean(cost >= 0))
        },
    );
    function.null_handling = NullHandling::Special;
    set("can_cast_implicitly", vec![function])
}

/// `cast_to_type(x, type_of)`: `x` cast to the type of the second argument.
pub fn cast_to_type_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "cast_to_type",
        vec![LogicalType::ANY, LogicalType::ANY],
        LogicalType::ANY,
        |args, _, result| {
            let target = result.logical_type().clone();
            *result = cast_vector(
                &CastFunctionSet::new(),
                args.column(0),
                &target,
                args.len(),
                &mut CastParameters::new(),
            )?;
            Ok(())
        },
    )
    .with_bind(|function, input| {
        let target = input.argument_types[1].clone();
        match target.id() {
            LogicalTypeId::Unknown => return Err(crate::parameter_not_resolved()),
            LogicalTypeId::SqlNull => {
                return Err(Error::invalid_input(
                    "cast_to_type cannot be used to cast to NULL",
                ));
            }
            _ => {}
        }
        function.arguments = vec![input.argument_types[0].clone(), target.clone()];
        function.return_type = target;
        Ok(None)
    });
    function.null_handling = NullHandling::Special;
    set("cast_to_type", vec![function])
}

/// `error(message)`: raises an Invalid Input Error with the message.
pub fn error_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "error",
        vec![LogicalType::VARCHAR],
        LogicalType::SQLNULL,
        |args, _, result| {
            let input = addressable(args.column(0), args.len());
            let strings = input.unified::<StringT>();
            for row in 0..args.len() {
                if let Some(message) = strings.get(row) {
                    return Err(Error::new_bytes(
                        roastedduck_common::ErrorKind::InvalidInput,
                        input.string_value(&message).to_vec(),
                    ));
                }
            }
            *result = Vector::constant_null(LogicalType::SQLNULL);
            Ok(())
        },
    );
    function.stability = Stability::Volatile;
    function.set_fallible();
    set("error", vec![function])
}

/// `__internal_barrier(x)`: `x` unchanged (DuckDB 2.0.1's `BarrierFun`). The optimizer wraps
/// filters that can throw, are volatile or hold subqueries in it before pushing them into a
/// secure view: it is fallible (`SetFallible`), so they are never evaluated on rows a filter
/// of the view removes. Its NULL handling is special: a NULL-typed argument such as
/// `error('boom')` must not fold to a NULL constant.
pub fn barrier_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "__internal_barrier",
        vec![LogicalType::ANY],
        LogicalType::ANY,
        |args, _, result| {
            *result = args.column(0).clone();
            Ok(())
        },
    )
    .with_bind(|function, input| {
        function.return_type = input.argument_types[0].clone();
        Ok(None)
    });
    function.null_handling = NullHandling::Special;
    function.set_fallible();
    set("__internal_barrier", vec![function])
}

/// The functions DuckDB represents bound casts and pushed-down filters with. They are in the
/// catalog, but binding a call of one is an error; plans here have their own expressions and
/// filters for them.
pub fn internal_only_functions() -> Vec<ScalarFunctionSet> {
    let table_filter = || Error::binder("Table filter functions are for internal use only!");
    let functions: [(&str, LogicalType, fn() -> Error); 7] = [
        ("__cast", LogicalType::ANY, || {
            Error::invalid_input("Cast function cannot be called directly")
        }),
        (
            "__internal_compressed_materialization_cast",
            LogicalType::ANY,
            || Error::binder("Compressed materialization functions are for internal use only!"),
        ),
        (
            "__internal_tablefilter_bloom_filter",
            LogicalType::BOOLEAN,
            table_filter,
        ),
        (
            "__internal_tablefilter_dynamic",
            LogicalType::BOOLEAN,
            table_filter,
        ),
        (
            "__internal_tablefilter_optional",
            LogicalType::BOOLEAN,
            table_filter,
        ),
        (
            "__internal_tablefilter_prefix_range",
            LogicalType::BOOLEAN,
            table_filter,
        ),
        (
            "__internal_tablefilter_selectivity_optional",
            LogicalType::BOOLEAN,
            table_filter,
        ),
    ];
    functions
        .into_iter()
        .map(|(name, return_type, error)| {
            let function = ScalarFunction::new(name, vec![LogicalType::ANY], return_type, move |_, _, _| {
                Err(error())
            })
            .with_bind(move |_, _| Err(error()));
            set(name, vec![function])
        })
        .collect()
}

/// `constant_or_null(constant, x, ...)`: the constant where every other argument is
/// non-NULL (used by the optimizer).
pub fn constant_or_null_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "constant_or_null",
        vec![LogicalType::ANY, LogicalType::ANY],
        LogicalType::ANY,
        |args, state, result| {
            let value = state
                .bind_data
                .as_ref()
                .and_then(|data| data.as_any().downcast_ref::<ConstantValue>())
                .ok_or_else(|| Error::internal("constant_or_null without bind data"))?;
            let count = args.len();
            let columns = &args.columns()[1..];
            if columns
                .iter()
                .any(|column| column.is_constant() && column.is_null(0))
            {
                *result = Vector::constant_null(value.0.logical_type().clone());
                return Ok(());
            }
            let mut out = Vector::constant(&value.0)?;
            let nulls: Vec<usize> = (0..count)
                .filter(|&row| columns.iter().any(|column| column.is_null(row)))
                .collect();
            if !nulls.is_empty() {
                out.flatten(count);
                for row in nulls {
                    out.set_null(row);
                }
            }
            *result = out;
            Ok(())
        },
    )
    .with_bind(|function, input| {
        let value = crate::constant_argument(input, 0, "arg1", "constant_or_null", true)?;
        function.return_type = input.argument_types[0].clone();
        Ok(Some(Arc::new(ConstantValue(value))))
    });
    function.resolves_types = true;
    function.varargs = Some(LogicalType::ANY);
    set("constant_or_null", vec![function])
}

/// `hash(x, ...) -> UBIGINT` (DuckDB's `DataChunk::Hash`).
pub fn hash_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "hash",
        vec![LogicalType::ANY],
        LogicalType::UBIGINT,
        |args, _, result| {
            let constant = all_constant(args.columns());
            let rows = if constant { 1 } else { args.len() };
            let columns: Vec<Vector> = args
                .columns()
                .iter()
                .map(|column| addressable(column, rows).into_owned())
                .collect();
            let refs: Vec<&Vector> = columns.iter().collect();
            let mut hashes = hash_columns(&refs, rows)?;
            if constant {
                hashes.make_constant();
            }
            *result = hashes;
            Ok(())
        },
    );
    function.varargs = Some(LogicalType::ANY);
    function.null_handling = NullHandling::Special;
    // 2.0.1: hash the arguments after their combinable collations (a VARIANT hashes its
    // `variant_comparator` key, so objects that differ only in key order hash equal).
    function.collation_handling = roastedduck_function::CollationHandling::PushCombinableCollations;
    set("hash", vec![function])
}

/// The least or greatest value of each row, and the first of equal ones: 0 and -0 are equal,
/// but not the same.
fn least_greatest_native<T: SqlOrd>(columns: &[Vector], rows: usize, greatest: bool, out: &mut Vector) {
    let mut found = vec![false; rows];
    for column in columns {
        let input = column.unified::<T>();
        let best = out.values_mut::<T>();
        for (row, found) in found.iter_mut().enumerate() {
            let slot = input.slot(row);
            if !input.validity.is_valid(slot) {
                continue;
            }
            let value = input.values[slot];
            let (high, low) = if greatest {
                (value, best[row])
            } else {
                (best[row], value)
            };
            if !*found || high.sql_gt(low) {
                *found = true;
                best[row] = value;
            }
        }
    }
    for (row, _) in found.iter().enumerate().filter(|(_, found)| !**found) {
        out.set_null(row);
    }
}

/// `least`/`greatest`: the smallest/largest non-NULL argument (DuckDB's `least.cpp`). The types
/// that DuckDB does not compare as they are go through sort keys, whose NULL placement makes
/// NULLs lose.
fn least_greatest(name: &'static str, greatest: bool) -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        name,
        vec![LogicalType::ANY],
        LogicalType::ANY,
        move |args, _, result| {
            if args.column_count() == 1 {
                *result = args.column(0).clone();
                return Ok(());
            }
            let constant = all_constant(args.columns());
            let rows = if constant { 1 } else { args.len() };
            let columns: Vec<Vector> = args
                .columns()
                .iter()
                .map(|column| addressable(column, rows).into_owned())
                .collect();
            let mut out = Vector::flat(result.logical_type().clone(), rows.max(1));
            let native = match out.logical_type().physical_type() {
                PhysicalType::Int8 => Some(least_greatest_native::<i8> as fn(&[Vector], _, _, &mut Vector)),
                PhysicalType::Int16 => Some(least_greatest_native::<i16> as _),
                PhysicalType::Int32 => Some(least_greatest_native::<i32> as _),
                PhysicalType::Int64 => Some(least_greatest_native::<i64> as _),
                PhysicalType::Int128 => Some(least_greatest_native::<i128> as _),
                PhysicalType::Double => Some(least_greatest_native::<f64> as _),
                _ => None,
            };
            if let Some(native) = native {
                native(&columns, rows, greatest, &mut out);
                if constant {
                    out.make_constant();
                }
                *result = out;
                return Ok(());
            }
            // Ascending keys; NULLs last for `least` and first for `greatest`, so they never win.
            let modifiers = OrderModifiers::new(
                OrderType::Ascending,
                if greatest {
                    NullOrder::NullsFirst
                } else {
                    NullOrder::NullsLast
                },
            );
            let keys = columns
                .iter()
                .map(|column| create_sort_keys(&[column], &[modifiers], rows))
                .collect::<Result<Vec<_>>>()?;
            for row in 0..rows {
                let mut best: Option<usize> = None;
                for (index, column) in columns.iter().enumerate() {
                    if column.is_null(row) {
                        continue;
                    }
                    let better = best.is_none_or(|best| {
                        let ordering = keys[index].key(row).cmp(keys[best].key(row));
                        if greatest {
                            ordering.is_gt()
                        } else {
                            ordering.is_lt()
                        }
                    });
                    if better {
                        best = Some(index);
                    }
                }
                if let Some(index) = best {
                    decode_sort_key(
                        keys[index].key(row),
                        std::slice::from_mut(&mut out),
                        row,
                        &[modifiers],
                    )?;
                } else {
                    out.set_null(row);
                }
            }
            if constant {
                out.make_constant();
            }
            *result = out;
            Ok(())
        },
    )
    .with_bind(|function, input| {
        let mut child_type = input.expression_type(0).clone();
        for index in 1..input.argument_types.len() {
            let ty = input.expression_type(index);
            child_type = LogicalType::try_max_logical_type(&child_type, ty).ok_or_else(|| {
                input.argument_error(
                    index,
                    format!("Cannot combine types of {child_type} and {ty} - an explicit cast is required"),
                )
            })?;
        }
        if child_type.id() == LogicalTypeId::Unknown {
            return Err(crate::parameter_not_resolved());
        }
        let child_type = normalize_type(&child_type);
        function.arguments[0] = child_type.clone();
        function.varargs = Some(child_type.clone());
        function.return_type = child_type;
        Ok(None)
    });
    function.varargs = Some(LogicalType::ANY);
    function.variadic = roastedduck_function::Variadic::Both;
    function.null_handling = NullHandling::Special;
    set(name, vec![function])
}

/// The `least` set.
pub fn least_functions() -> ScalarFunctionSet {
    least_greatest("least", false)
}

/// The `greatest` set.
pub fn greatest_functions() -> ScalarFunctionSet {
    least_greatest("greatest", true)
}

/// The ORDER BY modifiers of a `create_sort_key` call.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SortKeyModifiers(Vec<OrderModifiers>);

impl FunctionData for SortKeyModifiers {
    fn equals(&self, other: &dyn FunctionData) -> bool {
        other.as_any().downcast_ref::<Self>() == Some(self)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// DuckDB's `CreateSortKeyBind`.
fn bind_create_sort_key(
    function: &mut ScalarFunction,
    input: &BindInput<'_>,
) -> Result<Option<Arc<dyn FunctionData>>> {
    if !input.argument_types.len().is_multiple_of(2) {
        return Err(Error::binder(
            "Arguments to create_sort_key must be [key1, sort_specifier1, key2, sort_specifier2, ...]",
        ));
    }
    let mut modifiers = Vec::new();
    for index in (1..input.argument_types.len()).step_by(2) {
        let specifier = input.required_constant_at(&function.name, index)?;
        if specifier.is_null() {
            return Err(input.argument_error(
                index,
                roastedduck_common::byte_format!(
                    "Argument #{} in function \"{}\" must not be NULL",
                    index + 1,
                    function.name
                ),
            ));
        }
        modifiers.push(OrderModifiers::parse(&specifier.to_varchar()?)?);
    }
    let key_types: Vec<LogicalType> = input.argument_types.iter().step_by(2).cloned().collect();
    function.return_type = sort_key_type_for(&key_types);
    Ok(Some(Arc::new(SortKeyModifiers(modifiers))))
}

/// `create_sort_key(key, 'ASC NULLS LAST', ...)`.
pub fn create_sort_key_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "create_sort_key",
        vec![LogicalType::ANY],
        LogicalType::BLOB,
        |args, state, result| {
            let modifiers = state
                .bind_data
                .as_ref()
                .and_then(|data| data.as_any().downcast_ref::<SortKeyModifiers>())
                .ok_or_else(|| Error::internal("create_sort_key without bind data"))?;
            let count = args.len();
            let columns: Vec<Vector> = args
                .columns()
                .iter()
                .step_by(2)
                .map(|column| addressable(column, count).into_owned())
                .collect();
            let refs: Vec<&Vector> = columns.iter().collect();
            let keys = create_sort_keys(&refs, &modifiers.0, count)?;
            roastedduck_row::sort::encode::sort_keys_to_vector(&keys, result)
        },
    )
    .with_bind(bind_create_sort_key);
    function.varargs = Some(LogicalType::ANY);
    function.null_handling = NullHandling::Special;
    set("create_sort_key", vec![function])
}

/// DuckDB's `TypeVisitor::VisitReplace`: `ty` with every occurrence of `from` (also
/// nested) replaced by `to`.
fn replace_type(ty: &LogicalType, from: &LogicalType, to: &LogicalType) -> LogicalType {
    if ty == from {
        return to.clone();
    }
    let replace = |child: &LogicalType| replace_type(child, from, to);
    match ty.id() {
        LogicalTypeId::List => ty
            .child_type()
            .map_or_else(|| ty.clone(), |child| LogicalType::list(replace(child))),
        LogicalTypeId::Array => ty.array_child().map_or_else(
            || ty.clone(),
            |(child, size)| LogicalType::array(replace(child), size),
        ),
        LogicalTypeId::Map => ty.map_key_value().map_or_else(
            || ty.clone(),
            |(key, value)| LogicalType::map(replace(key), replace(value)),
        ),
        LogicalTypeId::Struct | LogicalTypeId::Tuple => ty.struct_children().map_or_else(
            || ty.clone(),
            |children| {
                ty.with_struct_children(
                    children
                        .iter()
                        .map(|(name, child)| (name.clone(), replace(child)))
                        .collect(),
                )
            },
        ),
        LogicalTypeId::Union => ty.union_members().map_or_else(
            || ty.clone(),
            |members| {
                LogicalType::union_type(
                    members
                        .iter()
                        .map(|(name, child)| (name.clone(), replace(child)))
                        .collect(),
                )
            },
        ),
        _ => ty.clone(),
    }
}

/// `replace_type(value, from_type_witness, to_type_witness)`: casts `value` to its type
/// with `from` replaced by `to` (DuckDB's `BindReplaceTypeFunction`, which rewrites the
/// call into the cast).
fn replace_type_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "replace_type",
        vec![LogicalType::ANY, LogicalType::ANY, LogicalType::ANY],
        LogicalType::ANY,
        |args, _, result| {
            *result = args.column(0).clone();
            Ok(())
        },
    )
    .with_bind(|function, input| {
        let (from, to) = (&input.argument_types[1], &input.argument_types[2]);
        if from.id() == LogicalTypeId::Unknown || to.id() == LogicalTypeId::Unknown {
            return Err(crate::parameter_not_resolved());
        }
        if to.id() == LogicalTypeId::SqlNull {
            return Err(Error::invalid_input(
                "replace_type cannot be used to replace type with NULL",
            ));
        }
        let target = replace_type(&input.argument_types[0], from, to);
        function.arguments[0] = target.clone();
        function.return_type = target;
        Ok(None)
    });
    function.null_handling = NullHandling::Special;
    set("replace_type", vec![function])
}

/// `vector_type(value)`: the physical representation of the argument (DuckDB's
/// `VectorType` names).
fn vector_type_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "vector_type",
        vec![LogicalType::ANY],
        LogicalType::VARCHAR,
        |args, _, result| {
            let name = match args.column(0).kind() {
                roastedduck_types::VectorKind::Flat => "FLAT_VECTOR",
                roastedduck_types::VectorKind::Shredded => "SHREDDED_VECTOR",
                roastedduck_types::VectorKind::Constant => "CONSTANT_VECTOR",
                roastedduck_types::VectorKind::Dictionary => "DICTIONARY_VECTOR",
                roastedduck_types::VectorKind::Sequence => "SEQUENCE_VECTOR",
            };
            constant(result, &Value::varchar(name))
        },
    );
    function.null_handling = NullHandling::Special;
    function.stability = Stability::Volatile;
    set("vector_type", vec![function])
}

/// `sleep_ms(ms)`: sleeps per row (negative values count as 0) and returns NULL.
fn sleep_ms_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "sleep_ms",
        vec![LogicalType::BIGINT],
        LogicalType::SQLNULL,
        |args, _, result| {
            let count = args.len();
            let input = addressable(args.column(0), count);
            let values = input.unified::<i64>();
            for row in 0..count {
                if let Some(ms) = values.get(row) {
                    std::thread::sleep(std::time::Duration::from_millis(u64::try_from(ms).unwrap_or(0)));
                }
            }
            *result = Vector::constant_null(LogicalType::SQLNULL);
            Ok(())
        },
    );
    function.null_handling = NullHandling::Special;
    function.stability = Stability::Volatile;
    set("sleep_ms", vec![function])
}

/// `stats(x) -> VARIANT`: the statistics the optimizer derived for `x` (DuckDB 2.0.1's
/// `StatsFun`, `core_functions/scalar/generic/stats.cpp`): `BaseStatistics::ToStruct`
/// cast to VARIANT, or a NULL VARIANT without statistics propagation.
pub fn stats_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "stats",
        vec![LogicalType::ANY],
        LogicalType::variant(),
        |_, state, result| {
            let stats = state
                .bind_data
                .as_ref()
                .and_then(|data| {
                    data.as_any()
                        .downcast_ref::<roastedduck_function::StatsBindData>()
                })
                .and_then(|data| {
                    data.stats
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                });
            *result = match stats {
                Some(value) => Vector::constant(&value)?,
                None => Vector::constant_null(LogicalType::variant()),
            };
            Ok(())
        },
    )
    .with_bind(|_, _| Ok(Some(Arc::new(roastedduck_function::StatsBindData::default()))));
    function.null_handling = NullHandling::Special;
    function.stability = Stability::Volatile;
    set("stats", vec![function])
}

/// Every generic function set with its aliases.
/// The value of `current_setting`, computed when binding.
#[derive(Debug)]
struct SettingValue(Value);

impl FunctionData for SettingValue {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `current_setting(name)` (DuckDB's `CurrentSettingFun`): the option's current value,
/// typed like the option.
pub fn current_setting_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "current_setting",
        vec![LogicalType::VARCHAR],
        LogicalType::ANY,
        |_, state, result| {
            let value = state
                .bind_data
                .as_ref()
                .and_then(|data| data.as_any().downcast_ref::<SettingValue>())
                .map(|value| value.0.clone())
                .ok_or_else(|| Error::internal("current_setting without bind data"))?;
            *result = Vector::constant(&value)?;
            Ok(())
        },
    )
    .with_bind(|function, input| {
        let name =
            crate::constant_argument(input, 0, "setting_name", "current_setting", false)?.to_varchar()?;
        if name.is_empty() {
            return Err(Error::parser("Key name for current_setting must not be empty"));
        }
        let settings = input
            .client
            .settings()
            .ok_or_else(|| Error::internal("current_setting without connection settings"))?;
        let name = name.to_lowercase();
        let value = match settings.current_setting(&name) {
            // The setting of an extension that is not loaded yet: autoload it.
            Err(error) => {
                if !roastedduck_function::file_system::autoload_from_entry(
                    input.client,
                    &name,
                    roastedduck_function::extension_entries::EXTENSION_SETTINGS,
                )? {
                    return Err(error);
                }
                settings.current_setting(&name)?
            }
            value => value?,
        };
        function.return_type = value.logical_type().clone();
        Ok(Some(Arc::new(SettingValue(value)) as Arc<dyn FunctionData>))
    });
    function.null_handling = NullHandling::Special;
    function.stability = Stability::ConsistentWithinQuery;
    set("current_setting", vec![function])
}

pub fn generic_functions() -> Vec<ScalarFunctionSet> {
    vec![
        current_setting_functions(),
        typeof_functions(),
        get_type_functions(),
        alias_functions(),
        version_functions(),
        can_cast_implicitly_functions(),
        cast_to_type_functions(),
        error_functions(),
        barrier_functions(),
        constant_or_null_functions(),
        hash_functions(),
        least_functions(),
        greatest_functions(),
        create_sort_key_functions(),
        replace_type_functions(),
        vector_type_functions(),
        sleep_ms_functions(),
        stats_functions(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_function::FunctionState;

    #[test]
    fn typeof_names_the_type() {
        let function = &typeof_functions().functions[0];
        let args = roastedduck_types::DataChunk::new(vec![Vector::constant(&Value::bigint(1)).unwrap()], 1);
        let mut result = Vector::flat(LogicalType::VARCHAR, 0);
        (function.kernel)(&args, &mut FunctionState::default(), &mut result).unwrap();
        assert_eq!(result.get_value(0), Value::varchar("BIGINT"));
    }

    #[test]
    fn the_first_of_equal_numbers_is_the_least_and_the_greatest() {
        let null = Value::null(LogicalType::DOUBLE);
        let arguments = [
            (Value::double(-0.0), Value::double(0.0)),
            (null.clone(), Value::double(-0.0)),
            (null.clone(), null),
        ];
        for (mut set, name) in [(least_functions(), "least"), (greatest_functions(), "greatest")] {
            let function = set.functions.remove(0);
            for (left, right) in &arguments {
                let columns = [left, right].map(|value| Vector::constant(value).unwrap());
                let args = roastedduck_types::DataChunk::new(columns.to_vec(), 1);
                let mut result = Vector::flat(LogicalType::DOUBLE, 1);
                (function.kernel)(&args, &mut FunctionState::default(), &mut result).unwrap();
                let expected = if left.is_null() { right } else { left };
                assert_eq!(
                    result.get_value(0).to_varchar(),
                    expected.to_varchar(),
                    "{name}({left:?}, {right:?})"
                );
            }
        }
    }

    #[test]
    fn typeof_binding_preserves_native_value_errors() {
        let function = &typeof_functions().functions[0];
        let ty = LogicalType::enum_type_bytes(vec![b"bad\xff".as_slice().into()]);
        let error = function.bind_expression.as_ref().unwrap()(None, &[ty]).unwrap_err();
        assert_eq!(
            error.raw_message_bytes(),
            b"Invalid unicode (byte sequence mismatch) detected in value construction"
        );
    }

    #[test]
    fn alias_constructs_its_varchar_during_execution() {
        let function = &alias_functions().functions[0];
        let mut state = FunctionState {
            bind_data: Some(Arc::new(AliasName(b"bad\xff".as_slice().into()))),
            ..FunctionState::default()
        };
        let args = roastedduck_types::DataChunk::new(vec![Vector::constant(&Value::integer(42)).unwrap()], 1);
        let mut result = Vector::flat(LogicalType::VARCHAR, 1);
        let error = (function.kernel)(&args, &mut state, &mut result).unwrap_err();
        assert_eq!(
            error.raw_message_bytes(),
            b"Invalid unicode (byte sequence mismatch) detected in value construction"
        );
    }
}
