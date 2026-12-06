//! The one-word marker and the segment stamp: integer terms in `_json_exact`.
//!
//! Only strings reach the search fields (`document::split_by_type` drops
//! numbers and booleans), so no customer value can produce an integer term
//! there; neither key needs a name check. The writer is
//! `document::add_tag_object`; the one-word search path reads these keys.
use tantivy::index::SegmentId;
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocSet, SegmentReader, Term, TERMINATED};

/// Format number written as the stamp's value. It names the marker's hash
/// function and coverage together: changing `marker_hash`, or which leaves get
/// a marker, must change this number so that old segments read as unstamped.
pub(crate) const TAG_FORMAT: i64 = 1;
/// Stamp key: every record written by a stamping writer holds this integer.
pub(crate) const STAMP_KEY: &str = "\u{2}tags";
/// Marker object: `{ALONE_KEY: {<leaf path>: marker_hash(token)}}` for each
/// leaf whose text is exactly one `simple` token.
pub(crate) const ALONE_KEY: &str = "\u{2}alone";

/// FNV-1a 64 over the token's UTF-8 bytes, with the top two bits cleared.
///
/// Clearing them keeps the value a non-negative i64 below 2^62, whose
/// serialized form (sign bit flipped) starts with a byte in 0x80..=0xBF: a
/// UTF-8 continuation byte, so no text automaton over a JSON key can accept a
/// marker or stamp term. Tied to `TAG_FORMAT`.
pub(crate) fn marker_hash(token: &str) -> i64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let hash = token.bytes().fold(OFFSET, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(PRIME)
    });
    (hash & 0x3FFF_FFFF_FFFF_FFFF) as i64
}

/// The JSON term for `segments`, each one dictionary path segment as stored
/// (literal dots, backslashes and nested U+0001 separators preserved).
fn json_term(field: Field, segments: &[&str]) -> Term {
    let escaped: Vec<String> = segments
        .iter()
        .map(|segment| segment.replace('\\', "\\\\").replace('.', "\\."))
        .collect();
    Term::from_field_json_path(field, &escaped.join("."), false)
}

fn stamp_term(exact_field: Field) -> Term {
    let mut term = json_term(exact_field, &[STAMP_KEY]);
    term.append_type_and_fast_value(TAG_FORMAT);
    term
}

/// Dictionary key of the stamp term.
pub(crate) fn stamp_key(exact_field: Field) -> Vec<u8> {
    stamp_term(exact_field).serialized_value_bytes().to_vec()
}

/// Dictionary key of the marker for `token` alone on searchable `path`.
pub(crate) fn marker_key(exact_field: Field, path: &str, token: &str) -> Vec<u8> {
    let mut term = json_term(exact_field, &[ALONE_KEY, path]);
    term.append_type_and_fast_value(marker_hash(token));
    term.serialized_value_bytes().to_vec()
}

/// Answers for segments with deleted records, by segment and deleted count:
/// a segment's live set changes only when that count grows. Bounded: cleared
/// when full, since an answer is cheap to rebuild once.
static LIVE_STAMPS: once_cell::sync::Lazy<
    std::sync::Mutex<std::collections::HashMap<(SegmentId, u32), bool>>,
> = once_cell::sync::Lazy::new(Default::default);
const LIVE_STAMPS_CAPACITY: usize = 4096;

/// A segment is stamped when every live record in it holds the stamp. A
/// merge with a live unstamped record therefore reads as unstamped; deleted
/// records do not count, so re-saving old records is enough.
pub(crate) fn segment_is_stamped(
    reader: &SegmentReader,
    exact_field: Field,
) -> tantivy::Result<bool> {
    let max_doc = reader.max_doc();
    if max_doc == 0 {
        return Ok(true);
    }
    let index = reader.inverted_index(exact_field)?;
    let Some(info) = index.terms().get(stamp_key(exact_field))? else {
        return Ok(reader.num_docs() == 0);
    };
    // Every record holds it, or no record is deleted: the count decides.
    if info.doc_freq == max_doc || reader.num_deleted_docs() == 0 {
        return Ok(info.doc_freq == max_doc);
    }
    if info.doc_freq < reader.num_docs() {
        return Ok(false);
    }
    let key = (reader.segment_id(), reader.num_deleted_docs());
    if let Some(&stamped) = LIVE_STAMPS.lock().unwrap().get(&key) {
        return Ok(stamped);
    }
    let mut live_stamped = 0u32;
    if let Some(mut postings) =
        index.read_postings(&stamp_term(exact_field), IndexRecordOption::Basic)?
    {
        let mut doc = postings.doc();
        while doc != TERMINATED {
            live_stamped += u32::from(!reader.is_deleted(doc));
            doc = postings.advance();
        }
    }
    let stamped = live_stamped == reader.num_docs();
    let mut cache = LIVE_STAMPS.lock().unwrap();
    if cache.len() >= LIVE_STAMPS_CAPACITY {
        cache.clear();
    }
    cache.insert(key, stamped);
    Ok(stamped)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Known answers for the named hash. A failure here means the function
    /// changed: change `TAG_FORMAT` with it and update both numbers together.
    #[test]
    fn marker_hash_is_fnv1a_64_without_its_top_two_bits_for_format_one() {
        assert_eq!(TAG_FORMAT, 1);
        let fnv = [
            ("", 0xcbf2_9ce4_8422_2325u64),
            ("a", 0xaf63_dc4c_8601_ec8c),
            ("foobar", 0x8594_4171_f739_67e8),
        ];
        for (token, full) in fnv {
            assert_eq!(
                marker_hash(token),
                (full & 0x3FFF_FFFF_FFFF_FFFF) as i64,
                "{token:?}"
            );
        }
        assert_eq!(marker_hash("anchor"), 0x29a0_fa84_c0ac_fd94);
        for token in ["", "a", "anchor", "東京", "żółw"] {
            let hash = marker_hash(token);
            assert!((0..1i64 << 62).contains(&hash));
            // Serialized i64 flips the sign bit: a continuation byte leads.
            let lead = ((hash as u64) ^ (1 << 63)) >> 56;
            assert!((0x80..=0xBF).contains(&lead), "{token:?} lead {lead:#x}");
        }
    }
}
