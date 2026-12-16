//! Answers from a text index's included columns: the matches of a text
//! query, filtered by those columns, counted, grouped by them, or the first
//! `k` in their order, without reading a record.
//!
//! The index answers only when it holds exactly the records of the
//! caller's snapshot: nothing pending at it, and nothing applied after it.
//! Otherwise [`TextIndexes::scan`] returns `None` and the caller reads the
//! records (each hit resolved at its snapshot).

use std::collections::HashMap;
use std::ops::Bound;
use std::sync::atomic::Ordering;

use rushdb_lmpg::index::{self, pending};
use rushdb_storage::ReadView;
use rushdb_types::ids::TenantId;
use rushdb_types::index::{IndexKind, IndexState, TextConsistency};
use rushdb_types::model::LogicalType;
use tantivy::collector::{Collector, Count, SegmentCollector, TopDocs};
use tantivy::query::{BooleanQuery, Occur, Query, RangeQuery};
use tantivy::{DocId, Order, Score, SegmentReader, Term};

use crate::{
    build_query, err, LexicalOptions, OpenIndex, TextIndexes, TextSearchError, APPLY_BATCH,
    IMMEDIATE_APPLY_LIMIT,
};

/// Most groups an in-index grouping holds; past it the caller reads the
/// records instead.
pub const MAX_GROUPS: usize = 100_000;

/// A value of an included column.
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnValue {
    /// Text.
    Text(String),
    /// An integer.
    Int(i64),
    /// A float.
    Float(f64),
    /// A boolean.
    Bool(bool),
    /// An instant or a date (at its UTC midnight), in microseconds since
    /// the epoch.
    Micros(i64),
}

/// A condition on an included column (named by its property).
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnFilter {
    /// The column holds one of `values`.
    In {
        /// The column's property.
        property: String,
        /// The values it may hold.
        values: Vec<ColumnValue>,
    },
    /// The column's value is within the bounds.
    Range {
        /// The column's property.
        property: String,
        /// Lower bound.
        lower: Bound<ColumnValue>,
        /// Upper bound.
        upper: Bound<ColumnValue>,
    },
}

/// One grouping key: an included column, or an instant or date column cut
/// to buckets of `bucket_micros` (from the epoch, UTC).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupKey {
    /// The column's property.
    pub property: String,
    /// Bucket width for a temporal column.
    pub bucket_micros: Option<i64>,
}

/// What a scan answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanAnswer {
    /// The number of matches.
    Count,
    /// The matches counted per combination of `keys` values.
    Groups(Vec<GroupKey>),
    /// The first `k` matches by an integer, float or temporal column; only
    /// matches holding a value.
    Top {
        /// The column's property.
        property: String,
        /// Largest first.
        descending: bool,
        /// How many.
        k: usize,
    },
}

/// A scan of a text index: the matches of `query` (read as `opts`) passing
/// every filter.
#[derive(Debug, Clone)]
pub struct TextScan<'a> {
    /// Index name.
    pub index: &'a str,
    /// The text query.
    pub query: &'a str,
    /// How the query is read.
    pub opts: LexicalOptions,
    /// Conditions on included columns.
    pub filters: Vec<ColumnFilter>,
    /// What to answer.
    pub answer: ScanAnswer,
}

/// A scan's answer.
#[derive(Debug, Clone, PartialEq)]
pub enum ScanResult {
    /// The number of matches.
    Count(u64),
    /// Each combination of key values (`None`: no value) and its matches.
    Groups(Vec<(Vec<Option<ColumnValue>>, u64)>),
    /// The first matches: each record ordinal and its column value.
    Top(Vec<(u64, ColumnValue)>),
}

