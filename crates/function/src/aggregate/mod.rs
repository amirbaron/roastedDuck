//! Aggregate functions (DuckDB's `AggregateFunction`).
//!
//! Like DuckDB, aggregate states live as raw memory owned by the caller (inside hash
//! table rows, sort payloads or a single buffer for ungrouped aggregates), so the
//! low-level interface [`AggregateOps`] works on state pointers. Function authors
//! implement one of the safe traits instead, which confine the pointer handling to this
//! module:
//!
//! - [`UnaryAggregate`] (wrapped in [`Unary`]): one fixed-width input, NULLs skipped;
//!   DuckDB's `AggregateFunction::UnaryAggregate`.
//! - [`BinaryAggregate`] (wrapped in [`Binary`]): two fixed-width inputs, rows with a
//!   NULL in either skipped; DuckDB's `AggregateFunction::BinaryAggregate`.
//! - [`Aggregate`] (wrapped in [`Typed`]): full access to the input vectors and typed
//!   states, for aggregates over strings, nested values or several arguments.

mod binary;
pub mod export;
mod memory;
mod owned;
pub mod state_export;
mod typed;
mod unary;

use std::alloc::Layout;
use std::any::TypeId;
use std::fmt;
use std::ptr::NonNull;
use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalType, ValidityMask, Value, Vector};

use crate::{BindInput, FunctionData, NullHandling};

pub use binary::{Binary, BinaryAggregate};
pub use export::{
    AGGREGATE_STATE_ALIAS, aggregate_state_type, export_aggregate, sorted_aggregate_state_type,
};
pub use memory::StateMemory;
pub use owned::AggregateState;
pub use state_export::{ExportableState, StateExport, StateImport, StateLayout, StateScalar, StateTypeInput};
pub use typed::{Aggregate, States, Typed};
pub use unary::{Unary, UnaryAggregate};

/// A pointer to one aggregate state inside caller-owned memory.
///
/// The memory must be valid for [`AggregateOps::state_layout`] (size and alignment) for
/// as long as the state is in use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct StatePtr(NonNull<u8>);

impl StatePtr {
    /// # Safety
    /// `ptr` must point to memory suitable for the aggregate's state layout.
    #[inline]
    pub unsafe fn new(ptr: NonNull<u8>) -> Self {
        Self(ptr)
    }

    #[inline]
    pub fn as_ptr(self) -> *mut u8 {
        self.0.as_ptr()
    }
}

/// Whether an aggregate can add the rows of a group together, and when that pays off.
///
/// The state is in registers meanwhile, but every row waits for the one before it. Added one by
/// one, the rows of other groups are computed at the same time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunUpdate {
    /// [`AggregateOps::update_runs`] is not implemented.
    Unsupported,
    /// It pays off if there are few groups, or if the rows of a run follow each other in the input:
    /// their updates wait for each other in any case.
    FewGroups,
    /// It pays off with any number of groups, because adding a row takes only a cycle or two.
    ManyGroups,
}

/// A state and where the rows to add to it are in [`StateRuns`].
#[derive(Clone, Copy, Debug)]
pub struct StateRun {
    pub state: StatePtr,
    pub start: u32,
    pub end: u32,
}

/// Input rows gathered by the state they are added to (DuckDB's `ClusteredAggr`).
#[derive(Clone, Copy, Debug)]
pub struct StateRuns<'a> {
    runs: &'a [StateRun],
    rows: &'a [u32],
    count: usize,
}

impl<'a> StateRuns<'a> {
    /// The runs of `rows`, which are rows of an input of `count` rows.
    pub fn new(runs: &'a [StateRun], rows: &'a [u32], count: usize) -> Self {
        Self { runs, rows, count }
    }

    /// The number of rows of the input.
    pub fn count(self) -> usize {
        self.count
    }

    /// Every run's state and rows. A state can have several runs, in the order of their rows.
    pub fn iter(self) -> impl Iterator<Item = (StatePtr, &'a [u32])> {
        self.runs
            .iter()
            .map(move |run| (run.state, &self.rows[run.start as usize..run.end as usize]))
    }
}

// SAFETY: a `StatePtr` is a plain address; the code holding it is responsible for not
// using one state from several threads at once (DuckDB's ownership rules).
unsafe impl Send for StatePtr {}
// SAFETY: see above.
unsafe impl Sync for StatePtr {}

