//! Parsed statements (DuckDB's `SQLStatement` hierarchy).
//!
//! DuckDB has no serialization spec for statements other than SELECT — the parse infos
//! they wrap (`CreateInfo`, `AlterInfo`, `CopyInfo`, ...) are what the catalog and WAL
//! store — so these types are written by hand after `src/include/duckdb/parser/statement/`.

use std::collections::BTreeMap;

use roastedduck_common::CaseInsensitiveMap;

use crate::{
    AlterInfo, AttachInfo, CommonTableExpressionMap, CopyInfo, CreateInfo, DetachInfo, DropInfo,
    ExplainFormat, ExplainType, ExternalResourceOperation, InsertColumnOrder, LoadInfo, MergeActionCondition,
    MergeIntoAction, OnConflictInfo, ParsedExpression, PragmaInfo, SelectStatement, SetScope, StatementType,
    TableRef, TransactionInfo, UpdateExtensionsInfo, UpdateSetInfo, VacuumInfo,
};

/// One statement of a query string, with its position in it.
#[derive(Clone, Debug, PartialEq)]
pub struct SqlStatement {
    /// Byte offset of the statement in the query string.
    pub location: u64,
    /// Length of the statement in the query string.
    pub length: u64,
    /// The statement's text.
    pub query: roastedduck_common::ByteString,
    /// The prepared-statement parameters by name (positional ones are named `1`, `2`,
    /// ...), with their indexes, in DuckDB's iteration order (`named_param_map`). For a
    /// SELECT this equals [`SelectStatement::named_param_map`].
    pub named_param_map: CaseInsensitiveMap<u64, roastedduck_common::ByteString>,
    /// What the statement does.
    pub kind: SqlStatementKind,
    /// How deeply the statement nests, as the parser measured it.
    pub depth: StatementDepth,
}

impl SqlStatement {
    /// A statement without position information.
    pub fn new(kind: SqlStatementKind) -> Self {
        Self {
            location: 0,
            length: 0,
            query: roastedduck_common::ByteString::new(),
            named_param_map: CaseInsensitiveMap::default(),
            kind,
            depth: StatementDepth::default(),
        }
    }

    /// The `StatementType` of this statement.
    pub const fn statement_type(&self) -> StatementType {
        self.kind.statement_type()
    }
}

/// How deeply a statement nests, as the parser measured it while transforming it: binding,
/// planning, optimizing, executing, serializing and dropping it all recurse along its tree,
/// so the stack they take grows with both measures. A statement that was not parsed from
/// text (built by a client API, read from JSON) has none. Equality ignores it: it describes
/// how the statement was written, not what it is.
#[derive(Clone, Copy, Debug, Default)]
pub struct StatementDepth {
    /// The depth of the statement's parse tree: brackets, subqueries, `CASE`, function
    /// calls, ... each add several levels.
    pub parse_tree: usize,
    /// The deepest expression nesting (`max_expression_depth` units, a link of an operator
    /// chain counting as one), which a flat parse tree can hide (`1 + 1 + ... + 1`).
    pub expressions: u64,
    /// The most operands of one set operation (`SELECT 1 UNION ALL SELECT 2 ...`): a flat
    /// parse tree and query node, but a plan of nested binary operations.
    pub set_operation_operands: usize,
    /// The most tables of one join chain (`FROM a JOIN b ON ... JOIN c ...`, or `FROM a, b,
    /// c`): a flat parse tree, but a table reference that nests one level per table, which
    /// copying, serializing and dropping the statement recurse along.
    pub join_tables: usize,
}

impl PartialEq for StatementDepth {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// The stack statement processing takes for each parse-tree level, each expression level,
/// each set operation operand and each joined table, at most, and for the rest of it
/// (measured on release builds, with a margin of about three: a parse-tree level takes
/// below 600 bytes, an expression level below 6 KiB, an operand below 400 bytes; debug
/// builds take about four times as much).
const STACK_PER_PARSE_TREE_LEVEL: usize = 2 * 1024;
const STACK_PER_EXPRESSION_LEVEL: usize = 16 * 1024;
const STACK_PER_SET_OPERATION_OPERAND: usize = 1024;
/// A joined table takes a few parse-tree levels' worth of copying and dropping.
const STACK_PER_JOINED_TABLE: usize = 4 * 1024;
const STACK_BASE: usize = 256 * 1024;
const DEBUG_STACK_FACTOR: usize = if cfg!(debug_assertions) { 4 } else { 1 };

impl StatementDepth {
    /// The stack binding, planning, optimizing, executing, serializing and dropping the
    /// statement takes at most.
    pub fn stack_size(&self) -> usize {
        let parse_tree = self.parse_tree.saturating_mul(STACK_PER_PARSE_TREE_LEVEL);
        let expressions = usize::try_from(self.expressions)
            .unwrap_or(usize::MAX)
            .saturating_mul(STACK_PER_EXPRESSION_LEVEL);
        let set_operations = self
            .set_operation_operands
            .saturating_mul(STACK_PER_SET_OPERATION_OPERAND);
        let joins = self.join_tables.saturating_mul(STACK_PER_JOINED_TABLE);
        STACK_BASE
            .saturating_add(parse_tree.max(expressions).max(set_operations).max(joins))
            .saturating_mul(DEBUG_STACK_FACTOR)
    }

