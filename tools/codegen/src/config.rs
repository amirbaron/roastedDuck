//! What to generate where, and the Rust-specific overrides on top of DuckDB's specs.
//!
//! DuckDB's specs describe the serialized form; they don't say which pointers may be
//! NULL, how C++ member names map to idiomatic Rust, or which classes have hand-written
//! (`custom_implementation`-style) code. Those decisions live here.
//!
//! Most classes become Rust types of the same shape. The logical plan's operators and
//! expressions do not: roastedduck's are shaped for planning, so their specs become property
//! structs ([`Content::Properties`]) that hand-written `Serialize` impls fill in.

/// A crate receiving generated code under `src/generated/`.
#[derive(Debug)]
pub struct Target {
    /// Crate directory, relative to the workspace root.
    pub crate_dir: &'static str,
    /// The crate's name in Rust paths (`roastedduck_types`).
    pub crate_name: &'static str,
    /// Derives on every generated struct and subclass enum (besides `Clone, Debug`).
    pub derives: &'static [&'static str],
    pub modules: &'static [Module],
}

/// One generated file (`src/generated/<name>.rs`).
#[derive(Debug)]
pub struct Module {
    pub name: &'static str,
    /// What the module contains.
    pub content: Content,
}

#[derive(Debug)]
pub enum Content {
    /// Classes from a spec file; `None` selects all classes of the file.
    Classes {
        spec: &'static str,
        classes: Option<&'static [&'static str]>,
    },
    /// Property structs: for each class of a spec file (`None`: all of them) a struct of
    /// its members as the serializer writes them, borrowed, with its `SerializeObject`
    /// impl. The class's Rust type is hand-written; its `Serialize` impl fills one in.
    /// Borrowed writer properties. Context-dependent readers are handwritten.
    Properties {
        spec: &'static str,
        classes: Option<&'static [&'static str]>,
    },
    /// C++ enums with their `EnumUtil` string tables.
    Enums(&'static [&'static str]),
    /// The serialization version table from `version_map.json`.
    VersionMap,
}

/// Overrides for one spec class.
#[derive(Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent per-class overrides, each defaulting to off"
)]
pub struct ClassConfig {
    pub class: &'static str,
    /// Rust name, if not derived from the C++ name.
    pub rust_name: Option<&'static str>,
    /// The type and its `SerializeObject`/`DeserializeObject` impls are hand-written.
    pub custom: bool,
    /// Hierarchy roots: the name of the enum of subclasses (default `<Name>Kind`).
    pub kind_name: Option<&'static str>,
    /// Hierarchy roots: suffix removed from `class_type` values to name the variants.
    pub strip_suffix: Option<&'static str>,
    /// Hierarchy roots: explicit variant names, by `class_type` value.
    pub variant_names: &'static [(&'static str, &'static str)],
    /// Hierarchy roots: subclasses (by `class_type` value) whose deserialization yields no
    /// object at all (C++ `custom_switch_code` returning `nullptr`); the root's
    /// deserializer then returns `Option<Self>`.
    pub null_variants: &'static [&'static str],
    /// Subclasses: Rust expression replacing the base's deserialization switch arm
    /// (C++ `custom_switch_code`). It may use `deserializer` and the base members'
    /// local variables, and must evaluate to the kind enum (or `return` early).
    pub deserialize_arm: Option<&'static str>,
    /// Subclasses: no variant in the kind enum (classes that only exist to read old data).
    pub no_variant: bool,
    /// Subclasses: Rust expression replacing `value.serialize_fields(serializer)` in the
    /// kind's serialization (it may use the root's `kind_context` parameter).
    pub serialize_arm: Option<&'static str>,
    /// Hierarchy roots with shared members: a parameter the kind's serialization receives
    /// from the root (`("expression_type: ExpressionType", "self.expression_type")`).
    pub kind_context: Option<(&'static str, &'static str)>,
    /// Hierarchy roots: Rust expression for the discriminant to write, when a subclass
    /// writes itself as another subclass for older versions (C++ `LegacySerialize`).
    pub serialize_discriminant: Option<&'static str>,
    /// Subclasses: box the variant (or not) regardless of its estimated size, to keep the
    /// Rust shape it had before a spec change.
    pub boxed: Option<bool>,
    /// Where the spec's C++ `finalize_deserialization` code is ported, if not in a custom
    /// class (the generator refuses unported custom C++ code).
    pub finalize_ported_in: Option<&'static str>,
    /// A tagged hierarchy whose invariants depend on its decoded variant.
    pub verify_deserialized: bool,
    /// Rust statements run after the members are read into locals and before the object
    /// is built: the port of the spec's `methods` calls and `finalize_deserialization`.
    /// They may rebind locals (`let qualified_name = ...;`) and `return` early.
    pub finalize: Option<&'static str>,
    pub fields: &'static [FieldConfig],
    /// Additional derives.
    pub derives: &'static [&'static str],
    /// Hierarchy roots: variants for C++ subclasses that have no serialization spec
    /// because they never reach a serializer.
    pub extra_variants: &'static [ExtraVariant],
    /// In-memory members that are not serialized (such as the parsed options of a COPY,
    /// which the binder turns into the serialized ones).
    pub extra_fields: &'static [ExtraField],
    /// Lay the struct out like the C++ one (`#[repr(C)]`), for types stored in vectors
    /// whose bytes are read field by field (`interval_t`).
    pub repr_c: bool,
    /// Property structs: the hand-written type holding the class's data (a path from its
    /// crate's root), as members of other classes refer to it.
    pub data_type: Option<&'static str>,
    /// The class's `Clone` is hand-written instead of derived: the roots of the parse tree
    /// copy a level on a stack that holds it (`crate::deep_clone`).
    pub hand_written_clone: bool,
}

impl ClassConfig {
    pub const DEFAULT: Self = Self {
        class: "",
        rust_name: None,
        custom: false,
        kind_name: None,
        strip_suffix: None,
        variant_names: &[],
        null_variants: &[],
        deserialize_arm: None,
        no_variant: false,
        serialize_arm: None,
        kind_context: None,
        serialize_discriminant: None,
        boxed: None,
        finalize_ported_in: None,
        verify_deserialized: false,
        finalize: None,
        fields: &[],
        derives: &[],
        extra_variants: &[],
        extra_fields: &[],
        repr_c: false,
        data_type: None,
        hand_written_clone: false,
    };
}

/// A member of the C++ class that its serialization spec leaves out; deserialization
/// initializes it with `default`.
#[derive(Debug)]
pub struct ExtraField {
    pub name: &'static str,
    /// The field type, as a Rust path.
    pub ty: &'static str,
    pub doc: &'static str,
    /// Rust expression of the value after deserialization.
    pub default: &'static str,
}

/// A hand-written variant of a kind enum, for a C++ subclass without a serialization spec
/// (such as the binder's in-place `BoundExpression`). Deserializing its discriminant keeps
/// failing like any other unsupported value.
#[derive(Debug)]
pub struct ExtraVariant {
    pub variant: &'static str,
    /// The payload type, as a Rust path.
    pub ty: &'static str,
    /// The discriminant value (C++ enum member) of the subclass.
    pub discriminant: &'static str,
    pub doc: &'static str,
    /// Rust expression returned by `serialize_fields` for this variant.
    pub serialize: &'static str,
}

