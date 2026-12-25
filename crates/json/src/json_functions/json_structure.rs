//! `json_structure` and the schema inference of `read_json` (DuckDB's `json_structure.cpp`):
//! a tree of the types seen at each key/array position, merged over many documents and
//! turned into a logical type.

use std::collections::{HashMap, HashSet};

use roastedduck_common::{Error, Result};
use roastedduck_function::{FunctionState, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Vector};

use super::input_types;
use crate::json_common::{val_to_string, val_type_to_logical_type_id};
use crate::json_executors::{StrBuilder, unary_execute};
use crate::json_type;
use crate::json_reader_options::JsonReaderOptions;
use crate::yyjson::{Doc, MutVal, ValId, ValType, tag};

/// The types observed at one position (`JSONStructureNode`).
#[derive(Clone, Debug, Default)]
pub(crate) struct StructureNode {
    /// The object key of this position (none for array elements and the root).
    pub(crate) key: Option<String>,
    /// Whether the candidate types of a VARCHAR description were initialized.
    pub(crate) initialized: bool,
    pub(crate) descriptions: Vec<StructureDescription>,
    /// How many values were seen here, and how many were `null`.
    pub(crate) count: u64,
    pub(crate) null_count: u64,
}

/// One type observed at a position (`JSONStructureDescription`).
#[derive(Clone, Debug)]
pub(crate) struct StructureDescription {
    pub(crate) ty: LogicalTypeId,
    /// Key -> index into `children` (objects).
    pub(crate) key_map: HashMap<String, usize>,
    /// Only the lookup key is folded. Keep the first spelling for column names.
    case_insensitive: bool,
    /// The element node (arrays) or the key nodes (objects).
    pub(crate) children: Vec<StructureNode>,
    /// Types a VARCHAR may be converted to, tried from the back.
    pub(crate) candidate_types: Vec<LogicalTypeId>,
    /// Whether an unsigned integer above `i64::MAX` was seen.
    pub(crate) has_large_ubigint: bool,
    /// Whether the timestamp strings seen carry a UTC offset (TIMESTAMPTZ inference).
    pub(crate) timestamp_offset_state: TimestampOffsetState,
}

/// Whether the timestamp strings of a position carry a UTC offset (`TimestampOffsetState`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TimestampOffsetState {
    #[default]
    Unknown,
    WithOffset,
    WithoutOffset,
    /// Both were seen: neither TIMESTAMPTZ nor TIMESTAMP is safe, so VARCHAR.
    Mixed,
}

/// `MergeTimestampOffsetState`: one commutative transition for refinement and merges, so
/// thread scheduling cannot change the detected type. `Unknown` is the identity, `Mixed`
/// is sticky.
fn merge_timestamp_offset_state(a: TimestampOffsetState, b: TimestampOffsetState) -> TimestampOffsetState {
    if a == TimestampOffsetState::Unknown {
        return b;
    }
    if b == TimestampOffsetState::Unknown {
        return a;
    }
    if a != b {
        return TimestampOffsetState::Mixed;
    }
    a
}

/// `TimestampStringHasUtcOffset`: `Date::TryConvertDate` also reports an offset for the
/// specials; only `Z` or `±HH[:MM]` after the time is a real one.
fn timestamp_string_has_utc_offset(text: &[u8]) -> bool {
    let Some(separator) = text.iter().position(|&c| c == b'T' || c == b' ') else {
        return false;
    };
    let time_start = separator + 1;
    if time_start >= text.len() {
        return false;
    }
    for (i, &c) in text.iter().enumerate().skip(time_start) {
        if c == b'Z' {
            return true;
        }
        if c == b'+' || c == b'-' {
            return roastedduck_types::timestamp::parse_utc_offset(text, i).is_some();
        }
    }
    false
}

/// `UpdateTimestampOffsetState`: folds the offsets of this vector's timestamp strings into
/// the sticky state of `description`.
fn update_timestamp_offset_state(description: &mut StructureDescription, strings: &Vector, count: usize) {
    let input = crate::json_executors::StrInput::new(strings);
    for row in 0..count {
        let Some(text) = input.get(row) else {
            continue;
        };
        let Ok(parsed) = roastedduck_types::Timestamp::parse_parts(text, true) else {
            continue;
        };
        if !parsed.timestamp.is_finite() {
            continue;
        }
        if parsed.has_offset && !timestamp_string_has_utc_offset(text) {
            continue;
        }
        let state = if parsed.has_offset {
            TimestampOffsetState::WithOffset
        } else {
            TimestampOffsetState::WithoutOffset
        };
        description.timestamp_offset_state = merge_timestamp_offset_state(description.timestamp_offset_state, state);
        if description.timestamp_offset_state == TimestampOffsetState::Mixed {
            return;
        }
    }
}

