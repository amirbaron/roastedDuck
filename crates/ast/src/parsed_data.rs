//! Hand-written parse data whose in-memory form differs from the serialized one:
//! sample options, macros and views.

use roastedduck_common::{CaseInsensitiveMap, Error, OrderedMap, Result};
use roastedduck_serde::{DeserializeObject, Deserializer, SerializeObject, Serializer, required};
use roastedduck_types::{LogicalType, Value};

use crate::{
    MacroType, ParsedExpression, ParsedExpressionKind, SampleMethod, ScalarMacroFunction, SecretPersistType,
    SelectStatement, TableMacroFunction, ViewSecurityType,
};

/// `USING SAMPLE` / `TABLESAMPLE` options (DuckDB's `SampleOptions`).
#[derive(Clone, Debug, PartialEq)]
pub struct SampleOptions {
    /// A row count or a percentage.
    pub sample_size: Value,
    /// Whether `sample_size` is a percentage rather than a row count.
    pub is_percentage: bool,
    /// The sampling method (`reservoir`, `system`, `bernoulli`).
    pub method: SampleMethod,
    /// `REPEATABLE (seed)`; `None` for a random sample.
    pub seed: Option<u64>,
    /// Whether the seed was given by the user (`repeatable`, property 104, v2.0.0).
    pub repeatable: bool,
    /// The fraction of rows a pushed-down sample keeps, or -1 (`sample_rate`, 105).
    pub sample_rate: f64,
}

impl SampleOptions {
    /// DuckDB's upper bound for a reservoir specified in rows.
    pub const MAX_SAMPLE_ROWS: i64 = 1_000_000_000;

    /// Both a pushed-down scan and a streaming SYSTEM sample base their rate on
    /// the input estimate. The enclosing LIMIT caps overestimates of the rate.
    pub fn set_system_row_rate(&mut self, input_rows: u64) -> Result<u64> {
        let rows = self
            .sample_size
            .as_i128()
            .and_then(|n| u64::try_from(n).ok())
            .ok_or_else(|| Error::invalid_input("Invalid SYSTEM sample row count"))?;
        self.sample_rate = if input_rows == 0 {
            1.0
        } else {
            rows as f64 / input_rows as f64
        };
        Ok(rows)
    }

    pub fn system_scan_description(&self) -> String {
        let unit = if self.is_percentage { "%" } else { " rows" };
        format!(
            "System: {}{unit}",
            self.sample_size.to_varchar().unwrap_or_default()
        )
    }

    // Serialized SELECT trees bypass the SQL parser. Check the numeric domain
    // before an executor can derive any allocation sizes from the sample.
    fn validated_size(size: Value, is_percentage: bool) -> Result<Value> {
        if size.is_null() {
            return Err(Error::serialization("Sample size cannot be NULL"));
        }
        let invalid = || Error::serialization("Sample size must be a number");
        let number = || -> Result<f64> {
            if let Some(n) = size.as_f64() {
                return Ok(n);
            }
            if let Some(b) = size.as_bool() {
                return Ok(f64::from(u8::from(b)));
            }
            size.to_varchar()?.trim().parse::<f64>().map_err(|_| invalid())
        };
        if is_percentage {
            let percentage = number()?;
            if !(0.0..=100.0).contains(&percentage) {
                return Err(Error::serialization(format!(
                    "Sample percentage {percentage:.6} out of range, must be between 0 and 100"
                )));
            }
            return Ok(Value::double(percentage));
        }
        let rows = if size.logical_type().is_integral() {
            i64::try_from(size.as_i128().ok_or_else(invalid)?).map_err(|_| invalid())?
        } else {
            let rows = number()?.round();
            if !(i64::MIN as f64..-(i64::MIN as f64)).contains(&rows) {
                return Err(invalid());
            }
            rows as i64
        };
        if !(0..=Self::MAX_SAMPLE_ROWS).contains(&rows) {
            return Err(Error::serialization(format!(
                "Sample rows {rows} out of range, must be between 0 and {}",
                Self::MAX_SAMPLE_ROWS
            )));
        }
        Ok(Value::bigint(rows))
    }
}

impl SerializeObject for SampleOptions {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property(100, "sample_size", &self.sample_size)?;
        serializer.write_property_with_default(101, "is_percentage", &self.is_percentage)?;
        serializer.write_property(102, "method", &self.method)?;
        // A missing seed is written as -1.
        let seed = self.seed.map_or(-1, |seed| seed as i64);
        serializer.write_property_with_default(103, "seed", &seed)?;
        if serializer.should_serialize(roastedduck_serde::StorageVersion::V2_0_0) {
            serializer.write_property(104, "repeatable", &self.repeatable)?;
        }
        serializer.write_property_with_explicit_default(105, "sample_rate", &self.sample_rate, &-1.0)
    }
}

