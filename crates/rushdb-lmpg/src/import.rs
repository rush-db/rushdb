use std::collections::{BTreeSet, HashMap};

use rushdb_types::ids::{OwnerKind, TenantId};
use rushdb_types::model::{LogicalType, TypeState};
use rushdb_types::value::{infer_scalar, normalize_name, scalar_equal, Scalar};
use serde_json::{json, Value as Json};

use crate::plan::FieldChange;
use crate::reader::keys_ext as kx;
use crate::reader::TryRead;
use crate::{Lmpg, LmpgError, RecordRef};

/// Bounded Rust ingestion frontend (document 21 slice): decodes one JSON
/// document into format-neutral drafts and lowers them through the same
/// mutation path as every other writer. Nested objects and arrays of
/// objects promote to child records joined by relationships; scalar arrays
/// decompose into ordered element occurrences; `null` becomes a live
/// explicit-Null occurrence under the `NativeV1` profile.
///
/// # Errors
/// Returns [`LmpgError::Conflict`] if `doc` is not a JSON object or any
/// underlying record/relationship write fails.
pub fn import_document(lmpg: &Lmpg, label: &str, doc: &Json) -> Result<RecordRef, LmpgError> {
    import_document_with_cancel(lmpg, label, doc, &|| false)
}

/// Imports one document while polling a caller-owned cancellation probe before
/// each recursive record and relationship mutation.
///
/// # Errors
/// Returns [`LmpgError::Conflict`] when cancellation is observed or the
/// document/mutation path fails.
pub fn import_document_with_cancel(
    lmpg: &Lmpg,
    label: &str,
    doc: &Json,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<RecordRef, LmpgError> {
    if is_cancelled() {
        return Err(LmpgError::Conflict("import cancelled".into()));
    }
    let Json::Object(fields) = doc else {
        return Err(LmpgError::Conflict("document must be an object".into()));
    };

    let mut scalars: Vec<(String, FieldChange)> = Vec::new();
    let mut children: Vec<(String, Vec<Json>)> = Vec::new();
    for (k, v) in fields {
        match v {
            Json::Object(_) => children.push((k.clone(), vec![v.clone()])),
            Json::Array(items) if items.iter().any(serde_json::Value::is_object) => {
                children.push((k.clone(), items.clone()));
            }
            other => scalars.push((
                k.clone(),
                if other.is_null() {
                    FieldChange::ExplicitNull
                } else {
                    FieldChange::Set(other.clone())
                },
            )),
        }
    }

    if is_cancelled() {
        return Err(LmpgError::Conflict("import cancelled".into()));
    }
    let record_ref = lmpg.create_record(label, None, std::mem::take(&mut scalars))?;

    for (key, docs) in &children {
        let rel_type = child_label(label, key);
        for d in docs {
            if is_cancelled() {
                return Err(LmpgError::Conflict("import cancelled".into()));
            }
            let child = import_document_with_cancel(lmpg, &rel_type, d, is_cancelled)?;
            if is_cancelled() {
                return Err(LmpgError::Conflict("import cancelled".into()));
            }
            lmpg.create_relationship(&child_label(label, key), record_ref, child, vec![])?;
        }
    }
    Ok(record_ref)
}

/// Transactional document import with cooperative cancellation checks.
///
/// All mutations remain in `tx`; cancellation therefore discards the whole
/// staged graph instead of leaving a partially imported root or child.
///
/// # Errors
/// Returns [`LmpgError::Conflict`] when cancellation is observed or staging
/// fails.
pub fn import_document_tx_with_cancel(
    lmpg: &Lmpg,
    label: &str,
    doc: &Json,
    tx: &mut rushdb_storage::TxAccumulator,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<RecordRef, LmpgError> {
    if is_cancelled() {
        return Err(LmpgError::Conflict("import cancelled".into()));
    }
    let Json::Object(fields) = doc else {
        return Err(LmpgError::Conflict("document must be an object".into()));
    };
    let mut scalars = Vec::new();
    let mut children = Vec::new();
    for (k, v) in fields {
        match v {
            Json::Object(_) => children.push((k.clone(), vec![v.clone()])),
            Json::Array(items) if items.iter().any(serde_json::Value::is_object) => {
                children.push((k.clone(), items.clone()));
            }
            other => scalars.push((
                k.clone(),
                if other.is_null() {
                    FieldChange::ExplicitNull
                } else {
                    FieldChange::Set(other.clone())
                },
            )),
        }
    }
    if is_cancelled() {
        return Err(LmpgError::Conflict("import cancelled".into()));
    }
    let record_ref = lmpg.create_record_tx(label, None, scalars, Some(tx))?;
    for (key, docs) in children {
        let rel_type = child_label(label, &key);
        for child_doc in docs {
            if is_cancelled() {
                return Err(LmpgError::Conflict("import cancelled".into()));
            }
            let child =
                import_document_tx_with_cancel(lmpg, &rel_type, &child_doc, tx, is_cancelled)?;
            if is_cancelled() {
                return Err(LmpgError::Conflict("import cancelled".into()));
            }
            lmpg.create_relationship_tx(&rel_type, record_ref, child, vec![], Some(tx))?;
        }
    }
    Ok(record_ref)
}

/// Derive the child label for a nested key: `{parent}/{KEY}`, where non
/// alphanumeric characters in `key` become `_` and letters are uppercased.
///
/// # Examples
///
/// ```
/// use rushdb_lmpg::import::child_label;
///
/// assert_eq!(child_label("Person", "first name"), "Person/FIRST_NAME");
/// ```
#[must_use]
pub fn child_label(parent: &str, key: &str) -> String {
    let mut out = String::new();
    for c in key.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c.to_ascii_uppercase());
        } else {
            out.push('_');
        }
    }
    format!("{parent}/{out}")
}

/// Streaming line-delimited importers (document 21 slice): the Rust engine
/// decodes bytes, normalizes and lowers documents through the same
/// mutation path; source framing never changes graph shape or IDs.
///
/// # Errors
/// Returns [`LmpgError::Conflict`] if a line cannot be read or parsed, or any
/// document write fails.
pub fn import_jsonl(
    lmpg: &Lmpg,
    label: &str,
    input: impl std::io::Read,
) -> Result<Vec<RecordRef>, LmpgError> {
    use std::io::BufRead;
    let reader = std::io::BufReader::new(input);
    let mut out = Vec::new();
    for (line_no, line) in reader.lines().enumerate() {
        let line = match line {
            Ok(l) => l.trim().to_string(),
            Err(e) => return Err(LmpgError::Conflict(format!("read error at {line_no}: {e}"))),
        };
        if line.is_empty() {
            continue;
        }
        let doc: Json = serde_json::from_str(&line)
            .map_err(|e| LmpgError::Conflict(format!("bad json on line {line_no}: {e}")))?;
        out.push(import_document(lmpg, label, &doc)?);
    }
    Ok(out)
}

/// Merge/upsert resolution (document 21): when a document carries `__id`
/// the ingestion path resolves it against existing identity instead of
/// minting a new one; fields overwrite via the normal delete+put flow.
///
/// # Errors
/// Returns [`LmpgError::Conflict`] if the document is not an object, `__id`
/// is malformed, or the read/write fails.
pub fn upsert_document(lmpg: &Lmpg, label: &str, doc: &Json) -> Result<RecordRef, LmpgError> {
    let Json::Object(obj) = doc else {
        return Err(LmpgError::Conflict("document must be an object".into()));
    };

    let Some(id_val) = obj.get("__id").and_then(|v| v.as_str()) else {
        return import_document(lmpg, label, doc);
    };
    let bytes = decode_simple_hex(id_val)
        .ok_or_else(|| LmpgError::Conflict("__id is not a 32-char hex string".into()))?;

    let snap = lmpg
        .store
        .read_view()
        .map_err(|e| LmpgError::Conflict(e.to_string()))?;
    let existing = crate::reader::try_access::record_by_id(
        &snap,
        lmpg.tenant,
        &rushdb_types::ids::RecordId(bytes),
    )
    .map_err(|e| LmpgError::Conflict(e.to_string()))?;

    let explicit = Some(bytes);
    if let Some(hdr) = existing {
        let mut scalars: Vec<(String, FieldChange)> = Vec::new();
        for (k, v) in obj {
            if k == "__id" || k == "__label" {
                continue;
            }
            scalars.push((
                k.clone(),
                if v.is_null() {
                    FieldChange::ExplicitNull
                } else {
                    FieldChange::Set(v.clone())
                },
            ));
        }
        // updates target record `hdr.ordinal` owned by public id bytes
        lmpg.update_fields(
            RecordRef {
                record_id: bytes,
                ordinal: hdr.ordinal,
            },
            std::mem::take(&mut scalars),
        )?;
        Ok(RecordRef {
            record_id: bytes,
            ordinal: hdr.ordinal,
        })
    } else {
        let mut scalars: Vec<(String, FieldChange)> = Vec::new();
        for (k, v) in obj {
            if k == "__id" || k == "__label" {
                continue;
            }
            scalars.push((
                k.clone(),
                if v.is_null() {
                    FieldChange::ExplicitNull
                } else {
                    FieldChange::Set(v.clone())
                },
            ));
        }
        lmpg.create_record(label, explicit, scalars)
    }
}

fn hex_nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Decodes a 32-character (dashes optional) hex string into 16 bytes.
#[must_use]
pub fn decode_simple_hex(hex: &str) -> Option<[u8; 16]> {
    let hex: String = hex.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, byte) in out.iter_mut().enumerate() {
        let hi = hex_nibble(hex.as_bytes()[i * 2])?;
        let lo = hex_nibble(hex.as_bytes()[i * 2 + 1])?;
        *byte = (hi << 4) | lo;
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Product-parity import (reference: platform/core entity import-export).
// BFS serializer mirrors the product's serializeBFS: nested objects and
// arrays of objects promote to child records joined by relationships; scalar
// arrays stay as ordered-many property values; `$vectors` are extracted as
// data drafts (the DB never embeds — NestJS owns model calls). mergeBy upsert
// matches existing records by property equality within a label (empty
// mergeBy = match on all keys), reusing children so parents can relink.
// ---------------------------------------------------------------------------

/// Default relationship type used when no explicit type is configured.
pub const RUSHDB_RELATION_DEFAULT: &str = "__RUSHDB__RELATION__DEFAULT__";

/// Options controlling product-parity import (type suggestion, label casing,
/// merge behavior, relationship typing).
#[expect(
    clippy::struct_excessive_bools,
    reason = "these flags mirror the reference importer's independent boolean options and are part of the public option surface"
)]
#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// Infer types (numbers, booleans, datetimes) from string values.
    pub suggest_types: bool,
    /// When set, numeric-looking strings become numbers under suggestTypes.
    pub convert_numeric_values_to_numbers: bool,
    /// Uppercase inferred labels.
    pub capitalize_labels: bool,
    /// Skip empty strings and arrays with only empty strings.
    pub skip_empty_values: bool,
    /// Default relationship type for nested joins.
    pub relationship_type: Option<String>,
    /// Per-child-key relationship types (`relationshipTypes`): nested ingest
    /// joins the parent to a child under JSON key `K` with
    /// `relationship_types[K]`, falling back to `relationship_type`. This is
    /// the only way to keep heterogeneous edge types (e.g. `HAS_NEST_*`)
    /// through one nested document; the type survives verbatim.
    pub relationship_types: std::collections::BTreeMap<String, String>,
    /// `None` = mergeBy absent (plain create); `Some(vec)` = mergeBy
    /// provided — an empty vec matches on all keys (reference uses
    /// `Array.isArray(mergeBy)`, which is true for `[]`).
    pub merge_by: Option<Vec<String>>,
    /// Merge strategy applied when upserting (`append`, `replace`, ...).
    pub merge_strategy: Option<String>,
    /// When true, importers return the created records in their result.
    pub return_result: bool,
    /// Types the write names for its properties (`propertyTypes`), by
    /// normalized name: such a value is stored as that type, never inferred.
    pub property_types: std::collections::BTreeMap<String, PropertyType>,
}

/// A type a write names for a property (`propertyTypes`), by the public
/// name reads report it under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropertyType {
    /// `number`: an integer or a float, as the JSON number is.
    Number,
    /// Any other public type (`string`, `boolean`, `date`, `point`, ...).
    Of(LogicalType),
}

impl PropertyType {
    /// The type a public name names; `None` for an unknown name.
    #[must_use]
    pub fn of_api_name(name: &str) -> Option<Self> {
        match LogicalType::of_api_name(name).as_slice() {
            [] => None,
            [only] => Some(PropertyType::Of(*only)),
            _ => Some(PropertyType::Number),
        }
    }

    /// The public name.
    #[must_use]
    pub const fn api_name(self) -> &'static str {
        match self {
            PropertyType::Number => "number",
            PropertyType::Of(ty) => ty.api_name(),
        }
    }
}

