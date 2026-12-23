//! The data of one column within one row group (DuckDB's `ColumnData` and its
//! `StandardColumnData`, `ValidityColumnData`, `ListColumnData`, `StructColumnData`,
//! `ArrayColumnData` and `VariantColumnData` subclasses).
//!
//! Nested types are split like DuckDB's storage: every non-validity column has a validity
//! child; LIST columns store cumulative `u64` end offsets plus a child column; STRUCT
//! columns store one child per field; ARRAY columns store a child with `size` rows per row.

mod array;

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_types::{
    GeometryStorageType, ListEntry, LogicalType, LogicalTypeId, PhysicalType, SelectionVector, Vector,
    VectorKind, geometry,
};

use super::chunk_info::UpdateScanType;
use super::column_segment::{ColumnSegment, SegmentAppendState, SegmentScanState, SharedSuballocation};
use super::scan_state::StorageIndex;
use super::segment_tree::{Segment, SegmentNode, SegmentTree};
use super::update_segment::{UpdateSegment, UpdateVersion};
use crate::VECTOR_SIZE;
use crate::checkpoint::table_writer::{AppendBlocks, InMemoryBlocks, PendingSegment};
use crate::data_table::TableIoManager;
use crate::statistics::{BaseStatistics, FilterPropagateResult, TYPED_VALUE_INDEX, is_fully_shredded};
use crate::table_filter::TableFilter;
use crate::transaction::TransactionData;
use roastedduck_function::cast::{BoundCastInfo, CastFunctionSet, CastParameters};
use roastedduck_types::ColumnIndex;
use roastedduck_types::vector_ops::copy_rows;

impl Segment for ColumnSegment {
    fn row_count(&self) -> u64 {
        self.count()
    }
}

/// Who owns a column's data (DuckDB's `ColumnDataType`). It decides the size of the first
/// segment: transaction-local data starts with vector-sized segments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ColumnDataType {
    MainTable = 0,
    InitialTransactionLocal = 1,
    TransactionLocal = 2,
    CheckpointTarget = 3,
}

impl ColumnDataType {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::InitialTransactionLocal,
            2 => Self::TransactionLocal,
            3 => Self::CheckpointTarget,
            _ => Self::MainTable,
        }
    }
}

/// Type-specific children of a column.
#[derive(Debug)]
pub enum ColumnKind {
    /// A validity mask (the child of every other column).
    Validity,
    /// A fixed-size or string column.
    Standard { validity: Box<ColumnData> },
    List {
        validity: Box<ColumnData>,
        child: Box<ColumnData>,
    },
    Struct {
        validity: Box<ColumnData>,
        fields: Vec<ColumnData>,
    },
    Array {
        validity: Box<ColumnData>,
        child: Box<ColumnData>,
    },
    /// A GEOMETRY column stored in another layout (DuckDB's `GeoColumnData` with a
    /// `storage_type` other than WKB): `base` holds the shredded vectorized layout, or the
    /// spatial extension's legacy bytes, and scans rebuild WKB from it. GEOMETRY columns
    /// stored as WKB are `Standard`.
    Geometry {
        base: Box<ColumnData>,
        storage: GeometryStorageType,
    },
    /// A VARIANT column (DuckDB's `VariantColumnData`): the values, unless a checkpoint
    /// shredded them, are in `unshredded` (a STRUCT with the VARIANT layout); a shredded
    /// column also has the `shredded` typed values (see `variant_column_data`).
    Variant {
        validity: Box<ColumnData>,
        unshredded: Box<ColumnData>,
        shredded: Option<Box<ColumnData>>,
    },
}

/// A registered update of one update segment, to be put in the transaction's undo log.
#[derive(Debug)]
pub struct UpdateRegistration {
    pub segment: Arc<UpdateSegment>,
    pub vector_index: usize,
    pub version: Arc<UpdateVersion>,
    /// The path from the updated top-level column to the column owning `segment`: child
    /// indexes where validity is child 0 and struct fields follow (the WAL's
    /// `column_indexes` without the top-level index).
    pub column_path: Vec<usize>,
    /// The first row of the row group.
    pub row_group_start: u64,
}

/// Prefixes the column paths of `registrations` with `child`.
fn under_child(
    child: usize,
    registrations: Vec<UpdateRegistration>,
) -> impl Iterator<Item = UpdateRegistration> {
    registrations.into_iter().map(move |mut registration| {
        registration.column_path.insert(0, child);
        registration
    })
}

/// The casts of the client, which a scan binds the casts pushed into it with (DuckDB's
/// `ColumnScanState::context`).
#[derive(Clone)]
pub struct ScanCasts(pub Arc<CastFunctionSet>);

impl std::fmt::Debug for ScanCasts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ScanCasts")
    }
}

/// A cast of the scanned values to the type an extract pushed into the scan produces
/// (DuckDB's `PushedDownExpressionState` with its cast expression).
#[derive(Debug)]
pub struct PushedDownCast {
    source: LogicalType,
    target: LogicalType,
    cast: BoundCastInfo,
}

impl PushedDownCast {
    /// Scans into an intermediate vector of the source type with `scan` (at offset 0) and
    /// casts it into `result` at `result_offset` (DuckDB's `ScanChild` with an expression
    /// state).
    fn scan_into(
        &self,
        result: &mut Vector,
        count: usize,
        result_offset: usize,
        scan: impl FnOnce(&mut Vector, usize) -> Result<usize>,
    ) -> Result<usize> {
        let mut input = Vector::flat(self.source.clone(), count.max(STANDARD_VECTOR_SIZE));
        let scanned = scan(&mut input, 0)?;
        let mut casted = Vector::flat(self.target.clone(), scanned.max(1));
        self.cast
            .execute(&input, &mut casted, scanned, &mut CastParameters::new())?;
        if result_offset == 0 {
            *result = casted;
        } else {
            copy_rows(&casted, 0, scanned, result, result_offset)?;
        }
        Ok(scanned)
    }
}

/// The state of a scan of one column (DuckDB's `ColumnScanState`).
#[derive(Debug, Default)]
pub struct ColumnScanState {
    /// The segment being scanned and its position in the column's segment list.
    current: Option<(usize, SegmentNode<ColumnSegment>)>,
    segment_state: Option<SegmentScanState>,
    /// Row (within the column) the scan is at.
    pub offset_in_column: u64,
    /// Whether the current segment's zone map was already checked.
    pub segment_checked: bool,
    /// Validity first, then list/array child or struct fields (only the extracted field
    /// of a pushdown extract).
    pub child_states: Vec<ColumnScanState>,
    /// The child offset after the last scanned list (LIST columns).
    last_offset: u64,
    /// Which struct fields are scanned (all when empty).
    pub scan_child_column: Vec<bool>,
    pub update_scan_type: UpdateScanType,
    /// The (part of the) column the scan reads (DuckDB's `storage_index`).
    pub storage_index: StorageIndex,
    /// The cast of an extract pushed into the scan (DuckDB's `expression_state`).
    pushed_down_cast: Option<Box<PushedDownCast>>,
    /// The client's casts, for casts pushed into the scan.
    casts: Option<ScanCasts>,
    /// `TableScanOptions::force_fetch_row` (DuckDB's `scan_options`): every row is read
    /// through its segment's `FetchRow` instead of a scan.
    pub force_fetch_row: bool,
}

/// The rows of a vector from which on a fetch goes through a scan of the vector rather than
/// looking up every row on its own.
const SCANNED_ROWS: usize = STANDARD_VECTOR_SIZE / 32;

impl ColumnScanState {
    /// A scan state shaped for a column of type `ty` (`ColumnScanState::Initialize`).
    pub fn for_type(ty: &LogicalType) -> Self {
        let mut state = Self::default();
        if ty.id() == LogicalTypeId::Validity {
            return state;
        }
        state.child_states.push(Self::default());
        match ty.physical_type() {
            PhysicalType::Struct => {
                let fields = ty.struct_children().unwrap_or_default();
                state
                    .child_states
                    .extend(fields.iter().map(|(_, field)| Self::for_type(field)));
                state.scan_child_column = vec![true; fields.len()];
            }
            PhysicalType::List => {
                state
                    .child_states
                    .push(Self::for_type(ty.child_type().unwrap_or(&LogicalType::INVALID)));
            }
            PhysicalType::Array => {
                let child = ty
                    .array_child()
                    .map_or(LogicalType::INVALID, |(child, _)| child.clone());
                state.child_states.push(Self::for_type(&child));
            }
            _ => {}
        }
        state
    }

    /// A scan state for reading `storage_index` out of a column of type `ty`: only the
    /// struct fields it names, or the field it extracts, with the extract's cast
    /// (`ColumnScanState::Initialize` with a `StorageIndex`).
    pub fn initialize(
        ty: &LogicalType,
        storage_index: &StorageIndex,
        casts: Option<&ScanCasts>,
    ) -> Result<Self> {
        let mut state = Self {
            storage_index: storage_index.clone(),
            casts: casts.cloned(),
            ..Self::default()
        };
        if ty.id() == LogicalTypeId::Validity {
            return Ok(state);
        }
        if ty.id() == LogicalTypeId::Variant {
            // The child states are made per row group (`CreateScanStates`): the shape of
            // a VARIANT differs between them.
            state.scan_child_column = vec![true; 2];
            if !storage_index.pushdown_extract {
                return Ok(state);
            }
            let scan_type = storage_index.scan_type().clone();
            if scan_type.id() != LogicalTypeId::Variant {
                state.push_down_cast(ty, &scan_type)?;
            }
            return Ok(state);
        }
        state.child_states.push(Self::default());
        match ty.physical_type() {
            PhysicalType::Struct => {
                let fields = ty.struct_children().unwrap_or_default();
                state.child_states.extend(fields.iter().map(|_| Self::default()));
                let children = &storage_index.children;
                if children.is_empty() {
                    // Every field.
                    state.scan_child_column = vec![true; fields.len()];
                    for (index, (_, field)) in fields.iter().enumerate() {
                        state.child_states[index + 1] =
                            Self::initialize(field, &StorageIndex::new(0), casts)?;
                    }
                } else if storage_index.pushdown_extract {
                    // Only the extracted field, read into the result itself.
                    state.scan_child_column = vec![true];
                    let child = &children[0];
                    let (_, child_type) = fields
                        .get(child.primary_index())
                        .ok_or_else(|| Error::internal("pushdown extract of a field out of range"))?;
                    if child.children.is_empty() && child_type != &child.ty {
                        state.push_down_cast(child_type, &child.ty)?;
                    }
                    state.child_states[1] = Self::initialize(child_type, child, casts)?;
                } else {
                    // The named fields; the others are NULL.
                    state.scan_child_column = vec![false; fields.len()];
                    for child in children {
                        let index = child.primary_index();
                        let (_, child_type) = fields
                            .get(index)
                            .ok_or_else(|| Error::internal("projected struct field out of range"))?;
                        state.scan_child_column[index] = true;
                        state.child_states[index + 1] = Self::initialize(child_type, child, casts)?;
                    }
                }
            }
            PhysicalType::List => {
                let child = ty.child_type().cloned().unwrap_or_default();
                state
                    .child_states
                    .push(Self::initialize(&child, &StorageIndex::new(0), casts)?);
            }
            PhysicalType::Array => {
                let child = ty
                    .array_child()
                    .map_or(LogicalType::INVALID, |(child, _)| child.clone());
                state
                    .child_states
                    .push(Self::initialize(&child, &StorageIndex::new(0), casts)?);
            }
            _ => {}
        }
        Ok(state)
    }

    /// Casts the scanned values from `source` to `target` (`PushDownCast`).
    fn push_down_cast(&mut self, source: &LogicalType, target: &LogicalType) -> Result<()> {
        let cast = match &self.casts {
            Some(casts) => casts.0.get_cast_function(source, target)?,
            None => CastFunctionSet::new().get_cast_function(source, target)?,
        };
        self.pushed_down_cast = Some(Box::new(PushedDownCast {
            source: source.clone(),
            target: target.clone(),
            cast,
        }));
        Ok(())
    }

    /// Sets `force_fetch_row` on this state and its children (the `scan_options` pointer
    /// DuckDB hands down to every child state).
    pub fn set_force_fetch_row(&mut self, force_fetch_row: bool) {
        self.force_fetch_row = force_fetch_row;
        for child in &mut self.child_states {
            child.set_force_fetch_row(force_fetch_row);
        }
    }

    /// [`Self::set_force_fetch_row`] on each of `states`.
    pub fn set_force_fetch_row_all(states: &mut [Self], force_fetch_row: bool) {
        if force_fetch_row {
            for state in states {
                state.set_force_fetch_row(true);
            }
        }
    }

    /// Moves the scan forward by `count` rows without reading (`Next`).
    pub fn next(&mut self, count: u64) {
        self.offset_in_column += count;
        for child in &mut self.child_states {
            child.next(count);
        }
    }
}

/// Follows the field path `path` through the shredded column `shredded`, adding the
/// child indexes of the shredded data it reads to `out` (2.0.1 `FindShreddedColumnInternal`);
/// `stats` ends at the leaf, `root_type` is the type the last path element casts to.
fn find_shredded_column(
    shredded: &ColumnData,
    stats: &mut &BaseStatistics,
    path: Option<&StorageIndex>,
    out: &mut ColumnIndex,
    root_type: &mut Option<LogicalType>,
) -> bool {
    let Some(path) = path else {
        // The end of the path: the field the path names.
        if !is_fully_shredded(stats) {
            return false;
        }
        if shredded.ty.id() == LogicalTypeId::Struct {
            // A shredded level: its typed values.
            out.child_indexes.push(ColumnIndex::new(TYPED_VALUE_INDEX as u64));
            let Some(typed_stats) = stats
                .struct_children()
                .and_then(|children| children.get(TYPED_VALUE_INDEX))
            else {
                return false;
            };
            *stats = typed_stats;
        }
        return true;
    };
    let field_name = path.field_name();
    let ColumnKind::Struct { fields, .. } = &shredded.kind else {
        // A sub-field of a primitive.
        return false;
    };
    let Some(typed_value) = fields.get(TYPED_VALUE_INDEX) else {
        return false;
    };
    let parent_stats = *stats;
    let Some(typed_stats) = parent_stats
        .struct_children()
        .and_then(|children| children.get(TYPED_VALUE_INDEX))
    else {
        return false;
    };
    *stats = typed_stats;
    if typed_value.ty.id() != LogicalTypeId::Struct {
        // Not shredded on an OBJECT.
        return false;
    }
    if !is_fully_shredded(parent_stats) {
        return false;
    }
    // Field names match exactly (`field_name == GetIdentifierName()`).
    let Some(index) = typed_value.ty.struct_children().and_then(|children| {
        children
            .iter()
            .position(|(name, _)| name.as_bytes() == field_name)
    }) else {
        // The OBJECT has no such field.
        return false;
    };
    let ColumnKind::Struct {
        fields: object_fields,
        ..
    } = &typed_value.kind
    else {
        return false;
    };
    let Some(object_field) = object_fields.get(index) else {
        return false;
    };
    let Some(field_stats) = stats.struct_children().and_then(|children| children.get(index)) else {
        return false;
    };
    *stats = field_stats;
    // shredded.typed_value.<field>
    let mut typed_value_index = ColumnIndex::new(TYPED_VALUE_INDEX as u64);
    typed_value_index
        .child_indexes
        .push(ColumnIndex::new(index as u64));
    out.child_indexes.push(typed_value_index);
    let next = path.children.first();
    let child_column = &mut out.child_indexes[0].child_indexes[0];
    if !find_shredded_column(object_field, stats, next, child_column, root_type) {
        return false;
    }
    if next.is_none() && path.has_type() {
        *root_type = Some(path.ty.clone());
    }
    true
}

/// 2.0.1 `VariantUtils::ShreddedCastMatchesVariantCast`: whether casting the shredded values
/// gives what casting the VARIANT would.
fn shredded_cast_matches_variant_cast(shredded_type: &LogicalType, target: &LogicalType) -> bool {
    target.id() == LogicalTypeId::Variant
        || shredded_type == target
        || roastedduck_types::variant::supports_typed_value(target)
}