    /// The deeper of two measures, for work that handles several statements.
    #[must_use]
    pub fn max(self, other: Self) -> Self {
        Self {
            parse_tree: self.parse_tree.max(other.parse_tree),
            expressions: self.expressions.max(other.expressions),
            set_operation_operands: self.set_operation_operands.max(other.set_operation_operands),
            join_tables: self.join_tables.max(other.join_tables),
        }
    }
}

/// The statements the SQL parser produces. (DuckDB's `RelationStatement`,
/// `ExtensionStatement` and `LogicalPlanStatement` only come from its client APIs and
/// extensions, and have no SQL syntax.)
#[derive(Clone, Debug, PartialEq)]
pub enum SqlStatementKind {
    /// `SELECT`, `VALUES`, `FROM`, set operations, `WITH`, ...
    Select(SelectStatement),
    /// `INSERT INTO ...`
    Insert(Box<InsertStatement>),
    /// `UPDATE ... SET ...`
    Update(Box<UpdateStatement>),
    /// `DELETE FROM ...`
    Delete(Box<DeleteStatement>),
    /// `MERGE INTO ...`
    MergeInto(Box<MergeIntoStatement>),
    /// `CREATE ...`
    Create(Box<CreateInfo>),
    /// `ALTER ...`, `COMMENT ON ...`
    Alter(Box<AlterInfo>),
    /// `DROP ...`
    Drop(Box<DropInfo>),
    /// `PREPARE name AS statement`
    Prepare(PrepareStatement),
    /// `EXECUTE name(values)`
    Execute(ExecuteStatement),
    /// `BEGIN`, `COMMIT`, `ROLLBACK`
    Transaction(TransactionInfo),
    /// `COPY ... FROM/TO ...`
    Copy(Box<CopyInfo>),
    /// `COPY FROM DATABASE ... TO ...`
    CopyDatabase(CopyDatabaseStatement),
    /// `EXPORT DATABASE ...`
    Export(ExportStatement),
    /// `EXPLAIN [ANALYZE] statement`
    Explain(ExplainStatement),
    /// `PRAGMA ...`
    Pragma(Box<PragmaInfo>),
    /// `VACUUM`, `ANALYZE`
    Vacuum(Box<VacuumInfo>),
    /// `CALL function(...)`
    Call(CallStatement),
    /// `SET name = value`, `RESET name`
    Set(SetStatement),
    /// `LOAD`, `INSTALL`, `FORCE INSTALL`
    Load(LoadInfo),
    /// `ATTACH ...`
    Attach(Box<AttachInfo>),
    /// A named catalog, a connection string, LOCAL or an external resource.
    Connect(Box<ConnectStatement>),
    Disconnect,
    /// A statement for the connected database, which alone understands it
    /// (`PassthroughStatement`): there is only its text.
    Passthrough,
    /// `DETACH ...`
    Detach(DetachInfo),
    /// `UPDATE EXTENSIONS ...`
    UpdateExtensions(UpdateExtensionsInfo),
    /// `CREATE/REGISTER/DESTROY EXTERNAL RESOURCE ...`
    ExternalResource(Box<ExternalResourceStatement>),
    /// Several statements the parser expands one statement into.
    Multi(Vec<SqlStatement>),
}

impl SqlStatementKind {
    /// DuckDB's `SQLStatement::type`.
    pub const fn statement_type(&self) -> StatementType {
        match self {
            Self::Select(_) => StatementType::SelectStatement,
            Self::Insert(_) => StatementType::InsertStatement,
            Self::Update(_) => StatementType::UpdateStatement,
            Self::Delete(_) => StatementType::DeleteStatement,
            Self::MergeInto(_) => StatementType::MergeIntoStatement,
            Self::Create(_) => StatementType::CreateStatement,
            Self::Alter(_) => StatementType::AlterStatement,
            Self::Drop(_) => StatementType::DropStatement,
            Self::Prepare(_) => StatementType::PrepareStatement,
            Self::Execute(_) => StatementType::ExecuteStatement,
            Self::Transaction(_) => StatementType::TransactionStatement,
            Self::Copy(_) => StatementType::CopyStatement,
            Self::CopyDatabase(_) => StatementType::CopyDatabaseStatement,
            Self::Export(_) => StatementType::ExportStatement,
            Self::Explain(_) => StatementType::ExplainStatement,
            Self::Pragma(_) => StatementType::PragmaStatement,
            Self::Vacuum(_) => StatementType::VacuumStatement,
            Self::Call(_) => StatementType::CallStatement,
            Self::Set(_) => StatementType::SetStatement,
            Self::Load(_) => StatementType::LoadStatement,
            Self::Attach(_) => StatementType::AttachStatement,
            Self::Connect(_) => StatementType::ConnectStatement,
            Self::Disconnect => StatementType::DisconnectStatement,
            Self::Passthrough => StatementType::PassthroughStatement,
            Self::Detach(_) => StatementType::DetachStatement,
            Self::UpdateExtensions(_) => StatementType::UpdateExtensionsStatement,
            Self::ExternalResource(_) => StatementType::ExternalResourceStatement,
            Self::Multi(_) => StatementType::MultiStatement,
        }
    }
}

/// `CREATE/REGISTER/DESTROY EXTERNAL RESOURCE` (DuckDB 2.0.1's `ExternalResourceStatement`): CREATE
/// provisions a resource and registers it under a local name, REGISTER registers an already
/// provisioned one from its handle, DESTROY tears one down and deregisters it.
#[derive(Clone, Debug, PartialEq)]
pub struct ExternalResourceStatement {
    pub operation: ExternalResourceOperation,
    /// The resource type: a string literal, fixed at parse time (CREATE and REGISTER).
    pub type_name: String,
    /// The local name: the `AS <name>` alias of CREATE/REGISTER, or DESTROY's target.
    pub name: roastedduck_common::ByteString,
    /// CREATE's parameters `(k v, ...)`, evaluated by the binder; DuckDB's
    /// `case_insensitive_map_t` in its iteration order.
    pub options: CaseInsensitiveMap<ParsedExpression, roastedduck_common::ByteString>,
    /// REGISTER's `FROM <value>` handle.
    pub handle: Option<Box<ParsedExpression>>,
}

/// `INSERT` (DuckDB's `InsertStatement`).
#[derive(Clone, Debug, PartialEq)]
pub struct InsertStatement {
    /// The rows to insert (a `VALUES` list or a query); `None` for `DEFAULT VALUES`.
    pub select_statement: Option<Box<SelectStatement>>,
    /// The target columns, if listed.
    pub columns: Vec<roastedduck_common::ByteString>,
    pub catalog: roastedduck_common::ByteString,
    pub schema: crate::SchemaKey,
    pub table: roastedduck_common::ByteString,
    /// The target table as a table reference (for aliases).
    pub table_ref: Option<Box<TableRef>>,
    /// `RETURNING ...`
    pub returning_list: Vec<ParsedExpression>,
    /// `ON CONFLICT ...` / `INSERT OR REPLACE` / `INSERT OR IGNORE`.
    pub on_conflict_info: Option<Box<OnConflictInfo>>,
    pub cte_map: CommonTableExpressionMap,
    /// `DEFAULT VALUES`.
    pub default_values: bool,
    /// `BY POSITION` or `BY NAME`.
    pub column_order: InsertColumnOrder,
}

/// `UPDATE` (DuckDB's `UpdateStatement`).
#[derive(Clone, Debug, PartialEq)]
pub struct UpdateStatement {
    pub table: Box<TableRef>,
    /// `FROM ...`
    pub from_table: Option<Box<TableRef>>,
    pub set_info: Box<UpdateSetInfo>,
    /// `RETURNING ...`
    pub returning_list: Vec<ParsedExpression>,
    pub cte_map: CommonTableExpressionMap,
    /// Bind names like `ALTER TABLE` does, preferring the table's catalog.
    pub prioritize_table_when_binding: bool,
}

/// `DELETE` (DuckDB's `DeleteStatement`).
#[derive(Clone, Debug, PartialEq)]
pub struct DeleteStatement {
    pub table: Box<TableRef>,
    /// `WHERE ...`
    pub condition: Option<Box<ParsedExpression>>,
    /// `USING ...`
    pub using_clauses: Vec<TableRef>,
    /// `RETURNING ...`
    pub returning_list: Vec<ParsedExpression>,
    pub cte_map: CommonTableExpressionMap,
}

/// `MERGE INTO` (DuckDB's `MergeIntoStatement`).
#[derive(Clone, Debug, PartialEq)]
pub struct MergeIntoStatement {
    pub target: Box<TableRef>,
    pub source: Box<TableRef>,
    /// `ON ...`
    pub join_condition: Option<Box<ParsedExpression>>,
    /// `USING (...)`
    pub using_columns: Vec<roastedduck_common::ByteString>,
    /// The `WHEN ... THEN ...` actions, by condition, in order.
    pub actions: BTreeMap<MergeActionCondition, Vec<MergeIntoAction>>,
    /// `RETURNING ...`
    pub returning_list: Vec<ParsedExpression>,
    pub cte_map: CommonTableExpressionMap,
}

/// `PREPARE name AS statement` (DuckDB's `PrepareStatement`).
#[derive(Clone, Debug, PartialEq)]
pub struct PrepareStatement {
    pub name: roastedduck_common::ByteString,
    pub statement: Box<SqlStatement>,
}

/// `EXECUTE name(values)` (DuckDB's `ExecuteStatement`).
#[derive(Clone, Debug, PartialEq)]
pub struct ExecuteStatement {
    pub name: roastedduck_common::ByteString,
    /// The parameter values, by parameter name (positional ones are named `1`, `2`, ...).
    pub named_values: CaseInsensitiveMap<ParsedExpression, roastedduck_common::ByteString>,
}

/// What `COPY FROM DATABASE` copies (DuckDB's `CopyDatabaseType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CopyDatabaseType {
    /// `(SCHEMA)`: the catalog entries only.
    CopySchema,
    /// `(DATA)`: the table contents only.
    CopyData,
}

