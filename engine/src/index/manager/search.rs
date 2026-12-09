use super::*;

#[cfg(any(test, feature = "test-support"))]
static UNDERSTATED: std::sync::Mutex<Vec<(String, usize)>> = std::sync::Mutex::new(Vec::new());

#[cfg(any(test, feature = "test-support"))]
static ESTIMATED_FACETS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[cfg(any(test, feature = "test-support"))]
fn understate_for_test(tenant_id: &str, mut result: SearchResult) -> SearchResult {
    let totals = UNDERSTATED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, total)) = totals.iter().find(|(tenant, _)| tenant == tenant_id) {
        result.total = result.total.min(*total);
    }
    result
}

/// HTTP calls the full search directly, so this hook sits there.
#[cfg(any(test, feature = "test-support"))]
fn estimate_facets_for_test(tenant_id: &str, mut result: SearchResult) -> SearchResult {
    let estimated = ESTIMATED_FACETS.lock().unwrap_or_else(|e| e.into_inner());
    if estimated.iter().any(|tenant| tenant == tenant_id) {
        result.exhaustive_facets_count = false;
    }
    result
}

impl super::IndexManager {
    /// Load the records among `object_ids` that `filter` admits, compiled with
    /// the keyword search's compiler and settings, so a vector neighbour or a
    /// record read by ID under a key filter obeys exactly the filters a keyword
    /// hit obeys. One query for the whole set, no rules and no ranking; deleted
    /// records are simply absent.
    pub fn get_documents_matching_filter(
        &self,
        tenant_id: &str,
        object_ids: &[&str],
        filter: &Filter,
    ) -> Result<HashMap<String, Document>> {
        use tantivy::query::{BooleanQuery, Occur, Query, TermSetQuery};
        let resolved = self.resolve_search_settings(tenant_id, None)?;
        let schema = resolved.searcher.schema().clone();
        let id_field = schema
            .get_field("_id")
            .map_err(|_| FlapjackError::FieldNotFound("_id".to_string()))?;
        let filter_query = crate::query::FilterCompiler::new(schema.clone())
            .compile(filter, resolved.settings.as_deref())?;
        let ids = object_ids
            .iter()
            .map(|id| tantivy::Term::from_field_text(id_field, id));
        let ids_query: Box<dyn Query> = Box::new(TermSetQuery::new(ids));
        let query = BooleanQuery::new(vec![(Occur::Must, ids_query), (Occur::Must, filter_query)]);
        let addresses = resolved
            .searcher
            .search(&query, &tantivy::collector::DocSetCollector)?;
        let mut documents = HashMap::with_capacity(addresses.len());
        for address in addresses {
            let stored = resolved.searcher.doc(address)?;
            let document =
                resolved
                    .index
                    .converter()
                    .from_tantivy(stored, &schema, String::new())?;
            documents.insert(document.id.clone(), document);
        }
        Ok(documents)
    }

    /// Caps the bytes a `distinct: 1` request grouping on `attribute` may
    /// hold, until the guard drops, so a test can pass the cap without
    /// millions of keys. Requests on other attributes are unaffected.
    #[cfg(any(test, feature = "test-support"))]
    pub fn cap_distinct_groups_for_test(&self, attribute: &str, bytes: usize) -> impl Drop {
        crate::query::executor::distinct::cap_for_test(attribute, bytes)
    }

    /// Search within a tenant's index.
    ///
    /// # Arguments
    /// * `tenant_id` - Tenant identifier
    /// * `query_text` - Search query string
    /// * `filter` - Optional filter to apply
    /// * `sort` - Optional sort specification
    /// * `limit` - Maximum number of results
    pub fn search(
        &self,
        tenant_id: &str,
        query_text: &str,
        filter: Option<&Filter>,
        sort: Option<&Sort>,
        limit: usize,
    ) -> Result<SearchResult> {
        self.search_with_options(
            tenant_id,
            query_text,
            &SearchOptions {
                filter,
                sort,
                limit,
                ..Default::default()
            },
        )
    }

    pub fn search_with_options(
        &self,
        tenant_id: &str,
        query_text: &str,
        opts: &SearchOptions<'_>,
    ) -> Result<SearchResult> {
        let result =
            self.search_full_with_stop_words_with_hits_per_page_cap(tenant_id, query_text, opts)?;
        #[cfg(any(test, feature = "test-support"))]
        let result = understate_for_test(tenant_id, result);
        Ok(result)
    }

