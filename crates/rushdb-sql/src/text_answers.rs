//! Text joins answered inside the text index, from its included columns.
//!
//! A `text_search` call joined to its index's label on `__id` reads every
//! hit's record (`lookup_join.rs`). When what the statement asks of the
//! label is only a few columns the index keeps next to its documents
//! (`CREATE INDEX … USING TEXT INCLUDE (…)`), the index answers it itself:
//!
//! - `count(*)`, alone or `GROUP BY` included columns (a datetime cut by
//!   `date_trunc` too), counted over the matching documents;
//! - `ORDER BY <included column> LIMIT k`: the first `k` documents by the
//!   column, whose records alone are read.
//!
//! Filters on the label must be conditions on included columns; they become
//! part of the index query. The index answers only when it holds exactly
//! the records of the statement's snapshot (`TextIndexes::scan`), and the
//! call's limit keeps every match; otherwise the join runs as planned.

use std::fmt;
use std::ops::Bound;
use std::sync::Arc;

use arrow::array::{ArrayRef, RecordBatch};
use arrow::datatypes::{DataType, SchemaRef};
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{DataFusionError, Result as DFResult, ScalarValue, Statistics};
use datafusion::execution::TaskContext;
use datafusion::physical_expr::expressions::{Column, Literal};
use datafusion::physical_expr::{PhysicalExpr, ScalarFunctionExpr};
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_plan::aggregates::{AggregateExec, AggregateMode};
use datafusion::physical_plan::coop::CooperativeExec;
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties, SendableRecordBatchStream,
};
use datafusion_expr::{Expr, Operator};
use rushdb_textsearch::{
    ColumnFilter, ColumnValue, GroupKey, ScanAnswer, ScanResult, TextScan, ALL_HITS,
};
use rushdb_types::index::IncludedColumn;
use rushdb_types::model::LogicalType;

use crate::lookup_join::TextJoinExec;
use crate::text_search::TextHits;

/// Microseconds in each `date_trunc` unit an index can bucket by.
const BUCKETS: [(&str, i64); 4] = [
    ("second", 1_000_000),
    ("minute", 60_000_000),
    ("hour", 3_600_000_000),
    ("day", 86_400_000_000),
];

/// Replaces an aggregate or a top-k over a text join with a
/// [`TextAnswerExec`] when the index can answer it.
#[derive(Debug, Default)]
pub(crate) struct TextAnswers;

impl PhysicalOptimizerRule for TextAnswers {
    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        _config: &ConfigOptions,
    ) -> DFResult<Arc<dyn ExecutionPlan>> {
        plan.transform_down(|plan| {
            Ok(match aggregate(&plan)?.or(top(&plan)?) {
                Some(answered) => Transformed::yes(answered),
                None => Transformed::no(plan),
            })
        })
        .map(|transformed| transformed.data)
    }

    fn name(&self) -> &'static str {
        "rushdb_text_answers"
    }

    fn schema_check(&self) -> bool {
        true
    }
}

/// A text join and what its index includes.
struct Joined<'p> {
    join: &'p TextJoinExec,
    plan: Arc<dyn ExecutionPlan>,
    include: Vec<IncludedColumn>,
    hits: Arc<TextHits>,
}

