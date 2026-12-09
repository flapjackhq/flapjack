//! Typo-tolerant term matching that walks each segment's term dictionary once.
//!
//! A typo query matches every dictionary term within an edit distance of the
//! query word. Finding them walks the term dictionary with a Levenshtein
//! automaton, which costs milliseconds per segment and attribute. A segment's
//! dictionary never changes, so the matched term list for one (segment, term,
//! distance, prefix) is computed once and reused by every later query and by
//! every pass of one query (the counted search, the BM25 window score and the
//! split-word re-run). Matching and scoring are exactly those of
//! `tantivy::query::FuzzyTermQuery`: the union of the matched terms' postings
//! with a constant score. The tag planner reads the same cached walk
//! (`TypoWalk`), with each matched term's key, to label every term.
use levenshtein_automata::{Distance, LevenshteinAutomatonBuilder, DFA};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use tantivy::index::SegmentId;
use tantivy::postings::TermInfo;
use tantivy::query::{
    BitSetDocSet, ConstScorer, EnableScoring, Explanation, Query, Scorer, Weight,
};
use tantivy::schema::{Field, IndexRecordOption, Type};
use tantivy::{DocId, Score, SegmentReader, TantivyError, Term};
use tantivy_common::json_path_writer::JSON_END_OF_PATH;
use tantivy_common::BitSet;

/// Bytes of matched term lists kept across queries. An entry costs its key
/// plus, per matched term, its 40-byte `TermInfo`, a 4-byte offset and its
/// dictionary key (JSON path, two bytes, token), so this holds tens of
/// thousands of walks; entries of merged-away segments age out first. An
/// entry larger than this is not kept: the walk is repeated next time.
const CACHE_BYTES: usize = 32 * 1024 * 1024;

#[cfg(test)]
type ScorerBuilds = Arc<Mutex<HashMap<(SegmentId, Vec<u8>), usize>>>;
#[cfg(test)]
thread_local! { static SCORER_BUILDS: std::cell::RefCell<Option<ScorerBuilds>> = const { std::cell::RefCell::new(None) }; }
#[cfg(test)]
pub(crate) fn capture_scorer_builds<T>(
    run: impl FnOnce() -> T,
) -> (T, HashMap<(SegmentId, Vec<u8>), usize>) {
    let counts = Arc::new(Mutex::new(HashMap::new()));
    SCORER_BUILDS.with(|c| assert!(c.replace(Some(counts.clone())).is_none()));
    let result = run();
    SCORER_BUILDS.with(|c| c.replace(None));
    let built = counts.lock().unwrap().clone();
    (result, built)
}

/// Drop-in replacement for `FuzzyTermQuery` (same constructor arguments).
#[derive(Clone, Debug)]
pub struct CachedFuzzyTermQuery {
    term: Term,
    distance: u8,
    transposition_cost_one: bool,
    prefix: bool,
}

impl CachedFuzzyTermQuery {
    pub fn new(term: Term, distance: u8, transposition_cost_one: bool) -> Self {
        Self {
            term,
            distance,
            transposition_cost_one,
            prefix: false,
        }
    }

    pub fn new_prefix(term: Term, distance: u8, transposition_cost_one: bool) -> Self {
        Self {
            term,
            distance,
            transposition_cost_one,
            prefix: true,
        }
    }

    fn key(&self, segment: SegmentId) -> WalkKey {
        WalkKey {
            segment,
            field: self.term.field(),
            typ: self.term.typ().to_code(),
            term: self.term.serialized_value_bytes().to_vec(),
            distance: self.distance,
            transposition_cost_one: self.transposition_cost_one,
            prefix: self.prefix,
        }
    }

    /// The same automaton `FuzzyTermQuery` builds, over the same term range.
    fn walker(&self) -> tantivy::Result<Walker> {
        static BUILDERS: [[OnceLock<LevenshteinAutomatonBuilder>; 2]; 3] = [
            [OnceLock::new(), OnceLock::new()],
            [OnceLock::new(), OnceLock::new()],
            [OnceLock::new(), OnceLock::new()],
        ];
        let builder = BUILDERS.get(self.distance as usize).ok_or_else(|| {
            TantivyError::InvalidArgument(format!(
                "Levenshtein distance of {} is not allowed. Choose a value less than 3",
                self.distance
            ))
        })?[self.transposition_cost_one as usize]
            .get_or_init(|| {
                LevenshteinAutomatonBuilder::new(self.distance, self.transposition_cost_one)
            });
        let value = self.term.value();
        let text = if value.typ() == Type::Json {
            if let Some(path_type) = value.json_path_type() {
                if path_type != Type::Str {
                    return Err(TantivyError::InvalidArgument(format!(
                        "The fuzzy term query requires a string path type for a json term. \
                         Found {path_type:?}"
                    )));
                }
            }
            std::str::from_utf8(self.term.serialized_value_bytes()).map_err(|_| {
                TantivyError::InvalidArgument(
                    "Failed to convert json term value bytes to utf8 string.".to_string(),
                )
            })?
        } else {
            value.as_str().ok_or_else(|| {
                TantivyError::InvalidArgument("The fuzzy term query requires a string term.".into())
            })?
        };
        let dfa = if self.prefix {
            builder.build_prefix_dfa(text)
        } else {
            builder.build_dfa(text)
        };
        // A JSON term is `path, JSON_END_OF_PATH, type, text`; tantivy walks
        // only the range of terms under that path (end byte included).
        let path = (value.typ() == Type::Json)
            .then(|| {
                let bytes = self.term.serialized_value_bytes();
                let end = bytes.iter().position(|&b| b == JSON_END_OF_PATH)?;
                Some(&bytes[..=end])
            })
            .flatten();
        Ok(Walker {
            field: self.term.field(),
            dfa: DfaWrapper(dfa),
            path: path.map(<[u8]>::to_vec),
        })
    }
}

