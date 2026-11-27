//! Folding a run of rows from resident columns at once (L6, second step):
//! the rows' groups are found first, then each metric runs over the run in
//! one loop, instead of every metric per row.
//!
//! The groups are bit-identical to folding the same rows one by one with
//! [`Partial::accumulate_coded`]:
//! - groups are found in row order, so they are created in the same
//!   (first-appearance) order with the same keys;
//! - each metric's accumulator only ever sees its own values, and those
//!   arrive in row order, so every sum adds the same `f64`s in the same
//!   order and every extreme is offered the same values in the same order.
//!   Metrics that share an accumulator (a `$sum` and an `$avg` of one name)
//!   are folded row by row instead, as the one-by-one fold interleaves them;
//! - a run is folded at once only when nothing the fold checks can fail on
//!   it (the group cap, a lossy integer sum, the working set). Otherwise
//!   nothing is folded and the caller folds the rows one by one, so an
//!   error is raised at the row it belongs to.

use std::sync::Arc;

use super::{Cell, CodedPlan, Group, GroupCache, Key, Partial, RowPlan, Source};
use crate::aggregation::MAX_AGGREGATE_BUCKETS;
use crate::columns::{Column, Number};
use crate::{QueryError, MISSING_SENTINEL};

/// Buffers a batch fold reuses from run to run.
#[derive(Default)]
pub(crate) struct BatchScratch {
    /// Each row's group position and member position.
    rows: Vec<(usize, usize)>,
}

/// The most bytes the transient row of any member of `columns` is charged
/// (one cell per column, as [`super::row_bytes`] counts a built row).
pub(crate) fn row_bound(columns: &[Arc<Column>]) -> usize {
    columns.iter().fold(0usize, |sum, column| {
        sum.saturating_add(std::mem::size_of::<Option<Cell>>())
            .saturating_add(column.max_heap_bytes())
    })
}

impl Partial {
    /// Whether nothing [`Self::accumulate_batch`] checks can fail on members
    /// `ats`: the group cap, a lossy (or typed) summed value, and `room`.
    fn folds_at_once(
        &self,
        (plan, coded): (&RowPlan<'_>, &CodedPlan),
        (columns, ats): (&[Arc<Column>], &[usize]),
        room: Option<usize>,
    ) -> bool {
        let column = |source: &Source<'_>| match source {
            Source::Slot(field) => field.map(|slot| &*columns[slot]),
            Source::Alias(_) => None,
        };
        if self.groups.len().saturating_add(ats.len()) > MAX_AGGREGATE_BUCKETS {
            return false;
        }
        if let Some(room) = room {
            let per_row = row_bound(columns)
                .saturating_add(group_bound(plan, coded, columns))
                .saturating_add(
                    plan.mins
                        .iter()
                        .chain(&plan.maxs)
                        .filter_map(|(_, source)| column(source))
                        .fold(0usize, |sum, column| {
                            sum.saturating_add(column.max_heap_bytes())
                        }),
                );
            if per_row.saturating_mul(ats.len()) > room {
                return false;
            }
        }
        let summed = plan
            .sums
            .iter()
            .map(|(_, source)| source)
            .chain(plan.avgs.iter().map(|(_, _, source)| source));
        for source in summed {
            if let Some(column) = column(source) {
                if ats.iter().any(|&at| may_fail(column, at)) {
                    return false;
                }
            }
        }
        true
    }