impl Default for ImportOptions {
    fn default() -> Self {
        ImportOptions {
            suggest_types: true,
            convert_numeric_values_to_numbers: false,
            capitalize_labels: false,
            skip_empty_values: false,
            relationship_type: None,
            relationship_types: std::collections::BTreeMap::new(),
            merge_by: None,
            merge_strategy: None,
            return_result: false,
            property_types: std::collections::BTreeMap::new(),
        }
    }
}

impl ImportOptions {
    /// Validate the shape of caller-provided import options before applying
    /// defaults. Unknown fields remain forward-compatible, but a known field
    /// with the wrong JSON type must not silently become an unrelated default.
    ///
    /// # Errors
    /// Returns a message when the options value or a known field has the wrong
    /// JSON type.
    pub fn validate_json(v: &Json) -> Result<(), String> {
        let object = v
            .as_object()
            .ok_or_else(|| "import options must be an object".to_string())?;
        for key in [
            "suggestTypes",
            "convertNumericValuesToNumbers",
            "capitalizeLabels",
            "skipEmptyValues",
            "returnResult",
            "merge",
        ] {
            if object.get(key).is_some_and(|value| !value.is_boolean()) {
                return Err(format!("import option `{key}` must be boolean"));
            }
        }
        for key in ["relationshipType", "mergeStrategy"] {
            if object.get(key).is_some_and(|value| !value.is_string()) {
                return Err(format!("import option `{key}` must be string"));
            }
        }
        if let Some(value) = object.get("relationshipTypes") {
            let map = value
                .as_object()
                .ok_or_else(|| "import option `relationshipTypes` must be object".to_string())?;
            if map.values().any(|value| !value.is_string()) {
                return Err("import option `relationshipTypes` values must be strings".into());
            }
        }
        if let Some(value) = object.get("mergeBy") {
            let values = value
                .as_array()
                .ok_or_else(|| "import option `mergeBy` must be array".to_string())?;
            if values.iter().any(|value| !value.is_string()) {
                return Err("import option `mergeBy` values must be strings".into());
            }
        }
        if let Some(value) = object.get("propertyTypes") {
            let map = value
                .as_object()
                .ok_or_else(|| "import option `propertyTypes` must be object".to_string())?;
            for (name, ty) in map {
                if ty.as_str().and_then(PropertyType::of_api_name).is_none() {
                    return Err(format!(
                        "import option `propertyTypes`: property `{name}` names an unknown type {ty}; use string, number, boolean, datetime, date, localdatetime, localtime, duration or point"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Parses import options from a JSON object, applying reference defaults.
    #[must_use]
    pub fn from_json(v: &Json) -> Self {
        let get = |k: &str| {
            v.get(k)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        };
        let mut opts = ImportOptions {
            suggest_types: v
                .get("suggestTypes")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true),
            convert_numeric_values_to_numbers: get("convertNumericValuesToNumbers"),
            capitalize_labels: get("capitalizeLabels"),
            skip_empty_values: get("skipEmptyValues"),
            relationship_type: v
                .get("relationshipType")
                .and_then(|x| x.as_str())
                .map(std::string::ToString::to_string),
            relationship_types: v
                .get("relationshipTypes")
                .and_then(|x| x.as_object())
                .map_or_default(|map| {
                    map.iter()
                        .filter_map(|(k, val)| val.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                }),
            merge_by: v.get("mergeBy").map(|x| {
                x.as_array().map_or_default(|a| {
                    a.iter()
                        .filter_map(|e| e.as_str().map(std::string::ToString::to_string))
                        .collect()
                })
            }),
            merge_strategy: v
                .get("mergeStrategy")
                .and_then(|x| x.as_str())
                .map(std::string::ToString::to_string),
            return_result: get("returnResult"),
            property_types: v
                .get("propertyTypes")
                .and_then(|x| x.as_object())
                .map_or_default(|map| {
                    map.iter()
                        .filter_map(|(name, ty)| {
                            let ty = PropertyType::of_api_name(ty.as_str()?)?;
                            Some((normalize_name(name), ty))
                        })
                        .collect()
                }),
        };
        // `merge: true` is a shorthand for "match on all incoming keys" — the
        // same as `mergeBy: []` with the append strategy. Without this a bare
        // `merge` option was silently ignored and re-imports created duplicates.
        if let Some(merge) = v.get("merge").and_then(serde_json::Value::as_bool) {
            if merge {
                if opts.merge_by.is_none() {
                    opts.merge_by = Some(vec![]);
                }
                if opts.merge_strategy.is_none() {
                    opts.merge_strategy = Some("append".to_string());
                }
            }
        }
        opts
    }

    /// The type the write names for property `name` (`propertyTypes`).
    #[must_use]
    pub fn explicit_type(&self, name: &str) -> Option<PropertyType> {
        if self.property_types.is_empty() {
            return None;
        }
        self.property_types.get(&normalize_name(name)).copied()
    }

    /// Whether text in property `name` stays text: the write names it
    /// `string`, or it is a `mergeBy` key without a named type, which is
    /// compared and stored exactly as sent. The all-keys mode (`mergeBy: []`,
    /// or a strategy alone) keeps typing every property.
    #[must_use]
    pub fn keeps_text(&self, name: &str) -> bool {
        match self.explicit_type(name) {
            Some(ty) => ty == PropertyType::Of(LogicalType::Utf8),
            None => self.merge_by.as_ref().is_some_and(|keys| {
                !keys.is_empty() && {
                    let norm = normalize_name(name);
                    norm != ID_KEY && keys.iter().any(|key| normalize_name(key) == norm)
                }
            }),
        }
    }

    /// Default relationship type, or [`RUSHDB_RELATION_DEFAULT`] when unset.
    #[must_use]
    pub fn rel_type(&self) -> &str {
        self.relationship_type
            .as_deref()
            .unwrap_or(RUSHDB_RELATION_DEFAULT)
    }

    /// Relationship type for a nested child under JSON key `child_key`:
    /// `relationshipTypes[key]` when configured, else the single
    /// `relationshipType` / default.
    pub fn rel_type_for(&self, child_key: &str) -> String {
        self.relationship_types
            .get(child_key)
            .map_or_else(|| self.rel_type(), String::as_str)
            .to_string()
    }

    /// Whether the options request an upsert (a merge strategy or mergeBy).
    #[must_use]
    pub fn upsert_requested(&self) -> bool {
        self.merge_strategy.is_some() || self.merge_by.is_some()
    }
}

/// One inline vector attached to a draft record's property.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineVectorEntry {
    /// Property the vector is bound to.
    pub property_name: String,
    /// Vector components: a number array or `{"f32": "<base64>"}` (see
    /// [`rushdb_protocol::vector_wire`]).
    #[serde(deserialize_with = "rushdb_protocol::vector_wire::deserialize")]
    pub vector: Vec<f32>,
    /// Optional similarity function name.
    pub similarity_function: Option<String>,
    /// Index/space name; see `rushdb_protocol::VectorQuery::index`. With
    /// `resources.require-vector-index-name` off, an absent name matches the
    /// scope's indexes by `(label, property, dimensions, similarity)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<String>,
}

/// A record draft produced by the BFS serializer.
#[derive(Debug, Clone)]
pub struct BfsRecord {
    /// Draft-local id, replaced by the persisted id after upsert.
    pub draft_id: [u8; 16],
    /// Record label.
    pub label: String,
    /// Planned field writes.
    pub properties: Vec<(String, FieldChange)>,
    /// Caller-chosen record id; `None` allocates one. Creating a record
    /// whose id already exists fails.
    pub explicit_id: Option<[u8; 16]>,
}

/// A relationship draft joining two record drafts.
#[derive(Debug, Clone)]
pub struct BfsRelation {
    /// Source record draft id.
    pub source: [u8; 16],
    /// Target record draft id.
    pub target: [u8; 16],
    /// Relationship type.
    pub rel_type: String,
}

/// A draft record carrying inline vectors extracted from `$vectors`.
#[derive(Debug, Clone)]
pub struct VectorDraft {
    /// Draft-local id.
    pub draft_id: [u8; 16],
    /// Record label.
    pub label: String,
    /// Inline vector entries.
    pub entries: Vec<InlineVectorEntry>,
}

/// The complete plan produced by the BFS serializer.
#[derive(Debug, Clone, Default)]
pub struct BfsPlan {
    /// Record drafts.
    pub records: Vec<BfsRecord>,
    /// Relationship drafts.
    pub relations: Vec<BfsRelation>,
    /// Vector drafts.
    pub vector_drafts: Vec<VectorDraft>,
    /// Validation failures encountered while extracting reserved fields.
    /// Import rejects a plan containing any error instead of treating a
    /// malformed reserved value as if it were absent.
    #[doc(hidden)]
    pub validation_errors: Vec<String>,
}

impl BfsPlan {
    /// Append `other` after this plan's drafts. Planning independent
    /// documents one slice at a time and appending the plans yields the
    /// plan of all of them at once when no document has nested children
    /// (children are queued after every top-level document of a call).
    pub fn append(&mut self, other: BfsPlan) {
        self.records.extend(other.records);
        self.relations.extend(other.relations);
        self.vector_drafts.extend(other.vector_drafts);
        self.validation_errors.extend(other.validation_errors);
    }
}

/// Mapping from a draft id to the persisted record id after an upsert.
pub struct UpsertIdMap {
    /// Draft-local id.
    pub draft_id: [u8; 16],
    /// Id of the matching persisted record.
    pub persisted_id: [u8; 16],
}

/// Whether a value is a `GeoJSON` point, or a non-empty array of them.
fn is_geojson_points(value: &Json) -> bool {
    use rushdb_types::types::point::parse_geojson;
    match value {
        Json::Object(_) => parse_geojson(value).is_some(),
        Json::Array(items) => {
            !items.is_empty() && items.iter().all(|item| parse_geojson(item).is_some())
        }
        _ => false,
    }
}

fn is_primitive(v: &Json) -> bool {
    !(v.is_object() || v.is_array() && v.as_array().is_some_and(|a| a.iter().any(Json::is_object)))
}

fn is_numeric_str(s: &str) -> bool {
    !s.is_empty() && s.parse::<f64>().is_ok()
}

/// JS `typeof`-like classification (null => "object") used to detect mixed
/// arrays, mirroring the reference `arrayIsConsistent`.
fn json_js_type(v: &Json) -> &'static str {
    match v {
        Json::Null | Json::Array(_) | Json::Object(_) => "object",
        Json::Bool(_) => "boolean",
        Json::Number(_) => "number",
        Json::String(_) => "string",
    }
}

/// `String(item)` equivalent used when a mixed/non-scalar array is coerced to
/// a string array (reference `value.map(String)`): arrays join elements with
/// ",", plain objects become "[object Object]", scalars stringify normally.
fn json_to_js_string(v: &Json) -> String {
    match v {
        Json::String(s) => s.clone(),
        Json::Null => "null".to_string(),
        Json::Bool(b) => b.to_string(),
        Json::Number(n) => n.to_string(),
        Json::Array(items) => items
            .iter()
            .map(json_to_js_string)
            .collect::<Vec<_>>()
            .join(","),
        Json::Object(_) => "[object Object]".to_string(),
    }
}

/// Scalar coercion mirroring the product's parsePrimitive under
/// `TImportOptions`, for the value of property `name`. A type the write
/// names for it (`propertyTypes`) is applied as is. Otherwise, with
/// `suggest_types`, ISO 8601 text becomes the temporal or duration value its
/// form writes ([`rushdb_types::types::infer_text`]), in arrays too when
/// every element has one form, and a `GeoJSON` point object a point; text
/// the options keep as text ([`ImportOptions::keeps_text`]) is not typed.
/// Borrowing form of [`coerce_value`]. `Ok(None)` leaves the property out
/// (`skipEmptyValues`).
///
/// # Errors
/// Returns a message naming the property when its value is not of the type
/// the write names.
pub fn coerce_change(
    name: &str,
    value: &Json,
    options: &ImportOptions,
) -> Result<Option<FieldChange>, String> {
    coerce_value(name, value.clone(), options)
}

/// [`coerce_change`] taking the value by value, so an ingested string or
/// array moves into the planned write instead of being copied.
///
/// # Errors
/// As [`coerce_change`].
pub fn coerce_value(
    name: &str,
    value: Json,
    options: &ImportOptions,
) -> Result<Option<FieldChange>, String> {
    if value.is_null() {
        // explicit Null (document 22): a live null occurrence, never an
        // untypeable `Set(null)` that the planner would reject
        return Ok(Some(FieldChange::ExplicitNull));
    }
    if let Some(ty) = options.explicit_type(name) {
        return explicit_value(name, ty, value, options);
    }
    Ok(inferred_value(value, options, options.keeps_text(name)))
}

/// A value of a property the write names no type for. `keep_text` turns
/// inference off for this property alone.
fn inferred_value(value: Json, options: &ImportOptions, keep_text: bool) -> Option<FieldChange> {
    let suggest_types = options.suggest_types && !keep_text;
    // A GeoJSON point is always a point (an object has no other form a
    // property holds); text is typed by its form under `suggest_types`.
    if suggest_types || is_geojson_points(&value) {
        if let Some(typed) = typed_value(&value) {
            return Some(FieldChange::Set(typed));
        }
    }
    if let Json::Array(items) = &value {
        if items.is_empty() {
            // Product parity: a genuinely empty array is preserved as `[]`
            // (the reference stores `property.value = []`), never collapsed to
            // null. The write path persists a payload-free EmptyArray marker
            // occurrence so reconstruction emits a real `[]`.
            return Some(FieldChange::Set(Json::Array(vec![])));
        }
        let is_scalar = |i: &Json| matches!(i, Json::Bool(_) | Json::Number(_) | Json::String(_));
        // pass-through: all-null arrays (kept as explicit-null elements) and
        // uniform scalar arrays (same JS type, no nulls/objects/nested arrays)
        let all_null = items.iter().all(serde_json::Value::is_null);
        let uniform_scalars = items.iter().all(is_scalar)
            && items
                .iter()
                .map(|i| json_js_type(i))
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                == 1;
        if !(all_null || uniform_scalars) {
            // mixed scalar types, nulls mixed with scalars, or non-scalar
            // elements (objects / nested arrays): coerce to strings — the
            // occurrence model is scalar-only and never rejects (product parity)
            let coerced: Vec<Json> = items
                .iter()
                .map(|i| Json::String(json_to_js_string(i)))
                .collect();
            return Some(FieldChange::Set(Json::Array(coerced)));
        }
    }
    if options.skip_empty_values {
        match value {
            Json::String(ref s) if s.is_empty() => return None,
            Json::Array(items) => {
                let stripped = strip_empty_strings(items)?;
                return Some(FieldChange::Set(Json::Array(stripped)));
            }
            _ => {}
        }
    }
    if suggest_types {
        if let Json::String(s) = &value {
            if options.convert_numeric_values_to_numbers && is_numeric_str(s) {
                if let Ok(i) = s.parse::<i64>() {
                    return Some(FieldChange::Set(json!(i)));
                }
                if !s.contains('.')
                    && !s.contains('e')
                    && !s.contains('E')
                    && s.parse::<u64>().is_ok()
                {
                    return Some(FieldChange::Set(value));
                }
                if let Ok(f) = s.parse::<f64>() {
                    return Some(FieldChange::Set(
                        serde_json::Number::from_f64(f).map_or(Json::Null, Json::Number),
                    ));
                }
            }
        }
    }
    // Inference only ever reads strings: with it off a string stays a string,
    // and numbers, booleans and uniform arrays keep their JSON types.
    Some(FieldChange::Set(value))
}

/// The array without its empty strings (`skipEmptyValues`); `None` when
/// nothing is left.
fn strip_empty_strings(items: Vec<Json>) -> Option<Vec<Json>> {
    let stripped: Vec<Json> = items
        .into_iter()
        .filter(|i| !(i.is_string() && i.as_str().is_some_and(str::is_empty)))
        .collect();
    (!stripped.is_empty()).then_some(stripped)
}

/// The value of property `name` stored as the type `ty` the write names:
/// an array element by element, a temporal, duration or point parsed from
/// its public form, a string, number or boolean as that JSON value. Nothing
/// is inferred and nothing is converted.
fn explicit_value(
    name: &str,
    ty: PropertyType,
    value: Json,
    options: &ImportOptions,
) -> Result<Option<FieldChange>, String> {
    let value = match value {
        Json::String(s) if options.skip_empty_values && s.is_empty() => return Ok(None),
        Json::Array(items) if options.skip_empty_values && !items.is_empty() => {
            match strip_empty_strings(items) {
                Some(items) => Json::Array(items),
                None => return Ok(None),
            }
        }
        value => value,
    };
    let typed = match value {
        Json::Array(items) if items.iter().all(Json::is_null) => Json::Array(items),
        Json::Array(items) => Json::Array(
            items
                .into_iter()
                .map(|item| explicit_scalar(name, ty, item))
                .collect::<Result<_, _>>()?,
        ),
        value => explicit_scalar(name, ty, value)?,
    };
    Ok(Some(FieldChange::Set(typed)))
}

/// One value of the type `ty`, in its document form.
fn explicit_scalar(name: &str, ty: PropertyType, value: Json) -> Result<Json, String> {
    use rushdb_types::types::{parse_literal, to_doc_json};
    let matches = match (ty, &value) {
        (PropertyType::Number, Json::Number(_))
        | (PropertyType::Of(LogicalType::Boolean), Json::Bool(_))
        | (PropertyType::Of(LogicalType::Utf8), Json::String(_)) => true,
        (PropertyType::Of(ty), _) if !ty.json_native() => {
            if let Some(scalar) = parse_literal(ty, &value) {
                return Ok(to_doc_json(&scalar));
            }
            false
        }
        _ => false,
    };
    if matches {
        return Ok(value);
    }
    Err(format!(
        "invalid value for property `{name}`: {value} is not a {}",
        ty.api_name()
    ))
}

/// The typed (tagged) form of a value whose form names a type under
/// `suggest_types`: ISO 8601 text, an array of text of one temporal form,
/// a `GeoJSON` point. `None` when the value keeps its JSON type.
fn typed_value(value: &Json) -> Option<Json> {
    use rushdb_types::types::{infer_text, point::parse_geojson, to_doc_json};
    use rushdb_types::value::Scalar;
    match value {
        Json::String(text) => infer_text(text).map(|scalar| to_doc_json(&scalar)),
        Json::Object(_) => parse_geojson(value).map(|point| to_doc_json(&Scalar::Point(point))),
        Json::Array(items) if !items.is_empty() => {
            let typed: Vec<Scalar> = items
                .iter()
                .map(|item| match item {
                    Json::String(text) => infer_text(text),
                    Json::Object(_) => parse_geojson(item).map(Scalar::Point),
                    _ => None,
                })
                .collect::<Option<_>>()?;
            let ty = typed[0].logical_type();
            typed
                .iter()
                .all(|scalar| scalar.logical_type() == ty)
                .then(|| Json::Array(typed.iter().map(to_doc_json).collect()))
        }
        _ => None,
    }
}

/// The JSON value of a `FieldChange` (for key matching against stored records).
#[must_use]
pub fn change_value(c: &FieldChange) -> Json {
    match c {
        FieldChange::Set(v) => v.clone(),
        FieldChange::ExplicitNull | FieldChange::Delete => Json::Null,
    }
}

fn capitalize(s: &str) -> String {
    s.to_uppercase()
}

struct QueueItem {
    key: String,
    value: Json,
    parent_id: Option<[u8; 16]>,
    skip: bool,
    /// Relationship type joining this item to its parent (per-child-key);
    /// `None` for roots.
    rel_type: Option<String>,
}

/// Product-parity BFS serializer (reference serializeBFS).
#[must_use]
pub fn serialize_bfs(data: &Json, label: &str, options: &ImportOptions) -> BfsPlan {
    serialize_bfs_owned(data.clone(), label, options)
}

/// [`serialize_bfs`] consuming the documents: every value moves into the
/// plan, so a large ingest holds one copy of its rows, not two.
#[expect(
    clippy::too_many_lines,
    reason = "the BFS walk must stay in one function so queue ordering and child-parent linkage remain visibly deterministic"
)]
#[must_use]
pub fn serialize_bfs_owned(data: Json, label: &str, options: &ImportOptions) -> BfsPlan {
    let mut plan = BfsPlan::default();
    // Breadth first: children go to the back, the next record comes off
    // the front. A `Vec` popped at index 0 shifted every queued row, which
    // made one call quadratic in its rows (a 240K-row CSV chunk moved
    // terabytes); a deque pops the front in place.
    let mut queue: std::collections::VecDeque<QueueItem> = std::collections::VecDeque::new();

    if let Json::Array(arr) = data {
        queue.reserve(arr.len());
        for value in arr {
            queue.push_back(QueueItem {
                key: if options.capitalize_labels {
                    capitalize(label)
                } else {
                    label.to_string()
                },
                value,
                parent_id: None,
                skip: false,
                rel_type: None,
            });
        }
    } else {
        let has_explicit_label = !label.trim().is_empty();
        let empty = serde_json::Map::new();
        let obj = data.as_object().unwrap_or(&empty);
        let has_primitive_at_root = obj.iter().any(|(_, v)| is_primitive(v));
        let complex_children_count = obj
            .iter()
            .filter(|(_, v)| {
                v.is_object()
                    || (v.is_array() && v.as_array().is_some_and(|a| a.iter().any(Json::is_object)))
            })
            .count();
        let skip = !has_explicit_label || !(has_primitive_at_root || complex_children_count > 1);
        queue.push_back(QueueItem {
            key: if options.capitalize_labels {
                capitalize(label)
            } else {
                label.to_string()
            },
            value: data,
            parent_id: None,
            skip,
            rel_type: None,
        });
    }

    while let Some(current) = queue.pop_front() {
        let mut record_draft = BfsRecord {
            draft_id: *uuid::Uuid::now_v7().as_bytes(),
            label: current.key.clone(),
            properties: Vec::new(),
            explicit_id: None,
        };

        let mut value_obj = match current.value {
            Json::Object(o) => o,
            _ => serde_json::Map::new(),
        };

        // `__id` names the record itself (the identity every read returns),
        // never a stored property: a create uses it as the new record's id
        // and an upsert by `__id` finds the record by id.
        if let Some(id) = value_obj.remove(ID_KEY) {
            match id
                .as_str()
                .and_then(|text| uuid::Uuid::parse_str(text).ok())
            {
                Some(id) => record_draft.explicit_id = Some(*id.as_bytes()),
                None => plan.validation_errors.push(format!(
                    "invalid __id {id}: a record id must be a UUID (32 hex digits, dashes optional)"
                )),
            }
        }

        let raw_vectors: Vec<InlineVectorEntry> = match value_obj.remove("$vectors") {
            Some(value) => match serde_json::from_value::<Vec<InlineVectorEntry>>(value) {
                Ok(entries) => entries,
                Err(error) => {
                    plan.validation_errors
                        .push(format!("invalid $vectors field: {error}"));
                    Vec::new()
                }
            },
            None => Vec::new(),
        };

        if !current.skip {
            if let Some(parent) = current.parent_id {
                plan.relations.push(BfsRelation {
                    source: parent,
                    target: record_draft.draft_id,
                    rel_type: current
                        .rel_type
                        .clone()
                        .unwrap_or_else(|| options.rel_type().to_string()),
                });
            }
            if !raw_vectors.is_empty() {
                plan.vector_drafts.push(VectorDraft {
                    draft_id: record_draft.draft_id,
                    label: record_draft.label.clone(),
                    entries: raw_vectors,
                });
            }
        }

        let child_parent_id = if current.skip {
            current.parent_id
        } else {
            Some(record_draft.draft_id)
        };

        for (key, value) in value_obj {
            if is_geojson_points(&value) {
                // A GeoJSON point (or an array of them) is a value, not a
                // nested record.
                match coerce_value(&key, value, options) {
                    Ok(Some(change)) => record_draft.properties.push((key, change)),
                    Ok(None) => {}
                    Err(error) => plan.validation_errors.push(error),
                }
            } else if value.is_object() {
                let rel_type = Some(options.rel_type_for(&key));
                queue.push_back(QueueItem {
                    key: if options.capitalize_labels {
                        capitalize(&key)
                    } else {
                        key
                    },
                    value,
                    parent_id: child_parent_id,
                    skip: false,
                    rel_type,
                });
            } else if value
                .as_array()
                .is_some_and(|a| a.iter().any(Json::is_object))
            {
                let rel_type = Some(options.rel_type_for(&key));
                let Json::Array(children) = value else {
                    unreachable!("checked to be an array above");
                };
                for val in children {
                    queue.push_back(QueueItem {
                        key: if options.capitalize_labels {
                            capitalize(&key)
                        } else {
                            key.clone()
                        },
                        value: val,
                        parent_id: child_parent_id,
                        skip: false,
                        rel_type: rel_type.clone(),
                    });
                }
            } else {
                match coerce_value(&key, value, options) {
                    Ok(Some(change)) => record_draft.properties.push((key, change)),
                    Ok(None) => {}
                    Err(error) => plan.validation_errors.push(error),
                }
            }
        }

        if !current.skip {
            plan.records.push(record_draft);
        }
    }

    plan
}

/// The records a label-less upsert could update: per label, the record whose
/// merge keys (the `mergeBy` list, or every given property) equal
/// `properties`. The caller updates a single match, refuses several (it
/// cannot tell which one was meant) and never creates on none, because the
/// engine does not invent a label.
///
/// # Errors
/// Returns [`LmpgError::Conflict`] when the lookup cannot read the store.
pub fn find_by_keys_any_label(
    lmpg: &Lmpg,
    properties: &[(String, FieldChange)],
    options: &ImportOptions,
) -> Result<Vec<(String, RecordRef)>, LmpgError> {
    check_merge_keys(options)?;
    // The update that follows writes these properties; a reserved name is
    // refused here, before the lookup, so it is never reported as no match.
    if let Some((name, _)) = properties
        .iter()
        .find(|(name, _)| rushdb_types::value::is_refused_property_name(name))
    {
        return Err(LmpgError::Plan(crate::plan::PlanError::ReservedName(
            name.clone(),
        )));
    }
    let keys = match &options.merge_by {
        Some(keys) if !keys.is_empty() => keys.clone(),
        _ => properties.iter().map(|(k, _)| k.clone()).collect(),
    };
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let snap = merge_snapshot(lmpg)?;
    let labels = crate::reader::try_access::labels(&snap, lmpg.tenant)
        .map_err(|error| LmpgError::Conflict(format!("merge lookup labels failed: {error}")))?;
    let mut index = MergeIndex::new(lmpg);
    let mut found = Vec::new();
    for label in labels {
        if let Some(record) = find_record_by_keys(
            lmpg,
            &snap,
            &mut index,
            &label,
            (&keys, None),
            properties,
            &BTreeSet::new(),
        )? {
            found.push((label, record));
        }
    }
    Ok(found)
}

fn merge_snapshot(lmpg: &Lmpg) -> Result<rushdb_storage::ReadView, LmpgError> {
    lmpg.store
        .read_view()
        .map_err(|error| LmpgError::Conflict(format!("merge lookup read failed: {error}")))
}

fn find_record_by_keys(
    lmpg: &Lmpg,
    snap: &impl TryRead,
    index: &mut MergeIndex,
    label: &str,
    (keys, explicit_id): (&[String], Option<[u8; 16]>),
    props: &[(String, FieldChange)],
    staged: &BTreeSet<u64>,
) -> Result<Option<RecordRef>, LmpgError> {
    if keys.iter().any(|key| normalize_name(key) == ID_KEY) {
        return find_record_by_id(lmpg, snap, label, (keys, explicit_id), props);
    }
    let Some(mut candidates) = index_candidates(snap, index, lmpg.tenant, label, keys, props)?
    else {
        return scan_record_by_keys(snap, lmpg.tenant, label, keys, props);
    };
    // Records staged in the same transaction are not in the derived rows yet.
    candidates.extend(staged);
    // Only the merge keys are read and decoded of each candidate.
    let selected = key_selection(keys);
    let pids = index.key_pids(snap, lmpg.tenant, keys)?;
    let mut session = crate::reconstruct::ReconstructSession::new(snap, lmpg.tenant);
    for ord in candidates {
        let Some(hdr) = crate::reader::try_access::record_by_ord(snap, lmpg.tenant, ord)
            .map_err(|error| LmpgError::Conflict(format!("merge lookup record failed: {error}")))?
        else {
            continue;
        };
        // Candidates come from the label's presence rows; re-check the label
        // against the header read at the same snapshot.
        if hdr.label != label {
            continue;
        }
        let Some(rec) = session
            .reconstruct_record_pids(ord, &pids, &selected)
            .map_err(|error| {
                LmpgError::Conflict(format!("merge lookup reconstruction failed: {error}"))
            })?
        else {
            continue;
        };
        if record_matches_keys(&rec, keys, props) {
            return Ok(Some(RecordRef {
                record_id: hdr.record_id,
                ordinal: ord,
            }));
        }
    }
    Ok(None)
}

/// An upsert keyed on `__id`: one id lookup instead of a label walk. The
/// record matches when it exists under `label` and its other keys are equal;
/// a draft without an `__id` cannot match.
fn find_record_by_id(
    lmpg: &Lmpg,
    snap: &impl TryRead,
    label: &str,
    (keys, explicit_id): (&[String], Option<[u8; 16]>),
    props: &[(String, FieldChange)],
) -> Result<Option<RecordRef>, LmpgError> {
    let Some(id) = explicit_id else {
        return Ok(None);
    };
    let Some(hdr) = crate::reader::try_access::record_by_id(
        snap,
        lmpg.tenant,
        &rushdb_types::ids::RecordId(id),
    )
    .map_err(|error| LmpgError::Conflict(format!("merge id lookup failed: {error}")))?
    else {
        return Ok(None);
    };
    if hdr.label != label {
        return Ok(None);
    }
    let others: Vec<String> = keys
        .iter()
        .filter(|key| normalize_name(key) != ID_KEY)
        .cloned()
        .collect();
    if !others.is_empty() {
        let rec = crate::reconstruct::ReconstructSession::new(snap, lmpg.tenant)
            .reconstruct_record_selected(hdr.ordinal, &key_selection(&others))
            .map_err(|error| {
                LmpgError::Conflict(format!("merge lookup reconstruction failed: {error}"))
            })?;
        if !rec.is_some_and(|rec| record_matches_keys(&rec, &others, props)) {
            return Ok(None);
        }
    }
    Ok(Some(RecordRef {
        record_id: id,
        ordinal: hdr.ordinal,
    }))
}

/// Candidate ordinals for every equality-matchable merge key: the
/// intersection of the per-key owner sets from the [`MergeIndex`]. `None`
/// means no key was matchable, so the caller must fall back to the label
/// scan; `Some(empty)` is a definitive non-match.
fn index_candidates(
    snap: &impl TryRead,
    index: &mut MergeIndex,
    tenant: TenantId,
    label: &str,
    keys: &[String],
    props: &[(String, FieldChange)],
) -> Result<Option<BTreeSet<u64>>, LmpgError> {
    let mut acc: Option<BTreeSet<u64>> = None;
    let mut indexed = false;
    for key in keys {
        let norm = normalize_name(key);
        if norm.is_empty() || rushdb_types::value::is_reserved_name(key) {
            continue;
        }
        let Some((_, change)) = props.iter().find(|(pk, _)| normalize_name(pk) == norm) else {
            // The incoming record cannot carry this key, so nothing can match:
            // the comparison requires every key to be present and equal.
            return Ok(Some(BTreeSet::new()));
        };
        let value = change_value(change);
        if infer_scalar(&value).is_none() {
            // Arrays, objects and nulls are not equality-indexed; exact-match
            // verification below still checks them.
            continue;
        }
        let Some(owners) = owners_for_key_value(snap, index, tenant, label, &norm, &value)? else {
            continue;
        };
        indexed = true;
        acc = Some(match acc {
            None => owners,
            Some(prev) => prev.intersection(&owners).copied().collect(),
        });
        if acc.as_ref().is_some_and(BTreeSet::is_empty) {
            return Ok(acc);
        }
    }
    if indexed {
        Ok(Some(acc.unwrap_or_default()))
    } else {
        Ok(None)
    }
}

/// `(definition type, encoding type, value)` probes for a merge key value:
/// the value under every type a filter compares it with
/// ([`rushdb_types::types::coerce_literal`]: so a date also finds a datetime
/// stored at its midnight, as 3.0.13 stored dates), and the encodings a
/// number may have. A stored value pairs a definition id with its own
/// encoding, and the two can disagree: `pick_typed_definition` widens an
/// Int64 write to an existing Float64 definition while `stage_put_values`
/// keeps the Int64 encoding. Empty for a value no scalar can equal.
fn key_probes(value: &Json) -> Vec<(LogicalType, LogicalType, Scalar)> {
    use rushdb_types::types::{coerce_literal, tagged_scalar};
    if let Some(scalar) = tagged_scalar(value) {
        let ty = scalar.logical_type();
        return vec![(ty, ty, scalar)];
    }
    let mut probes: Vec<(LogicalType, LogicalType, Scalar)> = LogicalType::ALL
        .into_iter()
        .filter_map(|ty| Some((ty, ty, coerce_literal(ty, value)?)))
        .collect();
    if let Json::String(text) = value {
        if let Some(scalar) = rushdb_types::types::infer_text(text) {
            let ty = scalar.logical_type();
            probes.push((ty, ty, scalar));
        }
    }
    match infer_scalar(value).map(|(_, scalar)| scalar) {
        Some(int @ Scalar::Int64(_)) => {
            probes.push((LogicalType::Float64, LogicalType::Int64, int));
        }
        Some(Scalar::Float64(f)) if f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 => {
            // An integral float (`9.0`) equals a stored integer `9`, kept in
            // its Int64 encoding under the Int64 or the widened Float64
            // definition.
            #[expect(
                clippy::cast_possible_truncation,
                reason = "integral and within the exactly representable range"
            )]
            let int = Scalar::Int64(f as i64);
            probes.push((LogicalType::Int64, LogicalType::Int64, int.clone()));
            probes.push((LogicalType::Float64, LogicalType::Int64, int));
        }
        _ => {}
    }
    probes.dedup();
    probes
}

