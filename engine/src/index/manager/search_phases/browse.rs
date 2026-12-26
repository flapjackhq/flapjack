//! Exact walks for browse and deleteByQuery. They never rank and never read
//! a search total (browse's count is its own exact `Count`), so an estimating
//! search cannot end a browse early or make deleteByQuery delete too few.
//!
//! Browse walks matches in objectID order. A page continues strictly after
//! the last objectID returned, on the reader of its own request, so commits,
//! merges and a different node serving the next page cannot repeat an
//! objectID or skip one that existed and matched for the whole browse.
use super::query_execution::PreparedSearchFilters;
use super::search_helpers::build_search_parser;
use super::*;
use crate::query::executor::QueryExecutor;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use tantivy::collector::Count;
use tantivy::columnar::TermOrdHit;
use tantivy::query::{BooleanQuery, EnableScoring, Query as TantivyQuery};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocAddress, DocId, DocSet, SegmentReader, TERMINATED};

/// One browse page in objectID order.
pub struct BrowsePage {
    pub documents: Vec<Document>,
    /// Another match follows the last document.
    pub more: bool,
    /// The number of matches: counted when the caller did not know it.
    pub count: usize,
}

/// Candidates checked per round grow from the page size to this, so a
/// selective query takes few rounds and a broad one reads about a page.
const MAX_ROUND: usize = 1 << 16;

/// One objectID dictionary step costs about this many reads of a match's
/// objectID ordinal (measured in `browse_bench`). A page walks the
/// dictionary while that is cheaper than reading every match.
const WALK_STEP_IN_MATCH_READS: usize = 8;

