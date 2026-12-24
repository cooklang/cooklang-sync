use std::borrow::Cow;
use std::env;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use rocket::form::{self, FromFormField, ValueField};
use rocket::request::FromParam;
use sha2::{Digest, Sha256};

/// Maximum accepted length of a chunk id. Clients send truncated hex SHA-256
/// digests, so anything longer than a full digest is never legitimate.
pub const MAX_CHUNK_ID_LEN: usize = 64;

const TEXT_ID_LEN: usize = 10;
const BINARY_ID_LEN: usize = 32;

/// A _probably_ unique chunk ID.
///
/// A `ChunkId` can only be constructed from a validated string (see
/// [`ChunkId::parse`]): either empty (the "empty chunk" marker) or 1..=64
/// ASCII alphanumeric characters. This guarantees that
/// [`ChunkId::relative_path`] (which [`ChunkId::file_path`] builds on) can
/// never escape the upload directory.
#[derive(UriDisplayPath, PartialEq, Debug, Clone)]
pub struct ChunkId<'a>(Cow<'a, str>);

/// A present chunk referenced by a commit gets its mtime bumped once it is
/// older than this, so GC's `min_age` (which must stay well above this) counts
/// from the last reference.
pub const REFERENCE_REFRESH: Duration = Duration::from_secs(60 * 60);

/// Bumps the mtime of `path` to now if `meta` says it is older than
/// [`REFERENCE_REFRESH`]. Returns false (and logs) if the refresh was needed
/// but failed, e.g. because the file vanished or is not owned by this user.
pub(crate) fn refresh_mtime(path: &Path, meta: &std::fs::Metadata) -> bool {
    let stale = meta
        .modified()
        .ok()
        .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
        .is_some_and(|age| age > REFERENCE_REFRESH);
    if !stale {
        return true;
    }

    // Opened for writing without truncation; only the mtime changes.
    let result = std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(SystemTime::now()));
    if let Err(e) = result {
        rocket::warn!("could not refresh mtime of {}: {e}", path.display());
        return false;
    }
    true
}