impl Joined<'_> {
    /// The included column output column `index` of the join reads, when
    /// it reads one the label still holds as the column's type.
    fn included(&self, index: usize) -> Option<IncludedColumn> {
        let Some(Ok(scan_column)) = self.join.source(index) else {
            return None;
        };
        let name = self.join.scan().schema().field(scan_column).name().clone();
        self.included_named(&name)
    }

    fn included_named(&self, name: &str) -> Option<IncludedColumn> {
        let property = rushdb_types::value::normalize_name(name);
        let column = self
            .include
            .iter()
            .find(|column| column.property == property)?;
        (self.join.label().single_type(name) == Some(column.ty)).then(|| column.clone())
    }

    /// The label scan's filters as conditions on included columns; `None`
    /// when one is anything else.
    fn filters(&self) -> Option<Vec<ColumnFilter>> {
        let mut filters = Vec::new();
        for filter in self.join.scan().filters() {
            for conjunct in datafusion_expr::utils::split_conjunction(filter) {
                filters.push(self.filter(conjunct)?);
            }
        }
        Some(filters)
    }

    fn filter(&self, conjunct: &Expr) -> Option<ColumnFilter> {
        match conjunct {
            Expr::InList(list) if !list.negated => {
                let Expr::Column(column) = list.expr.as_ref() else {
                    return None;
                };
                let included = self.included_named(&column.name)?;
                let values = list
                    .list
                    .iter()
                    .map(|item| match item {
                        Expr::Literal(literal, _) => value(literal, included.ty),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()?;
                Some(ColumnFilter::In {
                    property: included.property,
                    values,
                })
            }
            // A short `IN` list reaches here as equalities joined by `OR`.
            Expr::BinaryExpr(binary) if binary.op == Operator::Or => {
                let (
                    Some(ColumnFilter::In {
                        property,
                        mut values,
                    }),
                    Some(ColumnFilter::In {
                        property: other,
                        values: more,
                    }),
                ) = (self.filter(&binary.left), self.filter(&binary.right))
                else {
                    return None;
                };
                if property != other {
                    return None;
                }
                values.extend(more);
                Some(ColumnFilter::In { property, values })
            }
            Expr::BinaryExpr(binary) => {
                let (column, op, lit) = match (binary.left.as_ref(), binary.right.as_ref()) {
                    (Expr::Column(column), Expr::Literal(lit, _)) => (column, binary.op, lit),
                    (Expr::Literal(lit, _), Expr::Column(column)) => {
                        (column, binary.op.swap()?, lit)
                    }
                    _ => return None,
                };
                let included = self.included_named(&column.name)?;
                let value = value(lit, included.ty)?;
                // Text is compared for equality only: its order is the
                // index's bytes, which SQL's collation need not be.
                if included.ty == LogicalType::Utf8 && op != Operator::Eq {
                    return None;
                }
                let property = included.property;
                Some(match op {
                    Operator::Eq => ColumnFilter::In {
                        property,
                        values: vec![value],
                    },
                    Operator::Gt => range(property, Bound::Excluded(value), Bound::Unbounded),
                    Operator::GtEq => range(property, Bound::Included(value), Bound::Unbounded),
                    Operator::Lt => range(property, Bound::Unbounded, Bound::Excluded(value)),
                    Operator::LtEq => range(property, Bound::Unbounded, Bound::Included(value)),
                    _ => return None,
                })
            }
            _ => None,
        }
    }
}

fn range(property: String, lower: Bound<ColumnValue>, upper: Bound<ColumnValue>) -> ColumnFilter {
    ColumnFilter::Range {
        property,
        lower,
        upper,
    }
}

/// `lit` as a value of a column of type `ty`, when it compares as one.
fn value(lit: &ScalarValue, ty: LogicalType) -> Option<ColumnValue> {
    Some(match (ty, lit) {
        (
            LogicalType::Utf8,
            ScalarValue::Utf8(Some(text))
            | ScalarValue::LargeUtf8(Some(text))
            | ScalarValue::Utf8View(Some(text)),
        ) => ColumnValue::Text(text.clone()),
        (LogicalType::Int64, ScalarValue::Int64(Some(number))) => ColumnValue::Int(*number),
        (LogicalType::Int64, ScalarValue::Int32(Some(number))) => {
            ColumnValue::Int(i64::from(*number))
        }
        (LogicalType::Float64, ScalarValue::Float64(Some(number))) => ColumnValue::Float(*number),
        (LogicalType::Boolean, ScalarValue::Boolean(Some(flag))) => ColumnValue::Bool(*flag),
        (LogicalType::DateTime, ScalarValue::TimestampMicrosecond(Some(micros), Some(_))) => {
            ColumnValue::Micros(*micros)
        }
        (LogicalType::DateTime, ScalarValue::TimestampNanosecond(Some(nanos), Some(_)))
            if nanos % 1_000 == 0 =>
        {
            ColumnValue::Micros(nanos / 1_000)
        }
        (LogicalType::Date, ScalarValue::Date32(Some(days))) => {
            ColumnValue::Micros(i64::from(*days) * 86_400_000_000)
        }
        _ => return None,
    })
}

/// The text join under `node` through projections of columns (and a
/// `date_trunc` of one), with the join output column `index` reads and the
/// bucket a `date_trunc` cut it to.
fn joined_under(
    node: &Arc<dyn ExecutionPlan>,
    mut index: usize,
) -> Option<(Arc<dyn ExecutionPlan>, usize, Option<i64>)> {
    let mut node = Arc::clone(node);
    let mut bucket = None;
    loop {
        if let Some(cooperative) = node.downcast_ref::<CooperativeExec>() {
            node = Arc::clone(cooperative.input());
            continue;
        }
        if let Some(projection) = node.downcast_ref::<ProjectionExec>() {
            let expr = &projection.expr().get(index)?.expr;
            let (column, cut) = column_of(expr)?;
            if cut.is_some() {
                if bucket.is_some() {
                    return None;
                }
                bucket = cut;
            }
            index = column;
            node = Arc::clone(projection.input());
            continue;
        }
        return node
            .downcast_ref::<TextJoinExec>()
            .is_some()
            .then_some((node, index, bucket));
    }
}

/// The column `expr` reads, and the bucket of a `date_trunc` over it.
fn column_of(expr: &Arc<dyn PhysicalExpr>) -> Option<(usize, Option<i64>)> {
    if let Some(column) = expr.downcast_ref::<Column>() {
        return Some((column.index(), None));
    }
    let function = expr.downcast_ref::<ScalarFunctionExpr>()?;
    let [unit, column] = function.args() else {
        return None;
    };
    if function.name() != "date_trunc" {
        return None;
    }
    let ScalarValue::Utf8(Some(unit)) = unit.downcast_ref::<Literal>()?.value() else {
        return None;
    };
    let (_, width) = BUCKETS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(unit))?;
    Some((column.downcast_ref::<Column>()?.index(), Some(*width)))
}