/// One fuzzy query's automaton and the dictionary range it walks: the walk
/// `AutomatonWeight` does, keeping each matched term's key.
struct Walker {
    field: Field,
    dfa: DfaWrapper,
    // A JSON term's path, end byte included: only keys under it are walked.
    path: Option<Vec<u8>>,
}

impl Walker {
    fn walk(&self, reader: &SegmentReader) -> tantivy::Result<MatchedTerms> {
        let inverted_index = reader.inverted_index(self.field)?;
        let mut builder = inverted_index.terms().search(&self.dfa);
        if let Some(path) = &self.path {
            // The path ends with `JSON_END_OF_PATH` (0): the range ends at 1.
            let mut end = path.clone();
            *end.last_mut().expect("a JSON path ends with its end byte") += 1;
            builder = builder.ge(path).lt(&end);
        }
        let mut stream = builder.into_stream()?;
        let (mut infos, mut keys, mut ends) = (Vec::new(), Vec::new(), Vec::new());
        while stream.advance() {
            infos.push(stream.value().clone());
            keys.extend_from_slice(stream.key());
            ends.push(keys.len() as u32);
        }
        Ok(MatchedTerms {
            infos: infos.into(),
            keys: keys.into(),
            ends: ends.into(),
        })
    }
}

/// One walk's matched terms in dictionary order: each term's postings info
/// and its dictionary key.
pub(crate) struct MatchedTerms {
    infos: Box<[TermInfo]>,
    // Term `i`'s key is `keys[ends[i - 1]..ends[i]]` (from 0 for the first).
    keys: Box<[u8]>,
    ends: Box<[u32]>,
}

impl MatchedTerms {
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&[u8], &TermInfo)> {
        let starts = std::iter::once(0).chain(self.ends.iter().copied());
        starts
            .zip(self.ends.iter().copied())
            .map(|(start, end)| &self.keys[start as usize..end as usize])
            .zip(self.infos.iter())
    }

    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + std::mem::size_of_val(&*self.infos)
            + self.keys.len()
            + std::mem::size_of_val(&*self.ends)
    }
}

/// One query's cached walks, one per segment: the automaton is built on the
/// first cache miss only, so a warm query builds none.
pub(crate) struct TypoWalk {
    query: CachedFuzzyTermQuery,
    walker: OnceLock<tantivy::Result<Walker>>,
}

impl TypoWalk {
    pub(crate) fn new(query: CachedFuzzyTermQuery) -> Self {
        TypoWalk {
            query,
            walker: OnceLock::new(),
        }
    }

    /// The matched terms of this query on `reader`'s segment, from the cache
    /// when this (segment, term, distance, prefix) was walked before.
    pub(crate) fn matched_terms(
        &self,
        reader: &SegmentReader,
    ) -> tantivy::Result<Arc<MatchedTerms>> {
        let key = self.query.key(reader.segment_id());
        if let Some(terms) = cache().get(&key) {
            return Ok(terms);
        }
        let _timer = crate::query::diagnostics::PlanTimer::start("typo_walk");
        let walker = match self.walker.get_or_init(|| self.query.walker()) {
            Ok(walker) => walker,
            Err(error) => return Err(TantivyError::InvalidArgument(error.to_string())),
        };
        let terms = Arc::new(walker.walk(reader)?);
        #[cfg(test)]
        record_walk(&key);
        cache().insert(key, Arc::clone(&terms));
        Ok(terms)
    }
}

impl Query for CachedFuzzyTermQuery {
    fn weight(&self, _scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        if self.distance > 2 {
            // Reject at weight time, as FuzzyTermQuery does.
            self.walker()?;
        }
        Ok(Box::new(CachedFuzzyWeight {
            walk: TypoWalk::new(self.clone()),
            #[cfg(test)]
            builds: SCORER_BUILDS.with(|c| c.borrow().clone()),
        }))
    }
}

struct CachedFuzzyWeight {
    walk: TypoWalk,
    #[cfg(test)]
    builds: Option<ScorerBuilds>,
}

