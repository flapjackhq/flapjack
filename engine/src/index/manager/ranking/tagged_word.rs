//! Searches of plain words ranked from posting lists instead of stored text.
//!
//! A routed query is 1 to 32 plain words. Once per query per segment, each
//! word gets one `u32` tag per record, built from the very lists the parser's
//! clauses for that word would read: a non-zero tag is the word's match, and
//! the fast ranker takes the word's typo tier, best attribute, exact word and
//! one-word attribute from it. Proximity comes from the positions of the
//! word's exact or prefix lists (`tagged_proximity`). No text column is
//! opened and no score is computed.
//!
//! The route (`route`) decides once per executed query, before the parse;
//! any condition it names keeps today's path for that execution.
use super::criteria::{max_allowed_typos_for_term_len, typo_distance_strict};
use super::{GlobalRankingPlan, RankingColumnsCache};
use crate::index::tag_budget::{BudgetCharge, FanOutSlot};
use crate::index::tag_terms;
use crate::query::typo_terms::{CachedFuzzyTermQuery, TypoWalk};
use crate::types::TagExecution;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tantivy::index::SegmentId;
use tantivy::postings::TermInfo;
use tantivy::query::{EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, InvertedIndexReader, Score, Searcher, SegmentReader, TERMINATED};

/// The parser's clauses for one word, as data. Built by the parser from the
/// values its own clause builder uses.
#[derive(Debug, Clone)]
pub(crate) struct WordSpec {
    /// The parser's token.
    pub word: String,
    pub prefix: bool,
    /// A prefix word of one or two letters.
    pub short: bool,
    pub search_field: Field,
    pub exact_field: Field,
    /// Searchable path and the parser's typo distance on it.
    pub paths: Vec<(String, u8)>,
    pub min1: usize,
    pub min2: usize,
}