/// Data available to every aggregate call (DuckDB's `AggregateInputData`).
#[derive(Clone, Copy, Debug, Default)]
pub struct AggregateInput<'a> {
    pub bind_data: Option<&'a dyn FunctionData>,
    /// The memory of the states' owner (DuckDB's `allocator`); `None` leaves growth
    /// uncharged.
    pub memory: Option<&'a StateMemory>,
}

impl<'a> AggregateInput<'a> {
    /// The input of an aggregate called with `bind_data` and no state memory.
    pub const fn with_bind_data(bind_data: Option<&'a dyn FunctionData>) -> Self {
        Self {
            bind_data,
            memory: None,
        }
    }

    /// Charges `bytes` a state allocated to the owner's memory (DuckDB allocates them from
    /// the owner's arena); fails when they do not fit in `memory_limit`.
    #[inline]
    pub fn charge(&self, bytes: usize) -> Result<()> {
        match self.memory {
            Some(memory) => memory.charge(bytes),
            None => Ok(()),
        }
    }

    /// The bind data downcast to `T`, or an internal error if it is missing or of
    /// another type.
    pub fn bind_data<T: FunctionData>(&self) -> Result<&'a T> {
        self.bind_data
            .and_then(|data| data.as_any().downcast_ref::<T>())
            .ok_or_else(|| Error::internal("aggregate called without its bind data"))
    }
}

/// Identity of the six callbacks compared by DuckDB's aggregate equality.
/// Rust implementations use their monomorphized operation type, independently of
/// function names, instance addresses and linker function folding. Configuration
/// carried by callbacks belongs in bind data, whose equality is checked separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AggregateCallbackIdentity {
    pub state_size: TypeId,
    pub initialize: TypeId,
    pub update: TypeId,
    pub combine: TypeId,
    pub finalize: TypeId,
    pub window: Option<TypeId>,
}

impl AggregateCallbackIdentity {
    /// The callback family of one concrete operations implementation.
    pub fn for_type<T: ?Sized + 'static>(has_window: bool) -> Self {
        let identity = TypeId::of::<T>();
        Self {
            state_size: identity,
            initialize: identity,
            update: identity,
            combine: identity,
            finalize: identity,
            window: has_window.then_some(identity),
        }
    }
}

