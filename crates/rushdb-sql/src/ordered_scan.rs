//! Ordered pages: `ORDER BY col LIMIT k` over one label reads the label the
//! way a native ordered page does, instead of reading every match.
//!
//! `SELECT ... FROM logs WHERE service = 'cart' AND ts BETWEEN a AND b
//! ORDER BY ts DESC LIMIT 100` scanned every record of the window and kept
//! the best 100. The engine's ordered page walks the ordered index of `ts`
//! from the requested end, checks each record against the conditions' owner
//! set and stops at 100, when that reads fewer records than the matches
//! (`rushdb_query`'s order-first plan, chosen from exact counters). The
//! scan under the top-k now reads those records alone; the top-k above it
//! still orders and cuts them.
//!
//! The engine's conditions can be wider than the SQL filter (a strict bound
//! is read inclusive), so the scan checks the filter itself and reads a
//! longer page until it holds `k` rows that pass, or every match.

use std::fmt;
use std::sync::Arc;

use arrow::array::RecordBatch;
use datafusion::common::config::ConfigOptions;
use datafusion::common::tree_node::{Transformed, TreeNode};
use datafusion::common::{DataFusionError, Result as DFResult, Statistics};
use datafusion::execution::TaskContext;
use datafusion::physical_expr::expressions::Column;
use datafusion::physical_expr::PhysicalExpr;
use datafusion::physical_optimizer::PhysicalOptimizerRule;
use datafusion::physical_plan::filter::FilterExec;
use datafusion::physical_plan::projection::ProjectionExec;
use datafusion::physical_plan::sorts::sort::SortExec;
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, PlanProperties, SendableRecordBatchStream,
};

use crate::lookup_join::{RushScanExec, ScanTarget};
use crate::scan_provider::LabelLookup;

/// How much longer each further page is, when the last one held fewer than
/// `k` rows passing the filter.
const PAGE_GROWTH: usize = 4;

/// Replaces the label scan under a single-key top-k with an
/// [`OrderedScanExec`] when the page can be read in order.
#[derive(Debug, Default)]
pub(crate) struct OrderedScans;

impl PhysicalOptimizerRule for OrderedScans {
    fn optimize(
        &self,
        plan: Arc<dyn ExecutionPlan>,
        _config: &ConfigOptions,
    ) -> DFResult<Arc<dyn ExecutionPlan>> {
        plan.transform_up(|plan| {
            Ok(match ordered(&plan)? {
                Some(rewritten) => Transformed::yes(rewritten),
                None => Transformed::no(plan),
            })
        })
        .map(|transformed| transformed.data)
    }

    fn name(&self) -> &'static str {
        "rushdb_ordered_scans"
    }

    fn schema_check(&self) -> bool {
        true
    }
}

/// `plan` (a top-k) with its label scan read in order, or `None`.
fn ordered(plan: &Arc<dyn ExecutionPlan>) -> DFResult<Option<Arc<dyn ExecutionPlan>>> {
    let Some(sort) = plan.downcast_ref::<SortExec>() else {
        return Ok(None);
    };
    let (Some(fetch), [key]) = (sort.fetch(), sort.expr().as_ref()) else {
        return Ok(None);
    };
    let Some(column) = key.expr.downcast_ref::<Column>() else {
        return Ok(None);
    };
    // Down to the scan through projections of columns and one filter,
    // following the key's column.
    let mut index = column.index();
    let mut node = Arc::clone(sort.input());
    let mut predicate: Option<Arc<dyn PhysicalExpr>> = None;
    loop {
        if let Some(projection) = node.downcast_ref::<ProjectionExec>() {
            let Some(source) = projection
                .expr()
                .get(index)
                .and_then(|expr| expr.expr.downcast_ref::<Column>())
            else {
                return Ok(None);
            };
            index = source.index();
            node = Arc::clone(projection.input());
            continue;
        }
        if let Some(filter) = node.downcast_ref::<FilterExec>() {
            if predicate.is_some() {
                return Ok(None);
            }
            if let Some(projection) = filter.projection() {
                let Some(&source) = projection.get(index) else {
                    return Ok(None);
                };
                index = source;
            }
            predicate = Some(Arc::clone(filter.predicate()));
            node = Arc::clone(filter.input());
            continue;
        }
        break;
    }
    let Some(scan) = node.downcast_ref::<RushScanExec>() else {
        return Ok(None);
    };
    let ScanTarget::Label(label) = scan.target() else {
        return Ok(None);
    };
    let schema = scan.schema();
    let name = schema.field(index).name().clone();
    let Some((conditions, property)) = label.ordered_conditions(scan.filters(), &name) else {
        return Ok(None);
    };
    let ordered: Arc<dyn ExecutionPlan> = Arc::new(OrderedScanExec {
        label: label.clone(),
        projection: scan.projection().cloned(),
        filters: scan.filters().to_vec(),
        conditions,
        property,
        descending: key.options.descending,
        keep: fetch,
        predicate,
        properties: Arc::clone(scan.properties()),
    });
    // The same plan over the ordered scan.
    let rewritten = Arc::clone(plan).transform_down(|node| {
        Ok(if node.downcast_ref::<RushScanExec>().is_some() {
            Transformed::yes(Arc::clone(&ordered))
        } else {
            Transformed::no(node)
        })
    })?;
    Ok(Some(rewritten.data))
}