impl DeserializeObject for SampleOptions {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let sample_size: Value = deserializer.read_property(100, "sample_size")?;
        let is_percentage = deserializer.read_property_with_default(101, "is_percentage")?;
        let method = deserializer.read_property(102, "method")?;
        let seed: i64 = deserializer.read_property_with_default(103, "seed")?;
        let seed = u64::try_from(seed).ok();
        let repeatable =
            deserializer.read_property_with_explicit_default(104, "repeatable", seed.is_some())?;
        let sample_rate = deserializer.read_property_with_explicit_default(105, "sample_rate", -1.0)?;
        let sample_size = Self::validated_size(sample_size, is_percentage)?;
        Ok(Self {
            sample_size,
            is_percentage,
            method,
            seed,
            repeatable,
            sample_rate,
        })
    }
}

roastedduck_serde::impl_pointee_serde!(SampleOptions);

/// The serialization version that keeps parameters with defaults in the positional
/// parameter list and stores parameter types.
const MACRO_PARAMETER_VERSION: roastedduck_serde::StorageVersion = roastedduck_serde::StorageVersion::V1_4_0;

/// A macro definition (DuckDB's `MacroFunction`).
#[derive(Clone, Debug, PartialEq)]
pub struct MacroFunction {
    /// All parameters as column references, including those with defaults.
    pub parameters: Vec<ParsedExpression>,
    /// Default values of parameters, by name.
    pub default_parameters: CaseInsensitiveMap<ParsedExpression, roastedduck_common::ByteString>,
    /// Parameter types (`UNKNOWN` when untyped), one per parameter.
    pub types: Vec<LogicalType>,
    /// The body.
    pub kind: MacroFunctionKind,
}

/// The body of a macro.
#[derive(Clone, Debug, PartialEq)]
pub enum MacroFunctionKind {
    /// `CREATE MACRO m(a) AS a + 1`.
    Scalar(ScalarMacroFunction),
    /// `CREATE MACRO m(a) AS TABLE SELECT ...`.
    Table(TableMacroFunction),
}

impl MacroFunctionKind {
    /// The `MacroType` this body is serialized with.
    pub const fn macro_type(&self) -> MacroType {
        match self {
            Self::Scalar(_) => MacroType::ScalarMacro,
            Self::Table(_) => MacroType::TableMacro,
        }
    }
}

/// The name a macro parameter is known by (`ColumnRefExpression::GetName`).
fn parameter_name(parameter: &ParsedExpression) -> Option<&roastedduck_common::ByteString> {
    if !parameter.alias.is_empty() {
        return Some(&parameter.alias);
    }
    match &parameter.kind {
        ParsedExpressionKind::ColumnRef(column) => column.column_names.last(),
        _ => None,
    }
}

impl MacroFunction {
    /// `GetPositionalParametersForSerialization`: older versions list only the
    /// parameters without defaults.
    fn positional_parameters(&self, serializer: &dyn Serializer) -> Vec<&ParsedExpression> {
        let all = serializer.options().should_serialize(MACRO_PARAMETER_VERSION);
        self.parameters
            .iter()
            .filter(|parameter| {
                all || !parameter_name(parameter)
                    .is_some_and(|name| self.default_parameters.contains_key(name))
            })
            .collect()
    }

    /// `FinalizeDeserialization`: older versions did not list parameters with defaults,
    /// and did not store types.
    fn finalize_deserialization(&mut self) {
        for (name, _) in self.default_parameters.iter() {
            let listed = self.parameters.iter().any(|parameter| match &parameter.kind {
                ParsedExpressionKind::ColumnRef(column) => column
                    .column_names
                    .last()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name)),
                _ => false,
            });
            if !listed {
                self.parameters.push(ParsedExpression::column_ref([name]));
            }
        }
        if self.parameters.len() != self.types.len() {
            self.types.resize(self.parameters.len(), LogicalType::UNKNOWN);
        }
    }
}