/// Overrides for one member.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools, reason = "independent per-member switches")]
pub struct FieldConfig {
    /// The spec member name.
    pub member: &'static str,
    /// Rust field name, if not the spec member name.
    pub rename: Option<&'static str>,
    /// A pointer that is never NULL in a well-formed tree: `Box<T>` instead of `Option<Box<T>>`.
    pub required: bool,
    /// Rust expression computing the value to write (C++ `serialize_property` methods);
    /// may use `self` and `serializer`.
    pub serialize_with: Option<&'static str>,
    /// A decoder for members with class-specific defaults or null diagnostics.
    /// The decoder receives the deserializer, property id and property name.
    pub read_with: Option<&'static str>,
    /// Property structs: the field's Rust type, where the hand-written type holds the
    /// member as another type that writes it the same way (a `usize` index, or a type
    /// of a crate the class's crate does not depend on).
    pub property_type: Option<&'static str>,
    /// An owned Rust field type with the same wire representation as the spec type.
    /// Used while replacing C++ byte strings at their actual name boundaries.
    pub field_type: Option<&'static str>,
    /// Rust condition for the spec's C++ `serialize_condition` (may use `self`).
    pub serialize_condition: Option<&'static str>,
    /// Read into a local for `finalize` only, not a field of the struct (the C++ class
    /// has no such member: the value is applied through a method or a computed property).
    pub local: bool,
    /// A struct field even though the spec passes it to a `methods` call (the Rust type
    /// keeps the C++ 1.5.6 member).
    pub field: bool,
    /// A pointer declared as a subclass (`"base"` in the spec) that is held as its
    /// hierarchy root (whose members are shared, so it has no plain subclass type).
    pub as_base: bool,
}

impl FieldConfig {
    pub const DEFAULT: Self = Self {
        member: "",
        rename: None,
        required: false,
        serialize_with: None,
        read_with: None,
        property_type: None,
        field_type: None,
        serialize_condition: None,
        local: false,
        field: false,
        as_base: false,
    };
}

const fn byte_string(member: &'static str) -> FieldConfig {
    FieldConfig {
        member,
        field_type: Some("roastedduck_common::ByteString"),
        ..FieldConfig::DEFAULT
    }
}
const fn byte_strings(member: &'static str) -> FieldConfig {
    FieldConfig {
        member,
        field_type: Some("Vec<roastedduck_common::ByteString>"),
        ..FieldConfig::DEFAULT
    }
}

const fn typed_field(member: &'static str, ty: &'static str) -> FieldConfig {
    FieldConfig {
        member,
        field_type: Some(ty),
        ..FieldConfig::DEFAULT
    }
}

const fn required(member: &'static str) -> FieldConfig {
    FieldConfig {
        member,
        required: true,
        ..FieldConfig::DEFAULT
    }
}

const fn rename(member: &'static str, to: &'static str) -> FieldConfig {
    FieldConfig {
        member,
        rename: Some(to),
        ..FieldConfig::DEFAULT
    }
}

/// A name kept as a field although the spec passes it to `SetQualifiedName` and writes
/// it from the qualified name (`write`: the field, as an expression).
const fn name_field(member: &'static str, write: &'static str) -> FieldConfig {
    FieldConfig {
        member,
        field: true,
        serialize_with: Some(write),
        ..FieldConfig::DEFAULT
    }
}

const fn serialize_with(member: &'static str, expr: &'static str) -> FieldConfig {
    FieldConfig {
        member,
        serialize_with: Some(expr),
        ..FieldConfig::DEFAULT
    }
}

/// A `qualified_name` property: written from v2.0.0, or earlier when the catalog, schema
/// and name properties cannot hold the path (a nested schema).
const fn qualified_name_condition(member: &'static str) -> FieldConfig {
    FieldConfig {
        member,
        serialize_condition: Some("self.qualified_name.path.len() > 3"),
        ..FieldConfig::DEFAULT
    }
}

const fn property_type(member: &'static str, ty: &'static str) -> FieldConfig {
    FieldConfig {
        member,
        property_type: Some(ty),
        ..FieldConfig::DEFAULT
    }
}

/// Types that are not generated, with the crate that defines them (re-exported at its
/// root) and how they are written.
pub const EXTERNAL_TYPES: &[(&str, &str, &str)] = &[
    ("LogicalType", "roastedduck_types", "LogicalType"),
    ("Value", "roastedduck_types", "Value"),
    (
        "ColumnDataCollection",
        "roastedduck_types",
        "ColumnDataCollection",
    ),
    (
        "CoordinateReferenceSystem",
        "roastedduck_types",
        "CoordinateReferenceSystem",
    ),
    // Hand-written in `crates/ast/src/qualified_name.rs` (C++ `Serialize` is hand-written too).
    ("QualifiedName", "roastedduck_ast", "QualifiedName"),
    // Hand-written in `crates/ast/src/parsed_data.rs` (C++ `Serialize` is hand-written too).
    (
        "ExternalResourceOptions",
        "roastedduck_ast",
        "ExternalResourceOptions",
    ),
    ("MetaBlockPointer", "roastedduck_storage", "metadata::MetaBlockPointer"),
    ("LogicalIndex", "roastedduck_common", "LogicalIndex"),
    ("PhysicalIndex", "roastedduck_common", "PhysicalIndex"),
];

