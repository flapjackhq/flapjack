//! Stub summary for query_execution.rs.
use super::super::*;
use crate::index::manager::tagged_route;
use crate::index::FacetCacheKey;
use crate::types::TagExecution;

pub(super) type FacetResultCache = (
    usize,
    HashMap<String, Vec<crate::types::FacetCount>>,
    HashMap<String, crate::types::FacetStats>,
    bool,
);

pub(super) type ExpandedQueryResults = (
    Vec<ScoredDocument>,
    Vec<QueryRuleCount>,
    Option<FacetResultCache>,
    Option<crate::query::geo::GeoSearchInfo>,
    Option<crate::types::TagReport>,
);

pub(super) type OptionalFilterGroup = Vec<(String, String, f32)>;

pub(super) struct QueryRuleCount {
    pub total: usize,
    /// False when `total` is a distinct group count past its cap.
    pub exhaustive: bool,
    pub matched_rule_ids: HashSet<String>,
}

/// Prepared filter/query state that feeds the main Tantivy execution phase.
pub(in crate::index::manager) struct PreparedSearchFilters {
    pub effective_params: EffectiveSearchParams,
    pub query_text_rewritten: String,
    pub parsed_query: String,
    pub expanded_queries: Vec<String>,
    pub searchable_paths: Vec<String>,
    pub field_weights: Vec<f32>,
    pub schema: tantivy::schema::Schema,
    pub json_search_field: tantivy::schema::Field,
    pub json_exact_field: tantivy::schema::Field,
    pub rule_effects: Option<RuleEffects>,
    pub synonym_store: Option<Arc<SynonymStore>>,
}

/// Shared read-only context for the expanded-query execution loop. Holds references
/// to the index, searcher, parser, filters, facet requests, and split-alternative
/// settings to avoid threading individual parameters.
pub(super) struct ExpandedQueryExecutionContext<'a> {
    pub global_ranking: Option<Arc<GlobalRankingPlan>>,
    pub geo: Option<crate::query::geo::GeoParams>,
    pub rule_count_ids: &'a [String],
    pub manager: &'a super::super::IndexManager,
    pub index: &'a Arc<Index>,
    pub searcher: &'a tantivy::Searcher,
    pub settings: &'a Option<Arc<IndexSettings>>,
    pub schema: &'a tantivy::schema::Schema,
    pub parser: &'a QueryParser,
    pub effective_sort: Option<&'a Sort>,
    pub effective_filter: Option<&'a crate::types::Filter>,
    pub optional_filter_specs: Option<&'a [OptionalFilterGroup]>,
    pub facets: Option<&'a [crate::types::FacetRequest]>,
    pub distinct: Option<u32>,
    pub max_values_per_facet: Option<usize>,
    pub effective_limit: usize,
    pub facet_cache_key: Option<&'a FacetCacheKey>,
    /// A routed execution answers facets from this entry instead of counting.
    pub tagged_facet_result: Option<&'a FacetResultCache>,
    pub allow_split_alternatives: bool,
    pub query_text: &'a str,
    pub json_exact_field: tantivy::schema::Field,
    pub searchable_paths: &'a [String],
    /// Request facts the one-word route reads besides the parser's.
    pub tag_route: TagRouteRequest<'a>,
}

/// What the request, rather than the parser or the plan, says about the route.
#[derive(Clone, Copy, Default)]
pub(super) struct TagRouteRequest<'a> {
    /// R12, R13, R26: the caller reads today's score or browses.
    pub requires_todays_ranking: bool,
    /// R21: a rule pinned, hid, rewrote the query or restricted attributes.
    pub rules_shape_results: bool,
    /// R18: camelCase or decompounded attributes, or the query decompounds.
    pub tokenization_changed: bool,
    pub fan_out: Option<&'a Arc<crate::index::tag_budget::TagFanOut>>,
}

