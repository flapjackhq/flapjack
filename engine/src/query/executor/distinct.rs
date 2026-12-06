//! Distinct grouping for `distinct: 1` with `attributeForDistinct`: the one
//! key reader, the exact group count over the whole match set, and the best
//! record of each group for the ranked collectors. `distinct: 2..` keeps
//! `apply_distinct` over the retained window.
//!
//! A record's key is read from the `_json_filter.<attribute>` columns of its
//! segment, never from the stored record:
//! - one string value: its bytes (inside a segment, its dictionary ordinal);
//! - one number: the integer, a float rounded to the nearest one, across
//!   segments its decimal text, so `"7"`, `7` and `7.2` are one group;
//! - a boolean: its text, so `true` and `"true"` are one group;
//! - no value, null, an object, or values in two or more columns or two or
//!   more values in one: the record is its own group, counted and returned
//!   (an array of one value keys as that value).
use super::QueryExecutor;
use std::collections::hash_map::DefaultHasher;
use std::collections::hash_map::Entry;
use std::collections::{BinaryHeap, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Arc;
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::columnar::{Cardinality, Column, StrColumn, TermOrdHit};
use tantivy::{DocId, Score, SegmentReader};

/// Bytes one request may hold for grouping: 4,194,304 keys in sorted hash
/// lists. Past it the count is a flagged upper bound, never an error.
pub(crate) const GROUP_BYTES_CAP: usize = 32 * 1024 * 1024;

#[cfg(any(test, feature = "test-support"))]
static TEST_CAPS: std::sync::Mutex<Vec<(String, usize)>> = std::sync::Mutex::new(Vec::new());

/// Caps requests grouping on `attribute` at `bytes` until the guard drops.
/// Keyed by attribute so concurrent tests on other attributes are unaffected.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn cap_for_test(attribute: &str, bytes: usize) -> impl Drop {
    struct Guard(String);
    impl Drop for Guard {
        fn drop(&mut self) {
            let mut caps = TEST_CAPS.lock().unwrap_or_else(|e| e.into_inner());
            caps.retain(|(attribute, _)| *attribute != self.0);
        }
    }
    TEST_CAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((attribute.to_string(), bytes));
    Guard(attribute.to_string())
}

fn request_cap(attribute: &str) -> usize {
    #[cfg(any(test, feature = "test-support"))]
    if let Some((_, bytes)) = TEST_CAPS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(capped, _)| capped == attribute)
    {
        return *bytes;
    }
    let _ = attribute;
    GROUP_BYTES_CAP
}

/// One request's grouping: the attribute's column path and the byte budget
/// its count and its ranked collectors share.
pub(crate) struct DistinctGroups {
    path: String,
    cap: usize,
    held: AtomicUsize,
    #[cfg(test)]
    peak: AtomicUsize,
    inexact: AtomicBool,
}

impl DistinctGroups {
    pub(crate) fn with_cap(attribute: &str, cap: usize) -> Arc<Self> {
        Arc::new(Self {
            path: format!("_json_filter.{attribute}"),
            cap,
            held: AtomicUsize::new(0),
            #[cfg(test)]
            peak: AtomicUsize::new(0),
            inexact: AtomicBool::new(false),
        })
    }

    /// False once the count passed the cap and is an upper bound.
    pub(crate) fn exhaustive(&self) -> bool {
        !self.inexact.load(AtomicOrdering::Relaxed)
    }

    fn mark_inexact(&self) {
        self.inexact.store(true, AtomicOrdering::Relaxed);
    }

