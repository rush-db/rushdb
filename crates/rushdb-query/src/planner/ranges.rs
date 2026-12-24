//! Range leaves of a conjunction. The bounds one property gets from both
//! sides (`$gte` with `$lte`, `$gt` with `$lt`, from one object or across
//! nested `AND`s) plan as one closed range: a single scan between the
//! bounds instead of two half-open ones each covering a large part of the
//! property, then intersected.
//!
//! A closed range is the `And` of its bounds, so the evaluator reads it as
//! written. Each bound matches when *any* value of the property satisfies
//! it, so one value inside the range is the same as each bound matching
//! only when every owner holds a single value: a range over a property some
//! owner holds as an array is answered bound by bound ([`arrays_in_scope`]).

use super::{family_id, normalize, property_id, RangeOp};
use crate::{Expr, FieldPred, Json, LogicalType, QueryError};
use rushdb_lmpg::reader::TryRead;

/// The property and bounds of a range leaf: one bound for a `Gt`/`Gte`/
/// `Lt`/`Lte` leaf, every bound for a closed range built by
/// [`merge_closed`]. `None` for any other leaf.
pub(crate) fn range_bounds(expr: &Expr) -> Option<(&str, Vec<(RangeOp, &Json)>)> {
    match expr {
        Expr::Field(pred) => single(pred).map(|(name, op, bound)| (name, vec![(op, bound)])),
        Expr::And(items) => closed(items),
        _ => None,
    }
}

/// Whether `expr` is a closed range built by [`merge_closed`].
pub(super) fn is_closed(expr: &Expr) -> bool {
    matches!(expr, Expr::And(items) if closed(items).is_some())
}

fn single(pred: &FieldPred) -> Option<(&str, RangeOp, &Json)> {
    match pred {
        FieldPred::Gt(name, bound) => Some((name, RangeOp::Gt, bound)),
        FieldPred::Gte(name, bound) => Some((name, RangeOp::Gte, bound)),
        FieldPred::Lt(name, bound) => Some((name, RangeOp::Lt, bound)),
        FieldPred::Lte(name, bound) => Some((name, RangeOp::Lte, bound)),
        _ => None,
    }
}

/// The bounds of `items` when they are range leaves on one property with at
/// least one bound on each side.
fn closed(items: &[Expr]) -> Option<(&str, Vec<(RangeOp, &Json)>)> {
    let mut name = None;
    let mut bounds = Vec::with_capacity(items.len());
    for item in items {
        let Expr::Field(pred) = item else {
            return None;
        };
        let (field, op, bound) = single(pred)?;
        if name.is_some_and(|name| name != field) {
            return None;
        }
        name = Some(field);
        bounds.push((op, bound));
    }
    let lower = bounds.iter().any(|(op, _)| op.lower());
    let upper = bounds.iter().any(|(op, _)| !op.lower());
    if lower && upper {
        name.map(|name| (name, bounds))
    } else {
        None
    }
}

/// The conjuncts with each property's range leaves bounded on both sides
/// merged into one closed range (appended after the other conjuncts).
pub(super) fn merge_closed<'a>(leaves: Vec<&'a Expr>) -> (Vec<&'a Expr>, Vec<Expr>) {
    let mut groups: Vec<(&str, Vec<&'a Expr>)> = Vec::new();
    let mut rest = Vec::with_capacity(leaves.len());
    for leaf in leaves {
        let Some((name, _, _)) = (match leaf {
            Expr::Field(pred) => single(pred),
            _ => None,
        }) else {
            rest.push(leaf);
            continue;
        };
        match groups.iter_mut().find(|(group, _)| *group == name) {
            Some((_, members)) => members.push(leaf),
            None => groups.push((name, vec![leaf])),
        }
    }
    let mut merged = Vec::new();
    for (_, members) in groups {
        let items: Vec<Expr> = members.iter().map(|leaf| (*leaf).clone()).collect();
        if closed(&items).is_some() {
            merged.push(Expr::And(items));
        } else {
            rest.extend(members);
        }
    }
    (rest, merged)
}

/// Whether an owner under `labels` (any label when empty) may hold property
/// `name` as an array, in any type a range can match.
pub(super) fn arrays_in_scope<R: TryRead>(
    snap: &R,
    tenant: rushdb_types::ids::TenantId,
    name: &str,
    labels: &[String],
) -> Result<bool, QueryError> {
    let norm = normalize(name);
    let Some(fid) = family_id(snap, tenant, &norm)? else {
        return Ok(false);
    };
    for ty in LogicalType::ALL.into_iter().filter(|ty| ty.rangeable()) {
        let Some(pid) = property_id(snap, tenant, fid, ty)? else {
            continue;
        };
        let (_, array_labels) = rushdb_lmpg::derived::array_markers(
            snap,
            tenant,
            rushdb_types::ids::OwnerKind::Record,
            pid,
        )?;
        if array_labels
            .iter()
            .any(|label| labels.is_empty() || labels.contains(label))
        {
            return Ok(true);
        }
    }
    Ok(false)
}
