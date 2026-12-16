//! `text_search(index, query [, limit [, options]])`: the BM25 hits of a text
//! index as a table `(id TEXT, score DOUBLE)`, best first, searched at the
//! statement's pinned snapshot. Join it to a label table on `__id`:
//!
//! ```sql
//! SELECT d.title, t.score
//! FROM text_search('docs', 'quick fox', 20) AS t JOIN doc d ON d.__id = t.id
//! ORDER BY t.score DESC
//! ```
//!
//! `limit` defaults to 10; `options` is JSON text such as
//! `'{"allTerms": true}'` or `'{"phrase": true}'`. Arguments are literals
//! (the search runs while the statement is planned).
//!
//! The search keeps each hit's record ordinal; the record ids are resolved
//! only when the table is read. Joined to a label on `__id`, the join
//! fetches the records by ordinal instead (`lookup_join.rs`).

use std::fmt;
use std::sync::Arc;

use arrow::array::{ArrayRef, Float64Array, RecordBatchOptions, StringArray};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use datafusion::catalog::{Session, TableFunctionArgs, TableFunctionImpl, TableProvider};
use datafusion::common::{DataFusionError, Result, ScalarValue, Statistics};
use datafusion::execution::context::SessionContext;
use datafusion::execution::TaskContext;
use datafusion::logical_expr::{Expr, TableType};
use datafusion::physical_expr::EquivalenceProperties;
use datafusion::physical_plan::execution_plan::{Boundedness, EmissionType};
use datafusion::physical_plan::stream::RecordBatchStreamAdapter;
use datafusion::physical_plan::{
    DisplayAs, DisplayFormatType, ExecutionPlan, Partitioning, PlanProperties,
    SendableRecordBatchStream,
};
use rushdb_lmpg::reader::try_access as access;
use rushdb_lmpg::Lmpg;
use rushdb_storage::ReadView;
use rushdb_textsearch::{LexicalOptions, TextIndexes, TextQuery};
use rushdb_types::ids::TenantId;

/// Hits returned when the call names no limit.
const DEFAULT_LIMIT: usize = 10;

/// Hits resolved to record ids per output batch.
const HITS_PER_BATCH: usize = 4096;

/// The column holding each hit's record id.
pub(crate) const ID_COLUMN: &str = "id";

/// Register `text_search` on `context`, searching `text` at `snapshot`.
/// Without text indexes (`None`) the function exists but every call fails,
/// so statements still plan the same way everywhere.
pub(crate) fn install(
    context: &SessionContext,
    lmpg: &Lmpg,
    snapshot: &Arc<ReadView>,
    text: Option<&Arc<TextIndexes>>,
) {
    context.register_udtf(
        "text_search",
        Arc::new(TextSearchFunction {
            text: text.cloned(),
            limits: lmpg.limits(),
            tenant: lmpg.tenant,
            snapshot: Arc::clone(snapshot),
        }),
    );
}

/// A `text_search` call that was invalid or whose search failed.
#[derive(Debug)]
pub(crate) struct TextSearchError(String);

impl std::fmt::Display for TextSearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TextSearchError {}

pub(crate) fn failed<T>(message: String) -> Result<T> {
    Err(DataFusionError::External(Box::new(TextSearchError(
        message,
    ))))
}

struct TextSearchFunction {
    text: Option<Arc<TextIndexes>>,
    /// The request's bounds: its deadline stops the call.
    limits: rushdb_lmpg::QueryLimits,
    tenant: TenantId,
    snapshot: Arc<ReadView>,
}

impl std::fmt::Debug for TextSearchFunction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("text_search")
    }
}