impl SerializeObject for MacroFunction {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property(100, "type", &self.kind.macro_type())?;
        let positional = self.positional_parameters(serializer);
        serializer.write_property_with_default(101, "parameters", &positional)?;
        serializer.write_property_with_default(102, "default_parameters", &self.default_parameters)?;
        if serializer.should_serialize(MACRO_PARAMETER_VERSION) {
            serializer.write_property_with_explicit_default(103, "types", &self.types, &Vec::new())?;
        }
        match &self.kind {
            MacroFunctionKind::Scalar(scalar) => scalar.serialize_fields(serializer),
            MacroFunctionKind::Table(table) => table.serialize_fields(serializer),
        }
    }
}

impl DeserializeObject for MacroFunction {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let macro_type: MacroType = deserializer.read_property(100, "type")?;
        let parameters = deserializer.read_property_with_default(101, "parameters")?;
        let default_parameters = deserializer.read_property_with_default(102, "default_parameters")?;
        let types = deserializer.read_property_with_explicit_default(103, "types", Vec::new())?;
        let kind = match macro_type {
            MacroType::ScalarMacro => {
                MacroFunctionKind::Scalar(ScalarMacroFunction::deserialize_fields(deserializer)?)
            }
            MacroType::TableMacro => {
                MacroFunctionKind::Table(TableMacroFunction::deserialize_fields(deserializer)?)
            }
            MacroType::VoidMacro => {
                return Err(Error::serialization(
                    "Unsupported type for deserialization of MacroFunction!",
                ));
            }
        };
        let mut function = Self {
            parameters,
            default_parameters,
            types,
            kind,
        };
        function.finalize_deserialization();
        Ok(function)
    }
}

roastedduck_serde::impl_pointee_serde!(MacroFunction);

/// `CREATE MACRO` with one or more overloads (DuckDB's `CreateMacroInfo`).
#[derive(Clone, Debug, PartialEq)]
pub struct CreateMacroInfo {
    /// The macro name.
    pub name: roastedduck_common::ByteString,
    /// The overloads; never empty.
    pub macros: Vec<MacroFunction>,
}

impl SerializeObject for CreateMacroInfo {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property_with_default(200, "name", &self.name)?;
        let (first, rest) = self
            .macros
            .split_first()
            .ok_or_else(|| Error::serialization("CreateMacroInfo without a macro"))?;
        serializer.write_optional(201, "function", false, first)?;
        serializer.write_optional(202, "extra_functions", rest.is_empty(), rest)
    }
}

impl DeserializeObject for CreateMacroInfo {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let name = deserializer.read_property_with_default(200, "name")?;
        let function: Option<Box<MacroFunction>> =
            deserializer.read_property_with_default(201, "function")?;
        let extra_functions: Vec<MacroFunction> =
            deserializer.read_property_with_default(202, "extra_functions")?;
        let mut macros = vec![*required(function, "CreateMacroInfo", "function")?];
        macros.extend(extra_functions);
        Ok(Self { name, macros })
    }
}

/// The serialization version that stores view column comments by name.
const COMMENT_MAP_VERSION: roastedduck_serde::StorageVersion = roastedduck_serde::StorageVersion::V1_5_0;

/// `CREATE VIEW` (DuckDB's `CreateViewInfo`).
#[derive(Clone, Debug, PartialEq)]
pub struct CreateViewInfo {
    /// The view name.
    pub view_name: roastedduck_common::ByteString,
    /// Column names given in `CREATE VIEW v(a, b)`.
    pub aliases: Vec<roastedduck_common::ByteString>,
    /// Column types, once bound.
    pub types: Vec<LogicalType>,
    /// The view's query.
    pub query: Box<SelectStatement>,
    /// Column names, once bound.
    pub names: Vec<roastedduck_common::ByteString>,
    /// `COMMENT ON COLUMN` values, by column name.
    pub column_comments: OrderedMap<roastedduck_common::ByteString, Value>,
    /// `CREATE SECURE VIEW` (`security_type`, property 207, v2.0.0).
    pub security_type: ViewSecurityType,
    /// `WITH (DEFER_BINDING)`: the query is bound when the view is read, not when it is
    /// created (2.0.1's `CreateViewBindingMode::SKIP_BINDING`; not serialized).
    pub defer_binding: bool,
}

impl CreateViewInfo {
    /// Comments as a list parallel to `names` (`GetColumnCommentsList`), for old readers.
    fn column_comments_list(&self) -> Result<Vec<Value>> {
        if self.column_comments.is_empty() {
            return Ok(Vec::new());
        }
        if self.names.is_empty() {
            return Err(Error::internal(
                "Attempting to serialize column comments using the legacy format, but view is not bound",
            ));
        }
        let mut list = vec![Value::default(); self.names.len()];
        for (name, comment) in self.column_comments.iter() {
            let index = self.names.iter().position(|n| n == name).ok_or_else(|| {
                Error::internal(roastedduck_common::byte_format!(
                    "While serializing comments for view \"{}\" - did not find column \"{name}\" in list of names",
                    self.view_name
                ))
            })?;
            list[index] = comment.clone();
        }
        Ok(list)
    }
}