    /// Fold members `ats` of `columns` (in this order) in, as
    /// [`Self::accumulate_coded`] would fold each in turn, when the fold
    /// cannot fail for any of them: the groups stay under the cap, no
    /// summed integer is lossy, and `room` (bytes the pass may still take;
    /// `None`: no limit) holds each row's transient bytes and everything
    /// the run could retain. Returns the bytes the partial newly holds, or
    /// `None` when the run was not folded (nothing changed).
    ///
    /// # Errors
    /// None in practice: the checks above rule them out first. The group
    /// cap and a lossy sum are still returned if they occur.
    pub(crate) fn accumulate_batch(
        &mut self,
        (plan, coded): (&RowPlan<'_>, &CodedPlan),
        (columns, ats): (&[Arc<Column>], &[usize]),
        (cache, scratch): (&mut GroupCache, &mut BatchScratch),
        room: Option<usize>,
    ) -> Result<Option<usize>, QueryError> {
        let column = |source: &Source<'_>| match source {
            Source::Slot(field) => field.map(|slot| &*columns[slot]),
            // A coded plan has no alias source.
            Source::Alias(_) => None,
        };
        if !self.folds_at_once((plan, coded), (columns, ats), room) {
            return Ok(None);
        }

        let mut added = 0usize;
        scratch.rows.clear();
        for &at in ats {
            let (position, new) = self.group_at((plan, coded), (columns, at), cache)?;
            added = added.saturating_add(new);
            scratch.rows.push((position, at));
        }
        let rows = scratch.rows.as_slice();
        let groups = &mut self.groups;
        for &(position, _) in rows {
            groups[position].count_roots += 1;
        }
        for (slot, source) in &plan.counts {
            let Some(column) = column(source) else {
                continue;
            };
            for &(position, at) in rows {
                if column.holds(at) {
                    groups[position].counts[*slot] += 1;
                }
            }
        }

        let sums: Vec<(usize, Option<usize>, Option<&Column>)> = plan
            .sums
            .iter()
            .map(|(slot, source)| (*slot, None, column(source)))
            .chain(
                plan.avgs
                    .iter()
                    .map(|(slot, avg, source)| (*slot, Some(*avg), column(source))),
            )
            .collect();
        let distinct = distinct_slots(sums.iter().map(|(slot, _, _)| *slot));
        each(distinct, sums.len(), rows, |metric, position, at| {
            let (slot, avg, column) = sums[metric];
            if let Some(value) = super::coded::number_at(column, at) {
                let group: &mut Group = &mut groups[position];
                let sum = &mut group.sums[slot];
                *sum = Some(sum.unwrap_or(0.0) + value?);
                if let Some(avg) = avg {
                    group.avg_n[avg] = Some(group.avg_n[avg].unwrap_or(0) + 1);
                }
            }
            Ok(())
        })?;

        for (metrics, is_min) in [(&plan.mins, true), (&plan.maxs, false)] {
            let metrics: Vec<(usize, Option<&Column>)> = metrics
                .iter()
                .map(|(slot, source)| (*slot, column(source)))
                .collect();
            let distinct = distinct_slots(metrics.iter().map(|(slot, _)| *slot));
            each(distinct, metrics.len(), rows, |metric, position, at| {
                let (slot, column) = metrics[metric];
                let Some(column) = column else {
                    return Ok(());
                };
                let group = &mut groups[position];
                let extreme = if is_min {
                    &mut group.mins[slot]
                } else {
                    &mut group.maxs[slot]
                };
                if let Some(number) = column.number(at) {
                    extreme.offer_number(number, is_min);
                } else if let Some(value) = column.cell(at) {
                    added = added.saturating_add(extreme.offer(&value, is_min));
                }
                Ok(())
            })?;
        }
        Ok(Some(added))
    }
}

/// Whether summing member `at` of `column` could fail: an integer an `f64`
/// cannot hold exactly, or a value of another type (decoded to tell).
fn may_fail(column: &Column, at: usize) -> bool {
    match column.number(at) {
        Some(Number::Int(int)) => matches!(Cell::Int(int).number(), Some(Err(_))),
        Some(Number::Float(_)) => false,
        None => column.is_typed(at),
    }
}

/// The most bytes one new group of this plan holds ([`Group::bytes`]): its
/// slots, and each key at its column's longest text (or the missing
/// sentinel). A key is built from a cell (`Key::of_group`), whose text is
/// at most the column's longest dictionary entry.
fn group_bound(plan: &RowPlan<'_>, coded: &CodedPlan, columns: &[Arc<Column>]) -> usize {
    coded
        .key_slots
        .iter()
        .fold(Group::new(plan, Vec::new()).bytes(), |sum, slot| {
            let text = slot
                .map_or(0, |slot| columns[slot].max_heap_bytes())
                .max(MISSING_SENTINEL.len());
            sum.saturating_add(std::mem::size_of::<Key>())
                .saturating_add(text)
        })
}