impl TableFunctionImpl for TextSearchFunction {
    fn call_with_args(&self, args: TableFunctionArgs) -> Result<Arc<dyn TableProvider>> {
        let exprs = args.exprs();
        if !(2..=4).contains(&exprs.len()) {
            return failed(
                "text_search(index, query [, limit [, options]]) takes 2 to 4 arguments".into(),
            );
        }
        let index = text_argument(&exprs[0], "index")?;
        let query = text_argument(&exprs[1], "query")?;
        let limit = match exprs.get(2) {
            None => DEFAULT_LIMIT,
            Some(expr) => limit_argument(expr)?,
        };
        let opts = match exprs.get(3) {
            None => query_syntax(),
            Some(expr) => options_argument(&text_argument(expr, "options")?)?,
        };
        let Some(text) = &self.text else {
            return failed("text_search is unavailable in this context".into());
        };
        // The index answers from its own segments, not from keys a commit
        // can be checked against: a statement that searches depends on all
        // of its tenant's data.
        self.snapshot.record_opaque_read();
        expired(self.limits)?;
        // A search of no hits checks the call while the statement is
        // planned (the index, its state, the query); the hits are searched
        // when they are first read.
        text.search(
            self.tenant,
            &self.snapshot,
            TextQuery {
                index: &index,
                query: &query,
                opts,
                top_k: 0,
                count: false,
            },
            None,
        )
        .or_else(|error| failed(error.to_string()))?;
        Ok(Arc::new(TextHitsTable {
            hits: Arc::new(TextHits {
                call: TextCall {
                    text: Arc::clone(text),
                    index,
                    query,
                    opts,
                    limit,
                },
                found: std::sync::OnceLock::new(),
                limits: self.limits,
                tenant: self.tenant,
                snapshot: Arc::clone(&self.snapshot),
            }),
            schema: Arc::new(Schema::new(vec![
                Field::new(ID_COLUMN, DataType::Utf8, false),
                Field::new("score", DataType::Float64, false),
            ])),
        }))
    }
}

/// A `text_search` call's arguments.
pub(crate) struct TextCall {
    pub(crate) text: Arc<TextIndexes>,
    pub(crate) index: String,
    pub(crate) query: String,
    pub(crate) opts: LexicalOptions,
    pub(crate) limit: usize,
}

/// A call's hits, best first: each hit's record ordinal and score.
pub(crate) struct Found {
    pub(crate) owners: Vec<u64>,
    pub(crate) scores: Vec<f64>,
}

/// One call: its arguments, the snapshot it reads, and its hits once
/// searched.
pub(crate) struct TextHits {
    pub(crate) call: TextCall,
    found: std::sync::OnceLock<std::result::Result<Found, String>>,
    pub(crate) limits: rushdb_lmpg::QueryLimits,
    pub(crate) tenant: TenantId,
    pub(crate) snapshot: Arc<ReadView>,
}

impl fmt::Debug for TextHits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TextHits({}, {:?})", self.call.index, self.call.query)
    }
}

impl TextHits {
    /// The call's hits, searched on first use.
    pub(crate) fn found(&self) -> Result<&Found> {
        expired(self.limits)?;
        let found = self.found.get_or_init(|| {
            self.call
                .text
                .search(
                    self.tenant,
                    &self.snapshot,
                    TextQuery {
                        index: &self.call.index,
                        query: &self.call.query,
                        opts: self.call.opts,
                        top_k: self.call.limit,
                        count: false,
                    },
                    None,
                )
                .map(|found| {
                    let (owners, scores) = found
                        .hits
                        .into_iter()
                        .map(|hit| (hit.owner_ord, hit.score))
                        .unzip();
                    Found { owners, scores }
                })
                .map_err(|error| error.to_string())
        });
        // The search runs to its end; past the deadline nothing is read.
        expired(self.limits)?;
        found.as_ref().or_else(|error| failed(error.clone()))
    }
}

/// The table a `text_search` call returns.
#[derive(Debug)]
struct TextHitsTable {
    hits: Arc<TextHits>,
    schema: SchemaRef,
}