    /// The most bytes held at once, for measurement.
    #[cfg(test)]
    pub(crate) fn peak_bytes(&self) -> usize {
        self.peak.load(AtomicOrdering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn held_bytes(&self) -> usize {
        self.held.load(AtomicOrdering::Relaxed)
    }

    fn charge(&self, bytes: usize) -> bool {
        match self
            .held
            .fetch_update(AtomicOrdering::Relaxed, AtomicOrdering::Relaxed, |held| {
                held.checked_add(bytes).filter(|total| *total <= self.cap)
            }) {
            Ok(_held) => {
                #[cfg(test)]
                self.peak.fetch_max(_held + bytes, AtomicOrdering::Relaxed);
                true
            }
            Err(_) => false,
        }
    }

    fn release(&self, bytes: usize) {
        self.held.fetch_sub(bytes, AtomicOrdering::Relaxed);
    }
}

impl QueryExecutor {
    /// The request's grouping when distinct resolves to exactly 1 and the
    /// index sets `attributeForDistinct`; any other request is ungrouped.
    pub(crate) fn distinct_groups(&self, distinct: Option<u32>) -> Option<Arc<DistinctGroups>> {
        let attribute = self.settings.as_ref()?.attribute_for_distinct.as_ref()?;
        (distinct == Some(1)).then(|| DistinctGroups::with_cap(attribute, request_cap(attribute)))
    }
}

/// A key inside one segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum LocalKey {
    /// A string's dictionary ordinal.
    Term(u64),
    Number(i64),
    /// A boolean whose text is not in the segment's dictionary.
    Bool(bool),
    /// A record without one key: a group of its own.
    Own(DocId),
}

/// The record's values in one column: none, one, or more than one.
enum Values<T> {
    None,
    One(T),
    Many,
}

fn values<T: PartialOrd + Copy + Send + Sync + std::fmt::Debug + 'static>(
    column: &Column<T>,
    doc: DocId,
) -> Values<T> {
    if column.get_cardinality() != Cardinality::Multivalued {
        return column.first(doc).map_or(Values::None, Values::One);
    }
    let mut all = column.values_for_doc(doc);
    match (all.next(), all.next()) {
        (None, _) => Values::None,
        (Some(value), None) => Values::One(value),
        _ => Values::Many,
    }
}

/// The key columns of one segment.
pub(crate) struct KeyReader {
    segment: u32,
    text: Option<StrColumn>,
    signed: Option<Column<i64>>,
    unsigned: Option<Column<u64>>,
    float: Option<Column<f64>>,
    boolean: Option<Column<bool>>,
    /// The ordinals of `"false"` and `"true"`, so a boolean in a segment
    /// holding that string keys as the string.
    boolean_terms: [Option<u64>; 2],
}

impl KeyReader {
    pub(crate) fn open(
        reader: &SegmentReader,
        segment: u32,
        groups: &DistinctGroups,
    ) -> tantivy::Result<Self> {
        let ff = reader.fast_fields();
        let path = groups.path.as_str();
        let text: Option<StrColumn> = ff.str(path)?;
        let boolean: Option<Column<bool>> = ff.column_opt(path)?;
        let mut boolean_terms = [None; 2];
        if let (Some(column), Some(_)) = (&text, &boolean) {
            for (value, slot) in boolean_terms.iter_mut().enumerate() {
                *slot = column.dictionary().term_ord(bool_text(value == 1))?;
            }
        }
        Ok(Self {
            segment,
            text,
            signed: ff.column_opt(path)?,
            unsigned: ff.column_opt(path)?,
            float: ff.column_opt(path)?,
            boolean,
            boolean_terms,
        })
    }

    /// The segment holds both string and number keys, so a string's
    /// ordinal and a number can name one group.
    fn mixed(&self) -> bool {
        self.text.is_some()
            && (self.signed.is_some() || self.unsigned.is_some() || self.float.is_some())
    }

    /// The record's key: its own group when it holds no value or more
    /// than one.
    pub(crate) fn read(&self, doc: DocId) -> LocalKey {
        let mut key = None;
        let mut found = 0;
        let mut note = |values: Values<LocalKey>| match values {
            Values::None => {}
            Values::One(value) => {
                found += 1;
                key = Some(value);
            }
            Values::Many => found += 2,
        };
        if let Some(column) = &self.text {
            note(map(values(column.ords(), doc), LocalKey::Term));
        }
        if let Some(column) = &self.signed {
            note(map(values(column, doc), LocalKey::Number));
        }
        if let Some(column) = &self.unsigned {
            note(map(values(column, doc), |value| {
                LocalKey::Number(i64::try_from(value).unwrap_or(i64::MAX))
            }));
        }
        if let Some(column) = &self.float {
            // `as` saturates out-of-range floats, as a named limit.
            note(map(values(column, doc), |value| {
                LocalKey::Number(value.round() as i64)
            }));
        }
        if let Some(column) = &self.boolean {
            note(map(values(column, doc), |value| {
                self.boolean_terms[usize::from(value)].map_or(LocalKey::Bool(value), LocalKey::Term)
            }));
        }
        match key {
            Some(key) if found == 1 => key,
            _ => LocalKey::Own(doc),
        }
    }

