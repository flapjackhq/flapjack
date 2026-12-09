//! Small unfiltered objectID-desc pages from the existing raw ID dictionary.
//! Each segment walks a bounded prefix backwards for its live window; the global
//! heap retains the best window by ID, then address, using existing dictionaries.
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use tantivy::columnar::Cardinality;
use tantivy::schema::{FieldType, IndexRecordOption};
use tantivy::{DocAddress, DocSet, Searcher, TERMINATED};

pub(super) struct Page {
    pub(super) hits: Vec<(f32, DocAddress)>,
    /// Live candidates offered to the page heap, separate from facet work.
    pub(super) candidates: usize,
}

pub(super) fn backward(searcher: &Searcher, window: usize) -> tantivy::Result<Option<Page>> {
    let schema = searcher.schema();
    let field = schema.get_field("_id")?;
    let FieldType::Str(options) = schema.get_field_entry(field).field_type() else {
        return Ok(None);
    };
    if options
        .get_indexing_options()
        .is_none_or(|indexed| indexed.tokenizer() != "raw")
    {
        return Ok(None);
    }
    // A missing/multi-valued ID cannot be paged by one raw dictionary entry
    // per record. Keep the existing collector for such a segment.
    for reader in searcher.segment_readers() {
        if reader
            .fast_fields()
            .str("_id")?
            .is_none_or(|column| column.ords().get_cardinality() != Cardinality::Full)
        {
            return Ok(None);
        }
    }
    let mut held: BinaryHeap<Reverse<(String, Reverse<DocAddress>)>> = BinaryHeap::new();
    let mut candidates = 0;
    if window > 0 && searcher.num_docs() > 0 {
        for (ordinal, reader) in searcher.segment_readers().iter().enumerate() {
            let inverted = reader.inverted_index(field)?;
            let terms = inverted.terms();
            let mut bytes = Vec::new();
            let mut live = 0;
            // Deleted IDs can dominate a dictionary suffix. Bound term and
            // posting visits, then let the existing exact collector answer.
            let budget = window.saturating_mul(4).max(128);
            let mut work = 0;
            'terms: for term_ord in (0..terms.num_terms() as u64).rev() {
                if work >= budget {
                    return Ok(None);
                }
                work += 1;
                bytes.clear();
                if !terms.ord_to_term(term_ord, &mut bytes)? {
                    return Err(tantivy::TantivyError::InvalidArgument(
                        "objectID dictionary ordinal is missing".into(),
                    ));
                }
                let id = std::str::from_utf8(&bytes).map_err(|error| {
                    tantivy::TantivyError::InvalidArgument(format!(
                        "objectID dictionary term is not UTF-8: {error}"
                    ))
                })?;
                let info = terms.get(&bytes)?.ok_or_else(|| {
                    tantivy::TantivyError::InvalidArgument("objectID term info is missing".into())
                })?;
                let mut postings =
                    inverted.read_postings_from_terminfo(&info, IndexRecordOption::Basic)?;
                while postings.doc() != TERMINATED {
                    if work >= budget {
                        return Ok(None);
                    }
                    work += 1;
                    let doc = postings.doc();
                    if !reader.is_deleted(doc) {
                        let hit =
                            Reverse((id.to_owned(), Reverse(DocAddress::new(ordinal as u32, doc))));
                        if held.len() < window {
                            held.push(hit);
                        } else if held.peek().is_some_and(|worst| hit < *worst) {
                            *held.peek_mut().expect("peeked above") = hit;
                        }
                        candidates += 1;
                        live += 1;
                        if live == window {
                            break 'terms;
                        }
                    }
                    postings.advance();
                }
            }
        }
    }
    Ok(Some(Page {
        // Every accepted query is AllQuery under one-clause Boolean wrappers,
        // whose score is 1.0; equal IDs tie by ascending address as before.
        hits: held
            .into_sorted_vec()
            .into_iter()
            .map(|Reverse((_, Reverse(address)))| (1.0, address))
            .collect(),
        candidates,
    }))
}