/// A field a scan of a STRUCT column reads (DuckDB's `StructColumnDataChild`).
#[derive(Clone, Copy, Debug)]
struct StructScanChild {
    /// The field's column.
    field: usize,
    /// The position of its scan state in `child_states`.
    state: usize,
    /// The position of its vector among the result's fields; `None` for a pushdown
    /// extract, whose result is the field itself.
    vector: Option<usize>,
    should_scan: bool,
}

/// The fields a scan of a STRUCT column reads (DuckDB's `GetStructChildren`).
fn struct_scan_children(state: &ColumnScanState, field_count: usize) -> Vec<StructScanChild> {
    if state.storage_index.pushdown_extract
        && let Some(child) = state.storage_index.children.first()
    {
        return vec![StructScanChild {
            field: child.primary_index(),
            state: 1,
            vector: None,
            should_scan: true,
        }];
    }
    (0..field_count)
        .map(|index| StructScanChild {
            field: index,
            state: index + 1,
            vector: Some(index),
            should_scan: state.scan_child_column.get(index).copied().unwrap_or(true),
        })
        .collect()
}

/// The state of an append to one column (DuckDB's `ColumnAppendState`).
#[derive(Debug, Default)]
pub struct ColumnAppendState {
    current: Option<SegmentNode<ColumnSegment>>,
    segment_state: Option<SegmentAppendState>,
    child_appends: Vec<ColumnAppendState>,
    /// The row group's block for small transient segments (`transient`), if the append is
    /// to a row group.
    transient: Option<SharedSuballocation>,
}

/// `ValidateListOffset`: a list offset past the child column's rows is corrupt.
fn validate_list_offset(offset: u64, child_count: u64) -> Result<()> {
    if offset > child_count {
        return Err(Error::new(
            roastedduck_common::ErrorKind::DataCorruption,
            "Corrupted LIST column: offset exceeds the child column count",
        ));
    }
    Ok(())
}

/// `GetListLength`: the length of the list between two stored offsets, which must not
/// decrease nor pass the child column's rows.
fn list_length(start_offset: u64, end_offset: u64, child_count: u64) -> Result<u64> {
    if end_offset < start_offset {
        return Err(Error::new(
            roastedduck_common::ErrorKind::DataCorruption,
            "Corrupted LIST column: later offset is smaller than the preceding offset",
        ));
    }
    validate_list_offset(end_offset, child_count)?;
    Ok(end_offset - start_offset)
}

/// How `pragma_storage_info` gathers segment information (DuckDB's
/// `ColumnSegmentInfoScanOptions`).
#[derive(Clone, Copy, Debug, Default)]
pub struct ColumnSegmentInfoScanOptions {
    /// Fill in `segment_info` with the codec's details (`get_segment_info`), which reads
    /// the segments.
    pub include_segment_info: bool,
    /// Skip the columns whose data was not loaded yet.
    pub loaded_segments_only: bool,
}

/// One segment of a column as `pragma_storage_info` shows it (DuckDB's
/// `ColumnSegmentInfo`).
#[derive(Clone, Debug, Default)]
pub struct ColumnSegmentInfo {
    pub row_group_index: u64,
    /// The top-level (physical) column.
    pub column_id: u64,
    /// The path to the (child) column, e.g. `[2, 1, 0]`.
    pub column_path: String,
    pub segment_idx: u64,
    pub segment_type: String,
    /// The first row of the segment, relative to its row group.
    pub segment_start: u64,
    pub segment_count: u64,
    pub compression_type: String,
    /// The segment's statistics as a STRUCT (2.0.1: `segment.GetStats().ToStruct()`).
    pub segment_stats: roastedduck_types::Value,
    pub has_updates: bool,
    pub persistent: bool,
    pub block_id: i64,
    pub block_offset: u64,
    /// Codec-specific details (overflow string blocks).
    pub segment_info: String,
    pub additional_blocks: Vec<i64>,
}

/// The data of one column of a row group.
#[derive(Debug)]
pub struct ColumnData {
    ty: LogicalType,
    column_index: usize,
    count: AtomicU64,
    data_type: AtomicU8,
    segments: SegmentTree<ColumnSegment>,
    updates: Mutex<Option<Arc<UpdateSegment>>>,
    /// Whether `updates` is set (it is never cleared), readable without the lock.
    has_update_segment: AtomicBool,
    /// Statistics of the whole column; only top-level columns have them (the statistics of
    /// nested children live inside their parent's).
    stats: Option<Mutex<BaseStatistics>>,
    allocation_size: AtomicU64,
    io: Arc<TableIoManager>,
    kind: ColumnKind,
}

fn validity_type() -> LogicalType {
    LogicalType::simple(LogicalTypeId::Validity)
}

fn not_implemented_nested(what: &str, ty: &LogicalType) -> Error {
    Error::not_implemented(format!("{what} is not supported for columns of type {ty}"))
}