    /// The text of each key, in order: dictionary bytes for ordinals, the
    /// decimal text for numbers, `true` or `false` for booleans. Ordinals are
    /// decoded in one ordered pass. A record's own group gets bytes no key
    /// text has (0xFF is never in UTF-8): its segment and document.
    fn key_bytes(&self, keys: &[LocalKey]) -> tantivy::Result<Vec<Box<[u8]>>> {
        let mut bytes: Vec<Box<[u8]>> = keys
            .iter()
            .map(|key| match key {
                LocalKey::Number(value) => value.to_string().into_bytes().into(),
                LocalKey::Bool(value) => bool_text(*value).as_bytes().into(),
                LocalKey::Own(doc) => [0xFF]
                    .into_iter()
                    .chain(self.segment.to_be_bytes())
                    .chain(doc.to_be_bytes())
                    .collect(),
                LocalKey::Term(_) => Box::default(),
            })
            .collect();
        let mut ords: Vec<(u64, usize)> = keys
            .iter()
            .enumerate()
            .filter_map(|(index, key)| match key {
                LocalKey::Term(ord) => Some((*ord, index)),
                _ => None,
            })
            .collect();
        if ords.is_empty() {
            return Ok(bytes);
        }
        ords.sort_unstable();
        let column = self.text.as_ref().expect("a term key has a text column");
        let mut next = ords.iter();
        column
            .dictionary()
            .sorted_ords_to_term_cb(ords.iter().map(|(ord, _)| *ord), |term| {
                let (_, index) = next.next().expect("one callback per ordinal");
                bytes[*index] = term.into();
                Ok(())
            })?;
        Ok(bytes)
    }
}

fn map<T, U>(values: Values<T>, f: impl FnOnce(T) -> U) -> Values<U> {
    match values {
        Values::None => Values::None,
        Values::One(value) => Values::One(f(value)),
        Values::Many => Values::Many,
    }
}

fn bool_text(value: bool) -> &'static str {
    if value {
        "true"
    } else {
        "false"
    }
}