/// The join under `node` and its index's included columns, when the index
/// includes any and covers the joined label.
fn joined(join_plan: &Arc<dyn ExecutionPlan>) -> DFResult<Option<Joined<'_>>> {
    let Some(join) = join_plan.downcast_ref::<TextJoinExec>() else {
        return Ok(None);
    };
    // A limit pushed into the join keeps only its first rows: the index
    // would count or order every match.
    if join.fetch().is_some() {
        return Ok(None);
    }
    let text = join.hits()?;
    let hits = Arc::clone(text.hits());
    let def = rushdb_lmpg::index::by_name(hits.snapshot.as_ref(), hits.tenant, &hits.call.index)
        .map_err(|error| DataFusionError::External(Box::new(error)))?;
    let Some(def) = def.filter(|def| !def.include.is_empty() && def.label == join.label().label())
    else {
        return Ok(None);
    };
    Ok(Some(Joined {
        join,
        plan: Arc::clone(join_plan),
        include: def.include,
        hits,
    }))
}

/// `plan`, a `count(*)` aggregate over a text join, answered by the index.
fn aggregate(plan: &Arc<dyn ExecutionPlan>) -> DFResult<Option<Arc<dyn ExecutionPlan>>> {
    let Some(aggregate) = plan.downcast_ref::<AggregateExec>() else {
        return Ok(None);
    };
    if !matches!(
        aggregate.mode(),
        AggregateMode::Single | AggregateMode::SinglePartitioned
    ) || !aggregate.group_expr().is_single()
        || aggregate.filter_expr().iter().any(Option::is_some)
    {
        return Ok(None);
    }
    // Every aggregate counts rows: `count(*)` (a count of a literal).
    let counts_rows = aggregate.aggr_expr().iter().all(|aggr| {
        aggr.fun().name() == "count"
            && !aggr.is_distinct()
            && matches!(
                aggr.expressions().as_slice(),
                [arg] if arg
                    .downcast_ref::<Literal>()
                    .is_some_and(|lit| !lit.value().is_null())
            )
    });
    if !counts_rows || aggregate.aggr_expr().is_empty() {
        return Ok(None);
    }
    // The keys, each an included column of the join (cut by `date_trunc`).
    let input = aggregate.input();
    let mut keys = Vec::new();
    let mut join_plan: Option<Arc<dyn ExecutionPlan>> = None;
    for (expr, _) in aggregate.group_expr().expr() {
        let Some((column, cut)) = column_of(expr) else {
            return Ok(None);
        };
        let Some((under, index, bucket)) = joined_under(input, column) else {
            return Ok(None);
        };
        if cut.is_some() && bucket.is_some() {
            return Ok(None);
        }
        keys.push((index, cut.or(bucket)));
        join_plan = Some(under);
    }
    // No key: the input is the join, under projections.
    let Some(join_plan) = join_plan.or_else(|| bare_join(input)) else {
        return Ok(None);
    };
    let Some(joined) = joined(&join_plan)? else {
        return Ok(None);
    };
    let Some(filters) = joined.filters() else {
        return Ok(None);
    };
    let mut group_keys = Vec::new();
    for (index, bucket) in keys {
        let Some(column) = joined.included(index) else {
            return Ok(None);
        };
        if bucket.is_some() && column.ty != LogicalType::DateTime {
            return Ok(None);
        }
        group_keys.push(GroupKey {
            property: column.property,
            bucket_micros: bucket,
        });
    }
    let answer = if group_keys.is_empty() {
        ScanAnswer::Count
    } else {
        ScanAnswer::Groups(group_keys)
    };
    Ok(Some(Arc::new(TextAnswerExec {
        hits: joined.hits,
        filters,
        answer,
        counts: aggregate.aggr_expr().len(),
        fallback: Arc::clone(plan),
        properties: Arc::clone(plan.properties()),
    })))
}

