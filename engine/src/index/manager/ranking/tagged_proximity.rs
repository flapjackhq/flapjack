//! Proximity of a routed search of several words, from index positions.
//!
//! Today's ranker takes, per neighbouring pair of query words and per path,
//! the smallest distance between the positions of tokens equal to each word
//! (or starting with it, for a prefix word), the smallest over paths, at
//! least `minProximity`, 100 when no path holds both, and sums the pairs up
//! to 255 (`complex_text.rs`, `compute_proximity_score`). Here the same
//! positions come from each word's exact or prefix lists, which the planner
//! recorded per segment (`PositionList`); the index's positions are the
//! tokenizer's, so they differ from today's only where the tokens differ
//! (the named differences).
use super::min_distance_sorted;
use super::tagged_word::TagState;
use std::sync::Arc;
use tantivy::postings::{Postings, SegmentPostings, TermInfo};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocId, DocSet, InvertedIndexReader, SegmentReader};

/// One list's cursor. Records are asked in rising order; one asked before
/// the last reopens the cursor.
struct Cursor {
    index: Arc<InvertedIndexReader>,
    info: TermInfo,
    postings: SegmentPostings,
    asked: DocId,
}

impl Cursor {
    fn open(index: Arc<InvertedIndexReader>, info: TermInfo) -> tantivy::Result<Self> {
        let postings =
            index.read_postings_from_terminfo(&info, IndexRecordOption::WithFreqsAndPositions)?;
        Ok(Cursor {
            index,
            info,
            postings,
            asked: 0,
        })
    }

    /// Appends the record's positions in this list; false if it has none.
    fn read(&mut self, doc: DocId, out: &mut Vec<u32>) -> tantivy::Result<bool> {
        // Unused while the collector asks in record order; kept for the
        // stop-early walk, which restarts cursors at lower records.
        if doc < self.asked {
            *self = Cursor::open(Arc::clone(&self.index), self.info.clone())?;
        }
        self.asked = doc;
        // `seek` must not be asked for a record before the current one.
        if self.postings.doc() > doc || self.postings.seek(doc) != doc {
            return Ok(false);
        }
        self.postings.append_positions_with_offset(0, out);
        Ok(true)
    }
}

/// One segment's position cursors for one routed execution.
pub(crate) struct TagPositions {
    states: Vec<Arc<TagState>>,
    /// Per word, per path: the cursors of the word's position lists there.
    cursors: Vec<Vec<Vec<Cursor>>>,
    /// Per word and path: the record whose positions are held, and them.
    held: Vec<Vec<(DocId, Vec<usize>)>>,
    reads: Vec<u64>,
    min_proximity: u32,
    scratch: Vec<u32>,
}

impl TagPositions {
    pub(crate) fn open(
        states: &[Arc<TagState>],
        reader: &SegmentReader,
        min_proximity: u32,
    ) -> tantivy::Result<Self> {
        let paths = states.first().map_or(0, |state| state.spec.paths.len());
        let mut cursors = Vec::with_capacity(states.len());
        for state in states {
            let exact = reader.inverted_index(state.spec.exact_field)?;
            let search = reader.inverted_index(state.spec.search_field)?;
            let mut by_path: Vec<Vec<Cursor>> = (0..paths).map(|_| Vec::new()).collect();
            for list in state.positions(reader)?.iter() {
                let index = if list.on_search { &search } else { &exact };
                by_path[list.path].push(Cursor::open(Arc::clone(index), list.info.clone())?);
            }
            cursors.push(by_path);
        }
        Ok(TagPositions {
            states: states.to_vec(),
            held: (0..states.len())
                .map(|_| {
                    (0..paths)
                        .map(|_| (tantivy::TERMINATED, Vec::new()))
                        .collect()
                })
                .collect(),
            reads: vec![0; states.len()],
            cursors,
            min_proximity,
            scratch: Vec::new(),
        })
    }

    /// The word's positions on the path in `doc`, sorted, each once.
    fn load(&mut self, word: usize, path: usize, doc: DocId) -> tantivy::Result<()> {
        if self.held[word][path].0 == doc {
            return Ok(());
        }
        self.scratch.clear();
        let mut lists = 0;
        for cursor in &mut self.cursors[word][path] {
            if cursor.read(doc, &mut self.scratch)? {
                lists += 1;
            }
        }
        self.reads[word] += lists;
        if lists > 1 {
            // A one-letter word: its token and every two-letter prefix, each
            // position in one list only.
            self.scratch.sort_unstable();
        }
        let held = &mut self.held[word][path];
        held.0 = doc;
        held.1.clear();
        held.1.extend(self.scratch.iter().map(|&p| p as usize));
        Ok(())
    }

    /// The record's proximity value, exactly as today's ranker sums it.
    pub(crate) fn proximity(&mut self, doc: DocId) -> tantivy::Result<u8> {
        let mut total = 0u32;
        for word in 0..self.cursors.len().saturating_sub(1) {
            let mut best = u32::MAX;
            for path in 0..self.cursors[word].len() {
                // A pair with no list on a path is absent there: no reads.
                if self.cursors[word][path].is_empty() || self.cursors[word + 1][path].is_empty() {
                    continue;
                }
                self.load(word, path, doc)?;
                if self.held[word][path].1.is_empty() {
                    continue;
                }
                self.load(word + 1, path, doc)?;
                best = best.min(min_distance_sorted(
                    &self.held[word][path].1,
                    &self.held[word + 1][path].1,
                ));
                // Every distance at or under the floor clamps to the floor.
                if best <= self.min_proximity {
                    break;
                }
            }
            total = total.saturating_add(if best == u32::MAX {
                100
            } else {
                best.max(self.min_proximity)
            });
        }
        Ok(total.min(255) as u8)
    }
}

impl Drop for TagPositions {
    fn drop(&mut self) {
        for (state, reads) in self.states.iter().zip(&self.reads) {
            state.note_position_reads(*reads);
        }
    }
}