/// The type-erased operations of an aggregate.
///
/// # Safety (for every method taking `StatePtr`s)
/// Each pointer must reference memory laid out per [`AggregateOps::state_layout`] that was
/// initialised with [`AggregateOps::initialize`] and not yet destroyed, and no state may
/// be accessed concurrently.
pub trait AggregateOps: Send + Sync + 'static {
    /// Callback identity for aggregate/window sharing. Wrappers that replace or
    /// forward only some callbacks must preserve the corresponding identities.
    /// C API operations are one wrapper family; user callbacks/extra data are
    /// compared by their bind data, just as in C++.
    fn callback_identity(&self) -> AggregateCallbackIdentity {
        AggregateCallbackIdentity::for_type::<Self>(self.window().is_some())
    }

    /// Whether the reference function supplies a simple-update callback. A Rust
    /// fallback implementation may exist even when C++ chooses hash aggregation.
    fn has_simple_update(&self) -> bool {
        true
    }

    /// Whether the aggregate finalizes into its exported state (DuckDB's
    /// `AggregateStateExportMode::STATE_EXPORT`), which its text shows as `EXPORT_STATE`.
    fn is_state_export(&self) -> bool {
        false
    }

    /// Size and alignment of one state.
    fn state_layout(&self) -> Layout;

    /// Resolves fallible state-size metadata during physical preparation, before
    /// allocating or initializing any states. Built-in state layouts are infallible.
    fn verify_state_layout(&self) -> Result<()> {
        Ok(())
    }

    /// Whether states own resources that [`AggregateOps::destroy`] must release.
    fn needs_destructor(&self) -> bool;

    /// Writes an empty state.
    ///
    /// # Safety
    /// `state` points to uninitialised memory of the state layout.
    unsafe fn initialize(&self, state: StatePtr);

    /// Writes an empty state to each of `states`.
    ///
    /// # Safety
    /// As [`AggregateOps::initialize`] for every state.
    unsafe fn initialize_all(&self, states: &[StatePtr]) {
        for &state in states {
            // SAFETY: forwarded under the caller's contract.
            unsafe { self.initialize(state) };
        }
    }

    /// Adds input row `i` (of `count`) to `states[i]`.
    ///
    /// # Safety
    /// See the trait-level contract; `states.len() >= count`.
    unsafe fn update(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        states: &[StatePtr],
        count: usize,
    ) -> Result<()>;

    /// Adds `count` input rows to one state (ungrouped aggregates).
    ///
    /// # Safety
    /// See the trait-level contract.
    unsafe fn simple_update(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        state: StatePtr,
        count: usize,
    ) -> Result<()>;

    /// Whether [`AggregateOps::update_runs`] is implemented (DuckDB's
    /// `HasStateClusterUpdateCallback`), and when to use it.
    fn run_update(&self) -> RunUpdate {
        RunUpdate::Unsupported
    }

    /// Adds the rows of every run to its state, in order. The states are those that
    /// [`AggregateOps::update`] leaves with the state of each row.
    ///
    /// # Safety
    /// See the trait-level contract; `runs` holds rows of `inputs`.
    unsafe fn update_runs(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        runs: StateRuns<'_>,
    ) -> Result<()> {
        let _ = (inputs, input, runs);
        Err(Error::internal("aggregate without an update of runs"))
    }

    /// Merges `source[i]` into `target[i]`.
    ///
    /// # Safety
    /// See the trait-level contract; the slices have equal length.
    unsafe fn combine(
        &self,
        source: &[StatePtr],
        target: &[StatePtr],
        input: AggregateInput<'_>,
    ) -> Result<()>;

    /// [`AggregateOps::combine`] where the sources are not used again but to be destroyed,
    /// so a state may take over a source's memory instead of copying it (DuckDB's
    /// `AggregateCombineType::ALLOW_DESTRUCTIVE`).
    ///
    /// # Safety
    /// As [`AggregateOps::combine`].
    unsafe fn combine_destructive(
        &self,
        source: &[StatePtr],
        target: &[StatePtr],
        input: AggregateInput<'_>,
    ) -> Result<()> {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.combine(source, target, input) }
    }

    /// Whether the states charge their growth to a hash table's state memory.
    /// BIT buffers, t-digests and repeated combines opt in. Other states
    /// still require spill support before enabling this across all aggregates.
    fn charges_hash_table_memory(&self) -> bool {
        false
    }

    /// Writes the result of `states[i]` into row `offset + i` of `result`.
    ///
    /// # Safety
    /// See the trait-level contract.
    unsafe fn finalize(
        &self,
        states: &[StatePtr],
        input: AggregateInput<'_>,
        result: &mut Vector,
        offset: usize,
    ) -> Result<()>;

    /// Releases resources held by the states; they must not be used afterwards.
    ///
    /// # Safety
    /// See the trait-level contract.
    unsafe fn destroy(&self, states: &[StatePtr]);

    /// Whether the function can be computed through update/combine/finalize (DuckDB's
    /// `AggregateFunction::CanAggregate`); window-only functions return `false`.
    fn can_aggregate(&self) -> bool {
        true
    }

    /// The function's own windowed evaluation, if it has one (DuckDB's `window` and
    /// `window_init` callbacks, used for holistic aggregates such as `quantile`).
    fn window(&self) -> Option<&dyn WindowAggregate> {
        None
    }

    /// DuckDB 2.0.1's `RepeatedCombine` (`combine_aggr` with multiplicities): merges
    /// `source` into `target` `count` times, for aggregates that have a specialized one;
    /// `None` makes the caller combine by doubling (`GenericRepeatedCombine`).
    ///
    /// # Safety
    /// See the trait-level contract; `source` and `target` are distinct states.
    unsafe fn combine_repeated(
        &self,
        source: StatePtr,
        target: StatePtr,
        input: AggregateInput<'_>,
        count: u64,
    ) -> Option<Result<()>> {
        let _ = (source, target, input, count);
        None
    }

    /// DuckDB 2.0.1's `get_state_type` callback: the logical shape of an exported state
    /// for the bound types, or `None` when the aggregate cannot export its state
    /// (`EXPORT_STATE`, `finalize`, `combine`, `combine_aggr`, `to_aggregate_state`).
    fn state_type(&self, input: &StateTypeInput<'_>) -> Option<StateLayout> {
        let _ = input;
        None
    }

    /// Writes `states` as values of the state type into rows `offset..` of `result`
    /// (`AggregateStateSerialization::SerializeStates`, or the aggregate's
    /// `export_aggregate_state` callback).
    ///
    /// # Safety
    /// See the trait-level contract.
    unsafe fn export_states(
        &self,
        states: &[StatePtr],
        input: AggregateInput<'_>,
        result: &mut Vector,
        offset: usize,
    ) -> Result<()> {
        let _ = (states, input, result, offset);
        Err(state_export::no_state_export())
    }

    /// Loads row `i` of `values` (of the state type) into the initialised state
    /// `states[i]`; NULL rows keep the empty state
    /// (`AggregateStateSerialization::DeserializeStates`, or `import_aggregate_state`).
    ///
    /// # Safety
    /// See the trait-level contract; the states are distinct.
    unsafe fn import_states(
        &self,
        values: &Vector,
        states: &[StatePtr],
        input: AggregateInput<'_>,
    ) -> Result<()> {
        let _ = (values, states, input);
        Err(state_export::no_state_export())
    }
}