/// Record ordinals of `label` whose property `norm` equals `value`. An
/// absent property family yields the empty set (no stored record can match);
/// the value is looked up under every type that could legally have stored it.
fn owners_for_key_value(
    snap: &impl TryRead,
    index: &mut MergeIndex,
    tenant: TenantId,
    label: &str,
    norm: &str,
    value: &Json,
) -> Result<Option<BTreeSet<u64>>, LmpgError> {
    let probes = key_probes(value);
    if probes.is_empty() {
        return Ok(None);
    }
    let Some(fid) = family_id(snap, tenant, norm)? else {
        return Ok(Some(BTreeSet::new()));
    };
    let mut owners = BTreeSet::new();
    // A Ready ordered index on the key holds `(entry, owner)` for every
    // typed definition of the property under this label: one range read per
    // probe instead of walking the label's presence rows.
    if let Some(id) = index.ordered(snap, tenant, label, norm)? {
        for (_, enc_ty, scalar) in &probes {
            let Some(entry) = value_entry(*enc_ty, scalar) else {
                continue;
            };
            let end = rushdb_storage::prefix_range(&entry).1;
            for (found, owner) in crate::index::entries(snap, tenant, id, &entry, &end)
                .map_err(|error| LmpgError::Conflict(format!("merge index read failed: {error}")))?
            {
                if found == entry {
                    owners.insert(owner);
                }
            }
        }
        return Ok(Some(owners));
    }
    for (pid_ty, enc_ty, scalar) in &probes {
        add_typed_owners(
            snap,
            index,
            (tenant, label, norm, fid),
            *pid_ty,
            *enc_ty,
            scalar,
            &mut owners,
        )?;
    }
    Ok(Some(owners))
}