/// The text join `node` is, under projections and cooperative wrappers.
fn bare_join(node: &Arc<dyn ExecutionPlan>) -> Option<Arc<dyn ExecutionPlan>> {
    let mut node = Arc::clone(node);
    loop {
        if let Some(cooperative) = node.downcast_ref::<CooperativeExec>() {
            node = Arc::clone(cooperative.input());
        } else if let Some(projection) = node.downcast_ref::<ProjectionExec>() {
            node = Arc::clone(projection.input());
        } else {
            return node
                .downcast_ref::<TextJoinExec>()
                .is_some()
                .then_some(node);
        }
    }
}

/// `plan`, a top-k by an included column over a text join, with the join
/// read as the index's first `k` documents by that column.
fn top(plan: &Arc<dyn ExecutionPlan>) -> DFResult<Option<Arc<dyn ExecutionPlan>>> {
    let Some(sort) = plan.downcast_ref::<SortExec>() else {
        return Ok(None);
    };
    let (Some(k), [key]) = (sort.fetch(), sort.expr().as_ref()) else {
        return Ok(None);
    };
    let Some((column, None)) = column_of(&key.expr) else {
        return Ok(None);
    };
    let Some((join_plan, index, None)) = joined_under(sort.input(), column) else {
        return Ok(None);
    };
    let Some(joined) = joined(&join_plan)? else {
        return Ok(None);
    };
    let Some(order) = joined.included(index) else {
        return Ok(None);
    };
    if !matches!(
        order.ty,
        LogicalType::Int64 | LogicalType::Float64 | LogicalType::DateTime | LogicalType::Date
    ) {
        return Ok(None);
    }
    let Some(filters) = joined.filters() else {
        return Ok(None);
    };
    // The index orders the documents holding a value; a condition on the
    // column keeps the others (SQL's nulls) out of the result too.
    let constrained = filters.iter().any(|filter| match filter {
        ColumnFilter::In { property, .. } | ColumnFilter::Range { property, .. } => {
            *property == order.property
        }
    });
    // The join's hit columns: the record id only (a score needs the
    // ranking this read skips).
    if !constrained || joined.join.hits()?.column(1).is_some() {
        return Ok(None);
    }
    let answered: Arc<dyn ExecutionPlan> = Arc::new(TextAnswerExec {
        hits: Arc::clone(&joined.hits),
        filters,
        answer: ScanAnswer::Top {
            property: order.property,
            descending: key.options.descending,
            k,
        },
        counts: 0,
        fallback: Arc::clone(&joined.plan),
        properties: Arc::clone(joined.plan.properties()),
    });
    let join_plan = joined.plan;
    let rewritten = Arc::clone(plan).transform_down(|node| {
        Ok(if Arc::ptr_eq(&node, &join_plan) {
            Transformed::yes(Arc::clone(&answered))
        } else {
            Transformed::no(node)
        })
    })?;
    Ok(Some(rewritten.data))
}