/// One subframe `[start, end)` of the rows of a window partition (DuckDB's `FrameBounds`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowFrame {
    pub start: usize,
    pub end: usize,
}

/// Bounds on how far a frame boundary lies from the current row (DuckDB's `FrameDelta`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameDelta {
    pub begin: i64,
    pub end: i64,
}

/// A window partition as seen by a [`WindowAggregate`] (DuckDB's `WindowPartitionInput`).
#[derive(Clone, Copy, Debug)]
pub struct WindowPartitionInput<'a> {
    /// The argument columns, one flat vector per argument holding every row.
    pub inputs: &'a [Vector],
    /// Rows in the partition data.
    pub count: usize,
    /// Per argument: whether no value is NULL.
    pub all_valid: &'a [bool],
    /// Rows that pass the aggregate's `FILTER` clause.
    pub filter_mask: &'a ValidityMask,
    /// Estimated ranges of the frame start and end relative to the current row.
    pub stats: [FrameDelta; 2],
}

/// A custom windowed evaluation of an aggregate (DuckDB's `aggregate_window_t` and
/// `aggregate_wininit_t`).
///
/// # Safety (for every method taking `StatePtr`s)
/// Each state must have been initialised with [`AggregateOps::initialize`] of the same
/// function and not be accessed concurrently.
pub trait WindowAggregate: Send + Sync {
    /// Whether [`WindowAggregate::window_init`] builds a state shared by all rows.
    fn has_window_init(&self) -> bool {
        false
    }

    /// Builds the shared state `global` for a partition (e.g. a sorted index).
    ///
    /// # Safety
    /// See the trait-level contract.
    unsafe fn window_init(
        &self,
        input: AggregateInput<'_>,
        partition: &WindowPartitionInput<'_>,
        global: StatePtr,
    ) -> Result<()> {
        let _ = (input, partition, global);
        Ok(())
    }

    /// Computes the aggregate over `frames` into row `row` of `result`; `local` is a
    /// per-thread scratch state kept across rows, `global` the shared state if any.
    ///
    /// # Safety
    /// See the trait-level contract.
    #[allow(clippy::too_many_arguments, reason = "mirrors DuckDB's aggregate_window_t")]
    unsafe fn window(
        &self,
        input: AggregateInput<'_>,
        partition: &WindowPartitionInput<'_>,
        global: Option<StatePtr>,
        local: StatePtr,
        frames: &[WindowFrame],
        result: &mut Vector,
        row: usize,
    ) -> Result<()>;
}

/// Placeholder operations of overloads that are always replaced by their bind callback
/// (DuckDB registers such overloads with null function pointers).
#[derive(Debug, Default)]
pub struct Unbound;

impl Unbound {
    fn error() -> Error {
        Error::internal("aggregate overload was used without being bound")
    }
}

impl AggregateOps for Unbound {
    fn state_layout(&self) -> Layout {
        Layout::new::<()>()
    }

    fn needs_destructor(&self) -> bool {
        false
    }

    unsafe fn initialize(&self, _: StatePtr) {}

    unsafe fn update(&self, _: &[Vector], _: AggregateInput<'_>, _: &[StatePtr], _: usize) -> Result<()> {
        Err(Self::error())
    }

    unsafe fn simple_update(&self, _: &[Vector], _: AggregateInput<'_>, _: StatePtr, _: usize) -> Result<()> {
        Err(Self::error())
    }

    unsafe fn combine(&self, _: &[StatePtr], _: &[StatePtr], _: AggregateInput<'_>) -> Result<()> {
        Err(Self::error())
    }

    unsafe fn finalize(&self, _: &[StatePtr], _: AggregateInput<'_>, _: &mut Vector, _: usize) -> Result<()> {
        Err(Self::error())
    }

    unsafe fn destroy(&self, _: &[StatePtr]) {}
}