/// `tag ‖ order-preserving payload` of a scalar: the occurrence entry the
/// value dictionary and ordered indexes key on.
fn value_entry(enc_ty: LogicalType, scalar: &Scalar) -> Option<Vec<u8>> {
    let enc = rushdb_types::encoding::encode_order_preserving(enc_ty, scalar).ok()?;
    let mut entry = Vec::with_capacity(enc.len() + 1);
    entry.push(rushdb_types::encoding::logical_tag(enc_ty));
    entry.extend_from_slice(&enc);
    Some(entry)
}

/// Extend `owners` with the owners of one `(definition, encoding)` pair:
/// `pid_ty` selects the property definition, `enc_ty` the value encoding.
fn add_typed_owners(
    snap: &impl TryRead,
    index: &mut MergeIndex,
    (tenant, label, norm, fid): (TenantId, &str, &str, u64),
    pid_ty: LogicalType,
    enc_ty: LogicalType,
    scalar: &Scalar,
    owners: &mut BTreeSet<u64>,
) -> Result<(), LmpgError> {
    let Some(pid) = property_id(snap, tenant, fid, pid_ty)? else {
        return Ok(());
    };
    let Some(entry) = value_entry(enc_ty, scalar) else {
        return Ok(());
    };
    if let Some(found) = index.values(snap, tenant, (label, norm, pid))?.get(&entry) {
        owners.extend(found);
    }
    Ok(())
}

/// Value → owners of `(label, pid)` at one snapshot, for merge matching.
/// Without a declared index a lookup must walk the label's presence
/// rows; building the map once per `(label, pid)` makes a chunk of `M`
/// lookups cost `O(label + M)` instead of `O(label × M)`.
/// Bytes one walked upsert-key value holds beside its payload: the owner
/// ordinal, its set node and the map entry.
const MERGE_ENTRY_BYTES: u64 = 64;

struct MergeIndex {
    values: HashMap<(String, u64), HashMap<Vec<u8>, BTreeSet<u64>>>,
    /// Ready ordered index id per `(label, normalized property)`, if any.
    ordered: HashMap<(String, String), Option<u32>>,
    /// The unindexed-walk limit: the largest key population walked without
    /// an index (none by default, QRY-3).
    walk_limit: Option<u64>,
    /// The working-set cap the walked values are charged against
    /// (`query-memory-max`, tightened by the request).
    memory_limit: Option<u64>,
    /// Every property id each normalized key name can be stored under.
    key_pids: HashMap<String, Vec<u64>>,
}

impl MergeIndex {
    fn new(lmpg: &Lmpg) -> Self {
        Self {
            values: HashMap::new(),
            ordered: HashMap::new(),
            walk_limit: lmpg.limits().unindexed_walk_max_owners(),
            memory_limit: lmpg.limits().query_memory_max_bytes(),
            key_pids: HashMap::new(),
        }
    }