/// A text join (or an aggregate over one) answered by the text index, or
/// by `fallback` (the plan it replaces) when the index does not answer.
#[derive(Debug)]
pub(crate) struct TextAnswerExec {
    hits: Arc<TextHits>,
    filters: Vec<ColumnFilter>,
    answer: ScanAnswer,
    /// `count(*)` columns after the keys (an aggregate's answer).
    counts: usize,
    fallback: Arc<dyn ExecutionPlan>,
    properties: Arc<PlanProperties>,
}

impl DisplayAs for TextAnswerExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TextAnswerExec: index={}, ", self.hits.call.index)?;
        match &self.answer {
            ScanAnswer::Count => write!(f, "count")?,
            ScanAnswer::Groups(keys) => {
                let keys: Vec<&str> = keys.iter().map(|key| key.property.as_str()).collect();
                write!(f, "groups=[{}]", keys.join(", "))?;
            }
            ScanAnswer::Top {
                property,
                descending,
                k,
            } => write!(
                f,
                "top={k} by {property} {}",
                if *descending { "desc" } else { "asc" }
            )?,
        }
        write!(f, ", filters={}", self.filters.len())
    }
}

impl ExecutionPlan for TextAnswerExec {
    fn name(&self) -> &'static str {
        "TextAnswerExec"
    }

    fn properties(&self) -> &Arc<PlanProperties> {
        &self.properties
    }

    fn children(&self) -> Vec<&Arc<dyn ExecutionPlan>> {
        Vec::new()
    }

    fn with_new_children(
        self: Arc<Self>,
        _children: Vec<Arc<dyn ExecutionPlan>>,
    ) -> DFResult<Arc<dyn ExecutionPlan>> {
        Ok(self)
    }

    fn execute(
        &self,
        partition: usize,
        context: Arc<TaskContext>,
    ) -> DFResult<SendableRecordBatchStream> {
        let Some(result) = self.answered()? else {
            return self.fallback.execute(partition, context);
        };
        let batch = match result {
            ScanResult::Count(count) => self.groups_batch(&[(Vec::new(), count)])?,
            ScanResult::Groups(groups) => self.groups_batch(&groups)?,
            ScanResult::Top(rows) => self.top_batch(&rows)?,
        };
        Ok(Box::pin(RecordBatchStreamAdapter::new(
            self.schema(),
            futures::stream::iter(std::iter::once(Ok(batch))),
        )))
    }

    fn partition_statistics(&self, _partition: Option<usize>) -> DFResult<Arc<Statistics>> {
        Ok(Arc::new(Statistics::new_unknown(&self.schema())))
    }
}

impl TextAnswerExec {
    /// The index's answer, or `None` when the records must be read: the
    /// index is not at the snapshot, or the call's limit cuts its matches.
    fn answered(&self) -> DFResult<Option<ScanResult>> {
        let call = &self.hits.call;
        let scan = |filters: Vec<ColumnFilter>, answer: ScanAnswer| {
            if self.hits.limits.expired() {
                return Err(DataFusionError::External(Box::new(
                    crate::SqlError::Cancelled,
                )));
            }
            call.text
                .scan(
                    self.hits.tenant,
                    &self.hits.snapshot,
                    &TextScan {
                        index: &call.index,
                        query: &call.query,
                        opts: call.opts,
                        filters,
                        answer,
                    },
                )
                .or_else(|error| crate::text_search::failed(error.to_string()))
        };
        if call.limit != ALL_HITS {
            match scan(Vec::new(), ScanAnswer::Count)? {
                Some(ScanResult::Count(matches))
                    if usize::try_from(matches).is_ok_and(|matches| matches <= call.limit) => {}
                _ => return Ok(None),
            }
        }
        scan(self.filters.clone(), self.answer.clone())
    }