#[cfg(test)]
thread_local! {
    /// Routed executions answered from their own cached facet counts.
    pub(crate) static ROUTED_FACET_CACHE_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

const FACET_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Estimate the retained clone once, including strings, vector/map storage,
/// the key and allocation overhead. Spare buckets and B-tree nodes are charged
/// conservatively; this is an admission estimate, not allocator accounting.
fn facet_entry_bytes(
    key: &FacetCacheKey,
    values: &HashMap<String, Vec<crate::types::FacetCount>>,
    stats: &HashMap<String, crate::types::FacetStats>,
) -> usize {
    use std::mem::size_of;
    let key_bytes = size_of::<FacetCacheKey>()
        + key.tenant_id.capacity()
        + key.filter_identity.capacity()
        + key.normalized_query.capacity()
        + key.facet_fields.capacity() * size_of::<String>()
        + key.facet_fields.iter().map(String::capacity).sum::<usize>()
        + key
            .reader_generation
            .as_ref()
            .map_or(0, |g| g.segments().len() * 512);
    let values_bytes =
        values.capacity() * 2 * (size_of::<(String, Vec<crate::types::FacetCount>)>() + 1)
            + values
                .iter()
                .map(|(field, counts)| {
                    field.capacity()
                        + counts.capacity() * size_of::<crate::types::FacetCount>()
                        + counts
                            .iter()
                            .map(|count| count.path.capacity())
                            .sum::<usize>()
                })
                .sum::<usize>();
    let stats_bytes = stats.capacity() * 2 * (size_of::<(String, crate::types::FacetStats)>() + 1)
        + stats.keys().map(String::capacity).sum::<usize>();
    key_bytes
        + values_bytes
        + stats_bytes
        + size_of::<(
            std::time::Instant,
            usize,
            HashMap<String, Vec<crate::types::FacetCount>>,
            HashMap<String, crate::types::FacetStats>,
            bool,
            usize,
        )>()
        + size_of::<[usize; 8]>()
}

/// Admit within the engine's entry and estimated-byte bounds, oldest first.
/// No key means neither reading nor storing this search's counts is allowed.
pub(super) fn maybe_cache_facets(
    manager: &super::super::IndexManager,
    facet_cache_key: Option<&FacetCacheKey>,
    total: usize,
    facets_map: &HashMap<String, Vec<crate::types::FacetCount>>,
    facets_stats: &HashMap<String, crate::types::FacetStats>,
    exhaustive_facet_values: bool,
) {
    let Some(cache_key) = facet_cache_key else {
        return;
    };

    let bytes = facet_entry_bytes(cache_key, facets_map, facets_stats);
    let cap = manager
        .facet_cache_cap
        .load(std::sync::atomic::Ordering::Relaxed);
    if bytes > FACET_CACHE_BYTES || cap == 0 {
        return;
    }
    // Build the retained value and key before serializing map admission.
    let value = Arc::new((
        std::time::Instant::now(),
        total,
        facets_map.clone(),
        facets_stats.clone(),
        exhaustive_facet_values,
        bytes,
    ));
    manager
        .facet_cache
        .admit(cache_key.clone(), value, cap, FACET_CACHE_BYTES);
}

/// Execute each expanded query variant in sequence, deduplicating results by document
/// ID. Caches facets from the first query, generates split-word alternatives when
/// results are insufficient, and stops once the effective limit is reached.
pub(super) fn execute_expanded_queries(
    mut expanded_queries: Vec<String>,
    mut facet_result: Option<FacetResultCache>,
    context: &ExpandedQueryExecutionContext<'_>,
) -> Result<ExpandedQueryResults> {
    if context.global_ranking.is_some() {
        return execute_global_queries(expanded_queries, facet_result, context);
    }
    let mut all_results = Vec::new();
    let mut geo = None;
    let mut seen_ids = HashSet::new();
    let mut query_totals = Vec::new();
    let mut split_alternatives_generated = false;
    let mut query_idx = 0;

    while query_idx < expanded_queries.len() {
        let (result, matched_rule_ids) = execute_single_expanded_query(
            &expanded_queries[query_idx],
            query_idx,
            facet_result.is_some(),
            context,
        )?;

        if query_idx == 0 {
            geo = result.geo.clone();
        }
        if query_idx == 0 && facet_result.is_none() && !result.facets.is_empty() {
            maybe_cache_facets(
                context.manager,
                context.facet_cache_key,
                result.total,
                &result.facets,
                &result.facets_stats,
                result.exhaustive_facet_values,
            );
            facet_result = Some((
                result.total,
                result.facets.clone(),
                result.facets_stats.clone(),
                result.exhaustive_facet_values,
            ));
        }

        query_totals.push(QueryRuleCount {
            total: result.total,
            exhaustive: result.exhaustive_nb_hits,
            matched_rule_ids,
        });
        for doc in result.documents {
            if seen_ids.insert(doc.document.id.clone()) {
                all_results.push(doc);
            }
        }

        query_idx += 1;
        if all_results.len() >= context.effective_limit {
            break;
        }

        if should_generate_split_alternatives(
            query_idx,
            expanded_queries.len(),
            split_alternatives_generated,
            context.query_text,
            context.allow_split_alternatives,
            all_results.len(),
            context.effective_limit,
        ) {
            split_alternatives_generated = true;
            append_split_alternatives(
                &mut expanded_queries,
                context.searcher,
                context.json_exact_field,
                context.searchable_paths,
            );
        }
    }

    Ok((all_results, query_totals, facet_result, geo, None))
}

/// Decides this execution's route; routed, the tag state and its ranker.
fn route_execution(
    variants: &[String],
    context: &ExpandedQueryExecutionContext<'_>,
) -> Result<Option<Arc<tagged_route::Routed>>> {
    let Some(plan) = context.global_ranking.as_ref() else {
        return Ok(None);
    };
    let parser = context
        .parser
        .route_facts(variants.first().map_or("", String::as_str));
    let request = context.tag_route;
    let facts = tagged_route::RouteFacts {
        variants: variants.len(),
        tokens: parser.tokens,
        has_trailing_space: parser.has_trailing_space,
        prefixes: parser.prefixes,
        query_type: parser.query_type,
        plural_forms: parser.plural_forms,
        stemmer: parser.stemmer,
        all_optional: parser.all_optional,
        requires_todays_ranking: request.requires_todays_ranking,
        typo_tolerance: parser.typo_tolerance,
        typo_disabled: parser.typo_disabled,
        tokenization_changed: parser.tokenization_changed || request.tokenization_changed,
        advanced_syntax: parser.advanced_syntax,
        optional_filters: context
            .optional_filter_specs
            .is_some_and(|groups| !groups.is_empty()),
        rules_shape_results: request.rules_shape_results,
        distinct: context.distinct.is_some_and(|count| count > 0),
    };
    let converter = context.index.converter();
    let filter_bound = || {
        let filter = context.effective_filter?;
        let compiler = crate::query::filter::FilterCompiler::new(context.schema.clone());
        tagged_route::filter_bound(
            filter,
            &compiler,
            context.settings.as_deref(),
            context.searcher,
        )
    };
    let routed = tagged_route::route(
        &facts,
        tagged_route::RouteContext {
            plan,
            searcher: context.searcher,
            converter: &converter,
            schema: context.schema,
            exact_field: context.json_exact_field,
            budget: &context.manager.tag_budget,
            fan_out: request.fan_out,
            filter_bound: &filter_bound,
        },
        || {
            let alone = facts.tokens.len() == 1;
            facts
                .tokens
                .iter()
                .zip(&facts.prefixes)
                .map(|(token, prefix)| context.parser.tag_spec(token, *prefix, alone))
                .collect()
        },
    )?;
    Ok(routed.ok().map(Arc::new))
}

fn execute_global_queries(
    mut variants: Vec<String>,
    mut facets: Option<FacetResultCache>,
    context: &ExpandedQueryExecutionContext<'_>,
) -> Result<ExpandedQueryResults> {
    let mut executions = Vec::new();
    let mut execute = |variants: &[String]| -> Result<_> {
        // Routed, the tag query stands in for the parsed one: never both.
        let routed = route_execution(variants, context)?;
        let query: Box<dyn tantivy::query::Query> = match &routed {
            Some(routed) => routed.query(),
            None => Box::new(tantivy::query::BooleanQuery::union(
                variants
                    .iter()
                    .map(|text| {
                        context
                            .parser
                            .parse(&crate::types::Query { text: text.clone() })
                    })
                    .collect::<Result<Vec<_>>>()?,
            )),
        };
        // A routed execution with its own cached counts does not count again.
        let counted_before = routed.is_some() && context.tagged_facet_result.is_some();
        let executor = QueryExecutor::new(context.index.converter(), context.schema.clone())
            .with_tagged(routed.clone())
            .with_global_ranking(context.global_ranking.clone())
            .with_geo(context.geo.clone())
            .with_settings(context.settings.clone())
            .with_query(context.query_text.to_string())
            .with_max_values_per_facet(context.max_values_per_facet);
        let boosts = context
            .optional_filter_specs
            .into_iter()
            .flatten()
            .flat_map(|g| g.iter().cloned())
            .collect::<Vec<_>>();
        let result = executor.execute_with_rule_membership(
            context.searcher,
            query,
            context.effective_filter,
            &crate::query::executor::FacetSearchParams {
                sort: context.effective_sort,
                limit: context.effective_limit,
                offset: 0,
                has_text_query: !context.query_text.trim().is_empty(),
                facet_requests: if counted_before { None } else { context.facets },
                distinct_count: context.distinct,
            },
            &boosts,
            context.rule_count_ids,
        );
        #[cfg(test)]
        if counted_before {
            ROUTED_FACET_CACHE_READS.with(|reads| reads.set(reads.get() + 1));
        }
        let execution = routed.map_or_else(TagExecution::todays_path, |r| r.report());
        if execution.routed {
            context.manager.tag_budget.note_execution(&execution);
        }
        executions.push(execution);
        result
    };
    let (mut result, mut matching) = execute(&variants)?;
    // Decided from a fixed 50 hits, not limit + offset, so every page of a
    // query takes the same path and reports the same nbHits.
    if context.allow_split_alternatives
        && !context.query_text.trim().is_empty()
        && result.documents.len() < 50
    {
        let initial = variants.len();
        append_split_alternatives(
            &mut variants,
            context.searcher,
            context.json_exact_field,
            context.searchable_paths,
        );
        if variants.len() > initial {
            (result, matching) = execute(&variants)?;
        }
    }
    let routed = executions.iter().any(|execution| execution.routed);
    // Facet counts follow the route (D1): a routed search neither reads nor
    // writes today's entry; it reads and writes its own key.
    let tagged_key = context.facet_cache_key.map(|key| key.clone().tagged());
    if routed {
        facets = context.tagged_facet_result.cloned();
    }
    if !result.facets.is_empty() {
        maybe_cache_facets(
            context.manager,
            if routed {
                tagged_key.as_ref()
            } else {
                context.facet_cache_key
            },
            result.total,
            &result.facets,
            &result.facets_stats,
            result.exhaustive_facet_values,
        );
        facets = Some((
            result.total,
            result.facets.clone(),
            result.facets_stats.clone(),
            result.exhaustive_facet_values,
        ));
    }
    let mut seen = HashSet::new();
    result
        .documents
        .retain(|doc| seen.insert(doc.document.id.clone()));
    Ok((
        result.documents,
        vec![QueryRuleCount {
            total: result.total,
            exhaustive: result.exhaustive_nb_hits,
            matched_rule_ids: matching,
        }],
        facets,
        result.geo,
        routed.then_some(crate::types::TagReport { executions }),
    ))
}

/// Execute one expanded query: parse it, then let `QueryExecutor` own expansion,
/// optional boosts, filtering, collection, and phase attribution as one invocation.
fn execute_single_expanded_query(
    expanded_query: &str,
    query_idx: usize,
    has_cached_facets: bool,
    context: &ExpandedQueryExecutionContext<'_>,
) -> Result<(crate::types::SearchResult, HashSet<String>)> {
    let tq0 = std::time::Instant::now();
    let query = crate::types::Query {
        text: expanded_query.to_string(),
    };
    let parsed_query = context.parser.parse(&query)?;
    let tq1 = tq0.elapsed();

    let executor = QueryExecutor::new(context.index.converter(), context.schema.clone())
        .with_global_ranking(context.global_ranking.clone())
        .with_geo(context.geo.clone())
        .with_settings(context.settings.clone())
        .with_query(expanded_query.to_string())
        .with_max_values_per_facet(context.max_values_per_facet);

    let optional_boosts = context
        .optional_filter_specs
        .into_iter()
        .flatten()
        .flat_map(|group| group.iter().cloned())
        .collect::<Vec<_>>();

    let inline_facets = if query_idx == 0 && !has_cached_facets {
        context.facets
    } else {
        None
    };

    let result = executor.execute_with_rule_membership(
        context.searcher,
        parsed_query,
        context.effective_filter,
        &crate::query::executor::FacetSearchParams {
            sort: context.effective_sort,
            limit: context.effective_limit,
            offset: 0,
            has_text_query: !expanded_query.trim().is_empty(),
            facet_requests: inline_facets,
            distinct_count: if query_idx == 0 {
                context.distinct
            } else {
                None
            },
        },
        &optional_boosts,
        context.rule_count_ids,
    )?;
    let report = executor.phase_report();
    tracing::debug!(
        "[QUERY_PREP] parse={:?} executor_prepare={:?} query='{}'",
        tq1,
        std::time::Duration::from_nanos(report.prepare_ns),
        expanded_query
    );
    Ok(result)
}

/// Generate word-split alternatives for each base query (e.g. "shoerack" → "shoe
/// rack") by checking the index for exact matches on substrings. Caps total
/// expanded queries at 15.
fn append_split_alternatives(
    expanded_queries: &mut Vec<String>,
    searcher: &tantivy::Searcher,
    json_exact_field: tantivy::schema::Field,
    searchable_paths: &[String],
) {
    let base_queries = expanded_queries.clone();
    for base_query in &base_queries {
        let alternatives = crate::query::splitting::generate_alternatives(
            base_query,
            searcher,
            json_exact_field,
            searchable_paths,
        );
        for alternative in alternatives {
            if !expanded_queries.contains(&alternative) {
                expanded_queries.push(alternative);
            }
        }
        if expanded_queries.len() >= 15 {
            break;
        }
    }
}

pub(super) fn should_generate_split_alternatives(
    current_query_index: usize,
    total_expanded_queries: usize,
    split_alternatives_generated: bool,
    original_query_text: &str,
    allow_split_alternatives: bool,
    collected_result_count: usize,
    effective_limit: usize,
) -> bool {
    current_query_index == total_expanded_queries
        && !split_alternatives_generated
        && !original_query_text.trim().is_empty()
        && allow_split_alternatives
        && collected_result_count < effective_limit
}

pub(super) fn resolve_total_hits(
    query_totals: &[usize],
    result_count: usize,
    effective_limit: usize,
) -> usize {
    if query_totals.len() == 1 {
        query_totals[0]
    } else if result_count < effective_limit {
        result_count
    } else {
        query_totals.iter().copied().max().unwrap_or(result_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn facet_cache_admission_does_not_clone_payloads_or_sort_all_keys_under_lock() {
        let source = include_str!("query_execution.rs");
        let admission = source
            .split("pub(super) fn maybe_cache_facets(")
            .nth(1)
            .unwrap()
            .split("/// Execute each expanded")
            .next()
            .unwrap();
        let locked_work = admission.split(".lock()").nth(1).unwrap_or("");
        assert!(
            !locked_work.contains("facets_map.clone()"),
            "payload copied under admission lock"
        );
        assert!(
            !locked_work.contains("sort_unstable"),
            "every cache key sorted under admission lock"
        );
        assert!(
            !locked_work.contains(".sum()"),
            "byte total recomputed under admission lock"
        );
        let map_admission = include_str!("../../facet_cache.rs")
            .split("pub(crate) fn admit(")
            .nth(1)
            .unwrap()
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(!map_admission.contains("sort_unstable"));
        assert!(!map_admission.contains(".collect"));
        assert!(!map_admission.contains(".sum()"));
        assert!(!map_admission.contains("value.2.clone()"));
        assert!(!map_admission.contains("value.3.clone()"));
    }

    #[tokio::test]
    async fn facet_cache_running_bytes_follow_overwrite_eviction_and_all_invalidations() {
        let tmp = TempDir::new().unwrap();
        let manager = super::super::IndexManager::new(tmp.path());
        manager
            .facet_cache_cap
            .store(2, std::sync::atomic::Ordering::Relaxed);
        let values = HashMap::from([(
            "brand".into(),
            vec![crate::types::FacetCount {
                path: "one".into(),
                count: 1,
            }],
        )]);
        let check = || {
            let total: usize = manager.facet_cache.iter().map(|entry| entry.5).sum();
            assert_eq!(manager.facet_cache.estimated_bytes(), total);
        };
        let a = FacetCacheKey::new("a", "", "first", vec![]);
        let b = FacetCacheKey::new("b", "", "second", vec![]);
        let c = FacetCacheKey::new("b", "", "third", vec![]);
        for key in [&a, &b, &a, &c] {
            maybe_cache_facets(&manager, Some(key), 1, &values, &HashMap::new(), true);
            check();
        }
        assert!(
            !manager.facet_cache.contains_key(&b),
            "overwrite is a fresh admission"
        );
        manager.invalidate_facet_cache("a");
        check();
        assert_eq!(manager.facet_cache.len(), 1);
        manager.facet_cache.remove(&c);
        check();
        assert_eq!(manager.facet_cache.estimated_bytes(), 0);
        maybe_cache_facets(&manager, Some(&a), 1, &values, &HashMap::new(), true);
        manager.facet_cache.clear();
        check();
        assert_eq!(manager.facet_cache.estimated_bytes(), 0);
    }

    #[tokio::test]
    async fn facet_cache_concurrent_admissions_and_invalidations_keep_one_byte_total() {
        let tmp = TempDir::new().unwrap();
        let manager = super::super::IndexManager::new(tmp.path());
        manager
            .facet_cache_cap
            .store(32, std::sync::atomic::Ordering::Relaxed);
        let values = HashMap::from([(
            "brand".into(),
            vec![crate::types::FacetCount {
                path: "v".repeat(1024),
                count: 1,
            }],
        )]);
        std::thread::scope(|scope| {
            for worker in 0..8 {
                let manager = &manager;
                let values = &values;
                scope.spawn(move || {
                    for n in 0..50 {
                        let key = FacetCacheKey::new(worker.to_string(), "", n.to_string(), vec![]);
                        maybe_cache_facets(manager, Some(&key), 1, values, &HashMap::new(), true);
                        if n % 7 == 0 {
                            manager.invalidate_facet_cache(&worker.to_string());
                        }
                    }
                });
            }
        });
        let total: usize = manager.facet_cache.iter().map(|entry| entry.5).sum();
        assert_eq!(manager.facet_cache.estimated_bytes(), total);
        assert!(total <= FACET_CACHE_BYTES);
        assert!(manager.facet_cache.len() <= 32);
        manager.facet_cache.clear();
        assert_eq!(manager.facet_cache.estimated_bytes(), 0);
    }

    #[tokio::test]
    async fn facet_cache_estimated_bytes_are_bounded_and_oldest_is_evicted_first() {
        let temp = TempDir::new().unwrap();
        let manager = super::super::IndexManager::new(temp.path());
        let values = HashMap::from([(
            "brand".into(),
            vec![crate::types::FacetCount {
                path: "v".repeat(20 * 1024 * 1024),
                count: 1,
            }],
        )]);
        let keys: Vec<_> = (0..4)
            .map(|i| FacetCacheKey::new("bytes", "", i.to_string(), vec!["brand".into()]))
            .collect();
        for key in &keys {
            maybe_cache_facets(&manager, Some(key), 1, &values, &HashMap::new(), true);
        }
        let retained_string_bytes: usize = manager
            .facet_cache
            .iter()
            .flat_map(|entry| {
                entry
                    .2
                    .values()
                    .flatten()
                    .map(|value| value.path.len())
                    .collect::<Vec<_>>()
            })
            .sum();
        assert!(
            retained_string_bytes <= 64 * 1024 * 1024,
            "cached strings alone use {retained_string_bytes} bytes"
        );
        assert!(
            !manager.facet_cache.contains_key(&keys[0]),
            "the oldest entry must be evicted first"
        );
        for key in &keys[1..] {
            assert!(manager.facet_cache.contains_key(key));
        }
    }

    #[tokio::test]
    async fn facet_cache_oversized_entry_is_not_stored() {
        let temp = TempDir::new().unwrap();
        let manager = super::super::IndexManager::new(temp.path());
        let values = HashMap::from([(
            "brand".into(),
            vec![crate::types::FacetCount {
                path: "v".repeat(65 * 1024 * 1024),
                count: 1,
            }],
        )]);
        let key = FacetCacheKey::new("oversized", "", "", vec!["brand".into()]);
        maybe_cache_facets(&manager, Some(&key), 1, &values, &HashMap::new(), true);
        assert!(
            manager.facet_cache.is_empty(),
            "one entry larger than the engine budget cannot be admitted"
        );
    }

    /// TODO: Document sample_facet_data.
    fn sample_facet_data() -> (
        HashMap<String, Vec<crate::types::FacetCount>>,
        HashMap<String, crate::types::FacetStats>,
    ) {
        let facets_map = HashMap::from([(
            "brand".to_string(),
            vec![crate::types::FacetCount {
                path: "Apple".to_string(),
                count: 3,
            }],
        )]);
        let facets_stats = HashMap::from([(
            "price".to_string(),
            crate::types::FacetStats {
                min: 1.0,
                max: 9.0,
                avg: 5.0,
                sum: 15.0,
            },
        )]);
        (facets_map, facets_stats)
    }

    #[tokio::test]
    async fn maybe_cache_facets_without_key_is_noop() {
        let temp_dir = TempDir::new().unwrap();
        let manager = super::super::IndexManager::new(temp_dir.path());
        let (facets_map, facets_stats) = sample_facet_data();

        maybe_cache_facets(&manager, None, 7, &facets_map, &facets_stats, true);

        assert!(
            manager.facet_cache.is_empty(),
            "facet cache should remain unchanged when no cache key is provided"
        );
    }
    /// TODO: Document maybe_cache_facets_inserts_expected_payload.
    #[tokio::test]
    async fn maybe_cache_facets_inserts_expected_payload() {
        let temp_dir = TempDir::new().unwrap();
        let manager = super::super::IndexManager::new(temp_dir.path());
        let (facets_map, facets_stats) = sample_facet_data();
        let cache_key = FacetCacheKey::new("tenant", "", "query", vec!["facet".to_string()]);

        maybe_cache_facets(
            &manager,
            Some(&cache_key),
            7,
            &facets_map,
            &facets_stats,
            true,
        );

        let cached = manager
            .facet_cache
            .get(&cache_key)
            .expect("expected cache entry for inserted key")
            .value()
            .clone();
        assert_eq!(cached.1, 7, "cached total should match provided total");
        assert!(cached.4, "cached exhaustive flag should be preserved");
        assert_eq!(
            cached
                .2
                .get("brand")
                .expect("expected cached brand facet counts")[0]
                .count,
            3
        );
        assert_eq!(
            cached
                .3
                .get("price")
                .expect("expected cached price facet stats")
                .avg,
            5.0
        );
    }
    /// TODO: Document maybe_cache_facets_evicts_existing_entry_when_at_capacity.
    #[tokio::test]
    async fn maybe_cache_facets_evicts_existing_entry_when_at_capacity() {
        let temp_dir = TempDir::new().unwrap();
        let manager = super::super::IndexManager::new(temp_dir.path());
        manager
            .facet_cache_cap
            .store(1, std::sync::atomic::Ordering::Relaxed);
        let (facets_map, facets_stats) = sample_facet_data();
        let first_key = FacetCacheKey::new("tenant", "", "query", vec!["first".to_string()]);
        let second_key = FacetCacheKey::new("tenant", "", "query", vec!["second".to_string()]);

        maybe_cache_facets(
            &manager,
            Some(&first_key),
            2,
            &facets_map,
            &facets_stats,
            false,
        );
        maybe_cache_facets(
            &manager,
            Some(&second_key),
            5,
            &facets_map,
            &facets_stats,
            true,
        );

        assert_eq!(
            manager.facet_cache.len(),
            1,
            "cache cap of 1 should be enforced"
        );
        assert!(
            manager.facet_cache.contains_key(&second_key),
            "most recent insertion should remain in cache after eviction"
        );
    }
    /// TODO: Document should_generate_split_alternatives_requires_full_condition_set.
    #[test]
    fn should_generate_split_alternatives_requires_full_condition_set() {
        assert!(should_generate_split_alternatives(
            2,
            2,
            false,
            "shoe rack",
            true,
            0,
            20,
        ));

        assert!(!should_generate_split_alternatives(
            1,
            2,
            false,
            "shoe rack",
            true,
            0,
            20,
        ));
        assert!(!should_generate_split_alternatives(
            2,
            2,
            true,
            "shoe rack",
            true,
            0,
            20,
        ));
        assert!(!should_generate_split_alternatives(
            2, 2, false, "", true, 0, 20,
        ));
        assert!(!should_generate_split_alternatives(
            2,
            2,
            false,
            "shoe rack",
            false,
            0,
            20,
        ));
        assert!(!should_generate_split_alternatives(
            2,
            2,
            false,
            "shoe rack",
            true,
            20,
            20,
        ));
    }

    #[test]
    fn resolved_total_prefers_max_when_multiple_queries_hit_limit() {
        assert_eq!(resolve_total_hits(&[12], 5, 20), 12);
        assert_eq!(resolve_total_hits(&[8, 5], 10, 20), 10);
        assert_eq!(resolve_total_hits(&[8, 15], 20, 20), 15);
        assert_eq!(resolve_total_hits(&[], 0, 20), 0);
        assert_eq!(resolve_total_hits(&[], 20, 20), 20);
    }
}