    /// The property ids `keys` can be stored under, ascending: point reads
    /// of each key's family and of its definition per type, so a tracked
    /// read depends on those rows only.
    fn key_pids(
        &mut self,
        snap: &impl TryRead,
        tenant: TenantId,
        keys: &[String],
    ) -> Result<Vec<u64>, LmpgError> {
        let mut pids = Vec::new();
        for key in keys {
            let norm = normalize_name(key);
            if !self.key_pids.contains_key(&norm) {
                let mut found = Vec::new();
                if let Some(fid) = family_id(snap, tenant, &norm)? {
                    let states = LogicalType::all_type_states();
                    for state in states {
                        let raw =
                            snap.get(&kx::definition_key(tenant, fid, state))
                                .map_err(|error| {
                                    LmpgError::Conflict(format!(
                                        "merge definition lookup failed: {error}"
                                    ))
                                })?;
                        if let Some(raw) = raw {
                            let bytes: [u8; 8] = raw.as_slice().try_into().map_err(|_| {
                                LmpgError::Conflict("merge definition row has invalid width".into())
                            })?;
                            found.push(u64::from_be_bytes(bytes));
                        }
                    }
                }
                self.key_pids.insert(norm.clone(), found);
            }
            pids.extend(self.key_pids[&norm].iter().copied());
        }
        pids.sort_unstable();
        pids.dedup();
        Ok(pids)
    }

    /// The Ready ordered index on `(label, norm)` at this snapshot, if any.
    fn ordered(
        &mut self,
        snap: &impl TryRead,
        tenant: TenantId,
        label: &str,
        norm: &str,
    ) -> Result<Option<u32>, LmpgError> {
        if let Some(id) = self.ordered.get(&(label.to_owned(), norm.to_owned())) {
            return Ok(*id);
        }
        let id = crate::index::ready_ordered(snap, tenant, label, norm)
            .map_err(|error| LmpgError::Conflict(format!("merge index lookup failed: {error}")))?
            .map(|def| def.id);
        self.ordered.insert((label.to_owned(), norm.to_owned()), id);
        Ok(id)
    }

    fn values(
        &mut self,
        snap: &impl TryRead,
        tenant: TenantId,
        (label, norm, pid): (&str, &str, u64),
    ) -> Result<&HashMap<Vec<u8>, BTreeSet<u64>>, LmpgError> {
        let lookup = |error: rushdb_storage::StorageError| {
            LmpgError::Conflict(format!("merge value lookup failed: {error}"))
        };
        match self.values.entry((label.to_owned(), pid)) {
            std::collections::hash_map::Entry::Occupied(slot) => Ok(slot.into_mut()),
            std::collections::hash_map::Entry::Vacant(slot) => {
                // The population is exact (a counter) and known before the
                // walk: refuse a large one with the index to declare instead
                // of failing deep in the scan.
                let population =
                    crate::derived::prop_support_label(snap, tenant, OwnerKind::Record, pid, label)
                        .map_err(lookup)?;
                if let Some(limit) = self.walk_limit.filter(|limit| population > *limit) {
                    return Err(LmpgError::Conflict(format!(
                        "unindexed walk refused: upsert key `{norm}` would check {population} \
                         records of `{label}`, over the unindexed-walk limit ({limit}); declare \
                         an ordered index on `{norm}`"
                    )));
                }
                let mut map: HashMap<Vec<u8>, BTreeSet<u64>> = HashMap::new();
                let mut held = 0u64;
                for owner in crate::derived::presence_owners(
                    snap,
                    tenant,
                    OwnerKind::Record,
                    label,
                    pid,
                    rushdb_types::keys::NULLNESS_VALUE,
                )
                .map_err(lookup)?
                {
                    for occ in crate::reader::try_access::occurrences_of_pid(
                        snap,
                        tenant,
                        OwnerKind::Record,
                        owner,
                        pid,
                    )
                    .map_err(lookup)?
                    {
                        if let rushdb_types::occurrence::OccurrenceValue::Stored { ty } = occ.value
                        {
                            let mut entry = Vec::with_capacity(occ.payload.len() + 1);
                            entry.push(rushdb_types::encoding::logical_tag(ty));
                            entry.extend_from_slice(&occ.payload);
                            // The value, the owner and the map's own
                            // bookkeeping, charged like a query's working set.
                            held = held.saturating_add(entry.len() as u64 + MERGE_ENTRY_BYTES);
                            if let Some(limit) = self.memory_limit.filter(|limit| held > *limit) {
                                return Err(LmpgError::Conflict(format!(
                                    "query working set exceeded: upsert key `{norm}` walks the \
                                     values of {population} records of `{label}`, over \
                                     `query-memory-max` ({limit} bytes); declare an ordered \
                                     index on `{norm}`"
                                )));
                            }
                            map.entry(entry).or_default().insert(owner);
                        }
                    }
                }
                Ok(slot.insert(map))
            }
        }
    }
}

/// Family id for a normalized property name, or `None` when no record in the
/// tenant has ever carried the property.
fn family_id(snap: &impl TryRead, tenant: TenantId, norm: &str) -> Result<Option<u64>, LmpgError> {
    let raw = snap
        .get(&kx::family_sig_key(
            tenant,
            crate::plan::DEFAULT_NAMESPACE,
            OwnerKind::Record,
            norm,
        ))
        .map_err(|error| LmpgError::Conflict(format!("merge family lookup failed: {error}")))?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let bytes: [u8; 8] = raw
        .as_slice()
        .try_into()
        .map_err(|_| LmpgError::Conflict("merge family row has invalid width".into()))?;
    Ok(Some(u64::from_be_bytes(bytes)))
}

/// Property id for one logical type of a family, when a definition exists.
fn property_id(
    snap: &impl TryRead,
    tenant: TenantId,
    fid: u64,
    ty: LogicalType,
) -> Result<Option<u64>, LmpgError> {
    let raw = snap
        .get(&kx::definition_key(tenant, fid, TypeState::Known(ty)))
        .map_err(|error| LmpgError::Conflict(format!("merge definition lookup failed: {error}")))?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let bytes: [u8; 8] = raw
        .as_slice()
        .try_into()
        .map_err(|_| LmpgError::Conflict("merge definition row has invalid width".into()))?;
    Ok(Some(u64::from_be_bytes(bytes)))
}

/// Exact key comparison against a reconstructed record.
/// The merge keys by either spelling, for decoding only them of a record.
fn key_selection(keys: &[String]) -> std::collections::HashSet<String> {
    keys.iter()
        .flat_map(|key| [key.clone(), normalize_name(key)])
        .collect()
}

fn record_matches_keys(rec: &Json, keys: &[String], props: &[(String, FieldChange)]) -> bool {
    let Some(obj) = rec.as_object() else {
        return false;
    };
    keys.iter().all(|k| {
        let nk = normalize_name(k);
        let want = props
            .iter()
            .find(|(pk, _)| normalize_name(pk) == nk)
            .map(|(_, c)| change_value(c));
        let have = obj.get(&nk).or_else(|| {
            obj.iter()
                .find(|(ok, _)| normalize_name(ok) == nk)
                .map(|(_, v)| v)
        });
        match (want, have) {
            (Some(w), Some(h)) => key_values_equal(&w, h),
            _ => false,
        }
    })
}

/// Whether an incoming key value equals a stored one. Numbers compare by
/// value, not JSON representation: the planner widens an integer to `Float64`
/// when the property already has a float definition, so a re-import of `43`
/// must still match a stored `43.0` instead of creating a duplicate.
///
/// Text equals text byte for byte. Text also equals a stored temporal or
/// duration whose canonical text it is exactly: releases before 3.0.18
/// typed merge keys, and such a record still matches its key as sent then
/// (`2024-05-01T00:00:00Z`, not `2024-05-01T00:00:00.000Z`).
fn key_values_equal(want: &Json, have: &Json) -> bool {
    if want == have {
        return true;
    }
    if let Json::String(text) = want {
        if let Some(stored) = rushdb_types::types::tagged_scalar(have)
            .as_ref()
            .and_then(rushdb_types::types::literal_text)
        {
            return *text == stored;
        }
    }
    // `Scalar` has no UInt64 variant. Do not reinterpret a large JSON u64 as
    // a rounded Float64, which could make distinct merge keys equal.
    if [want, have].iter().any(|value| {
        value
            .as_number()
            .is_some_and(|number| number.is_u64() && number.as_i64().is_none())
    }) {
        return false;
    }
    match (infer_scalar(want), infer_scalar(have)) {
        (Some((_, left)), Some((_, right))) => scalar_equal(&left, &right),
        _ => false,
    }
}

/// Legacy fallback: a full label scan with per-candidate reconstruction. Only
/// reached when no merge key is equality-indexable (arrays/objects/system
/// fields alone), so plain scalar upserts never pay the O(label) cost.
fn scan_record_by_keys(
    snap: &impl TryRead,
    tenant: TenantId,
    label: &str,
    keys: &[String],
    props: &[(String, FieldChange)],
) -> Result<Option<RecordRef>, LmpgError> {
    let members = crate::reader::try_access::label_members(snap, tenant, label)
        .map_err(|error| LmpgError::Conflict(format!("merge label scan failed: {error}")))?;
    // Only the merge keys are decoded of each member.
    let selected = key_selection(keys);
    let mut session = crate::reconstruct::ReconstructSession::new(snap, tenant);
    for ord in members {
        let Some(hdr) = crate::reader::try_access::record_by_ord(snap, tenant, ord)
            .map_err(|error| LmpgError::Conflict(format!("merge scan record failed: {error}")))?
        else {
            continue;
        };
        let Some(rec) = session
            .reconstruct_record_selected(ord, &selected)
            .map_err(|error| {
                LmpgError::Conflict(format!("merge scan reconstruction failed: {error}"))
            })?
        else {
            continue;
        };
        if record_matches_keys(&rec, keys, props) {
            return Ok(Some(RecordRef {
                record_id: hdr.record_id,
                ordinal: ord,
            }));
        }
    }
    Ok(None)
}

/// Apply mergeBy upsert (or plain create) to a BFS record set and return the
/// draft->persisted id map so relations and inline vectors can be remapped
/// (reference importUpsertRecords / importRecords).
///
/// # Errors
/// Returns [`LmpgError`] if any record or relationship write fails.
pub fn import_bfs(
    lmpg: &Lmpg,
    plan: &BfsPlan,
    options: &ImportOptions,
) -> Result<Vec<UpsertIdMap>, LmpgError> {
    import_bfs_with_cancel(lmpg, plan.clone(), options, &|| false)
}

