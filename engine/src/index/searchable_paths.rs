//! Which `_json_search` paths hold text, kept per segment.
//!
//! Segments never change after they are written, so a segment's path set is
//! read once and kept until the segment leaves the reader. The index's set is
//! the union over the reader's current segments, so it is never stale: a
//! commit's new segment is read by the first search that sees it.
//!
//! A segment is read by seeking from one path to the next in its term
//! dictionary, not by streaming every term: a merged 3M-record segment costs
//! a few reads per path, not one per term.
//!
//! An extra path is harmless to search: paths are filtered and weighted by
//! the configured searchable attributes at query time, and a path no live
//! record holds only adds a clause that matches nothing. Sets of segments
//! with deleted records already keep the deleted records' paths.
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use tantivy::index::SegmentId;
use tantivy::schema::Field;
use tantivy::SegmentReader;

#[derive(Default)]
pub(crate) struct SearchablePaths {
    /// Held while missing segments are read, so concurrent first searches
    /// read each new segment once and the rest wait for that one read.
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    segments: HashMap<SegmentId, Arc<[String]>>,
    /// The last union, with the sorted segment ids it was built from.
    union: Option<(Vec<SegmentId>, Vec<String>)>,
    #[cfg(test)]
    reads: Reads,
}

/// Work done reading segments, for tests.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Reads {
    pub segments: usize,
    pub terms: usize,
}

impl SearchablePaths {
    /// The sorted paths of every segment in `segments`, reading only the
    /// segments not seen before. Segments no longer listed are forgotten.
    pub(crate) fn get(&self, segments: &[SegmentReader], field: Field) -> Vec<String> {
        let mut ids: Vec<SegmentId> = segments.iter().map(|s| s.segment_id()).collect();
        ids.sort();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((built_from, paths)) = &state.union {
            if *built_from == ids {
                return paths.clone();
            }
        }
        let mut complete = true;
        for segment in segments {
            let id = segment.segment_id();
            if state.segments.contains_key(&id) {
                continue;
            }
            match read_segment(segment, field) {
                Ok((paths, _terms)) => {
                    #[cfg(test)]
                    {
                        state.reads.segments += 1;
                        state.reads.terms += _terms;
                    }
                    state.segments.insert(id, paths.into());
                }
                // Not kept, so a later search tries again.
                Err(_) => complete = false,
            }
        }
        state.segments.retain(|id, _| ids.binary_search(id).is_ok());
        let union: BTreeSet<&String> = state.segments.values().flat_map(|p| p.iter()).collect();
        let union: Vec<String> = union.into_iter().cloned().collect();
        state.union = complete.then(|| (ids, union.clone()));
        union
    }

    #[cfg(test)]
    pub(crate) fn reads(&self) -> Reads {
        self.state.lock().unwrap().reads
    }
}

/// One segment's text paths and the number of terms read to find them.
///
/// A JSON term is `path \0 type value`, sorted by bytes, so the terms of one
/// path and type are contiguous: after reading one term of a path, seek past
/// the rest. Child paths (`path \x01 child`) sort after `path \0 ...`.
fn read_segment(segment: &SegmentReader, field: Field) -> tantivy::Result<(Vec<String>, usize)> {
    const END_OF_PATH: u8 = 0;
    const TEXT: u8 = b's';
    let inverted = segment.inverted_index(field)?;
    let terms = inverted.terms();
    let mut paths = Vec::new();
    let mut read = 0;
    let mut from: Vec<u8> = Vec::new();
    loop {
        let mut stream = terms.range().ge(&from).into_stream()?;
        if !stream.advance() {
            return Ok((paths, read));
        }
        read += 1;
        let key = stream.key();
        let Some(end) = key.iter().position(|&b| b == END_OF_PATH) else {
            // Not a JSON term: step to the next key.
            from = key.to_vec();
            from.push(0);
            continue;
        };
        let path = &key[..end];
        from = path.to_vec();
        match key.get(end + 1) {
            Some(&ty) if ty == TEXT => {
                paths.push(String::from_utf8_lossy(path).into_owned());
                from.push(END_OF_PATH + 1);
            }
            // A type sorting before text: this path may still hold text.
            Some(&ty) if ty < TEXT => from.extend_from_slice(&[END_OF_PATH, TEXT]),
            _ => from.push(END_OF_PATH + 1),
        }
    }
}

#[cfg(test)]
#[path = "searchable_paths_tests.rs"]
mod tests;
