//! How much one account may store. There is no limit unless one is set, but
//! what accounts store is counted all the same (see the `accounts` table).

const MIB: i64 = 1024 * 1024;

/// The limits accounts are to get. Until then `migrate-chunks` reports who is
/// over them.
pub(crate) const PLANNED_CHUNK_BYTES: i64 = 10 * 1024 * MIB;
pub(crate) const PLANNED_RECORD_BYTES: i64 = 200 * MIB;

/// A stored chunk is a file, which takes up space on the disk however short
/// it is. Without a minimum, a quota's worth of one-byte chunks would be a
/// billion files.
const MIN_CHUNK_BYTES: i64 = 1024;

/// How many bytes of chunks an account may store, or `None` if there is no
/// limit. Set with `SYNC_STORAGE_QUOTA_BYTES`; 0 is no limit either.
pub(crate) fn chunk_limit() -> Option<i64> {
    limit("SYNC_STORAGE_QUOTA_BYTES", PLANNED_CHUNK_BYTES)
}

/// How many bytes of file records an account may have in the database. Set
/// with `SYNC_RECORDS_QUOTA_BYTES`.
pub(crate) fn record_limit() -> Option<i64> {
    limit("SYNC_RECORDS_QUOTA_BYTES", PLANNED_RECORD_BYTES)
}

fn limit(variable: &str, planned: i64) -> Option<i64> {
    parse_limit(std::env::var(variable).ok().as_deref(), planned)
}

fn parse_limit(value: Option<&str>, planned: i64) -> Option<i64> {
    match value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::parse::<i64>)
    {
        None | Some(Ok(0)) => None,
        Some(Ok(bytes)) if bytes > 0 => Some(bytes),
        // Someone wants a limit; a typo must not lift it.
        _ => Some(planned),
    }
}

/// What a chunk of this length counts for.
pub(crate) fn charge(len: u64) -> i64 {
    i64::try_from(len).unwrap_or(i64::MAX).max(MIN_CHUNK_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_is_only_a_limit_if_one_is_set() {
        assert_eq!(parse_limit(None, 7), None);
        assert_eq!(parse_limit(Some(""), 7), None);
        assert_eq!(parse_limit(Some("1GB"), 7), Some(7));
        assert_eq!(parse_limit(Some("-5"), 7), Some(7));
        assert_eq!(parse_limit(Some("2048"), 7), Some(2048));
        assert_eq!(parse_limit(Some("0"), 7), None);
    }

    #[test]
    fn short_chunks_count_for_the_minimum() {
        assert_eq!(charge(0), 1024);
        assert_eq!(charge(12), 1024);
        assert_eq!(charge(5000), 5000);
    }
}
