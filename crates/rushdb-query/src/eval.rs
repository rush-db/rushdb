//! Expression and predicate evaluation over a record, and the value comparisons it uses.

use crate::{
    adjacency, any_element, canonical_scalar_cmp, cycle, doc_equals_literal, expand, infer_scalar,
    spatial, type_held, Arc, Direction, Expr, FieldPred, Json, Lmpg, LogicalType, Map, QueryError,
    QuerySnapshot, Scalar, ID_FIELD,
};

/// Scalar ordering for collected-record sorting: numeric for numbers,
/// lexical for strings (ISO datetimes order correctly), else equal.
pub(crate) fn scalar_cmp(a: Option<&Json>, b: Option<&Json>) -> Option<std::cmp::Ordering> {
    let (Some(a), Some(b)) = (a, b) else {
        return None;
    };
    match (a, b) {
        (Json::Number(_), Json::Number(_)) => {
            let left = infer_scalar(a).map(|(_, scalar)| scalar);
            let right = infer_scalar(b).map(|(_, scalar)| scalar);
            left.as_ref()
                .zip(right.as_ref())
                .and_then(|(left, right)| canonical_scalar_cmp(left, right))
        }
        (Json::String(x), Json::String(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

/// Traversal-capable evaluation context. Records-perspective execution
/// routes through this when the `where` tree contains `Expr::Related`.
pub struct EvalCtx<'a> {
    /// Engine handle used for tenant scope and store access.
    pub lmpg: &'a Lmpg,
    /// Pinned snapshot all traversal reads resolve against.
    pub snap: QuerySnapshot,
    /// Cooperative cancellation probe, when the caller supplied one.
    pub is_cancelled: Option<&'a dyn Fn() -> bool>,
    /// `$cycle` graphs built for this query.
    pub(crate) cycles: cycle::CycleGraphs,
    /// Declared types resolved for this query, by normalized name: a range
    /// predicate asks once per record (READ-1: two catalog reads per record
    /// and predicate).
    pub(crate) declared_types:
        std::cell::RefCell<std::collections::HashMap<String, Option<LogicalType>>>,
    /// The typed definitions `(pid, type)` of each name stored under more
    /// than one type (empty otherwise), by normalized name: a record of such
    /// a name is matched by the definition it holds, not the first one.
    pub(crate) record_types:
        std::cell::RefCell<std::collections::HashMap<String, Vec<(u64, LogicalType)>>>,
    /// Adjacency opened for this query, by relationship type and direction:
    /// a per-candidate traversal reuses it, and its storage reads are
    /// rented toward a resident graph once, when the query ends.
    adjacencies: std::cell::RefCell<AdjacencyByShape>,
}

pub(crate) type AdjacencyByShape =
    std::collections::HashMap<(Option<String>, Direction), std::rc::Rc<adjacency::TypeAdjacency>>;

impl<'a> EvalCtx<'a> {
    /// A context reading `snap`, polling `is_cancelled` between steps.
    pub(crate) fn at(
        lmpg: &'a Lmpg,
        snap: QuerySnapshot,
        is_cancelled: Option<&'a dyn Fn() -> bool>,
    ) -> Self {
        EvalCtx {
            lmpg,
            snap,
            is_cancelled,
            cycles: cycle::CycleGraphs::default(),
            declared_types: std::cell::RefCell::default(),
            record_types: std::cell::RefCell::default(),
            adjacencies: std::cell::RefCell::default(),
        }
    }

    /// The adjacency of `rel_type` along `direction` for this query.
    pub(crate) fn adjacency(
        &self,
        rel_type: Option<&str>,
        direction: Direction,
    ) -> std::rc::Rc<adjacency::TypeAdjacency> {
        let key = (rel_type.map(str::to_owned), direction);
        if let Some(open) = self.adjacencies.borrow().get(&key) {
            return std::rc::Rc::clone(open);
        }
        let open = std::rc::Rc::new(adjacency::TypeAdjacency::open(
            &self.snap,
            self.lmpg.tenant,
            rel_type,
            direction,
        ));
        self.adjacencies
            .borrow_mut()
            .insert(key, std::rc::Rc::clone(&open));
        open
    }

    /// Open a context pinned to the store's current committed view.
    ///
    /// # Errors
    ///
    /// Propagates a [`rushdb_storage::StorageError`] if the read view cannot
    /// be opened.
    pub fn new(lmpg: &'a Lmpg) -> Result<Self, QueryError> {
        Ok(EvalCtx::at(lmpg, Arc::new(lmpg.store.read_view()?), None))
    }

    /// Poll the cancellation probe between traversal steps. A no-op when
    /// the caller supplied no probe.
    ///
    /// # Errors
    /// Returns [`QueryError::Cancelled`] when the probe requests a stop.
    pub fn check_cancelled(&self) -> Result<(), QueryError> {
        if self.is_cancelled.is_some_and(|probe| probe()) {
            Err(QueryError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Evaluate `expr` on record `ord`, whose properties the predicate reads
/// are in `obj`.
pub(crate) fn eval_expr_ctx(
    ctx: &EvalCtx<'_>,
    expr: &Expr,
    obj: &Map<String, Json>,
    ord: u64,
) -> Result<bool, QueryError> {
    match expr {
        Expr::And(items) => {
            for item in items {
                if !eval_expr_ctx(ctx, item, obj, ord)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Expr::Or(items) | Expr::Nor(items) => {
            let inverted = matches!(expr, Expr::Nor(_));
            for item in items {
                if eval_expr_ctx(ctx, item, obj, ord)? {
                    return Ok(!inverted);
                }
            }
            Ok(inverted)
        }
        Expr::Xor(a, b) => Ok(eval_expr_ctx(ctx, a, obj, ord)? != eval_expr_ctx(ctx, b, obj, ord)?),
        Expr::Not(inner) => Ok(!eval_expr_ctx(ctx, inner, obj, ord)?),
        Expr::Field(pred) => eval_pred(&|name| type_held(ctx, name, ord), pred, obj),
        Expr::Related(rel) => expand::related_holds(ctx, ord, rel),
    }
}

/// The declared (catalog) type of a property name, when the caller has one.
pub(crate) type DeclaredType<'a> =
    dyn Fn(&str) -> Result<Option<rushdb_types::model::LogicalType>, QueryError> + 'a;

#[expect(
    clippy::too_many_lines,
    reason = "one exhaustive match over every field predicate keeps the operator semantics readable in a single place"
)]
pub(crate) fn eval_pred(
    declared_type: &DeclaredType<'_>,
    pred: &FieldPred,
    obj: &Map<String, Json>,
) -> Result<bool, QueryError> {
    Ok(match pred {
        FieldPred::Exists(name, want) => {
            let present = raw_field(obj, name).is_some();
            present == *want
        }
        FieldPred::IsNull(name, want) => {
            let v = raw_field(obj, name);
            let is_null = matches!(v, Some(Json::Null));
            is_null == *want
        }
        FieldPred::Eq(name, val) => match (raw_field(obj, name), val) {
            (Some(_), Json::Null) => matches!(raw_field(obj, name), Some(Json::Null)),
            (Some(actual), expected) => any_element(actual, |el| doc_equals_literal(el, expected)),
            (None, _) => false,
        },
        FieldPred::Ne(name, val) => {
            // $ne requires the field to be present (RushDB: value <> X).
            match raw_field(obj, name) {
                None => false,
                Some(actual) => !any_element(actual, |el| doc_equals_literal(el, val)),
            }
        }
        FieldPred::In(name, vals) => match raw_field(obj, name) {
            None => false,
            Some(actual) => {
                any_element(actual, |el| vals.iter().any(|v| doc_equals_literal(el, v)))
            }
        },
        FieldPred::Contains(name, sub) => raw_field(obj, name).is_some_and(|j| {
            let sub = sub.to_lowercase();
            any_element(j, |el| {
                el.as_str()
                    .is_some_and(|st| st.to_lowercase().contains(sub.as_str()))
            })
        }),
        FieldPred::StartsWith(name, prefix) => raw_field(obj, name).is_some_and(|j| {
            let prefix = prefix.to_lowercase();
            any_element(j, |el| {
                el.as_str()
                    .is_some_and(|st| st.to_lowercase().starts_with(prefix.as_str()))
            })
        }),
        FieldPred::Gt(name, bound) => range_any(raw_field(obj, name), bound, |o| {
            o == std::cmp::Ordering::Greater
        }),
        FieldPred::Gte(name, bound) => range_any(raw_field(obj, name), bound, |o| {
            o != std::cmp::Ordering::Less
        }),
        FieldPred::Lt(name, bound) => range_any(raw_field(obj, name), bound, |o| {
            o == std::cmp::Ordering::Less
        }),
        FieldPred::Lte(name, bound) => range_any(raw_field(obj, name), bound, |o| {
            o != std::cmp::Ordering::Greater
        }),
        FieldPred::Nin(name, vals) => {
            // $nin requires presence; present value must match none.
            match raw_field(obj, name) {
                None => false,
                Some(actual) => {
                    !any_element(actual, |el| vals.iter().any(|v| doc_equals_literal(el, v)))
                }
            }
        }
        FieldPred::EndsWith(name, suffix) => raw_field(obj, name).is_some_and(|j| {
            let suffix = suffix.to_lowercase();
            any_element(j, |el| {
                el.as_str()
                    .is_some_and(|st| st.to_lowercase().ends_with(suffix.as_str()))
            })
        }),
        FieldPred::Id(id) => obj
            .get(ID_FIELD)
            .and_then(|v| v.as_str())
            .is_some_and(|s| canonical_id(s) == canonical_id(id)),
        FieldPred::DatetimeComponent {
            field,
            which,
            value,
        } => raw_field(obj, field).is_some_and(|actual| {
            any_element(actual, |el| {
                rushdb_types::types::doc_scalar(el)
                    .and_then(|scalar| crate::datetime::component_value(&scalar, *which))
                    == Some(*value)
            })
        }),
        FieldPred::Within(name, region) => {
            let region = spatial::Region::parse(region).map_err(QueryError::InvalidPredicate)?;
            raw_field(obj, name).is_some_and(|value| any_element(value, |el| region.holds(el)))
        }
        FieldPred::Type(name, expected) => {
            let want = canonical_type_alias(&expected.to_lowercase());
            let (base_want, want_array) = match want.strip_suffix("[]") {
                Some(base) if !base.is_empty() => (Some(canonical_type_alias(base)), true),
                _ => (None, want == "array"),
            };
            let value = raw_field(obj, name);
            // A record without the property is only `null`: the catalog type
            // of the property name must not make it match anything else.
            if value.is_none() {
                return Ok(want == "null");
            }
            let is_array = matches!(value, Some(Json::Array(_)));

            // "array" matches any array-shaped value regardless of cardinality.
            if want == "array" {
                return Ok(is_array);
            }

            // declared-type match: a field whose definition resolves to the
            // expected logical type (datetime/string/number/boolean) matches
            // regardless of the reconstructed JSON shape
            if let Some(ty) = declared_type(name)? {
                let name_of =
                    |t: &rushdb_types::model::LogicalType| -> &'static str { t.api_name() };
                if want_array {
                    // `$type: "string[]"`: value must be an array whose element
                    // type is `string` (baseline reports string[] for arrays).
                    if is_array && name_of(&ty) == base_want.as_deref().unwrap_or("") {
                        return Ok(true);
                    }
                } else if name_of(&ty) == want {
                    // `$type: "string"` matches both scalar and string[] values
                    // (RushDB baseline stores array primitives as plain string).
                    return Ok(true);
                }
            }

            let shape_of = |v: &Json| -> &'static str {
                if let Some(scalar) = rushdb_types::types::tagged_scalar(v) {
                    scalar.logical_type().api_name()
                } else if v.is_string() {
                    "string"
                } else if v.is_number() {
                    "number"
                } else if v.is_boolean() {
                    "boolean"
                } else if v.is_array() {
                    "array"
                } else if v.is_object() {
                    "object"
                } else {
                    "null"
                }
            };

            if want_array {
                // element-shape fallback: any non-null element carries the
                // requested base type
                let base = base_want.as_deref().unwrap_or("");
                return Ok(
                    matches!(value, Some(Json::Array(items)) if items.iter().any(|el| shape_of(el) == base)),
                );
            }

            let actual = value.map_or("null", shape_of);
            actual == want
        }
    })
}

/// Whether `value` (or an element of it) compares with `bound` as `accept`
/// wants ([`rushdb_types::types::doc_cmp_literal`]).
pub(crate) fn range_any(
    value: Option<&Json>,
    bound: &Json,
    accept: impl Fn(std::cmp::Ordering) -> bool,
) -> bool {
    value.is_some_and(|value| {
        any_element(value, |el| {
            rushdb_types::types::doc_cmp_literal(el, bound).is_some_and(&accept)
        })
    })
}

/// Canonical client-facing type alias: `bool` is accepted as an alias for
/// `boolean` so legacy queries keep working after the type was renamed for
/// the client surface (NestJS/UI operate with `boolean`).
pub(crate) fn canonical_type_alias(t: &str) -> String {
    if t == "bool" {
        "boolean".to_string()
    } else {
        t.to_string()
    }
}

/// Total order for ORDER BY. Handles NaN deterministically (NaN sorts below
/// every number — `partial_cmp(NaN, _) == None` breaks `sort_by`'s total-order
/// requirement), and gives mixed non-numeric types a stable string fallback so
/// the comparator stays transitive.
pub(crate) fn json_value_cmp(a: &Json, b: &Json) -> std::cmp::Ordering {
    // Typed values sort after every number, by type, then by value (a
    // point, which has no order, by its encoding).
    let typed = |v: &Json| {
        let scalar = rushdb_types::types::tagged_scalar(v)?;
        let ty = scalar.logical_type();
        Some((ty, scalar))
    };
    match (typed(a), typed(b)) {
        (Some((ta, x)), Some((tb, y))) => {
            return ta.tag().cmp(&tb.tag()).then_with(|| {
                rushdb_types::value::scalar_cmp(&x, &y).unwrap_or_else(|| {
                    let bytes = |s: &Scalar| {
                        rushdb_types::encoding::encode_order_preserving(s.logical_type(), s)
                            .unwrap_or_default()
                    };
                    bytes(&x).cmp(&bytes(&y))
                })
            });
        }
        (Some(_), None) => return std::cmp::Ordering::Greater,
        (None, Some(_)) => return std::cmp::Ordering::Less,
        (None, None) => {}
    }
    let numeric = |v: &Json| {
        infer_scalar(v).and_then(|(_, scalar)| match scalar {
            Scalar::Int64(_) | Scalar::Float64(_) => Some(scalar),
            _ => None,
        })
    };
    match (numeric(a), numeric(b)) {
        (Some(x), Some(y)) => canonical_scalar_cmp(&x, &y).unwrap_or(std::cmp::Ordering::Equal),
        // one side is not a real number (NaN or non-numeric): it sorts first
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (None, None) => match (a.as_str(), b.as_str()) {
            (Some(x), Some(y)) => x.cmp(y),
            _ => format!("{a}").cmp(&format!("{b}")),
        },
    }
}

pub(crate) fn raw_field<'a>(obj: &'a Map<String, Json>, name: &str) -> Option<&'a Json> {
    let norm = normalize(name);
    obj.iter()
        .find(|(k, _)| normalize(k) == norm)
        .map(|(_, v)| v)
}

pub(crate) fn canonical_id(id: &str) -> String {
    id.bytes()
        .filter(|byte| *byte != b'-')
        .map(|byte| (byte as char).to_ascii_lowercase())
        .collect()
}

/// Normalize a property/label name to the engine's canonical form.
#[must_use]
pub fn normalize(name: &str) -> String {
    rushdb_types::value::normalize_name(name)
}

pub(crate) fn resolve_field(obj: &Map<String, Json>, field: &str) -> Option<Json> {
    let field = field.strip_prefix("$record.").unwrap_or(field);
    // A row keyed by the request's own spelling (point-read rows, or a
    // record whose stored name is the request's) answers without
    // normalizing every key.
    if let Some(value) = obj.get(field) {
        return Some(value.clone());
    }
    let norm = normalize(field);
    obj.iter()
        .find(|(k, _)| normalize(k) == norm)
        .map(|(_, v)| v.clone())
}