#[cfg(test)]
impl WordSpec {
    /// A spec on unused fields, for budget tests that never read a segment.
    pub(crate) fn for_tests(word: &str) -> Self {
        let field = Field::from_field_id(0);
        WordSpec {
            word: word.into(),
            prefix: true,
            short: false,
            search_field: field,
            exact_field: field,
            paths: Vec::new(),
            min1: 4,
            min2: 8,
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Makes the next `TagState::plan` on this thread fail, as a read would.
    pub(crate) static FAIL_PLAN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct TagConfig {
    /// Paths on which an exact word counts for the exact criterion.
    pub exact_eligible: u64,
    /// Read the "attribute is exactly this word" marker.
    pub alone: bool,
}

// Tag layout, fixed width whatever the attribute count: three bytes hold
// 255 minus the lowest path index with a zero-typo, one-typo and two-typo
// match (0 = none), then flags.
const EXACT_ELIGIBLE: u32 = 1 << 25;
const ALONE_ELIGIBLE: u32 = 1 << 26;
const MATCHED: u32 = 1 << 27;

/// Bytes charged per list-map entry, besides its key: the map slot, the
/// term info and the tag bits.
pub(crate) const LIST_ENTRY_BYTES: u64 = 130;

#[inline]
pub(crate) fn merge(a: u32, b: u32) -> u32 {
    let field = |shift: u32| ((a >> shift) & 0xFF).max((b >> shift) & 0xFF) << shift;
    field(0) | field(8) | field(16) | ((a | b) & 0xFF00_0000)
}

fn contribution(
    distance: usize,
    exact_word: bool,
    allowed: usize,
    inv: u32,
    eligible: bool,
) -> u32 {
    let mut tag = MATCHED;
    match distance {
        0 => {
            tag |= inv;
            if exact_word && eligible {
                tag |= EXACT_ELIGIBLE;
            }
        }
        1 if allowed >= 1 => tag |= inv << 8,
        2 if allowed >= 2 => tag |= inv << 16,
        _ => {}
    }
    tag
}

pub(crate) struct TagText {
    pub typo: u8,
    pub attribute: u32,
    pub exact: u8,
}

/// Rank a single word directly from its tag, without aggregation or positions.
#[inline]
pub(crate) fn text_from_tag(plan: &GlobalRankingPlan, tag: u32) -> TagText {
    let (zero, one, two) = (tag & 0xFF, (tag >> 8) & 0xFF, (tag >> 16) & 0xFF);
    let typo = if zero != 0 {
        0
    } else if one != 0 {
        1
    } else if two != 0 {
        2
    } else {
        3
    };
    let any = if plan.attribute_criteria_computed_by_min_proximity {
        zero
    } else {
        zero.max(one).max(two)
    };
    TagText {
        typo,
        attribute: tag_attribute(plan, any),
        exact: tag_exact(
            tag,
            plan.prefix_eligible.first().copied().unwrap_or(false),
            &plan.exact_on_single_word_query,
        ),
    }
}

#[inline]
fn tag_exact(tag: u32, prefix: bool, mode: &str) -> u8 {
    if mode == "none" || !prefix {
        return 0;
    }
    let is_exact = if mode == "attribute" {
        tag & ALONE_ELIGIBLE != 0
    } else {
        tag & EXACT_ELIGIBLE != 0
    };
    u8::from(!is_exact && tag & 0xFF != 0)
}

#[inline]
fn tag_attribute(plan: &GlobalRankingPlan, any: u32) -> u32 {
    if !plan.attribute_criterion_enabled {
        0
    } else if any == 0 {
        u32::MAX
    } else {
        plan.attribute_configs
            .get((255 - any) as usize)
            .copied()
            .flatten()
            .map(|(rank, _)| rank as u32)
            .unwrap_or(u32::MAX)
    }
}

/// The best typo tier and attribute that a record matching every word can
/// get from `text_from_tag(s)`, from the tag bits of each word's planned
/// lists in a segment (label lists included, which only loosens it): the
/// typo tier is the worst word's, each at its best list's tier, and the
/// attribute the best any list names. Third: every record whose words all
/// match at typo 0 is not exact (1), because a prefix word has no list
/// carrying the flag that `tag_exact` needs.
pub(crate) fn text_floor(plan: &GlobalRankingPlan, words: &[Vec<u32>]) -> (u32, u32, bool) {
    let tier = |bits: u32| (0..3).find(|t| (bits >> (8 * t)) & 0xFF != 0).unwrap_or(3);
    let typo = words
        .iter()
        .map(|lists| lists.iter().map(|&bits| tier(bits)).min().unwrap_or(3))
        .max()
        .unwrap_or(0);
    let attribute = words
        .iter()
        .flatten()
        .map(|&bits| {
            let any = if plan.attribute_criteria_computed_by_min_proximity {
                bits & 0xFF
            } else {
                (bits & 0xFF)
                    .max((bits >> 8) & 0xFF)
                    .max((bits >> 16) & 0xFF)
            };
            tag_attribute(plan, any)
        })
        .min()
        .unwrap_or(u32::MAX);
    let mode = if words.len() > 1 {
        "word"
    } else {
        plan.exact_on_single_word_query.as_str()
    };
    let flag = if mode == "attribute" {
        ALONE_ELIGIBLE
    } else {
        EXACT_ELIGIBLE
    };
    let inexact = mode != "none"
        && words.iter().enumerate().any(|(i, lists)| {
            plan.prefix_eligible.get(i).copied().unwrap_or(false)
                && lists.iter().all(|&bits| bits & flag == 0)
        });
    (typo, attribute, inexact)
}

/// Aggregate each word's typo tier, best attribute and prefix exactness.
/// Proximity is separate because it needs positions.
pub(crate) fn text_from_tags(plan: &GlobalRankingPlan, tags: &[u32]) -> TagText {
    let several = tags.len() > 1;
    // Several words: exactness is per word ("word"), whatever the setting.
    let mode = if several {
        "word"
    } else {
        plan.exact_on_single_word_query.as_str()
    };
    let (mut typo, mut any, mut exact) = (0u8, 0u32, 0u8);
    for (i, &tag) in tags.iter().enumerate() {
        let (zero, one, two) = (tag & 0xFF, (tag >> 8) & 0xFF, (tag >> 16) & 0xFF);
        let word_typo = if zero != 0 {
            0
        } else if one != 0 {
            1
        } else if two != 0 {
            2
        } else {
            3
        };
        typo = typo.max(word_typo);
        // Under min-proximity one word counts exact and prefix matches only;
        // several words under it keep today's path (R33).
        any = any.max(if plan.attribute_criteria_computed_by_min_proximity {
            zero
        } else {
            zero.max(one).max(two)
        });
        let prefix = plan.prefix_eligible.get(i).copied().unwrap_or(false);
        exact |= tag_exact(tag, prefix, mode);
    }
    let attribute = tag_attribute(plan, any);
    TagText {
        typo,
        attribute,
        exact,
    }
}

pub(crate) enum SegmentTags {
    Dense(Vec<u32>),
    Sparse(Vec<(DocId, u32)>),
}

impl SegmentTags {
    #[inline]
    pub(crate) fn get(&self, doc: DocId) -> u32 {
        match self {
            SegmentTags::Dense(tags) => tags[doc as usize],
            SegmentTags::Sparse(pairs) => pairs
                .binary_search_by_key(&doc, |pair| pair.0)
                .map(|at| pairs[at].1)
                .unwrap_or(0),
        }
    }

    fn matched_estimate(&self) -> u32 {
        match self {
            SegmentTags::Dense(tags) => tags.len() as u32,
            SegmentTags::Sparse(pairs) => pairs.len() as u32,
        }
    }
}

/// Immutable two-letter posting lists, owned by the existing segment-rank
/// cache. The build prunes dictionary branches after two characters.
#[derive(Default)]
pub(super) struct ShortPrefixes {
    lists: HashMap<Vec<u8>, Vec<(Vec<u8>, TermInfo)>>,
    pub(super) visited: u64,
    pub(super) bytes: usize,
}

impl ShortPrefixes {
    pub(super) fn build(
        reader: &SegmentReader,
        budget: &crate::MemoryObserver,
    ) -> tantivy::Result<Option<Self>> {
        let field = reader.schema().get_field("_json_search")?;
        let inverted = reader.inverted_index(field)?;
        let mut stream = inverted.terms().search(TwoLetters).into_stream()?;
        let mut catalog = Self::default();
        let mut admitted = 0;
        while stream.advance() {
            catalog.visited += 1;
            let key = stream.key();
            let Some(end) = key.iter().rposition(|byte| *byte == 0) else {
                continue;
            };
            let token = &key[end + 1..];
            let Some(text) = token
                .strip_prefix(b"s")
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
            else {
                continue;
            };
            let mut chars = text.chars();
            let (Some(first), Some(_), None) = (chars.next(), chars.next(), chars.next()) else {
                continue;
            };
            let prefix = &key[..end + 2 + first.len_utf8()];
            // Charge keys, list/map capacity slack and TermInfo before growth.
            let bytes = catalog
                .bytes
                .saturating_add(2 * (key.len() + prefix.len() + 128));
            if bytes > admitted {
                // Reserve in chunks, not one allocator-epoch read per entry.
                admitted = bytes.saturating_add(64 * 1024);
                if !budget.admits(admitted) {
                    tracing::warn!(segment = %reader.segment_id().uuid_string(),
                        requested_bytes = admitted,
                        "short-prefix catalog memory refused; scanning until segment is merged");
                    return Ok(None);
                }
            }
            catalog.bytes = bytes;
            catalog
                .lists
                .entry(prefix.to_vec())
                .or_default()
                .push((key.to_vec(), stream.value().clone()));
        }
        Ok(Some(catalog))
    }
}

/// Match `<json path>\0s<two Unicode characters>`. A third character kills
/// the branch, so longer tokens are never streamed through the builder.
struct TwoLetters;

#[derive(Clone, Copy)]
enum PrefixState {
    Path,
    Type,
    Text(u8, u8), // characters started, UTF-8 continuation bytes left
    Dead,
}

impl tantivy_fst::Automaton for TwoLetters {
    type State = PrefixState;

    fn start(&self) -> PrefixState {
        PrefixState::Path
    }
    fn is_match(&self, state: &PrefixState) -> bool {
        matches!(state, PrefixState::Text(2, 0))
    }
    fn can_match(&self, state: &PrefixState) -> bool {
        !matches!(state, PrefixState::Dead)
    }
    fn accept(&self, state: &PrefixState, byte: u8) -> PrefixState {
        use PrefixState::*;
        match (*state, byte) {
            (Path, 0) => Type,
            (Path, _) => Path,
            (Type, b's') => Text(0, 0),
            (Text(n, left), 0x80..=0xbf) if left > 0 => Text(n, left - 1),
            (Text(n, 0), byte) if n < 2 => match byte {
                0..=0x7f => Text(n + 1, 0),
                0xc2..=0xdf => Text(n + 1, 1),
                0xe0..=0xef => Text(n + 1, 2),
                0xf0..=0xf4 => Text(n + 1, 3),
                _ => Dead,
            },
            _ => Dead,
        }
    }
}

/// Per-execution counters, returned as the search's tag report.
#[derive(Default)]
pub(crate) struct TagCounters {
    #[cfg(test)]
    multiword_records: AtomicU64,
    #[cfg(test)]
    boolean_wrappers: AtomicU64,
    /// Segment tag builds.
    builds: AtomicU64,
    /// Requests served by an earlier build of the same query.
    reuses: AtomicU64,
    dense: AtomicU64,
    sparse: AtomicU64,
    /// Tag bytes built.
    bytes: AtomicU64,
    /// Bytes the planned list maps held, every segment together.
    list_maps: AtomicU64,
    /// List entries the matching lists hold, every segment together.
    matching: AtomicU64,
    /// One record's positions read from one list, for proximity.
    position_reads: AtomicU64,
    #[cfg(test)]
    dictionary_terms: Arc<AtomicU64>,
    #[cfg(test)]
    dictionary_scan_terms: AtomicU64,
}

/// One segment's planned reads: every dictionary read done, layout fixed.
struct SegmentPlan {
    /// (on the search field, list, tag bits, label only), in reading order.
    lists: Vec<(bool, TermInfo, u32, bool)>,
    dense: bool,
    matching: u64,
}

/// A list whose positions are the word's positions on one path: the tokens
/// equal to the word, or starting with it when it is a prefix. Typo matches
/// carry no position for today's ranker (`find_term_positions`), so no typo
/// list is one.
#[derive(Clone)]
pub(crate) struct PositionList {
    pub path: usize,
    pub on_search: bool,
    pub info: TermInfo,
}

#[derive(Default)]
struct SegmentCell {
    plan: Option<SegmentPlan>,
    tags: Option<Arc<SegmentTags>>,
    positions: Arc<Vec<PositionList>>,
}

pub(crate) struct TagState {
    pub spec: WordSpec,
    config: TagConfig,
    prefix_cache: Option<Arc<RankingColumnsCache>>,
    cells: OnceLock<HashMap<SegmentId, Mutex<SegmentCell>>>,
    counters: TagCounters,
    // Released when the state is dropped: the query, its scorers and the
    // ranker hold the state, so memory and charge leave together.
    charge: Mutex<Option<BudgetCharge>>,
    _slot: Mutex<Option<FanOutSlot>>,
}

impl std::fmt::Debug for TagState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TagState({:?})", self.spec)
    }
}

/// Applies one list's tag bits to every record of the list.
fn read_list(
    index: &InvertedIndexReader,
    info: &TermInfo,
    mut each: impl FnMut(DocId),
) -> tantivy::Result<u64> {
    let mut block = index.read_block_postings_from_terminfo(info, IndexRecordOption::Basic)?;
    let mut read = 0u64;
    loop {
        let docs = block.docs();
        if docs.is_empty() {
            return Ok(read);
        }
        read += docs.len() as u64;
        for &doc in docs {
            each(doc);
        }
        block.advance();
    }
}

struct Reads {
    // (on the search field, dictionary key) -> list, tag bits, label-only
    lists: HashMap<(bool, Vec<u8>), (TermInfo, u32, bool)>,
    key_bytes: u64,
    #[cfg(test)]
    visits: Arc<AtomicU64>,
}

impl Reads {
    fn add(&mut self, on_search: bool, key: Vec<u8>, info: TermInfo, bits: u32, label_only: bool) {
        let len = key.len() as u64;
        let mut inserted = false;
        self.lists
            .entry((on_search, key))
            .and_modify(|entry| {
                entry.1 = merge(entry.1, bits);
                entry.2 &= label_only;
            })
            .or_insert_with(|| {
                inserted = true;
                (info, bits, label_only)
            });
        if inserted {
            self.key_bytes += len;
        }
    }