impl StructureDescription {
    fn new(ty: LogicalTypeId) -> Self {
        Self {
            ty,
            key_map: HashMap::new(),
            case_insensitive: false,
            children: Vec::new(),
            candidate_types: Vec::new(),
            has_large_ubigint: false,
            timestamp_offset_state: TimestampOffsetState::Unknown,
        }
    }

    /// The element node of an array description.
    pub(crate) fn get_or_create_element(&mut self) -> &mut StructureNode {
        if self.children.is_empty() {
            self.children.push(StructureNode::default());
        }
        let last = self.children.len() - 1;
        &mut self.children[last]
    }

    fn lookup_key<'a>(&self, key: &'a str) -> std::borrow::Cow<'a, str> {
        if self.case_insensitive && key.bytes().any(|c| c.is_ascii_uppercase()) {
            std::borrow::Cow::Owned(key.to_ascii_lowercase())
        } else {
            std::borrow::Cow::Borrowed(key)
        }
    }

    /// The node of `key` in an object description.
    pub(crate) fn get_or_create_child(&mut self, key: &str) -> &mut StructureNode {
        let lookup = self.lookup_key(key);
        let index = if let Some(&index) = self.key_map.get(lookup.as_ref()) {
            index
        } else {
            self.children.push(StructureNode {
                key: Some(key.to_owned()),
                initialized: false,
                descriptions: Vec::new(),
                count: 0,
                null_count: 0,
            });
            let index = self.children.len() - 1;
            self.key_map.insert(lookup.into_owned(), index);
            index
        };
        &mut self.children[index]
    }
}

/// `IsNumeric`.
fn is_numeric(ty: LogicalTypeId) -> bool {
    matches!(
        ty,
        LogicalTypeId::Double | LogicalTypeId::UBigInt | LogicalTypeId::BigInt | LogicalTypeId::HugeInt
    )
}

/// `MaxNumericType`.
fn max_numeric_type(a: LogicalTypeId, b: LogicalTypeId) -> LogicalTypeId {
    use LogicalTypeId as L;
    if a == L::Double || b == L::Double {
        return L::Double;
    }
    if a == L::HugeInt || b == L::HugeInt {
        return L::HugeInt;
    }
    if (a == L::BigInt && b == L::UBigInt) || (a == L::UBigInt && b == L::BigInt) {
        return L::HugeInt;
    }
    L::BigInt
}

impl StructureNode {
    /// `GetOrCreateDescription`.
    pub(crate) fn get_or_create_description(&mut self, ty: LogicalTypeId) -> &mut StructureDescription {
        if self.descriptions.is_empty() {
            self.descriptions.push(StructureDescription::new(ty));
            return &mut self.descriptions[0];
        }
        if self.descriptions.len() == 1 && self.descriptions[0].ty == LogicalTypeId::SqlNull {
            self.descriptions[0].ty = ty;
            return &mut self.descriptions[0];
        }
        if ty == LogicalTypeId::SqlNull {
            let last = self.descriptions.len() - 1;
            return &mut self.descriptions[last];
        }
        let numeric = is_numeric(ty);
        let mut found = None;
        for (index, description) in self.descriptions.iter_mut().enumerate() {
            if description.ty == ty {
                found = Some(index);
                break;
            }
            if numeric && is_numeric(description.ty) {
                description.ty = max_numeric_type(ty, description.ty);
                found = Some(index);
                break;
            }
        }
        let index = found.unwrap_or_else(|| {
            self.descriptions.push(StructureDescription::new(ty));
            self.descriptions.len() - 1
        });
        &mut self.descriptions[index]
    }

    /// `ContainsVarchar`.
    pub(crate) fn contains_varchar(&self) -> bool {
        let [description] = self.descriptions.as_slice() else {
            return false;
        };
        description.ty == LogicalTypeId::Varchar
            || description.children.iter().any(StructureNode::contains_varchar)
    }