/// The records of a label scan's first `keep` matches in an order, read as
/// a native ordered page, with the scan's columns.
#[derive(Debug)]
pub(crate) struct OrderedScanExec {
    label: LabelLookup,
    projection: Option<Vec<usize>>,
    /// The scan's filters: their exact conjuncts are checked per row.
    filters: Vec<datafusion_expr::Expr>,
    /// The filters as native conditions (a superset of their rows).
    conditions: Vec<rushdb_query::Expr>,
    property: String,
    descending: bool,
    keep: usize,
    /// The filter above the scan, in the scan's columns: rows it drops do
    /// not count toward `keep`.
    predicate: Option<Arc<dyn PhysicalExpr>>,
    properties: Arc<PlanProperties>,
}

impl DisplayAs for OrderedScanExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "OrderedScanExec: label={}, order={} {}, keep={}",
            self.label.label(),
            self.property,
            if self.descending { "desc" } else { "asc" },
            self.keep
        )
    }
}

impl ExecutionPlan for OrderedScanExec {
    fn name(&self) -> &'static str {
        "OrderedScanExec"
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
        _partition: usize,
        _context: Arc<TaskContext>,
    ) -> DFResult<SendableRecordBatchStream> {
        let batch = self.read();
        Ok(Box::pin(RecordBatchStreamAdapter::new(
            self.schema(),
            futures::stream::iter(std::iter::once(batch)),
        )))
    }

    fn partition_statistics(&self, _partition: Option<usize>) -> DFResult<Arc<Statistics>> {
        Ok(Arc::new(Statistics::new_unknown(&self.schema())))
    }
}

impl OrderedScanExec {
    /// The page's rows: pages of growing length until one holds `keep`
    /// rows that pass the filter, or every match.
    fn read(&self) -> DFResult<RecordBatch> {
        let keep = self.keep.max(1);
        let mut length = keep;
        loop {
            if self.label.expired() {
                return Err(DataFusionError::External(Box::new(
                    crate::SqlError::Cancelled,
                )));
            }
            let mut ordinals = self.label.ordered_page(
                &self.conditions,
                &self.property,
                self.descending,
                length,
            )?;
            let every_match = ordinals.len() < length;
            ordinals.sort_unstable();
            let (batch, _, _) =
                self.label
                    .fetch_ordinals(ordinals, self.projection.as_ref(), &self.filters)?;
            let passing = match &self.predicate {
                Some(predicate) => {
                    let mask = predicate.evaluate(&batch)?.into_array(batch.num_rows())?;
                    // Rows the predicate holds for (a null is not one).
                    arrow::array::as_boolean_array(&mask).true_count()
                }
                None => batch.num_rows(),
            };
            if every_match || passing >= keep {
                return Ok(batch);
            }
            length = length.saturating_mul(PAGE_GROWTH);
        }
    }
}
