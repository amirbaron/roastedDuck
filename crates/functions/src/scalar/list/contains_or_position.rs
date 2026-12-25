//! `list_contains`/`list_has`/`array_contains`/`array_has`, `list_position`/
//! `list_indexof`/`array_position`/`array_indexof` (DuckDB's `contains_or_position.cpp`)
//! and `map_contains` (`map_contains.cpp`).

use roastedduck_common::{Error, Result};
use roastedduck_function::{NullHandling, ScalarFunction, ScalarFunctionSet};
use roastedduck_row::sort::{NullOrder, OrderModifiers, OrderType, create_sort_keys};
use roastedduck_types::compare::SqlOrd;
use roastedduck_types::{
    DataChunk, Interval, ListEntry, LogicalType, LogicalTypeId, PhysicalType, StringT, Vector,
};

use crate::dispatch::with_numeric_type;
use crate::scalar::executor::addressable;
use crate::scalar::nested::{ListInput, struct_field};
use crate::signature::template;

/// DuckDB's `ListSearchOp`: searches each list (whose elements are `source`, a vector
/// parallel to the list's child, and their number) for the target. Returns a BOOLEAN
/// (contains) or the 1-based INTEGER position; `find_nulls` lets a NULL target match a NULL
/// element.
pub(crate) fn list_search(
    lists: &Vector,
    (source, source_size): (&Vector, usize),
    target: &Vector,
    count: usize,
    position: bool,
    find_nulls: bool,
) -> Result<Vector> {
    let search = ListSearch {
        lists: ListInput::new(lists)?,
        count,
        position,
        find_nulls,
    };
    let source = &*addressable(source, source_size);
    Ok(match source.logical_type().physical_type() {
        PhysicalType::Interval => search.fixed::<Interval>(source, target),
        PhysicalType::Varchar => {
            let (elements, targets) = (source.unified::<StringT>(), target.unified::<StringT>());
            search.run(
                |element| elements.get(element),
                |row| targets.get(row),
                |element, value| {
                    (element.quick_eq(value))
                        .unwrap_or_else(|| source.string_value(element) == target.string_value(value))
                },
            )
        }
        // Nested values are equal if their sort keys are (`ListSearchNestedOp`).
        PhysicalType::List | PhysicalType::Struct | PhysicalType::Array => {
            let modifiers = [OrderModifiers::new(OrderType::Ascending, NullOrder::NullsLast)];
            let elements = create_sort_keys(&[source], &modifiers, source_size)?;
            let targets = create_sort_keys(&[target], &modifiers, count)?;
            search.run(
                |element| (!source.is_null(element)).then(|| elements.key(element)),
                |row| (!target.is_null(row)).then(|| targets.key(row)),
                |element, value| element == value,
            )
        }
        physical => with_numeric_type!(physical, T => search.fixed::<T>(source, target), _ => {
            return Err(Error::internal(format!("list search on a list of {}", physical.name())));
        }),
    })
}

struct ListSearch<'a> {
    lists: ListInput<'a>,
    count: usize,
    position: bool,
    find_nulls: bool,
}

impl ListSearch<'_> {
    fn fixed<T: SqlOrd>(&self, source: &Vector, target: &Vector) -> Vector {
        let (elements, targets) = (source.unified::<T>(), target.unified::<T>());
        self.run(
            |element| elements.get(element),
            |row| targets.get(row),
            |element, value| element.sql_eq(*value),
        )
    }

    /// The result, given the element at a position of the list's child and the target of a row
    /// (`None` for NULL).
    fn run<T>(
        &self,
        element: impl Fn(usize) -> Option<T>,
        target: impl Fn(usize) -> Option<T>,
        equal: impl Fn(&T, &T) -> bool,
    ) -> Vector {
        let find = |entry: ListEntry, target: Option<T>| {
            let offset = entry.offset as usize;
            let mut elements = offset..offset + entry.length as usize;
            match &target {
                Some(target) => {
                    elements.position(|index| element(index).is_some_and(|element| equal(&element, target)))
                }
                None => elements.position(|index| element(index).is_none()),
            }
        };
        let mut nulls = Vec::new();
        let mut out = if self.position {
            let mut out = Vector::flat(LogicalType::INTEGER, self.count.max(1));
            out.reset_flat(self.count);
            for (row, value) in out.values_mut::<i32>()[..self.count].iter_mut().enumerate() {
                let found = self.lists.get(row).and_then(|entry| {
                    let target = target(row);
                    (self.find_nulls || target.is_some()).then(|| find(entry, target))?
                });
                match found {
                    Some(index) => *value = index as i32 + 1,
                    None => nulls.push(row),
                }
            }
            out
        } else {
            let mut out = Vector::flat(LogicalType::BOOLEAN, self.count.max(1));
            out.reset_flat(self.count);
            for (row, value) in out.values_mut::<bool>()[..self.count].iter_mut().enumerate() {
                let Some(entry) = self.lists.get(row) else {
                    nulls.push(row);
                    continue;
                };
                // 2.0.1: an empty list never contains anything, not even NULL.
                if entry.length == 0 {
                    continue;
                }
                let target = target(row);
                if target.is_none() && !self.find_nulls {
                    nulls.push(row);
                    continue;
                }
                *value = find(entry, target).is_some();
            }
            out
        };
        out.validity_mut().set_all_invalid(nulls, self.count);
        if self.count == 1 {
            out.make_constant();
        }
        out
    }
}

