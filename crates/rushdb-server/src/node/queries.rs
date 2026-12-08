//! Node queries operations. Context entry points retain caller-owned
//! snapshot, tenant, cancellation, and budget semantics.

use super::{
    cursor_resident_bytes, dashed_from_hex, Arc, Duration, Instant, PropertyTypeMap, RequestScope,
    ResultCursor, SearchRequest, MAX_CURSOR_PAGE_SIZE, MAX_RESIDENT_CURSOR_BYTES,
};

impl RequestScope<'_> {
    /// Execute a search request, returning the total match count and canonical records.
    ///
    /// # Errors
    ///
    /// Returns an error message when the operation fails.
    pub fn search(&self, req: &SearchRequest) -> Result<(u64, Vec<serde_json::Value>), String> {
        self.search_with_cancel(req, &|| false)
    }

    /// Execute a search request, polling `is_cancelled` for cancellation.
    ///
    /// # Errors
    ///
    /// Returns an error message when the operation fails.
    pub fn search_with_cancel(
        &self,
        req: &SearchRequest,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(u64, Vec<serde_json::Value>), String> {
        let view = Arc::new(self.store.read_view().map_err(|e| e.to_string())?);
        self.search_in_view_with_cancel(req, &view, is_cancelled)
    }

    /// Execute a native search against a caller-owned execution context.
    ///
    /// The query uses the context's pinned view and remaining working byte
    /// budget; transport schedulers own admission around this synchronous
    /// execution, and response encoding remains the transport's responsibility.
    pub(crate) fn search_with_execution_context(
        &self,
        context: &mut rushdb_engine::ExecutionContext,
        req: &SearchRequest,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(u64, Vec<serde_json::Value>), String> {
        context
            .check_deadline()
            .map_err(|error| error.to_string())?;
        let request = req.clone();
        let snapshot = Arc::clone(context.read_view());
        let work_budget = context.remaining_budget();
        let page = rushdb_query::find_records_in_view_with_budget(
            &self.lmpg(),
            &request,
            is_cancelled,
            snapshot,
            work_budget,
        )
        .map_err(|error| error.to_string())?;
        if is_cancelled() {
            return Err("operation cancelled".into());
        }
        let proptypes = self.proptypes_cached(context.read_view())?;
        context
            .check_deadline()
            .map_err(|error| error.to_string())?;
        let active = rushdb_authz::load_active_policy_in_view(context.read_view(), self.tenant())
            .map_err(|error| error.to_string())?;
        let authz = rushdb_lmpg::AuthorizedView::new(
            context.read_view().as_ref(),
            self.tenant(),
            active.as_ref(),
        );
        let records = page
            .records
            .into_iter()
            .filter_map(|record| authz.mask_record(record))
            .map(|record| Self::canonical_record(record, &proptypes))
            .collect();
        Ok((page.total_matched, records))
    }

    /// Execute a projected listing (a `select` of plain fields and
    /// `$collect`s) against a caller-owned execution context: the records
    /// path's matching and early stop, with rows of the projected fields
    /// charged by their real bytes against the response budget. Rows are
    /// returned as built, not masked: the policy gate refused any projected
    /// property the policy hides before planning.
    pub(crate) fn project_with_execution_context(
        &self,
        context: &mut rushdb_engine::ExecutionContext,
        req: &SearchRequest,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<rushdb_query::Page, rushdb_query::QueryError> {
        use rushdb_query::QueryError;
        context
            .check_deadline()
            .map_err(|_| QueryError::Cancelled)?;
        let page = rushdb_query::find_records_in_view_with_budget(
            &self.lmpg(),
            req,
            is_cancelled,
            Arc::clone(context.read_view()),
            context.remaining_budget(),
        )?;
        if is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        context
            .check_deadline()
            .map_err(|_| QueryError::Cancelled)?;
        Ok(page)
    }

    /// Execute an aggregate against a caller-owned pinned read view.
    pub(crate) fn aggregate_with_execution_context(
        &self,
        context: &mut rushdb_engine::ExecutionContext,
        req: &rushdb_query::AggregateRequest,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(Vec<rushdb_query::GroupBucket>, u64), rushdb_query::QueryError> {
        use rushdb_query::QueryError;
        context
            .check_deadline()
            .map_err(|_| QueryError::Cancelled)?;
        let request = req.clone();
        let snapshot = Arc::clone(context.read_view());
        let result = rushdb_query::aggregate_with_cancel_in_view(
            &self.lmpg(),
            &request,
            is_cancelled,
            snapshot,
        )?;
        if is_cancelled() {
            return Err(QueryError::Cancelled);
        }
        context
            .check_deadline()
            .map_err(|_| QueryError::Cancelled)?;
        Ok(result)
    }

    pub(super) fn search_in_view_with_cancel(
        &self,
        req: &SearchRequest,
        view: &Arc<rushdb_storage::ReadView>,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(u64, Vec<serde_json::Value>), String> {
        self.search_in_view_with_known_total(req, view, is_cancelled, None)
    }

    pub(super) fn search_in_view_with_budget(
        &self,
        req: &SearchRequest,
        view: &Arc<rushdb_storage::ReadView>,
        is_cancelled: &dyn Fn() -> bool,
        work_budget: Option<usize>,
    ) -> Result<(u64, Vec<serde_json::Value>), String> {
        let page = rushdb_query::find_records_in_view_with_budget(
            &self.lmpg(),
            req,
            is_cancelled,
            Arc::clone(view),
            work_budget,
        )
        .map_err(|error| error.to_string())?;
        let proptypes = self.proptypes_cached(view)?;
        let active = rushdb_authz::load_active_policy_in_view(view, self.tenant())
            .map_err(|error| error.to_string())?;
        let authz = rushdb_lmpg::AuthorizedView::new(view.as_ref(), self.tenant(), active.as_ref());
        let records = page
            .records
            .into_iter()
            .filter_map(|record| authz.mask_record(record))
            .map(|record| Self::canonical_record(record, &proptypes))
            .collect();
        Ok((page.total_matched, records))
    }

    /// Page search with a caller-supplied total for this exact view and match
    /// set (E6 cursor continuation on a pinned view skips the exact-count
    /// rescan). `None` recomputes (ordinary search path).
    pub(super) fn search_in_view_with_known_total(
        &self,
        req: &SearchRequest,
        view: &Arc<rushdb_storage::ReadView>,
        is_cancelled: &dyn Fn() -> bool,
        known_total: Option<u64>,
    ) -> Result<(u64, Vec<serde_json::Value>), String> {
        let scoped = req.clone();
        // A finite native page uses the bounded execution path. Ordered pages
        // retain only their best `offset + limit` candidates; explicitly
        // unbounded requests retain the legacy complete-result contract.
        let page = if scoped.pagination.limit.is_some() {
            rushdb_query::find_records_streaming_with_total(
                &self.lmpg(),
                &scoped,
                is_cancelled,
                Arc::clone(view),
                known_total,
            )
        } else {
            if known_total.is_some() {
                return Err("known-total paging requires a finite limit".to_string());
            }
            rushdb_query::find_records_in_view(
                &self.lmpg(),
                &scoped,
                is_cancelled,
                Arc::clone(view),
            )
        }
        .map_err(|e| e.to_string())?;
        let proptypes = self.proptypes_cached(view)?;
        let active = rushdb_authz::load_active_policy_in_view(view, self.tenant())
            .map_err(|error| error.to_string())?;
        let authz = rushdb_lmpg::AuthorizedView::new(view.as_ref(), self.tenant(), active.as_ref());
        let records = page
            .records
            .into_iter()
            .filter_map(|record| authz.mask_record(record))
            .map(|r| Self::canonical_record(r, &proptypes))
            .collect();
        Ok((page.total_matched, records))
    }

    /// Start a native Protocol v1 result cursor from a finite first page.
    /// The stored read view makes every subsequent page observe the same
    /// snapshot, and the cursor is bound to the current tenant keyspace.
    /// # Errors
    ///
    /// Returns an error message when the operation fails.
    ///
    /// # Panics
    ///
    /// Panics if an internal invariant is violated.
    pub fn start_cursor(
        &self,
        search: &SearchRequest,
        requested_ttl_ms: u64,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(u64, Vec<serde_json::Value>, Option<String>), String> {
        self.reap_expired_cursors();
        let limit = search
            .pagination
            .limit
            .ok_or_else(|| "cursor pagination requires a finite limit".to_string())?;
        if limit == 0 || limit > MAX_CURSOR_PAGE_SIZE {
            return Err(format!(
                "cursor page limit must be between 1 and {MAX_CURSOR_PAGE_SIZE}"
            ));
        }
        if requested_ttl_ms == 0 {
            return Err("cursor TTL must be greater than zero".to_string());
        }
        let ttl = Duration::from_millis(requested_ttl_ms).min(self.transactions.max_ttl());
        let view = Arc::new(self.store.read_view().map_err(|e| e.to_string())?);
        self.start_cursor_on_view(search, ttl, is_cancelled, view, None, 0)
    }

    /// Start a cursor using a caller-owned execution context and pinned view.
    pub(crate) fn start_cursor_with_execution_context(
        &self,
        context: &mut rushdb_engine::ExecutionContext,
        search: &SearchRequest,
        requested_ttl_ms: u64,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(u64, Vec<serde_json::Value>, Option<String>), String> {
        context
            .check_deadline()
            .map_err(|error| error.to_string())?;
        let limit = search
            .pagination
            .limit
            .ok_or_else(|| "cursor pagination requires a finite limit".to_string())?;
        if limit == 0 || limit > MAX_CURSOR_PAGE_SIZE {
            return Err(format!(
                "cursor page limit must be between 1 and {MAX_CURSOR_PAGE_SIZE}"
            ));
        }
        if requested_ttl_ms == 0 {
            return Err("cursor TTL must be greater than zero".to_string());
        }
        let ttl = Duration::from_millis(requested_ttl_ms).min(self.transactions.max_ttl());
        let result = self.start_cursor_on_view(
            search,
            ttl,
            is_cancelled,
            Arc::clone(context.read_view()),
            context.remaining_budget(),
            context.policy_generation(),
        );
        context
            .check_deadline()
            .map_err(|error| error.to_string())?;
        result
    }

    pub(super) fn start_cursor_on_view(
        &self,
        search: &SearchRequest,
        ttl: Duration,
        is_cancelled: &dyn Fn() -> bool,
        view: Arc<rushdb_storage::ReadView>,
        work_budget: Option<usize>,
        policy_generation: u64,
    ) -> Result<(u64, Vec<serde_json::Value>, Option<String>), String> {
        self.reap_expired_cursors();
        let (total, records) = match work_budget {
            Some(budget) => {
                self.search_in_view_with_budget(search, &view, is_cancelled, Some(budget))?
            }
            None => self.search_in_view_with_cancel(search, &view, is_cancelled)?,
        };
        // Advance by the raw page size, not the post-policy record count. The
        // query consumes `min(limit, total - skip)` raw matches, but a
        // data-access policy can drop records from that page afterwards.
        // Advancing by the filtered count would re-serve or skip raw rows and
        // never reach `total`.
        let next_offset = match search.pagination.limit {
            Some(limit) => search.pagination.skip.saturating_add(limit).min(total),
            None => search.pagination.skip.saturating_add(records.len() as u64),
        };
        if next_offset >= total {
            return Ok((total, records, None));
        }
        let cursor_id = uuid::Uuid::now_v7().to_string();
        let retention_consumer = format!("cursor:{cursor_id}");
        let retention_floor = view.commit_index();
        let cursor = ResultCursor {
            tenant: self.tenant(),
            policy_generation,
            retention_consumer: retention_consumer.clone(),
            view,
            search: search.clone(),
            next_offset,
            total,
            expires_at: Instant::now() + ttl,
            _reservation: None,
        };
        let resident = cursor_resident_bytes(&cursor);
        let reservation = self
            .store
            .cache_budget()
            .map(|budget| {
                budget
                    .try_reserve(resident)
                    .map_err(|error| format!("cursor shared cache budget exhausted: {error}"))
            })
            .transpose()?;
        let mut cursors = self
            .cursors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut cursor_bytes = self
            .cursor_bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if resident > MAX_RESIDENT_CURSOR_BYTES
            || cursor_bytes.saturating_add(resident) > MAX_RESIDENT_CURSOR_BYTES
        {
            return Err("cursor resident byte budget exhausted".to_string());
        }
        let cursor = ResultCursor {
            _reservation: reservation,
            ..cursor
        };
        cursors.insert(cursor_id.clone(), cursor);
        *cursor_bytes = cursor_bytes.saturating_add(resident);
        self.retain_ephemeral_cursor(retention_consumer, retention_floor)?;
        Ok((total, records, Some(cursor_id)))
    }

    /// Continue a native cursor. Unknown, expired, and foreign-tenant ids are
    /// intentionally indistinguishable to avoid exposing cursor existence.
    /// # Errors
    ///
    /// Returns an error message when the operation fails.
    ///
    /// # Panics
    ///
    /// Panics if an internal invariant is violated.
    #[cfg(test)]
    pub fn continue_cursor(
        &self,
        cursor_id: &str,
        limit: u64,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(u64, Vec<serde_json::Value>, Option<String>), String> {
        self.continue_cursor_inner(cursor_id, limit, is_cancelled, None, None)
    }

    /// Continue a cursor using the current request's deadline and work budget.
    pub(crate) fn continue_cursor_with_execution_context(
        &self,
        context: &mut rushdb_engine::ExecutionContext,
        cursor_id: &str,
        limit: u64,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(u64, Vec<serde_json::Value>, Option<String>), String> {
        context
            .check_deadline()
            .map_err(|error| error.to_string())?;
        let result = self.continue_cursor_inner(
            cursor_id,
            limit,
            is_cancelled,
            context.remaining_budget(),
            Some(context.policy_generation()),
        );
        context
            .check_deadline()
            .map_err(|error| error.to_string())?;
        result
    }

    pub(super) fn continue_cursor_inner(
        &self,
        cursor_id: &str,
        limit: u64,
        is_cancelled: &dyn Fn() -> bool,
        work_budget: Option<usize>,
        expected_policy_generation: Option<u64>,
    ) -> Result<(u64, Vec<serde_json::Value>, Option<String>), String> {
        self.reap_expired_cursors();
        if limit == 0 || limit > MAX_CURSOR_PAGE_SIZE {
            return Err(format!(
                "cursor page limit must be between 1 and {MAX_CURSOR_PAGE_SIZE}"
            ));
        }
        let current_tenant = self.tenant();
        let cursor = {
            let mut cursors = self
                .cursors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match cursors.get(cursor_id) {
                Some(cursor)
                    if cursor.expires_at > Instant::now()
                        && cursor.tenant == current_tenant
                        && expected_policy_generation
                            .is_none_or(|generation| generation == cursor.policy_generation) =>
                {
                    let removed = cursors.remove(cursor_id);
                    if let Some(ref cursor) = removed {
                        let mut cursor_bytes = self
                            .cursor_bytes
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        *cursor_bytes = cursor_bytes.saturating_sub(cursor_resident_bytes(cursor));
                    }
                    removed
                }
                _ => None,
            }
        };
        let Some(cursor) = cursor else {
            return Err("cursor not found".to_string());
        };
        let retention_consumer = cursor.retention_consumer.clone();
        let retention_floor = cursor.view.commit_index();
        self.release_ephemeral_retention_consumer(&retention_consumer);
        let mut search = cursor.search.clone();
        search.pagination.skip = cursor.next_offset;
        search.pagination.limit = Some(limit);
        let pinned_total = cursor.total;
        // The cursor search always carries a finite limit (enforced at both
        // start and continue), so the known-total streaming path applies and
        // the exact-count rescan is skipped: same pinned view, same match
        // set, same total.
        let (total, records) = match work_budget {
            Some(budget) => {
                self.search_in_view_with_budget(&search, &cursor.view, is_cancelled, Some(budget))?
            }
            None => self.search_in_view_with_known_total(
                &search,
                &cursor.view,
                is_cancelled,
                Some(pinned_total),
            )?,
        };
        debug_assert_eq!(
            total, pinned_total,
            "pinned cursor total drifted across pages"
        );
        // Raw page-size advance; see `start_cursor_on_view`.
        let next_offset = match search.pagination.limit {
            Some(limit) => search.pagination.skip.saturating_add(limit).min(total),
            None => search.pagination.skip.saturating_add(records.len() as u64),
        };
        if next_offset >= total {
            return Ok((total, records, None));
        }
        let updated = ResultCursor {
            next_offset,
            ..cursor
        };
        let resident = cursor_resident_bytes(&updated);
        let reservation = self
            .store
            .cache_budget()
            .map(|budget| {
                budget
                    .try_reserve(resident)
                    .map_err(|error| format!("cursor shared cache budget exhausted: {error}"))
            })
            .transpose()?;
        let mut cursors = self
            .cursors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut cursor_bytes = self
            .cursor_bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if resident > MAX_RESIDENT_CURSOR_BYTES
            || cursor_bytes.saturating_add(resident) > MAX_RESIDENT_CURSOR_BYTES
        {
            return Err("cursor resident byte budget exhausted".to_string());
        }
        let updated = ResultCursor {
            _reservation: reservation,
            ..updated
        };
        cursors.insert(cursor_id.to_string(), updated);
        *cursor_bytes = cursor_bytes.saturating_add(resident);
        self.retain_ephemeral_cursor(retention_consumer, retention_floor)?;
        Ok((total, records, Some(cursor_id.to_string())))
    }

    /// Canonical protocol record for one ordinal.
    /// # Errors
    ///
    /// Returns an error message when the operation fails.
    pub fn record_value(&self, ord: u64) -> Result<serde_json::Value, String> {
        let view = self.store.read_view().map_err(|e| e.to_string())?;
        self.record_value_in_view(&view, ord)
    }

    pub(super) fn record_value_in_view(
        &self,
        view: &rushdb_storage::ReadView,
        ord: u64,
    ) -> Result<serde_json::Value, String> {
        let active = rushdb_authz::load_active_policy_in_view(view, self.tenant())
            .map_err(|error| error.to_string())?;
        let authz = rushdb_lmpg::AuthorizedView::new(view, self.tenant(), active.as_ref());
        let rec = authz
            .reconstruct_record(ord)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "record denied by policy".to_string())?;
        let proptypes = self.proptypes_cached(view)?;
        Ok(Self::canonical_record_with(&rec, &proptypes))
    }

    /// Property dictionary for `view`, from the resident layer: exact for
    /// the view, valid until a commit writes the tenant's definitions.
    pub(super) fn proptypes_cached(
        &self,
        view: &rushdb_storage::ReadView,
    ) -> Result<std::sync::Arc<PropertyTypeMap>, String> {
        let tenant = self.tenant();
        super::resident_catalog::cached::<super::resident_catalog::Properties, _>(
            view,
            tenant,
            || super::resident_catalog::property_types(view, tenant),
        )
    }

    pub(super) fn canonical_record_with(
        rec: &serde_json::Value,
        proptypes: &std::collections::BTreeMap<String, String>,
    ) -> serde_json::Value {
        Self::canonical_record(rec.clone(), proptypes)
    }

    /// [`Self::canonical_record_with`] of an owned record, without copying it.
    pub(super) fn canonical_record(
        rec: serde_json::Value,
        proptypes: &std::collections::BTreeMap<String, String>,
    ) -> serde_json::Value {
        let mut properties = match rec {
            serde_json::Value::Object(properties) => properties,
            _ => serde_json::Map::new(),
        };
        let id = properties
            .remove(rushdb_types::value::ID_FIELD)
            .and_then(|value| value.as_str().map(dashed_from_hex))
            .unwrap_or_default();
        let label = properties
            .remove(rushdb_types::value::LABEL_FIELD)
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_default();
        let (properties, pt) = render_properties(properties, proptypes);
        serde_json::json!({
            "id": id,
            "label": label,
            "properties": properties,
            "propertyTypes": pt,
        })
    }
}

/// A record's properties in their public form, with their types. Each value
/// renders in its public form and is typed by itself (a name holding
/// integers and datetimes renders each correctly); the catalog's type of the
/// name answers only for a null or an empty array.
pub(super) fn render_properties(
    properties: serde_json::Map<String, serde_json::Value>,
    proptypes: &std::collections::BTreeMap<String, String>,
) -> (
    serde_json::Map<String, serde_json::Value>,
    serde_json::Map<String, serde_json::Value>,
) {
    let mut types = serde_json::Map::new();
    let properties = properties
        .into_iter()
        .map(|(k, value)| {
            let ty = value_type_name(&value).map(str::to_owned).or_else(|| {
                proptypes
                    .get(&rushdb_types::value::normalize_name(&k))
                    .cloned()
            });
            if let Some(ty) = ty {
                types.insert(k.clone(), serde_json::Value::String(ty));
            }
            (k, rushdb_types::types::doc_to_public(value))
        })
        .collect();
    (properties, types)
}

/// The public type name of a document value (`number`, `string`,
/// `datetime`, …): of its first non-null element for an array; `None` for
/// a null, an empty array and an object.
pub(super) fn value_type_name(value: &serde_json::Value) -> Option<&'static str> {
    use serde_json::Value as Json;
    if let Some(scalar) = rushdb_types::types::tagged_scalar(value) {
        return Some(scalar.logical_type().api_name());
    }
    match value {
        Json::Bool(_) => Some("boolean"),
        Json::Number(_) => Some("number"),
        Json::String(_) => Some("string"),
        Json::Array(items) => items.iter().find_map(value_type_name),
        Json::Null | Json::Object(_) => None,
    }
}

impl RequestScope<'_> {
    /// Explain a query using a caller-owned pinned snapshot.
    pub(crate) fn explain_in_view(
        &self,
        query: &rushdb_protocol::QueryDocument,
        snap: &Arc<rushdb_storage::ReadView>,
    ) -> Result<rushdb_protocol::ExplainPlan, String> {
        let tenant = self.tenant();
        let mut estimate: u64 = 0;
        for label in &query.labels {
            // Exact O(1) count from the on-disk label counter.
            let count = rushdb_lmpg::derived::label_count(snap, tenant, label)
                .map_err(|e| e.to_string())?;
            estimate = estimate.saturating_add(count);
        }
        let parsed_where = rushdb_query::document::parse_where(&query.predicate).ok();
        // Exact most-selective predicate-leaf cardinality from the maintained
        // derived postings; `None` when the predicate is not
        // index-eligible.
        let estimated_cardinality = parsed_where.as_ref().and_then(|expr| {
            rushdb_query::explain_cardinality(snap, tenant, &query.labels, expr)
                .ok()
                .flatten()
        });
        // Separate, approximate selectivity estimate for a range leaf
        // (never the same field as `estimated_cardinality` above).
        let range_selectivity_estimate = parsed_where.as_ref().and_then(|expr| {
            rushdb_query::explain_range_selectivity(snap, tenant, expr)
                .ok()
                .flatten()
        });
        // A declared ordered index on a predicate leaf is the access
        // path; otherwise records queries scan label membership.
        let index = parsed_where.as_ref().and_then(|expr| {
            rushdb_query::explain_index(snap, tenant, &query.labels, expr)
                .ok()
                .flatten()
        });
        let unindexed_walk = match (&index, parsed_where.as_ref()) {
            (None, Some(expr)) => rushdb_query::explain_walk(snap, tenant, &query.labels, expr)
                .map_err(|e| e.to_string())?
                .map(
                    |(property, owners, labels)| rushdb_protocol::UnindexedWalk {
                        suggested_indexes: labels
                            .into_iter()
                            .map(|label| rushdb_protocol::IndexSuggestion {
                                label,
                                property: property.clone(),
                            })
                            .collect(),
                        property,
                        owners,
                    },
                ),
            _ => None,
        };
        let relation_expansion = match parsed_where.as_ref() {
            Some(expr) => rushdb_query::explain_expansion(snap, tenant, &query.labels, expr)
                .map_err(|e| e.to_string())?
                .map(|target_estimate| rushdb_protocol::RelationExpansion { target_estimate }),
            None => None,
        };
        // A page ordered by one key (or deep in creation order) may be read
        // from a source already in that order: the order planner's choice.
        let order_path = match rushdb_query::document::parse_document(
            &crate::protocol::query_document_to_parser_input(query),
        ) {
            Ok(parsed) => rushdb_query::explain_order(
                &self.lmpg(),
                &parsed.search,
                snap,
                usize::try_from(query.offset).unwrap_or(usize::MAX),
                query.limit.map_or(usize::MAX, |limit| {
                    usize::try_from(limit).unwrap_or(usize::MAX)
                }),
            )
            .map_err(|e| e.to_string())?
            .map(|order| rushdb_protocol::OrderPath {
                source: order.source.to_string(),
                reverse_walk: order.reverse_walk,
                estimated_reads: order.estimated_reads,
                predicate_first_reads: order.predicate_first_reads,
            }),
            Err(_) => None,
        };
        Ok(rushdb_protocol::ExplainPlan {
            access_path: match (&index, &unindexed_walk, &relation_expansion) {
                (Some(name), _, _) => format!("index:{name}"),
                (None, Some(walk), _) => format!("property_walk:{}", walk.property),
                (None, None, Some(_)) => "relation_expand".to_string(),
                (None, None, None) if query.labels.is_empty() => "full_scan".to_string(),
                (None, None, None) => "label_scan".to_string(),
            },
            relation_expansion,
            unindexed_walk,
            labels: query.labels.clone(),
            predicate: query.predicate.clone(),
            scan_estimate: estimate,
            estimated_cardinality,
            range_selectivity_estimate,
            order_path,
            limit: query.limit,
            offset: query.offset,
        })
    }
}