/// Cancellation-aware BFS import. The callback is polled before each
/// bounded commit phase so a cancelled request does not start another batch.
/// The plan is consumed: its records' fields move into the commit instead of
/// being copied. Its vector drafts are not read (the caller binds them).
///
/// # Errors
/// Returns [`LmpgError`] when validation, cancellation, planning, or a
/// durable record/relationship commit fails.
pub fn import_bfs_with_cancel(
    lmpg: &Lmpg,
    plan: BfsPlan,
    options: &ImportOptions,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Vec<UpsertIdMap>, LmpgError> {
    if let Some(error) = plan.validation_errors.first() {
        return Err(LmpgError::Conflict(error.clone()));
    }
    // Plain create (no mergeBy / mergeStrategy): commit every record and
    // relationship in a tiny number of batch commits instead of one commit per
    // record. Per-record commits each run a redb write transaction with fsync +
    // MVCC bookkeeping (~12ms each), which made a 800-row CSV take ~10s.
    if options.merge_by.is_none() && options.merge_strategy.is_none() {
        return import_bfs_batch_create(lmpg, plan, is_cancelled);
    }
    import_bfs_merge(lmpg, &plan, options, is_cancelled)
}

/// BFS import without merge semantics: all record creates are staged into one
/// atomic batch commit (durable once), and all relationships into a second.
/// The caller-provided draft ids map to persisted ids in plan order because
/// `run_batch` returns `created_records` in op order.
fn import_bfs_batch_create(
    lmpg: &Lmpg,
    plan: BfsPlan,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Vec<UpsertIdMap>, LmpgError> {
    if is_cancelled() {
        return Err(LmpgError::Conflict("import cancelled".into()));
    }
    let mut record_batch = lmpg.begin_batch();
    let mut draft_ids = Vec::with_capacity(plan.records.len());
    record_batch.ops.reserve(plan.records.len());
    for rec in plan.records {
        draft_ids.push(rec.draft_id);
        record_batch.ops.push(crate::BatchOp::CreateRecord {
            label: rec.label,
            explicit_id: rec.explicit_id,
            fields: rec.properties,
        });
    }
    let committed = lmpg.run_batch(record_batch)?;
    let idmap: Vec<UpsertIdMap> = draft_ids
        .into_iter()
        .zip(committed.created_records.iter())
        .map(|(draft_id, rr)| UpsertIdMap {
            draft_id,
            persisted_id: rr.record_id,
        })
        .collect();

    if !plan.relations.is_empty() {
        const PARTIAL: &str = "partial import progress: records committed, relationships not; retrying a plain-create import creates the records again";
        if is_cancelled() {
            return Err(LmpgError::Conflict(format!("{PARTIAL}: import cancelled")));
        }
        import_relations_batched(lmpg, &plan.relations, &idmap)
            .map_err(|error| LmpgError::Conflict(format!("{PARTIAL}: {error}")))?;
    }

    Ok(idmap)
}

/// Records whose merge lookups resolve against one view of the transaction.
/// Merge keys must be unique within a chunk so each record resolves against
/// the state before the chunk; a chunk containing duplicate keys resolves
/// one record at a time, so a later row upserts the row an earlier one
/// staged.
const MERGE_BATCH: usize = 1024;

/// Attempts of one merge call whose commit conflicts with a concurrent
/// writer before the conflict is returned (`write_conflict`, retryable).
const MERGE_ATTEMPTS: u32 = 6;

/// Upper bound of the first re-run's wait; it doubles per re-run up to
/// [`MERGE_BACKOFF_MAX`].
const MERGE_BACKOFF_BASE: std::time::Duration = std::time::Duration::from_millis(5);
const MERGE_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_millis(250);

/// A random wait before re-run `attempt` (2, 3, ...): full jitter over
/// `0..min(MAX, BASE * 2^(attempt - 2))`, so writers that lost to each other
/// spread out instead of colliding again.
fn merge_backoff(attempt: u32) -> std::time::Duration {
    use std::hash::BuildHasher;
    let cap = MERGE_BACKOFF_BASE
        .saturating_mul(1 << attempt.saturating_sub(2).min(16))
        .min(MERGE_BACKOFF_MAX);
    let cap_micros = u64::try_from(cap.as_micros()).unwrap_or(u64::MAX).max(1);
    // A freshly seeded hasher is a random source without another dependency.
    let random = std::collections::hash_map::RandomState::new().hash_one(attempt);
    std::time::Duration::from_micros(random % cap_micros)
}

/// Merge/upsert path (mergeBy / mergeStrategy). One call is one commit:
/// every record and relationship is staged into one transaction
/// ([`stage_bfs_merge`]) and committed atomically, so the call's writes are
/// all visible or none are. The lookups are tracked reads, so a concurrent
/// writer that changes what they saw (another merge creating the same key)
/// conflicts at commit; the call then restages on a fresh snapshot, where it
/// finds that writer's records and updates them instead of duplicating
/// them, after a short random wait ([`merge_backoff`]).
fn import_bfs_merge(
    lmpg: &Lmpg,
    plan: &BfsPlan,
    options: &ImportOptions,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Vec<UpsertIdMap>, LmpgError> {
    check_merge_keys(options)?;
    let mut attempt = 1;
    loop {
        let view = merge_snapshot(lmpg)?;
        let mut acc = rushdb_storage::TxAccumulator::new(lmpg.tenant, view.commit_index());
        acc.base_view = Some(std::sync::Arc::new(view));
        let idmap = stage_bfs_merge(
            lmpg,
            plan,
            options,
            is_cancelled,
            &mut acc,
            &mut |batch, acc| lmpg.stage_batch_tx(batch, acc),
        )?;
        if is_cancelled() {
            return Err(LmpgError::Conflict("import cancelled".into()));
        }
        if acc.mutations.is_empty() {
            return Ok(idmap);
        }
        match lmpg.store.tx_commit(uuid::Uuid::now_v7(), &acc) {
            Ok(_) => return Ok(idmap),
            Err(error) if is_commit_conflict(&error) => {
                if attempt == MERGE_ATTEMPTS {
                    return Err(LmpgError::WriteConflict(format!(
                        "transaction_conflict: the merge conflicted with concurrent writes {MERGE_ATTEMPTS} times ({error})"
                    )));
                }
                attempt += 1;
                std::thread::sleep(merge_backoff(attempt));
            }
            Err(error) => return Err(LmpgError::Conflict(error.to_string())),
        }
    }
}

/// A commit refused because a concurrent writer changed what it read.
fn is_commit_conflict(error: &rushdb_storage::StorageError) -> bool {
    match error {
        rushdb_storage::StorageError::Builder(reason) => reason.starts_with("transaction_conflict"),
        rushdb_storage::StorageError::ConflictHistoryUnavailable { .. } => true,
        _ => false,
    }
}

/// Stages one batch of a merge into a transaction and returns the records
/// and relationships it creates, in op order ([`Lmpg::stage_batch_tx`], or a
/// caller that charges each op to its own limits first).
pub type StageBatch<'a> = dyn FnMut(
        crate::BatchTx,
        &mut rushdb_storage::TxAccumulator,
    ) -> Result<(Vec<RecordRef>, Vec<crate::RelationshipRef>), LmpgError>
    + 'a;

/// Stage a merge plan into the transaction `acc` (read-your-writes: records
/// the transaction staged earlier are matched and linked like committed
/// ones), one batch at a time through `stage`. Nothing is committed. Returns
/// each draft's persisted id.
///
/// # Errors
/// Returns [`LmpgError`] when a merge key is invalid, a lookup cannot read
/// the store, a label is denied, planning fails, `stage` refuses a batch, or
/// `is_cancelled` turns true.
pub fn stage_bfs_merge(
    lmpg: &Lmpg,
    plan: &BfsPlan,
    options: &ImportOptions,
    is_cancelled: &dyn Fn() -> bool,
    acc: &mut rushdb_storage::TxAccumulator,
    stage: &mut StageBatch<'_>,
) -> Result<Vec<UpsertIdMap>, LmpgError> {
    check_merge_keys(options)?;
    let mut idmap: Vec<UpsertIdMap> = Vec::with_capacity(plan.records.len());
    let mut staged = read_in_merge(lmpg, acc, |txn| {
        StagedKeys::of_transaction(txn, lmpg.tenant)
    })?;
    for chunk in plan.records.chunks(MERGE_BATCH) {
        if is_cancelled() {
            return Err(LmpgError::Conflict("import cancelled".into()));
        }
        if chunk_has_duplicate_keys(chunk, options) {
            for record in chunk {
                stage_merge_chunk(
                    lmpg,
                    std::slice::from_ref(record),
                    options,
                    (acc, &mut *stage, &mut staged),
                    &mut idmap,
                )?;
            }
        } else {
            stage_merge_chunk(
                lmpg,
                chunk,
                options,
                (acc, &mut *stage, &mut staged),
                &mut idmap,
            )?;
        }
    }
    if is_cancelled() {
        return Err(LmpgError::Conflict("import cancelled".into()));
    }
    stage_merge_relations(lmpg, &plan.relations, &idmap, (acc, stage))?;
    Ok(idmap)
}

/// The merge keys for one draft: the configured `mergeBy` list, or every
/// incoming property when `mergeBy` is empty or only a strategy is set.
fn merge_keys(rec: &BfsRecord, options: &ImportOptions) -> Vec<String> {
    let every_key = || {
        rec.explicit_id
            .map(|_| ID_KEY.to_owned())
            .into_iter()
            .chain(rec.properties.iter().map(|(k, _)| k.clone()))
            .collect()
    };
    match &options.merge_by {
        Some(keys) if !keys.is_empty() => keys.clone(),
        Some(_) => every_key(),
        None if options.merge_strategy.is_some() => every_key(),
        None => Vec::new(),
    }
}

/// The merge key that names the record identity.
const ID_KEY: &str = rushdb_types::value::ID_FIELD;

/// Refuse a `mergeBy` key the engine reserves: no record stores a `__*`
/// property, so such a key could never match (`__id` is the identity and is
/// looked up by id).
fn check_merge_keys(options: &ImportOptions) -> Result<(), LmpgError> {
    for key in options.merge_by.iter().flatten() {
        let norm = normalize_name(key);
        if norm != ID_KEY && rushdb_types::value::is_refused_property_name(key) {
            return Err(LmpgError::Conflict(format!(
                "invalid merge key `{key}`: names starting with `__`, or normalizing to a system field other than `__id`, are reserved for the engine"
            )));
        }
    }
    Ok(())
}

/// `(label, [(normalized key, canonical value)])` used to detect rows that
/// share a merge key within one chunk.
type MergeSignature = (String, Vec<(String, Option<String>)>);

/// True when two drafts in `chunk` share a merge-key signature. Such rows
/// depend on each other's committed state, so the chunk must be written one
/// record at a time (the batched path resolves every row against committed
/// state only).
fn chunk_has_duplicate_keys(chunk: &[BfsRecord], options: &ImportOptions) -> bool {
    let mut seen: BTreeSet<MergeSignature> = BTreeSet::new();
    for rec in chunk {
        let keys = merge_keys(rec, options);
        if keys.is_empty() {
            continue;
        }
        let signature: MergeSignature = (
            rec.label.clone(),
            keys.iter()
                .map(|k| {
                    let norm = normalize_name(k);
                    if norm == ID_KEY {
                        let id = rec
                            .explicit_id
                            .map(|id| format!("id:{}", uuid::Uuid::from_bytes(id).simple()));
                        return (norm, id);
                    }
                    let value = rec
                        .properties
                        .iter()
                        .find(|(pk, _)| normalize_name(pk) == norm)
                        .map(|(_, c)| canonical_key_repr(&change_value(c)));
                    (norm, value)
                })
                .collect(),
        );
        // A row missing a key value can match nothing (lookups need every
        // key), so it never depends on another row of the chunk.
        if signature.1.iter().any(|(_, value)| value.is_none()) {
            continue;
        }
        if !seen.insert(signature) {
            return true;
        }
    }
    false
}

/// Canonical string form of a key value for duplicate detection. Numeric
/// values use the same exact integer/float round-trip rule as merge matching,
/// so large integers cannot collide after an imprecise `f64` widening.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    reason = "exact numeric canonicalization checks the integer round trip before using the integer form"
)]
fn canonical_key_repr(value: &Json) -> String {
    match value {
        Json::Number(_) => match infer_scalar(value) {
            Some((_, Scalar::Float64(_)))
                if value
                    .as_number()
                    .is_some_and(|number| number.is_u64() && number.as_i64().is_none()) =>
            {
                format!("u:{}", value.as_u64().unwrap_or_default())
            }
            Some((_, Scalar::Int64(i))) => format!("i:{i}"),
            Some((_, Scalar::Float64(f))) if f.is_finite() && f.fract() == 0.0 => {
                // Float-to-int casts saturate at the integer bounds. Check the
                // exclusive positive edge first so 2^63 cannot masquerade as
                // i64::MAX after a saturating cast and round-trip.
                let in_i64_domain = f >= i64::MIN as f64 && f < 2_f64.powi(63);
                if in_i64_domain {
                    let i = f as i64;
                    if (i as f64) == f {
                        return format!("i:{i}");
                    }
                }
                format!("f:{:016x}", f.to_bits())
            }
            Some((_, Scalar::Float64(f))) => format!("f:{:016x}", f.to_bits()),
            _ => value.to_string(),
        },
        other => other.to_string(),
    }
}

/// Records the transaction staged, by `(label, normalized property, value
/// fingerprint)`. Merge lookups find candidates through derived rows (value
/// dictionaries, index entries) that exist only once a commit publishes, so
/// a record staged earlier in the transaction is found here instead. Values
/// that can match share a fingerprint; every candidate is still checked
/// exactly against the incoming keys.
#[derive(Default)]
struct StagedKeys {
    owners: HashMap<(String, String, String), BTreeSet<u64>>,
}

impl StagedKeys {
    /// Every record the transaction wrote before this call, with all its
    /// scalar properties as they read now.
    fn of_transaction(txn: &rushdb_storage::Txn<'_>, tenant: TenantId) -> Result<Self, LmpgError> {
        let prefix = rushdb_types::keys::occ_kind_prefix(tenant, OwnerKind::Record);
        let ords: BTreeSet<u64> = txn
            .staged_keys_prefix(&prefix)
            .filter_map(|key| rushdb_types::keys::parse_occ_key(key).map(|(_, _, ord, _, _)| ord))
            .collect();
        let mut staged = Self::default();
        let failed = |error: &dyn std::fmt::Display| {
            LmpgError::Conflict(format!("merge lookup of staged records failed: {error}"))
        };
        for ord in ords {
            let Some(hdr) = crate::reader::try_access::record_by_ord(txn, tenant, ord)
                .map_err(|error| failed(&error))?
            else {
                continue;
            };
            let Some(Json::Object(record)) =
                crate::reconstruct::reconstruct_record(txn, tenant, ord)
                    .map_err(|error| failed(&error))?
            else {
                continue;
            };
            for (name, value) in &record {
                if !rushdb_types::value::is_reserved_name(name) {
                    staged.add(&hdr.label, &normalize_name(name), value, ord);
                }
            }
        }
        Ok(staged)
    }

    fn add(&mut self, label: &str, norm: &str, value: &Json, ord: u64) {
        if let Some(fingerprint) = staged_fingerprint(value) {
            self.owners
                .entry((label.to_owned(), norm.to_owned(), fingerprint))
                .or_default()
                .insert(ord);
        }
    }

