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
#[cfg(test)]
thread_local! { pub(crate) static POSITION_WORK: std::cell::Cell<(u64,u64)> = const { std::cell::Cell::new((0,0)) }; }
use super::count_rank::Probe;
use super::min_distance_sorted;
use super::tagged_word::TagState;
use std::sync::Arc;
use tantivy::postings::{Postings, SegmentPostings, TermInfo};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocId, DocSet, InvertedIndexReader, SegmentReader};

/// One list's cursor. Records are asked in rising order; one asked before
/// the last restores its initial cursor.
struct Cursor {
    initial: SegmentPostings,
    postings: SegmentPostings,
    asked: DocId,
}

impl Cursor {
    fn open(index: Arc<InvertedIndexReader>, info: TermInfo) -> tantivy::Result<Self> {
        let postings =
            index.read_postings_from_terminfo(&info, IndexRecordOption::WithFreqsAndPositions)?;
        Ok(Cursor {
            initial: postings.clone(),
            postings,
            asked: 0,
        })
    }

    /// Appends the record's positions in this list; false if it has none.
    fn read(&mut self, doc: DocId, out: &mut Vec<u32>) -> tantivy::Result<bool> {
        // Static-order walk batches can move backwards. Keep the opened
        // list and restore its initial cursor instead of opening it again.
        if doc < self.asked {
            self.postings.clone_from(&self.initial);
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

enum PositionCursor {
    Own(Box<Cursor>),
    Probe(usize),
}

/// One segment's position cursors for one routed execution.
pub(crate) struct TagPositions {
    states: Vec<Arc<TagState>>,
    /// Per word, per path: the cursors of the word's position lists there.
    cursors: Vec<Vec<Vec<PositionCursor>>>,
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
        probe: Option<&Probe>,
    ) -> tantivy::Result<Self> {
        let paths = states.first().map_or(0, |state| state.spec.paths.len());
        let mut cursors = Vec::with_capacity(states.len());
        for (word, state) in states.iter().enumerate() {
            let mut by_path: Vec<Vec<PositionCursor>> = (0..paths).map(|_| Vec::new()).collect();
            if let Some(probe) = probe {
                for (path, lists) in probe.position_lists(word).iter().enumerate() {
                    by_path[path] = lists.iter().copied().map(PositionCursor::Probe).collect();
                }
            } else {
                let exact = reader.inverted_index(state.spec.exact_field)?;
                let search = reader.inverted_index(state.spec.search_field)?;
                for list in state.positions(reader)?.iter() {
                    let index = if list.on_search { &search } else { &exact };
                    by_path[list.path].push(PositionCursor::Own(Box::new(Cursor::open(
                        Arc::clone(index),
                        list.info.clone(),
                    )?)));
                }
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
    fn load(
        &mut self,
        word: usize,
        path: usize,
        doc: DocId,
        mut probe: Option<&mut Probe>,
    ) -> tantivy::Result<()> {
        if self.held[word][path].0 == doc {
            return Ok(());
        }
        self.scratch.clear();
        let mut lists = 0;
        for cursor in &mut self.cursors[word][path] {
            #[cfg(test)]
            POSITION_WORK.with(|n| {
                let (direct, shared) = n.get();
                let own = matches!(cursor, PositionCursor::Own(_));
                n.set((direct + u64::from(own), shared + u64::from(!own)));
            });
            let present = match cursor {
                PositionCursor::Own(cursor) => cursor.read(doc, &mut self.scratch)?,
                PositionCursor::Probe(list) => probe
                    .as_mut()
                    .expect("opened with probe")
                    .positions(word, *list, doc, &mut self.scratch),
            };
            lists += u64::from(present);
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
    pub(crate) fn proximity(
        &mut self,
        doc: DocId,
        mut probe: Option<&mut Probe>,
    ) -> tantivy::Result<u8> {
        let mut total = 0u32;
        for word in 0..self.cursors.len().saturating_sub(1) {
            let mut best = u32::MAX;
            for path in 0..self.cursors[word].len() {
                // A pair with no list on a path is absent there: no reads.
                if self.cursors[word][path].is_empty() || self.cursors[word + 1][path].is_empty() {
                    continue;
                }
                self.load(word, path, doc, probe.as_deref_mut())?;
                if self.held[word][path].1.is_empty() {
                    continue;
                }
                self.load(word + 1, path, doc, probe.as_deref_mut())?;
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
