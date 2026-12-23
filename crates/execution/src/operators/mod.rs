//! Physical operator implementations.

mod alter;
mod batch_insert;
pub mod batch_memory_manager;
pub mod buffered_data;
mod buffered_modify;
mod column_data_scan;
mod copy_batch;
mod copy_partitioned;
mod copy_to_file;
mod create_table;
mod create_type;
mod cross_product;
mod cte;
mod ddl;
mod delete;
mod delim;
mod dummy_scan;
mod explain_analyze;
mod export;
mod expression_filter;
mod expression_scan;
mod filter;
mod hash_aggregate;
mod insert;
pub mod join;
mod kept_rows;
mod limit;
mod merge_into;
mod modify;
mod order;
mod partitioned_aggregate;
mod perfect_hash_aggregate;
mod pivot;
mod projection;
mod secure_view;
mod radix_sink;
mod remote_insert;
mod remote_modify;
mod result_collector;
mod scan_batches;
pub mod result_unit;
mod sample;
mod seq_scan;
mod streaming_window;
mod table_inout;
mod table_scan;
mod top_n;
mod ungrouped_aggregate;
mod union;
mod unnest;
mod update;
mod vacuum;
mod verify_vector;
mod window;

pub use alter::AlterEntryAction;
pub use batch_insert::{BatchInsertGlobal, PhysicalBatchInsert};
pub use buffered_modify::PhysicalBufferedModify;
pub use column_data_scan::PhysicalColumnDataScan;
pub use copy_to_file::{CopyGlobal, CopyOrderColumn, CopyToFileOptions, PhysicalCopyToFile};
pub use create_table::PhysicalCreateTable;
pub use create_type::{CreateTypeGlobal, PhysicalCreateType};
pub use cross_product::{CrossProductExecutor, CrossProductGlobal, PhysicalCrossProduct};
pub(crate) use kept_rows::KeptRows;
pub(crate) use cte::{Preaggregation, ProbeMetrics, RecursiveKeys, try_key_join};
pub use cte::{CteData, PhysicalCte, PhysicalCteScan, PhysicalRecursiveCte, RecursiveCteState};
pub(crate) use ddl::build_options;
pub use ddl::{
    BackendAlterAction, BackendCreateAction, BackendDropAction, CatalogTableCreator, CreateEntryAction,
    CreateTriggerAction,
    CreateIndexAction, CreateSchemaAction, CreateSequenceAction, CreateViewAction, DdlAction, DropAction,
    IndexBindIntent, NoAction, PhysicalDdl, bind_table_indexes, bind_table_indexes_with_intent,
    dropped_table_references, replaced_table_references,
};
pub use delete::PhysicalDelete;
pub use delim::{DelimData, DelimGlobal, DelimShared, PhysicalDelimJoin, PhysicalDelimScan};
pub use dummy_scan::PhysicalDummyScan;
pub use explain_analyze::PhysicalExplainAnalyze;
pub use export::PhysicalExport;
pub(crate) use expression_filter::{add_row_group_filters, bind_scan_filters};
pub use expression_filter::{ExecutableExpressionFilter, bind_expression_filters};
pub use expression_scan::{ExpressionScanState, PhysicalExpressionScan};
pub use filter::{FilterState, PhysicalFilter};
pub use hash_aggregate::{HashAggregateGlobal, HashAggregateLocal, PhysicalHashAggregate};
pub use insert::{InsertGlobal, InsertTarget, PhysicalInsert, TableCreator};
pub use join::{
    PhysicalAsOfJoin, PhysicalBlockwiseNLJoin, PhysicalHashJoin, PhysicalIEJoin, PhysicalNestedLoopJoin,
    PhysicalPiecewiseMergeJoin, PhysicalPositionalJoin,
};
pub use limit::{
    BATCH_LIMIT_THRESHOLD, BufferedChunks, LimitBounds, LimitGlobal, LimitLocal, LimitPercentGlobal,
    LimitPercentRows,
    PhysicalLimit, PhysicalLimitPercent, PhysicalStreamingLimit,
};
pub use merge_into::{MergeGlobal, MergeIntoOperator, PhysicalMergeActionSource, PhysicalMergeInto};
pub use modify::{ModifyResult, SharedAppend};
pub use order::{OrderGlobalState, OrderLocalState, OrderSourceState, PhysicalOrder};
pub use partitioned_aggregate::{
    PartitionedAggregateGlobal, PartitionedAggregateLocal, PhysicalPartitionedAggregate,
};
pub use perfect_hash_aggregate::{
    PerfectHashAggregateGlobal, PerfectHashAggregateLocal, PhysicalPerfectHashAggregate,
};
pub use pivot::PhysicalPivot;
pub use projection::PhysicalProjection;
pub use secure_view::PhysicalSecureView;
pub use remote_insert::{RemoteInsertInput, RemoteInsertPlan};
pub use remote_modify::{PhysicalRemoteModify, RemoteModifyTarget};
pub use result_collector::{
    SinkOrder,
    CollectedResult, CollectedRows, CollectorKind, PhysicalResultCollector, QueryResultMemoryType,
};
pub use sample::{BlockingSample, PhysicalReservoirSample, PhysicalStreamingSample};
pub use seq_scan::{
    DEFAULT_INDEX_SCAN_MAX_COUNT, DEFAULT_INDEX_SCAN_PERCENTAGE, PhysicalSeqScan, ScanExplainInfo,
    SeqScanLocal,
};
pub use streaming_window::{PhysicalStreamingWindow, StreamingWindowGlobalState, StreamingWindowState};
pub use table_inout::{InOutState, PhysicalTableInOutFunction};
pub use table_scan::{PhysicalTableScan, TableScanGlobal};
pub use top_n::{PhysicalTopN, TopNGlobalState, TopNHeap, TopNSourceState};
pub use ungrouped_aggregate::{AggregateStates, PhysicalUngroupedAggregate, UngroupedGlobal, UngroupedLocal};
pub use union::PhysicalUnion;
pub use unnest::{PhysicalUnnest, UnnestState};
pub use update::{PhysicalUpdate, UpdateGlobal};
pub use vacuum::{PhysicalVacuum, VacuumStatistics};
pub use verify_vector::{DebugVectorVerification, PhysicalVerifyVector, VerifyVectorState};
pub use window::{
    PhysicalWindow, WindowGlobalSinkState, WindowGlobalSourceState, WindowLocalSinkState,
    WindowLocalSourceState,
};