/// Whether the result depends on input order (DuckDB's `AggregateOrderDependent`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OrderDependence {
    #[default]
    OrderDependent,
    NotOrderDependent,
}

/// Whether `DISTINCT` changes the result (DuckDB's `AggregateDistinctDependent`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DistinctDependence {
    #[default]
    DistinctDependent,
    NotDistinctDependent,
}

/// Specialises a chosen aggregate overload for a call (DuckDB's
/// `bind_aggregate_function_t`); may rewrite `arguments`/`return_type` or replace the
/// whole function.
pub type AggregateBind = Arc<
    dyn Fn(&mut AggregateFunction, &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> + Send + Sync,
>;

/// How the binder applies collations to an aggregate's arguments (the
/// `ExpressionBinder::PushCollation` calls of DuckDB's aggregate binds).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AggregateCollation {
    /// Arguments are used as they are.
    #[default]
    None,
    /// The argument at this index is compared collated (`arg_min`/`arg_max`).
    Argument(usize),
    /// `BindMinMax` / `MinMaxNBind`: an input with a collation (`MinMaxUsesCollation`) turns
    /// `min(x[, n])`/`max(x[, n])` into `arg_min(x, collated x[, n])`/`arg_max(...)`.
    MinMax,
    /// 2.0.1 `FunctionCollationHandling::PUSH_DISTINCT_COLLATIONS` (`count`): a DISTINCT call
    /// takes its arguments' comparison keys instead of the values, so values that compare
    /// equal (collated strings, VARIANTs) count once; other calls keep their arguments.
    PushDistinct,
}

/// Ordinary aggregates implemented through per-value frequencies.
/// Their direct kernels remain available for windows and list aggregates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrequencyAggregate {
    Mode,
    Entropy,
    Histogram,
}

/// One overload of an aggregate function.
#[derive(Clone)]
pub struct AggregateFunction {
    pub frequency: Option<FrequencyAggregate>,
    pub name: Arc<str>,
    pub arguments: Vec<LogicalType>,
    /// Constants for the optional suffix of the declared signature.
    pub trailing_defaults: Vec<Value>,
    pub varargs: Option<LogicalType>,
    pub return_type: LogicalType,
    pub ops: Arc<dyn AggregateOps>,
    pub null_handling: NullHandling,
    pub order_dependence: OrderDependence,
    pub distinct_dependence: DistinctDependence,
    /// Whether the aggregate can raise a runtime error (DuckDB's `errors`, set by
    /// `SetFallible`); `list_aggregate` of a fallible aggregate is fallible.
    pub errors: crate::FunctionErrors,
    /// Called once per call site after overload resolution.
    pub bind: Option<AggregateBind>,
    /// How collations of the arguments are applied before `bind`.
    pub collation: AggregateCollation,
    /// Whether DuckDB's aggregate has a state destructor callback
    /// (`HasStateDestructorCallback`), which keeps it out of streaming windows. By
    /// default whether the Rust state needs dropping; aggregates whose DuckDB states
    /// live in the aggregate arena (`list`, `string_agg`) have none.
    pub has_state_destructor: bool,
    /// Called by statistics propagation with each argument's `(min, max)`, when known;
    /// returns new bind data (DuckDB's `statistics` callback with `AggregateStatisticsInput`,
    /// which may update the bind data).
    pub statistics: Option<AggregateStatistics>,
    /// The arguments before the bind removed some (DuckDB's `original_arguments`, set by
    /// `Function::EraseArgument`); empty when it removed none.
    pub original_arguments: Vec<LogicalType>,
    /// The catalog and schema of the function's catalog entry (DuckDB's `catalog_name`
    /// and `schema_name`); empty for a function not taken from a catalog.
    pub catalog_name: Arc<[u8]>,
    pub schema_name: Arc<[u8]>,
    /// Writes the bind data, so that a serialized plan can bind the function again
    /// (DuckDB's `serialize` callback).
    pub serialize: Option<AggregateSerialize>,
    /// Restores typed state for aggregates whose bind data is serialized.
    pub deserialize: Option<AggregateDeserialize>,
}

pub type AggregateDeserialize = fn(
    &mut dyn roastedduck_serde::Deserializer,
    &mut AggregateFunction,
    &LogicalType,
) -> Result<Option<Arc<dyn FunctionData>>>;