/// The integer whose decimal text `bytes` is exactly: `"007"`, `"-0"` and
/// `"+7"` are not one. Allocates nothing.
fn canonical_integer(bytes: &[u8]) -> Option<i64> {
    let digits = bytes.strip_prefix(b"-").unwrap_or(bytes);
    let canonical = match digits {
        [] => false,
        [b'0'] => digits.len() == bytes.len(),
        [b'0', ..] => false,
        _ => digits.iter().all(u8::is_ascii_digit),
    };
    if !canonical {
        return None;
    }
    // ASCII digits are UTF-8; `parse` refuses what overflows an i64.
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

/// Fixed-key 64-bit hash of a key's bytes, equal in every segment.
fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

fn hash_number(value: i64) -> u64 {
    use std::io::Write;
    let mut buffer = [0u8; 20];
    let mut cursor = std::io::Cursor::new(&mut buffer[..]);
    write!(cursor, "{value}").expect("an i64 fits 20 bytes");
    let len = cursor.position() as usize;
    hash_bytes(&buffer[..len])
}

/// Counts the groups of every matching record: per segment a bit per
/// dictionary term and a list of numbers, joined across segments by hash.
pub(crate) struct GroupCountCollector {
    groups: Arc<DistinctGroups>,
    segments: usize,
}

impl GroupCountCollector {
    pub(crate) fn new(groups: Arc<DistinctGroups>, segments: usize) -> Self {
        Self { groups, segments }
    }
}

/// `None` when grouping is off, for the executor's collector tuples.
pub(crate) fn group_count(
    groups: Option<&Arc<DistinctGroups>>,
    searcher: &tantivy::Searcher,
) -> Option<GroupCountCollector> {
    groups.map(|groups| {
        GroupCountCollector::new(Arc::clone(groups), searcher.segment_readers().len())
    })
}

/// One segment's groups: sorted, distinct key hashes, plus groups counted
/// without a hash (a lone segment, or past the cap).
pub(crate) struct SegmentGroups {
    hashes: Vec<u64>,
    counted: usize,
}

pub(crate) struct GroupCountSegment {
    keys: KeyReader,
    groups: Arc<DistinctGroups>,
    lone: bool,
    /// One bit per dictionary term; `None` when its bytes did not fit.
    terms: Option<Vec<u64>>,
    terms_bytes: usize,
    numbers: Vec<i64>,
    /// Sorted and no longer growing: later numbers not in it count one each.
    numbers_frozen: bool,
    numbers_bytes: usize,
    /// Booleans seen whose text is not in the dictionary: `false`, `true`.
    booleans: [bool; 2],
    /// Records counted one each: their own groups, and keys past the cap.
    overflow: usize,
}

impl GroupCountSegment {
    fn add_number(&mut self, value: i64) {
        if !self.numbers_frozen && self.numbers.len() == self.numbers.capacity() {
            self.numbers.sort_unstable();
            self.numbers.dedup();
            if self.numbers.len() * 2 > self.numbers.capacity() {
                // Double; when that passes the cap, grow by what still fits
                // (down to 1,024 slots) before freezing the list.
                let mut grow = self.numbers.capacity().max(1024);
                while !self.groups.charge(grow * 8) {
                    grow /= 2;
                    if grow < 1024 {
                        break;
                    }
                }
                if grow >= 1024 {
                    let target = self.numbers.capacity() + grow;
                    self.numbers.reserve_exact(target - self.numbers.len());
                    self.numbers_bytes += grow * 8;
                } else {
                    self.numbers_frozen = true;
                    self.groups.mark_inexact();
                }
            }
        }
        if self.numbers_frozen {
            if self.numbers.binary_search(&value).is_err() {
                self.overflow += 1;
            }
        } else {
            self.numbers.push(value);
        }
    }

    fn term_count(&self) -> usize {
        self.terms.as_ref().map_or(0, |bits| {
            bits.iter().map(|word| word.count_ones() as usize).sum()
        })
    }

    fn boolean_count(&self) -> usize {
        self.booleans.iter().filter(|seen| **seen).count()
    }

    /// `terms` counts the set term bits and the booleans seen.
    fn hashes(&mut self, terms: usize) -> tantivy::Result<Option<Vec<u64>>> {
        // Number hashes reuse the number list; term hashes need their own room.
        if !self.groups.charge(terms * 8) {
            self.groups.release(std::mem::take(&mut self.numbers_bytes));
            self.numbers = Vec::new();
            return Ok(None);
        }
        let mut hashes: Vec<u64> = std::mem::take(&mut self.numbers)
            .into_iter()
            .map(hash_number)
            .collect();
        hashes.reserve_exact(terms);
        for (value, seen) in self.booleans.iter().enumerate() {
            if *seen {
                hashes.push(hash_bytes(bool_text(value == 1).as_bytes()));
            }
        }
        if let (Some(bits), Some(column)) = (&self.terms, &self.keys.text) {
            // Looking up each ordinal binary-searches the block index; when a
            // quarter or more of the terms are set, one sequential pass over
            // the dictionary is cheaper.
            if terms.saturating_mul(4) >= column.num_terms() {
                let mut stream = column.dictionary().stream()?;
                while stream.advance() {
                    let ord = stream.term_ord();
                    if bits[(ord / 64) as usize] & (1 << (ord % 64)) != 0 {
                        hashes.push(hash_bytes(stream.key()));
                    }
                }
            } else {
                let ords = bits.iter().enumerate().flat_map(|(word_index, word)| {
                    let base = word_index as u64 * 64;
                    let mut word = *word;
                    std::iter::from_fn(move || {
                        (word != 0).then(|| {
                            let bit = word.trailing_zeros() as u64;
                            word &= word - 1;
                            base + bit
                        })
                    })
                });
                column.dictionary().sorted_ords_to_term_cb(ords, |term| {
                    hashes.push(hash_bytes(term));
                    Ok(())
                })?;
            }
        }
        hashes.sort_unstable();
        hashes.dedup();
        // The number list grew by doubling; it waits for the merge holding
        // only its values, so the next segments can use the spare room.
        hashes.shrink_to_fit();
        let charged = std::mem::take(&mut self.numbers_bytes) + terms * 8;
        self.groups
            .release(charged.saturating_sub(hashes.capacity() * 8));
        Ok(Some(hashes))
    }
}

impl SegmentCollector for GroupCountSegment {
    type Fruit = tantivy::Result<SegmentGroups>;

    fn collect(&mut self, doc: DocId, _score: Score) {
        match self.keys.read(doc) {
            LocalKey::Term(ord) => match &mut self.terms {
                Some(bits) => bits[(ord / 64) as usize] |= 1 << (ord % 64),
                None => self.overflow += 1,
            },
            LocalKey::Number(value) => self.add_number(value),
            LocalKey::Bool(value) => self.booleans[usize::from(value)] = true,
            LocalKey::Own(_) => self.overflow += 1,
        }
    }

    fn harvest(mut self) -> Self::Fruit {
        self.numbers.sort_unstable();
        self.numbers.dedup();
        let terms = self.term_count() + self.boolean_count();
        let local = terms + self.numbers.len() + self.overflow;
        // A lone segment without both kinds of key needs no hashes: its
        // ordinals and numbers can never name one group twice.
        let hashes = if self.lone && !self.keys.mixed() {
            None
        } else {
            let hashes = self.hashes(terms)?;
            if hashes.is_none() {
                self.groups.mark_inexact();
            }
            hashes
        };
        self.groups.release(self.terms_bytes);
        Ok(match hashes {
            Some(hashes) => SegmentGroups {
                hashes,
                counted: self.overflow,
            },
            None => SegmentGroups {
                hashes: Vec::new(),
                counted: local,
            },
        })
    }
}

impl Collector for GroupCountCollector {
    type Fruit = usize;
    type Child = GroupCountSegment;

    fn for_segment(&self, segment: u32, reader: &SegmentReader) -> tantivy::Result<Self::Child> {
        let keys = KeyReader::open(reader, segment, &self.groups)?;
        let words = keys
            .text
            .as_ref()
            .map_or(0, |column| column.num_terms().div_ceil(64));
        let terms_bytes = words * 8;
        let terms = if self.groups.charge(terms_bytes) {
            Some(vec![0u64; words])
        } else {
            self.groups.mark_inexact();
            None
        };
        Ok(GroupCountSegment {
            keys,
            groups: Arc::clone(&self.groups),
            lone: self.segments == 1,
            terms_bytes: if terms.is_some() { terms_bytes } else { 0 },
            terms,
            numbers: Vec::new(),
            numbers_frozen: false,
            numbers_bytes: 0,
            booleans: [false; 2],
            overflow: 0,
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    /// Counts the distinct hashes of all segments in one k-way merge.
    fn merge_fruits(&self, fruits: Vec<tantivy::Result<SegmentGroups>>) -> tantivy::Result<usize> {
        let mut total = 0;
        let mut lists = Vec::new();
        for fruit in fruits {
            let fruit = fruit?;
            total += fruit.counted;
            if !fruit.hashes.is_empty() {
                lists.push(fruit.hashes);
            }
        }
        let mut heads: BinaryHeap<std::cmp::Reverse<(u64, usize, usize)>> = lists
            .iter()
            .enumerate()
            .map(|(list, hashes)| std::cmp::Reverse((hashes[0], list, 0)))
            .collect();
        let mut last = None;
        while let Some(std::cmp::Reverse((hash, list, position))) = heads.pop() {
            if last != Some(hash) {
                total += 1;
                last = Some(hash);
            }
            if let Some(next) = lists[list].get(position + 1) {
                heads.push(std::cmp::Reverse((*next, list, position + 1)));
            }
        }
        Ok(total)
    }
}

/// The best `window` groups, each with its best hit (smaller is better).
///
/// Like tantivy's `TopNComputer`, hits are appended to a buffer, and the
/// buffer is compacted when it fills: each group keeps its best hit (one
/// hash lookup per hit), then a selection keeps the best `window` groups. A
/// hit dropped there loses to `window` other groups' hits, so it can never
/// come back. A stream of ever better hits (records written in rank order)
/// therefore costs a few comparisons and one lookup per hit.
pub(crate) struct GroupTop<K: Ord, G: Hash + Eq + Clone> {
    window: usize,
    arrivals: u64,
    /// The kept groups (the worst at `window - 1`), then later offers.
    buffer: Vec<(K, u64, G)>,
    /// The last compaction kept `window` groups: `buffer[window - 1]` is the
    /// worst kept hit, and no hit as bad can enter or improve a kept group.
    full: bool,
    best: HashMap<G, usize>,
    keep: Vec<bool>,
}

impl<K: Ord, G: Hash + Eq + Clone> GroupTop<K, G> {
    pub(crate) fn new(window: usize) -> Self {
        Self {
            window,
            arrivals: 0,
            buffer: Vec::new(),
            full: false,
            best: HashMap::new(),
            keep: Vec::new(),
        }
    }

    /// The worst kept hit once `window` groups are kept: a hit that does
    /// not beat it cannot be held whatever its group.
    pub(crate) fn threshold(&self) -> Option<&K> {
        self.full.then(|| &self.buffer[self.window - 1].0)
    }

    /// False when `hit` cannot be held whatever its group. Checked before
    /// the group key is read.
    pub(crate) fn admits(&self, hit: &K) -> bool {
        self.window > 0 && self.threshold().is_none_or(|worst| hit < worst)
    }

    pub(crate) fn offer(&mut self, group: G, hit: K) {
        if !self.admits(&hit) {
            return;
        }
        self.buffer.push((hit, self.arrivals, group));
        self.arrivals += 1;
        if self.buffer.len() >= self.window.saturating_mul(2).max(256) {
            self.compact();
        }
    }

    fn compact(&mut self) {
        let order = |a: &(K, u64, G), b: &(K, u64, G)| a.0.cmp(&b.0).then(a.1.cmp(&b.1));
        self.best.clear();
        for (index, entry) in self.buffer.iter().enumerate() {
            match self.best.entry(entry.2.clone()) {
                Entry::Vacant(slot) => {
                    slot.insert(index);
                }
                Entry::Occupied(mut slot) => {
                    if order(entry, &self.buffer[*slot.get()]).is_lt() {
                        slot.insert(index);
                    }
                }
            }
        }
        self.keep.clear();
        self.keep.resize(self.buffer.len(), false);
        for &index in self.best.values() {
            self.keep[index] = true;
        }
        let mut index = 0;
        let keep = &self.keep;
        self.buffer.retain(|_| {
            index += 1;
            keep[index - 1]
        });
        if self.buffer.len() >= self.window && self.window > 0 {
            // The window's worst lands at `window - 1`, the better ones before.
            self.buffer.select_nth_unstable_by(self.window - 1, order);
            self.buffer.truncate(self.window);
        }
        self.full = self.window > 0 && self.buffer.len() == self.window;
    }

    /// Best first.
    pub(crate) fn into_sorted_vec(mut self) -> Vec<(K, G)> {
        self.compact();
        self.buffer
            .sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        self.buffer
            .into_iter()
            .map(|(hit, _, group)| (hit, group))
            .collect()
    }

    /// The held hits, best first, without their groups.
    pub(crate) fn into_hits(self) -> Vec<K> {
        self.into_sorted_vec()
            .into_iter()
            .map(|(hit, _)| hit)
            .collect()
    }
}

/// In a segment holding both string and number keys, how a string that is
/// an integer's decimal text is found, so it keys as that number.
enum IntegerTerms {
    /// No string key read yet.
    Unread,
    /// Every such term by ordinal, charged before it was built.
    Map {
        terms: Vec<(u64, i64)>,
        bytes: usize,
    },
    /// The map passed the budget: each admitted hit's term is decoded, up
    /// to `PER_HIT_DECODES` per segment.
    PerHit { text: Vec<u8>, decodes: usize },
}

/// Most terms one segment decodes per request once its map is refused. A
/// decode reads its dictionary block from the start, 1-4 us, and when import
/// order matches sort order every hit is admitted: 20,000 keeps the worst
/// case near 80 ms per segment. Past it the segment's integer strings stay
/// strings, so `"123"` and `123` can split there, and the count is flagged
/// not exhaustive. The per-segment key table piece removes this path.
pub(crate) const PER_HIT_DECODES: usize = 20_000;

/// The key reader of a ranked collector's segment.
pub(crate) struct HitKeys {
    reader: KeyReader,
    groups: Arc<DistinctGroups>,
    integers: IntegerTerms,
}

impl HitKeys {
    pub(crate) fn open(
        reader: &SegmentReader,
        segment: u32,
        groups: &Arc<DistinctGroups>,
    ) -> tantivy::Result<Self> {
        Ok(Self {
            reader: KeyReader::open(reader, segment, groups)?,
            groups: Arc::clone(groups),
            integers: IntegerTerms::Unread,
        })
    }

    pub(crate) fn read(&mut self, doc: DocId) -> tantivy::Result<LocalKey> {
        let key = self.reader.read(doc);
        let LocalKey::Term(ord) = key else {
            return Ok(key);
        };
        if !self.reader.mixed() {
            return Ok(key);
        }
        if matches!(self.integers, IntegerTerms::Unread) {
            self.integers = self.integer_terms()?;
        }
        let value = match &mut self.integers {
            IntegerTerms::Map { terms, .. } => terms
                .binary_search_by_key(&ord, |(term, _)| *term)
                .ok()
                .map(|index| terms[index].1),
            IntegerTerms::PerHit { decodes, .. } if *decodes >= PER_HIT_DECODES => {
                // Its group may split from a number's: say so.
                self.groups.mark_inexact();
                None
            }
            IntegerTerms::PerHit { text, decodes } => {
                *decodes += 1;
                self.reader
                    .text
                    .as_ref()
                    .expect("a term key has a text column")
                    .dictionary()
                    .ord_to_term(ord, text)?;
                canonical_integer(text)
            }
            IntegerTerms::Unread => unreachable!("read above"),
        };
        Ok(value.map_or(key, LocalKey::Number))
    }

    /// The map of a mixed segment's integer terms. An integer's text starts
    /// with `-` or a digit, and those terms are one ordinal range: its length
    /// bounds the map, which is charged before it is built. When that does
    /// not fit, no map is built and each admitted hit's term is decoded.
    fn integer_terms(&self) -> tantivy::Result<IntegerTerms> {
        const ENTRY: usize = std::mem::size_of::<(u64, i64)>();
        let dictionary = self
            .reader
            .text
            .as_ref()
            .expect("a term key has a text column")
            .dictionary();
        let terms = dictionary.num_terms() as u64;
        let ord = |key: &[u8]| -> std::io::Result<u64> {
            Ok(match dictionary.term_ord_or_next(key)? {
                TermOrdHit::Exact(ord) | TermOrdHit::Next(ord) => ord.min(terms),
            })
        };
        let room = (ord(b":")? - ord(b"-")?) as usize;
        let bytes = room * ENTRY;
        if !self.groups.charge(bytes) {
            return Ok(IntegerTerms::PerHit {
                text: Vec::new(),
                decodes: 0,
            });
        }
        let mut terms = Vec::with_capacity(room);
        let mut stream = dictionary.range().ge(b"-").lt(b":").into_stream()?;
        while stream.advance() {
            if let Some(value) = canonical_integer(stream.key()) {
                terms.push((stream.term_ord(), value));
            }
        }
        Ok(IntegerTerms::Map { terms, bytes })
    }

    /// Terms decoded one by one so far, once the map was refused.
    #[cfg(test)]
    pub(crate) fn decodes(&self) -> usize {
        match self.integers {
            IntegerTerms::PerHit { decodes, .. } => decodes,
            _ => 0,
        }
    }

    /// The held groups, best first, each with its key text for the merge.
    pub(crate) fn harvest<K: Ord>(
        &self,
        top: GroupTop<K, LocalKey>,
    ) -> tantivy::Result<Vec<(K, Box<[u8]>)>> {
        let held = top.into_sorted_vec();
        let local: Vec<_> = held.iter().map(|(_, group)| *group).collect();
        let texts = self.reader.key_bytes(&local)?;
        Ok(held
            .into_iter()
            .zip(texts)
            .map(|((hit, _), text)| (hit, text))
            .collect())
    }
}

impl Drop for HitKeys {
    fn drop(&mut self) {
        if let IntegerTerms::Map { bytes, .. } = self.integers {
            self.groups.release(bytes);
        }
    }
}

#[cfg(test)]
#[path = "distinct_tests.rs"]
mod tests;