impl TextIndexes {
    /// Answer `scan` from the index, at `view`. `None` when the index does
    /// not hold exactly the records of `view`, names a column it does not
    /// include (or a key or order its type cannot take), or a grouping
    /// passes [`MAX_GROUPS`]: the caller reads the records instead.
    ///
    /// # Errors
    /// As [`Self::search`]: an unknown name, an index of another kind, an
    /// index not ready, a query that does not parse, or a fault.
    pub fn scan(
        &self,
        tenant: TenantId,
        view: &ReadView,
        scan: &TextScan<'_>,
    ) -> Result<Option<ScanResult>, TextSearchError> {
        let lmpg = rushdb_lmpg::Lmpg::new_with_authorizer(
            std::sync::Arc::clone(&self.store),
            tenant,
            None,
        );
        let def = index::by_name(view, tenant, scan.index)
            .map_err(err)?
            .ok_or_else(|| TextSearchError::UnknownIndex(scan.index.to_owned()))?;
        let IndexKind::Text { consistency } = def.kind else {
            return Err(TextSearchError::NotATextIndex(scan.index.to_owned()));
        };
        if def.state != IndexState::Ready {
            return Err(TextSearchError::NotReady {
                index: scan.index.to_owned(),
                state: def.state.label().to_owned(),
            });
        }
        if consistency == TextConsistency::Immediate && !lmpg.store.is_following() {
            let mut applied = 0;
            while applied < IMMEDIATE_APPLY_LIMIT {
                let step = self.apply(&lmpg, def.id, APPLY_BATCH)?;
                if step == 0 {
                    break;
                }
                applied += step;
            }
        }
        let opened = self.open_index(tenant, &def)?;
        // The searcher first: an apply raises `applied_through` before its
        // reader reloads, so documents this searcher holds are never newer
        // than the value read after it.
        let searcher = opened.reader.searcher();
        if opened.applied_through.load(Ordering::SeqCst) > view.commit_index()
            || !pending(view, tenant, def.id, 1).map_err(err)?.is_empty()
        {
            return Ok(None);
        }
        let Some(query) = scan_query(&opened, scan)? else {
            return Ok(None);
        };
        Ok(match &scan.answer {
            ScanAnswer::Count => Some(ScanResult::Count(
                searcher.search(&*query, &Count).map_err(err)? as u64,
            )),
            ScanAnswer::Groups(keys) => {
                let Some(columns) = keys
                    .iter()
                    .map(|key| group_column(&opened, key))
                    .collect::<Option<Vec<_>>>()
                else {
                    return Ok(None);
                };
                searcher
                    .search(&*query, &GroupCounts { columns })
                    .map_err(err)?
                    .map(|groups| {
                        ScanResult::Groups(
                            groups
                                .into_iter()
                                .map(|(key, count)| {
                                    (
                                        key.into_iter()
                                            .map(|part| part.and_then(Key::value))
                                            .collect(),
                                        count,
                                    )
                                })
                                .collect(),
                        )
                    })
            }
            ScanAnswer::Top {
                property,
                descending,
                k,
            } => top(&opened, &searcher, &*query, property, *descending, *k)?.map(ScanResult::Top),
        })
    }
}

/// The text query AND every filter; `None` when a filter names a column the
/// index does not include or holds a value of another type.
fn scan_query(
    opened: &OpenIndex,
    scan: &TextScan<'_>,
) -> Result<Option<Box<dyn Query>>, TextSearchError> {
    let mut clauses: Vec<(Occur, Box<dyn Query>)> =
        vec![(Occur::Must, build_query(opened, scan.query, scan.opts)?.0)];
    for filter in &scan.filters {
        let query: Box<dyn Query> = match filter {
            ColumnFilter::In { property, values } => {
                let Some(ranges) = values
                    .iter()
                    .map(|value| {
                        let term = term(opened, property, value)?;
                        Some((
                            Occur::Should,
                            Box::new(RangeQuery::new(
                                Bound::Included(term.clone()),
                                Bound::Included(term),
                            )) as Box<dyn Query>,
                        ))
                    })
                    .collect::<Option<Vec<_>>>()
                else {
                    return Ok(None);
                };
                Box::new(BooleanQuery::new(ranges))
            }
            ColumnFilter::Range {
                property,
                lower,
                upper,
            } => {
                let bound = |bound: &Bound<ColumnValue>| -> Option<Bound<Term>> {
                    Some(match bound {
                        Bound::Included(value) => Bound::Included(term(opened, property, value)?),
                        Bound::Excluded(value) => Bound::Excluded(term(opened, property, value)?),
                        Bound::Unbounded => Bound::Unbounded,
                    })
                };
                let (Some(lower), Some(upper)) = (bound(lower), bound(upper)) else {
                    return Ok(None);
                };
                if matches!((&lower, &upper), (Bound::Unbounded, Bound::Unbounded)) {
                    return Ok(None);
                }
                Box::new(RangeQuery::new(lower, upper))
            }
        };
        clauses.push((Occur::Must, query));
    }
    Ok(Some(Box::new(BooleanQuery::new(clauses))))
}

/// The fast field and type of included column `property`.
fn column(opened: &OpenIndex, property: &str) -> Option<(tantivy::schema::Field, LogicalType)> {
    opened
        .columns
        .iter()
        .find(|(column, _)| column.property == property)
        .map(|(column, field)| (*field, column.ty))
}