    /// An aggregate's rows: each group's key values, then its count in
    /// every `count(*)` column.
    fn groups_batch(&self, groups: &[(Vec<Option<ColumnValue>>, u64)]) -> DFResult<RecordBatch> {
        let schema = self.schema();
        let keys = schema.fields().len() - self.counts;
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(schema.fields().len());
        for (at, field) in schema.fields().iter().enumerate() {
            let scalars = groups
                .iter()
                .map(|(key, count)| {
                    if at < keys {
                        scalar(key.get(at).and_then(Option::as_ref), field.data_type())
                    } else {
                        ScalarValue::Int64(Some(i64::try_from(*count).unwrap_or(i64::MAX)))
                            .cast_to(field.data_type())
                    }
                })
                .collect::<DFResult<Vec<_>>>()?;
            columns.push(if scalars.is_empty() {
                arrow::array::new_empty_array(field.data_type())
            } else {
                ScalarValue::iter_to_array(scalars)?
            });
        }
        Ok(RecordBatch::try_new_with_options(
            schema,
            columns,
            &arrow::array::RecordBatchOptions::new().with_row_count(Some(groups.len())),
        )?)
    }

    /// The join's rows of the index's first documents, in their order.
    fn top_batch(&self, rows: &[(u64, ColumnValue)]) -> DFResult<RecordBatch> {
        let join = self
            .fallback
            .downcast_ref::<TextJoinExec>()
            .ok_or_else(|| {
                DataFusionError::Internal("a top-k answer replaces a text join".into())
            })?;
        let mut ordinals: Vec<u64> = rows.iter().map(|(owner, _)| *owner).collect();
        ordinals.sort_unstable();
        ordinals.dedup();
        let scan = join.scan();
        let (found, ids, found_ordinals) =
            join.label()
                .fetch_ordinals(ordinals, scan.projection(), scan.filters())?;
        // Back in the index's order.
        let position: std::collections::HashMap<u64, usize> = rows
            .iter()
            .enumerate()
            .map(|(at, (owner, _))| (*owner, at))
            .collect();
        let mut order: Vec<(usize, u32)> = found_ordinals
            .iter()
            .enumerate()
            .filter_map(|(at, ordinal)| Some((*position.get(ordinal)?, u32::try_from(at).ok()?)))
            .collect();
        order.sort_unstable();
        let take =
            arrow::array::UInt32Array::from(order.iter().map(|&(_, at)| at).collect::<Vec<_>>());
        let scan_columns: Vec<ArrayRef> = found
            .columns()
            .iter()
            .map(|column| Ok(arrow::compute::take(column, &take, None)?))
            .collect::<DFResult<_>>()?;
        let ids: Vec<String> = order
            .iter()
            .map(|&(_, at)| ids[at as usize].clone())
            .collect();
        // The hit columns hold the record id only (no score).
        let hit_rows: Vec<usize> = (0..order.len()).collect();
        let text_columns = join.hits()?.output(&hit_rows, &ids)?.columns().to_vec();
        join.joined(scan_columns, text_columns, order.len())
    }

    fn schema(&self) -> SchemaRef {
        self.fallback.schema()
    }
}

/// `value` as a scalar of `data_type` (a null for no value).
fn scalar(value: Option<&ColumnValue>, data_type: &DataType) -> DFResult<ScalarValue> {
    let Some(value) = value else {
        return ScalarValue::try_from(data_type);
    };
    let scalar = match (value, data_type) {
        (ColumnValue::Micros(micros), DataType::Timestamp(_, zone)) => {
            ScalarValue::TimestampMicrosecond(Some(*micros), zone.clone())
        }
        (ColumnValue::Micros(micros), DataType::Date32) => ScalarValue::Date32(Some(
            i32::try_from(micros.div_euclid(86_400_000_000))
                .map_err(|_| DataFusionError::Internal(format!("date out of range: {micros}")))?,
        )),
        (ColumnValue::Micros(micros), _) => ScalarValue::Int64(Some(*micros)),
        (ColumnValue::Text(text), _) => ScalarValue::Utf8(Some(text.clone())),
        (ColumnValue::Int(number), _) => ScalarValue::Int64(Some(*number)),
        (ColumnValue::Float(number), _) => ScalarValue::Float64(Some(*number)),
        (ColumnValue::Bool(flag), _) => ScalarValue::Boolean(Some(*flag)),
    };
    scalar.cast_to(data_type)
}