    /// `InitializeCandidateTypes`.
    ///
    /// TIMESTAMPTZ is a candidate only when the user gave no `timestamp_format`; it is tried
    /// before TIMESTAMP (the candidates are tried from the back).
    pub(crate) fn initialize_candidate_types(
        &mut self,
        max_depth: u64,
        convert_strings_to_integers: bool,
        user_specified_timestamp_format: bool,
        depth: u64,
    ) {
        use LogicalTypeId as L;
        if depth >= max_depth {
            return;
        }
        let initialized = self.initialized;
        let [description] = self.descriptions.as_mut_slice() else {
            return;
        };
        if description.ty == L::Varchar && !initialized {
            description.candidate_types = match (convert_strings_to_integers, user_specified_timestamp_format) {
                (true, true) => vec![L::Uuid, L::BigInt, L::Timestamp, L::Date, L::Time],
                (true, false) => vec![L::Uuid, L::BigInt, L::Timestamp, L::TimestampTz, L::Date, L::Time],
                (false, true) => vec![L::Uuid, L::Timestamp, L::Date, L::Time],
                (false, false) => vec![L::Uuid, L::Timestamp, L::TimestampTz, L::Date, L::Time],
            };
            self.initialized = true;
        } else {
            for child in &mut description.children {
                child.initialize_candidate_types(
                    max_depth,
                    convert_strings_to_integers,
                    user_specified_timestamp_format,
                    depth + 1,
                );
            }
        }
    }
}

impl StructureNode {
    /// `RefineCandidateTypes`: drops the candidate types of VARCHAR positions that the
    /// sampled strings `vals` do not convert to.
    pub(crate) fn refine_candidate_types(
        &mut self,
        doc: &Doc<'_>,
        vals: &[Option<ValId>],
        refiner: &CandidateRefiner<'_>,
    ) -> Result<()> {
        if self.descriptions.len() != 1 || !self.contains_varchar() {
            return Ok(());
        }
        let description = &mut self.descriptions[0];
        match description.ty {
            LogicalTypeId::List => {
                let mut children = Vec::new();
                for &val in vals {
                    if let Some(val) = val.filter(|&val| !doc.is_null(val)) {
                        children.extend(doc.arr_iter(val).map(Some));
                    }
                }
                if let Some(child) = description.children.first_mut() {
                    child.refine_candidate_types(doc, &children, refiner)?;
                }
            }
            LogicalTypeId::Struct => {
                let child_count = description.children.len();
                let mut child_vals: Vec<Vec<Option<ValId>>> = vec![vec![None; vals.len()]; child_count];
                for (i, &val) in vals.iter().enumerate() {
                    let Some(val) = val.filter(|&val| !doc.is_null(val)) else {
                        continue;
                    };
                    for (key, child) in doc.obj_iter(val) {
                        let key = String::from_utf8_lossy(doc.str(key));
                        if let Some(&index) = description.key_map.get(description.lookup_key(&key).as_ref()) {
                            child_vals[index][i] = Some(child);
                        }
                    }
                }
                for (child, vals) in description.children.iter_mut().zip(&child_vals) {
                    child.refine_candidate_types(doc, vals, refiner)?;
                }
            }
            LogicalTypeId::Varchar => {
                if description.candidate_types.is_empty() {
                    return Ok(());
                }
                let strings = CandidateRefiner::string_vector(doc, vals)?;
                // Monotonic across vectors: once mixed, refuse to guess.
                if !refiner.user_specified_timestamp_format {
                    update_timestamp_offset_state(description, &strings, vals.len());
                    if description.timestamp_offset_state == TimestampOffsetState::Mixed {
                        description.candidate_types.clear();
                        return Ok(());
                    }
                }
                let offset_state = description.timestamp_offset_state;
                refiner.eliminate_candidate_types(
                    &mut description.candidate_types,
                    &strings,
                    vals.len(),
                    offset_state,
                )?;
            }
            _ => {}
        }
        Ok(())
    }
}

/// What candidate refinement needs: the casts and the date/timestamp formats
/// (`RefineCandidateTypes`' arguments).
#[derive(Debug)]
pub(crate) struct CandidateRefiner<'a> {
    pub(crate) casts: &'a roastedduck_function::cast::CastFunctionSet,
    pub(crate) date_formats: &'a super::json_transform::DateFormatMap,
    /// Whether the user gave a `timestamp_format` (TIMESTAMPTZ is then never inferred).
    pub(crate) user_specified_timestamp_format: bool,
}