/// The term of `value` in column `property`, when the column holds its type.
fn term(opened: &OpenIndex, property: &str, value: &ColumnValue) -> Option<Term> {
    let (field, ty) = column(opened, property)?;
    Some(match (ty, value) {
        (LogicalType::Utf8, ColumnValue::Text(text)) => Term::from_field_text(field, text),
        (LogicalType::Int64, ColumnValue::Int(number)) => Term::from_field_i64(field, *number),
        (LogicalType::Float64, ColumnValue::Float(number)) => Term::from_field_f64(field, *number),
        (LogicalType::Boolean, ColumnValue::Bool(flag)) => Term::from_field_bool(field, *flag),
        (LogicalType::DateTime | LogicalType::Date, ColumnValue::Micros(micros)) => {
            Term::from_field_date(field, tantivy::DateTime::from_timestamp_micros(*micros))
        }
        _ => return None,
    })
}

/// How a grouping key reads its column.
#[derive(Clone)]
struct KeyColumn {
    name: String,
    ty: LogicalType,
    bucket_micros: Option<i64>,
}

fn group_column(opened: &OpenIndex, key: &GroupKey) -> Option<KeyColumn> {
    let (field, ty) = column(opened, &key.property)?;
    if key.bucket_micros.is_some_and(|width| width <= 0)
        || (key.bucket_micros.is_some() && !matches!(ty, LogicalType::DateTime | LogicalType::Date))
    {
        return None;
    }
    Some(KeyColumn {
        name: opened.index.schema().get_field_name(field).to_owned(),
        ty,
        bucket_micros: key.bucket_micros,
    })
}

/// A key value as it is counted: floats by their bits, text by its
/// segment's term ordinal until the segment's counts are harvested.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Ord(u64),
    Text(String),
    Int(i64),
    Float(u64),
    Bool(bool),
    Micros(i64),
}

impl Key {
    fn value(self) -> Option<ColumnValue> {
        Some(match self {
            Key::Text(text) => ColumnValue::Text(text),
            Key::Int(number) => ColumnValue::Int(number),
            Key::Float(bits) => ColumnValue::Float(f64::from_bits(bits)),
            Key::Bool(flag) => ColumnValue::Bool(flag),
            Key::Micros(micros) => ColumnValue::Micros(micros),
            Key::Ord(_) => return None,
        })
    }
}

/// Counts the matches per combination of key values.
struct GroupCounts {
    columns: Vec<KeyColumn>,
}

/// One segment's readers of a key column.
enum KeyReader {
    Text(tantivy::columnar::StrColumn),
    Int(tantivy::columnar::Column<i64>),
    Float(tantivy::columnar::Column<f64>),
    Bool(tantivy::columnar::Column<bool>),
    Micros(tantivy::columnar::Column<tantivy::DateTime>, Option<i64>),
    /// The segment has no value in the column.
    Empty,
}

impl KeyReader {
    fn key(&self, doc: DocId) -> Option<Key> {
        match self {
            KeyReader::Text(column) => column.term_ords(doc).next().map(Key::Ord),
            KeyReader::Int(column) => column.first(doc).map(Key::Int),
            KeyReader::Float(column) => {
                column.first(doc).map(|number| Key::Float(number.to_bits()))
            }
            KeyReader::Bool(column) => column.first(doc).map(Key::Bool),
            KeyReader::Micros(column, bucket) => column.first(doc).map(|date| {
                let micros = date.into_timestamp_micros();
                Key::Micros(bucket.map_or(micros, |width| micros.div_euclid(width) * width))
            }),
            KeyReader::Empty => None,
        }
    }
}

struct SegmentGroups {
    readers: Vec<KeyReader>,
    counts: HashMap<Vec<Option<Key>>, u64>,
    overflow: bool,
}

/// A grouping's counts by key (text resolved from its segment's
/// ordinals); `None` once it passed [`MAX_GROUPS`].
type Groups = Option<Vec<(Vec<Option<Key>>, u64)>>;

impl Collector for GroupCounts {
    type Fruit = Groups;
    type Child = SegmentGroups;