    fn get(
        &mut self,
        index: &InvertedIndexReader,
        on_search: bool,
        key: Vec<u8>,
        bits: u32,
        label_only: bool,
    ) -> tantivy::Result<Option<TermInfo>> {
        #[cfg(test)]
        self.visits.fetch_add(1, Ordering::Relaxed);
        let info = index.terms().get(&key)?;
        if let Some(info) = &info {
            self.add(on_search, key, info.clone(), bits, label_only);
        }
        Ok(info)
    }

    /// Bytes the map held at its largest.
    fn bytes(&self) -> u64 {
        self.lists.len() as u64 * LIST_ENTRY_BYTES + self.key_bytes
    }
}

impl TagState {
    #[cfg(test)]
    pub(crate) fn note_multiword_record(&self) {
        self.counters
            .multiword_records
            .fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn note_boolean_wrapper(&self) {
        self.counters
            .boolean_wrappers
            .fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn multiword_work(&self) -> (u64, u64) {
        (
            self.counters.multiword_records.load(Ordering::Relaxed),
            self.counters.boolean_wrappers.load(Ordering::Relaxed),
        )
    }
    pub(crate) fn new(spec: WordSpec, config: TagConfig) -> Self {
        TagState {
            spec,
            config,
            prefix_cache: None,
            cells: OnceLock::new(),
            counters: TagCounters::default(),
            charge: Mutex::new(None),
            _slot: Mutex::new(None),
        }
    }

    pub(crate) fn with_prefix_cache(mut self, cache: Option<Arc<RankingColumnsCache>>) -> Self {
        self.prefix_cache = cache;
        self
    }

    pub(crate) fn hold(&self, charge: Option<BudgetCharge>, slot: Option<FanOutSlot>) {
        *self.charge.lock().unwrap() = charge;
        *self._slot.lock().unwrap() = slot;
    }

    /// Replaces the held charge; the old one is released first.
    pub(crate) fn replace_charge(&self, charge: Option<BudgetCharge>) {
        let mut held = self.charge.lock().unwrap();
        *held = None;
        *held = charge;
    }

    /// Sets the held charge to `bytes` without waiting: shrinking always
    /// succeeds, growing succeeds only if the budget has room now.
    pub(crate) fn resize_charge(&self, bytes: u64) -> bool {
        self.charge
            .lock()
            .unwrap()
            .as_mut()
            .is_none_or(|charge| charge.resize(bytes))
    }

    /// Entries of the word's matching lists in every segment, once planned.
    pub(crate) fn matching(&self) -> u64 {
        self.counters.matching.load(Ordering::Relaxed)
    }

    pub(crate) fn note_position_reads(&self, reads: u64) {
        self.counters
            .position_reads
            .fetch_add(reads, Ordering::Relaxed);
    }

    /// This word's part of the execution's report.
    pub(crate) fn report(&self) -> TagExecution {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        TagExecution {
            routed: true,
            words: 1,
            builds: load(&self.counters.builds),
            reuses: load(&self.counters.reuses),
            dense: load(&self.counters.dense),
            sparse: load(&self.counters.sparse),
            bytes: load(&self.counters.bytes),
            list_map_bytes: load(&self.counters.list_maps),
            position_reads: load(&self.counters.position_reads),
            ..Default::default()
        }
    }

    /// The segment's position lists, one or more per path the word can be
    /// found on by an exact or prefix token. Planned with the tags.
    pub(crate) fn positions(
        &self,
        reader: &SegmentReader,
    ) -> tantivy::Result<Arc<Vec<PositionList>>> {
        let cell = self
            .cells
            .get()
            .and_then(|cells| cells.get(&reader.segment_id()))
            .ok_or_else(|| {
                tantivy::TantivyError::InvalidArgument("tagged word segment was not planned".into())
            })?;
        Ok(Arc::clone(&cell.lock().unwrap().positions))
    }

    /// The segment's planned lists (on the search field, list, tag bits,
    /// label only), matching lists first: what its tags are built from.
    /// `None` once they are built.
    pub(crate) fn planned_lists(
        &self,
        reader: &SegmentReader,
    ) -> Option<Vec<(bool, TermInfo, u32, bool)>> {
        let cell = self.cells.get()?.get(&reader.segment_id())?;
        let cell = cell.lock().unwrap();
        cell.plan.as_ref().map(|plan| plan.lists.clone())
    }

    /// Once planned: some segment holds an exact or prefix list of the word.
    pub(crate) fn has_positions(&self) -> bool {
        self.cells.get().is_some_and(|cells| {
            cells
                .values()
                .any(|cell| !cell.lock().unwrap().positions.is_empty())
        })
    }

    /// Every segment's dictionary reads, before any posting is read: fixes
    /// each segment's layout. Returns the bytes the tags and the planned
    /// list maps will hold at most.
    pub(crate) fn plan(&self, searcher: &Searcher) -> tantivy::Result<u64> {
        #[cfg(test)]
        if FAIL_PLAN.with(std::cell::Cell::get) {
            return Err(tantivy::TantivyError::InternalError(
                "planned failure".into(),
            ));
        }
        let mut cells = HashMap::new();
        let (mut bytes, mut list_maps, mut matching) = (0u64, 0u64, 0u64);
        // Per path, the parser's whole-word typo clause on the exact field
        // (`build_term_query`): the same query, so the same cached walk.
        let walks: Vec<Option<TypoWalk>> = self
            .spec
            .paths
            .iter()
            .map(|(path, distance)| {
                (*distance > 0).then(|| {
                    let mut term =
                        tantivy::Term::from_field_json_path(self.spec.exact_field, "", false);
                    term.set_bytes(&path_base(path));
                    term.append_bytes(self.spec.word.as_bytes());
                    TypoWalk::new(CachedFuzzyTermQuery::new(term, *distance, true))
                })
            })
            .collect();
        for reader in searcher.segment_readers() {
            let (plan, positions, tag_bytes, map_bytes) = self.plan_segment(reader, &walks)?;
            bytes = bytes.saturating_add(tag_bytes).saturating_add(map_bytes);
            list_maps = list_maps.saturating_add(map_bytes);
            matching = matching.saturating_add(plan.matching);
            cells.insert(
                reader.segment_id(),
                Mutex::new(SegmentCell {
                    plan: Some(plan),
                    tags: None,
                    positions: Arc::new(positions),
                }),
            );
        }
        let _ = self.cells.set(cells);
        self.counters.list_maps.store(list_maps, Ordering::Relaxed);
        self.counters.matching.store(matching, Ordering::Relaxed);
        Ok(bytes)
    }

    /// The segment's tags: built on first request, shared by the scorer and
    /// the ranker afterwards.
    pub(crate) fn segment(&self, reader: &SegmentReader) -> tantivy::Result<Arc<SegmentTags>> {
        let cell = self
            .cells
            .get()
            .and_then(|cells| cells.get(&reader.segment_id()))
            .ok_or_else(|| {
                tantivy::TantivyError::InvalidArgument("tagged word segment was not planned".into())
            })?;
        let mut cell = cell.lock().unwrap();
        if let Some(tags) = &cell.tags {
            self.counters.reuses.fetch_add(1, Ordering::Relaxed);
            return Ok(Arc::clone(tags));
        }
        let plan = cell.plan.take().ok_or_else(|| {
            tantivy::TantivyError::InvalidArgument("tagged word plan already consumed".into())
        })?;
        let tags = Arc::new(self.build(reader, plan)?);
        self.counters.builds.fetch_add(1, Ordering::Relaxed);
        cell.tags = Some(Arc::clone(&tags));
        Ok(tags)
    }

    /// One segment's plan, its position lists, its tag bytes and its
    /// list-map bytes.
    fn plan_segment(
        &self,
        reader: &SegmentReader,
        walks: &[Option<TypoWalk>],
    ) -> tantivy::Result<(SegmentPlan, Vec<PositionList>, u64, u64)> {
        let spec = &self.spec;
        let config = self.config;
        let search = reader.inverted_index(spec.search_field)?;
        let exact = reader.inverted_index(spec.exact_field)?;
        let word = spec.word.as_str();
        let word_chars = word.chars().count();
        let prefixes = (spec.short && word_chars == 1)
            .then(|| {
                self.prefix_cache
                    .as_ref()
                    .and_then(|cache| cache.short_prefixes(reader.segment_id()))
            })
            .flatten();
        let allowed = max_allowed_typos_for_term_len(word_chars, spec.min1, spec.min2);
        let mut reads = Reads {
            lists: HashMap::new(),
            key_bytes: 0,
            #[cfg(test)]
            visits: Arc::clone(&self.counters.dictionary_terms),
        };
        let mut positions = Vec::new();
        for (i, (path, distance)) in spec.paths.iter().enumerate() {
            let eligible = i < 64 && (config.exact_eligible >> i) & 1 == 1;
            let inv = 255 - i as u32;
            let base = path_base(path);
            let key = |token: &str| {
                let mut key = base.clone();
                key.extend_from_slice(token.as_bytes());
                key
            };
            // A prefix word's tokens are its n-gram list on the search field
            // (n-grams keep their token's position); a whole word's are its
            // list on the exact field. Both fields share one base tokenizer.
            let mut position = |on_search: bool, info: Option<TermInfo>| {
                if let Some(info) = info {
                    positions.push(PositionList {
                        path: i,
                        on_search,
                        info,
                    });
                }
            };
            // The label of a whole indexed token: the ranker's own distance.
            let whole = |token: &str| {
                contribution(
                    typo_distance_strict(word, token, spec.prefix),
                    token == word,
                    allowed,
                    inv,
                    eligible,
                )
            };
            let starts = contribution(0, false, allowed, inv, eligible);
            let exact_word = contribution(0, true, allowed, inv, eligible);

            if spec.short {
                // Two letters: the word is its own indexed prefix. One letter:
                // the one-letter token plus every two-letter prefix under it.
                position(true, reads.get(&search, true, key(word), starts, false)?);
                if word_chars == 1 {
                    if let Some(prefixes) = &prefixes {
                        if let Some(lists) = prefixes.lists.get(&key(word)) {
                            for (key, info) in lists {
                                reads.add(true, key.clone(), info.clone(), starts, false);
                                position(true, Some(info.clone()));
                            }
                        }
                    } else {
                        // Preparation has not supplied this segment's catalog:
                        // preserve today's dictionary range, including Unicode.
                        let from = key(word);
                        let mut to = from.clone();
                        to.push(0xFF);
                        let mut stream = search.terms().range().ge(&from).lt(&to).into_stream()?;
                        while stream.advance() {
                            #[cfg(test)]
                            self.counters
                                .dictionary_scan_terms
                                .fetch_add(1, Ordering::Relaxed);
                            #[cfg(test)]
                            self.counters
                                .dictionary_terms
                                .fetch_add(1, Ordering::Relaxed);
                            let token = &stream.key()[base.len()..];
                            if std::str::from_utf8(token).is_ok_and(|t| t.chars().count() == 2) {
                                reads.add(
                                    true,
                                    stream.key().to_vec(),
                                    stream.value().clone(),
                                    starts,
                                    false,
                                );
                                position(true, Some(stream.value().clone()));
                            }
                        }
                    }
                }
                reads.get(&exact, false, key(word), exact_word, true)?;
            } else if spec.prefix {
                position(true, reads.get(&search, true, key(word), starts, false)?);
                if *distance > 0 {
                    walk(reader, &walks[i], &base, &mut reads, &whole)?;
                    // The clause that drops the word's first letter.
                    let stripped =
                        &word[word.char_indices().nth(1).map(|(at, _)| at).unwrap_or(1)..];
                    if word.len() >= 4 && stripped.len() >= 3 {
                        // Every token in that list is the stripped word plus
                        // more letters; the ranker compares the word with the
                        // token's first letters, so the label depends only on
                        // the next letter. One list carries the general label;
                        // the few next letters that do better get their own.
                        let general = typo_distance_strict(word, &format!("{stripped}\u{1}"), true);
                        reads.get(
                            &search,
                            true,
                            key(stripped),
                            contribution(general, false, allowed, inv, eligible),
                            false,
                        )?;
                        let mut seen = HashSet::new();
                        for letter in word.chars().filter(|c| seen.insert(*c)) {
                            let candidate = format!("{stripped}{letter}");
                            let label = typo_distance_strict(word, &candidate, true);
                            if label < general {
                                reads.get(
                                    &search,
                                    true,
                                    key(&candidate),
                                    contribution(label, false, allowed, inv, eligible),
                                    false,
                                )?;
                            }
                        }
                    }
                } else {
                    reads.get(&exact, false, key(word), exact_word, true)?;
                }
            } else {
                position(
                    false,
                    reads.get(&exact, false, key(word), whole(word), false)?,
                );
                if *distance > 0 {
                    walk(reader, &walks[i], &base, &mut reads, &whole)?;
                }
            }
            if config.alone && spec.prefix && eligible {
                let marker = tag_terms::marker_key(spec.exact_field, path, word);
                reads.get(&exact, false, marker, ALONE_ELIGIBLE, true)?;
            }
        }

        let map_bytes = reads.bytes();
        let max_doc = reader.max_doc() as u64;
        let (mut matching, mut labels) = (0u64, 0u64);
        for (info, _, label_only) in reads.lists.values() {
            if *label_only {
                labels += u64::from(info.doc_freq);
            } else {
                matching += u64::from(info.doc_freq);
            }
        }
        let mut ordered: Vec<_> = reads.lists.into_iter().collect();
        // Matching lists first; label-only lists never add a record.
        ordered.sort_by_key(|((on_search, _), (info, _, label_only))| {
            (*label_only, *on_search, info.postings_range.start)
        });
        let dense = matching * 16 >= max_doc;
        // Dense: one tag per record. Sparse: the unsorted pairs and their
        // folded copy coexist, plus the label pairs.
        let tag_bytes = if dense {
            4 * max_doc
        } else {
            16 * matching + 8 * labels
        };
        let lists = ordered
            .into_iter()
            .map(|((on_search, _), (info, bits, label_only))| (on_search, info, bits, label_only))
            .collect();
        Ok((
            SegmentPlan {
                lists,
                dense,
                matching,
            },
            positions,
            tag_bytes,
            map_bytes,
        ))
    }

    fn build(&self, reader: &SegmentReader, plan: SegmentPlan) -> tantivy::Result<SegmentTags> {
        let search = reader.inverted_index(self.spec.search_field)?;
        let exact = reader.inverted_index(self.spec.exact_field)?;
        let max_doc = reader.max_doc() as usize;
        let tags = if plan.dense {
            let mut tags = vec![0u32; max_doc];
            for (on_search, info, bits, label_only) in plan.lists {
                let index = if on_search { &search } else { &exact };
                let flags = bits & 0xFF00_0000;
                let low = bits & 0x00FF_FFFF;
                let shift = (low.trailing_zeros().min(23) / 8) * 8;
                let value = (low >> shift) & 0xFF;
                let one_tier = low == value << shift;
                if label_only {
                    read_list(index, &info, |doc| {
                        let slot = &mut tags[doc as usize];
                        if *slot != 0 {
                            *slot = merge(*slot, bits);
                        }
                    })?;
                } else if one_tier {
                    // The usual list: one tier byte and flags.
                    read_list(index, &info, |doc| {
                        let slot = &mut tags[doc as usize];
                        let tag = *slot;
                        let raised = (tag & !(0xFF << shift)) | (value << shift);
                        *slot = (if value > (tag >> shift) & 0xFF {
                            raised
                        } else {
                            tag
                        }) | flags;
                    })?;
                } else {
                    read_list(index, &info, |doc| {
                        let slot = &mut tags[doc as usize];
                        *slot = merge(*slot, bits);
                    })?;
                }
            }
            self.counters.dense.fetch_add(1, Ordering::Relaxed);
            self.counters
                .bytes
                .fetch_add(4 * max_doc as u64, Ordering::Relaxed);
            SegmentTags::Dense(tags)
        } else {
            let mut pairs: Vec<(DocId, u32)> = Vec::with_capacity(plan.matching as usize);
            let mut labels: Vec<(DocId, u32)> = Vec::new();
            for (on_search, info, bits, label_only) in plan.lists {
                let index = if on_search { &search } else { &exact };
                let into = if label_only { &mut labels } else { &mut pairs };
                read_list(index, &info, |doc| into.push((doc, bits)))?;
            }
            pairs.sort_unstable_by_key(|pair| pair.0);
            let mut folded: Vec<(DocId, u32)> = Vec::with_capacity(pairs.len());
            for (doc, bits) in pairs {
                match folded.last_mut() {
                    Some(last) if last.0 == doc => last.1 = merge(last.1, bits),
                    _ => folded.push((doc, bits)),
                }
            }
            for (doc, bits) in labels {
                if let Ok(at) = folded.binary_search_by_key(&doc, |pair| pair.0) {
                    folded[at].1 = merge(folded[at].1, bits);
                }
            }
            folded.shrink_to_fit();
            self.counters.sparse.fetch_add(1, Ordering::Relaxed);
            self.counters
                .bytes
                .fetch_add(8 * folded.len() as u64, Ordering::Relaxed);
            SegmentTags::Sparse(folded)
        };
        Ok(tags)
    }
}

/// Dictionary keys of string tokens under a JSON path start with this.
fn path_base(path: &str) -> Vec<u8> {
    format!("{path}\0s").into_bytes()
}

/// The whole-word typo clause: every term under the path that the parser's
/// automaton accepts, each labelled with the ranker's distance. The walk is
/// the parser's own cached one, so a repeated word walks no dictionary.
fn walk(
    reader: &SegmentReader,
    walk: &Option<TypoWalk>,
    base: &[u8],
    reads: &mut Reads,
    whole: &dyn Fn(&str) -> u32,
) -> tantivy::Result<()> {
    let Some(walk) = walk else {
        return Ok(());
    };
    for (key, info) in walk.matched_terms(reader)?.iter() {
        // The parser's walk spans every value type under the path; a
        // non-string term never matches a word, and labels read text.
        let Some(token) = key.strip_prefix(base) else {
            continue;
        };
        reads.add(
            false,
            key.to_vec(),
            info.clone(),
            whole(&String::from_utf8_lossy(token)),
            false,
        );
    }
    Ok(())
}

/// One word's clause as a scorer over records with a non-zero tag.
#[derive(Debug, Clone)]
pub(crate) struct TaggedWordQuery {
    pub state: Arc<TagState>,
}

impl Query for TaggedWordQuery {
    fn weight(&self, _enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(TaggedWeight {
            state: Arc::clone(&self.state),
        }))
    }
}

struct TaggedWeight {
    state: Arc<TagState>,
}

impl Weight for TaggedWeight {
    fn scorer(&self, reader: &SegmentReader, _boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let tags = self.state.segment(reader)?;
        let mut scorer = TagScorer {
            tags,
            doc: 0,
            at: 0,
        };
        scorer.doc = scorer.from(0);
        Ok(Box::new(scorer))
    }

