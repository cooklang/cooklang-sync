//! How much one account may store.

/// 1 GiB.
const DEFAULT_BYTES: i64 = 1024 * 1024 * 1024;

/// A stored chunk is a file, which takes up space on the disk however short
/// it is. Without a minimum, a quota's worth of one-byte chunks would be a
/// billion files.
const MIN_CHUNK_BYTES: i64 = 1024;

/// The quota in bytes, or `None` if there is none. `SYNC_STORAGE_QUOTA_BYTES`
/// overrides the default; 0 turns the quota off.
pub(super) fn limit() -> Option<i64> {
    parse_limit(std::env::var("SYNC_STORAGE_QUOTA_BYTES").ok().as_deref())
}

fn parse_limit(value: Option<&str>) -> Option<i64> {
    match value.map(|v| v.trim().parse::<i64>()) {
        Some(Ok(0)) => None,
        Some(Ok(bytes)) if bytes > 0 => Some(bytes),
        // A typo must not lift the quota.
        _ => Some(DEFAULT_BYTES),
    }
}

/// What a chunk of this length counts for.
pub(super) fn charge(len: usize) -> i64 {
    i64::try_from(len).unwrap_or(i64::MAX).max(MIN_CHUNK_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_defaults_to_one_gib() {
        assert_eq!(parse_limit(None), Some(1_073_741_824));
        assert_eq!(parse_limit(Some("1GB")), Some(DEFAULT_BYTES));
        assert_eq!(parse_limit(Some("-5")), Some(DEFAULT_BYTES));
        assert_eq!(parse_limit(Some("2048")), Some(2048));
        assert_eq!(parse_limit(Some("0")), None);
    }

    #[test]
    fn short_chunks_count_for_the_minimum() {
        assert_eq!(charge(0), 1024);
        assert_eq!(charge(12), 1024);
        assert_eq!(charge(5000), 5000);
    }
}