    /// Note the merge keys of `rec`, staged as record `ord`.
    fn note(&mut self, rec: &BfsRecord, keys: &[String], ord: u64) {
        for key in keys {
            let norm = normalize_name(key);
            if let Some((_, change)) = rec
                .properties
                .iter()
                .find(|(pk, _)| normalize_name(pk) == norm)
            {
                self.add(&rec.label, &norm, &change_value(change), ord);
            }
        }
    }

    /// Staged records whose scalar keys could equal the incoming ones, like
    /// [`index_candidates`] over committed records.
    fn candidates(
        &self,
        label: &str,
        keys: &[String],
        props: &[(String, FieldChange)],
    ) -> BTreeSet<u64> {
        if self.owners.is_empty() {
            return BTreeSet::new();
        }
        let mut acc: Option<BTreeSet<u64>> = None;
        for key in keys {
            let norm = normalize_name(key);
            if norm.is_empty() || rushdb_types::value::is_reserved_name(key) {
                continue;
            }
            let Some((_, change)) = props.iter().find(|(pk, _)| normalize_name(pk) == norm) else {
                return BTreeSet::new();
            };
            let Some(fingerprint) = staged_fingerprint(&change_value(change)) else {
                continue;
            };
            let owners = self
                .owners
                .get(&(label.to_owned(), norm, fingerprint))
                .cloned()
                .unwrap_or_default();
            acc = Some(match acc {
                None => owners,
                Some(prev) => prev.intersection(&owners).copied().collect(),
            });
        }
        acc.unwrap_or_default()
    }
}

/// A key for values a merge key can match: numbers by their exact integer
/// or float form, date and datetime strings by their instant (a date probes
/// datetimes at midnight UTC; a whole millisecond keys as the integer that
/// probes it as epoch milliseconds), other strings and booleans as
/// themselves. Arrays, objects and null are not looked up by value (`None`).
fn staged_fingerprint(value: &Json) -> Option<String> {
    infer_scalar(value)?;
    Some(match value {
        Json::String(s) => {
            match rushdb_types::types::coerce_literal(LogicalType::DateTime, value) {
                Some(Scalar::DateTime(instant)) if instant.micros % 1_000 == 0 => {
                    format!("i:{}", instant.micros / 1_000)
                }
                Some(Scalar::DateTime(instant)) => format!("t:{}", instant.micros),
                _ => format!("s:{s}"),
            }
        }
        Json::Number(_) => canonical_key_repr(value),
        other => other.to_string(),
    })
}