    fn explain(&self, _reader: &SegmentReader, _doc: DocId) -> tantivy::Result<Explanation> {
        Ok(Explanation::new("tagged word", 1.0))
    }
}

struct TagScorer {
    tags: Arc<SegmentTags>,
    doc: DocId,
    at: usize,
}

impl TagScorer {
    /// The first matching record at or after `target`.
    fn from(&mut self, target: DocId) -> DocId {
        match self.tags.as_ref() {
            SegmentTags::Dense(tags) => {
                let start = (target as usize).min(tags.len());
                tags[start..]
                    .iter()
                    .position(|tag| *tag != 0)
                    .map(|offset| (start + offset) as DocId)
                    .unwrap_or(TERMINATED)
            }
            SegmentTags::Sparse(pairs) => {
                self.at += pairs[self.at..].partition_point(|pair| pair.0 < target);
                pairs.get(self.at).map(|pair| pair.0).unwrap_or(TERMINATED)
            }
        }
    }
}

impl DocSet for TagScorer {
    fn advance(&mut self) -> DocId {
        if self.doc != TERMINATED {
            self.doc = self.from(self.doc + 1);
        }
        self.doc
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc < target {
            self.doc = self.from(target);
        }
        self.doc
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.tags.matched_estimate()
    }
}

impl Scorer for TagScorer {
    // A routed query computes no score (D4): every match scores the same.
    fn score(&mut self) -> Score {
        1.0
    }
}

#[cfg(test)]
#[path = "short_prefix_tests.rs"]
mod short_prefix_tests;