/// `ListSearchFunction` over the list's own elements.
fn list_search_function(args: &DataChunk, result: &mut Vector, position: bool) -> Result<()> {
    if result.logical_type().id() == LogicalTypeId::SqlNull {
        *result = Vector::constant_null(LogicalType::SQLNULL);
        return Ok(());
    }
    let count = args.len();
    let lists = addressable(args.column(0), count);
    let target = addressable(args.column(1), count);
    let (child, child_size) = lists
        .list_child()
        .map(|(child, size)| (child.clone(), size))
        .ok_or_else(|| Error::internal("list search on a non-list vector"))?;
    *result = list_search(&lists, (&child, child_size), &target, count, position, position)?;
    Ok(())
}

/// The `list_contains(LIST(T), T)` overload (also used by `contains`). 2.0.1 handles NULLs
/// itself: an empty list does not contain a NULL needle.
pub(crate) fn list_contains_function(name: &str) -> ScalarFunction {
    let element = template("T");
    let mut function = ScalarFunction::new(
        name,
        vec![LogicalType::list(element.clone()), element],
        LogicalType::BOOLEAN,
        |args, _, result| list_search_function(args, result, false),
    );
    function.null_handling = NullHandling::Special;
    function.collation_handling = roastedduck_function::CollationHandling::PushCombinableCollations;
    function
}

/// `list_contains`.
pub fn list_contains_functions() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("list_contains");
    set.add(list_contains_function("list_contains"));
    set
}

/// `list_position`: a NULL target finds the first NULL element.
pub fn list_position_functions() -> ScalarFunctionSet {
    let element = template("T");
    let mut function = ScalarFunction::new(
        "list_position",
        vec![LogicalType::list(element.clone()), element],
        LogicalType::INTEGER,
        |args, _, result| list_search_function(args, result, true),
    );
    function.null_handling = NullHandling::Special;
    function.collation_handling = roastedduck_function::CollationHandling::PushCombinableCollations;
    let mut set = ScalarFunctionSet::new("list_position");
    set.add(function);
    set
}

/// The `map_contains(MAP(K, V), K)` overload (also used by `contains`).
pub(crate) fn map_contains_function(name: &str) -> ScalarFunction {
    let key = template("K");
    let value = template("V");
    let mut function = ScalarFunction::new(
        name,
        vec![LogicalType::map(key.clone(), value), key],
        LogicalType::BOOLEAN,
        |args, _, result| {
            let count = args.len();
            let maps = addressable(args.column(0), count);
            let target = addressable(args.column(1), count);
            let (child, child_size) = maps
                .list_child()
                .map(|(child, size)| (child.clone(), size))
                .ok_or_else(|| Error::internal("map_contains on a non-map vector"))?;
            let keys = struct_field(&child, 0, child_size)?;
            *result = list_search(&maps, (&keys, child_size), &target, count, false, false)?;
            Ok(())
        },
    );
    function.null_handling = NullHandling::Special;
    function
}

/// `map_contains`.
pub fn map_contains_functions() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("map_contains");
    set.add(map_contains_function("map_contains"));
    set
}