#[async_trait::async_trait]
impl TableProvider for TextHitsTable {
    fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }

    fn table_type(&self) -> TableType {
        TableType::Temporary
    }

    fn statistics(&self) -> Option<Statistics> {
        // Unknown: the hits are searched when they are read.
        None
    }

    async fn scan(
        &self,
        _state: &dyn Session,
        projection: Option<&Vec<usize>>,
        _filters: &[Expr],
        limit: Option<usize>,
    ) -> Result<Arc<dyn ExecutionPlan>> {
        let columns: Vec<usize> =
            projection.map_or_else(|| (0..self.schema.fields().len()).collect(), Clone::clone);
        let schema = Arc::new(self.schema.project(&columns)?);
        Ok(Arc::new(TextHitsExec {
            hits: Arc::clone(&self.hits),
            columns,
            limit,
            properties: Arc::new(PlanProperties::new(
                EquivalenceProperties::new(Arc::clone(&schema)),
                Partitioning::UnknownPartitioning(1),
                EmissionType::Incremental,
                Boundedness::Bounded,
            )),
            schema,
        }))
    }
}

/// Reads a call's hits, best first, resolving each to its record id; a hit
/// whose record the snapshot does not hold is skipped.
#[derive(Debug)]
pub(crate) struct TextHitsExec {
    hits: Arc<TextHits>,
    /// The table's columns read, in order: 0 is `id`, 1 is `score`.
    columns: Vec<usize>,
    limit: Option<usize>,
    schema: SchemaRef,
    properties: Arc<PlanProperties>,
}

impl TextHitsExec {
    pub(crate) fn hits(&self) -> &Arc<TextHits> {
        &self.hits
    }

    /// Where `id` (0) or `score` (1) is in this plan's output.
    pub(crate) fn column(&self, table_column: usize) -> Option<usize> {
        self.columns.iter().position(|&c| c == table_column)
    }

    /// Whether the scan is cut by a limit of its own.
    pub(crate) fn limited(&self) -> bool {
        self.limit.is_some()
    }

    /// This plan's output for the hits at `rows` (indices into the hits)
    /// with each one's record id.
    pub(crate) fn output(&self, rows: &[usize], ids: &[String]) -> Result<RecordBatch> {
        let scores = if self.columns.contains(&1) {
            &self.hits.found()?.scores[..]
        } else {
            &[]
        };
        let columns: Vec<ArrayRef> = self
            .columns
            .iter()
            .map(|&column| -> ArrayRef {
                if column == 0 {
                    Arc::new(StringArray::from_iter_values(ids))
                } else {
                    Arc::new(Float64Array::from(
                        rows.iter().map(|&row| scores[row]).collect::<Vec<_>>(),
                    ))
                }
            })
            .collect();
        Ok(RecordBatch::try_new_with_options(
            Arc::clone(&self.schema),
            columns,
            &RecordBatchOptions::new().with_row_count(Some(rows.len())),
        )?)
    }
}

impl DisplayAs for TextHitsExec {
    fn fmt_as(&self, _t: DisplayFormatType, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "TextHitsExec: index={}, limit={}",
            self.hits.call.index, self.hits.call.limit
        )?;
        if let Some(fetch) = self.limit {
            write!(f, ", fetch={fetch}")?;
        }
        Ok(())
    }
}