/// Run `read` as a tracked read of the transaction `acc`, keeping its error.
fn read_in_merge<P>(
    lmpg: &Lmpg,
    acc: &mut rushdb_storage::TxAccumulator,
    read: impl FnOnce(&rushdb_storage::Txn<'_>) -> Result<P, LmpgError>,
) -> Result<P, LmpgError> {
    let mut failure = None;
    let result = lmpg.store.tx_read(acc, |txn| {
        read(txn).map_err(|error| {
            let reason = error.to_reason();
            failure = Some(error);
            reason
        })
    });
    match (result, failure) {
        (Ok(value), _) => Ok(value),
        (Err(_), Some(error)) => Err(error),
        (Err(error), None) => Err(LmpgError::Conflict(error.to_string())),
    }
}

/// Stage one chunk with pairwise-unique merge keys: every record resolves
/// against the transaction as it was before the chunk (one merge index
/// serves it); matched records become `UpdateFields`, the rest
/// `CreateRecord`.
fn stage_merge_chunk(
    lmpg: &Lmpg,
    chunk: &[BfsRecord],
    options: &ImportOptions,
    (acc, stage, staged): (
        &mut rushdb_storage::TxAccumulator,
        &mut StageBatch<'_>,
        &mut StagedKeys,
    ),
    idmap: &mut Vec<UpsertIdMap>,
) -> Result<(), LmpgError> {
    let rewrite = options.merge_strategy.as_deref() == Some("rewrite");
    // Per draft: the matched record, its fields to delete (`rewrite`: every
    // current property) and its merge keys that already hold the incoming
    // value.
    let matched = read_in_merge(lmpg, acc, |txn| {
        let mut index = MergeIndex::new(lmpg);
        let mut matched = Vec::with_capacity(chunk.len());
        for rec in chunk {
            let keys = merge_keys(rec, options);
            let existing = if keys.is_empty() {
                None
            } else {
                find_record_by_keys(
                    lmpg,
                    txn,
                    &mut index,
                    &rec.label,
                    (&keys, rec.explicit_id),
                    &rec.properties,
                    &staged.candidates(&rec.label, &keys, &rec.properties),
                )?
            };
            let matched_record = match existing {
                Some(rr) => {
                    let deletes = if rewrite {
                        existing_field_deletes(txn, lmpg.tenant, rr)?
                    } else {
                        Vec::new()
                    };
                    let unchanged =
                        unchanged_keys(txn, &mut index, lmpg.tenant, rr, &keys, &rec.properties)?;
                    Some((rr, deletes, unchanged))
                }
                None => None,
            };
            matched.push(matched_record);
        }
        Ok(matched)
    })?;
    let mut batch = lmpg.begin_batch();
    // Per draft: the matched id, or `None` when the batch creates it (created
    // ids come back in op order).
    let mut resolved: Vec<([u8; 16], Option<RecordRef>)> = Vec::with_capacity(chunk.len());
    for (rec, existing) in chunk.iter().zip(matched) {
        if let Some((rr, deletes, unchanged)) = existing {
            // The batch `UpdateFields` arm does not gate on label policy, so
            // mirror the per-record path's default-deny check here.
            lmpg.authorize_label(&rec.label)
                .map_err(LmpgError::Conflict)?;
            // A merge key that already holds the incoming value is not
            // written again: the record ends the same, and a concurrent merge
            // that only matched on it does not conflict with this one.
            let fields: Vec<(String, FieldChange)> = deletes
                .into_iter()
                .chain(rec.properties.iter().cloned())
                .filter(|(name, _)| !unchanged.contains(&normalize_name(name)))
                .collect();
            if !fields.is_empty() {
                batch.ops.push(crate::BatchOp::UpdateFields {
                    owner: OwnerKind::Record,
                    owner_ord: rr.ordinal,
                    owner_public_id: rr.record_id,
                    fields,
                });
            }
            resolved.push((rec.draft_id, Some(rr)));
        } else {
            batch.ops.push(crate::BatchOp::CreateRecord {
                label: rec.label.clone(),
                explicit_id: rec.explicit_id,
                fields: rec.properties.clone(),
            });
            resolved.push((rec.draft_id, None));
        }
    }
    let (created, _) = stage(batch, acc)?;
    let mut created = created.into_iter();
    for (rec, (draft_id, slot)) in chunk.iter().zip(resolved) {
        let rr = match slot {
            Some(rr) => rr,
            None => created.next().ok_or_else(|| {
                LmpgError::Conflict("merge batch created fewer records than staged".into())
            })?,
        };
        staged.note(rec, &merge_keys(rec, options), rr.ordinal);
        idmap.push(UpsertIdMap {
            draft_id,
            persisted_id: rr.record_id,
        });
    }
    Ok(())
}

/// The merge keys of `rr` (normalized) whose stored value is exactly the
/// incoming one, so writing them again would change nothing. Exact JSON
/// equality, not merge matching: a key matched across representations
/// (`43` against a stored `43.0`) is still written, as before.
fn unchanged_keys(
    snap: &impl TryRead,
    index: &mut MergeIndex,
    tenant: TenantId,
    rr: RecordRef,
    keys: &[String],
    props: &[(String, FieldChange)],
) -> Result<BTreeSet<String>, LmpgError> {
    let wanted: Vec<String> = keys
        .iter()
        .filter(|key| !rushdb_types::value::is_reserved_name(key))
        .map(|key| normalize_name(key))
        .filter(|norm| !norm.is_empty())
        .collect();
    if wanted.is_empty() {
        return Ok(BTreeSet::new());
    }
    let pids = index.key_pids(snap, tenant, &wanted)?;
    let rec = crate::reconstruct::ReconstructSession::new(snap, tenant)
        .reconstruct_record_pids(rr.ordinal, &pids, &key_selection(&wanted))
        .map_err(|error| {
            LmpgError::Conflict(format!("merge lookup reconstruction failed: {error}"))
        })?;
    let Some(Json::Object(stored)) = rec else {
        return Ok(BTreeSet::new());
    };
    Ok(wanted
        .into_iter()
        .filter(|norm| {
            let incoming = props.iter().find_map(|(name, change)| match change {
                FieldChange::Set(value) if normalize_name(name) == *norm => Some(value),
                _ => None,
            });
            let held = stored.get(norm).or_else(|| {
                stored
                    .iter()
                    .find(|(name, _)| normalize_name(name) == *norm)
                    .map(|(_, value)| value)
            });
            incoming.is_some() && incoming == held
        })
        .collect())
}

/// Deletions for every live property of an existing record (`rewrite` merge).
fn existing_field_deletes(
    snap: &impl TryRead,
    tenant: TenantId,
    rr: RecordRef,
) -> Result<Vec<(String, FieldChange)>, LmpgError> {
    let fields: Vec<String> = crate::reconstruct::reconstruct_record(snap, tenant, rr.ordinal)
        .map_err(|e| LmpgError::Conflict(e.to_string()))?
        .and_then(|r| r.as_object().cloned())
        .map_or_default(|o| {
            o.keys()
                .filter(|k| !rushdb_types::value::is_reserved_name(k))
                .cloned()
                .collect()
        });
    Ok(fields
        .into_iter()
        .map(|k| (k, FieldChange::Delete))
        .collect())
}

/// All relationship creates of a plain-create import in one atomic commit.
/// Runs after the records are committed, so endpoints resolve from persisted
/// state.
fn import_relations_batched(
    lmpg: &Lmpg,
    relations: &[BfsRelation],
    idmap: &[UpsertIdMap],
) -> Result<(), LmpgError> {
    if relations.is_empty() {
        return Ok(());
    }
    let by_draft: std::collections::HashMap<[u8; 16], [u8; 16]> =
        idmap.iter().map(|m| (m.draft_id, m.persisted_id)).collect();
    let snap = lmpg
        .store
        .read_view()
        .map_err(|e| LmpgError::Conflict(e.to_string()))?;
    let mut batch = lmpg.begin_batch();
    // A single commit cannot see edges it stages earlier in the same batch, so
    // dedupe pairs here (the per-record path relied on each commit being
    // visible to the next `edge_exists` probe).
    let mut seen: BTreeSet<(u64, String, u64)> = BTreeSet::new();
    for rel in relations {
        let source = by_draft.get(&rel.source).copied().unwrap_or(rel.source);
        let target = by_draft.get(&rel.target).copied().unwrap_or(rel.target);
        let Some(src) = crate::reader::try_access::record_by_id(
            &snap,
            lmpg.tenant,
            &rushdb_types::ids::RecordId(source),
        )
        .map_err(|e| LmpgError::Conflict(e.to_string()))?
        else {
            continue;
        };
        let Some(tgt) = crate::reader::try_access::record_by_id(
            &snap,
            lmpg.tenant,
            &rushdb_types::ids::RecordId(target),
        )
        .map_err(|e| LmpgError::Conflict(e.to_string()))?
        else {
            continue;
        };
        if !seen.insert((src.ordinal, rel.rel_type.clone(), tgt.ordinal)) {
            continue;
        }
        let already_linked = crate::reader::try_access::edge_exists(
            &snap,
            lmpg.tenant,
            src.ordinal,
            &rel.rel_type,
            tgt.ordinal,
        )
        .map_err(|e| LmpgError::Conflict(e.to_string()))?;
        if already_linked {
            continue;
        }
        batch.ops.push(crate::BatchOp::CreateRelationship {
            rel_type: rel.rel_type.clone(),
            source: RecordRef {
                record_id: source,
                ordinal: src.ordinal,
            },
            target: RecordRef {
                record_id: target,
                ordinal: tgt.ordinal,
            },
            fields: vec![],
        });
    }
    if !batch.ops.is_empty() {
        lmpg.run_batch(batch)?;
    }
    Ok(())
}

/// Stage every relationship create of a merge plan. Runs after every record
/// is staged, so endpoints resolve from the transaction's state; pairs
/// already linked (committed or staged) are skipped.
fn stage_merge_relations(
    lmpg: &Lmpg,
    relations: &[BfsRelation],
    idmap: &[UpsertIdMap],
    (acc, stage): (&mut rushdb_storage::TxAccumulator, &mut StageBatch<'_>),
) -> Result<(), LmpgError> {
    if relations.is_empty() {
        return Ok(());
    }
    let by_draft: std::collections::HashMap<[u8; 16], [u8; 16]> =
        idmap.iter().map(|m| (m.draft_id, m.persisted_id)).collect();
    let ops = read_in_merge(lmpg, acc, |txn| {
        let mut ops = Vec::new();
        // One stage cannot see edges it stages earlier in the same batch, so
        // dedupe pairs here.
        let mut seen: BTreeSet<(u64, String, u64)> = BTreeSet::new();
        for rel in relations {
            let source = by_draft.get(&rel.source).copied().unwrap_or(rel.source);
            let target = by_draft.get(&rel.target).copied().unwrap_or(rel.target);
            let Some(src) = crate::reader::try_access::record_by_id(
                txn,
                lmpg.tenant,
                &rushdb_types::ids::RecordId(source),
            )
            .map_err(|e| LmpgError::Conflict(e.to_string()))?
            else {
                continue;
            };
            let Some(tgt) = crate::reader::try_access::record_by_id(
                txn,
                lmpg.tenant,
                &rushdb_types::ids::RecordId(target),
            )
            .map_err(|e| LmpgError::Conflict(e.to_string()))?
            else {
                continue;
            };
            if !seen.insert((src.ordinal, rel.rel_type.clone(), tgt.ordinal)) {
                continue;
            }
            let already_linked = crate::reader::try_access::edge_exists(
                txn,
                lmpg.tenant,
                src.ordinal,
                &rel.rel_type,
                tgt.ordinal,
            )
            .map_err(|e| LmpgError::Conflict(e.to_string()))?;
            if already_linked {
                continue;
            }
            ops.push(crate::BatchOp::CreateRelationship {
                rel_type: rel.rel_type.clone(),
                source: RecordRef {
                    record_id: source,
                    ordinal: src.ordinal,
                },
                target: RecordRef {
                    record_id: target,
                    ordinal: tgt.ordinal,
                },
                fields: vec![],
            });
        }
        Ok(ops)
    })?;
    if !ops.is_empty() {
        stage(crate::BatchTx { ops }, acc)?;
    }
    Ok(())
}

/// Canonical space alias for an inline external-vector entry (DB contract:
/// `NestJS` resolves its external index to this alias before binding). Vectors
/// are data; embedding generation stays in the control plane.
#[must_use]
pub fn external_space_alias(label: &str, property: &str, sim: &str, dims: usize) -> String {
    format!("emb__{label}__{property}__{sim}__{dims}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coerced(name: &str, value: Json, options: &Json) -> Json {
        let options = ImportOptions::from_json(options);
        change_value(&coerce_value(name, value, &options).unwrap().unwrap())
    }

    #[test]
    fn merge_keys_and_string_typed_properties_are_never_type_suggested() {
        let keyed = json!({"mergeBy": ["external_id"], "convertNumericValuesToNumbers": true});
        for text in [
            "2024-05-01T00:00:00Z",
            "10:30",
            "2024-05-01",
            "00123",
            "P1D",
        ] {
            assert_eq!(coerced("external_id", json!(text), &keyed), json!(text));
            // The name is matched as names are (`External-ID`).
            assert_eq!(coerced("External-ID", json!(text), &keyed), json!(text));
            let named = json!({"propertyTypes": {"ref": "string"}});
            assert_eq!(coerced("ref", json!(text), &named), json!(text));
        }
        // Other properties of the same write are typed.
        assert_eq!(
            coerced("created", json!("10:30"), &keyed),
            json!({"__localtime": "10:30:00"})
        );
        assert_eq!(coerced("code", json!("00123"), &keyed), json!(123));
        // The all-keys mode types every property.
        for all_keys in [json!({"mergeBy": []}), json!({"mergeStrategy": "append"})] {
            assert_eq!(
                coerced("external_id", json!("10:30"), &all_keys),
                json!({"__localtime": "10:30:00"})
            );
        }
        // A GeoJSON point under a merge key is still a point.
        let point = json!({"type": "Point", "coordinates": [1.0, 2.0]});
        assert!(
            rushdb_types::types::tagged_scalar(&coerced("external_id", point, &keyed)).is_some()
        );
    }

    #[test]
    fn named_types_are_applied_and_values_of_another_type_refused() {
        let options = ImportOptions::from_json(&json!({"propertyTypes": {
            "d": "date", "n": "number", "b": "boolean", "s": "string", "p": "point",
        }}));
        let ok = |name: &str, value: Json| {
            change_value(&coerce_value(name, value, &options).unwrap().unwrap())
        };
        assert_eq!(
            ok("d", json!("2024-05-01")),
            json!({"__date": "2024-05-01"})
        );
        assert_eq!(
            ok("d", json!(["2024-05-01", "2024-05-02"])),
            json!([{"__date": "2024-05-01"}, {"__date": "2024-05-02"}])
        );
        assert_eq!(ok("n", json!(2.5)), json!(2.5));
        assert_eq!(ok("b", json!(true)), json!(true));
        assert_eq!(ok("s", json!("2024-05-01")), json!("2024-05-01"));
        assert_eq!(ok("d", Json::Null), Json::Null);
        for (name, value) in [
            ("d", json!("May 1st")),
            ("d", json!(5)),
            ("n", json!("5")),
            ("b", json!("true")),
            ("s", json!(5)),
            ("p", json!("13.4,52.5")),
            ("d", json!(["2024-05-01", 5])),
        ] {
            let error = coerce_value(name, value.clone(), &options).unwrap_err();
            assert!(
                error.starts_with(&format!("invalid value for property `{name}`")),
                "{name} {value}: {error}"
            );
        }
        for bad in [
            json!({"propertyTypes": "d"}),
            json!({"propertyTypes": {"d": "float"}}),
            json!({"propertyTypes": {"d": 1}}),
            json!({"propertyTypes": {"d": "int64"}}),
        ] {
            assert!(ImportOptions::validate_json(&bad).is_err(), "{bad}");
        }
        assert!(ImportOptions::validate_json(&json!({"propertyTypes": {"d": "date"}})).is_ok());
    }

    #[test]
    fn text_keys_match_text_exactly_and_old_typed_keys_by_canonical_text() {
        let time = json!({"__localtime": "10:30:00"});
        let instant = json!({"__datetime": "2024-05-01T00:00:00Z"});
        assert!(key_values_equal(&json!("a"), &json!("a")));
        assert!(!key_values_equal(&json!("10:30"), &json!("10:30:00")));
        assert!(!key_values_equal(&json!("10:30"), &time));
        assert!(key_values_equal(&json!("10:30:00"), &time));
        assert!(key_values_equal(&json!("2024-05-01T00:00:00Z"), &instant));
        assert!(!key_values_equal(
            &json!("2024-05-01T00:00:00.000Z"),
            &instant
        ));
    }

    #[test]
    fn malformed_option_shapes_are_rejected_before_defaults() {
        assert!(ImportOptions::validate_json(&serde_json::json!({
            "mergeBy": "id"
        }))
        .is_err());
        assert!(ImportOptions::validate_json(&serde_json::json!({
            "relationshipTypes": {"children": 1}
        }))
        .is_err());
        assert!(ImportOptions::validate_json(&serde_json::json!({
            "mergeBy": ["id"],
            "returnResult": true
        }))
        .is_ok());
    }

    #[test]
    fn large_unsigned_merge_keys_do_not_round_into_float_keys() {
        let large = serde_json::json!(18_014_398_509_481_985u64);
        let rounded = serde_json::json!(18_014_398_509_481_984.0f64);
        assert!(!key_values_equal(&large, &rounded));
        assert_ne!(canonical_key_repr(&large), canonical_key_repr(&rounded));
    }

    #[test]
    fn float_power_of_two_does_not_alias_i64_max_merge_key() {
        let max = serde_json::json!(i64::MAX);
        let power = serde_json::json!(9_223_372_036_854_776_000.0f64);
        assert_ne!(canonical_key_repr(&max), canonical_key_repr(&power));
    }

    #[test]
    fn malformed_inline_vectors_are_recorded_as_plan_errors() {
        let plan = serialize_bfs(
            &serde_json::json!({"name": "Ada", "$vectors": {"broken": true}}),
            "Person",
            &ImportOptions::default(),
        );
        assert_eq!(plan.vector_drafts.len(), 0);
        assert_eq!(plan.validation_errors.len(), 1);
        assert!(plan.validation_errors[0].contains("invalid $vectors"));
    }

    #[test]
    fn cancelled_transactional_import_discards_staged_graph() {
        let store = std::sync::Arc::new(rushdb_storage::Store::new_in_memory());
        let tenant = rushdb_types::ids::TenantId::from_ordinal(95);
        let lmpg = Lmpg::new(std::sync::Arc::clone(&store), tenant);
        let mut tx = rushdb_storage::TxAccumulator::new(tenant, store.committed_version());
        let checks = std::cell::Cell::new(0usize);
        let error = import_document_tx_with_cancel(
            &lmpg,
            "Parent",
            &serde_json::json!({"name": "root", "child": {"name": "nested"}}),
            &mut tx,
            &|| {
                let current = checks.get();
                checks.set(current + 1);
                current >= 2
            },
        )
        .expect_err("cancellation should abort the staged import");
        assert!(error.to_string().contains("cancelled"));
        assert!(
            !tx.mutations.is_empty(),
            "root should have been staged before cancellation"
        );
        assert_eq!(store.committed_version(), 0);
        assert!(store
            .read_view()
            .unwrap()
            .range_prefix(&rushdb_types::keys::record_hdr_prefix(tenant))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn cancelled_bfs_import_does_not_start_a_commit() {
        let store = std::sync::Arc::new(rushdb_storage::Store::new_in_memory());
        let lmpg = Lmpg::new(
            std::sync::Arc::clone(&store),
            rushdb_types::ids::TenantId::from_ordinal(94),
        );
        let plan = serialize_bfs(
            &serde_json::json!({"name": "cancelled"}),
            "Doc",
            &ImportOptions::default(),
        );
        let error = import_bfs_with_cancel(&lmpg, plan, &ImportOptions::default(), &|| true)
            .err()
            .expect("cancelled import");
        assert!(error.to_string().contains("cancelled"));
        assert_eq!(store.committed_version(), 0);
    }

    #[test]
    fn nested_import_links_every_child_to_its_parent() {
        // The relationship commit resolves both endpoints of each draft
        // relationship through one map lookup; with thousands of children
        // every edge still joins the right persisted records, exactly once.
        let store = std::sync::Arc::new(rushdb_storage::Store::new_in_memory());
        let tenant = rushdb_types::ids::TenantId::from_ordinal(92);
        let lmpg = Lmpg::new(std::sync::Arc::clone(&store), tenant);
        let children: Vec<Json> = (0..3000)
            .map(|i| serde_json::json!({"n": i, "leaf": {"m": i}}))
            .collect();
        let plan = serialize_bfs(
            &serde_json::json!({"name": "root", "items": children}),
            "Root",
            &ImportOptions::default(),
        );
        assert_eq!(plan.records.len(), 6001);
        assert_eq!(plan.relations.len(), 6000);
        let relations = plan.relations.clone();
        let idmap = import_bfs_with_cancel(&lmpg, plan, &ImportOptions::default(), &|| false)
            .expect("import");
        let persisted: std::collections::HashMap<[u8; 16], [u8; 16]> =
            idmap.iter().map(|m| (m.draft_id, m.persisted_id)).collect();
        assert_eq!(persisted.len(), 6001, "one persisted id per draft");
        let snap = store.read_view().unwrap();
        let ordinal = |draft: &[u8; 16]| {
            crate::reader::try_access::record_by_id(
                &snap,
                tenant,
                &rushdb_types::ids::RecordId(persisted[draft]),
            )
            .unwrap()
            .expect("persisted record")
            .ordinal
        };
        for rel in &relations {
            assert!(crate::reader::try_access::edge_exists(
                &snap,
                tenant,
                ordinal(&rel.source),
                &rel.rel_type,
                ordinal(&rel.target),
            )
            .unwrap());
        }
        assert_eq!(
            crate::reader::try_access::label_members(&snap, tenant, "items")
                .unwrap()
                .len(),
            3000
        );
    }

    #[test]
    fn cancelled_relationship_phase_reports_resumable_partial_progress() {
        let store = std::sync::Arc::new(rushdb_storage::Store::new_in_memory());
        let tenant = rushdb_types::ids::TenantId::from_ordinal(93);
        let lmpg = Lmpg::new(std::sync::Arc::clone(&store), tenant);
        let plan = serialize_bfs(
            &serde_json::json!({"name": "root", "department": [{"name": "nested"}]}),
            "Parent",
            &ImportOptions::default(),
        );
        assert_eq!(plan.records.len(), 2);
        assert_eq!(plan.relations.len(), 1);

        let checks = std::cell::Cell::new(0usize);
        let Err(error) = import_bfs_with_cancel(&lmpg, plan, &ImportOptions::default(), &|| {
            let current = checks.get();
            checks.set(current + 1);
            current >= 1
        }) else {
            panic!("cancellation between record and relationship batches")
        };

        assert!(error.to_string().contains("partial import progress"));
        // Plain create has no merge key, so a blind retry would duplicate
        // the committed records; the message must not promise otherwise.
        assert!(!error.to_string().contains("idempotent"));
        assert!(error.to_string().contains("creates the records again"));
        assert_eq!(store.committed_version(), 1);
        let snapshot = store.read_view().unwrap();
        assert_eq!(
            crate::reader::try_access::label_members(&snapshot, tenant, "Parent")
                .unwrap()
                .len(),
            1
        );
    }
}
