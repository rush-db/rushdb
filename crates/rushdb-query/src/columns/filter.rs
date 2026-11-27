//! An unindexed filter's matches over one label's resident columns, leaf by
//! leaf (L8, second step): each field predicate is checked over its own
//! column, and the leaves combine as the predicate's `and`/`or`/`not`
//! combine them. A filter over many distinct values (a price range) is
//! served this way where evaluating every distinct combination of cells is
//! not.
//!
//! A leaf's verdict for a cell is the evaluator's ([`crate::eval_pred`] on
//! the row holding only that cell):
//! - an integer or a finite float is compared in place, by the same
//!   functions the evaluator reaches for a number (`infer_scalar`,
//!   `scalar_cmp`, `scalar_equal`, the epoch-milliseconds bound);
//! - every other cell (absent, null, a boolean, text, a typed value, a
//!   float JSON cannot hold) is evaluated once per distinct cell, by the
//!   evaluator itself.
//!
//! Leaves the evaluator can fail on (`$type`, which reads the catalog, and
//! a region, which is parsed per call) or that read beyond the record (the
//! id, traversals) are not served: the caller evaluates combinations.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::sync::Arc;

use rushdb_types::value::{infer_scalar, scalar_cmp, scalar_equal, Scalar};
use serde_json::{Map, Value as Json};

use super::{CodeHasher, Column, Number};
use crate::{normalize, Expr, FieldPred, QueryError};

/// Members checked between cancellation polls.
const POLL_ROWS: usize = 4_096;

/// A predicate compiled over the columns.
enum Node<'e> {
    And(Vec<Node<'e>>),
    Or(Vec<Node<'e>>),
    Nor(Vec<Node<'e>>),
    Xor(Box<Node<'e>>, Box<Node<'e>>),
    Not(Box<Node<'e>>),
    Leaf(Leaf<'e>),
}

/// One field predicate and the column it reads (`None`: no column holds
/// the field, so no row does).
struct Leaf<'e> {
    pred: &'e FieldPred,
    column: Option<usize>,
    /// How a number compares, when the predicate has a kernel for it.
    numeric: Option<Kernel>,
}

/// A leaf's verdict for an integer or a finite float.
enum Kernel {
    /// `$gt` … `$lte`: the bound as a number (`None`: it is not one, and no
    /// number compares with it), and the orderings that hold.
    Range {
        bound: Option<Scalar>,
        accept: fn(Ordering) -> bool,
    },
    /// `$eq`, `$in` (`negate`: `$ne`, `$nin`, which the present number
    /// satisfies when it equals none): the literals as numbers (`None`: not
    /// a number, never equal to one).
    Equal {
        literals: Vec<Option<Scalar>>,
        negate: bool,
    },
    /// The same verdict for every number (`$exists`, `$isNull`, the text
    /// operators).
    Always(bool),
}

impl Kernel {
    fn of(pred: &FieldPred) -> Option<Self> {
        let number = |literal: &Json| match literal {
            Json::Number(_) => infer_scalar(literal).map(|(_, scalar)| scalar),
            _ => None,
        };
        let range = |bound: &Json, accept: fn(Ordering) -> bool| {
            // As `doc_cmp_literal` reads a bound for a number.
            let bound = infer_scalar(bound)
                .and_then(|(_, scalar)| {
                    matches!(scalar, Scalar::Int64(_) | Scalar::Float64(_)).then_some(scalar)
                })
                .or_else(|| rushdb_types::types::epoch_millis_bound(bound).map(Scalar::Int64));
            Self::Range { bound, accept }
        };
        Some(match pred {
            FieldPred::Gt(_, bound) => range(bound, |o| o == Ordering::Greater),
            FieldPred::Gte(_, bound) => range(bound, |o| o != Ordering::Less),
            FieldPred::Lt(_, bound) => range(bound, |o| o == Ordering::Less),
            FieldPred::Lte(_, bound) => range(bound, |o| o != Ordering::Greater),
            FieldPred::Eq(_, literal) | FieldPred::Ne(_, literal) => Self::Equal {
                literals: vec![number(literal)],
                negate: matches!(pred, FieldPred::Ne(..)),
            },
            FieldPred::In(_, literals) | FieldPred::Nin(_, literals) => Self::Equal {
                literals: literals.iter().map(number).collect(),
                negate: matches!(pred, FieldPred::Nin(..)),
            },
            FieldPred::Exists(_, want) => Self::Always(*want),
            FieldPred::IsNull(_, want) => Self::Always(!*want),
            FieldPred::Contains(..) | FieldPred::StartsWith(..) | FieldPred::EndsWith(..) => {
                Self::Always(false)
            }
            FieldPred::DatetimeComponent { .. }
            | FieldPred::Id(_)
            | FieldPred::Type(..)
            | FieldPred::Within(..) => return None,
        })
    }

    fn holds(&self, number: &Scalar) -> bool {
        match self {
            Self::Range { bound, accept } => bound
                .as_ref()
                .and_then(|bound| scalar_cmp(number, bound))
                .is_some_and(accept),
            Self::Equal { literals, negate } => {
                let equal = literals
                    .iter()
                    .flatten()
                    .any(|literal| scalar_equal(number, literal));
                equal != *negate
            }
            Self::Always(verdict) => *verdict,
        }
    }
}

/// The field a predicate reads.
fn field(pred: &FieldPred) -> &str {
    match pred {
        FieldPred::Eq(name, _)
        | FieldPred::Ne(name, _)
        | FieldPred::Gt(name, _)
        | FieldPred::Gte(name, _)
        | FieldPred::Lt(name, _)
        | FieldPred::Lte(name, _)
        | FieldPred::Contains(name, _)
        | FieldPred::StartsWith(name, _)
        | FieldPred::Exists(name, _)
        | FieldPred::IsNull(name, _)
        | FieldPred::In(name, _)
        | FieldPred::Nin(name, _)
        | FieldPred::EndsWith(name, _)
        | FieldPred::Id(name)
        | FieldPred::Type(name, _)
        | FieldPred::Within(name, _) => name,
        FieldPred::DatetimeComponent { field, .. } => field,
    }
}

fn compile<'e>(expr: &'e Expr, names: &[String]) -> Option<Node<'e>> {
    let all = |items: &'e [Expr]| {
        items
            .iter()
            .map(|item| compile(item, names))
            .collect::<Option<Vec<_>>>()
    };
    Some(match expr {
        Expr::And(items) => Node::And(all(items)?),
        Expr::Or(items) => Node::Or(all(items)?),
        Expr::Nor(items) => Node::Nor(all(items)?),
        Expr::Xor(a, b) => Node::Xor(Box::new(compile(a, names)?), Box::new(compile(b, names)?)),
        Expr::Not(inner) => Node::Not(Box::new(compile(inner, names)?)),
        Expr::Related(_) => return None,
        Expr::Field(pred) => {
            if matches!(
                pred,
                FieldPred::Id(_) | FieldPred::Type(..) | FieldPred::Within(..)
            ) {
                return None;
            }
            // The column the evaluator would read the field from (it
            // matches names normalized); two would be ambiguous.
            let wanted = normalize(field(pred));
            let mut matching = names
                .iter()
                .enumerate()
                .filter(|(_, name)| normalize(name) == wanted)
                .map(|(i, _)| i);
            let column = matching.next();
            if matching.next().is_some() {
                return None;
            }
            Node::Leaf(Leaf {
                pred,
                column,
                numeric: Kernel::of(pred),
            })
        }
    })
}