impl SerializeObject for CreateViewInfo {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property_with_default(200, "view_name", &self.view_name)?;
        serializer.write_property_with_default(201, "aliases", &self.aliases)?;
        serializer.write_property_with_default(202, "types", &self.types)?;
        serializer.write_optional(203, "query", false, &self.query)?;
        serializer.write_property_with_default(204, "names", &self.names)?;
        if serializer.should_serialize(COMMENT_MAP_VERSION) {
            serializer.write_property_with_default(206, "column_comments_map", &self.column_comments)?;
        } else {
            let list = self.column_comments_list()?;
            serializer.write_property_with_default(205, "column_comments", &list)?;
        }
        if serializer.should_serialize(roastedduck_serde::StorageVersion::V2_0_0) {
            serializer.write_property_with_explicit_default(
                207,
                "security_type",
                &self.security_type,
                &ViewSecurityType::RegularView,
            )?;
        }
        Ok(())
    }
}

impl DeserializeObject for CreateViewInfo {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let view_name = deserializer.read_property_with_default(200, "view_name")?;
        let aliases = deserializer.read_property_with_default(201, "aliases")?;
        let types = deserializer.read_property_with_default(202, "types")?;
        let query: Option<Box<SelectStatement>> = deserializer.read_property_with_default(203, "query")?;
        let names: Vec<roastedduck_common::ByteString> =
            deserializer.read_property_with_default(204, "names")?;
        let list: Vec<Value> = deserializer.read_property_with_default(205, "column_comments")?;
        let mut column_comments: OrderedMap<roastedduck_common::ByteString, Value> =
            deserializer.read_property_with_default(206, "column_comments_map")?;
        let security_type = deserializer.read_property_with_explicit_default(
            207,
            "security_type",
            ViewSecurityType::RegularView,
        )?;
        if !list.is_empty() {
            if !column_comments.is_empty() {
                return Err(Error::serialization(
                    "Either column_comments or column_comments_map should be provided, not both",
                ));
            }
            for (name, comment) in names.iter().zip(list) {
                if !comment.is_null() {
                    column_comments.insert(name.clone(), comment);
                }
            }
        }
        Ok(Self {
            view_name,
            aliases,
            types,
            query: required(query, "CreateViewInfo", "query")?,
            names,
            column_comments,
            security_type,
            defer_binding: false,
        })
    }
}

/// `CREATE [PERSISTENT | TEMPORARY] SECRET name [IN storage] (TYPE ..., ...)` (DuckDB's
/// `CreateSecretInfo`). The options are expressions the binder evaluates; DuckDB never
/// serializes this info.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateSecretInfo {
    /// `PERSISTENT`, `TEMPORARY`, or the default.
    pub persist_type: SecretPersistType,
    /// The secret storage (`IN storage`), lower-cased, or empty.
    pub storage_type: roastedduck_common::ByteString,
    /// The secret's name, lower-cased; empty names are derived from the type.
    pub name: roastedduck_common::ByteString,
    /// `SCOPE ...`
    pub scope: Option<Box<ParsedExpression>>,
    /// `TYPE ...`
    pub secret_type: Option<Box<ParsedExpression>>,
    /// `PROVIDER ...`
    pub provider: Option<Box<ParsedExpression>>,
    /// The other options, by lower-cased name.
    pub options: CaseInsensitiveMap<ParsedExpression, roastedduck_common::ByteString>,
}

