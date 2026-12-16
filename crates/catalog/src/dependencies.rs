//! The dependencies of catalog entries: the ones an entry stores (DuckDB's
//! `StandardEntry::dependencies`, in the order of DuckDB's set) and the ones the dependency
//! manager enforces, as DuckDB's catalog derives them when it creates, loads and alters
//! entries.

use roastedduck_ast::{CatalogType as AstCatalogType, DependencySet, LogicalDependency, SchemaKey};

/// The dependencies a deserialized `CreateInfo` holds in memory
/// (`LogicalDependencyList::Deserialize`): each one is moved into `catalog`, the catalog it
/// is read into (`LogicalDependency(TryGet<Catalog>(), ...)`), and inserted into the set in
/// its stored order.
pub fn read_dependencies(stored: &[LogicalDependency], catalog: impl AsRef<[u8]>) -> Vec<LogicalDependency> {
    let catalog = catalog.as_ref();
    DependencySet::read(stored.iter().map(|dependency| LogicalDependency {
        catalog: catalog.into(),
        ..dependency.clone()
    }))
    .to_vec()
}

/// `DuckSchemaEntry::CreateTable`: the dependencies a new table stores and the ones the
/// dependency manager records, from the bound info's (`bound`) and the tables its foreign
/// keys reference (`referenced`, in constraint order). The table's set is a copy of the
/// info's, to which every dependency of the info's set, the referenced tables added, is
/// added again; the dependency manager gets the info's.
pub fn created_table_dependencies(
    bound: &[LogicalDependency],
    referenced: impl IntoIterator<Item = LogicalDependency>,
) -> (Vec<LogicalDependency>, Vec<LogicalDependency>) {
    let mut info = DependencySet::from_dependencies(bound);
    let mut table = info.clone();
    for dependency in referenced {
        info.add(dependency);
    }
    let info = info.to_vec();
    for dependency in &info {
        table.add(dependency.clone());
    }
    let manager = manager_dependencies(AstCatalogType::TableEntry, &info);
    (table.to_vec(), manager)
}

/// `DuckSchemaEntry::CreateIndex`: the bound info's dependencies with the index's table
/// added, blocking nothing (an index is dropped along with its table).
pub fn created_index_dependencies(
    bound: &[LogicalDependency],
    table: LogicalDependency,
) -> Vec<LogicalDependency> {
    let mut set = DependencySet::from_dependencies(bound);
    set.add(LogicalDependency {
        flags: LogicalDependency::NO_FLAGS,
        ..table
    });
    set.to_vec()
}

/// The dependencies the dependency manager records for an entry of type `entry_type` that
/// stores `stored` (`DependencyManager::CreateDependencies`), without the one on the
/// entry's schema (every entry depends on its schema, which roastedDuck's schemas check
/// themselves). Indexes stored before dependency flags were serialized carry the default,
/// blocking flag on dependencies that never blocked anything.
pub fn manager_dependencies(
    entry_type: AstCatalogType,
    stored: &[LogicalDependency],
) -> Vec<LogicalDependency> {
    stored
        .iter()
        .filter(|dependency| dependency.entry.catalog_type != AstCatalogType::SchemaEntry)
        .map(|dependency| {
            let mut dependency = dependency.clone();
            if entry_type == AstCatalogType::IndexEntry && dependency.flags == LogicalDependency::BLOCKING {
                dependency.flags = LogicalDependency::NO_FLAGS;
            }
            dependency
        })
        .collect()
}

/// `FindForeignKeyInformation`: the `ALTER`s that tell the tables the foreign keys of
/// table `table` (in `schema` of `catalog`, with `constraints`) reference about it, in
/// constraint order: `AFT_ADD` when the table is created, `AFT_DELETE` when it is dropped.
pub fn foreign_key_alters(
    catalog: impl AsRef<[u8]>,
    schema: &SchemaKey,
    table: impl AsRef<[u8]>,
    constraints: &[roastedduck_ast::Constraint],
    alter_type: roastedduck_ast::AlterForeignKeyType,
) -> Vec<roastedduck_ast::AlterInfo> {
    use roastedduck_ast::{AlterForeignKeyInfo, AlterInfoKind, AlterTableInfo, Constraint, ForeignKeyType};
    constraints
        .iter()
        .filter_map(|constraint| match constraint {
            Constraint::ForeignKey(fk) if fk.fk_type == ForeignKeyType::FkTypeForeignKeyTable => Some(fk),
            _ => None,
        })
        .map(|fk| roastedduck_ast::AlterInfo {
            catalog: catalog.as_ref().into(),
            schema: schema.clone(),
            name: fk.table.clone(),
            if_not_found: roastedduck_ast::OnEntryNotFound::ThrowException,
            allow_internal: false,
            kind: AlterInfoKind::AlterTable(AlterTableInfo::ForeignKeyConstraint(Box::new(
                AlterForeignKeyInfo {
                    fk_table: table.as_ref().into(),
                    pk_columns: fk.pk_columns.clone(),
                    fk_columns: fk.fk_columns.clone(),
                    pk_keys: fk.pk_keys.clone(),
                    fk_keys: fk.fk_keys.clone(),
                    alter_fk_type: alter_type,
                },
            ))),
        })
        .collect()
}

