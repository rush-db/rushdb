//! Query planner and executor over the LMPG state.
//!
//! Turns a [`SearchRequest`] into an access path (`index_candidates`), executes
//! it against a pinned snapshot, and falls back to a full scan whenever a
//! predicate cannot be served exactly by the maintained indexes. Every index
//! path is required to return exactly what the forced-scan path returns; the
//! differential tests in `tests/planner_differential.rs` enforce that.
//!
//! Where code goes:
//! - this file: the module list, the public re-exports and `QuerySnapshot`;
//! - `request.rs`: request and result types;
//! - `find.rs`: the `find_records` family and its budgets;
//! - `collect.rs`: related records (collections, existence, counts,
//!   traversal);
//! - `eval.rs`: expression and predicate evaluation and value comparisons;
//! - planning, scans, aggregation and the rest: their own modules.
use rushdb_lmpg::reader::try_access as access;
use rushdb_lmpg::reconstruct;
use std::sync::Arc;
/// Caller-owned snapshot used for query execution and result shaping.
pub type QuerySnapshot = Arc<rushdb_storage::ReadView>;
use equality::any_element;
use rushdb_lmpg::{Lmpg, LmpgError};
use rushdb_types::model::{LogicalType, TypeState};
use rushdb_types::types::doc_equals_literal;
use rushdb_types::value::{
    infer_scalar, scalar_cmp as canonical_scalar_cmp, scalar_equal, Scalar, ID_FIELD,
};
use serde_json::{Map, Value as Json};

mod adjacency;
mod aggregate_budget;
mod aggregate_rows;
mod aggregate_scan;
mod budget;
mod columns;
pub use budget::Budget;
use budget::{Cap, WorkingSet};
mod aggregate_catalog;
mod aggregation;
mod cycle;
mod equality;
mod expand;
mod field_types;
#[cfg(test)]
use aggregation::exact_f64;
pub use aggregation::MAX_AGGREGATE_BUCKETS;
pub use aggregation::{
    aggregate, aggregate_in_view, aggregate_to_rows, aggregate_to_rows_in_view,
    aggregate_to_rows_in_view_with_budget, aggregate_with_cancel, aggregate_with_cancel_in_view,
};
use field_types::type_held;
mod matches;
mod order;
mod page;
mod path;
pub use path::{shortest_path, PathRequest};
mod planned;
mod planner;
mod point_fields;
mod projection;
pub use matches::{explain_order, OrderExplain};
use matches::{filtered_row, is_match, run_matches, walk_total, OrderRow};
pub use point_fields::PointFields;
mod property_predicate;
pub use hex::hex_decode_16;
pub use index_access::explain_index;
pub use planned::{planned_candidates, PlannedCandidates};
use planner::index_candidates_with_budget;
pub use planner::{
    explain_cardinality, explain_expansion, explain_range_selectivity, explain_walk,
    unindexed_walks_total, UNINDEXED_WALK_THRESHOLD,
};
pub use property_predicate::{matches_properties, parse_property_predicate};
/// CHK-1: what a query names that its snapshot does not hold.
pub mod catalog_check;
pub mod datetime;
pub mod document;
mod hex;
mod index_access;
mod scan;
/// Spatial predicates: regions points are tested against.
pub mod spatial;
mod stats_cache;
pub use document::{ParsedQuery, QueryDocumentError};

#[cfg(test)]
mod index_planner_tests;
#[cfg(test)]
mod order_tests;

mod request;
pub use request::{
    AggregateRequest, CollectSpec, Direction, Expr, FieldPred, GroupBucket, OutputExpr, Page,
    Pagination, QueryError, RelatedExpr, RelatedSpec, SearchRequest, TimeBucketSpec, TimeUnit,
    TraversalStep, MAX_AVG_PRECISION, MISSING_SENTINEL,
};
mod find;
#[cfg(any(test, feature = "test-support"))]
pub use find::find_records_streaming;
use find::{cancel_probe, check_walk_budget, sort_ordered_rows, working_set_budget};
pub use find::{
    find_records, find_records_in_view, find_records_in_view_with_budget,
    find_records_streaming_with_total, find_records_with_cancel, matching_ordinals,
    matching_ordinals_first,
};
mod collect;
use collect::{
    alias_field_values, attach_collects_with_budget, count_related, related_exists,
    related_specs_from_where,
};
mod eval;
use eval::{
    canonical_id, eval_expr_ctx, eval_pred, json_value_cmp, raw_field, resolve_field, scalar_cmp,
};
pub use eval::{normalize, EvalCtx};