impl Weight for CachedFuzzyWeight {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        #[cfg(test)]
        if let Some(counts) = &self.builds {
            *counts
                .lock()
                .unwrap()
                .entry((
                    reader.segment_id(),
                    self.walk.query.term.serialized_value_bytes().to_vec(),
                ))
                .or_default() += 1;
        }
        let terms = self.walk.matched_terms(reader)?;
        let field: Field = self.walk.query.term.field();
        let inverted_index = reader.inverted_index(field)?;
        let mut docs = BitSet::with_max_value(reader.max_doc());
        for (_, term) in terms.iter() {
            let mut postings =
                inverted_index.read_block_postings_from_terminfo(term, IndexRecordOption::Basic)?;
            loop {
                let block = postings.docs();
                if block.is_empty() {
                    break;
                }
                for &doc in block {
                    docs.insert(doc);
                }
                postings.advance();
            }
        }
        Ok(Box::new(ConstScorer::new(BitSetDocSet::from(docs), boost)))
    }

    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        let mut scorer = self.scorer(reader, 1.0)?;
        if scorer.seek(doc) == doc {
            Ok(Explanation::new("AutomatonScorer", 1.0))
        } else {
            Err(TantivyError::InvalidArgument(
                "Document does not exist".to_string(),
            ))
        }
    }
}

struct DfaWrapper(DFA);

impl tantivy_fst::Automaton for DfaWrapper {
    type State = u32;

    fn start(&self) -> u32 {
        self.0.initial_state()
    }

    fn is_match(&self, state: &u32) -> bool {
        matches!(self.0.distance(*state), Distance::Exact(_))
    }

    fn can_match(&self, state: &u32) -> bool {
        *state != levenshtein_automata::SINK_STATE
    }

    fn accept(&self, state: &u32, byte: u8) -> u32 {
        self.0.transition(*state, byte)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WalkKey {
    segment: SegmentId,
    field: Field,
    typ: u8,
    term: Vec<u8>,
    distance: u8,
    transposition_cost_one: bool,
    prefix: bool,
}

impl WalkKey {
    fn bytes(&self, terms: &MatchedTerms) -> usize {
        std::mem::size_of::<Self>()
            + self.term.len()
            + terms.bytes()
            + std::mem::size_of::<Arc<MatchedTerms>>()
    }
}

#[derive(Default)]
struct WalkCache {
    inner: Mutex<WalkCacheInner>,
}

#[derive(Default)]
struct WalkCacheInner {
    entries: HashMap<WalkKey, Arc<MatchedTerms>>,
    // Insertion order: the oldest walks are evicted first.
    order: VecDeque<WalkKey>,
    bytes: usize,
}

impl WalkCache {
    fn get(&self, key: &WalkKey) -> Option<Arc<MatchedTerms>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.get(key).cloned()
    }

    fn insert(&self, key: WalkKey, terms: Arc<MatchedTerms>) {
        let size = key.bytes(&terms);
        if size > CACHE_BYTES {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.entries.contains_key(&key) {
            return;
        }
        while inner.bytes + size > CACHE_BYTES {
            let Some(oldest) = inner.order.pop_front() else {
                break;
            };
            if let Some(terms) = inner.entries.remove(&oldest) {
                inner.bytes -= oldest.bytes(&terms);
            }
        }
        inner.bytes += size;
        inner.order.push_back(key.clone());
        inner.entries.insert(key, terms);
    }
}

fn cache() -> &'static WalkCache {
    static CACHE: OnceLock<WalkCache> = OnceLock::new();
    CACHE.get_or_init(WalkCache::default)
}

#[cfg(test)]
fn walks() -> &'static Mutex<HashMap<SegmentId, Vec<Vec<u8>>>> {
    static WALKS: OnceLock<Mutex<HashMap<SegmentId, Vec<Vec<u8>>>>> = OnceLock::new();
    WALKS.get_or_init(Default::default)
}

#[cfg(test)]
fn record_walk(key: &WalkKey) {
    let mut key_bytes = key.term.clone();
    key_bytes.extend([
        key.distance,
        key.transposition_cost_one as u8,
        key.prefix as u8,
    ]);
    walks()
        .lock()
        .unwrap()
        .entry(key.segment)
        .or_default()
        .push(key_bytes);
}

/// Dictionary walks so far on these segments, one (segment, walk) entry per
/// walk (term bytes plus distance, transposition and prefix flags). Segment ids are
/// unique, so concurrently running tests do not see each other's walks.
#[cfg(test)]
pub(crate) fn walks_on(segments: &[SegmentId]) -> Vec<(SegmentId, Vec<u8>)> {
    let walks = walks().lock().unwrap();
    segments
        .iter()
        .flat_map(|segment| {
            walks
                .get(segment)
                .into_iter()
                .flatten()
                .map(move |walk| (*segment, walk.clone()))
        })
        .collect()
}