/// See [`AggregateFunction::serialize`] (DuckDB's `aggregate_serialize_t`).
pub type AggregateSerialize = Arc<
    dyn Fn(
            &mut dyn roastedduck_serde::Serializer,
            Option<&dyn FunctionData>,
            &AggregateFunction,
        ) -> Result<()>
        + Send
        + Sync,
>;

/// See [`AggregateFunction::statistics`].
pub type AggregateStatistics = Arc<
    dyn Fn(Option<&Arc<dyn FunctionData>>, &[Option<(Value, Value)>]) -> Option<Arc<dyn FunctionData>>
        + Send
        + Sync,
>;

impl AggregateFunction {
    pub fn new(
        name: impl Into<Arc<str>>,
        arguments: Vec<LogicalType>,
        return_type: LogicalType,
        ops: impl AggregateOps,
    ) -> Self {
        Self {
            name: name.into(),
            frequency: None,
            arguments,
            trailing_defaults: Vec::new(),
            varargs: None,
            return_type,
            ops: Arc::new(ops),
            null_handling: NullHandling::Default,
            order_dependence: OrderDependence::default(),
            distinct_dependence: DistinctDependence::default(),
            errors: crate::FunctionErrors::CannotError,
            bind: None,
            collation: AggregateCollation::None,
            has_state_destructor: false,
            statistics: None,
            original_arguments: Vec::new(),
            catalog_name: Arc::from(b"".as_slice()),
            schema_name: Arc::from(b"".as_slice()),
            serialize: None,
            deserialize: None,
        }
        .with_state_destructor_of_ops()
    }

    /// Sets the catalog and schema of the function's catalog entry (see
    /// [`AggregateFunction::catalog_name`]); empty ones for a function the engine uses
    /// directly rather than through the catalog (DuckDB's `XFun::GetFunction()`).
    pub fn set_catalog_entry(&mut self, catalog: &Arc<[u8]>, schema: &Arc<[u8]>) {
        self.catalog_name = Arc::clone(catalog);
        self.schema_name = Arc::clone(schema);
    }

    /// Forgets the catalog entry: the bind made a new function object (DuckDB's
    /// `function = GetX(...)` binds and `XFun::GetFunction()` callers).
    pub fn clear_catalog_entry(&mut self) {
        let empty: Arc<[u8]> = Arc::from(b"".as_slice());
        self.set_catalog_entry(&empty, &empty);
    }

    /// The constant substituted for an omitted parameter, if optional.
    pub fn argument_default(&self, index: usize) -> Option<&Value> {
        let required = self.arguments.len().checked_sub(self.trailing_defaults.len())?;
        self.trailing_defaults.get(index.checked_sub(required)?)
    }

    /// Removes argument `index`, which the bind consumed, keeping the arguments as they
    /// were before the first removal (DuckDB's `Function::EraseArgument`).
    pub fn erase_argument(&mut self, index: usize) {
        if self.original_arguments.is_empty() {
            self.original_arguments.clone_from(&self.arguments);
        }
        self.arguments.remove(index);
    }

    /// The bound signature as DuckDB 2.0.1 keeps it: the bound arguments followed by the
    /// constant arguments the bind consumed (2.0.1 keeps e.g. `string_agg`'s separator in
    /// the expression, where the Rust binds erase it), an `ANY` with a target type as that
    /// type. Exported state types record it.
    pub fn signature_arguments(&self) -> Vec<LogicalType> {
        let mut arguments = self.arguments.clone();
        if self.original_arguments.len() > arguments.len() {
            for ty in &self.original_arguments[arguments.len()..] {
                let resolved = match ty.info() {
                    Some(roastedduck_types::TypeInfo::Any(info))
                        if ty.id() == roastedduck_types::LogicalTypeId::Any
                            && info.target_type.id() != roastedduck_types::LogicalTypeId::Invalid =>
                    {
                        info.target_type.clone()
                    }
                    _ => ty.clone(),
                };
                arguments.push(resolved);
            }
        }
        arguments
    }

    /// Marks the aggregate as able to raise a runtime error (DuckDB's `SetFallible`).
    #[must_use]
    pub fn fallible(mut self) -> Self {
        self.errors = crate::FunctionErrors::CanThrowRuntimeError;
        self
    }

    /// Whether the aggregate can raise a runtime error.
    pub fn can_throw(&self) -> bool {
        self.errors == crate::FunctionErrors::CanThrowRuntimeError
    }

    fn with_state_destructor_of_ops(mut self) -> Self {
        self.has_state_destructor = self.ops.needs_destructor();
        self
    }