impl crate::LoadInfo {
    /// DuckDB's `LoadInfo::ToString`; the version is metadata, omitted by C++ here.
    pub fn to_sql_bytes(&self) -> roastedduck_common::ByteString {
        use crate::keyword::{sql_identifier_bytes, sql_string_bytes};
        use crate::{LoadType, OnCreateConflict};
        use roastedduck_common::ByteString;
        let mut output = ByteString::new();
        match self.load_type {
            LoadType::CreateRepository => {
                output.push_bytes("CREATE ");
                if self.on_conflict == OnCreateConflict::ReplaceOnConflict {
                    output.push_bytes("OR REPLACE ");
                }
                output.push_bytes("EXTENSION REPOSITORY ");
                if self.on_conflict == OnCreateConflict::IgnoreOnConflict {
                    output.push_bytes("IF NOT EXISTS ");
                }
                output.push_bytes(sql_identifier_bytes(&self.repository));
                if !self.repository_url.is_empty() {
                    output.push_bytes(" WITH PREFIX ");
                    output.push_bytes(sql_string_bytes(self.repository_url.as_bytes()));
                    if !self.public_keys.is_empty() {
                        output.push_bytes(if self.public_keys.len() > 1 {
                            " USING PUBLIC KEYS "
                        } else {
                            " USING PUBLIC KEY "
                        });
                        for (i, key) in self.public_keys.iter().enumerate() {
                            if i > 0 {
                                output.push_bytes(", ");
                            }
                            output.push_bytes(sql_string_bytes(key.as_bytes()));
                        }
                    }
                }
                output.push(b';');
                return output;
            }
            LoadType::DropRepository => {
                output.push_bytes("DROP EXTENSION REPOSITORY ");
                if self.missing_ok {
                    output.push_bytes("IF EXISTS ");
                }
                output.push_bytes(sql_identifier_bytes(&self.repository));
                output.push(b';');
                return output;
            }
            LoadType::Load | LoadType::LoadAs => output.push_bytes("LOAD"),
            LoadType::Install => output.push_bytes("INSTALL"),
            LoadType::ForceInstall => output.push_bytes("FORCE INSTALL"),
        }
        if self.load_after_install && matches!(self.load_type, LoadType::Install | LoadType::ForceInstall) {
            output.push_bytes(" AND LOAD");
        }
        output.push(b' ');
        output.push_bytes(sql_string_bytes(&self.filename));
        if !self.repository.is_empty() {
            output.push_bytes(" FROM ");
            output.push_bytes(if self.repo_is_alias {
                sql_identifier_bytes(&self.repository)
            } else {
                sql_string_bytes(&self.repository)
            });
        }
        if !self.alias.is_empty() {
            output.push_bytes(" AS ");
            output.push_bytes(sql_identifier_bytes(&self.alias));
        }
        output.push(b';');
        output
    }
}

/// The external resource of `ATTACH ... (EXTERNAL RESOURCE ...)` and `CONNECT` (DuckDB's
/// `ExternalResourceOptions`): a reference to a registered resource, or the provider and
/// parameters of a new temporary one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExternalResourceOptions {
    /// `provider` (property 101).
    pub provider: String,
    /// `params` (property 102): the evaluated parameters.
    pub params: OrderedMap<String, Value>,
    /// `reference_name` (property 103): the resource referenced by name.
    pub reference_name: String,
    /// The parameters as written, before the binder evaluates them (not serialized).
    pub parsed_params: CaseInsensitiveMap<ParsedExpression, roastedduck_common::ByteString>,
}

impl SerializeObject for ExternalResourceOptions {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property_with_default(101, "provider", &self.provider)?;
        serializer.write_property_with_default(102, "params", &self.params)?;
        serializer.write_property_with_default(103, "reference_name", &self.reference_name)
    }
}

impl DeserializeObject for ExternalResourceOptions {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        Ok(Self {
            provider: deserializer.read_property_with_default(101, "provider")?,
            params: deserializer.read_property_with_default(102, "params")?,
            reference_name: deserializer.read_property_with_default(103, "reference_name")?,
            parsed_params: CaseInsensitiveMap::default(),
        })
    }
}

roastedduck_serde::impl_pointee_serde!(ExternalResourceOptions);

#[cfg(test)]
mod sample_options_tests {
    use super::*;

    #[test]
    fn validates_samples_before_allocating() {
        for invalid in [f64::NEG_INFINITY, -1.0, 100.1, 1e20, f64::INFINITY, f64::NAN] {
            assert!(SampleOptions::validated_size(Value::double(invalid), true).is_err());
        }
        for valid in [0.0, 0.5, 100.0] {
            assert!(SampleOptions::validated_size(Value::double(valid), true).is_ok());
        }
        for count in [-1, SampleOptions::MAX_SAMPLE_ROWS + 1] {
            assert!(SampleOptions::validated_size(Value::bigint(count), false).is_err());
        }
        for count in [0, SampleOptions::MAX_SAMPLE_ROWS] {
            assert!(SampleOptions::validated_size(Value::bigint(count), false).is_ok());
        }
        assert!(SampleOptions::validated_size(Value::null(LogicalType::BIGINT), false).is_err());
        assert!(SampleOptions::validated_size(Value::varchar("oops"), true).is_err());
    }
}