impl CandidateRefiner<'_> {
    /// `JSONTransform::GetStringVector` with default options: the string values.
    fn string_vector(doc: &Doc<'_>, vals: &[Option<ValId>]) -> Result<Vector> {
        let mut builder = StrBuilder::default();
        for &val in vals {
            match val.filter(|&val| doc.is_str(val)) {
                Some(val) => builder.push(doc.str(val)),
                None => crate::json_executors::ColumnBuilder::push_null(&mut builder),
            }
        }
        crate::json_executors::ColumnBuilder::finish(builder, &LogicalType::VARCHAR)
    }

    /// `EliminateCandidateTypes`: pops candidates (from the back) until one converts
    /// every string.
    fn eliminate_candidate_types(
        &self,
        candidates: &mut Vec<LogicalTypeId>,
        strings: &Vector,
        count: usize,
        offset_state: TimestampOffsetState,
    ) -> Result<()> {
        use roastedduck_function::cast::{CastParameters, cast_vector};
        while let Some(&ty) = candidates.last() {
            if ty == LogicalTypeId::TimestampTz
                && (self.user_specified_timestamp_format || offset_state != TimestampOffsetState::WithOffset)
            {
                // TIMESTAMPTZ only when every non-null value seen carries an offset or Z.
                candidates.pop();
                continue;
            }
            if ty != LogicalTypeId::TimestampTz
                && let Some(formats) = self.date_formats.formats(ty)
            {
                if eliminate_candidate_formats(formats, ty, strings, count) {
                    return Ok(());
                }
                candidates.pop();
                continue;
            }
            let mut params = CastParameters::try_cast();
            params.strict = true;
            let target = candidate_logical_type(ty);
            let result = cast_vector(self.casts, strings, &target, count, &mut params)?;
            let failed = params.error_message().is_some()
                || (0..count).any(|row| !strings.is_null(row) && result.is_null(row));
            if failed {
                candidates.pop();
            } else {
                return Ok(());
            }
        }
        Ok(())
    }
}

/// `EliminateCandidateFormats`: whether some format (tried from the back) parses every
/// string.
fn eliminate_candidate_formats(
    formats: &[roastedduck_functions::strtime::StrpTimeFormat],
    ty: LogicalTypeId,
    strings: &Vector,
    count: usize,
) -> bool {
    let input = crate::json_executors::StrInput::new(strings);
    formats.iter().rev().any(|format| {
        (0..count).all(|row| match input.get(row) {
            None => true,
            Some(text) => {
                if ty == LogicalTypeId::Date {
                    format.try_parse_date(text).is_some()
                } else {
                    format.try_parse_timestamp(text).is_some()
                }
            }
        })
    })
}

/// How many levels below a dropped [`StructureNode`] its drop takes apart by recursing;
/// deeper levels wait on a list, so dropping a structure never recurses deeper than this.
const DROP_RECURSION: usize = 64;

impl Drop for StructureNode {
    /// A node's drop recurses into the nodes below it, as deep as the document nested. A node
    /// whose children have no children drops as it is; otherwise its levels are taken apart
    /// here, bottom up, recursing at most [`DROP_RECURSION`] levels: the rest goes on a list
    /// that is taken apart the same way.
    fn drop(&mut self) {
        if !self.nests() {
            return;
        }
        let mut deeper = Vec::new();
        self.take_apart(0, &mut deeper);
        while let Some(mut node) = deeper.pop() {
            node.take_apart(0, &mut deeper);
        }
    }
}

impl StructureNode {
    /// Whether a node below this one has nodes below it.
    fn nests(&self) -> bool {
        self.descriptions.iter().any(|description| {
            description
                .children
                .iter()
                .any(|child| child.descriptions.iter().any(|below| !below.children.is_empty()))
        })
    }

    /// Drops the nodes below this one, `depth` levels below the node being dropped, bottom
    /// up: each is emptied before it is dropped, so its own drop has nothing to do. The nodes
    /// at [`DROP_RECURSION`] levels go to `deeper` instead.
    fn take_apart(&mut self, depth: usize, deeper: &mut Vec<StructureNode>) {
        for description in &mut self.descriptions {
            for child in &mut description.children {
                if !child.nests() {
                    continue;
                }
                if depth + 1 < DROP_RECURSION {
                    child.take_apart(depth + 1, deeper);
                } else {
                    deeper.push(std::mem::take(child));
                }
            }
            description.children.clear();
        }
    }
}

/// `JSONCommon::MAX_RECURSION_DEPTH`: schema inference reads values nested less deep.
const MAX_RECURSION_DEPTH: usize = 128;

/// Adds the structure of value `val` to `node`, for `json_structure`. It recurses once per
/// level of the document, which only its values tell: the levels grow the stack where it
/// runs low, checked every few levels ([`roastedduck_common::stack::grow_every`]), as do
/// the other walks of a structure here.
pub(crate) fn extract_structure(
    doc: &Doc<'_>,
    val: ValId,
    node: &mut StructureNode,
    ignore_errors: bool,
) -> Result<()> {
    extract_structure_at(doc, val, node, ignore_errors, 0, None)
}