    /// Marks an aggregate whose DuckDB state has no destructor callback (see
    /// [`AggregateFunction::has_state_destructor`]).
    #[must_use]
    pub fn without_state_destructor(mut self) -> Self {
        self.has_state_destructor = false;
        self
    }

    /// An overload whose bind callback always replaces it with a concrete function.
    pub fn unbound(
        arguments: Vec<LogicalType>,
        return_type: LogicalType,
        bind: impl Fn(&mut AggregateFunction, &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self::new("", arguments, return_type, Unbound).with_bind(bind)
    }

    /// Sets the bind callback.
    #[must_use]
    pub fn with_bind(
        mut self,
        bind: impl Fn(&mut AggregateFunction, &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.bind = Some(Arc::new(bind));
        self
    }

    /// Sets the bind data writer (see [`AggregateFunction::serialize`]).
    #[must_use]
    pub fn with_serialize(
        mut self,
        serialize: impl Fn(&mut dyn roastedduck_serde::Serializer, Option<&dyn FunctionData>, &Self) -> Result<()>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.serialize = Some(Arc::new(serialize));
        self
    }

    /// Sets the statistics callback (see [`AggregateFunction::statistics`]).
    #[must_use]
    pub fn with_statistics(
        mut self,
        statistics: impl Fn(
            Option<&Arc<dyn FunctionData>>,
            &[Option<(Value, Value)>],
        ) -> Option<Arc<dyn FunctionData>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.statistics = Some(Arc::new(statistics));
        self
    }

    /// Sets how NULL inputs are treated.
    #[must_use]
    pub fn with_null_handling(mut self, null_handling: NullHandling) -> Self {
        self.null_handling = null_handling;
        self
    }

    /// Marks the result as independent of the input order.
    #[must_use]
    pub fn order_independent(mut self) -> Self {
        self.order_dependence = OrderDependence::NotOrderDependent;
        self
    }

    /// Marks the result as unaffected by `DISTINCT`.
    #[must_use]
    pub fn distinct_independent(mut self) -> Self {
        self.distinct_dependence = DistinctDependence::NotDistinctDependent;
        self
    }

    /// Sets the type of additional trailing arguments.
    #[must_use]
    pub fn with_varargs(mut self, varargs: LogicalType) -> Self {
        self.varargs = Some(varargs);
        self
    }

    /// Replaces the function by `other`, keeping this overload's name (what DuckDB's bind
    /// callbacks do with `function = GetFunction(...); function.name = name`).
    pub fn replace_with(&mut self, other: Self) {
        let name = std::mem::take(&mut self.name);
        *self = other;
        self.name = name;
    }
}

impl fmt::Debug for AggregateFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AggregateFunction")
            .field("name", &self.name)
            .field("arguments", &self.arguments)
            .field("return_type", &self.return_type)
            .finish_non_exhaustive()
    }
}

/// All overloads registered under one name.
#[derive(Clone, Debug)]
pub struct AggregateFunctionSet {
    pub name: Arc<str>,
    pub functions: Vec<AggregateFunction>,
}

impl AggregateFunctionSet {
    pub fn new(name: impl Into<Arc<str>>) -> Self {
        Self {
            name: name.into(),
            functions: Vec::new(),
        }
    }

    /// A set holding a single overload.
    pub fn single(name: impl Into<Arc<str>>, function: AggregateFunction) -> Self {
        let mut set = Self::new(name);
        set.add(function);
        set
    }

    /// Marks every overload as able to raise a runtime error (DuckDB's `SetFallible`).
    #[must_use]
    pub fn fallible(mut self) -> Self {
        for function in &mut self.functions {
            function.errors = crate::FunctionErrors::CanThrowRuntimeError;
        }
        self
    }

    pub fn add(&mut self, function: AggregateFunction) {
        self.functions.push(function);
    }

    /// The set under another name, every overload renamed too (DuckDB's
    /// `CreateAggregateFunctionInfo` names each function after its set).
    #[must_use]
    pub fn renamed(mut self, name: &str) -> Self {
        let name: Arc<str> = Arc::from(name);
        for function in &mut self.functions {
            function.name = Arc::clone(&name);
        }
        self.name = name;
        self
    }
}

/// Aggregate states in one allocation owned by the caller of a scalar function (e.g.
/// `list_aggregate`): initialised on creation, destroyed and freed on drop.
pub struct OwnedStates {
    ops: Arc<dyn AggregateOps>,
    memory: NonNull<u8>,
    layout: std::alloc::Layout,
    stride: usize,
    count: usize,
}