impl super::IndexManager {
    /// The page of up to `limit` matches whose objectIDs follow `after`.
    /// `known_count` is the match count the browse's first page returned.
    /// Stored records are read for the returned page only.
    ///
    /// The page walks the segments' objectID dictionaries from `after` while
    /// that costs less than reading every match: it stops after `count / 8`
    /// dictionary steps. Then the rest of the page comes from the matches
    /// themselves (the smallest objectIDs after the last one walked), so a
    /// selective filter or the tail of the last page costs about one read
    /// per match, never one step per record in the index.
    pub fn browse_page(
        &self,
        tenant_id: &str,
        query_text: &str,
        opts: &SearchOptions<'_>,
        (after, limit): (Option<&str>, usize),
        known_count: Option<usize>,
    ) -> Result<BrowsePage> {
        let (resolved, executor, query) = self.exact_match(tenant_id, query_text, opts)?;
        let searcher = &resolved.searcher;
        let count = match known_count {
            Some(count) => count,
            None => searcher.search(query.as_ref(), &Count)?,
        };
        if count == 0 {
            return Ok(BrowsePage {
                documents: Vec::new(),
                more: false,
                count,
            });
        }
        let weight = query.weight(EnableScoring::disabled_from_searcher(searcher))?;
        let id_field = resolved.index.inner().schema().get_field("_id")?;
        let readers = searcher.segment_readers();
        let inverted = readers
            .iter()
            .map(|reader| reader.inverted_index(id_field))
            .collect::<tantivy::Result<Vec<_>>>()?;
        let mut streams = inverted
            .iter()
            .map(|index| match after {
                Some(after) => index.terms().range().gt(after).into_stream(),
                None => index.terms().stream(),
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        // Merge the segments' sorted objectID dictionaries.
        let mut heads = BinaryHeap::new();
        for (segment, stream) in streams.iter_mut().enumerate() {
            if stream.advance() {
                heads.push(Reverse((stream.key().to_vec(), segment)));
            }
        }
        let budget = count / WALK_STEP_IN_MATCH_READS;
        let (mut steps, mut walked, mut last_kept) = (0, None::<Vec<u8>>, None::<Vec<u8>>);
        let mut hits: Vec<DocAddress> = Vec::new();
        let mut round = limit.saturating_add(1);
        while hits.len() <= limit && !heads.is_empty() {
            // The next live records in objectID order: one per objectID.
            let mut candidates = Vec::with_capacity(round);
            while candidates.len() < round {
                let Some(Reverse((next, _))) = heads.peek() else {
                    break;
                };
                // Out of budget: stop between objectIDs, never inside one.
                if steps >= budget && walked.as_ref() != Some(next) {
                    break;
                }
                let Reverse((key, segment)) = heads.pop().expect("peeked");
                steps += 1;
                let stream = &mut streams[segment];
                let mut postings = inverted[segment]
                    .read_postings_from_terminfo(stream.value(), IndexRecordOption::Basic)?;
                let reader = &readers[segment];
                let mut doc = postings.doc();
                while doc != TERMINATED && reader.is_deleted(doc) {
                    doc = postings.advance();
                }
                if stream.advance() {
                    heads.push(Reverse((stream.key().to_vec(), segment)));
                }
                if doc != TERMINATED && last_kept.as_ref() != Some(&key) {
                    candidates.push(DocAddress::new(segment as u32, doc));
                    last_kept = Some(key.clone());
                }
                walked = Some(key);
            }
            let out_of_budget = candidates.len() < round && !heads.is_empty();
            hits.extend(matching(weight.as_ref(), readers, candidates)?);
            if out_of_budget && hits.len() <= limit {
                let from = walked.as_deref().or(after.map(str::as_bytes));
                let rest = smallest_matches(weight.as_ref(), readers, from, limit + 1 - hits.len());
                hits.extend(rest?);
                break;
            }
            round = round.saturating_mul(2).min(MAX_ROUND.max(limit + 1));
        }
        let more = hits.len() > limit;
        hits.truncate(limit);
        let documents = executor
            .reconstruct_documents(searcher, hits.into_iter().map(|a| (0.0, a)).collect())?
            .into_iter()
            .map(|scored| scored.document)
            .collect();
        Ok(BrowsePage {
            documents,
            more,
            count,
        })
    }

    /// The objectIDs of every record `filter` matches, in one reader
    /// snapshot, read from the objectID column without stored records.
    /// `None` when more than `max` match.
    pub fn matching_object_ids(
        &self,
        tenant_id: &str,
        filter: &Filter,
        max: Option<usize>,
    ) -> Result<Option<Vec<String>>> {
        let opts = SearchOptions {
            filter: Some(filter),
            ..Default::default()
        };
        let (resolved, _, query) = self.exact_match(tenant_id, "", &opts)?;
        Self::matching_object_ids_on_searcher(&resolved.searcher, query.as_ref(), max)
    }

    /// Exact bounded IDs on the caller's pinned reader; no stored-record reads.
    pub(crate) fn matching_object_ids_on_searcher(
        searcher: &tantivy::Searcher,
        query: &dyn TantivyQuery,
        max: Option<usize>,
    ) -> Result<Option<Vec<String>>> {
        let weight = query.weight(EnableScoring::disabled_from_searcher(searcher))?;
        let mut ids = Vec::new();
        for reader in searcher.segment_readers() {
            let column = id_column(reader)?;
            let mut found = Vec::new();
            let mut over = false;
            for_each_live_match(weight.as_ref(), reader, |doc| {
                over = max.is_some_and(|max| ids.len() + found.len() >= max);
                found.extend(column.term_ords(doc).next().map(|ord| (ord, doc)));
                !over
            })?;
            if over {
                return Ok(None);
            }
            found.sort_unstable();
            decode_ids(&column, &found, |id, _| ids.push(id))?;
        }
        Ok(Some(ids))
    }

    /// What browse and deleteByQuery match: the text query as search parses
    /// it (dictionaries, stop words, synonyms) and the filters. Rules are
    /// off, as Algolia's browse forces `enableRules: false`.
    fn exact_match(
        &self,
        tenant_id: &str,
        query_text: &str,
        opts: &SearchOptions<'_>,
    ) -> Result<(ResolvedSearch, QueryExecutor, Box<dyn TantivyQuery>)> {
        let resolved = self.resolve_search_settings(tenant_id, None)?;
        let application_id = opts
            .dictionary_application_id
            .unwrap_or(crate::dictionaries::DEFAULT_DICTIONARY_APPLICATION_ID);
        let captured = match opts.dictionary_snapshot {
            Some(_) => None,
            None => self
                .dictionary_manager()
                .map(|manager| manager.snapshot(application_id))
                .transpose()
                .map_err(|e| FlapjackError::ApplicationConfigurationUnavailable(e.to_string()))?,
        };
        let opts = SearchOptions {
            enable_rules: Some(false),
            dictionary_snapshot: opts.dictionary_snapshot.or(captured.as_ref()),
            ..*opts
        };
        let preprocessed = preprocess_query(
            application_id,
            &resolved.settings,
            query_text,
            &opts,
            opts.dictionary_snapshot,
        );
        let text = preprocessed.query_text_stopped.as_str();
        let prepared: PreparedSearchFilters =
            prepare_search_filters(self, tenant_id, text, &resolved, &preprocessed, &opts)?;
        let parser = build_search_parser(&resolved, &preprocessed, &prepared, &opts);
        let executor = QueryExecutor::new(resolved.index.converter(), prepared.schema.clone())
            .with_settings(resolved.settings.clone())
            .with_query(text.to_string());
        let variants = prepared
            .expanded_queries
            .iter()
            .map(|text| parser.parse(&crate::types::Query { text: text.clone() }))
            .collect::<Result<Vec<_>>>()?;
        let query = executor.expand_short_query_with_searcher(
            Box::new(BooleanQuery::union(variants)),
            &resolved.searcher,
        )?;
        let query = executor.apply_exact_filter(query, opts.filter)?;
        Ok((resolved, executor, query))
    }
}

/// The candidates the query matches, in their given order: one scorer per
/// segment, seeking forward through that segment's candidates.
fn matching(
    weight: &dyn tantivy::query::Weight,
    readers: &[SegmentReader],
    candidates: Vec<DocAddress>,
) -> Result<Vec<DocAddress>> {
    let mut by_record: Vec<usize> = (0..candidates.len()).collect();
    by_record.sort_unstable_by_key(|&i| candidates[i]);
    let mut matched = vec![false; candidates.len()];
    let mut scorer: Option<(u32, Box<dyn tantivy::query::Scorer>)> = None;
    for i in by_record {
        let address = candidates[i];
        if scorer
            .as_ref()
            .is_none_or(|(s, _)| *s != address.segment_ord)
        {
            let reader = &readers[address.segment_ord as usize];
            scorer = Some((address.segment_ord, weight.scorer(reader, 1.0)?));
        }
        let (_, scorer) = scorer.as_mut().expect("set above");
        // `seek` only moves forward: a scorer already past the record has
        // no match there.
        let (current, target) = (scorer.doc(), address.doc_id);
        matched[i] = current == target || (current < target && scorer.seek(target) == target);
    }
    Ok(candidates
        .into_iter()
        .zip(matched)
        .filter_map(|(address, matched)| matched.then_some(address))
        .collect())
}

/// The `_id` column of a segment.
fn id_column(reader: &SegmentReader) -> Result<tantivy::columnar::StrColumn> {
    reader
        .fast_fields()
        .str("_id")?
        .ok_or_else(|| FlapjackError::FieldNotFound("_id".to_string()))
}

/// Calls `visit` with each live record `weight` matches in `reader`, in
/// record order, until it returns false.
fn for_each_live_match(
    weight: &dyn tantivy::query::Weight,
    reader: &SegmentReader,
    mut visit: impl FnMut(DocId) -> bool,
) -> Result<()> {
    let mut scorer = weight.scorer(reader, 1.0)?;
    let mut doc = scorer.doc();
    while doc != TERMINATED {
        if !reader.is_deleted(doc) && !visit(doc) {
            break;
        }
        doc = scorer.advance();
    }
    Ok(())
}

/// The objectIDs of `found` (sorted by ordinal), in one ordered pass over
/// the column's dictionary instead of one block decode per record.
fn decode_ids(
    column: &tantivy::columnar::StrColumn,
    found: &[(u64, DocId)],
    mut each: impl FnMut(String, DocId),
) -> Result<()> {
    let mut docs = found.iter().map(|&(_, doc)| doc);
    let ords = found.iter().map(|&(ord, _)| ord);
    column.dictionary().sorted_ords_to_term_cb(ords, |id| {
        let doc = docs.next().expect("one record per ordinal");
        each(String::from_utf8_lossy(id).into_owned(), doc);
        Ok(())
    })?;
    Ok(())
}

/// The `n` matches with the smallest objectIDs after `after`, in objectID
/// order. Each segment keeps a heap of its `n` smallest ordinals, so memory
/// follows the page, not the match count.
fn smallest_matches(
    weight: &dyn tantivy::query::Weight,
    readers: &[SegmentReader],
    after: Option<&[u8]>,
    n: usize,
) -> Result<Vec<DocAddress>> {
    let mut page: Vec<(String, DocAddress)> = Vec::new();
    for (segment, reader) in readers.iter().enumerate() {
        let column = id_column(reader)?;
        let floor = match after.map(|after| column.dictionary().term_ord_or_next(after)) {
            None => 0,
            Some(Ok(TermOrdHit::Exact(ord))) => ord + 1,
            Some(Ok(TermOrdHit::Next(ord))) => ord,
            Some(Err(error)) => return Err(error.into()),
        };
        let mut heap = BinaryHeap::with_capacity(n + 1);
        for_each_live_match(weight, reader, |doc| {
            if let Some(ord) = column.term_ords(doc).next().filter(|&ord| ord >= floor) {
                heap.push((ord, doc));
                if heap.len() > n {
                    heap.pop();
                }
            }
            true
        })?;
        let found = heap.into_sorted_vec();
        decode_ids(&column, &found, |id, doc| {
            page.push((id, DocAddress::new(segment as u32, doc)));
        })?;
    }
    page.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    page.dedup_by(|a, b| a.0 == b.0);
    page.truncate(n);
    Ok(page.into_iter().map(|(_, address)| address).collect())
}