/// `JSONStructure::ExtractStructure` as schema inference runs it (`read_json`): a value
/// nested [`MAX_RECURSION_DEPTH`] levels deep is an error.
pub(crate) fn infer_structure(
    doc: &Doc<'_>,
    val: ValId,
    node: &mut StructureNode,
    reader: &JsonReaderOptions,
) -> Result<()> {
    extract_structure_at(doc, val, node, true, 0, Some(reader))
}

/// One level of [`extract_structure`]: `val` is `depth` levels deep, which is an error from
/// [`MAX_RECURSION_DEPTH`] during file inference.
fn extract_structure_at(
    doc: &Doc<'_>,
    val: ValId,
    node: &mut StructureNode,
    ignore_errors: bool,
    depth: usize,
    reader: Option<&JsonReaderOptions>,
) -> Result<()> {
    roastedduck_common::stack::grow_every(depth, || {
        extract_structure_level(doc, val, node, ignore_errors, depth, reader)
    })
}

fn extract_structure_level(
    doc: &Doc<'_>,
    val: ValId,
    node: &mut StructureNode,
    ignore_errors: bool,
    depth: usize,
    reader: Option<&JsonReaderOptions>,
) -> Result<()> {
    if reader.is_some() && depth >= MAX_RECURSION_DEPTH {
        return Err(Error::invalid_input(format!(
            "JSON exceeds maximum recursion depth of {MAX_RECURSION_DEPTH}"
        )));
    }
    let child_depth = depth + 1;
    node.count += 1;
    let value_tag = doc.tag(val);
    if value_tag == tag::NULL {
        node.null_count += 1;
    }
    match doc.get_type(val) {
        ValType::Arr => {
            let description = node.get_or_create_description(LogicalTypeId::List);
            let child = description.get_or_create_element();
            for element in doc.arr_iter(val) {
                extract_structure_at(doc, element, child, ignore_errors, child_depth, reader)?;
            }
        }
        ValType::Obj
            if reader.is_some_and(|r| r.geojson == Some(true)) && super::geojson::is_geometry(doc, val) =>
        {
            node.get_or_create_description(LogicalTypeId::Geometry);
        }
        ValType::Obj => {
            let description = node.get_or_create_description(LogicalTypeId::Struct);
            description.case_insensitive = reader.is_some_and(|r| r.case_insensitive_keys);
            let mut keys: HashSet<&[u8]> = HashSet::new();
            let mut ci_keys: HashMap<String, String> = HashMap::new();
            for (key, value) in doc.obj_iter(val) {
                let key_bytes = doc.str(key);
                let key_text = String::from_utf8_lossy(key_bytes).into_owned();
                if !keys.insert(key_bytes) && !ignore_errors {
                    return Err(Error::invalid_input(format!(
                        "Duplicate key \"{key_text}\" in object {}",
                        val_to_string(doc, val, None)
                    )));
                }
                let lower = key_text.to_ascii_lowercase();
                if let Some(existing) = ci_keys.get(&lower) {
                    if !ignore_errors {
                        return Err(Error::invalid_input(format!(
                            "Duplicate key (different case) \"{key_text}\" and \"{existing}\" in object {}",
                            val_to_string(doc, val, None)
                        )));
                    }
                } else {
                    ci_keys.insert(lower, key_text.clone());
                }
                let child = description.get_or_create_child(&key_text);
                extract_structure_at(doc, value, child, ignore_errors, child_depth, reader)?;
            }
        }
        _ => {
            let ty = val_type_to_logical_type_id(doc, val);
            let description = node.get_or_create_description(ty);
            if ty == LogicalTypeId::UBigInt && doc.get_uint(val) > i64::MAX as u64 {
                description.has_large_ubigint = true;
            }
        }
    }
    Ok(())
}

/// The name of a type id as `EnumUtil::ToChars<LogicalTypeId>` writes it.
pub(crate) fn type_id_name(ty: LogicalTypeId) -> &'static str {
    use LogicalTypeId as L;
    match ty {
        L::SqlNull => "NULL",
        L::Boolean => "BOOLEAN",
        L::BigInt => "BIGINT",
        L::UBigInt => "UBIGINT",
        L::HugeInt => "HUGEINT",
        L::Double => "DOUBLE",
        L::Varchar => "VARCHAR",
        L::Uuid => "UUID",
        L::Timestamp => "TIMESTAMP",
        L::Date => "DATE",
        L::Time => "TIME",
        L::List => "LIST",
        L::Struct => "STRUCT",
        _ => "INVALID",
    }
}

/// `ConvertStructure`: the structure as a JSON value of type names.
fn convert_structure(node: &StructureNode, depth: usize) -> MutVal {
    roastedduck_common::stack::grow_every(depth, || convert_structure_level(node, depth))
}