/// Whether `expr` holds for each member of `columns` (named `names`, all
/// with the same members), or `None` when it is not served leaf by leaf.
///
/// # Errors
/// Cancellation.
pub(crate) fn matches(
    names: &[String],
    columns: &[Arc<Column>],
    expr: &Expr,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Option<Vec<bool>>, QueryError> {
    let Some(node) = compile(expr, names) else {
        return Ok(None);
    };
    let members = columns.first().map_or(0, |column| column.ords.len());
    eval(&node, (names, columns), members, is_cancelled).map(Some)
}

fn eval(
    node: &Node<'_>,
    (names, columns): (&[String], &[Arc<Column>]),
    members: usize,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Vec<bool>, QueryError> {
    let child = |node: &Node<'_>| eval(node, (names, columns), members, is_cancelled);
    Ok(match node {
        Node::And(items) | Node::Or(items) | Node::Nor(items) => {
            let is_and = matches!(node, Node::And(_));
            let mut verdicts = vec![is_and; members];
            for item in items {
                for (verdict, next) in verdicts.iter_mut().zip(child(item)?) {
                    if is_and {
                        *verdict &= next;
                    } else {
                        *verdict |= next;
                    }
                }
            }
            if matches!(node, Node::Nor(_)) {
                for verdict in &mut verdicts {
                    *verdict = !*verdict;
                }
            }
            verdicts
        }
        Node::Xor(a, b) => {
            let (a, b) = (child(a)?, child(b)?);
            a.into_iter().zip(b).map(|(a, b)| a != b).collect()
        }
        Node::Not(inner) => child(inner)?.into_iter().map(|verdict| !verdict).collect(),
        Node::Leaf(leaf) => leaf_verdicts(leaf, (names, columns), members, is_cancelled)?,
    })
}

/// The evaluator's verdict on a row holding only `cell` under `name`.
fn evaluate(pred: &FieldPred, name: &str, cell: Option<Json>) -> Result<bool, QueryError> {
    let mut row = Map::new();
    if let Some(cell) = cell {
        row.insert(name.to_owned(), cell);
    }
    // No compiled leaf reads the catalog type.
    crate::eval_pred(&|_| Ok(None), pred, &row)
}

fn leaf_verdicts(
    leaf: &Leaf<'_>,
    (names, columns): (&[String], &[Arc<Column>]),
    members: usize,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Vec<bool>, QueryError> {
    let Some(slot) = leaf.column else {
        // No row holds the field.
        return Ok(vec![evaluate(leaf.pred, "", None)?; members]);
    };
    let (name, column) = (&names[slot], &*columns[slot]);
    let mut cached: HashMap<(u8, u64), bool, BuildHasherDefault<CodeHasher>> = HashMap::default();
    let mut verdicts = Vec::with_capacity(members);
    for at in 0..members {
        if at.is_multiple_of(POLL_ROWS) && is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        let number = match column.number(at) {
            Some(Number::Int(int)) => Some(Scalar::Int64(int)),
            // JSON holds no other float: the evaluator sees `null`.
            Some(Number::Float(float)) if float.is_finite() => Some(Scalar::Float64(float)),
            _ => None,
        };
        let verdict = match (&leaf.numeric, number) {
            (Some(kernel), Some(number)) => kernel.holds(&number),
            _ => {
                let code = column.code(at);
                if let Some(verdict) = cached.get(&code) {
                    *verdict
                } else {
                    let verdict =
                        evaluate(leaf.pred, name, column.cell(at).map(|cell| cell.to_json()))?;
                    cached.insert(code, verdict);
                    verdict
                }
            }
        };
        verdicts.push(verdict);
    }
    Ok(verdicts)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{json, Map, Value as Json};

    use super::{matches, Column};
    use crate::aggregate_rows::Cell;
    use crate::{Expr, FieldPred, QueryError};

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

        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next() % n as u64).unwrap()
        }

        fn of<T: Clone>(&mut self, from: &[T]) -> T {
            from[self.below(from.len())].clone()
        }
    }

    const NAMES: [&str; 4] = ["price", "category", "active", "mixed"];

    fn values() -> Vec<Json> {
        vec![
            json!(0),
            json!(1),
            json!(-3),
            json!(100),
            json!(9_007_199_254_740_993i64),
            json!(i64::MIN),
            json!(0.0),
            json!(-0.0),
            json!(1.0),
            json!(1.4),
            json!(99.999),
            json!(100.0),
            json!(1.0e300),
            json!("music"),
            json!("books"),
            json!("Music"),
            json!("1.2"),
            json!("2024-05-01T00:00:00Z"),
            json!(""),
            json!(true),
            json!(false),
            Json::Null,
            json!(u64::MAX),
            json!({ "__datetime": "2024-05-01T00:00:00Z" }),
        ]
    }

    fn cell(rng: &mut Rng, name: &str) -> Option<Cell> {
        if rng.below(8) == 0 {
            return None;
        }
        Some(match name {
            "price" => match rng.below(6) {
                0 => Cell::Int(i64::try_from(rng.below(300)).unwrap() - 100),
                1 => rng.of(&[
                    Cell::Float(f64::NAN),
                    Cell::Float(f64::INFINITY),
                    Cell::Float(-0.0),
                    Cell::Int(9_007_199_254_740_993),
                    Cell::Null,
                ]),
                _ => Cell::Float(f64::from(u32::try_from(rng.below(20_000)).unwrap()) / 97.0),
            },
            "category" => Cell::Str(rng.of(&["music", "books", "Music", "", "1.2"]).to_owned()),
            "active" => Cell::Bool(rng.below(2) == 0),
            _ => Cell::from_json(rng.of(&values())),
        })
    }

    fn leaf(rng: &mut Rng) -> FieldPred {
        let name = rng
            .of(&["price", "category", "active", "mixed", "PRICE", "absent"])
            .to_owned();
        let value = rng.of(&values());
        let list: Vec<Json> = (0..rng.below(4)).map(|_| rng.of(&values())).collect();
        let text = rng.of(&["mus", "", "1", "Bo"]).to_owned();
        match rng.below(13) {
            0 => FieldPred::Eq(name, value),
            1 => FieldPred::Ne(name, value),
            2 => FieldPred::Gt(name, value),
            3 => FieldPred::Gte(name, value),
            4 => FieldPred::Lt(name, value),
            5 => FieldPred::Lte(name, value),
            6 => FieldPred::In(name, list),
            7 => FieldPred::Nin(name, list),
            8 => FieldPred::Exists(name, rng.below(2) == 0),
            9 => FieldPred::IsNull(name, rng.below(2) == 0),
            10 => FieldPred::Contains(name, text),
            11 => FieldPred::StartsWith(name, text),
            _ => FieldPred::EndsWith(name, text),
        }
    }

    fn expr(rng: &mut Rng, depth: usize) -> Expr {
        if depth == 0 || rng.below(3) == 0 {
            return Expr::Field(leaf(rng));
        }
        let items = |rng: &mut Rng| (0..=rng.below(3)).map(|_| expr(rng, depth - 1)).collect();
        match rng.below(5) {
            0 => Expr::And(items(rng)),
            1 => Expr::Or(items(rng)),
            2 => Expr::Nor(items(rng)),
            3 => Expr::Xor(
                Box::new(expr(rng, depth - 1)),
                Box::new(expr(rng, depth - 1)),
            ),
            _ => Expr::Not(Box::new(expr(rng, depth - 1))),
        }
    }

    /// The evaluator on the row point reads would build (every column's
    /// cell), as `eval_expr_ctx` combines field predicates.
    fn reference(expr: &Expr, row: &Map<String, Json>) -> Result<bool, QueryError> {
        Ok(match expr {
            Expr::And(items) => {
                for item in items {
                    if !reference(item, row)? {
                        return Ok(false);
                    }
                }
                true
            }
            Expr::Or(items) | Expr::Nor(items) => {
                let mut any = false;
                for item in items {
                    if reference(item, row)? {
                        any = true;
                        break;
                    }
                }
                any != matches!(expr, Expr::Nor(_))
            }
            Expr::Xor(a, b) => reference(a, row)? != reference(b, row)?,
            Expr::Not(inner) => !reference(inner, row)?,
            Expr::Field(pred) => crate::eval_pred(&|_| Ok(None), pred, row)?,
            Expr::Related(_) => unreachable!("not generated"),
        })
    }

    /// Leaf-by-leaf verdicts over the columns are the evaluator's on every
    /// row: ranges, equality and lists over integers, floats (negative
    /// zero, a float JSON cannot hold, integers beyond 2^53), text, typed
    /// values and absent fields, against bounds of every kind.
    #[test]
    fn leaf_verdicts_over_columns_match_the_evaluator_on_every_row() {
        for seed in 1..=400u64 {
            let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ seed.wrapping_mul(0x2545_f491_4f6c_dd1d));
            let rows = 1 + rng.below(400);
            let ords: Vec<u64> = (0..rows as u64).map(|n| n * 2 + 5).collect();
            let names: Vec<String> = NAMES.iter().map(|name| (*name).to_owned()).collect();
            let cells: Vec<Vec<Option<Cell>>> = NAMES
                .iter()
                .map(|name| (0..rows).map(|_| cell(&mut rng, name)).collect())
                .collect();
            let columns: Vec<Arc<Column>> = cells
                .iter()
                .map(|cells| Arc::new(Column::of_cells(ords.clone(), cells.clone())))
                .collect();
            let filter = expr(&mut rng, 3);
            let got = matches(&names, &columns, &filter, &|| false)
                .unwrap()
                .expect("every generated leaf is served");
            for at in 0..rows {
                let mut row = Map::new();
                for (name, column) in names.iter().zip(&columns) {
                    if let Some(cell) = column.cell(at) {
                        row.insert(name.clone(), cell.to_json());
                    }
                }
                assert_eq!(
                    got[at],
                    reference(&filter, &row).unwrap(),
                    "seed {seed}, row {at}: {filter:?} on {row:?}"
                );
            }
        }
    }

    #[test]
    fn leaves_that_read_the_catalog_or_the_record_id_are_not_served() {
        let names = vec!["price".to_owned()];
        let columns = vec![Arc::new(Column::of_cells(
            vec![1],
            vec![Some(Cell::Int(1))],
        ))];
        for pred in [
            FieldPred::Type("price".into(), "number".into()),
            FieldPred::Id("0000".into()),
            FieldPred::Within("price".into(), json!({})),
        ] {
            let filter = Expr::And(vec![
                Expr::Field(FieldPred::Exists("price".into(), true)),
                Expr::Field(pred),
            ]);
            assert!(matches(&names, &columns, &filter, &|| false)
                .unwrap()
                .is_none());
        }
    }
}