/// Returns true if `id` is an acceptable chunk id.
pub fn is_valid_chunk_id(id: &str) -> bool {
    id.len() <= MAX_CHUNK_ID_LEN && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

impl<'a> ChunkId<'a> {
    /// Validates `id` and wraps it into a `ChunkId`.
    pub fn parse(id: &'a str) -> Option<Self> {
        is_valid_chunk_id(id).then_some(ChunkId(Cow::Borrowed(id)))
    }

    /// Returns the path of this chunk relative to the upload directory.
    pub fn relative_path(&self) -> PathBuf {
        let id_str = self.id();

        // Defense in depth: construction already guarantees this.
        assert!(is_valid_chunk_id(id_str), "invalid chunk id");

        let relative = if id_str.len() < 2 {
            Path::new("null").join(id_str)
        } else {
            Path::new(&id_str[0..1]).join(&id_str[1..2]).join(id_str)
        };

        // Defense in depth: the relative part must only consist of plain
        // components so that joining it can never leave the upload dir.
        assert!(
            relative
                .components()
                .all(|c| matches!(c, Component::Normal(_))),
            "chunk path escapes upload dir"
        );

        relative
    }

    /// Returns the path to the chunk in `upload/` corresponding to this ID.
    pub fn file_path(&self) -> PathBuf {
        let root = env::var("UPLOAD_DIR").unwrap_or(String::from("./upload"));
        Path::new(&root).join(self.relative_path())
    }

    pub fn id(&self) -> &str {
        self.0.as_ref()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether `content` is what this id names: ids are the first digits of
    /// the content's SHA-256, 10 for a line of text and 32 for a piece of a
    /// binary file. Every client since 0.2.0 makes them this way. No other
    /// length is accepted: a shorter id is easy to match with any content.
    pub fn matches(&self, content: &[u8]) -> bool {
        use std::fmt::Write;

        let id = self.id();
        if id.len() != TEXT_ID_LEN && id.len() != BINARY_ID_LEN {
            return false;
        }

        let mut hex = String::with_capacity(MAX_CHUNK_ID_LEN);
        for byte in Sha256::digest(content).iter() {
            let _ = write!(hex, "{byte:02x}");
        }
        hex.starts_with(id)
    }

    /// Returns whether the chunk is already stored on the server.
    ///
    /// A present chunk that is older than [`REFERENCE_REFRESH`] has its mtime
    /// bumped, because this is called when a commit references the chunk and
    /// garbage collection treats recently touched chunks as in use. A chunk
    /// whose mtime cannot be refreshed is reported missing, so the client
    /// re-uploads it (which rewrites it with a fresh mtime); the commit itself
    /// never fails because of this.
    pub fn is_present(&self) -> bool {
        if self.is_empty() {
            return true;
        }

        let path = self.file_path();
        match std::fs::metadata(&path) {
            Ok(meta) => refresh_mtime(&path, &meta),
            Err(_) => false,
        }
    }
}

/// Returns an instance of `ChunkId` if the path segment is a valid ID.
/// Otherwise returns the invalid ID as the `Err` value.
impl<'a> FromParam<'a> for ChunkId<'a> {
    type Error = &'a str;

    fn from_param(param: &'a str) -> Result<Self, Self::Error> {
        ChunkId::parse(param).ok_or(param)
    }
}

#[rocket::async_trait]
impl<'v> FromFormField<'v> for ChunkId<'v> {
    fn from_value(field: ValueField<'v>) -> form::Result<'v, Self> {
        ChunkId::parse(field.value)
            .ok_or_else(|| form::Error::validation("invalid chunk id").into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_hex_ids() {
        assert!(ChunkId::parse("").is_some());
        assert!(ChunkId::parse("a").is_some());
        assert!(ChunkId::parse("0123abcdef").is_some());
        assert!(ChunkId::parse(&"f".repeat(64)).is_some());
    }

    #[test]
    fn rejects_traversal_and_junk() {
        for bad in [
            "..",
            "../x",
            "../../etc/passwd",
            "/etc/passwd",
            "/abs/path/OUTSIDE.txt",
            "a/b",
            "a\\b",
            ".",
            "ab.c",
            "ab c",
            "ab\0c",
            "ä",
        ] {
            assert!(ChunkId::parse(bad).is_none(), "accepted {bad:?}");
        }
        assert!(ChunkId::parse(&"a".repeat(65)).is_none());
    }

    #[test]
    fn file_path_stays_under_root() {
        let id = ChunkId::parse("abcdef").unwrap();
        let p = id.file_path();
        assert!(p.ends_with("a/b/abcdef"));
        let short = ChunkId::parse("z").unwrap();
        assert!(short.file_path().ends_with("null/z"));
    }

    #[test]
    fn relative_path_is_independent_of_upload_dir() {
        assert_eq!(
            ChunkId::parse("abcdef").unwrap().relative_path(),
            Path::new("a").join("b").join("abcdef")
        );
        assert_eq!(
            ChunkId::parse("z").unwrap().relative_path(),
            Path::new("null").join("z")
        );
    }

    fn set_age(path: &Path, age: Duration) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    fn mtime(path: &Path) -> SystemTime {
        std::fs::metadata(path).unwrap().modified().unwrap()
    }

    #[test]
    fn refresh_mtime_bumps_old_files_and_keeps_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk");
        std::fs::write(&path, "content").unwrap();
        set_age(&path, Duration::from_secs(2 * 60 * 60));

        assert!(refresh_mtime(&path, &std::fs::metadata(&path).unwrap()));

        let age = SystemTime::now().duration_since(mtime(&path)).unwrap();
        assert!(age < Duration::from_secs(60), "age is {age:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "content");
    }

    #[test]
    fn refresh_mtime_leaves_recent_files_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk");
        std::fs::write(&path, "content").unwrap();
        set_age(&path, Duration::from_secs(10 * 60));
        let before = mtime(&path);

        assert!(refresh_mtime(&path, &std::fs::metadata(&path).unwrap()));

        assert_eq!(mtime(&path), before);
    }

    #[test]
    fn refresh_mtime_reports_failure_when_file_vanished() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunk");
        std::fs::write(&path, "content").unwrap();
        set_age(&path, Duration::from_secs(2 * 60 * 60));
        let meta = std::fs::metadata(&path).unwrap();
        std::fs::remove_file(&path).unwrap();

        assert!(!refresh_mtime(&path, &meta));
    }

    #[test]
    fn matches_only_a_digest_prefix_of_a_known_length() {
        // SHA-256("abc"), FIPS 180-2 test vector.
        let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let id = |len: usize| ChunkId::parse(&digest[..len]).unwrap();

        assert!(id(10).matches(b"abc"));
        assert!(id(32).matches(b"abc"));
        assert!(!id(10).matches(b"abd"));
        assert!(!id(32).matches(b"abd"));
        for len in [0, 1, 9, 11, 31, 33, 64] {
            assert!(!id(len).matches(b"abc"), "accepted {len} digits");
        }
        assert!(!ChunkId::parse("BA7816BF8F").unwrap().matches(b"abc"));
    }

    #[test]
    fn from_param_validates() {
        assert!(ChunkId::from_param("abc123").is_ok());
        assert!(ChunkId::from_param("..").is_err());
    }
}