fn convert_structure_level(node: &StructureNode, depth: usize) -> MutVal {
    let [description] = node.descriptions.as_slice() else {
        if node.descriptions.is_empty() {
            return MutVal::Str(b"NULL".to_vec());
        }
        return MutVal::Str(b"JSON".to_vec());
    };
    match description.ty {
        LogicalTypeId::List => MutVal::Arr(
            description
                .children
                .iter()
                .take(1)
                .map(|child| convert_structure(child, depth + 1))
                .collect(),
        ),
        LogicalTypeId::Struct => {
            if description.children.is_empty() {
                return MutVal::Str(b"JSON".to_vec());
            }
            MutVal::Obj(
                description
                    .children
                    .iter()
                    .map(|child| {
                        (
                            child.key.clone().unwrap_or_default().into_bytes(),
                            convert_structure(child, depth + 1),
                        )
                    })
                    .collect(),
            )
        }
        ty => MutVal::Str(type_id_name(ty).as_bytes().to_vec()),
    }
}

fn structure_of(doc: &Doc<'_>, val: ValId, out: &mut StrBuilder) -> Result<()> {
    let mut node = StructureNode::default();
    extract_structure(doc, val, &mut node, true)?;
    let structure = convert_structure(&node, 0);
    out.push_with(|buf| structure.write(buf));
    Ok(())
}

fn structure(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    unary_execute(args, state, result, &mut structure_of)
}

/// `JSONFunctions::GetStructureFunction`.
pub(crate) fn structure_function() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("json_structure");
    for input in input_types() {
        // Only a VARCHAR input can be malformed JSON (`SetFallible` before the JSON overload).
        let fallible = !crate::json_functions::is_json_type(&input);
        let mut function = ScalarFunction::new("json_structure", vec![input], json_type(), structure);
        if fallible {
            function.set_fallible();
        }
        set.add(function);
    }
    set
}

/// `MergeNodeVal`.
fn merge_node_val(merged: &mut StructureNode, child: &StructureDescription, node_initialized: bool) {
    let merged_desc = merged.get_or_create_description(child.ty);
    if child.has_large_ubigint {
        merged_desc.has_large_ubigint = true;
    }
    let merged_ty = merged_desc.ty;
    if merged_ty != LogicalTypeId::Varchar || !node_initialized || merged.descriptions.len() != 1 {
        return;
    }
    let was_initialized = merged.initialized;
    let merged_desc = &mut merged.descriptions[0];
    // The offset state is sticky across parallel auto-detect tasks.
    merged_desc.timestamp_offset_state =
        merge_timestamp_offset_state(merged_desc.timestamp_offset_state, child.timestamp_offset_state);
    if merged_desc.timestamp_offset_state == TimestampOffsetState::Mixed {
        merged_desc.candidate_types.clear();
        merged.initialized = true;
        return;
    }
    if !was_initialized {
        merged_desc.candidate_types.clone_from(&child.candidate_types);
    } else if merged_desc.candidate_types.is_empty() != child.candidate_types.is_empty()
        || (!merged_desc.candidate_types.is_empty()
            && merged_desc.candidate_types.last() != child.candidate_types.last())
    {
        merged_desc.candidate_types.clear();
    }
    merged.initialized = true;
}

/// `JSONStructure::MergeNodes`.
pub(crate) fn merge_nodes(merged: &mut StructureNode, node: &StructureNode) {
    merge_nodes_at(merged, node, 0);
}

/// [`merge_nodes`] of nodes `depth` levels below the merged ones.
fn merge_nodes_at(merged: &mut StructureNode, node: &StructureNode, depth: usize) {
    roastedduck_common::stack::grow_every(depth, || merge_nodes_level(merged, node, depth));
}

fn merge_nodes_level(merged: &mut StructureNode, node: &StructureNode, depth: usize) {
    merged.count += node.count;
    merged.null_count += node.null_count;
    for child_desc in &node.descriptions {
        match child_desc.ty {
            LogicalTypeId::List => {
                let merged_desc = merged.get_or_create_description(LogicalTypeId::List);
                let merged_child = merged_desc.get_or_create_element();
                for list_child in &child_desc.children {
                    merge_nodes_at(merged_child, list_child, depth + 1);
                }
            }
            LogicalTypeId::Struct => {
                let merged_desc = merged.get_or_create_description(LogicalTypeId::Struct);
                merged_desc.case_insensitive = child_desc.case_insensitive;
                for struct_child in &child_desc.children {
                    let key = struct_child.key.clone().unwrap_or_default();
                    let merged_child = merged_desc.get_or_create_child(&key);
                    merge_nodes_at(merged_child, struct_child, depth + 1);
                }
            }
            _ => merge_node_val(merged, child_desc, node.initialized),
        }
    }
}