impl ExecutionPlan for TextHitsExec {
    fn name(&self) -> &'static str {
        "TextHitsExec"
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
    ) -> Result<Arc<dyn ExecutionPlan>> {
        Ok(self)
    }

    fn execute(
        &self,
        _partition: usize,
        _context: Arc<TaskContext>,
    ) -> Result<SendableRecordBatchStream> {
        let plan = TextHitsExec {
            hits: Arc::clone(&self.hits),
            columns: self.columns.clone(),
            limit: self.limit,
            schema: Arc::clone(&self.schema),
            properties: Arc::clone(&self.properties),
        };
        // The limit counts the hits returned: a hit whose record the
        // snapshot does not hold is skipped first, and a later one takes
        // its place.
        let (mut next, mut remaining, mut done) = (0, self.limit, false);
        let batches = std::iter::from_fn(move || {
            let total = match plan.hits.found() {
                Ok(found) => found.owners.len(),
                Err(error) if !done => {
                    done = true;
                    return Some(Err(error));
                }
                Err(_) => return None,
            };
            if done || next >= total || remaining == Some(0) {
                return None;
            }
            let size = remaining.map_or(HITS_PER_BATCH, |rows| rows.min(HITS_PER_BATCH));
            let end = total.min(next + size);
            let batch = plan.resolved(next..end);
            next = end;
            Some(match (batch, &mut remaining) {
                (Ok(batch), Some(rows)) => {
                    let batch = batch.slice(0, batch.num_rows().min(*rows));
                    *rows -= batch.num_rows();
                    Ok(batch)
                }
                (Ok(batch), None) => Ok(batch),
                (Err(error), _) => {
                    done = true;
                    Err(error)
                }
            })
        });
        Ok(Box::pin(RecordBatchStreamAdapter::new(
            Arc::clone(&self.schema),
            futures::stream::iter(batches),
        )))
    }

    fn partition_statistics(&self, _partition: Option<usize>) -> Result<Arc<Statistics>> {
        // Unknown until searched: the search runs when the hits are read.
        Ok(Arc::new(Statistics::new_unknown(&self.schema)))
    }
}

impl TextHitsExec {
    /// The hits at `range` whose records the snapshot holds, with their ids.
    fn resolved(&self, range: std::ops::Range<usize>) -> Result<RecordBatch> {
        let owners = &self.hits.found()?.owners;
        let (mut rows, mut ids) = (Vec::new(), Vec::new());
        for row in range {
            let header = access::record_by_ord(&self.hits.snapshot, self.hits.tenant, owners[row])
                .map_err(|error| DataFusionError::External(Box::new(error)))?;
            if let Some(header) = header {
                rows.push(row);
                ids.push(uuid::Uuid::from_bytes(header.record_id).to_string());
            }
        }
        self.output(&rows, &ids)
    }
}

/// A cancelled statement once the request's deadline has passed.
fn expired(limits: rushdb_lmpg::QueryLimits) -> Result<()> {
    if limits.expired() {
        return Err(DataFusionError::External(Box::new(
            crate::SqlError::Cancelled,
        )));
    }
    Ok(())
}

fn text_argument(expr: &Expr, name: &str) -> Result<String> {
    match expr {
        Expr::Literal(ScalarValue::Utf8(Some(value)) | ScalarValue::LargeUtf8(Some(value)), _) => {
            Ok(value.clone())
        }
        _ => failed(format!("text_search `{name}` must be a text literal")),
    }
}

fn limit_argument(expr: &Expr) -> Result<usize> {
    let value = match expr {
        Expr::Literal(ScalarValue::Int64(Some(value)), _) => *value,
        Expr::Literal(ScalarValue::Int32(Some(value)), _) => i64::from(*value),
        _ => return failed("text_search `limit` must be an integer literal".into()),
    };
    usize::try_from(value).or_else(|_| failed("text_search `limit` must not be negative".into()))
}

/// SQL's `text_search` reads its query under the query syntax (quotes,
/// `+`/`-`, `AND`/`OR`/`NOT`), as documented; a query that does not parse
/// fails the statement.
fn query_syntax() -> LexicalOptions {
    LexicalOptions {
        syntax: rushdb_textsearch::TextSyntax::Query,
        ..LexicalOptions::default()
    }
}

fn options_argument(options: &str) -> Result<LexicalOptions> {
    let parsed: serde_json::Value = serde_json::from_str(options)
        .or_else(|error| failed(format!("text_search `options` is not JSON: {error}")))?;
    let Some(fields) = parsed.as_object() else {
        return failed("text_search `options` must be a JSON object".into());
    };
    let mut opts = query_syntax();
    for (name, value) in fields {
        let Some(flag) = value.as_bool() else {
            return failed(format!("text_search option `{name}` must be true or false"));
        };
        match name.as_str() {
            "allTerms" => opts.all_terms = flag,
            "phrase" => opts.phrase = flag,
            _ => {
                return failed(format!(
                    "unknown text_search option `{name}` (allTerms, phrase)"
                ))
            }
        }
    }
    Ok(opts)
}