/// Where the blocks of the stored segments a column is made of are.
#[derive(Clone, Copy, Debug)]
pub(crate) enum StoredBlocks<'a> {
    /// In the database file.
    File,
    /// The blocks an in-memory checkpoint wrote.
    InMemory(&'a InMemoryBlocks),
    /// The blocks of an optimistic write, some of which are not written yet.
    Optimistic(&'a AppendBlocks),
}

impl ColumnData {
    /// The I/O manager of the column's table.
    pub(crate) fn io_manager(&self) -> &Arc<TableIoManager> {
        &self.io
    }

    /// An empty top-level column (`ColumnData::CreateColumn`).
    pub fn new(
        io: Arc<TableIoManager>,
        column_index: usize,
        ty: LogicalType,
        data_type: ColumnDataType,
    ) -> Self {
        Self::create(io, column_index, ty, data_type, false, None)
    }

    /// A column of type `ty` (`ColumnData::CreateColumn`); `layout` is the stored data the
    /// column is built for, whose GEOMETRY columns may use another storage layout.
    fn create(
        io: Arc<TableIoManager>,
        column_index: usize,
        ty: LogicalType,
        data_type: ColumnDataType,
        has_parent: bool,
        layout: Option<&crate::checkpoint::pointers::PersistentColumnData>,
    ) -> Self {
        let validity = || {
            Box::new(Self::create(
                Arc::clone(&io),
                0,
                validity_type(),
                data_type,
                true,
                None,
            ))
        };
        let child_layout = |index: usize| layout.and_then(|data| data.child_columns.get(index));
        let geometry_storage = match layout {
            Some(data) if ty.id() == LogicalTypeId::Geometry => {
                data.geometry_storage.unwrap_or(GeometryStorageType::Spatial)
            }
            _ => GeometryStorageType::Wkb,
        };
        let kind = if ty.id() == LogicalTypeId::Validity {
            ColumnKind::Validity
        } else if ty.id() == LogicalTypeId::Variant {
            // `VariantColumnData`: the sub-columns start at index 1 (0 is the validity); a
            // stored shredded column has the type its extra data records.
            let shredded = layout
                .and_then(|data| data.variant_shredded_type.clone())
                .map(|shredded_type| {
                    Box::new(Self::create(
                        Arc::clone(&io),
                        2,
                        shredded_type,
                        data_type,
                        true,
                        child_layout(2),
                    ))
                });
            ColumnKind::Variant {
                validity: validity(),
                unshredded: Box::new(Self::create(
                    Arc::clone(&io),
                    1,
                    roastedduck_types::variant::unshredded_type(),
                    data_type,
                    true,
                    child_layout(1),
                )),
                shredded,
            }
        } else if geometry_storage != GeometryStorageType::Wkb {
            // `GeoColumnData::InitializeColumn`: the base column has the stored layout; the
            // legacy format is stored as GEOMETRY (or as its BLOB alias when just written).
            let base_type = match (geometry_storage, layout) {
                (GeometryStorageType::Spatial, Some(data))
                    if data.logical_type.id() == LogicalTypeId::Blob =>
                {
                    data.logical_type.clone()
                }
                (GeometryStorageType::Spatial, _) => LogicalType::GEOMETRY,
                (storage, _) => geometry::vectorized_type(storage).unwrap_or(LogicalType::GEOMETRY),
            };
            ColumnKind::Geometry {
                base: Box::new(Self::create(
                    Arc::clone(&io),
                    column_index,
                    base_type,
                    data_type,
                    true,
                    None,
                )),
                storage: geometry_storage,
            }
        } else {
            match ty.physical_type() {
                PhysicalType::List => ColumnKind::List {
                    validity: validity(),
                    child: Box::new(Self::create(
                        Arc::clone(&io),
                        1,
                        ty.child_type().cloned().unwrap_or_default(),
                        data_type,
                        true,
                        child_layout(1),
                    )),
                },
                PhysicalType::Struct => ColumnKind::Struct {
                    validity: validity(),
                    fields: ty
                        .struct_children()
                        .unwrap_or_default()
                        .iter()
                        .enumerate()
                        .map(|(index, (_, field))| {
                            Self::create(
                                Arc::clone(&io),
                                index + 1,
                                field.clone(),
                                data_type,
                                true,
                                child_layout(index + 1),
                            )
                        })
                        .collect(),
                },
                PhysicalType::Array => ColumnKind::Array {
                    validity: validity(),
                    child: Box::new(Self::create(
                        Arc::clone(&io),
                        1,
                        ty.array_child()
                            .map(|(child, _)| child.clone())
                            .unwrap_or_default(),
                        data_type,
                        true,
                        child_layout(1),
                    )),
                },
                _ => ColumnKind::Standard { validity: validity() },
            }
        };
        let stats = (!has_parent).then(|| Mutex::new(BaseStatistics::create_empty(ty.clone())));
        let data_type = if data_type == ColumnDataType::CheckpointTarget {
            ColumnDataType::MainTable
        } else {
            data_type
        };
        Self {
            ty,
            column_index,
            count: AtomicU64::new(0),
            data_type: AtomicU8::new(data_type as u8),
            segments: SegmentTree::default(),
            updates: Mutex::default(),
            has_update_segment: AtomicBool::new(false),
            stats,
            allocation_size: AtomicU64::new(0),
            io,
            kind,
        }
    }

    pub fn logical_type(&self) -> &LogicalType {
        &self.ty
    }

    pub fn column_index(&self) -> usize {
        self.column_index
    }

    pub fn kind(&self) -> &ColumnKind {
        &self.kind
    }

    /// Rows in the column.
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Acquire)
    }

    /// The segments of the column.
    pub fn segments(&self) -> &SegmentTree<ColumnSegment> {
        &self.segments
    }

    /// Bytes of transient segments allocated by appends.
    pub fn allocation_size(&self) -> u64 {
        self.allocation_size.load(Ordering::Relaxed)
            + match &self.kind {
                ColumnKind::Validity => 0,
                ColumnKind::Standard { validity } => validity.allocation_size(),
                ColumnKind::List { validity, child } | ColumnKind::Array { validity, child } => {
                    validity.allocation_size() + child.allocation_size()
                }
                ColumnKind::Struct { validity, fields } => {
                    validity.allocation_size() + fields.iter().map(Self::allocation_size).sum::<u64>()
                }
                ColumnKind::Geometry { base, .. } => base.allocation_size(),
                ColumnKind::Variant { .. } => {
                    let mut size = 0;
                    self.for_each_child(|child| size += child.allocation_size());
                    size
                }
            }
    }

    pub fn data_type(&self) -> ColumnDataType {
        ColumnDataType::from_u8(self.data_type.load(Ordering::Relaxed))
    }

    /// Changes who owns the data, recursively (`SetDataType`).
    pub fn set_data_type(&self, data_type: ColumnDataType) {
        self.data_type.store(data_type as u8, Ordering::Relaxed);
        self.for_each_child(|child| child.set_data_type(data_type));
    }

    fn for_each_child(&self, mut f: impl FnMut(&Self)) {
        match &self.kind {
            ColumnKind::Validity => {}
            ColumnKind::Standard { validity } => f(validity),
            ColumnKind::List { validity, child } | ColumnKind::Array { validity, child } => {
                f(validity);
                f(child);
            }
            ColumnKind::Struct { validity, fields } => {
                f(validity);
                fields.iter().for_each(f);
            }
            ColumnKind::Geometry { base, .. } => f(base),
            ColumnKind::Variant {
                validity,
                unshredded,
                shredded,
            } => {
                f(validity);
                f(unshredded);
                if let Some(shredded) = shredded {
                    f(shredded);
                }
            }
        }
    }

    fn validity_child(&self) -> Option<&Self> {
        match &self.kind {
            ColumnKind::Validity | ColumnKind::Geometry { .. } => None,
            ColumnKind::Standard { validity }
            | ColumnKind::List { validity, .. }
            | ColumnKind::Struct { validity, .. }
            | ColumnKind::Array { validity, .. }
            | ColumnKind::Variant { validity, .. } => Some(validity),
        }
    }

    fn array_size(&self) -> u64 {
        self.ty.array_child().map_or(0, |(_, size)| u64::from(size))
    }

    fn updates(&self) -> MutexGuard<'_, Option<Arc<UpdateSegment>>> {
        self.updates.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update_segment(&self) -> Option<Arc<UpdateSegment>> {
        self.updates().clone()
    }

    /// Lists the segments of this column and its children (DuckDB's
    /// `ColumnData::GetColumnSegmentInfo` and its overrides): struct and array columns
    /// have no segments of their own.
    pub fn column_segment_info(
        &self,
        row_group_index: u64,
        col_path: &mut Vec<u64>,
        out: &mut Vec<ColumnSegmentInfo>,
        options: ColumnSegmentInfoScanOptions,
    ) -> Result<()> {
        if !matches!(
            self.kind,
            ColumnKind::Struct { .. }
                | ColumnKind::Array { .. }
                | ColumnKind::Geometry { .. }
                | ColumnKind::Variant { .. }
        ) {
            self.own_segment_info(row_group_index, col_path, out, options)?;
        }
        match &self.kind {
            ColumnKind::Validity => {}
            // `GeoColumnData::GetColumnSegmentInfo`: the base column's, at the same path.
            ColumnKind::Geometry { base, .. } => {
                base.column_segment_info(row_group_index, col_path, out, options)?;
            }
            ColumnKind::Standard { validity } => {
                col_path.push(0);
                validity.column_segment_info(row_group_index, col_path, out, options)?;
                col_path.pop();
            }
            ColumnKind::List { validity, child } | ColumnKind::Array { validity, child } => {
                col_path.push(0);
                validity.column_segment_info(row_group_index, col_path, out, options)?;
                if let Some(last) = col_path.last_mut() {
                    *last = 1;
                }
                child.column_segment_info(row_group_index, col_path, out, options)?;
                col_path.pop();
            }
            ColumnKind::Struct { validity, fields } => {
                col_path.push(0);
                validity.column_segment_info(row_group_index, col_path, out, options)?;
                for (index, field) in fields.iter().enumerate() {
                    if let Some(last) = col_path.last_mut() {
                        *last = index as u64 + 1;
                    }
                    field.column_segment_info(row_group_index, col_path, out, options)?;
                }
                col_path.pop();
            }
            ColumnKind::Variant { .. } => {
                // `VariantColumnData::GetColumnSegmentInfo`: validity at 0, then the
                // unshredded and shredded sub-columns.
                let mut index = 0;
                let mut result = Ok(());
                self.for_each_child(|child| {
                    col_path.push(index);
                    if result.is_ok() {
                        result = child.column_segment_info(row_group_index, col_path, out, options);
                    }
                    col_path.pop();
                    index += 1;
                });
                result?;
            }
        }
        Ok(())
    }

    /// The segments of this column itself.
    fn own_segment_info(
        &self,
        row_group_index: u64,
        col_path: &[u64],
        out: &mut Vec<ColumnSegmentInfo>,
        options: ColumnSegmentInfoScanOptions,
    ) -> Result<()> {
        let path = format!(
            "[{}]",
            col_path.iter().map(u64::to_string).collect::<Vec<_>>().join(", ")
        );
        let has_updates = self.has_updates();
        for (segment_idx, node) in self.segments.nodes().iter().enumerate() {
            let segment = &node.node;
            let persistent = segment.segment_type() == crate::table::column_segment::SegmentType::Persistent;
            // `UncompressedStringSegmentState::on_disk_blocks`: the in-memory overflow
            // blocks of an in-memory database are not listed.
            let overflow: Vec<i64> = segment
                .overflow_blocks()
                .iter()
                .copied()
                .filter(|&block| block < roastedduck_buffer::MAXIMUM_BLOCK)
                .collect();
            let mut segment_info = if overflow.is_empty() {
                String::new()
            } else {
                format!(
                    "Overflow String Block Ids: {}",
                    overflow.iter().map(i64::to_string).collect::<Vec<_>>().join(", ")
                )
            };
            // `get_segment_info` reads the segment: only with `include_segment_info`.
            if options.include_segment_info
                && persistent
                && let Some(info) = crate::compression::segment_info(segment)?
            {
                segment_info = info
                    .iter()
                    .map(|(key, value)| format!("{key}: {value}"))
                    .collect::<Vec<_>>()
                    .join(", ");
            }
            out.push(ColumnSegmentInfo {
                row_group_index,
                column_id: col_path.first().copied().unwrap_or_default(),
                column_path: path.clone(),
                segment_idx: segment_idx as u64,
                segment_type: self.ty.to_string(),
                segment_start: node.row_start,
                segment_count: segment.count(),
                compression_type: segment.compression().name().to_owned(),
                segment_stats: segment.statistics().to_struct(),
                has_updates,
                persistent,
                block_id: if persistent { segment.block_id() } else { -1 },
                block_offset: if persistent {
                    segment.block_offset() as u64
                } else {
                    0
                },
                segment_info,
                additional_blocks: overflow,
            });
        }
        Ok(())
    }

    /// Whether this column (not its children) has updates.
    pub fn has_updates(&self) -> bool {
        self.has_update_segment.load(Ordering::Acquire)
    }

    /// Whether the column or any child has updates.
    pub fn has_any_updates(&self) -> bool {
        let mut any = self.has_updates();
        self.for_each_child(|child| any |= child.has_any_updates());
        any
    }

    /// Whether this column's own segments must be written again: a segment is transient,
    /// or rows of a persistent one were updated (`ColumnData::HasChanges`).
    pub fn has_changes(&self) -> bool {
        let updates = self.update_segment();
        self.segments.read().iter().any(|node| {
            if node.node.segment_type() == super::column_segment::SegmentType::Transient {
                return true;
            }
            let count = node.node.count();
            count > 0
                && updates.as_ref().is_some_and(|updates| {
                    updates.has_updates_between(node.row_start, node.row_start + count - 1)
                })
        })
    }

    /// Whether the column or any child has changes (`HasAnyChanges` and its overrides).
    pub fn has_any_changes(&self) -> bool {
        let mut any = self.has_changes();
        self.for_each_child(|child| any |= child.has_any_changes());
        any
    }

    /// Whether the column and its children are stored in blocks only, without transient
    /// segments (`IsPersistent` and its overrides).
    pub fn is_persistent(&self) -> bool {
        let mut persistent = self
            .segments
            .read()
            .iter()
            .all(|node| node.node.segment_type() == super::column_segment::SegmentType::Persistent);
        self.for_each_child(|child| persistent &= child.is_persistent());
        persistent
    }

    /// The data pointers of the column's own persistent segments, the first starting at
    /// row `row_start` (`ColumnDataCheckpointer::WritePersistentSegments`).
    pub(crate) fn persistent_data_pointers(
        &self,
        row_start: u64,
    ) -> Result<Vec<crate::checkpoint::pointers::DataPointer>> {
        use crate::checkpoint::pointers::{BlockPointer, DataPointer};
        let mut result = Vec::new();
        let mut current_row = 0;
        for node in self.segments.read().iter() {
            if node.row_start != current_row {
                return Err(Error::internal(format!(
                    "Failure in RowGroup::Checkpoint - column data pointer is unaligned with row group start\n\
                     Current row: {current_row}\nSegment start: {}",
                    node.row_start
                )));
            }
            let segment = &node.node;
            if segment.segment_type() != super::column_segment::SegmentType::Persistent {
                return Err(Error::internal(
                    "Attempting to call ColumnSegment::GetDataPointer on a transient segment",
                ));
            }
            let block_pointer = if segment.block_id() == roastedduck_buffer::INVALID_BLOCK {
                BlockPointer::invalid()
            } else {
                BlockPointer {
                    block_id: segment.block_id(),
                    offset: u32::try_from(segment.block_offset())
                        .map_err(|_| Error::internal("block offset overflow"))?,
                }
            };
            result.push(DataPointer {
                row_start: row_start + current_row,
                tuple_count: segment.count(),
                block_pointer,
                compression: segment.compression(),
                statistics: segment.statistics().clone(),
                overflow_blocks: segment.overflow_blocks().to_vec(),
                byte_size: segment.byte_size(),
            });
            current_row += segment.count();
        }
        Ok(result)
    }

    /// The column and its children as stored by its persistent segments, the first
    /// starting at row `row_start` (`ColumnData::Serialize` of a column without changes).
    pub(crate) fn persistent_data(
        &self,
        row_start: u64,
    ) -> Result<crate::checkpoint::pointers::PersistentColumnData> {
        if let ColumnKind::Geometry { base, storage } = &self.kind {
            // `GeoColumnData::Serialize`: the base column's data with its storage type,
            // which the legacy format does not record.
            let mut result = base.persistent_data(row_start)?;
            result.geometry_storage = (*storage != GeometryStorageType::Spatial).then_some(*storage);
            return Ok(result);
        }
        let mut result = crate::checkpoint::pointers::PersistentColumnData::new(self.ty.clone());
        if self.ty.id() == LogicalTypeId::Geometry {
            result.geometry_storage = Some(GeometryStorageType::Wkb);
        }
        if let ColumnKind::Variant {
            shredded: Some(shredded),
            ..
        } = &self.kind
        {
            // `VariantColumnData::Serialize`: the extra data records the shredded type.
            result.variant_shredded_type = Some(shredded.ty.clone());
        }
        if !matches!(
            self.kind,
            ColumnKind::Struct { .. } | ColumnKind::Array { .. } | ColumnKind::Variant { .. }
        ) {
            result.pointers = self.persistent_data_pointers(row_start)?;
        }
        let mut children = Vec::new();
        let mut error = None;
        self.for_each_child(|child| match child.persistent_data(row_start) {
            Ok(data) => children.push(data),
            Err(e) => error = Some(e),
        });
        if let Some(error) = error {
            return Err(error);
        }
        result.child_columns = children;
        Ok(result)
    }

    // ----------------------------------------------------------------------------------
    // Statistics
    // ----------------------------------------------------------------------------------

    fn stats_lock(&self) -> Result<MutexGuard<'_, BaseStatistics>> {
        self.stats
            .as_ref()
            .map(|stats| stats.lock().unwrap_or_else(PoisonError::into_inner))
            .ok_or_else(|| Error::internal("statistics requested of a nested child column"))
    }

    /// A copy of the column statistics (`GetStatistics`).
    pub fn statistics(&self) -> Result<BaseStatistics> {
        Ok(self.stats_lock()?.clone())
    }

    /// Merges `other` into the column statistics (`MergeStatistics`).
    pub fn merge_statistics(&self, other: &BaseStatistics) -> Result<()> {
        self.stats_lock()?.merge(other);
        Ok(())
    }

    /// Replaces the column statistics: a column built from a checkpoint's segments takes
    /// the statistics DuckDB's column had after it.
    pub(crate) fn replace_statistics(&self, statistics: BaseStatistics) -> Result<()> {
        *self.stats_lock()? = statistics;
        Ok(())
    }

    /// Merges the column statistics into `other` (`MergeIntoStatistics`).
    pub fn merge_into_statistics(&self, other: &mut BaseStatistics) -> Result<()> {
        let stats = self.stats_lock()?;
        other.merge(&stats);
        Ok(())
    }

    /// The statistics of every value written by updates of this column, its validity and its
    /// fields (`GetUpdateStatistics`).
    pub fn update_statistics(&self) -> Option<BaseStatistics> {
        let empty = || BaseStatistics::create_empty(self.ty.clone());
        let mut stats = self.update_segment().map(|segment| segment.statistics());
        if let Some(validity) = self.validity_child().and_then(Self::update_statistics) {
            stats.get_or_insert_with(empty).merge(&validity);
        }
        if let ColumnKind::Struct { fields, .. } = &self.kind {
            for (index, field) in fields.iter().enumerate() {
                if let Some(field) = field.update_statistics()
                    && let Some(merged) = stats
                        .get_or_insert_with(empty)
                        .struct_children_mut()
                        .and_then(|children| children.get_mut(index))
                {
                    merged.merge(&field);
                }
            }
        }
        stats
    }

    /// Return the end of the actual segment that ruled out the match.
    /// Validity segments and individual STRUCT fields have independent
    /// boundaries. A nested parent may have no payload segments at all.
    pub(super) fn excluded_segment_end(
        &self,
        state: &mut ColumnScanState,
        filter: &TableFilter,
    ) -> Option<u64> {
        if state.pushed_down_cast.is_some() {
            return None;
        }
        if let ColumnKind::Struct { fields, .. } = &self.kind {
            // A NULL parent also makes the extracted value NULL. The
            // child validity alone cannot rule out a NULL at an ancestor.
            if state.storage_index.pushdown_extract {
                if filter.checks_null() {
                    return None;
                }
                let field = fields.get(state.storage_index.children.first()?.primary_index())?;
                return field.excluded_segment_end(state.child_states.get_mut(1)?, filter);
            }
            if let TableFilter::StructExtract {
                child_index,
                child_filter,
                ..
            } = filter
                && !child_filter.checks_null()
            {
                let field = fields.get(*child_index)?;
                return field
                    .excluded_segment_end(state.child_states.get_mut(child_index + 1)?, child_filter);
            }
        }
        if state.storage_index.pushdown_extract {
            // A value taken out of a VARIANT. The column's own validity says nothing about it.
            return None;
        }
        if filter.direct_null_check() {
            let validity = self.validity_child()?;
            let child = state.child_states.first_mut()?;
            if validity.has_updates() || child.segment_checked {
                return None;
            }
            let (_, segment) = child.current.as_ref()?;
            child.segment_checked = true;
            let stats = segment.node.statistics();
            if !stats.can_have_null() && !stats.can_have_no_null() {
                return None;
            }
            return filter
                .check_statistics(&stats)
                .matches_nothing()
                .then(|| segment.row_end());
        }
        if !matches!(self.kind, ColumnKind::Standard { .. })
            || !self.check_zonemap(state, filter).matches_nothing()
        {
            return None;
        }
        Some(state.current.as_ref()?.1.row_end())
    }

    /// Whether `filter` can be true for the segment being scanned (`CheckZonemap`).
    pub fn check_zonemap(&self, state: &mut ColumnScanState, filter: &TableFilter) -> FilterPropagateResult {
        if state.segment_checked {
            return FilterPropagateResult::NoPruningPossible;
        }
        let Some((_, current)) = &state.current else {
            return FilterPropagateResult::NoPruningPossible;
        };
        state.segment_checked = !matches!(filter, TableFilter::Dynamic(_));
        if filter.checks_null() {
            return FilterPropagateResult::NoPruningPossible;
        }
        // Payload statistics alone cannot establish the absence of
        // NULLs. Preserve candidates for predicates such as coalesce.
        let mut stats = current.node.statistics();
        stats.set_has_null_fast();
        let result = filter.check_statistics(&stats);
        if result == FilterPropagateResult::NoPruningPossible {
            return result;
        }
        match self.update_statistics() {
            None => result,
            Some(update_stats) if filter.check_statistics(&update_stats) == result => result,
            Some(_) => FilterPropagateResult::NoPruningPossible,
        }
    }

    /// Register just the persistent segments intersecting a surviving
    /// range. A prefetch never needs to decode a list to discover its
    /// child offsets, so estimate those using the child cardinality.
    pub(super) fn prefetch_blocks(
        &self,
        state: &ColumnScanState,
        ranges: &[std::ops::Range<u64>],
        blocks: &mut Vec<Arc<roastedduck_buffer::BlockHandle>>,
    ) {
        for segment in self.segments().nodes() {
            if ranges
                .iter()
                .any(|rows| segment.row_start < rows.end && rows.start < segment.row_end())
                && let Some(block) = segment.node.block()
                && block.block_manager().is_some()
            {
                blocks.push(block);
            }
        }
        if let (Some(validity), Some(child)) = (self.validity_child(), state.child_states.first()) {
            validity.prefetch_blocks(child, ranges, blocks);
        }
        match &self.kind {
            ColumnKind::Standard { .. } | ColumnKind::Validity => {}
            ColumnKind::Struct { fields, .. } => {
                for scan in struct_scan_children(state, fields.len()) {
                    if scan.should_scan
                        && let (Some(field), Some(child)) =
                            (fields.get(scan.field), state.child_states.get(scan.state))
                    {
                        field.prefetch_blocks(child, ranges, blocks);
                    }
                }
            }
            ColumnKind::Array { child, .. } | ColumnKind::List { child, .. } => {
                if let Some(column) = state.child_states.get(1) {
                    let count = self.count().max(1);
                    let child_count = child.count();
                    let scaled: Vec<_> = ranges
                        .iter()
                        .map(|rows| {
                            rows.start.saturating_mul(child_count) / count
                                ..rows.end.saturating_mul(child_count).div_ceil(count)
                        })
                        .collect();
                    child.prefetch_blocks(column, &scaled, blocks);
                }
            }
            ColumnKind::Geometry { base, .. } => {
                if let Some(child) = state.child_states.first() {
                    base.prefetch_blocks(child, ranges, blocks);
                }
            }
            ColumnKind::Variant {
                unshredded, shredded, ..
            } => {
                if let Some(child) = state.child_states.get(1) {
                    unshredded.prefetch_blocks(child, ranges, blocks);
                }
                if let (Some(data), Some(child)) = (shredded, state.child_states.get(2)) {
                    data.prefetch_blocks(child, ranges, blocks);
                }
            }
        }
    }

    /// Whether `filter` can be true for any value of the column (row-group zone map).
    pub fn check_zonemap_column(&self, index: &StorageIndex, filter: &TableFilter) -> FilterPropagateResult {
        let Ok(stats) = self.stats_lock() else {
            return FilterPropagateResult::NoPruningPossible;
        };
        if !index.pushdown_extract {
            return filter.check_statistics(&stats);
        }
        index
            .children
            .first()
            .and_then(|field| stats.pushdown_extract(field))
            .map_or(FilterPropagateResult::NoPruningPossible, |stats| {
                filter.check_statistics(&stats)
            })
    }

    // ----------------------------------------------------------------------------------
    // Scans
    // ----------------------------------------------------------------------------------

    /// Positions `state` at the start of the column (`InitializeScan`).
    pub fn initialize_scan(&self, state: &mut ColumnScanState) {
        self.create_variant_scan_states(state);
        if let ColumnKind::Geometry { base, .. } = &self.kind {
            // `GeoColumnData::InitializeScan`: the child state is shaped for the base.
            state.offset_in_column = 0;
            state.child_states = vec![ColumnScanState::for_type(&base.ty)];
            state.child_states[0].set_force_fetch_row(state.force_fetch_row);
            base.initialize_scan(&mut state.child_states[0]);
            return;
        }
        state.current = self.segments.root().map(|node| (0, node));
        state.offset_in_column = state.current.as_ref().map_or(0, |(_, node)| node.row_start);
        state.segment_state = None;
        state.segment_checked = false;
        state.last_offset = 0;
        self.initialize_children(state, 0);
    }

    /// Positions `state` at row `row` of the column (`InitializeScanWithOffset`).
    pub fn initialize_scan_with_offset(&self, state: &mut ColumnScanState, row: u64) -> Result<()> {
        if row > self.count() {
            return Err(Error::internal(
                "row_idx in InitializeScanWithOffset out of range",
            ));
        }
        if row == 0 {
            self.initialize_scan(state);
            return Ok(());
        }
        self.create_variant_scan_states(state);
        if let ColumnKind::Geometry { base, .. } = &self.kind {
            state.offset_in_column = row;
            state.child_states = vec![ColumnScanState::for_type(&base.ty)];
            state.child_states[0].set_force_fetch_row(state.force_fetch_row);
            return base.initialize_scan_with_offset(&mut state.child_states[0], row);
        }
        state.current = self.segments.find(row);
        state.offset_in_column = row;
        state.segment_state = None;
        state.segment_checked = false;
        state.last_offset = 0;
        let ColumnKind::List { validity, child } = &self.kind else {
            self.initialize_children(state, row);
            return Ok(());
        };
        if let Some(validity_state) = state.child_states.first_mut() {
            validity.initialize_scan_with_offset(validity_state, row)?;
        }
        let child_offset = self.fetch_list_offset(row - 1)?;
        if let Some(child_state) = state.child_states.get_mut(1) {
            if child_offset < child.count() {
                child.initialize_scan_with_offset(child_state, child_offset)?;
            } else {
                child.initialize_scan(child_state);
                child_state.next(child_offset);
            }
        }
        state.last_offset = child_offset;
        Ok(())
    }

    /// `VariantColumnData::CreateScanStates`: the scan states of a VARIANT column are made
    /// for the sub-columns of the row group's column, which may or may not be shredded.
    fn create_variant_scan_states(&self, state: &mut ColumnScanState) {
        let ColumnKind::Variant {
            unshredded, shredded, ..
        } = &self.kind
        else {
            return;
        };
        state.child_states = vec![
            ColumnScanState::default(),
            ColumnScanState::for_type(&unshredded.ty),
        ];
        let Some(shredded) = shredded else {
            let force_fetch_row = state.force_fetch_row;
            for child in &mut state.child_states {
                child.set_force_fetch_row(force_fetch_row);
            }
            return;
        };
        if state.storage_index.pushdown_extract
            && let Some(extract) = state.storage_index.children.first()
            && let Some(struct_extract) = self.pushdown_shredded_field_extract(shredded, extract)
            && let Ok(shredded_state) =
                ColumnScanState::initialize(&shredded.ty, &struct_extract, state.casts.as_ref())
        {
            // The field exists and is fully shredded: a pushed-down `struct_extract` of the
            // shredded data reads it.
            state.child_states.push(shredded_state);
        } else {
            state.child_states.push(ColumnScanState::for_type(&shredded.ty));
        }
        let force_fetch_row = state.force_fetch_row;
        for child in &mut state.child_states {
            child.set_force_fetch_row(force_fetch_row);
        }
    }

    /// The `struct_extract` of the shredded data of this VARIANT column that reads the
    /// field `variant_extract` extracts, if that is fully shredded on a primitive type in
    /// every row of the row group (`VariantColumnData::PushdownShreddedFieldExtract`).
    fn pushdown_shredded_field_extract(
        &self,
        shredded: &Self,
        variant_extract: &StorageIndex,
    ) -> Option<StorageIndex> {
        let stats = self.stats_lock().ok()?;
        let variant_stats = stats.variant()?;
        if !variant_stats.is_shredded() {
            // Not (or inconsistently) shredded statistics.
            return None;
        }
        // shredded.typed_value
        let mut column_index = ColumnIndex::new(0);
        let mut field_stats = variant_stats.shredded_stats()?;
        let mut root_type = None;
        if !find_shredded_column(
            shredded,
            &mut field_stats,
            Some(variant_extract),
            &mut column_index,
            &mut root_type,
        ) {
            return None;
        }
        if field_stats.logical_type().is_nested() {
            // The leaf must be primitive: the shredding of OBJECTs and ARRAYs interleaves
            // `untyped_value_index` fields.
            return None;
        }
        match &root_type {
            Some(root_type) if root_type.id() != LogicalTypeId::Variant => {
                if !shredded_cast_matches_variant_cast(field_stats.logical_type(), root_type) {
                    // The cast has to be applied to the VARIANT.
                    return None;
                }
                column_index.set_pushdown_extract_type(&shredded.ty, Some(root_type));
            }
            _ => {
                // The extract reads VARIANTs: the field is read as its shredded type and
                // `scan_variant_extract` turns the values into VARIANTs the way unshredding
                // does, instead of putting every value back together or casting each
                // through a `Value`.
                if !super::variant_column_data::reads_as_variant(field_stats.logical_type()) {
                    return None;
                }
                column_index.set_pushdown_extract_type(&shredded.ty, None);
            }
        }
        Some(StorageIndex::from_column_index(&column_index, 0))
    }

    fn initialize_children(&self, state: &mut ColumnScanState, row: u64) {
        let init = |child: &Self, child_state: &mut ColumnScanState, child_row: u64| {
            if child_row == 0 || child.initialize_scan_with_offset(child_state, child_row).is_err() {
                child.initialize_scan(child_state);
            }
        };
        let states = &mut state.child_states;
        match &self.kind {
            ColumnKind::Validity | ColumnKind::Geometry { .. } => {}
            ColumnKind::Standard { validity } => {
                if let Some(child_state) = states.first_mut() {
                    init(validity, child_state, row);
                }
            }
            ColumnKind::List { validity, child } => {
                if let [validity_state, child_state, ..] = states.as_mut_slice() {
                    init(validity, validity_state, row);
                    init(child, child_state, 0);
                }
            }
            ColumnKind::Array { validity, child } => {
                if let [validity_state, child_state, ..] = states.as_mut_slice() {
                    init(validity, validity_state, row);
                    init(child, child_state, row * self.array_size());
                }
            }
            ColumnKind::Struct { validity, fields } => {
                let children = struct_scan_children(state, fields.len());
                let states = &mut state.child_states;
                if let Some(validity_state) = states.first_mut() {
                    init(validity, validity_state, row);
                }
                for child in children.iter().filter(|child| child.should_scan) {
                    if let (Some(field), Some(field_state)) =
                        (fields.get(child.field), states.get_mut(child.state))
                    {
                        init(field, field_state, row);
                    }
                }
            }
            ColumnKind::Variant { .. } => {
                let mut child_states = states.iter_mut();
                self.for_each_child(|child| {
                    if let Some(child_state) = child_states.next() {
                        init(child, child_state, row);
                    }
                });
            }
        }
    }

    /// Number of rows of vector `vector_index` (`GetVectorCount`).
    pub fn vector_count(&self, vector_index: usize) -> usize {
        let start = vector_index as u64 * VECTOR_SIZE;
        self.count().saturating_sub(start).min(VECTOR_SIZE) as usize
    }

    /// Reads `count` rows of this column's own segments into `result` at `result_offset`
    /// (`ScanVector` without updates).
    fn scan_segments(
        &self,
        state: &mut ColumnScanState,
        result: &mut Vector,
        count: usize,
        result_offset: usize,
    ) -> Result<usize> {
        self.scan_selected_segments(state, result, count, result_offset, None)
    }

    /// Selected positions refer to the entire vector. Advance through
    /// every segment in the scan range, including those with no matches.
    fn scan_selected_segments(
        &self,
        state: &mut ColumnScanState,
        result: &mut Vector,
        count: usize,
        result_offset: usize,
        selection: Option<&[u32]>,
    ) -> Result<usize> {
        let mut remaining = count;
        while remaining > 0 {
            let Some((index, node)) = state.current.clone() else {
                break;
            };
            let segment_end = node.row_end();
            if state.offset_in_column >= segment_end {
                let Some(next) = self.segments.get(index + 1) else {
                    break;
                };
                state.current = Some((index + 1, next));
                state.segment_state = None;
                state.segment_checked = false;
                continue;
            }
            if state.segment_state.is_none() {
                state.segment_state = Some(node.node.init_scan()?);
            }
            let scan_count = remaining.min((segment_end - state.offset_in_column) as usize);
            let segment_state = state
                .segment_state
                .as_mut()
                .ok_or_else(|| Error::internal("segment scan state missing"))?;
            let segment_row = state.offset_in_column - node.row_start;
            let target_offset = result_offset + count - remaining;
            if state.force_fetch_row {
                // `ScanVector` under `force_fetch_row`: every row through `FetchRow`.
                for row in 0..scan_count {
                    node.node
                        .fetch_row(segment_row + row as u64, result, target_offset + row)?;
                }
            } else {
                let selected = selection.map(|rows| {
                    let begin = rows.partition_point(|&row| (row as usize) < target_offset);
                    let end = rows.partition_point(|&row| (row as usize) < target_offset + scan_count);
                    &rows[begin..end]
                });
                let done = match (selected, &mut *segment_state) {
                    (Some(rows), SegmentScanState::Pinned(buffer)) => {
                        crate::compression::uncompressed::select_strings(
                            &node.node,
                            buffer,
                            segment_row as usize,
                            result,
                            target_offset,
                            rows,
                        )?;
                        true
                    }
                    (Some(rows), SegmentScanState::Compressed(scan)) => {
                        let rows: Vec<u32> = rows.iter().map(|&row| row - target_offset as u32).collect();
                        scan.select_part(
                            &node.node,
                            segment_row as usize,
                            scan_count,
                            result,
                            target_offset,
                            &rows,
                        )?
                    }
                    _ => false,
                };
                if !done {
                    node.node
                        .scan(segment_state, segment_row, scan_count, result, target_offset)?;
                }
            }
            state.offset_in_column += scan_count as u64;
            remaining -= scan_count;
        }
        Ok(count - remaining)
    }

    /// Prepares `result` for scanning `count` rows into it.
    fn prepare_result(result: &mut Vector, count: usize) {
        let capacity = count.max(STANDARD_VECTOR_SIZE);
        if result.kind() != VectorKind::Flat || result.row_capacity() < capacity {
            *result = Vector::flat_for_overwrite(result.logical_type().clone(), capacity);
        } else {
            result.reset_flat(capacity);
        }
    }

    /// Scans vector `vector_index` (`count` rows) of the column with the updates visible to
    /// `transaction` into `result` (`ColumnData::Scan`).
    pub fn scan(
        &self,
        transaction: TransactionData,
        vector_index: usize,
        state: &mut ColumnScanState,
        result: &mut Vector,
        count: usize,
    ) -> Result<usize> {
        if let Some(dictionary) = self.scan_dictionary_vector(state, count)? {
            *result = dictionary;
            return Ok(count);
        }
        if let Some(constant) = self.scan_constant_vector(state, count)? {
            *result = constant;
            return Ok(count);
        }
        Self::prepare_result(result, count);
        self.scan_into(Some((transaction, vector_index)), state, result, count, 0)
    }

    /// Scans `count` rows without merging updates into `result` at `result_offset`
    /// (`ScanCount`).
    pub fn scan_count(
        &self,
        state: &mut ColumnScanState,
        result: &mut Vector,
        count: usize,
        result_offset: usize,
    ) -> Result<usize> {
        if result_offset == 0 {
            Self::prepare_result(result, count);
        }
        self.scan_into(None, state, result, count, result_offset)
    }

    /// Scans committed data (newest values of updates included) of rows
    /// `offset..offset + count` of the column into `result` (`ScanCommittedRange`).
    pub fn scan_committed_range(&self, offset: u64, count: usize, result: &mut Vector) -> Result<usize> {
        let mut state = ColumnScanState::for_type(&self.ty);
        self.initialize_scan_with_offset(&mut state, offset)?;
        Self::prepare_result(result, count);
        let scanned = self.scan_into(None, &mut state, result, count, 0)?;
        self.merge_committed_updates(offset, count, result)?;
        Ok(scanned)
    }

    /// Scans the next `count` rows (`offset..offset + count`) of the column for a checkpoint
    /// (`CheckpointScan`): the data with its validity and committed updates for standard
    /// and validity columns, the raw end offsets for LIST columns. `state` must be
    /// positioned at `offset` and moves along.
    pub(crate) fn checkpoint_scan(
        &self,
        state: &mut ColumnScanState,
        offset: u64,
        count: usize,
        result: &mut Vector,
    ) -> Result<usize> {
        Self::prepare_result(result, count);
        if matches!(self.kind, ColumnKind::List { .. }) {
            return self.scan_segments(state, result, count, 0);
        }
        let scanned = self.scan_into(None, state, result, count, 0)?;
        self.merge_committed_updates(offset, count, result)?;
        Ok(scanned)
    }

    fn merge_committed_updates(&self, offset: u64, count: usize, result: &mut Vector) -> Result<()> {
        if let Some(updates) = self.update_segment() {
            updates.fetch_committed_range(offset, count as u64, result)?;
        }
        match &self.kind {
            ColumnKind::Standard { validity } => validity.merge_committed_updates(offset, count, result)?,
            ColumnKind::Struct { validity, fields } => {
                validity.merge_committed_updates(offset, count, result)?;
                if let Some(children) = result.struct_children_mut() {
                    for (field, child) in fields.iter().zip(children.iter_mut()) {
                        field.merge_committed_updates(offset, count, child)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The shared scan routine. `updates` is the transaction and vector index whose
    /// updates are merged (top-level and struct-field scans); `None` scans raw data.
    fn scan_into(
        &self,
        updates: Option<(TransactionData, usize)>,
        state: &mut ColumnScanState,
        result: &mut Vector,
        count: usize,
        result_offset: usize,
    ) -> Result<usize> {
        match &self.kind {
            ColumnKind::Validity => {
                let scanned = self.scan_segments(state, result, count, result_offset)?;
                if let Some((transaction, vector_index)) = updates {
                    self.fetch_updates(transaction, vector_index, state.update_scan_type, result)?;
                }
                Ok(scanned)
            }
            ColumnKind::Standard { validity } => {
                let scanned = self.scan_segments(state, result, count, result_offset)?;
                if let Some((transaction, vector_index)) = updates {
                    self.fetch_updates(transaction, vector_index, state.update_scan_type, result)?;
                }
                if let Some(validity_state) = state.child_states.first_mut() {
                    validity_state.update_scan_type = state.update_scan_type;
                    validity.scan_into(updates, validity_state, result, count, result_offset)?;
                }
                Ok(scanned)
            }
            ColumnKind::List { validity, child } => {
                if result_offset > 0 {
                    return Err(Error::internal(
                        "ListColumnData::ScanCount not supported with result_offset > 0",
                    ));
                }
                self.scan_list(validity, child, state, result, count)
            }
            ColumnKind::Struct { validity, fields } => {
                // `StructColumnData::Scan` / `ScanCount`.
                let children = struct_scan_children(state, fields.len());
                let mut scanned = count;
                if !state.storage_index.pushdown_extract {
                    // The struct itself: its validity.
                    let validity_state = state
                        .child_states
                        .first_mut()
                        .ok_or_else(|| Error::internal("struct scan state without children"))?;
                    scanned = validity.scan_into(updates, validity_state, result, count, result_offset)?;
                }
                for child in children {
                    let target = match child.vector {
                        // A pushdown extract: the field is the result.
                        None => &mut *result,
                        Some(index) => result
                            .struct_children_mut()
                            .and_then(|vectors| vectors.get_mut(index))
                            .ok_or_else(|| Error::internal("struct scan into a non-struct vector"))?,
                    };
                    if !child.should_scan {
                        // A field the scan does not read is NULL.
                        if result_offset == 0 {
                            *target = Vector::constant_null(target.logical_type().clone());
                        } else {
                            for row in 0..count {
                                target.set_null(result_offset + row);
                            }
                        }
                        continue;
                    }
                    let field = fields
                        .get(child.field)
                        .ok_or_else(|| Error::internal("struct scan of a field out of range"))?;
                    let field_state = state
                        .child_states
                        .get_mut(child.state)
                        .ok_or_else(|| Error::internal("struct scan state without its field"))?;
                    scanned = match &state.pushed_down_cast {
                        Some(cast) => cast.scan_into(target, count, result_offset, |input, offset| {
                            field.scan_into(updates, field_state, input, count, offset)
                        })?,
                        None => field.scan_into(updates, field_state, target, count, result_offset)?,
                    };
                }
                state.offset_in_column += count as u64;
                Ok(scanned)
            }
            ColumnKind::Geometry { base, storage } => {
                // `GeoColumnData::Scan` / `ScanCount`: scan the base layout, then rebuild
                // the WKB (`Reassemble`).
                let base_state = state
                    .child_states
                    .first_mut()
                    .ok_or_else(|| Error::internal("geometry scan state without its base"))?;
                let mut layout = Vector::flat(base.ty.clone(), count.max(1));
                let scanned = base.scan_into(None, base_state, &mut layout, count, 0)?;
                geometry::from_vectorized(&layout, result, scanned, *storage, result_offset)?;
                state.offset_in_column += scanned as u64;
                Ok(scanned)
            }
            ColumnKind::Variant { .. } if state.storage_index.pushdown_extract => {
                self.scan_variant_extract(updates, state, result, count, result_offset)
            }
            ColumnKind::Variant { .. } => {
                self.scan_variant_values(updates, state, result, count, result_offset)
            }
            ColumnKind::Array { validity, child } => {
                let [validity_state, child_state, ..] = state.child_states.as_mut_slice() else {
                    return Err(Error::internal("array scan state without children"));
                };
                let scanned = validity.scan_into(None, validity_state, result, count, result_offset)?;
                let array_size = self.array_size() as usize;
                let child_vector = result
                    .array_child_mut()
                    .ok_or_else(|| Error::internal("array scan into a non-array vector"))?;
                let child_rows = (result_offset + count) * array_size;
                if child_vector.row_capacity() < child_rows {
                    child_vector.resize(child_rows);
                }
                child.scan_into(
                    None,
                    child_state,
                    child_vector,
                    count * array_size,
                    result_offset * array_size,
                )?;
                state.offset_in_column += count as u64;
                Ok(scanned)
            }
        }
    }

    /// Scans the values of a VARIANT column (DuckDB's `VariantColumnData::Scan`): the
    /// unshredded STRUCT has the VARIANT layout; a shredded row group's values are put back
    /// together (`UnshredVariantData`).
    fn scan_variant_values(
        &self,
        updates: Option<(TransactionData, usize)>,
        state: &mut ColumnScanState,
        result: &mut Vector,
        count: usize,
        result_offset: usize,
    ) -> Result<usize> {
        let ColumnKind::Variant {
            validity,
            unshredded,
            shredded,
        } = &self.kind
        else {
            return Err(Error::internal("variant scan of a non-VARIANT column"));
        };
        let [validity_state, unshredded_state, shredded_states @ ..] = state.child_states.as_mut_slice()
        else {
            return Err(Error::internal("variant scan state without children"));
        };
        let Some(shredded) = shredded else {
            // The values are in the unshredded STRUCT, which has the VARIANT layout.
            let scanned = validity.scan_into(updates, validity_state, result, count, result_offset)?;
            unshredded.scan_into(None, unshredded_state, result, count, result_offset)?;
            state.offset_in_column += count as u64;
            return Ok(scanned);
        };
        let shredded_state = shredded_states
            .first_mut()
            .ok_or_else(|| Error::internal("variant scan state without its shredded column"))?;
        // `UnshredVariantData` of both sub-columns; the validity is that of the
        // unshredded values.
        let mut unshredded_values = Vector::flat(unshredded.ty.clone(), count.max(1));
        unshredded.scan_into(None, unshredded_state, &mut unshredded_values, count, 0)?;
        let mut shredded_values = Vector::flat(shredded.ty.clone(), count.max(1));
        shredded.scan_into(None, shredded_state, &mut shredded_values, count, 0)?;
        let mut validity_values = Vector::flat(LogicalType::BOOLEAN, count.max(1));
        let scanned = validity.scan_into(updates, validity_state, &mut validity_values, count, 0)?;
        let values =
            super::variant_column_data::from_shredded_columns(unshredded_values, shredded_values, scanned)?;
        if result_offset == 0 {
            *result = values;
        } else {
            copy_rows(&values, 0, scanned, result, result_offset)?;
        }
        state.offset_in_column += count as u64;
        Ok(scanned)
    }

    /// A scan of a VARIANT column with an extract pushed into it (the pushdown part of
    /// DuckDB's `VariantColumnData::ScanWithCallback`): the shredded field itself when the
    /// row group shreds it fully, else the values put back together, extracted and cast.
    fn scan_variant_extract(
        &self,
        updates: Option<(TransactionData, usize)>,
        state: &mut ColumnScanState,
        result: &mut Vector,
        count: usize,
        result_offset: usize,
    ) -> Result<usize> {
        let ColumnKind::Variant { shredded, .. } = &self.kind else {
            return Err(Error::internal("variant extract scan of a non-VARIANT column"));
        };
        if let Some(shredded) = shredded
            && let Some(shredded_state) = state.child_states.get_mut(2)
            && shredded_state.storage_index.pushdown_extract
        {
            // `CreateScanStates` found the field fully shredded in this row group: a
            // pushed-down `struct_extract` of the shredded data reads it, cast if a cast was
            // pushed down, else as its shredded type, which becomes VARIANTs.
            let field_type = shredded_state.storage_index.scan_type().clone();
            if result.logical_type().id() != LogicalTypeId::Variant
                || field_type.id() == LogicalTypeId::Variant
            {
                let scanned = shredded.scan_into(None, shredded_state, result, count, result_offset)?;
                state.offset_in_column += count as u64;
                return Ok(scanned);
            }
            let mut values = Vector::flat(field_type, count.max(1));
            let scanned = shredded.scan_into(None, shredded_state, &mut values, count, 0)?;
            let variants = super::variant_column_data::primitive_to_variant(&values, scanned, &self.ty)?;
            if result_offset == 0 {
                *result = variants;
            } else {
                copy_rows(&variants, 0, scanned, result, result_offset)?;
            }
            state.offset_in_column += count as u64;
            return Ok(scanned);
        }
        // Fall back to the VARIANT values (`UnshredVariantData`), extracted.
        let mut values = Vector::flat(self.ty.clone(), count.max(1));
        let scanned = self.scan_variant_values(updates, state, &mut values, count, 0)?;
        let mut path = Vec::new();
        let mut element = state.storage_index.children.first();
        while let Some(current) = element {
            path.push(current.field_name());
            element = current.children.first();
        }
        let extracted = super::variant_column_data::extract_path(&values, &path, scanned)?;
        match &state.pushed_down_cast {
            Some(cast) => {
                cast.scan_into(result, scanned, result_offset, |input, _| {
                    *input = extracted;
                    Ok(scanned)
                })?;
            }
            None if result_offset == 0 => *result = extracted,
            None => {
                copy_rows(&extracted, 0, scanned, result, result_offset)?;
            }
        }
        Ok(scanned)
    }

    fn scan_list(
        &self,
        validity: &Self,
        child: &Self,
        state: &mut ColumnScanState,
        result: &mut Vector,
        count: usize,
    ) -> Result<usize> {
        if count == 0 {
            return Ok(0);
        }
        let mut offsets = Vector::flat(LogicalType::UBIGINT, count);
        let scanned = self.scan_segments(state, &mut offsets, count, 0)?;
        let [validity_state, child_state, ..] = state.child_states.as_mut_slice() else {
            return Err(Error::internal("list scan state without children"));
        };
        validity.scan_into(None, validity_state, result, scanned, 0)?;
        let ends = offsets.values::<u64>();
        let base = state.last_offset;
        let child_max = child.count();
        let mut previous = base;
        let mut current = 0u64;
        {
            let entries = result.values_mut::<ListEntry>();
            for (entry, &end) in entries.iter_mut().zip(&ends[..scanned]) {
                let length = list_length(previous, end, child_max)?;
                *entry = ListEntry {
                    offset: current,
                    length,
                };
                current += length;
                previous = end;
            }
        }
        let last = previous;
        let child_count = current as usize;
        let child_type = child.logical_type().clone();
        let mut child_vector = Vector::flat(child_type, child_count.max(1));
        if child_count > 0 {
            child.scan_into(None, child_state, &mut child_vector, child_count, 0)?;
        }
        result.set_list_child(child_vector, child_count);
        state.last_offset = last;
        Ok(scanned)
    }

    /// Merges the updates visible to `transaction` into vector `vector_index` of the scan
    /// (`FetchUpdates`).
    fn fetch_updates(
        &self,
        transaction: TransactionData,
        vector_index: usize,
        update_type: UpdateScanType,
        result: &mut Vector,
    ) -> Result<()> {
        let Some(updates) = self.update_segment() else {
            return Ok(());
        };
        if update_type == UpdateScanType::DisallowUpdates && updates.has_uncommitted_updates(vector_index) {
            return Err(Error::new(
                roastedduck_common::ErrorKind::Transaction,
                "Cannot create index with outstanding updates",
            ));
        }
        updates.fetch_updates(transaction, vector_index, result)?;
        Ok(())
    }

    /// Advances the scan by `count` rows (`Skip`).
    pub fn skip(&self, state: &mut ColumnScanState, count: u64) -> Result<()> {
        match &self.kind {
            ColumnKind::List { validity, child } => {
                if let Some(validity_state) = state.child_states.first_mut() {
                    validity.skip(validity_state, count)?;
                }
                if count == 0 {
                    return Ok(());
                }
                let mut offsets = Vector::flat(LogicalType::UBIGINT, count as usize);
                let scanned = self.scan_segments(state, &mut offsets, count as usize, 0)?;
                if scanned == 0 {
                    return Ok(());
                }
                let last = offsets.values::<u64>()[scanned - 1];
                let child_count = list_length(state.last_offset, last, child.count())?;
                if child_count == 0 {
                    return Ok(());
                }
                state.last_offset = last;
                if let Some(child_state) = state.child_states.get_mut(1) {
                    child.skip(child_state, child_count)?;
                }
                Ok(())
            }
            ColumnKind::Array { validity, child } => {
                state.offset_in_column += count;
                if let [validity_state, child_state, ..] = state.child_states.as_mut_slice() {
                    validity.skip(validity_state, count)?;
                    child.skip(child_state, count * self.array_size())?;
                }
                Ok(())
            }
            ColumnKind::Struct { validity, fields } => {
                state.offset_in_column += count;
                let children = struct_scan_children(state, fields.len());
                if let Some(validity_state) = state.child_states.first_mut() {
                    validity.skip(validity_state, count)?;
                }
                for child in children.iter().filter(|child| child.should_scan) {
                    if let (Some(field), Some(field_state)) =
                        (fields.get(child.field), state.child_states.get_mut(child.state))
                    {
                        field.skip(field_state, count)?;
                    }
                }
                Ok(())
            }
            ColumnKind::Geometry { base, .. } => {
                state.offset_in_column += count;
                if let Some(base_state) = state.child_states.first_mut() {
                    base.skip(base_state, count)?;
                }
                Ok(())
            }
            ColumnKind::Variant { .. } => {
                state.offset_in_column += count;
                let mut child_states = state.child_states.iter_mut();
                let mut result = Ok(());
                self.for_each_child(|child| {
                    if let Some(child_state) = child_states.next()
                        && result.is_ok()
                    {
                        result = child.skip(child_state, count);
                    }
                });
                result
            }
            ColumnKind::Validity | ColumnKind::Standard { .. } => {
                self.next_segment_position(state, count);
                if let (ColumnKind::Standard { validity }, Some(validity_state)) =
                    (&self.kind, state.child_states.first_mut())
                {
                    validity.skip(validity_state, count)?;
                }
                Ok(())
            }
        }
    }

    /// Moves `state` forward by `count` rows of this column's own segments without reading
    /// them (`ColumnScanState::NextInternal`): segments passed over are left, so the
    /// segment reached is not loaded unless it is scanned, and its zone map is checked
    /// again.
    fn next_segment_position(&self, state: &mut ColumnScanState, count: u64) {
        state.offset_in_column += count;
        while let Some((index, node)) = &state.current {
            if state.offset_in_column < node.row_end() {
                break;
            }
            let index = *index + 1;
            let Some(next) = self.segments.get(index) else {
                break;
            };
            state.current = Some((index, next));
            state.segment_state = None;
            state.segment_checked = false;
        }
    }

    /// Scans the vector and keeps only the rows of `sel` (`Select`).
    pub fn select(
        &self,
        transaction: TransactionData,
        vector_index: usize,
        state: &mut ColumnScanState,
        result: &mut Vector,
        sel: &SelectionVector,
    ) -> Result<()> {
        let count = self.vector_count(vector_index);
        if sel.len() < count
            && (self.select_arrays(state, count, result, sel)?
                || self.codec_select(state, count, result, sel)?)
        {
            return Ok(());
        }
        self.scan(transaction, vector_index, state, result, count)?;
        *result = result.slice(sel);
        Ok(())
    }

    /// Codec selection for a plain column without updates. A vector can
    /// span multiple string segments, with a separate validity scan.
    fn codec_select(
        &self,
        state: &mut ColumnScanState,
        count: usize,
        result: &mut Vector,
        sel: &SelectionVector,
    ) -> Result<bool> {
        if let Some(node) = self.whole_vector_segment(state, count)? {
            let start = (state.offset_in_column - node.row_start) as usize;
            let Some(SegmentScanState::Compressed(scan)) = &mut state.segment_state else {
                return Ok(false);
            };
            Self::prepare_result(result, count);
            if !scan.select(&node.node, start, count, result, sel.as_slice())? {
                return Ok(false);
            }
            state.offset_in_column += count as u64;
        } else if self.ty.physical_type() == PhysicalType::Varchar
            && let ColumnKind::Standard { validity } = &self.kind
            && !state.force_fetch_row
            && !self.has_updates()
            && !validity.has_updates()
            && sel.as_slice().is_sorted()
        {
            // Uncompressed strings need a separate overflow buffer for
            // each large value. Only pin the strings selected by the filter.
            Self::prepare_result(result, count);
            // The sparse vector can reuse a previous scan's storage. Its
            // unselected slots must not retain strings from released pins.
            result.values_mut::<roastedduck_types::StringT>()[..count]
                .fill(roastedduck_types::StringT::default());
            self.scan_selected_segments(state, result, count, 0, Some(sel.as_slice()))?;
        } else {
            return Ok(false);
        }
        if let (ColumnKind::Standard { validity }, Some(validity_state)) =
            (&self.kind, state.child_states.first_mut())
        {
            validity.scan_into(None, validity_state, result, count, 0)?;
        }
        *result = result.slice(sel);
        Ok(true)
    }

    /// Scans the vector and keeps the rows of `sel` that pass `filter` (`Filter`). With
    /// `all_rows`, every row is selected and `sel` is empty; it receives the rows that
    /// pass. `max_count` is the scan's row limit, which can precede concurrently
    /// appended rows in the last vector.
    #[allow(clippy::too_many_arguments)]
    pub fn filter(
        &self,
        transaction: TransactionData,
        vector_index: usize,
        max_count: usize,
        state: &mut ColumnScanState,
        result: &mut Vector,
        sel: &mut Vec<u32>,
        all_rows: bool,
        filter: &TableFilter,
        needs_values: bool,
    ) -> Result<()> {
        let count = max_count.min(self.vector_count(vector_index));
        let all_rows = all_rows || sel.len() == count;
        if let Some(node) = self.codec_filter_segment(state, count, filter)? {
            let start = (state.offset_in_column - node.row_start) as usize;
            let Some(SegmentScanState::Compressed(scan)) = &mut state.segment_state else {
                return Err(Error::internal("compressed segment without its scan state"));
            };
            if scan.never_matches(&node.node, filter)? {
                // No row of the segment passes: skip the vector without decoding it.
                sel.clear();
                return self.skip(state, count as u64);
            }
            Self::prepare_result(result, count);
            let as_dictionary = needs_values
                && count == STANDARD_VECTOR_SIZE
                && scan.has_dictionary()
                && self.validity_is_in_data(&state.child_states, count);
            if scan.filter(
                &node.node,
                start,
                count,
                result,
                sel,
                all_rows,
                filter,
                needs_values && !as_dictionary,
            )? {
                state.offset_in_column += count as u64;
                if as_dictionary {
                    if !sel.is_empty()
                        && let Some(dictionary) = scan.scan_dictionary(&node.node, start, count)?
                    {
                        *result = dictionary;
                    }
                    if let (ColumnKind::Standard { validity }, Some(validity_state)) =
                        (&self.kind, state.child_states.first_mut())
                    {
                        validity.skip(validity_state, count as u64)?;
                    }
                    return Ok(());
                }
                if let (ColumnKind::Standard { validity }, Some(validity_state)) =
                    (&self.kind, state.child_states.first_mut())
                {
                    validity.scan_into(None, validity_state, result, count, 0)?;
                    let mask = result.validity();
                    if !mask.is_all_valid() {
                        sel.retain(|&row| mask.is_valid(row as usize));
                    }
                }
                return Ok(());
            }
        }
        self.scan(transaction, vector_index, state, result, count)?;
        if all_rows && sel.len() != count {
            sel.clear();
            sel.extend(0..count as u32);
        }
        filter.select(result, count, sel)
    }

    /// The compressed segment holding all of the next `count` rows, with its scan state
    /// ready, if its codec may evaluate `filter` itself (DuckDB's compressed `Filter`, e.g.
    /// RLE's matching runs): plain columns without updates and filters that reject NULLs.
    fn codec_filter_segment(
        &self,
        state: &mut ColumnScanState,
        count: usize,
        filter: &TableFilter,
    ) -> Result<Option<SegmentNode<ColumnSegment>>> {
        if !filter.is_static_value_filter() {
            return Ok(None);
        }
        self.whole_vector_segment(state, count)
    }

    /// The compressed segment holding all of the next `count` rows of a plain column
    /// without updates, with its scan state ready (DuckDB's `GetVectorScanType` returning
    /// `SCAN_ENTIRE_VECTOR`).
    fn whole_vector_segment(
        &self,
        state: &mut ColumnScanState,
        count: usize,
    ) -> Result<Option<SegmentNode<ColumnSegment>>> {
        let ColumnKind::Standard { validity } = &self.kind else {
            return Ok(None);
        };
        // `force_fetch_row` reads every row through `FetchRow` (`StandardColumnData::Filter`
        // and `Select` fall back to the generic paths, whose vector scans fetch row by row).
        if state.force_fetch_row || self.has_updates() || validity.has_updates() {
            return Ok(None);
        }
        while let Some((index, node)) = &state.current {
            if state.offset_in_column < node.row_end() {
                break;
            }
            let Some(next) = self.segments.get(index + 1) else {
                return Ok(None);
            };
            state.current = Some((index + 1, next));
            state.segment_state = None;
            state.segment_checked = false;
        }
        let Some((_, node)) = state.current.clone() else {
            return Ok(None);
        };
        if state.offset_in_column < node.row_start || state.offset_in_column + count as u64 > node.row_end() {
            return Ok(None);
        }
        if state.segment_state.is_none() {
            state.segment_state = Some(node.node.init_scan()?);
        }
        Ok(matches!(state.segment_state, Some(SegmentScanState::Compressed(_))).then_some(node))
    }

    /// Scans the next `count` (a whole vector) rows as a dictionary vector over the
    /// segment's dictionary when the codec has one that also tells which rows are NULL
    /// (DuckDB's `ScanToDictionaryVector`; DuckDB flattens it again when the validity has
    /// NULLs).
    fn scan_dictionary_vector(&self, state: &mut ColumnScanState, count: usize) -> Result<Option<Vector>> {
        if count != STANDARD_VECTOR_SIZE || self.ty.physical_type() != PhysicalType::Varchar {
            return Ok(None);
        }
        let ColumnKind::Standard { validity } = &self.kind else {
            return Ok(None);
        };
        let Some(node) = self.whole_vector_segment(state, count)? else {
            return Ok(None);
        };
        if !self.validity_is_in_data(&state.child_states, count) {
            return Ok(None);
        }
        let start = (state.offset_in_column - node.row_start) as usize;
        let Some(SegmentScanState::Compressed(scan)) = &mut state.segment_state else {
            return Ok(None);
        };
        let Some(vector) = scan.scan_dictionary(&node.node, start, count)? else {
            return Ok(None);
        };
        state.offset_in_column += count as u64;
        if let Some(validity_state) = state.child_states.first_mut() {
            validity.skip(validity_state, count as u64)?;
        }
        Ok(Some(vector))
    }

    /// Scans the next `count` (a whole vector) rows as a constant vector when the codec
    /// stores them as one value and they have no NULLs (DuckDB's RLE `RLEScanConstant`).
    fn scan_constant_vector(&self, state: &mut ColumnScanState, count: usize) -> Result<Option<Vector>> {
        if count != STANDARD_VECTOR_SIZE {
            return Ok(None);
        }
        let ColumnKind::Standard { validity } = &self.kind else {
            return Ok(None);
        };
        let Some(node) = self.whole_vector_segment(state, count)? else {
            return Ok(None);
        };
        if node.node.compression() != crate::compression::CompressionType::Rle {
            return Ok(None);
        }
        let Some(validity_state) = state.child_states.first_mut() else {
            return Ok(None);
        };
        if !validity.range_has_no_nulls(validity_state, count) {
            return Ok(None);
        }
        let start = (state.offset_in_column - node.row_start) as usize;
        let Some(SegmentScanState::Compressed(scan)) = &mut state.segment_state else {
            return Ok(None);
        };
        let Some(vector) = scan.scan_constant(&node.node, start, count)? else {
            return Ok(None);
        };
        state.offset_in_column += count as u64;
        validity.skip(validity_state, count as u64)?;
        Ok(Some(vector))
    }

    /// Whether the data segments of a plain column alone tell which of the next `count` rows
    /// are NULL: none is, or the codec stores the NULLs itself and the validity column is
    /// empty (DuckDB's `CompressionValidity::NO_VALIDITY_REQUIRED`).
    fn validity_is_in_data(&self, child_states: &[ColumnScanState], count: usize) -> bool {
        let (ColumnKind::Standard { validity }, Some(state)) = (&self.kind, child_states.first()) else {
            return false;
        };
        validity.range_has_no_nulls(state, count)
            || validity
                .segments
                .find(state.offset_in_column)
                .is_some_and(|(_, node)| {
                    state.offset_in_column + count as u64 <= node.row_end()
                        && node.node.compression() == crate::compression::CompressionType::Empty
                })
    }

    /// Whether the statistics of the (validity) segment holding the next `count` rows
    /// show that they have no NULLs.
    fn range_has_no_nulls(&self, state: &ColumnScanState, count: usize) -> bool {
        self.segments
            .find(state.offset_in_column)
            .is_some_and(|(_, node)| {
                state.offset_in_column + count as u64 <= node.row_end()
                    && !node.node.statistics().can_have_null()
            })
    }

    // ----------------------------------------------------------------------------------
    // Appends
    // ----------------------------------------------------------------------------------

    /// Adds a fresh transient segment starting at row `start_row` after `previous`, the
    /// column's last segment (`AppendTransientSegment`). The first transient segment of a
    /// column (none before it, or a persistent one) has `initial_column_segment_size` bytes,
    /// each next one twice its predecessor's, up to a block; sizes from 1 KiB on are a power
    /// of two less the block header, so that segments group into temporary blocks.
    fn append_transient_segment(
        &self,
        start_row: u64,
        previous: Option<&ColumnSegment>,
        transient: Option<&SharedSuballocation>,
    ) -> Result<SegmentNode<ColumnSegment>> {
        let block_manager = self.io.block_manager();
        let block_size = block_manager.block_size();
        let type_size = match self.ty.physical_type() {
            PhysicalType::Bit | PhysicalType::Bool => 1,
            other => other.size(),
        };
        let initial_bytes =
            usize::try_from(self.io.buffer_manager().initial_column_segment_size()).unwrap_or(usize::MAX);
        let mut segment_size = match previous {
            Some(previous) if previous.segment_type() != super::column_segment::SegmentType::Persistent => {
                previous.segment_size().saturating_mul(2)
            }
            _ => type_size.max(initial_bytes),
        };
        // Validity segments hold whole vectors of rows.
        if self.ty.physical_type() == PhysicalType::Bit {
            segment_size = segment_size.max(STANDARD_VECTOR_SIZE / 8);
        }
        if segment_size >= 1024 {
            segment_size = segment_size
                .checked_next_power_of_two()
                .unwrap_or(usize::MAX)
                .saturating_sub(block_manager.block_header_size());
        }
        let segment_size = segment_size.min(block_size);
        let first_transient = previous
            .is_none_or(|previous| previous.segment_type() == super::column_segment::SegmentType::Persistent);
        // A column's first segments stay apart (tiny tables allocate no shared block) until
        // a column of the row group grew and created the shared block.
        let shared = transient
            .filter(|_| segment_size < block_size)
            .and_then(|transient| {
                let block = transient.lock().unwrap_or_else(PoisonError::into_inner);
                (!first_transient || block.has_block()).then_some(block)
            });
        let segment = match shared {
            Some(mut block) => block.create_transient_segment(
                self.io.buffer_manager(),
                block_manager.as_ref(),
                self.ty.clone(),
                segment_size,
            )?,
            None => ColumnSegment::create_transient(
                self.io.buffer_manager(),
                block_manager.as_ref(),
                self.ty.clone(),
                segment_size,
            )?,
        };
        self.allocation_size
            .fetch_add(segment_size as u64, Ordering::Relaxed);
        let node = Arc::new(segment);
        self.segments.push(start_row, Arc::clone(&node));
        Ok(SegmentNode {
            row_start: start_row,
            node,
        })
    }

    /// A column of type `ty` whose segments are stored in the database file
    /// (`ColumnData::Deserialize` + `InitializeColumn`).
    pub fn from_persistent(
        io: Arc<TableIoManager>,
        column_index: usize,
        ty: LogicalType,
        data: &crate::checkpoint::pointers::PersistentColumnData,
    ) -> Result<Self> {
        Self::from_stored(io, column_index, ty, data, StoredBlocks::File)
    }

    /// A column of type `ty` whose segments an optimistic write placed in `blocks`, some
    /// of which are not written yet.
    pub(crate) fn from_optimistic_write(
        io: Arc<TableIoManager>,
        column_index: usize,
        ty: LogicalType,
        data: &crate::checkpoint::pointers::PersistentColumnData,
        blocks: &AppendBlocks,
    ) -> Result<Self> {
        Self::from_stored(io, column_index, ty, data, StoredBlocks::Optimistic(blocks))
    }

    /// A column of type `ty` whose segments an in-memory checkpoint wrote to `blocks`.
    pub(crate) fn from_in_memory_checkpoint(
        io: Arc<TableIoManager>,
        column_index: usize,
        ty: LogicalType,
        data: &crate::checkpoint::pointers::PersistentColumnData,
        blocks: &InMemoryBlocks,
    ) -> Result<Self> {
        Self::from_stored(io, column_index, ty, data, StoredBlocks::InMemory(blocks))
    }

    /// A column made of the segments `data` describes, whose blocks are in `blocks`.
    fn from_stored(
        io: Arc<TableIoManager>,
        column_index: usize,
        ty: LogicalType,
        data: &crate::checkpoint::pointers::PersistentColumnData,
        blocks: StoredBlocks<'_>,
    ) -> Result<Self> {
        let column = Self::create(io, column_index, ty, ColumnDataType::MainTable, false, Some(data));
        let mut stats = BaseStatistics::create_empty(column.ty.clone());
        column.initialize_persistent(data, &mut stats, blocks)?;
        if let Some(own) = &column.stats {
            *own.lock().unwrap_or_else(PoisonError::into_inner) = stats;
        }
        Ok(column)
    }

    /// Creates the segments of `data` and of the children (`InitializeColumn`): persistent
    /// ones, or with `blocks` those of an in-memory checkpoint; their statistics are merged
    /// into `stats`.
    fn initialize_persistent(
        &self,
        data: &crate::checkpoint::pointers::PersistentColumnData,
        stats: &mut BaseStatistics,
        blocks: StoredBlocks<'_>,
    ) -> Result<()> {
        if let ColumnKind::Geometry { base, storage } = &self.kind {
            // `GeoColumnData::InitializeColumn`: the base column holds the stored data;
            // its statistics are interpreted as geometry statistics.
            let mut layout_stats = BaseStatistics::create_empty(base.ty.clone());
            base.initialize_persistent(data, &mut layout_stats, blocks)?;
            self.count.store(base.count(), Ordering::Release);
            super::geo_column_data::interpret_layout_statistics(&layout_stats, *storage, stats);
            return Ok(());
        }
        let buffer_manager = self.io.buffer_manager();
        let block_manager = self.io.block_manager();
        let mut count = 0u64;
        for pointer in &data.pointers {
            let mut pending = None;
            let segment = match blocks {
                StoredBlocks::InMemory(blocks) if pointer.block_pointer.is_valid() => {
                    ColumnSegment::create_in_memory(
                        buffer_manager,
                        blocks.block(pointer.block_pointer.block_id)?,
                        pointer.block_pointer.offset as usize,
                        block_manager.block_size(),
                        self.ty.clone(),
                        pointer.tuple_count,
                        pointer.compression,
                        pointer.statistics.clone(),
                        pointer
                            .overflow_blocks
                            .iter()
                            .map(|&block| blocks.block(block))
                            .collect::<Result<_>>()?,
                    )?
                }
                StoredBlocks::Optimistic(blocks)
                    if pointer.block_pointer.is_valid()
                        && blocks.is_provisional(pointer.block_pointer.block_id) =>
                {
                    match blocks.resolve(
                        pointer.block_pointer.block_id,
                        pointer.block_pointer.offset as usize,
                    )? {
                        PendingSegment::Pending { handle, offset } => {
                            let segment = ColumnSegment::create_pending(
                                buffer_manager,
                                block_manager,
                                Arc::clone(&handle),
                                offset,
                                self.ty.clone(),
                                pointer.tuple_count,
                                pointer.compression,
                                pointer.statistics.clone(),
                                pointer.overflow_blocks.clone(),
                            )?
                            .with_byte_size(pointer.byte_size);
                            pending = Some((handle.block_id(), offset));
                            segment
                        }
                        PendingSegment::Written { block_id, offset } => ColumnSegment::create_persistent(
                            buffer_manager,
                            block_manager,
                            block_id,
                            offset,
                            self.ty.clone(),
                            pointer.tuple_count,
                            pointer.compression,
                            pointer.statistics.clone(),
                            pointer.overflow_blocks.clone(),
                        )?
                        .with_byte_size(pointer.byte_size),
                    }
                }
                _ => ColumnSegment::create_persistent(
                    buffer_manager,
                    block_manager,
                    pointer.block_pointer.block_id,
                    pointer.block_pointer.offset as usize,
                    self.ty.clone(),
                    pointer.tuple_count,
                    pointer.compression,
                    pointer.statistics.clone(),
                    pointer.overflow_blocks.clone(),
                )?
                .with_byte_size(pointer.byte_size),
            };
            if self.ty.id() == LogicalTypeId::Validity {
                stats.merge_validity(&pointer.statistics);
            } else {
                stats.merge(&pointer.statistics);
            }
            let segment = Arc::new(segment);
            if let (StoredBlocks::Optimistic(blocks), Some((block, offset))) = (blocks, pending) {
                blocks.register_segment(block, &segment, offset);
            }
            self.segments.push(count, segment);
            count += pointer.tuple_count;
        }
        self.count.store(count, Ordering::Release);
        let child = |index: usize| {
            data.child_columns
                .get(index)
                .ok_or_else(|| Error::internal("persistent column data without its children"))
        };
        match &self.kind {
            ColumnKind::Validity | ColumnKind::Geometry { .. } => {}
            ColumnKind::Standard { validity } => validity.initialize_persistent(child(0)?, stats, blocks)?,
            ColumnKind::List {
                validity,
                child: list_child,
            }
            | ColumnKind::Array {
                validity,
                child: list_child,
            } => {
                validity.initialize_persistent(child(0)?, stats, blocks)?;
                let mut child_stats = BaseStatistics::create_empty(list_child.ty.clone());
                list_child.initialize_persistent(child(1)?, &mut child_stats, blocks)?;
                if let Some(target) = stats.child_mut() {
                    target.merge(&child_stats);
                }
            }
            ColumnKind::Struct { validity, fields } => {
                validity.initialize_persistent(child(0)?, stats, blocks)?;
                for (index, field) in fields.iter().enumerate() {
                    let mut field_stats = BaseStatistics::create_empty(field.ty.clone());
                    field.initialize_persistent(child(index + 1)?, &mut field_stats, blocks)?;
                    if let Some(target) = stats.struct_children_mut().and_then(|c| c.get_mut(index)) {
                        target.merge(&field_stats);
                    }
                }
            }
            ColumnKind::Variant {
                validity,
                unshredded,
                shredded,
            } => {
                // `VariantColumnData::InitializeColumn`.
                validity.initialize_persistent(child(0)?, stats, blocks)?;
                let mut unshredded_stats = BaseStatistics::create_empty(unshredded.ty.clone());
                unshredded.initialize_persistent(child(1)?, &mut unshredded_stats, blocks)?;
                let mut shredded_stats = None;
                if let Some(shredded) = shredded {
                    let mut layout_stats = BaseStatistics::create_empty(shredded.ty.clone());
                    shredded.initialize_persistent(child(2)?, &mut layout_stats, blocks)?;
                    shredded_stats = Some(layout_stats);
                }
                let variant = stats
                    .variant_mut()
                    .ok_or_else(|| Error::internal("VARIANT column without VARIANT statistics"))?;
                variant.unshredded.merge(&unshredded_stats);
                if let Some(layout_stats) = shredded_stats {
                    match &mut variant.shredded {
                        Some(target)
                            if variant.shredding_state
                                == crate::statistics::VariantShreddingState::Shredded =>
                        {
                            target.merge(&layout_stats);
                        }
                        _ => variant.set_shredded_stats(layout_stats),
                    }
                } else if validity.count() > 0 {
                    // 2.0.1 leaves the state uninitialized, and merging these statistics
                    // with those of shredded row groups then ignores this one's values.
                    variant.mark_as_not_shredded();
                }
            }
        }
        // Struct, array and variant columns store no segments of their own: their row
        // count is their validity's (`StructColumnData::InitializeColumn`).
        if let ColumnKind::Struct { validity, .. }
        | ColumnKind::Array { validity, .. }
        | ColumnKind::Variant { validity, .. } = &self.kind
        {
            self.count.store(validity.count(), Ordering::Release);
        }
        Ok(())
    }

    /// A copy of the column's committed data (with committed updates applied) in fresh
    /// transient segments, for writing at a checkpoint (`ColumnData::Checkpoint` re-reads
    /// the column the same way).
    pub fn checkpoint_copy(&self, count: u64) -> Result<Self> {
        let target = Self::new(
            Arc::clone(&self.io),
            self.column_index,
            self.ty.clone(),
            ColumnDataType::CheckpointTarget,
        );
        let mut state = target.initialize_append()?;
        let mut vector = Vector::flat(self.ty.clone(), STANDARD_VECTOR_SIZE);
        let mut offset = 0u64;
        while offset < count {
            let rows = (count - offset).min(VECTOR_SIZE) as usize;
            let scanned = self.scan_committed_range(offset, rows, &mut vector)?;
            target.append(&mut state, &vector, scanned)?;
            offset += rows as u64;
        }
        Ok(target)
    }

    /// Prepares appending to the column (`InitializeAppend`).
    pub fn initialize_append(&self) -> Result<ColumnAppendState> {
        self.initialize_append_in(None)
    }

    /// [`ColumnData::initialize_append`] for an append to a row group, whose small
    /// transient segments come from `transient`.
    pub(crate) fn initialize_append_in(
        &self,
        transient: Option<SharedSuballocation>,
    ) -> Result<ColumnAppendState> {
        if matches!(self.kind, ColumnKind::Geometry { .. }) {
            // Row groups with shredded columns are never appended to
            // (`RowGroupCollection` starts a new row group).
            return Err(Error::internal("appending to a shredded GEOMETRY column"));
        }
        let mut state = ColumnAppendState {
            transient,
            ..ColumnAppendState::default()
        };
        if !matches!(
            self.kind,
            ColumnKind::Struct { .. } | ColumnKind::Array { .. } | ColumnKind::Variant { .. }
        ) {
            let last = self.segments.last();
            let current = match last {
                Some(node)
                    if node.node.segment_type() == super::column_segment::SegmentType::Transient
                        && node.node.compression() == crate::compression::CompressionType::Uncompressed =>
                {
                    node
                }
                Some(node) => {
                    self.append_transient_segment(node.row_end(), Some(&node.node), state.transient.as_ref())?
                }
                None => self.append_transient_segment(0, None, state.transient.as_ref())?,
            };
            state.segment_state = Some(current.node.init_append()?);
            state.current = Some(current);
        }
        let transient = state.transient.clone();
        let mut push_child = |child: &Self| -> Result<()> {
            state
                .child_appends
                .push(child.initialize_append_in(transient.clone())?);
            Ok(())
        };
        match &self.kind {
            ColumnKind::Validity | ColumnKind::Geometry { .. } => {}
            ColumnKind::Standard { validity } => push_child(validity)?,
            ColumnKind::List { validity, child } | ColumnKind::Array { validity, child } => {
                push_child(validity)?;
                push_child(child)?;
            }
            ColumnKind::Struct { validity, fields } => {
                push_child(validity)?;
                for field in fields {
                    push_child(field)?;
                }
            }
            ColumnKind::Variant { .. } => {
                let mut result = Ok(());
                self.for_each_child(|child| {
                    if result.is_ok() {
                        result = push_child(child);
                    }
                });
                result?;
            }
        }
        Ok(state)
    }

    /// Appends `count` rows of `vector` to a top-level column and merges their statistics
    /// into the column's, returning them for the table's (`Append` with `FinalizeAppend`:
    /// each append's statistics are merged once, so that sums such as
    /// `total_string_length` count every row once).
    pub fn append(
        &self,
        state: &mut ColumnAppendState,
        vector: &Vector,
        count: usize,
    ) -> Result<BaseStatistics> {
        let stats = self.stats.as_ref().ok_or_else(|| {
            Error::internal("ColumnData::Append called on a column with a parent or without stats")
        })?;
        let mut append_stats = BaseStatistics::create_empty(self.ty.clone());
        self.append_with_stats(&mut append_stats, state, vector, count)?;
        stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .merge(&append_stats);
        Ok(append_stats)
    }

    /// Appends `count` rows of `vector`, merging into `stats` (the parent's statistics
    /// for nested children).
    pub fn append_with_stats(
        &self,
        stats: &mut BaseStatistics,
        state: &mut ColumnAppendState,
        vector: &Vector,
        count: usize,
    ) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        let mut flat;
        let vector = if vector.kind() == VectorKind::Sequence || self.ty.is_nested() {
            flat = vector.flattened(count);
            flat.propagate_nulls(count);
            &flat
        } else {
            vector
        };
        match &self.kind {
            ColumnKind::Geometry { .. } => Err(Error::internal("appending to a shredded GEOMETRY column")),
            ColumnKind::Validity => self.append_data(stats, state, vector, count),
            ColumnKind::Standard { validity } => {
                self.append_data(stats, state, vector, count)?;
                let validity_state = state
                    .child_appends
                    .first_mut()
                    .ok_or_else(|| Error::internal("append state without validity"))?;
                validity.append_data(stats, validity_state, vector, count)
            }
            ColumnKind::List { validity, child } => {
                self.append_list(validity, child, stats, state, vector, count)
            }
            ColumnKind::Struct { validity, fields } => {
                let [validity_state, field_states @ ..] = state.child_appends.as_mut_slice() else {
                    return Err(Error::internal("struct append state without children"));
                };
                validity.append_data(stats, validity_state, vector, count)?;
                let children = vector
                    .struct_children()
                    .ok_or_else(|| Error::internal("struct append of a non-struct vector"))?;
                let child_stats = stats
                    .struct_children_mut()
                    .ok_or_else(|| Error::internal("struct column without struct statistics"))?;
                for (((field, field_state), child), field_stats) in
                    fields.iter().zip(field_states).zip(children).zip(child_stats)
                {
                    field.append_with_stats(field_stats, field_state, child, count)?;
                }
                self.count.fetch_add(count as u64, Ordering::AcqRel);
                Ok(())
            }
            ColumnKind::Variant {
                validity,
                unshredded,
                shredded,
            } => {
                if shredded.is_some() {
                    return Err(Error::internal("Can't append to a shredded VariantColumnData"));
                }
                let [validity_state, unshredded_state, ..] = state.child_appends.as_mut_slice() else {
                    return Err(Error::internal("variant append state without children"));
                };
                validity.append_data(stats, validity_state, vector, count)?;
                let variant = stats
                    .variant_mut()
                    .ok_or_else(|| Error::internal("VARIANT column without VARIANT statistics"))?;
                unshredded.append_with_stats(&mut variant.unshredded, unshredded_state, vector, count)?;
                variant.mark_as_not_shredded();
                self.count.fetch_add(count as u64, Ordering::AcqRel);
                Ok(())
            }
            ColumnKind::Array { validity, child } => {
                let [validity_state, child_state, ..] = state.child_appends.as_mut_slice() else {
                    return Err(Error::internal("array append state without children"));
                };
                validity.append_data(stats, validity_state, vector, count)?;
                let child_vector = vector
                    .array_child()
                    .ok_or_else(|| Error::internal("array append of a non-array vector"))?;
                let child_stats = stats
                    .child_mut()
                    .ok_or_else(|| Error::internal("array column without child statistics"))?;
                child.append_with_stats(
                    child_stats,
                    child_state,
                    child_vector,
                    count * self.array_size() as usize,
                )?;
                self.count.fetch_add(count as u64, Ordering::AcqRel);
                Ok(())
            }
        }
    }

    /// Appends to this column's own segments, opening new segments as they fill up
    /// (`AppendData`).
    fn append_data(
        &self,
        stats: &mut BaseStatistics,
        state: &mut ColumnAppendState,
        vector: &Vector,
        count: usize,
    ) -> Result<()> {
        let mut offset = 0;
        let mut remaining = count;
        loop {
            let current = state
                .current
                .clone()
                .ok_or_else(|| Error::internal("append without a current segment"))?;
            let segment_state = state
                .segment_state
                .as_mut()
                .ok_or_else(|| Error::internal("append without a segment append state"))?;
            // The statistics of only these rows (`append_stats`): merging the segment's whole
            // statistics again would count sums such as `total_string_length` twice.
            let mut append_stats = BaseStatistics::create_empty(self.ty.clone());
            let copied = current
                .node
                .append(segment_state, vector, offset, remaining, &mut append_stats)?;
            self.count.fetch_add(copied as u64, Ordering::AcqRel);
            stats.merge(&append_stats);
            if copied == remaining {
                return Ok(());
            }
            let next = self.append_transient_segment(
                current.row_end(),
                Some(&current.node),
                state.transient.as_ref(),
            )?;
            state.segment_state = Some(next.node.init_append()?);
            state.current = Some(next);
            offset += copied;
            remaining -= copied;
        }
    }

    fn append_list(
        &self,
        validity: &Self,
        child: &Self,
        stats: &mut BaseStatistics,
        state: &mut ColumnAppendState,
        vector: &Vector,
        count: usize,
    ) -> Result<()> {
        let entries = vector.unified::<ListEntry>();
        let start_offset = child.count();
        let mut child_rows: Vec<u32> = Vec::new();
        let mut contiguous = true;
        let mut child_count = 0u64;
        let mut ends = Vector::flat(LogicalType::UBIGINT, count);
        let mut mask = Vector::flat(LogicalType::UBIGINT, count);
        {
            let end_values = ends.values_mut::<u64>();
            for (row, end) in end_values.iter_mut().enumerate() {
                if let Some(entry) = entries.get(row) {
                    if entry.offset != child_count {
                        contiguous = false;
                    }
                    child_rows.extend((entry.offset..entry.offset + entry.length).map(|r| r as u32));
                    child_count += entry.length;
                }
                *end = start_offset + child_count;
            }
        }
        for row in 0..count {
            if !entries.is_valid(row) {
                mask.validity_mut().set_invalid(row, count);
            }
        }
        if child_count > 0 {
            let child_state = state
                .child_appends
                .get_mut(1)
                .ok_or_else(|| Error::internal("list append state without children"))?;
            let (list_child, _) = vector
                .list_child()
                .ok_or_else(|| Error::internal("list append of a non-list vector"))?;
            let child_stats = stats
                .child_mut()
                .ok_or_else(|| Error::internal("list column without child statistics"))?;
            if contiguous {
                child.append_with_stats(child_stats, child_state, list_child, child_count as usize)?;
            } else {
                let sliced = list_child.slice(&SelectionVector::new(child_rows));
                child.append_with_stats(child_stats, child_state, &sliced, child_count as usize)?;
            }
        }
        // The offsets are appended without statistics (`ListFixedSizeAppend`).
        let mut offsets_stats = BaseStatistics::create_empty(LogicalType::UBIGINT);
        self.append_data(&mut offsets_stats, state, &ends, count)?;
        let validity_state = state
            .child_appends
            .first_mut()
            .ok_or_else(|| Error::internal("list append state without validity"))?;
        validity.append_data(stats, validity_state, &mask, count)
    }

    /// Removes rows at and after `new_count` (`RevertAppend`).
    pub fn revert_append(&self, new_count: u64) -> Result<()> {
        match &self.kind {
            ColumnKind::Struct { validity, fields } => {
                validity.revert_append(new_count)?;
                for field in fields {
                    field.revert_append(new_count)?;
                }
                self.count.store(new_count, Ordering::Release);
                return Ok(());
            }
            ColumnKind::Array { validity, child } => {
                validity.revert_append(new_count)?;
                child.revert_append(new_count * self.array_size())?;
                self.count.store(new_count, Ordering::Release);
                return Ok(());
            }
            ColumnKind::Geometry { base, .. } => {
                base.revert_append(new_count)?;
                self.count.store(new_count, Ordering::Release);
                return Ok(());
            }
            ColumnKind::Variant { .. } => {
                let mut result = Ok(());
                self.for_each_child(|child| {
                    if result.is_ok() {
                        result = child.revert_append(new_count);
                    }
                });
                result?;
                self.count.store(new_count, Ordering::Release);
                return Ok(());
            }
            _ => {}
        }
        self.revert_segments(new_count)?;
        match &self.kind {
            ColumnKind::Standard { validity } => validity.revert_append(new_count)?,
            ColumnKind::List { validity, child } => {
                validity.revert_append(new_count)?;
                let child_count = if new_count == 0 {
                    0
                } else {
                    self.fetch_list_offset(new_count - 1)?
                };
                child.revert_append(child_count)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn revert_segments(&self, new_count: u64) -> Result<()> {
        let mut nodes = self.segments.write();
        let Some(last) = nodes.last() else { return Ok(()) };
        if new_count >= last.row_end() {
            return Ok(());
        }
        let index = nodes
            .partition_point(|node| node.row_start <= new_count)
            .saturating_sub(1);
        if nodes[index].row_start == new_count {
            nodes.truncate(index);
        } else {
            nodes.truncate(index + 1);
            let node = &nodes[index];
            node.node.revert_append(new_count - node.row_start)?;
        }
        self.count.store(new_count, Ordering::Release);
        Ok(())
    }

    /// The cumulative child end offset of list row `row` (`FetchListOffset`).
    fn fetch_list_offset(&self, row: u64) -> Result<u64> {
        if row >= self.count() {
            return Err(Error::new(
                roastedduck_common::ErrorKind::DataCorruption,
                "Corrupted database: list offset row ID is out of range",
            ));
        }
        let (_, node) = self
            .segments
            .find(row)
            .ok_or_else(|| Error::internal("list offset out of range"))?;
        let mut result = Vector::flat(LogicalType::UBIGINT, 1);
        node.node.fetch_row(row - node.row_start, &mut result, 0)?;
        let offset = result.values::<u64>()[0];
        if let ColumnKind::List { child, .. } = &self.kind {
            validate_list_offset(offset, child.count())?;
        }
        Ok(offset)
    }

    // ----------------------------------------------------------------------------------
    // Fetches and updates
    // ----------------------------------------------------------------------------------

    /// Reads the rows `rows` of a column without children besides its validity, with the
    /// updates visible to `transaction`, into `result[result_index..]` (`FetchRow`).
    fn fetch_single_rows(
        &self,
        transaction: TransactionData,
        rows: &[u64],
        result: &mut Vector,
        result_index: usize,
    ) -> Result<()> {
        let mut position = 0;
        while let Some(&row) = rows.get(position) {
            let Some((_, node)) = self.segments.find(row) else {
                position += 1;
                continue;
            };
            let end = node.row_start + node.node.count();
            let same = rows[position..]
                .iter()
                .take_while(|&&row| row >= node.row_start && row < end);
            let next = position + same.count().max(1);
            node.node.fetch_rows(
                node.row_start,
                &rows[position..next],
                result,
                result_index + position,
            )?;
            position = next;
        }
        if let Some(updates) = self.update_segment() {
            for (index, &row) in rows.iter().enumerate() {
                updates.fetch_row(transaction, row, result, result_index + index)?;
            }
        }
        if let ColumnKind::Standard { validity } = &self.kind {
            validity.fetch_single_rows(transaction, rows, result, result_index)?;
        }
        Ok(())
    }

    /// Reads the rows `rows` of the part of the column `storage_index` names into
    /// `result[result_index..]` (`FetchRows`). Nested rows and pushed-down extracts are read
    /// through a scan of their vector, once for rows of a vector that follow each other; so
    /// are many rows of a vector of any column.
    pub fn fetch_rows(
        &self,
        transaction: TransactionData,
        storage_index: &StorageIndex,
        rows: &[u64],
        result: &mut Vector,
        result_index: usize,
    ) -> Result<()> {
        if rows.iter().any(|&row| row >= self.count()) {
            return Err(Error::internal("ColumnData::FetchRow - row_id out of range"));
        }
        let mut position = result_index;
        for rows in rows.chunk_by(|row, next| row / VECTOR_SIZE == next / VECTOR_SIZE) {
            let reads_vector = storage_index.pushdown_extract
                || (rows.len() >= SCANNED_ROWS && self.scans_only_selected_strings());
            match &self.kind {
                ColumnKind::Validity | ColumnKind::Standard { .. } if !reads_vector => {
                    self.fetch_single_rows(transaction, rows, result, position)?;
                }
                ColumnKind::Array { child, .. } if !reads_vector && !child.has_lists() => {
                    for (index, &row) in rows.iter().enumerate() {
                        if !self.fetch_array(row, result, position + index)? {
                            let index = position + index;
                            self.fetch_part_of_vector(transaction, storage_index, &[row], result, index)?;
                        }
                    }
                }
                _ => self.fetch_part_of_vector(transaction, storage_index, rows, result, position)?,
            }
            position += rows.len();
        }
        Ok(())
    }

    /// Whether a selection reads no other strings, which can be large
    /// (see [`ColumnData::codec_select`]). True for columns without strings.
    fn scans_only_selected_strings(&self) -> bool {
        match &self.kind {
            ColumnKind::Standard { validity } => {
                self.ty.physical_type() != PhysicalType::Varchar
                    || !(self.has_updates() || validity.has_updates())
            }
            _ => true,
        }
    }

    /// Reads rows of one vector through a scan of it.
    fn fetch_part_of_vector(
        &self,
        transaction: TransactionData,
        storage_index: &StorageIndex,
        rows: &[u64],
        result: &mut Vector,
        result_index: usize,
    ) -> Result<()> {
        let Some(&first) = rows.first() else {
            return Ok(());
        };
        let vector_start = first / VECTOR_SIZE * VECTOR_SIZE;
        let mut state = if storage_index.pushdown_extract {
            ColumnScanState::initialize(&self.ty, storage_index, None)?
        } else {
            ColumnScanState::for_type(&self.ty)
        };
        self.initialize_scan_with_offset(&mut state, vector_start)?;
        state.keep_cached();
        let count = (self.count() - vector_start).min(VECTOR_SIZE) as usize;
        let mut vector = Vector::flat(result.logical_type().clone(), count);
        let vector_index = (vector_start / VECTOR_SIZE) as usize;
        let length = rows.len();
        let is_ascending = rows.is_sorted_by(|row, next| row < next);
        let rows: Vec<u32> = rows.iter().map(|&row| (row - vector_start) as u32).collect();
        let rows = if storage_index.pushdown_extract {
            self.scan(transaction, vector_index, &mut state, &mut vector, count)?;
            SelectionVector::new(rows)
        } else if is_ascending {
            let selected = SelectionVector::new(rows);
            self.select(transaction, vector_index, &mut state, &mut vector, &selected)?;
            SelectionVector::incremental(length)
        } else {
            let mut ascending = rows.clone();
            ascending.sort_unstable();
            ascending.dedup();
            let positions = rows
                .iter()
                .map(|&row| ascending.partition_point(|&other| other < row) as u32);
            let positions = SelectionVector::new(positions.collect::<Vec<u32>>());
            let selected = SelectionVector::new(ascending);
            self.select(transaction, vector_index, &mut state, &mut vector, &selected)?;
            positions
        };
        let rows = vector.slice(&rows).flattened(length);
        let end = result_index + length;
        if result.row_capacity() < end {
            result.resize(end);
        }
        copy_rows(&rows, 0, length, result, result_index)
    }

    /// The flat vector of this column containing row `row` (`Fetch` + `Flatten`), used as
    /// the base data of updates.
    fn fetch_vector(&self, row: u64) -> Result<Vector> {
        let vector_start = row / VECTOR_SIZE * VECTOR_SIZE;
        let count = (self.count() - vector_start).min(VECTOR_SIZE) as usize;
        let mut state = ColumnScanState::for_type(&self.ty);
        self.initialize_scan_with_offset(&mut state, vector_start)?;
        let ty = if self.ty.id() == LogicalTypeId::Validity {
            LogicalType::BOOLEAN
        } else {
            self.ty.clone()
        };
        let mut vector = Vector::flat(ty, STANDARD_VECTOR_SIZE);
        self.scan_into(None, &mut state, &mut vector, count, 0)?;
        Ok(vector)
    }

    /// Updates the sub-column at `column_path` (validity is child 0, struct fields
    /// follow) like [`ColumnData::update`] (`UpdateColumn`); the WAL logs updates per
    /// sub-column.
    pub fn update_column<'a>(
        &self,
        transaction: impl Into<crate::transaction::UpdateContext<'a>>,
        column_path: &[usize],
        update: &Vector,
        row_ids: &[i64],
        row_group_start: u64,
        registrations: &mut Vec<UpdateRegistration>,
    ) -> Result<()> {
        let transaction = transaction.into();
        let Some((&first, rest)) = column_path.split_first() else {
            return self.update(transaction, update, row_ids, row_group_start, registrations);
        };
        let child = match (&self.kind, first) {
            (ColumnKind::Variant { .. }, _) => {
                return Err(Error::not_implemented("VARIANT Update Column is not supported"));
            }
            (ColumnKind::Standard { validity } | ColumnKind::Struct { validity, .. }, 0) => validity,
            (ColumnKind::Struct { fields, .. }, index) => fields
                .get(index - 1)
                .ok_or_else(|| Error::internal("Corrupt WAL: column index for update out of bounds"))?,
            _ => {
                return Err(Error::internal(
                    "Corrupt WAL: column index for update out of bounds",
                ));
            }
        };
        let mut child_registrations = Vec::new();
        let result = child.update_column(
            transaction,
            rest,
            update,
            row_ids,
            row_group_start,
            &mut child_registrations,
        );
        registrations.extend(under_child(first, child_registrations));
        result
    }

    /// Updates rows `row_ids` (all in one vector of the row group starting at
    /// `row_group_start`) to the values of `update` (`Update`).
    ///
    /// Appends every created transaction node to `registrations`, including changes
    /// before a later conflict. The caller must register these even on error.
    pub fn update<'a>(
        &self,
        transaction: impl Into<crate::transaction::UpdateContext<'a>>,
        update: &Vector,
        row_ids: &[i64],
        row_group_start: u64,
        registrations: &mut Vec<UpdateRegistration>,
    ) -> Result<()> {
        let transaction = transaction.into();
        let Some(&first) = row_ids.first() else {
            return Ok(());
        };
        let first_row = (first as u64)
            .checked_sub(row_group_start)
            .ok_or_else(|| Error::internal("ColumnData::FetchUpdateData out of range"))?;
        let flat;
        let update = if update.kind() == VectorKind::Sequence {
            flat = update.flattened(row_ids.len());
            &flat
        } else {
            update
        };
        match &self.kind {
            ColumnKind::Validity | ColumnKind::Standard { .. } => {
                let base = self.fetch_vector(first_row)?;
                self.update_internal(
                    transaction,
                    update,
                    row_ids,
                    &base,
                    row_group_start,
                    registrations,
                )?;
                if let ColumnKind::Standard { validity } = &self.kind {
                    let mut validity_registrations = Vec::new();
                    validity.update_internal(
                        transaction,
                        update,
                        row_ids,
                        &base,
                        row_group_start,
                        &mut validity_registrations,
                    )?;
                    registrations.extend(under_child(0, validity_registrations));
                }
            }
            ColumnKind::Struct { validity, fields } => {
                let base = self.fetch_vector(first_row)?;
                let mut validity_registrations = Vec::new();
                validity.update_internal(
                    transaction,
                    update,
                    row_ids,
                    &base,
                    row_group_start,
                    &mut validity_registrations,
                )?;
                registrations.extend(under_child(0, validity_registrations));
                let mut flat_update = update.flattened(row_ids.len());
                flat_update.propagate_nulls(row_ids.len());
                let children = flat_update
                    .struct_children()
                    .ok_or_else(|| Error::internal("struct update with a non-struct vector"))?;
                for (index, (field, child)) in fields.iter().zip(children).enumerate() {
                    let mut field_registrations = Vec::new();
                    let result = field.update(
                        transaction,
                        child,
                        row_ids,
                        row_group_start,
                        &mut field_registrations,
                    );
                    registrations.extend(under_child(index + 1, field_registrations));
                    result?;
                }
            }
            ColumnKind::List { .. } => return Err(Error::not_implemented("List Update is not supported.")),
            ColumnKind::Geometry { .. } => {
                return Err(Error::not_implemented("GEOMETRY Update is not supported"));
            }
            ColumnKind::Variant { .. } => {
                return Err(Error::not_implemented("VARIANT Update is not supported."));
            }
            ColumnKind::Array { .. } => return Err(not_implemented_nested("UPDATE", &self.ty)),
        }
        Ok(())
    }

    fn update_internal(
        &self,
        transaction: crate::transaction::UpdateContext<'_>,
        update: &Vector,
        row_ids: &[i64],
        base: &Vector,
        row_group_start: u64,
        registrations: &mut Vec<UpdateRegistration>,
    ) -> Result<()> {
        let segment = {
            let mut updates = self.updates();
            let segment = Arc::clone(updates.get_or_insert_with(|| {
                Arc::new(UpdateSegment::with_manager(
                    self.ty.clone(),
                    self.io.buffer_manager().clone(),
                ))
            }));
            self.has_update_segment.store(true, Ordering::Release);
            segment
        };
        let first = row_ids.first().map_or(0, |&id| id as u64 - row_group_start);
        let vector_index = (first / VECTOR_SIZE) as usize;
        if let Some(version) = segment.update(transaction, update, row_ids, base, row_group_start)? {
            registrations.push(UpdateRegistration {
                segment,
                vector_index,
                version,
                column_path: Vec::new(),
                row_group_start,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_table::TableIoManager;
    use roastedduck_buffer::{BufferManager, BufferManagerConfig, InMemoryBlockManager};
    use roastedduck_types::Value;

    fn io() -> Arc<TableIoManager> {
        let buffer_manager = BufferManager::new(BufferManagerConfig::default()).unwrap();
        Arc::new(TableIoManager::new(
            buffer_manager,
            Arc::new(InMemoryBlockManager::default()),
        ))
    }

    fn scan_all(column: &ColumnData) -> Vec<Value> {
        let mut state = ColumnScanState::for_type(column.logical_type());
        column.initialize_scan(&mut state);
        let mut values = Vec::new();
        let mut vector_index = 0;
        loop {
            let count = column.vector_count(vector_index);
            if count == 0 {
                break;
            }
            let mut vector = Vector::flat(column.logical_type().clone(), count);
            column
                .scan(
                    TransactionData::latest_committed(),
                    vector_index,
                    &mut state,
                    &mut vector,
                    count,
                )
                .unwrap();
            values.extend((0..count).map(|row| vector.get_value(row)));
            vector_index += 1;
        }
        values
    }

    fn append_values(column: &ColumnData, values: &[Value]) {
        let mut state = column.initialize_append().unwrap();
        for chunk in values.chunks(STANDARD_VECTOR_SIZE) {
            let mut vector = Vector::flat(column.logical_type().clone(), chunk.len());
            for (row, value) in chunk.iter().enumerate() {
                vector.set_value(row, value).unwrap();
            }
            column.append(&mut state, &vector, chunk.len()).unwrap();
        }
    }

    #[test]
    fn integers_with_nulls_round_trip_across_segments() {
        let column = ColumnData::new(io(), 0, LogicalType::BIGINT, ColumnDataType::MainTable);
        let values: Vec<Value> = (0..70_000)
            .map(|i| {
                if i % 7 == 0 {
                    Value::null(LogicalType::BIGINT)
                } else {
                    Value::bigint(i)
                }
            })
            .collect();
        append_values(&column, &values);
        assert!(column.segments().len() > 1, "a 256 KiB block holds 32K bigints");
        assert_eq!(scan_all(&column), values);
        let stats = column.statistics().unwrap();
        assert_eq!(stats.numeric_min(), Some(Value::bigint(1)));
        assert_eq!(stats.numeric_max(), Some(Value::bigint(69_999)));
        assert!(stats.can_have_null());
    }

    #[test]
    fn strings_including_big_ones_round_trip() {
        let column = ColumnData::new(io(), 0, LogicalType::VARCHAR, ColumnDataType::MainTable);
        let big = "x".repeat(10_000);
        let values: Vec<Value> = (0..5000)
            .map(|i| match i % 5 {
                0 => Value::null(LogicalType::VARCHAR),
                1 => Value::varchar(&big),
                _ => Value::varchar(format!("string number {i}")),
            })
            .collect();
        append_values(&column, &values);
        assert_eq!(scan_all(&column), values);
    }

    #[test]
    fn nested_types_round_trip() {
        let ty = LogicalType::struct_type(vec![
            ("a".into(), LogicalType::list(LogicalType::INTEGER)),
            ("b".into(), LogicalType::array(LogicalType::VARCHAR, 2)),
        ]);
        let column = ColumnData::new(io(), 0, ty.clone(), ColumnDataType::MainTable);
        let values: Vec<Value> = (0..3000)
            .map(|i| {
                if i % 11 == 0 {
                    return Value::null(ty.clone());
                }
                let list = Value::list(
                    LogicalType::INTEGER,
                    (0..i % 4).map(|j| Value::integer(i * 10 + j)).collect(),
                );
                let array = Value::array(
                    LogicalType::VARCHAR,
                    vec![Value::varchar(format!("v{i}")), Value::null(LogicalType::VARCHAR)],
                );
                Value::struct_value(vec![("a".into(), list), ("b".into(), array)])
            })
            .collect();
        append_values(&column, &values);
        assert_eq!(scan_all(&column), values);
        // reverting truncates every child consistently
        column.revert_append(100).unwrap();
        assert_eq!(scan_all(&column), values[..100]);
    }
}
