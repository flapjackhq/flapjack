//! The record-size limit and its Algolia-shaped message. The HTTP handlers
//! check client records with it, and the write thread checks partial updates
//! once merged, so both answer with the same limit and the same words.

/// Maximum serialized JSON size for a single record, in bytes.
///
/// Defaults to Algolia's 100,000-byte record ceiling. Smaller plan-specific
/// limits remain configurable via `FLAPJACK_MAX_RECORD_BYTES`.
pub fn max_record_bytes() -> usize {
    std::env::var("FLAPJACK_MAX_RECORD_BYTES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(100_000)
}

/// "Record [at the position P [objectID=ID]] is too big size=S/M bytes...".
pub fn record_size_message(
    size: usize,
    max: usize,
    position: Option<usize>,
    object_id: Option<&str>,
) -> String {
    let record = match position {
        Some(position) => match object_id {
            Some(id) => format!("Record at the position {position} objectID={id}"),
            None => format!("Record at the position {position}"),
        },
        None => "Record".to_string(),
    };
    format!("{record} is too big size={size}/{max} bytes. Please have a look at https://www.algolia.com/doc/guides/sending-and-managing-data/prepare-your-data/in-depth/index-and-records-size-and-usage-limitations/#record-size-limits")
}