/// The options of type inference (`StructureToType`'s parameters).
#[derive(Clone, Copy, Debug)]
pub(crate) struct InferenceOptions {
    pub(crate) max_depth: u64,
    pub(crate) field_appearance_threshold: f64,
    pub(crate) map_inference_threshold: u64,
}

/// `CalculateMapAndStructSimilarity`.
fn map_and_struct_similarity(
    map_type: &LogicalType,
    struct_type: &LogicalType,
    swapped: bool,
    max_depth: u64,
    depth: u64,
) -> f64 {
    let Some((_, map_value)) = map_type.map_key_value() else {
        return -1.0;
    };
    let children = struct_type.struct_children().unwrap_or_default();
    let mut total = 0.0;
    for (_, child) in children {
        let similarity = if swapped {
            type_similarity(child, map_value, max_depth, depth + 1)
        } else {
            type_similarity(map_value, child, max_depth, depth + 1)
        };
        if similarity < 0.0 {
            return similarity;
        }
        total += similarity;
    }
    total / children.len() as f64
}

/// `CalculateTypeSimilarity`.
fn type_similarity(merged: &LogicalType, ty: &LogicalType, max_depth: u64, depth: u64) -> f64 {
    if depth >= max_depth || merged.id() == LogicalTypeId::SqlNull || ty.id() == LogicalTypeId::SqlNull {
        return 1.0;
    }
    if crate::json_functions::is_json_type(merged) {
        return -1.0;
    }
    if crate::json_functions::is_json_type(ty) || merged == ty {
        return 1.0;
    }
    match merged.id() {
        LogicalTypeId::Struct => {
            if ty.id() == LogicalTypeId::Map {
                return map_and_struct_similarity(ty, merged, true, max_depth, depth);
            }
            if ty.id() != LogicalTypeId::Struct {
                return -1.0;
            }
            let merged_children = merged.struct_children().unwrap_or_default();
            let lookup: HashMap<&[u8], &LogicalType> = merged_children
                .iter()
                .map(|(name, child)| (name.as_bytes(), child))
                .collect();
            let mut total = 0.0;
            for (name, child) in ty.struct_children().unwrap_or_default() {
                let Some(merged_child) = lookup.get(name.as_bytes()) else {
                    return -1.0;
                };
                let similarity = type_similarity(merged_child, child, max_depth, depth + 1);
                if similarity < 0.0 {
                    return similarity;
                }
                total += similarity;
            }
            total / merged_children.len() as f64
        }
        LogicalTypeId::Map => {
            if ty.id() == LogicalTypeId::Map {
                return match (merged.map_key_value(), ty.map_key_value()) {
                    (Some((_, merged_value)), Some((_, value))) => {
                        type_similarity(merged_value, value, max_depth, depth + 1)
                    }
                    _ => -1.0,
                };
            }
            if ty.id() != LogicalTypeId::Struct {
                return -1.0;
            }
            map_and_struct_similarity(merged, ty, false, max_depth, depth)
        }
        LogicalTypeId::List => {
            if ty.id() != LogicalTypeId::List {
                return -1.0;
            }
            match (merged.child_type(), ty.child_type()) {
                (Some(merged_child), Some(child)) => {
                    type_similarity(merged_child, child, max_depth, depth + 1)
                }
                _ => -1.0,
            }
        }
        _ => 1.0,
    }
}

/// `IsStructureInconsistent`.
fn is_structure_inconsistent(
    desc: &StructureDescription,
    sample_count: u64,
    null_count: u64,
    threshold: f64,
) -> bool {
    let denominator = sample_count.saturating_sub(null_count) as f64;
    let total: f64 = desc
        .children
        .iter()
        .map(|child| child.count as f64 / denominator)
        .sum();
    total / (desc.children.len() as f64) < threshold
}

/// `GetMergedType`: the type of all children of an object merged into one.
fn merged_type(
    node: &StructureNode,
    options: InferenceOptions,
    depth: u64,
    null_type: &LogicalType,
) -> LogicalType {
    let mut merged = StructureNode::default();
    if let Some(desc) = node.descriptions.first() {
        for child in &desc.children {
            merge_nodes(&mut merged, child);
        }
    }
    structure_to_type(&merged, options, depth + 1, null_type)
}