/// Whether no two metrics share an accumulator slot.
fn distinct_slots(slots: impl Iterator<Item = usize>) -> bool {
    let mut seen = std::collections::HashSet::new();
    slots.into_iter().all(|slot| seen.insert(slot))
}

/// Call `fold(metric, group, at)` for every metric and row: metric by
/// metric over the rows when the metrics' accumulators are distinct (each
/// still sees its rows in order), else row by row, as the one-by-one fold
/// does.
fn each(
    distinct: bool,
    metrics: usize,
    rows: &[(usize, usize)],
    mut fold: impl FnMut(usize, usize, usize) -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    if distinct {
        for metric in 0..metrics {
            for &(position, at) in rows {
                fold(metric, position, at)?;
            }
        }
    } else {
        for &(position, at) in rows {
            for metric in 0..metrics {
                fold(metric, position, at)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::BatchScratch;
    use crate::aggregate_rows::{Cell, GroupCache, Partial, RowPlan};
    use crate::columns::Column;
    use crate::AggregateRequest;

    /// A small deterministic generator, so a failing case replays from its
    /// seed.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        fn int(&mut self, n: u64) -> i64 {
            i64::try_from(self.below(n)).unwrap()
        }

        fn chance(&mut self, one_in: u64) -> bool {
            self.below(one_in) == 0
        }
    }

    const TEXTS: [&str; 5] = ["card", "cash", "", "no charge", "dispute"];

    /// A cell of column `name`; `lossy` puts in integers an `f64` cannot
    /// hold.
    fn cell(rng: &mut Rng, name: &str, lossy: bool) -> Option<Cell> {
        if rng.chance(9) {
            return None;
        }
        let text =
            |rng: &mut Rng| Cell::Str(TEXTS[usize::try_from(rng.below(5)).unwrap()].to_owned());
        Some(match name {
            "kt" => text(rng),
            "ki" => Cell::Int(rng.int(7) - 2),
            // Enough distinct keys to reach the group cap.
            "ku" => Cell::Int(rng.int(1_500)),
            "km" | "mx" => match rng.below(6) {
                0 => Cell::Null,
                1 => Cell::Bool(rng.chance(2)),
                2 => text(rng),
                3 => Cell::Int(rng.int(40) - 20),
                4 => Cell::Float(f64::from(u32::try_from(rng.below(1_000)).unwrap()) / 7.0),
                _ => Cell::Float(-0.0),
            },
            "mi" if lossy && rng.chance(700) => Cell::Int(9_007_199_254_740_993),
            "mi" => Cell::Int(rng.int(1 << 40) - (1 << 39)),
            // Values whose sum depends on the order they are added in.
            _ => Cell::Float(
                f64::from(u32::try_from(rng.below(1 << 30)).unwrap()) * 1e-3
                    + f64::from(u32::try_from(rng.below(1 << 20)).unwrap()) * 1e9,
            ),
        })
    }

    fn pick<'a>(rng: &mut Rng, from: &[&'a str], at_most: u64) -> Vec<&'a str> {
        let mut picked: Vec<&str> = Vec::new();
        for _ in 0..=rng.below(at_most) {
            let next = from[usize::try_from(rng.below(from.len() as u64)).unwrap()];
            if !picked.contains(&next) {
                picked.push(next);
            }
        }
        picked
    }

    fn request(rng: &mut Rng) -> AggregateRequest {
        let pair = |out: &str, field: &str| (out.to_owned(), field.to_owned());
        let keys = if rng.chance(5) {
            vec!["ku"]
        } else {
            pick(rng, &["kt", "ki", "km", "kt"], 4)
        };
        // A `$sum` and an `$avg` of one name share an accumulator; so do two
        // extremes of one name.
        let avg_name = if rng.chance(3) { "s" } else { "a" };
        let low_name = if rng.chance(3) { "lo" } else { "lo2" };
        AggregateRequest {
            group_by: keys.into_iter().map(str::to_owned).collect(),
            sums: vec![pair("s", "mf"), pair("si", "mi")],
            avg_terms: vec![pair(avg_name, "mf"), pair("ai", "mi")],
            counts: vec![pair("c", "mx"), pair("cf", "mf")],
            mins: vec![pair("lo", "mx"), pair(low_name, "mf")],
            maxs: vec![pair("hi", "mi"), pair("hx", "mx")],
            ..AggregateRequest::default()
        }
    }

    /// What a fold left: its groups as rendered, the bytes it reported, or
    /// the first error with the row it was raised at.
    #[derive(Debug, PartialEq)]
    enum Folded {
        Groups(String, usize),
        Failed(usize, String),
    }

    fn render(plan: &RowPlan<'_>, partial: Partial, bytes: usize) -> Folded {
        Folded::Groups(serde_json::to_string(&partial.finish(plan)).unwrap(), bytes)
    }

    /// The batch fold of random runs of rows (some refused and folded one by
    /// one) leaves what folding every row one by one leaves: the same
    /// groups in the same order, sums equal to the bit (rendered with every
    /// digit), the same bytes, and the same error at the same row.
    #[test]
    fn runs_folded_at_once_match_rows_folded_one_by_one() {
        for seed in 1..=300u64 {
            let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ seed.wrapping_mul(0x2545_f491_4f6c_dd1d));
            let req = request(&mut rng);
            let plan = RowPlan::new(&req, Vec::new());
            let coded = plan.coded().expect("every key and metric reads a property");
            let rows = 1 + usize::try_from(rng.below(3_000)).unwrap();
            let lossy = seed % 4 == 0;
            let ords: Vec<u64> = (0..rows as u64).map(|n| n * 3 + 1).collect();
            let columns: Vec<Arc<Column>> = plan
                .names
                .iter()
                .map(|name| {
                    let cells = (0..rows).map(|_| cell(&mut rng, name, lossy)).collect();
                    Arc::new(Column::of_cells(ords.clone(), cells))
                })
                .collect();

            let one_by_one = {
                let (mut partial, mut cache, mut bytes) =
                    (Partial::default(), GroupCache::default(), 0);
                let mut failed = None;
                for at in 0..rows {
                    match partial.accumulate_coded((&plan, &coded), (&columns, at), &mut cache) {
                        Ok(added) => bytes += added,
                        Err(error) => {
                            failed = Some(Folded::Failed(at, format!("{error:?}")));
                            break;
                        }
                    }
                }
                failed.unwrap_or_else(|| render(&plan, partial, bytes))
            };

            let batched = {
                let (mut partial, mut cache, mut bytes) =
                    (Partial::default(), GroupCache::default(), 0);
                let mut scratch = BatchScratch::default();
                let mut failed = None;
                let mut start = 0;
                'runs: while start < rows {
                    let end = (start + 1 + usize::try_from(rng.below(300)).unwrap()).min(rows);
                    let ats: Vec<usize> = (start..end).collect();
                    // No limit, a limit some runs fit, or one none does.
                    let room = match rng.below(3) {
                        0 => None,
                        1 => Some(usize::try_from(rng.below(200_000)).unwrap()),
                        _ => Some(0),
                    };
                    match partial.accumulate_batch(
                        (&plan, &coded),
                        (&columns, &ats),
                        (&mut cache, &mut scratch),
                        room,
                    ) {
                        Ok(Some(added)) => bytes += added,
                        Ok(None) => {
                            for at in start..end {
                                match partial.accumulate_coded(
                                    (&plan, &coded),
                                    (&columns, at),
                                    &mut cache,
                                ) {
                                    Ok(added) => bytes += added,
                                    Err(error) => {
                                        failed = Some(Folded::Failed(at, format!("{error:?}")));
                                        break 'runs;
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            // A run folded at once must never fail.
                            failed = Some(Folded::Failed(usize::MAX, format!("{error:?}")));
                            break;
                        }
                    }
                    start = end;
                }
                failed.unwrap_or_else(|| render(&plan, partial, bytes))
            };
            assert_eq!(batched, one_by_one, "seed {seed}");
        }
    }
}
