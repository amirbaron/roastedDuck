//! Turns a table's bound constraints into what its storage enforces: NOT NULL columns,
//! CHECK constraints evaluated by the expression executor, and foreign keys resolved to
//! the storage of the other table (DuckDB's `VerifyCheckConstraint` and the foreign key
//! lookups of `DataTable::VerifyAppendConstraints` / `VerifyDeleteConstraints`).

use std::sync::Arc;

use roastedduck_ast::ForeignKeyType;
use roastedduck_catalog::{Catalog, CatalogEntry, CatalogType, EntryKind, Transaction};
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_planner::Expression;
use roastedduck_planner::operator::BoundConstraint;
use roastedduck_storage::{BoundForeignKey, ConstraintVerifier, DataTable, ForeignKeyKind, TableConstraints};
use roastedduck_types::{DataChunk, LogicalType, Vector};

use crate::expression_executor::ExpressionExecutor;

/// One `CHECK` constraint over the physical columns of its table.
#[derive(Debug)]
struct CheckConstraint {
    expression: Expression,
    /// The physical columns the expression reads.
    bound_columns: Vec<usize>,
    /// The constraint as written (`CHECK((i > 0))`), for the error message.
    text: roastedduck_common::ByteString,
}

/// Evaluates the generated column expressions and `CHECK` constraints of a table.
#[derive(Debug)]
struct CheckVerifier {
    table: roastedduck_common::ByteString,
    /// The types of the table's physical columns.
    types: Vec<LogicalType>,
    checks: Vec<CheckConstraint>,
    /// Generated column expressions with their `name TYPE AS (expression)` text.
    generated: Vec<(Expression, roastedduck_common::ByteString)>,
}

impl CheckVerifier {
    /// `VerifyCheckConstraint`: every row whose expression is false (not NULL) fails.
    fn verify(&self, check: &CheckConstraint, chunk: &DataChunk) -> Result<()> {
        let mut executor = ExpressionExecutor::new(vec![check.expression.clone()]);
        let mut result = DataChunk::default();
        if let Err(error) = executor.execute(chunk, &mut result) {
            return Err(Error::new_bytes(
                ErrorKind::Constraint,
                roastedduck_common::byte_format!(
                    "CHECK constraint failed on table {} with expression {} (Error: {})",
                    roastedduck_types::identifier::write_quoted_bytes(self.table.as_ref(), b'"'),
                    check.text,
                    error.raw_message_bytes()
                ),
            ));
        }
        let count = chunk.len();
        let vector = result.column(0).flattened(count);
        if vector.logical_type() != &LogicalType::INTEGER {
            return Err(Error::internal("CHECK constraint does not evaluate to INTEGER"));
        }
        let values = vector.values::<i32>();
        if (0..count).any(|row| !vector.is_null(row) && values[row] == 0) {
            return Err(Error::new_bytes(
                ErrorKind::Constraint,
                roastedduck_common::byte_format!(
                    "CHECK constraint failed on table {} with expression {}",
                    roastedduck_types::identifier::write_quoted_bytes(self.table.as_ref(), b'"'),
                    check.text
                ),
            ));
        }
        Ok(())
    }
}

impl ConstraintVerifier for CheckVerifier {
    fn verify_append(&self, chunk: &DataChunk) -> Result<()> {
        // `VerifyGeneratedExpressionSuccess`: a value the expression cannot produce fails
        // the INSERT rather than later SELECTs.
        for (expression, text) in &self.generated {
            let mut executor = ExpressionExecutor::new(vec![expression.clone()]);
            let mut result = DataChunk::default();
            if let Err(error) = executor.execute(chunk, &mut result) {
                if error.kind() == ErrorKind::Internal {
                    return Err(error);
                }
                return Err(Error::new_bytes(
                    ErrorKind::Constraint,
                    roastedduck_common::byte_format!(
                        "Incorrect value for generated column '{text}' : {}",
                        error.raw_message_bytes()
                    ),
                ));
            }
        }
        for check in &self.checks {
            self.verify(check, chunk)?;
        }
        Ok(())
    }

    /// `VerifyUpdateConstraints`: a CHECK is verified when the update touches one of its
    /// columns; the binder made sure all of them are part of the update then. The values
    /// are put at their table positions of a mock chunk.
    fn verify_update(&self, chunk: &DataChunk, column_ids: &[usize]) -> Result<()> {
        for check in &self.checks {
            if !check
                .bound_columns
                .iter()
                .any(|column| column_ids.contains(column))
            {
                continue;
            }
            let columns = self
                .types
                .iter()
                .enumerate()
                .map(|(column, ty)| {
                    column_ids.iter().position(|&id| id == column).map_or_else(
                        || Vector::constant_null(ty.clone()),
                        |position| chunk.column(position).clone(),
                    )
                })
                .collect();
            self.verify(check, &DataChunk::new(columns, chunk.len()))?;
        }
        Ok(())
    }
}