/// Every generated file.
///
/// Specs are read from `specs/` (DuckDB 2.0.1). The storage table filters and
/// type information still follow the DuckDB 1.5.6 specs in
/// `specs-1.5.6/` (`../specs-1.5.6/<file>`), until those classes are ported to 2.0.1.
pub const TARGETS: &[Target] = &[
    Target {
        crate_dir: "crates/serde",
        crate_name: "roastedduck_serde",
        derives: &[],
        modules: &[Module {
            name: "version_map",
            content: Content::VersionMap,
        }],
    },
    Target {
        crate_dir: "crates/types",
        crate_name: "roastedduck_types",
        // Types are compared and hashed (type maps, catalog lookups).
        derives: &["PartialEq", "Eq", "Hash"],
        modules: &[
            Module {
                name: "enums",
                content: Content::Enums(&[
                    "LogicalTypeId",
                    "ExtraTypeInfoType",
                    "GeometryStorageType",
                    "ColumnIndexType",
                ]),
            },
            Module {
                name: "type_info",
                content: Content::Classes {
                    spec: "../specs-1.5.6/types.json",
                    classes: None,
                },
            },
            Module {
                name: "interval",
                content: Content::Classes {
                    spec: "nodes.json",
                    classes: Some(&["interval_t"]),
                },
            },
            Module {
                name: "column_index",
                content: Content::Properties {
                    spec: "nodes.json",
                    classes: Some(&["ColumnIndex"]),
                },
            },
        ],
    },
    Target {
        crate_dir: "crates/ast",
        crate_name: "roastedduck_ast",
        derives: &["PartialEq"],
        modules: &[
            Module {
                name: "enums",
                content: Content::Enums(&[
                    "AggregateHandling",
                    "AlterDatabaseType",
                    "AlterForeignKeyType",
                    "AlterSchemaType",
                    "AlterTableType",
                    "AlterType",
                    "AlterViewType",
                    "CTEMaterialize",
                    "CatalogType",
                    "CompressionType",
                    "ConstraintType",
                    "DeprecatedIndexType",
                    "ExplainType",
                    "ExpressionClass",
                    "ExpressionType",
                    "ExtraDropInfoType",
                    "ForeignKeyType",
                    "IndexConstraintType",
                    "InsertColumnOrder",
                    "JoinRefType",
                    "JoinType",
                    "LambdaSyntaxType",
                    "LimitValueType",
                    "LiteralKind",
                    "LoadType",
                    "MacroType",
                    "MergeActionCondition",
                    "MergeActionType",
                    "OnConflictAction",
                    "OnCreateConflict",
                    "OnEntryNotFound",
                    "OrderByNullType",
                    "OrderType",
                    "OrdinalityType",
                    "ParseInfoType",
                    "QueryNodeType",
                    "ResultModifierType",
                    "SampleMethod",
                    "SecretPersistType",
                    "SetOperationType",
                    "SetScope",
                    "SetType",
                    "ShowType",
                    "StatementType",
                    "SubqueryType",
                    "TableColumnType",
                    "TableReferenceType",
                    "TransactionInvalidationPolicy",
                    "TransactionModifierType",
                    "TransactionType",
                    "TriggerEventType",
                    "TriggerForEach",
                    "TriggerTiming",
                    "ViewSecurityType",
                    "WindowBoundary",
                    "WindowExcludeMode",
                    "ExtensionRepositoryType",
                    "ExternalResourceOperation",
                ]),
            },
            Module {
                name: "parsed_expression",
                content: Content::Classes {
                    spec: "parsed_expression.json",
                    classes: None,
                },
            },
            Module {
                name: "query_node",
                content: Content::Classes {
                    spec: "query_node.json",
                    classes: None,
                },
            },
            Module {
                name: "result_modifier",
                content: Content::Classes {
                    spec: "result_modifier.json",
                    classes: Some(&[
                        "ResultModifier",
                        "LimitModifier",
                        "DistinctModifier",
                        "OrderModifier",
                        "LegacyLimitPercentModifier",
                    ]),
                },
            },
            Module {
                name: "tableref",
                content: Content::Classes {
                    spec: "tableref.json",
                    classes: Some(&[
                        "TableRef",
                        "BaseTableRef",
                        "JoinRef",
                        "SubqueryRef",
                        "TableFunctionRef",
                        "EmptyTableRef",
                        "ExpressionListRef",
                        "ColumnDataRef",
                        "PivotRef",
                        "ShowRef",
                        "AtClause",
                    ]),
                },
            },
            Module {
                name: "statement",
                content: Content::Classes {
                    spec: "statement.json",
                    classes: None,
                },
            },
            Module {
                name: "nodes",
                content: Content::Classes {
                    spec: "nodes.json",
                    classes: Some(&[
                        "CommonTableExpressionInfo",
                        "CommonTableExpressionMap",
                        "OrderByNode",
                        "CaseCheck",
                        "FunctionArgument",
                        "Literal",
                        "SampleOptions",
                        "PivotColumn",
                        "PivotColumnEntry",
                        "ColumnDefinition",
                        "ColumnList",
                        "QualifiedColumnName",
                        "VacuumOptions",
                        "ExportedTableInfo",
                        "ExportedTableData",
                    ]),
                },
            },
            Module {
                name: "constraint",
                content: Content::Classes {
                    spec: "constraint.json",
                    classes: None,
                },
            },
            Module {
                name: "create_info",
                content: Content::Classes {
                    spec: "create_info.json",
                    classes: None,
                },
            },
            Module {
                name: "parse_info",
                content: Content::Classes {
                    spec: "parse_info.json",
                    classes: None,
                },
            },
            Module {
                name: "macro_function",
                content: Content::Classes {
                    spec: "macro_function.json",
                    classes: None,
                },
            },
            Module {
                name: "extra_drop_info",
                content: Content::Classes {
                    spec: "extra_drop_info.json",
                    classes: None,
                },
            },
            Module {
                name: "dependency",
                content: Content::Classes {
                    spec: "dependency.json",
                    classes: None,
                },
            },
        ],
    },
    Target {
        crate_dir: "crates/storage",
        crate_name: "roastedduck_storage",
        derives: &[],
        modules: &[
            Module {
                name: "enums",
                content: Content::Enums(&[
                    "TableFilterType",
                    "OrderByStatistics",
                    "OrderByColumnType",
                    "StorageIndexType",
                ]),
            },
            Module {
                name: "table_filter",
                content: Content::Properties {
                    spec: "../specs-1.5.6/table_filter.json",
                    classes: None,
                },
            },
            Module {
                name: "nodes",
                content: Content::Properties {
                    spec: "../specs-1.5.6/nodes.json",
                    classes: Some(&["TableFilterSet", "RowGroupOrderOptions", "StorageIndex"]),
                },
            },
            Module {
                name: "wal",
                content: Content::Classes {
                    spec: "wal.json",
                    classes: None,
                },
            },
        ],
    },
    Target {
        crate_dir: "crates/planner",
        crate_name: "roastedduck_planner",
        derives: &["PartialEq"],
        modules: &[
            Module {
                name: "enums",
                content: Content::Enums(&[
                    "LogicalOperatorType",
                    "DistinctType",
                    "AggregateType",
                    "LimitNodeType",
                    "TupleDataValidityType",
                    "FileNameSegmentType",
                    "CopyOverwriteMode",
                    "CopyFunctionReturnType",
                    "PreserveOrderType",
                ]),
            },
            Module {
                name: "logical_operator",
                content: Content::Properties {
                    spec: "logical_operator.json",
                    classes: None,
                },
            },
            Module {
                name: "expression",
                content: Content::Properties {
                    spec: "expression.json",
                    classes: None,
                },
            },
            Module {
                name: "nodes",
                content: Content::Properties {
                    spec: "nodes.json",
                    classes: Some(&[
                        "BoundOrderByNode",
                        "BoundLimitNode",
                        "BoundCaseCheck",
                        "BoundPivotInfo",
                        "ColumnBinding",
                        "BoundParameterData",
                        "JoinCondition",
                        "ExtraOperatorInfo",
                    ]),
                },
            },
            Module {
                name: "result_modifier",
                content: Content::Properties {
                    spec: "result_modifier.json",
                    classes: Some(&["BoundOrderModifier"]),
                },
            },
        ],
    },
];

/// Enums still generated from DuckDB 1.5.6 (`specs-1.5.6/enums.json`): their 2.0.1 changes
/// belong to classes not ported to 2.0.1 yet (bound expressions and plans, table filters,
/// type infos, compression, settings), or they are not `enum class`es in 2.0.1 headers.
pub const LEGACY_ENUMS: &[&str] = &[
    "ExpressionClass",
    "ExtraTypeInfoType",
    "TableFilterType",
    "CompressionType",
    "SecretPersistType",
];

/// Rust variant names for C++ enum members whose mechanical CamelCase is awkward.
pub const ENUM_VARIANT_NAMES: &[(&str, &[(&str, &str)])] = &[(
    "LogicalTypeId",
    &[
        ("SQLNULL", "SqlNull"),
        ("TINYINT", "TinyInt"),
        ("SMALLINT", "SmallInt"),
        ("BIGINT", "BigInt"),
        ("HUGEINT", "HugeInt"),
        ("UTINYINT", "UTinyInt"),
        ("USMALLINT", "USmallInt"),
        ("UINTEGER", "UInteger"),
        ("UBIGINT", "UBigInt"),
        ("UHUGEINT", "UHugeInt"),
    ],
)];

/// A legacy `schema` or `name` property of a WAL entry: written for storage versions
/// before v2.0.0 from the entry's `qualified_name` (`LegacySchema()`, `LegacyName()`), and
/// read only to name an entry logged before v2.0.0.
const fn wal_legacy(member: &'static str, write: &'static str) -> FieldConfig {
    FieldConfig {
        member,
        local: true,
        serialize_with: Some(write),
        ..FieldConfig::DEFAULT
    }
}

/// The `finalize_deserialization` of the WAL entries that name a catalog entry: an entry
/// logged before v2.0.0 is named by its legacy schema and name.
const WAL_LEGACY_QUALIFIED_NAME: &str = "let qualified_name = if qualified_name.path.is_empty() { \
     roastedduck_ast::QualifiedName { path: vec![schema, name] } } else { qualified_name };";

/// A WAL entry naming a catalog entry by its `qualified_name` (the schema path and the name),
/// with the legacy `schema` and `name` properties of storage versions before v2.0.0.
const fn wal_named_entry(class: &'static str, rust_name: &'static str) -> ClassConfig {
    ClassConfig {
        class,
        rust_name: Some(rust_name),
        fields: WAL_LEGACY_FIELDS,
        finalize: Some(WAL_LEGACY_QUALIFIED_NAME),
        ..ClassConfig::DEFAULT
    }
}