/// `COPY FROM DATABASE source TO target` (DuckDB's `CopyDatabaseStatement`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CopyDatabaseStatement {
    pub from_database: roastedduck_common::ByteString,
    pub to_database: roastedduck_common::ByteString,
    pub copy_type: CopyDatabaseType,
}

/// `EXPORT DATABASE [name TO] 'path' (options)` (DuckDB's `ExportStatement`).
#[derive(Clone, Debug, PartialEq)]
pub struct ExportStatement {
    pub info: Box<CopyInfo>,
    /// The database to export, or empty for the default one.
    pub database: roastedduck_common::ByteString,
}

/// `EXPLAIN [ANALYZE] statement` (DuckDB's `ExplainStatement`).
#[derive(Clone, Debug, PartialEq)]
pub struct ExplainStatement {
    pub statement: Box<SqlStatement>,
    pub explain_type: ExplainType,
    pub explain_format: ExplainFormat,
    /// `EXPLAIN (SQL)` of a plan the exporter cannot render returns no row instead of
    /// failing (DuckDB 2.0.1's `allow_unsupported_sql`, set by the `explain_sql`
    /// statement verification only).
    pub allow_unsupported_sql: bool,
}

/// `CALL function(...)` (DuckDB's `CallStatement`).
#[derive(Clone, Debug, PartialEq)]
pub struct CallStatement {
    pub function: Box<ParsedExpression>,
}

/// `SET` / `RESET` of a setting or variable (DuckDB's `SetVariableStatement` and
/// `ResetVariableStatement`).
#[derive(Clone, Debug, PartialEq)]
pub struct SetStatement {
    pub name: roastedduck_common::ByteString,
    pub scope: SetScope,
    /// The new value for `SET`; `None` for `RESET`.
    pub value: Option<Box<ParsedExpression>>,
    /// Written as the deprecated `PRAGMA name = value`.
    pub from_pragma: bool,
}

/// The bound target and literal options plus any options that still need
/// to be evaluated in the calling connection.
#[derive(Clone, Debug, PartialEq)]
pub struct ConnectStatement {
    pub info: crate::ConnectInfo,
    pub parsed_options: CaseInsensitiveMap<ParsedExpression, roastedduck_common::ByteString>,
}