/// The storage-level constraints of the table `entry` (stored as `storage`) from its
/// bound constraints; foreign keys are resolved to the other table's storage through
/// `catalogs`.
pub fn table_constraints(
    transaction: &Transaction,
    catalogs: &[Arc<Catalog>],
    entry: &CatalogEntry,
    storage: &Arc<DataTable>,
    bound: &[BoundConstraint],
) -> Result<TableConstraints> {
    let mut constraints = TableConstraints::default();
    if let EntryKind::Table(table) = &entry.kind {
        constraints.column_names = table
            .physical_columns()
            .map(|(_, _, column)| column.name.clone())
            .collect();
    }
    // Foreign keys reference tables of the table's own catalog and schema: foreign keys
    // across schemas cannot be created (`info.schema.GetEntry(fk.info.table)`,
    // `duck_table_entry.cpp:146`), and the schema of a nested table is its whole path.
    let own_catalog: Vec<Arc<Catalog>> = catalogs
        .iter()
        .filter(|catalog| catalog.io().is_ok_and(|io| Arc::ptr_eq(io, storage.io())))
        .take(1)
        .cloned()
        .collect();
    let catalogs = if own_catalog.is_empty() {
        catalogs
    } else {
        &own_catalog[..]
    };
    let mut checks = Vec::new();
    let mut generated = Vec::new();
    for constraint in bound {
        match constraint {
            BoundConstraint::NotNull(column) => constraints.not_null.push(*column),
            BoundConstraint::Check {
                expression,
                bound_columns,
                text,
            } => checks.push(CheckConstraint {
                expression: unnamed(expression),
                bound_columns: bound_columns.clone(),
                text: text.clone(),
            }),
            BoundConstraint::Unique { .. } => {}
            BoundConstraint::Generated { expression, text } => {
                generated.push((unnamed(expression), text.clone()));
            }
            BoundConstraint::ForeignKey(fk) => {
                let other = if fk.fk_type == ForeignKeyType::FkTypeSelfReferenceTable {
                    Some(Arc::clone(storage))
                } else {
                    find_storage(transaction, catalogs, &storage.info().schema_name(), &fk.table)
                };
                let Some(other) = other else {
                    continue;
                };
                let append = BoundForeignKey {
                    kind: ForeignKeyKind::Append,
                    other: Arc::clone(&other),
                    columns: fk.fk_keys.clone(),
                    other_columns: fk.pk_keys.clone(),
                };
                let delete = BoundForeignKey {
                    kind: ForeignKeyKind::Delete,
                    other,
                    columns: fk.pk_keys.clone(),
                    other_columns: fk.fk_keys.clone(),
                };
                match fk.fk_type {
                    ForeignKeyType::FkTypeForeignKeyTable => constraints.foreign_keys.push(append),
                    ForeignKeyType::FkTypePrimaryKeyTable => constraints.foreign_keys.push(delete),
                    ForeignKeyType::FkTypeSelfReferenceTable => {
                        constraints.foreign_keys.push(append);
                        constraints.foreign_keys.push(delete);
                    }
                }
            }
        }
    }
    if !checks.is_empty() || !generated.is_empty() {
        constraints.verifier = Some(Arc::new(CheckVerifier {
            table: storage.name(),
            types: storage.types(),
            checks,
            generated,
        }));
    }
    Ok(constraints)
}

/// `expression` without the column names its errors would mention: a constraint reads the
/// columns of the row by position.
fn unnamed(expression: &Expression) -> Expression {
    fn clear(expression: &mut Expression) {
        expression.alias = roastedduck_common::ByteString::new();
        expression.for_each_child_mut(clear);
    }
    let mut expression = expression.clone();
    clear(&mut expression);
    expression
}

/// The storage of table `schema.name`, looked up in the first catalog that has it.
fn find_storage(
    transaction: &Transaction,
    catalogs: &[Arc<Catalog>],
    schema: &roastedduck_ast::SchemaKey,
    name: &[u8],
) -> Option<Arc<DataTable>> {
    catalogs.iter().find_map(|catalog| {
        let entry = catalog.get_entry(transaction, CatalogType::Table, schema, name)?;
        match &entry.kind {
            EntryKind::Table(table) => table.storage.clone(),
            _ => None,
        }
    })
}