/// `StructureToTypeObject`.
fn structure_to_type_object(
    node: &StructureNode,
    options: InferenceOptions,
    depth: u64,
    null_type: &LogicalType,
) -> LogicalType {
    let desc = &node.descriptions[0];
    let map_inference = options.map_inference_threshold != u64::MAX;
    if desc.children.is_empty() {
        if map_inference {
            // An empty struct: MAP(VARCHAR, JSON) as a generic container (JSON is safe for
            // every output format and is not affected by `ExchangeNullType`).
            return LogicalType::map(LogicalType::VARCHAR, json_type());
        }
        return json_type();
    }
    // An empty key can't be a STRUCT member name: such objects can only be a MAP or JSON.
    let has_empty_key = desc
        .children
        .iter()
        .any(|child| child.key.as_deref().is_some_and(str::is_empty));
    if has_empty_key && !map_inference {
        return json_type();
    }
    if has_empty_key
        || (map_inference
            && is_structure_inconsistent(
                desc,
                node.count,
                node.null_count,
                options.field_appearance_threshold,
            ))
    {
        return LogicalType::map(
            LogicalType::VARCHAR,
            merged_type(node, options, depth + 1, null_type),
        );
    }
    let child_types: Vec<(String, LogicalType)> = desc
        .children
        .iter()
        .map(|child| {
            (
                child.key.clone().unwrap_or_default(),
                structure_to_type(child, options, depth + 1, null_type),
            )
        })
        .collect();
    if desc.children.len() as u64 >= options.map_inference_threshold {
        let mut map_value_type = merged_type(node, options, depth + 1, &LogicalType::SQLNULL);
        let mut total = 0.0;
        for (_, child_type) in &child_types {
            let similarity = type_similarity(&map_value_type, child_type, options.max_depth, depth + 1);
            if similarity < 0.0 {
                total = similarity;
                break;
            }
            total += similarity;
        }
        if total / child_types.len() as f64 >= 0.8 {
            if null_type.id() != LogicalTypeId::SqlNull {
                map_value_type = merged_type(node, options, depth + 1, null_type);
            }
            return LogicalType::map(LogicalType::VARCHAR, map_value_type);
        }
    }
    LogicalType::struct_type(
        child_types
            .into_iter()
            .map(|(name, ty)| (name.into(), ty))
            .collect(),
    )
}

/// The logical type of a candidate type id.
pub(crate) fn candidate_logical_type(ty: LogicalTypeId) -> LogicalType {
    match ty {
        LogicalTypeId::Uuid => LogicalType::UUID,
        LogicalTypeId::BigInt => LogicalType::BIGINT,
        LogicalTypeId::Timestamp => LogicalType::TIMESTAMP,
        LogicalTypeId::TimestampTz => LogicalType::TIMESTAMP_TZ,
        LogicalTypeId::Date => LogicalType::DATE,
        LogicalTypeId::Time => LogicalType::TIME,
        _ => LogicalType::VARCHAR,
    }
}

/// `JSONStructure::StructureToType`.
pub(crate) fn structure_to_type(
    node: &StructureNode,
    options: InferenceOptions,
    depth: u64,
    null_type: &LogicalType,
) -> LogicalType {
    roastedduck_common::stack::grow_every(depth as usize, || {
        structure_to_type_level(node, options, depth, null_type)
    })
}

fn structure_to_type_level(
    node: &StructureNode,
    options: InferenceOptions,
    depth: u64,
    null_type: &LogicalType,
) -> LogicalType {
    if depth >= options.max_depth {
        return json_type();
    }
    let [desc] = node.descriptions.as_slice() else {
        // No data observed, or inconsistent types: the generic JSON type.
        return json_type();
    };
    match desc.ty {
        LogicalTypeId::List => {
            let child = desc.children.first().map_or_else(
                || null_type.clone(),
                |child| structure_to_type(child, options, depth + 1, null_type),
            );
            LogicalType::list(child)
        }
        LogicalTypeId::Geometry => LogicalType::GEOMETRY,
        LogicalTypeId::Struct => structure_to_type_object(node, options, depth, null_type),
        LogicalTypeId::Varchar => desc
            .candidate_types
            .last()
            .map_or(LogicalType::VARCHAR, |&ty| candidate_logical_type(ty)),
        LogicalTypeId::UBigInt => {
            if desc.has_large_ubigint {
                LogicalType::HUGEINT
            } else {
                LogicalType::BIGINT
            }
        }
        LogicalTypeId::SqlNull => LogicalType::SQLNULL,
        LogicalTypeId::Boolean => LogicalType::BOOLEAN,
        LogicalTypeId::BigInt => LogicalType::BIGINT,
        LogicalTypeId::HugeInt => LogicalType::HUGEINT,
        LogicalTypeId::Double => LogicalType::DOUBLE,
        _ => json_type(),
    }
}