    /// Until the guard drops, searches of `tenant_id` report at most `total`
    /// matches, as an estimating search may. Exact walks (browse,
    /// deleteByQuery) must not read a search total, so they are unaffected.
    #[cfg(any(test, feature = "test-support"))]
    pub fn understate_search_total_for_test(&self, tenant_id: &str, total: usize) -> impl Drop {
        struct Guard(String);
        impl Drop for Guard {
            fn drop(&mut self) {
                let mut totals = UNDERSTATED.lock().unwrap_or_else(|e| e.into_inner());
                totals.retain(|(tenant, _)| *tenant != self.0);
            }
        }
        let mut totals = UNDERSTATED.lock().unwrap_or_else(|e| e.into_inner());
        totals.push((tenant_id.to_string(), total));
        Guard(tenant_id.to_string())
    }

    /// Until the guard drops, searches of `tenant_id` report their facet
    /// counts as estimates, as an estimating search may.
    #[cfg(any(test, feature = "test-support"))]
    pub fn estimate_facet_counts_for_test(&self, tenant_id: &str) -> impl Drop {
        struct Guard(String);
        impl Drop for Guard {
            fn drop(&mut self) {
                let mut estimated = ESTIMATED_FACETS.lock().unwrap_or_else(|e| e.into_inner());
                estimated.retain(|tenant| *tenant != self.0);
            }
        }
        let mut estimated = ESTIMATED_FACETS.lock().unwrap_or_else(|e| e.into_inner());
        estimated.push(tenant_id.to_string());
        Guard(tenant_id.to_string())
    }

    /// Top-level search entry point: resolve tenant settings, apply stop-word-aware
    /// query expansion, enforce `hitsPerPage` cap, and delegate to the query executor.
    pub fn search_full_with_stop_words_with_hits_per_page_cap(
        &self,
        tenant_id: &str,
        query_text: &str,
        opts: &SearchOptions<'_>,
    ) -> Result<SearchResult> {
        let _planning = crate::query::diagnostics::Planning::start();
        let setup = crate::query::diagnostics::PlanTimer::start("setup");
        let resolved = self.resolve_search_settings(tenant_id, opts.settings_override)?;
        let application_id = opts
            .dictionary_application_id
            .unwrap_or(crate::dictionaries::DEFAULT_DICTIONARY_APPLICATION_ID);
        let captured = if opts.dictionary_snapshot.is_none() {
            self.dictionary_manager()
                .map(|manager| manager.snapshot(application_id))
                .transpose()
                .map_err(|error| {
                    FlapjackError::ApplicationConfigurationUnavailable(error.to_string())
                })?
        } else {
            None
        };
        let facet_requests = opts.facets.map(|requests| {
            let settings = resolved.settings.as_deref();
            if requests.iter().any(|request| request.field == "*") {
                settings
                    .map(|settings| settings.countable_facet_set())
                    .into_iter()
                    .flatten()
                    .map(|field| crate::types::FacetRequest {
                        path: format!("/{field}"),
                        field,
                        value_query: None,
                    })
                    .collect::<Vec<_>>()
            } else {
                requests
                    .iter()
                    .filter(|request| {
                        settings.is_none_or(|settings| settings.facet_countable(&request.field))
                    })
                    .cloned()
                    .collect()
            }
        });
        let pinned = SearchOptions {
            facets: facet_requests
                .as_deref()
                .filter(|requests| !requests.is_empty()),
            dictionary_snapshot: opts.dictionary_snapshot.or(captured.as_ref()),
            ..*opts
        };
        let opts = &pinned;
        if let Some(snapshot) = opts.dictionary_snapshot {
            snapshot
                .require_application(application_id)
                .map_err(|error| FlapjackError::Io(error.to_string()))?;
        }
        let preprocessed = search_phases::preprocess_query(
            application_id,
            &resolved.settings,
            query_text,
            opts,
            opts.dictionary_snapshot,
        );
        let normalized_query = preprocessed.query_text_stopped.as_str();

        let prepared = search_phases::prepare_search_filters(
            self,
            tenant_id,
            normalized_query,
            &resolved,
            &preprocessed,
            opts,
        )?;
        drop(setup);
        let result = search_phases::execute_search_query(
            self,
            tenant_id,
            normalized_query,
            &resolved,
            &preprocessed,
            &prepared,
            opts,
        )?;

        let remove_strategy = opts
            .remove_words_if_no_results
            .or(resolved
                .settings
                .as_ref()
                .map(|s| s.remove_words_if_no_results.as_str()))
            .unwrap_or("none");

        if result.total == 0
            && result.documents.is_empty()
            && remove_strategy != "none"
            && !normalized_query.trim().is_empty()
        {
            if let Some(retry) = search_phases::apply_remove_words_fallback(
                self,
                tenant_id,
                normalized_query,
                remove_strategy,
                opts,
            ) {
                return Ok(retry);
            }
        }

        #[cfg(any(test, feature = "test-support"))]
        let result = estimate_facets_for_test(tenant_id, result);
        Ok(result)
    }
}