impl OwnedStates {
    /// `count` initialised states of `ops`.
    pub fn new(ops: Arc<dyn AggregateOps>, count: usize) -> Self {
        let state = ops.state_layout();
        let stride = state.size().max(1).next_multiple_of(state.align());
        let layout = Layout::from_size_align(stride * count.max(1), state.align())
            .unwrap_or_else(|_| Layout::new::<u128>());
        // SAFETY: the layout has a non-zero size.
        let memory = NonNull::new(unsafe { std::alloc::alloc(layout) })
            .unwrap_or_else(|| std::alloc::handle_alloc_error(layout));
        let states = Self {
            ops,
            memory,
            layout,
            stride,
            count,
        };
        // SAFETY: the states point to uninitialised memory of the state layout.
        unsafe { states.ops.initialize_all(&states.pointers()) };
        states
    }

    /// Pointers to the states, in order.
    pub fn pointers(&self) -> Vec<StatePtr> {
        (0..self.count)
            .map(|index| {
                // SAFETY: the allocation holds `count` states of `stride` bytes each,
                // aligned to the state alignment.
                unsafe { StatePtr::new(self.memory.add(index * self.stride)) }
            })
            .collect()
    }
}

impl fmt::Debug for OwnedStates {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedStates")
            .field("count", &self.count)
            .finish_non_exhaustive()
    }
}

impl Drop for OwnedStates {
    fn drop(&mut self) {
        if self.ops.needs_destructor() {
            // SAFETY: the states were initialised in `new` and are not used afterwards.
            unsafe { self.ops.destroy(&self.pointers()) };
        }
        // SAFETY: `memory` was allocated with `layout` in `new`.
        unsafe { std::alloc::dealloc(self.memory.as_ptr(), self.layout) };
    }
}

// SAFETY: the states are plain memory owned by this value; the aggregate ops are
// `Send + Sync`.
unsafe impl Send for OwnedStates {}

/// # Safety
/// `state` must point to an initialised `S` that no one else is accessing.
pub(crate) unsafe fn state_mut<'a, S>(state: StatePtr) -> &'a mut S {
    // SAFETY: guaranteed by the caller.
    unsafe { &mut *state.as_ptr().cast::<S>() }
}

/// Marks rows of a result vector NULL (finalize helpers).
pub(crate) fn set_nulls(result: &mut Vector, rows: &[usize]) {
    let capacity = result.capacity();
    result
        .validity_mut()
        .set_all_invalid(rows.iter().copied(), capacity);
}

/// The aggregate inputs with sequence vectors flattened over their first `count()` rows:
/// DuckDB's `ToUnifiedFormat` reads a sequence vector as its values, while roastedDuck's
/// unified access needs them materialized (e.g. `range` columns of a decorrelated
/// subquery). `count` is only evaluated when there is a sequence vector, so that the
/// common case costs one check per input.
#[inline]
pub(crate) fn flat_inputs(
    inputs: &[Vector],
    count: impl FnOnce() -> usize,
) -> std::borrow::Cow<'_, [Vector]> {
    use roastedduck_types::VectorKind;
    if inputs.iter().all(|input| input.kind() != VectorKind::Sequence) {
        return std::borrow::Cow::Borrowed(inputs);
    }
    let count = count();
    std::borrow::Cow::Owned(
        inputs
            .iter()
            .map(|input| {
                if input.kind() == VectorKind::Sequence {
                    input.flattened(count)
                } else {
                    input.clone()
                }
            })
            .collect(),
    )
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::ptr::NonNull;

    use super::{AggregateOps, StatePtr};

    /// Aligned memory for `count` states of `ops`.
    pub struct StateBuffer {
        memory: Vec<u128>,
        stride: usize,
    }

    impl StateBuffer {
        pub fn new(ops: &dyn AggregateOps, count: usize) -> Self {
            let layout = ops.state_layout();
            assert!(layout.align() <= 16);
            let stride = layout.size().max(1).next_multiple_of(16);
            Self {
                memory: vec![0; count * stride / 16 + 1],
                stride,
            }
        }

        pub fn state(&mut self, index: usize) -> StatePtr {
            let base = NonNull::new(self.memory.as_mut_ptr().cast::<u8>()).unwrap();
            // SAFETY: the buffer holds `count` aligned states of `stride` bytes.
            unsafe { StatePtr::new(base.add(index * self.stride)) }
        }
    }
}