    fn for_segment(&self, _ord: u32, segment: &SegmentReader) -> tantivy::Result<SegmentGroups> {
        let fast = segment.fast_fields();
        let readers = self
            .columns
            .iter()
            .map(|column| {
                Ok(match column.ty {
                    LogicalType::Utf8 => fast
                        .str(&column.name)?
                        .map_or(KeyReader::Empty, KeyReader::Text),
                    LogicalType::Int64 => KeyReader::Int(fast.i64(&column.name)?),
                    LogicalType::Float64 => KeyReader::Float(fast.f64(&column.name)?),
                    LogicalType::Boolean => KeyReader::Bool(fast.bool(&column.name)?),
                    _ => KeyReader::Micros(fast.date(&column.name)?, column.bucket_micros),
                })
            })
            .collect::<tantivy::Result<Vec<_>>>()?;
        Ok(SegmentGroups {
            readers,
            counts: HashMap::new(),
            overflow: false,
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, segments: Vec<Groups>) -> tantivy::Result<Groups> {
        let mut merged: HashMap<Vec<Option<Key>>, u64> = HashMap::new();
        for segment in segments {
            let Some(segment) = segment else {
                return Ok(None);
            };
            for (key, count) in segment {
                *merged.entry(key).or_insert(0) += count;
            }
            if merged.len() > MAX_GROUPS {
                return Ok(None);
            }
        }
        Ok(Some(merged.into_iter().collect()))
    }
}

impl SegmentCollector for SegmentGroups {
    type Fruit = Groups;

    fn collect(&mut self, doc: DocId, _score: Score) {
        if self.overflow {
            return;
        }
        let key: Vec<Option<Key>> = self.readers.iter().map(|reader| reader.key(doc)).collect();
        *self.counts.entry(key).or_insert(0) += 1;
        if self.counts.len() > MAX_GROUPS {
            self.overflow = true;
        }
    }

    fn harvest(self) -> Groups {
        if self.overflow {
            return None;
        }
        let mut name = String::new();
        let resolved = self
            .counts
            .into_iter()
            .map(|(key, count)| {
                let values = key
                    .into_iter()
                    .zip(&self.readers)
                    .map(|(part, reader)| match (part, reader) {
                        (Some(Key::Ord(ord)), KeyReader::Text(column)) => {
                            name.clear();
                            column
                                .ord_to_str(ord, &mut name)
                                .ok()
                                .filter(|found| *found)
                                .map(|_| Key::Text(name.clone()))
                        }
                        (part, _) => part,
                    })
                    .collect();
                (values, count)
            })
            .collect();
        Some(resolved)
    }
}

/// The first `k` matches of `query` by column `property`, with each one's
/// record ordinal and value; matches without a value are left out.
fn top(
    opened: &OpenIndex,
    searcher: &tantivy::Searcher,
    query: &dyn Query,
    property: &str,
    descending: bool,
    k: usize,
) -> Result<Option<Vec<(u64, ColumnValue)>>, TextSearchError> {
    let Some((field, ty)) = column(opened, property) else {
        return Ok(None);
    };
    if k == 0 {
        return Ok(Some(Vec::new()));
    }
    let name = opened.index.schema().get_field_name(field).to_owned();
    // Only matches holding a value: where the others would sort is not
    // the caller's order.
    let query = BooleanQuery::new(vec![
        (Occur::Must, query.box_clone()),
        (
            Occur::Must,
            Box::new(tantivy::query::ExistsQuery::new(name.clone(), false)),
        ),
    ]);
    let query = &query;
    let order = if descending { Order::Desc } else { Order::Asc };
    let top = TopDocs::with_limit(k);
    let found: Vec<(Option<ColumnValue>, tantivy::DocAddress)> = match ty {
        LogicalType::Int64 => searcher
            .search(query, &top.order_by_fast_field::<i64>(name, order))
            .map_err(err)?
            .into_iter()
            .map(|(value, address)| (value.map(ColumnValue::Int), address))
            .collect(),
        LogicalType::Float64 => searcher
            .search(query, &top.order_by_fast_field::<f64>(name, order))
            .map_err(err)?
            .into_iter()
            .map(|(value, address)| (value.map(ColumnValue::Float), address))
            .collect(),
        LogicalType::DateTime | LogicalType::Date => searcher
            .search(
                query,
                &top.order_by_fast_field::<tantivy::DateTime>(name, order),
            )
            .map_err(err)?
            .into_iter()
            .map(|(value, address)| {
                (
                    value.map(|date| ColumnValue::Micros(date.into_timestamp_micros())),
                    address,
                )
            })
            .collect(),
        _ => return Ok(None),
    };
    let mut owners: Vec<Option<tantivy::columnar::Column<u64>>> =
        vec![None; searcher.segment_readers().len()];
    let mut out = Vec::with_capacity(found.len());
    for (value, address) in found {
        let Some(value) = value else {
            // Ordered past every value: the matches holding one ran out.
            continue;
        };
        let segment = address.segment_ord as usize;
        if owners[segment].is_none() {
            owners[segment] = Some(
                searcher
                    .segment_reader(address.segment_ord)
                    .fast_fields()
                    .u64("owner")
                    .map_err(err)?,
            );
        }
        if let Some(owner) = owners[segment]
            .as_ref()
            .and_then(|column| column.first(address.doc_id))
        {
            out.push((owner, value));
        }
    }
    Ok(Some(out))
}