/// Whether a dependency blocks dropping the entry it names without CASCADE
/// (`CascadeDrop`): blocking dependencies and ownership do.
pub fn blocks_drop(dependency: &LogicalDependency) -> bool {
    dependency.flags & (LogicalDependency::BLOCKING | LogicalDependency::OWNED_BY) != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_ast::CatalogType as T;

    fn dependency(catalog: &str, catalog_type: T, schema: &str, name: &str) -> LogicalDependency {
        LogicalDependency::on_entry(catalog, catalog_type, SchemaKey::new(schema), name)
    }

    fn names(dependencies: &[LogicalDependency]) -> Vec<String> {
        dependencies
            .iter()
            .map(|dependency| {
                let schema =
                    String::from_utf8_lossy(dependency.entry.schema.dotted().as_bytes()).into_owned();
                format!(
                    "{schema}.{}",
                    String::from_utf8_lossy(dependency.entry.name.as_bytes())
                )
            })
            .collect()
    }

    /// `AddDependency` of each lookup in order, as the binder records them.
    fn bound(lookups: &[LogicalDependency]) -> Vec<LogicalDependency> {
        let mut set = DependencySet::default();
        for lookup in lookups {
            set.add(lookup.clone());
        }
        set.to_vec()
    }

    /// The orders below are what the C++ DuckDB 2.0.1 CLI (libc++) checkpoints for the same
    /// statements: `CREATE TABLE [s.]t(id INT DEFAULT nextval('[s.]seq'), m mood)` binds the
    /// schema, the column types and then the defaults.
    #[test]
    fn created_tables_store_dependencies_in_duckdbs_order() {
        for catalog in ["x", "db"] {
            let lookups = [
                dependency(catalog, T::SchemaEntry, "", "main"),
                dependency(catalog, T::TypeEntry, "main", "mood"),
                dependency(catalog, T::SequenceEntry, "main", "seq"),
            ];
            let (stored, manager) = created_table_dependencies(&bound(&lookups), []);
            assert_eq!(names(&stored), [".main", "main.mood", "main.seq"], "{catalog}");
            assert_eq!(manager.len(), 2, "the schema is no dependency of the manager's");
        }
        let lookups = [
            dependency("x", T::SchemaEntry, "", "s"),
            dependency("x", T::TypeEntry, "main", "mood"),
            dependency("x", T::SequenceEntry, "s", "seq"),
        ];
        let (stored, _) = created_table_dependencies(&bound(&lookups), []);
        assert_eq!(names(&stored), ["s.seq", ".s", "main.mood"]);
        // A foreign key's table, looked up while binding and added again by the catalog.
        let lookups = [
            dependency("x", T::SchemaEntry, "", "main"),
            dependency("x", T::TableEntry, "main", "t"),
        ];
        let (stored, manager) =
            created_table_dependencies(&bound(&lookups), [dependency("x", T::TableEntry, "main", "t")]);
        assert_eq!(names(&stored), [".main", "main.t"]);
        assert_eq!(names(&manager), ["main.t"]);
    }

    /// Loading moves the dependencies into the catalog the file is attached as, which can
    /// reorder them (C++ 2.0.1 reloading the files above).
    #[test]
    fn loaded_tables_reorder_their_dependencies_like_duckdb() {
        let stored = [
            dependency("x", T::SchemaEntry, "", "main"),
            dependency("x", T::TypeEntry, "main", "mood"),
            dependency("x", T::SequenceEntry, "main", "seq"),
        ];
        for (catalog, expected) in [
            ("x", [".main", "main.mood", "main.seq"]),
            ("y", [".main", "main.mood", "main.seq"]),
            ("db", [".main", "main.mood", "main.seq"]),
            ("zz", ["main.mood", ".main", "main.seq"]),
        ] {
            let (loaded, _) = created_table_dependencies(&read_dependencies(&stored, catalog), []);
            assert_eq!(names(&loaded), expected, "{catalog}");
            assert!(loaded.iter().all(|dependency| dependency.catalog == catalog));
        }
        let stored = [
            dependency("x", T::SequenceEntry, "s", "seq"),
            dependency("x", T::SchemaEntry, "", "s"),
            dependency("x", T::TypeEntry, "main", "mood"),
        ];
        let (loaded, _) = created_table_dependencies(&read_dependencies(&stored, "y"), []);
        assert_eq!(names(&loaded), ["s.seq", ".s", "main.mood"]);
    }

    /// `CREATE INDEX ix2 ON t(plus1(i))`: the macro (blocking and alter-blocking) from the
    /// binder, the table (no flags) from the catalog; `CREATE TYPE ts AS STRUCT(a mood,
    /// b mood[], c ti)` looks up `mood` twice.
    #[test]
    fn indexes_and_types_store_dependencies_in_duckdbs_order() {
        let mut lookup = dependency("x", T::MacroEntry, "main", "plus1");
        lookup.flags = LogicalDependency::BLOCKING | LogicalDependency::ALTER_BLOCKING;
        let stored =
            created_index_dependencies(&bound(&[lookup]), dependency("x", T::TableEntry, "main", "t"));
        assert_eq!(names(&stored), ["main.t", "main.plus1"]);
        assert_eq!(stored[0].flags, LogicalDependency::NO_FLAGS);
        let manager = manager_dependencies(T::IndexEntry, &stored);
        assert_eq!(
            manager
                .iter()
                .filter(|dependency| blocks_drop(dependency))
                .count(),
            1
        );
        let types = bound(&[
            dependency("x", T::TypeEntry, "main", "mood"),
            dependency("x", T::TypeEntry, "main", "mood"),
            dependency("x", T::TypeEntry, "main", "ti"),
        ]);
        assert_eq!(names(&types), ["main.ti", "main.mood"]);
        // Indexes stored before flags were serialized carry the blocking default.
        let legacy = manager_dependencies(T::IndexEntry, &[dependency("x", T::TableEntry, "main", "t")]);
        assert!(!blocks_drop(&legacy[0]));
    }
}