const WAL_LEGACY_FIELDS: &[FieldConfig] = &[
    wal_legacy("schema", "*self.qualified_name.schema()"),
    wal_legacy("name", "*self.qualified_name.name()"),
];

/// A WAL entry carrying the `CreateInfo` of a new catalog entry.
const fn wal_create_entry(class: &'static str, rust_name: &'static str, fields: &'static [FieldConfig]) -> ClassConfig {
    ClassConfig {
        class,
        rust_name: Some(rust_name),
        fields,
        ..ClassConfig::DEFAULT
    }
}

/// Per-class overrides.
pub const CLASSES: &[ClassConfig] = &[
    ClassConfig {
        class: "ExportedTableData",
        fields: &[
            name_field("table_name", "self.table_name"),
            // A schema key; the property is the innermost schema's name.
            FieldConfig {
                member: "schema_name",
                field: true,
                serialize_with: Some("self.schema_name.leaf()"),
                field_type: Some("crate::SchemaKey"),
                ..FieldConfig::DEFAULT
            },
            name_field("database_name", "self.database_name"),
            byte_string("file_path"),
            FieldConfig {
                member: "qualified_name",
                local: true,
                serialize_with: Some(
                    "crate::QualifiedName::from_parts(self.database_name.clone(), &self.schema_name, self.table_name.clone())",
                ),
                ..FieldConfig::DEFAULT
            },
        ],
        finalize: Some(
            "let (database_name, schema_name, table_name) = qualified_name.into_parts_or(database_name, schema_name, table_name);",
        ),
        ..ClassConfig::DEFAULT
    },
    // types.json
    ClassConfig {
        class: "StructTypeInfo",
        fields: &[FieldConfig {
            member: "child_types",
            field_type: Some("Vec<(roastedduck_common::ByteString, LogicalType)>"),
            ..FieldConfig::DEFAULT
        }],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ExtraTypeInfo",
        fields: &[byte_string("alias")],
        kind_name: Some("TypeInfo"),
        strip_suffix: Some("_TYPE_INFO"),
        null_variants: &["INVALID_TYPE_INFO"],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "InvalidTypeInfo",
        no_variant: true,
        deserialize_arm: Some("return Ok(None)"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "EnumTypeInfo",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "UnboundTypeInfo",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "interval_t",
        rust_name: Some("Interval"),
        derives: &["Copy", "Default"],
        repr_c: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ColumnIndex",
        data_type: Some("ColumnIndex"),
        fields: &[
            rename("type", "ty"),
            property_type("field", "&'a roastedduck_common::ByteString"),
        ],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ExtensionTypeInfo",
        derives: &["Default"],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ParameterExpression",
        fields: &[byte_string("identifier")],
        ..ClassConfig::DEFAULT
    },
    // parsed_expression.json
    ClassConfig {
        class: "ParsedExpression",
        hand_written_clone: true,
        fields: &[rename("type", "expression_type")],
        verify_deserialized: true,
        kind_context: Some(("expression_type: ExpressionType", "self.expression_type")),
        extra_variants: &[ExtraVariant {
            variant: "Bound",
            ty: "crate::BoundExpression",
            discriminant: "BOUND_EXPRESSION",
            doc: "A sub-tree already bound by the binder (`BoundExpression`); binding only.",
            serialize: "Err(Error::serialization(\"Cannot serialize bound expression\"))",
        }],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ColumnRefExpression",
        fields: &[FieldConfig {
            member: "column_names",
            field_type: Some("Vec<roastedduck_common::ByteString>"),
            ..FieldConfig::DEFAULT
        }],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BetweenExpression",
        fields: &[required("input"), required("lower"), required("upper")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CaseExpression",
        fields: &[required("else_expr")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CastExpression",
        // Hand-written (`crates/ast/src/expression.rs`): the target is a `TypeExpression`
        // from v2.0.0 and a `LogicalType` before.
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CollateExpression",
        fields: &[required("child"), byte_string("collation")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ComparisonExpression",
        fields: &[required("left"), required("right")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "WindowExpression",
        // Hand-written (`crates/ast/src/expression.rs`): `children` before v2.0.0,
        // `arguments` and `qualified_name` from it.
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "StringTypeInfo",
        fields: &[byte_string("collation")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LoadInfo",
        fields: &[
            byte_string("filename"),
            byte_string("repository"),
            byte_string("version"),
        ],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "FunctionExpression",
        // Hand-written (`crates/ast/src/expression.rs`): `children` before v2.0.0,
        // `arguments` and `qualified_name` from it.
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LambdaExpression",
        fields: &[required("lhs"), required("expr")],
        finalize: Some(
            "let syntax_type = crate::expression::finalize_lambda_syntax(syntax_type, deserializer);",
        ),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "StarExpression",
        custom: true,
        deserialize_arm: Some("crate::StarExpression::deserialize_kind(deserializer, &mut expression_type)?"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "SubqueryExpression",
        fields: &[FieldConfig {
            read_with: Some("crate::verify::read_required"),
            ..required("subquery")
        }],
        ..ClassConfig::DEFAULT
    },
    // query_node.json
    ClassConfig {
        class: "QueryNode",
        hand_written_clone: true,
        strip_suffix: Some("_NODE"),
        verify_deserialized: true,
        variant_names: &[
            ("RECURSIVE_CTE_NODE", "RecursiveCte"),
            ("UPDATE_QUERY_NODE", "Update"),
            ("DELETE_QUERY_NODE", "Delete"),
            ("INSERT_QUERY_NODE", "Insert"),
            ("MERGE_QUERY_NODE", "Merge"),
            ("COPY_QUERY_NODE", "Copy"),
        ],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "SelectNode",
        fields: &[
            FieldConfig {
                read_with: Some("crate::verify::read_from_table"),
                ..required("from_table")
            },
            FieldConfig {
                member: "select_list",
                read_with: Some("crate::verify::read_select_list"),
                ..FieldConfig::DEFAULT
            },
            FieldConfig {
                member: "group_expressions",
                read_with: Some("crate::verify::read_select_list"),
                ..FieldConfig::DEFAULT
            },
        ],
        finalize: Some("crate::verify::verify_group_sets(&group_sets,group_expressions.len())?;"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "SetOperationNode",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "RecursiveCTENode",
        fields: &[
            required("left"),
            required("right"),
            byte_string("cte_name"),
            byte_strings("aliases"),
        ],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CTENode",
        custom: true,
        no_variant: true,
        deserialize_arm: Some("return crate::query_node::read_legacy_cte_node(deserializer)"),
        ..ClassConfig::DEFAULT
    },
    // result_modifier.json
    ClassConfig {
        class: "ResultModifier",
        strip_suffix: Some("_MODIFIER"),
        serialize_discriminant: Some("crate::result_modifier::serialized_type(self, serializer)"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "TypeExpression",
        fields: &[
            serialize_with("catalog", "*self.qualified_name.catalog()"),
            serialize_with("schema", "*self.qualified_name.schema()"),
            serialize_with("type_name", "*self.qualified_name.name()"),
            qualified_name_condition("qualified_name"),
        ],
        finalize: Some("let qualified_name = qualified_name.or_parts(catalog, schema, type_name);"),
        // boxed in the kind enum, as before the 2.0 fields
        boxed: Some(true),
        ..ClassConfig::DEFAULT
    },
    // tableref.json
    ClassConfig {
        class: "ShowRef",
        fields: &[
            serialize_with("table_name", "*self.qualified_name.name()"),
            serialize_with("catalog_name", "*self.qualified_name.catalog()"),
            serialize_with("schema_name", "*self.qualified_name.schema()"),
            qualified_name_condition("qualified_name"),
        ],
        finalize: Some(
            "let qualified_name = qualified_name.or_parts(catalog_name, schema_name, table_name);",
        ),
        // boxed in the kind enum, as before the 2.0 fields
        boxed: Some(true),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ExpressionListRef",
        fields: &[byte_strings("expected_names")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ColumnDataRef",
        fields: &[byte_strings("expected_names")],
        finalize: Some("crate::verify::verify_collection(collection.is_some())?;"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "StructFilter",
        fields: &[property_type("child_name", "&'a roastedduck_common::ByteString")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "TableRef",
        hand_written_clone: true,
        verify_deserialized: true,
        extra_fields: &[ExtraField {
            name: "external_dependency",
            ty: "crate::ExternalDependency",
            doc: "External scan ownership, copied with the tree and never serialized.",
            default: "crate::ExternalDependency::default()",
        }],
        variant_names: &[("EMPTY_FROM", "Empty"), ("SHOW_REF", "Show")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BaseTableRef",
        fields: &[
            serialize_with("schema_name", "*self.qualified_name.schema()"),
            serialize_with("table_name", "*self.qualified_name.name()"),
            serialize_with("catalog_name", "*self.qualified_name.catalog()"),
            qualified_name_condition("qualified_name"),
        ],
        finalize: Some(
            "let qualified_name = qualified_name.or_parts(catalog_name, schema_name, table_name);",
        ),
        // boxed in the kind enum, as before the 2.0 fields
        boxed: Some(true),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "JoinRef",
        fields: &[
            required("left"),
            required("right"),
            serialize_with(
                "ref_type",
                "crate::tableref::serialized_ref_type(self, serializer)?",
            ),
        ],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "SubqueryRef",
        fields: &[FieldConfig {read_with:Some("crate::verify::read_required"),..required("subquery")}, byte_strings("column_name_alias")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "TableFunctionRef",
        fields: &[FieldConfig {
            member: "function",
            required: true,
            serialize_with: Some("self.function"),
            ..FieldConfig::DEFAULT
        }],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "PivotRef",
        fields: &[
            required("source"),
            byte_strings("column_name_alias"),
            byte_strings("unpivot_names"),
            byte_strings("groups"),
        ],
        extra_fields: &[ExtraField {
            name: "bound",
            ty: "Option<Box<crate::BoundPivotSpec>>",
            doc: "`bound_*`: set on a pivot the binder rewrote; never serialized.",
            default: "None",
        }],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "AtClause",
        fields: &[FieldConfig {
            read_with: Some("crate::verify::read_required"),
            ..required("expr")
        }],
        ..ClassConfig::DEFAULT
    },
    // statement.json
    ClassConfig {
        class: "SelectStatement",
        fields: &[
            required("node"),
            FieldConfig {
                member: "named_param_map",
                field_type: Some(
                    "roastedduck_common::CaseInsensitiveMap<u64, roastedduck_common::ByteString>",
                ),
                ..FieldConfig::DEFAULT
            },
        ],
        ..ClassConfig::DEFAULT
    },
    // nodes.json
    ClassConfig {
        class: "CommonTableExpressionInfo",
        // Hand-written (`crates/ast/src/query_node.rs`): the body is a `query_node` from
        // v2.0.0 and a `query` select statement before.
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CommonTableExpressionMap",
        fields: &[FieldConfig {
            member: "map",
            field_type: Some(
                "roastedduck_common::CaseInsensitiveMap<crate::CommonTableExpressionInfo, roastedduck_common::ByteString>",
            ),
            ..FieldConfig::DEFAULT
        }],
        derives: &["Default"],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "OrderByNode",
        fields: &[rename("type", "order_type"), required("expression")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CaseCheck",
        fields: &[required("when_expr"), required("then_expr")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "PivotColumn",
        fields: &[
            byte_string("pivot_enum"),
            byte_strings("unpivot_names"),
            FieldConfig {
                member: "entries",
                serialize_with: Some("crate::tableref::pivot_entries_for_serialization(self, serializer)?"),
                ..FieldConfig::DEFAULT
            },
        ],
        extra_fields: &[ExtraField {
            name: "subquery",
            ty: "Option<Box<crate::QueryNode>>",
            doc: "`subquery`: the query of `IN (SELECT ...)`, which the binder rejects.",
            default: "None",
        }],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ColumnDefinition",
        fields: &[rename("type", "logical_type")],
        finalize_ported_in: Some("the binder of generated columns, which requires their expression"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ColumnList",
        derives: &["Default"],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "QualifiedColumnName",
        fields: &[
            byte_string("catalog"),
            byte_string("schema"),
            byte_string("table"),
            byte_string("column"),
        ],
        derives: &["Default", "Eq", "Hash"],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "VacuumOptions",
        derives: &["Default", "Copy", "Eq", "Hash"],
        ..ClassConfig::DEFAULT
    },
    // constraint.json
    ClassConfig {
        class: "CheckConstraint",
        fields: &[required("expression")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "UniqueConstraint",
        fields: &[byte_strings("columns")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ForeignKeyConstraint",
        // The referenced table keeps its 1.5.6 `schema`/`table` members; `referenced_table`
        // only carries nested schema paths (bound in M3), written when it is longer than
        // `catalog.schema.name`.
        fields: &[FieldConfig {
            member: "referenced_table",
            serialize_condition: Some("self.referenced_table.path.len() > 3"),
            ..FieldConfig::DEFAULT
        }],
        ..ClassConfig::DEFAULT
    },
    // create_info.json
    ClassConfig {
        class: "CreateInfo",
        // The entry keeps its 1.5.6 `catalog` and `schema` members (and the subclass its
        // name), which binder and catalog use; `schema` is a schema key, so an entry of a
        // nested schema keeps its whole schema path there, and `qualified_name` is written
        // from them (`crates/ast/src/create_info.rs`).
        fields: &[
            FieldConfig {
                member: "catalog",
                field: true,
                serialize_with: Some("self.catalog"),
                field_type: Some("roastedduck_common::ByteString"),
                ..FieldConfig::DEFAULT
            },
            FieldConfig {
                member: "schema",
                field: true,
                serialize_with: Some("self.legacy_schema()"),
                field_type: Some("crate::SchemaKey"),
                ..FieldConfig::DEFAULT
            },
            byte_string("sql"),
            FieldConfig {
                member: "qualified_name",
                local: true,
                serialize_with: Some("crate::QualifiedName { path: self.qualified_path() }"),
                serialize_condition: Some("self.has_nested_name()"),
                ..FieldConfig::DEFAULT
            },
        ],
        // `SetQualification(catalog, schema)` and `finalize_deserialization`: a stored
        // `qualified_name` names the entry.
        finalize: Some(
            "let (catalog, schema) = crate::create_info::qualification(catalog, schema, qualified_name);",
        ),
        strip_suffix: Some("_ENTRY"),
        extra_variants: &[ExtraVariant {
            variant: "Secret",
            ty: "Box<crate::CreateSecretInfo>",
            discriminant: "SECRET_ENTRY",
            doc: "`CreateSecretInfo` (`CatalogType::SECRET_ENTRY`); never serialized.",
            serialize: "Err(Error::serialization(\"Cannot serialize a CREATE SECRET\"))",
        }],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CreateTypeInfo",
        // The entry name stays a member of the subclass (see `CreateInfo`).
        fields: &[FieldConfig {
            member: "name",
            field: true,
            serialize_with: Some("self.name"),
            ..FieldConfig::DEFAULT
        }],
        finalize: Some(""),
        extra_fields: &[ExtraField {
            name: "query",
            ty: "Option<Box<crate::SelectStatement>>",
            doc: "`query`: the query of `CREATE TYPE ... AS ENUM (SELECT ...)`.",
            default: "None",
        }],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CreateViewInfo",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CreateMacroInfo",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CreateTableInfo",
        // The entry name stays a member of the subclass (see `CreateInfo`).
        fields: &[
            FieldConfig {
                member: "table",
                field: true,
                serialize_with: Some("self.table"),
                ..FieldConfig::DEFAULT
            },
            typed_field(
                "options",
                "roastedduck_common::CaseInsensitiveMap<ParsedExpression,roastedduck_common::ByteString>",
            ),
        ],
        finalize: Some(""),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CreateIndexInfo",
        // The entry name stays a member of the subclass (see `CreateInfo`).
        fields: &[
            FieldConfig {
                member: "name",
                field: true,
                serialize_with: Some("self.name"),
                ..FieldConfig::DEFAULT
            },
            byte_string("index_type_name"),
            typed_field(
                "options",
                "roastedduck_common::CaseInsensitiveMap<roastedduck_types::Value,roastedduck_common::ByteString>",
            ),
        ],
        finalize: Some(""),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CreateSequenceInfo",
        // The entry name stays a member of the subclass (see `CreateInfo`).
        fields: &[FieldConfig {
            member: "name",
            field: true,
            serialize_with: Some("self.name"),
            field_type: Some("roastedduck_common::ByteString"),
            ..FieldConfig::DEFAULT
        }],
        finalize: Some(""),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalDependency",
        // Hand-written (`crates/ast/src/dependency.rs`): the v2.0.0 `flags`.
        custom: true,
        fields: &[byte_string("catalog")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "AddFieldInfo",
        fields: &[byte_strings("column_path")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "AlterForeignKeyInfo",
        fields: &[
            byte_string("fk_table"),
            byte_strings("pk_columns"),
            byte_strings("fk_columns"),
        ],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ChangeColumnTypeInfo",
        fields: &[
            FieldConfig {
                member: "column_name",
                local: true,
                serialize_with: Some("self.column_path.first().cloned().unwrap_or_default()"),
                ..FieldConfig::DEFAULT
            },
            serialize_with(
                "column_path",
                "crate::alter_info::serialized_column_path(&self.column_path)",
            ),
        ],
        finalize: Some(
            "let column_path = if column_path.is_empty() { vec![column_name] } else { column_path };",
        ),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ChangeOwnershipInfo",
        fields: &[
            // A schema key; the property is the innermost schema's name.
            FieldConfig {
                member: "owner_schema",
                serialize_with: Some("self.owner_schema.leaf()"),
                field_type: Some("crate::SchemaKey"),
                ..FieldConfig::DEFAULT
            },
            byte_string("owner_name"),
        ],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "DropNotNullInfo",
        fields: &[
            FieldConfig {
                member: "column_name",
                local: true,
                serialize_with: Some("self.column_path.first().cloned().unwrap_or_default()"),
                ..FieldConfig::DEFAULT
            },
            serialize_with(
                "column_path",
                "crate::alter_info::serialized_column_path(&self.column_path)",
            ),
        ],
        finalize: Some(
            "let column_path = if column_path.is_empty() { vec![column_name] } else { column_path };",
        ),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "RemoveColumnInfo",
        fields: &[byte_string("removed_column")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "RemoveFieldInfo",
        fields: &[byte_strings("column_path")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "RenameColumnInfo",
        fields: &[byte_string("old_name"), byte_string("new_name")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "RenameDatabaseInfo",
        fields: &[byte_string("new_name")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "RenameFieldInfo",
        fields: &[byte_string("new_name"), byte_strings("column_path")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "RenameTableInfo",
        fields: &[byte_string("new_table_name")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "RenameViewInfo",
        fields: &[byte_string("new_view_name")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "SetDefaultInfo",
        fields: &[
            FieldConfig {
                member: "column_name",
                local: true,
                serialize_with: Some("self.column_path.first().cloned().unwrap_or_default()"),
                ..FieldConfig::DEFAULT
            },
            serialize_with(
                "column_path",
                "crate::alter_info::serialized_column_path(&self.column_path)",
            ),
        ],
        finalize: Some(
            "let column_path = if column_path.is_empty() { vec![column_name] } else { column_path };",
        ),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "SetNotNullInfo",
        fields: &[
            FieldConfig {
                member: "column_name",
                local: true,
                serialize_with: Some("self.column_path.first().cloned().unwrap_or_default()"),
                ..FieldConfig::DEFAULT
            },
            serialize_with(
                "column_path",
                "crate::alter_info::serialized_column_path(&self.column_path)",
            ),
        ],
        finalize: Some(
            "let column_path = if column_path.is_empty() { vec![column_name] } else { column_path };",
        ),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "DetachInfo",
        fields: &[byte_string("name")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "UpdateExtensionsInfo",
        fields: &[byte_strings("extensions_to_update")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ExtraDropSecretInfo",
        fields: &[byte_string("secret_storage")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "SetTableOptionsInfo",
        fields: &[typed_field(
            "table_options",
            "roastedduck_common::CaseInsensitiveMap<ParsedExpression,roastedduck_common::ByteString>",
        )],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ResetTableOptionsInfo",
        fields: &[typed_field(
            "table_options",
            "roastedduck_common::CaseInsensitiveSet<roastedduck_common::ByteString>",
        )],
        ..ClassConfig::DEFAULT
    },
    // parse_info.json
    ClassConfig {
        class: "ParseInfo",
        strip_suffix: Some("_INFO"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "AttachInfo",
        fields: &[
            byte_string("name"),
            byte_string("path"),
            typed_field(
                "options",
                "roastedduck_common::OrderedMap<roastedduck_common::ByteString, Value>",
            ),
        ],
        extra_fields: &[
            ExtraField {
                name: "parsed_options",
                ty: "roastedduck_common::CaseInsensitiveMap<crate::ParsedExpression, roastedduck_common::ByteString>",
                doc: "`parsed_options`: the options as written, before the binder evaluates them.",
                default: "roastedduck_common::CaseInsensitiveMap::default()",
            },
            ExtraField {
                name: "parsed_path",
                ty: "Option<Box<crate::ParsedExpression>>",
                doc: "`parsed_path`: the path expression as written, before the binder evaluates it.",
                default: "None",
            },
        ],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "AlterInfo",
        // The entry keeps its 1.5.6 `catalog`, `schema` and `name` members, which binder and
        // catalog use; `schema` is a schema key, and `qualified_name` is written from them
        // (`crates/ast/src/alter_info.rs`).
        fields: &[
            FieldConfig {
                member: "catalog",
                field: true,
                serialize_with: Some("self.catalog"),
                field_type: Some("roastedduck_common::ByteString"),
                ..FieldConfig::DEFAULT
            },
            FieldConfig {
                member: "schema",
                field: true,
                serialize_with: Some("self.legacy_schema()"),
                field_type: Some("crate::SchemaKey"),
                ..FieldConfig::DEFAULT
            },
            FieldConfig {
                member: "name",
                field: true,
                serialize_with: Some("self.name"),
                field_type: Some("roastedduck_common::ByteString"),
                ..FieldConfig::DEFAULT
            },
            FieldConfig {
                member: "qualified_name",
                local: true,
                serialize_with: Some("crate::QualifiedName { path: self.qualified_path() }"),
                serialize_condition: Some("self.has_nested_name()"),
                ..FieldConfig::DEFAULT
            },
        ],
        // `SetQualifiedName(catalog, schema, name)` and `finalize_deserialization`: a stored
        // `qualified_name` names the entry.
        finalize: Some(
            "let (catalog, schema, name) = crate::alter_info::qualification(catalog, schema, name, qualified_name);",
        ),
        boxed: Some(true),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "SetColumnCommentInfo",
        fields: &[byte_string("column_name")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "PragmaInfo",
        fields: &[
            byte_string("name"),
            FieldConfig {
                member: "named_parameters",
                field_type: Some(
                    "roastedduck_common::CaseInsensitiveMap<ParsedExpression, roastedduck_common::ByteString>",
                ),
                ..FieldConfig::DEFAULT
            },
        ],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "PivotColumnEntry",
        fields: &[byte_string("alias")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CopyInfo",
        fields: &[
            byte_string("file_path"),
            byte_string("format"),
            typed_field(
                "options",
                "roastedduck_common::CaseInsensitiveMap<Vec<Value>, roastedduck_common::ByteString>",
            ),
            typed_field(
                "parsed_options",
                "roastedduck_common::CaseInsensitiveMap<Option<ParsedExpression>, roastedduck_common::ByteString>",
            ),
            serialize_with("catalog", "*self.qualified_name.catalog()"),
            serialize_with("schema", "*self.qualified_name.schema()"),
            serialize_with("table", "*self.qualified_name.name()"),
            qualified_name_condition("qualified_name"),
        ],
        finalize: Some("let qualified_name = qualified_name.or_parts(catalog, schema, table);"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "DropInfo",
        // The entry keeps its 1.5.6 `catalog`/`schema`/`name` members, which name every
        // entry of a flat catalog. A path deeper than `catalog.schema.name` (a `DROP SCHEMA`
        // of a nested schema) is kept whole in `qualified_name`, which is empty otherwise
        // and written only then (2.0.1's `serialize_condition`); nested-schema catalogs
        // come later (M3).
        fields: &[
            rename("type", "catalog_type"),
            name_field("catalog", "self.catalog"),
            // `qualified_name.Schema()`: the innermost schema's name.
            FieldConfig {
                member: "schema",
                field: true,
                serialize_with: Some("self.schema.leaf()"),
                field_type: Some("crate::SchemaKey"),
                ..FieldConfig::DEFAULT
            },
            name_field("name", "self.name"),
            FieldConfig {
                member: "qualified_name",
                serialize_with: Some(
                    "self.qualified_name.clone().or_key_parts(self.catalog.clone(), &self.schema, self.name.clone())",
                ),
                serialize_condition: Some("self.qualified_name.path.len() > 3"),
                ..FieldConfig::DEFAULT
            },
        ],
        finalize: Some(
            "let (catalog, schema, name) = qualified_name.clone().into_parts_or(catalog, schema, name); \
             let qualified_name = if qualified_name.path.len() > 3 { qualified_name } else { QualifiedName::default() };",
        ),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "TransactionInfo",
        fields: &[rename("type", "transaction_type")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "VacuumInfo",
        fields: &[rename("ref", "table_ref"), byte_strings("columns")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "AddConstraintInfo",
        fields: &[required("constraint")],
        ..ClassConfig::DEFAULT
    },
    // macro_function.json
    ClassConfig {
        class: "MacroFunction",
        custom: true,
        strip_suffix: Some("_MACRO"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ScalarMacroFunction",
        fields: &[required("expression")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "TableMacroFunction",
        fields: &[required("query_node")],
        ..ClassConfig::DEFAULT
    },
    // extra_drop_info.json
    ClassConfig {
        class: "ExtraDropInfo",
        strip_suffix: Some("_INFO"),
        ..ClassConfig::DEFAULT
    },
    // dependency.json
    ClassConfig {
        class: "CatalogEntryInfo",
        // Hand-written (`crates/ast/src/dependency.rs`): the v2.0.0 `schema_path`.
        custom: true,
        fields: &[
            rename("type", "catalog_type"),
            byte_string("schema"),
            byte_string("name"),
        ],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalDependencyList",
        derives: &["Default"],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ConstantExpression",
        // Hand-written (`crates/ast/src/literal.rs`): a `Literal` from v2.0.0, its value
        // before (`ConstantExpression::DeserializeConstant`).
        custom: true,
        deserialize_arm: Some("crate::literal::deserialize_constant(deserializer, &mut expression_type)?"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "OperatorExpression",
        // Hand-written (`crates/ast/src/expression.rs`): empty slice bounds are written as
        // the legacy `INTEGER[] []` constant before v2.0.0.
        custom: true,
        serialize_arm: Some("value.serialize_with_type(expression_type, serializer)"),
        deserialize_arm: Some(
            "ParsedExpressionKind::Operator(crate::OperatorExpression::deserialize_with_type(expression_type, deserializer)?)",
        ),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "UpdateQueryNode",
        fields: &[required("table"), required("set_info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "DeleteQueryNode",
        fields: &[required("table")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "InsertQueryNode",
        fields: &[
            serialize_with("table", "*self.qualified_name.name()"),
            serialize_with("schema", "*self.qualified_name.schema()"),
            serialize_with("catalog", "*self.qualified_name.catalog()"),
            qualified_name_condition("qualified_name"),
        ],
        finalize: Some("let qualified_name = qualified_name.or_parts(catalog, schema, table);"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "MergeQueryNode",
        fields: &[required("target"), required("source")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CopyQueryNode",
        fields: &[required("info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LimitModifier",
        // Hand-written (`crates/ast/src/result_modifier.rs`): a percentage limit is written
        // as the legacy `LIMIT_PERCENT_MODIFIER` before v2.0.0.
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LegacyLimitPercentModifier",
        // `DeserializeLegacyLimitPercentModifier`: a `LimitModifier` with a percentage.
        custom: true,
        no_variant: true,
        deserialize_arm: Some("return crate::result_modifier::read_legacy_limit_percent(deserializer)"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "MergeIntoAction",
        fields: &[typed_field(
            "exclude_columns",
            "std::collections::BTreeSet<roastedduck_common::ByteString>",
        )],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "SampleOptions",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "FunctionArgument",
        fields: &[FieldConfig {
            read_with: Some("crate::verify::read_required"),
            ..required("expression")
        }],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "Literal",
        fields: &[byte_string("text")],
        finalize: Some("crate::literal::verify_literal(kind, &text)?;"),
        derives: &["Eq", "Hash"],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CreateSchemaInfo",
        fields: &[typed_field(
            "options",
            "roastedduck_common::CaseInsensitiveMap<ParsedExpression,roastedduck_common::ByteString>",
        )],
        derives: &["Default"],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "CreateTriggerInfo",
        // The entry name stays a member of the subclass (see `CreateInfo`).
        fields: &[
            FieldConfig {
                member: "trigger_name",
                field: true,
                serialize_with: Some("self.trigger_name"),
                ..FieldConfig::DEFAULT
            },
            FieldConfig {
                member: "base_table",
                as_base: true,
                ..FieldConfig::DEFAULT
            },
        ],
        finalize: Some(""),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "DependencyDependentFlags",
        // Hand-written into `LogicalDependency` (`crates/ast/src/dependency.rs`) as its raw `flags`.
        custom: true,
        ..ClassConfig::DEFAULT
    },
    // table_filter.json and nodes.json (property structs of the storage's table filters)
    ClassConfig {
        class: "TableFilter",
        data_type: Some("TableFilter"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ConstantFilter",
        // roastedduck's filters compare with a `CompareOp`, written as its `ExpressionType`.
        fields: &[property_type(
            "comparison_type",
            "roastedduck_types::compare::CompareOp",
        )],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ExpressionFilter",
        // The expression is the planner's, behind `table_filter::ExpressionFilter`.
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "TableFilterSet",
        fields: &[property_type(
            "filters",
            "&'a std::collections::BTreeMap<usize, crate::TableFilter>",
        )],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "RowGroupOrderOptions",
        // The order is the sort's (`roastedduck_row::sort`), which has no serialization.
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "StorageIndex",
        data_type: Some("table::StorageIndex"),
        fields: &[
            rename("type", "ty"),
            property_type("field", "&'a roastedduck_common::ByteString"),
        ],
        ..ClassConfig::DEFAULT
    },
    // logical_operator.json (property structs of the planner's operators)
    ClassConfig {
        class: "LogicalOperator",
        data_type: Some("LogicalOperator"),
        fields: &[rename("type", "operator_type")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalSample",
        fields: &[required("sample_options")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalComparisonJoin",
        fields: &[property_type(
            "conditions",
            "&'a [crate::generated::nodes::JoinCondition<'a>]",
        )],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalAnyJoin",
        fields: &[required("condition")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalInsert",
        fields: &[required("table_info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalDelete",
        fields: &[required("table_info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalUpdate",
        fields: &[required("table_info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalMergeInto",
        fields: &[required("table_info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BoundMergeIntoAction",
        data_type: Some("operator::BoundMergeIntoAction"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalCreateTable",
        fields: &[required("info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalCreate",
        fields: &[required("info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalAlter",
        fields: &[required("info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalLoad",
        fields: &[required("info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalAttach",
        fields: &[required("info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalTransaction",
        fields: &[required("info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalDrop",
        fields: &[required("info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalDetach",
        fields: &[required("info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalConnect",
        fields: &[required("info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalDisconnect",
        fields: &[required("info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalCopyDatabase",
        fields: &[required("info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalCreateIndex",
        fields: &[required("info")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalSet",
        fields: &[property_type("name", "&'a roastedduck_common::ByteString")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalReset",
        fields: &[property_type("name", "&'a roastedduck_common::ByteString")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalExport",
        fields: &[required("copy_info"), required("exported_tables")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalSecureView",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalColumnDataGet",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalExternalResource",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalGet",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalCopyToFile",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalExtensionOperator",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalVacuum",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "FilenamePattern",
        fields: &[property_type("base", "&'a roastedduck_common::ByteString")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "FileNameSegment",
        data_type: Some("operator::FileNameSegment"),
        fields: &[
            rename("type", "segment_type"),
            property_type("data", "&'a roastedduck_common::ByteString"),
        ],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LambdaRefExpression",
        fields: &[byte_string("column_name")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalCTERef",
        fields: &[property_type(
            "bound_columns",
            "&'a [roastedduck_common::ByteString]",
        )],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalRecursiveCTE",
        fields: &[property_type("ctename", "&'a roastedduck_common::ByteString")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LogicalMaterializedCTE",
        fields: &[property_type("ctename", "&'a roastedduck_common::ByteString")],
        ..ClassConfig::DEFAULT
    },
    // expression.json (property structs of the planner's expressions)
    ClassConfig {
        class: "Expression",
        data_type: Some("Expression"),
        fields: &[
            rename("type", "expression_type"),
            property_type("alias", "&'a roastedduck_common::ByteString"),
        ],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LegacyBoundBetweenExpression",
        fields: &[required("input"), required("lower"), required("upper")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BoundCaseExpression",
        fields: &[required("else_expr")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LegacyBoundCastExpression",
        fields: &[required("child")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "LegacyBoundComparisonExpression",
        fields: &[required("left"), required("right")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BoundLambdaExpression",
        fields: &[required("lambda_expr")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BoundParameterExpression",
        fields: &[
            required("parameter_data"),
            FieldConfig {
                member: "identifier",
                property_type: Some("&'a roastedduck_common::ByteString"),
                ..FieldConfig::DEFAULT
            },
        ],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BoundUnnestExpression",
        fields: &[required("child")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BoundFunctionExpression",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BoundAggregateExpression",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BoundWindowExpression",
        custom: true,
        ..ClassConfig::DEFAULT
    },
    // nodes.json and result_modifier.json (property structs of the planner's nodes)
    ClassConfig {
        class: "BoundOrderByNode",
        data_type: Some("expression::BoundOrderByNode"),
        fields: &[rename("type", "order_type"), required("expression")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BoundLimitNode",
        data_type: Some("BoundLimitNode"),
        fields: &[rename("type", "limit_type")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BoundCaseCheck",
        data_type: Some("expression::BoundCaseCheck"),
        fields: &[required("when_expr"), required("then_expr")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BoundPivotInfo",
        fields: &[property_type(
            "pivot_values",
            "&'a [roastedduck_common::ByteString]",
        )],
        data_type: Some("operator::BoundPivotInfo"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ColumnBinding",
        data_type: Some("ColumnBinding"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BoundParameterData",
        data_type: Some("expression::BoundParameterData"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "ExtraOperatorInfo",
        fields: &[property_type(
            "file_filter_expressions",
            "Option<&'a [crate::Expression]>",
        )],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "JoinCondition",
        data_type: Some("operator::JoinCondition"),
        fields: &[required("left")],
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "BoundOrderModifier",
        data_type: Some("expression::BoundOrderModifier"),
        ..ClassConfig::DEFAULT
    },
    // wal.json: the WAL entries (`duckdb/storage/wal_entry.hpp`).
    ClassConfig {
        class: "WALCheckpoint",
        rust_name: Some("WalCheckpoint"),
        ..ClassConfig::DEFAULT
    },
    wal_create_entry("WALCreateTable", "WalCreateTable", &[]),
    wal_named_entry("WALDropTable", "WalDropTable"),
    ClassConfig {
        class: "WALCreateSchema",
        rust_name: Some("WalCreateSchema"),
        ..ClassConfig::DEFAULT
    },
    ClassConfig {
        class: "WALDropSchema",
        rust_name: Some("WalDropSchema"),
        ..ClassConfig::DEFAULT
    },
    wal_create_entry("WALCreateView", "WalCreateView", &[]),
    wal_named_entry("WALDropView", "WalDropView"),
    wal_create_entry("WALCreateSequence", "WalCreateSequence", &[]),
    wal_named_entry("WALDropSequence", "WalDropSequence"),
    wal_named_entry("WALSequenceValue", "WalSequenceValue"),
    wal_create_entry("WALCreateMacro", "WalCreateMacro", &[rename("macro", "info")]),
    wal_named_entry("WALDropMacro", "WalDropMacro"),
    wal_create_entry("WALCreateTableMacro", "WalCreateTableMacro", &[]),
    wal_named_entry("WALDropTableMacro", "WalDropTableMacro"),
    wal_create_entry("WALCreateType", "WalCreateType", &[rename("type", "info")]),
    wal_named_entry("WALDropType", "WalDropType"),
    wal_create_entry("WALCreateTrigger", "WalCreateTrigger", &[]),
    ClassConfig {
        class: "WALDropTrigger",
        rust_name: Some("WalDropTrigger"),
        fields: WAL_LEGACY_FIELDS,
        finalize: Some(WAL_LEGACY_QUALIFIED_NAME),
        ..ClassConfig::DEFAULT
    },
    wal_named_entry("WALDropIndex", "WalDropIndex"),
    ClassConfig {
        class: "WALUseTable",
        rust_name: Some("WalUseTable"),
        fields: &[
            wal_legacy("schema", "*self.qualified_name.schema()"),
            wal_legacy("table", "*self.qualified_name.name()"),
        ],
        finalize: Some(
            "let qualified_name = if qualified_name.path.is_empty() { \
             roastedduck_ast::QualifiedName { path: vec![schema, table] } } else { qualified_name };",
        ),
        ..ClassConfig::DEFAULT
    },
];

/// The overrides for `class` (defaults when none are configured).
pub fn class_config(class: &str) -> &'static ClassConfig {
    CLASSES
        .iter()
        .find(|config| config.class == class)
        .unwrap_or(&ClassConfig::DEFAULT)
}
