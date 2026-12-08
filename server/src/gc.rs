//! Garbage collection of chunk files.
//!
//! A chunk is needed only while a live file record references it: the latest
//! record for its `(user_id, path)` that is not a delete. Everything else in
//! the upload dir that is a chunk file and older than `min_age` is deleted.
//! `min_age` protects uploads whose commit has not landed yet: clients upload
//! chunks first and commit right after.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::chunk_id::ChunkId;
use crate::metadata::db::for_each_live_chunk_ids;
pub use crate::metadata::db::DbConnection;

/// Chunks younger than this are never deleted by default.
pub const DEFAULT_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone)]
pub struct GcOptions {
    pub upload_dir: PathBuf,
    pub min_age: Duration,
    pub dry_run: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GcReport {
    /// Chunk files seen.
    pub scanned: u64,
    /// Chunk files a live record references.
    pub kept_live: u64,
    /// Unreferenced chunk files newer than `min_age`.
    pub kept_young: u64,
    /// Entries at chunk positions that are not chunk files (non-chunk files,
    /// symlinks, directories below the walked depth); never touched.
    /// Non-chunk directories at the top two levels are walked, not counted.
    pub skipped_unknown: u64,
    /// Chunk files deleted (or that would be, in a dry run).
    pub deleted: u64,
    pub bytes_freed: u64,
    /// Ids of the deleted chunks, sorted.
    pub deleted_ids: Vec<String>,
    /// Per-file I/O errors; the run carries on past them.
    pub errors: Vec<String>,
}

#[derive(Debug)]
pub enum GcError {
    Db(diesel::result::Error),
    Io(PathBuf, io::Error),
}

impl fmt::Display for GcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GcError::Db(e) => write!(f, "database error: {e}"),
            GcError::Io(path, e) => write!(f, "{}: {e}", path.display()),
        }
    }
}

impl std::error::Error for GcError {}

impl From<diesel::result::Error> for GcError {
    fn from(e: diesel::result::Error) -> Self {
        GcError::Db(e)
    }
}

fn live_set(conn: &mut DbConnection) -> Result<HashSet<String>, GcError> {
    let mut live = HashSet::new();
    for_each_live_chunk_ids(conn, |ids| {
        live.extend(
            ids.split(',')
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
        );
    })?;
    Ok(live)
}

/// A file without a readable mtime, or one from the future, counts as young.
fn is_young(meta: &fs::Metadata, now: SystemTime, min_age: Duration) -> bool {
    meta.modified()
        .ok()
        .and_then(|mtime| now.duration_since(mtime).ok())
        .is_none_or(|age| age < min_age)
}

struct Candidate {
    id: String,
    path: PathBuf,
    len: u64,
}

struct Scan<'a> {
    root: &'a Path,
    live: &'a HashSet<String>,
    min_age: Duration,
    now: SystemTime,
    report: GcReport,
    candidates: Vec<Candidate>,
}

impl Scan<'_> {
    /// Chunks live at `<c0>/<c1>/<id>` or `null/<id>`, so only two
    /// directory levels are walked.
    fn walk(&mut self, rel_dir: &Path, depth: usize) -> io::Result<()> {
        for entry in fs::read_dir(self.root.join(rel_dir))? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    self.error(rel_dir, e);
                    continue;
                }
            };
            let rel = rel_dir.join(entry.file_name());
            let meta = match fs::symlink_metadata(entry.path()) {
                Ok(meta) => meta,
                Err(e) => {
                    self.error(&rel, e);
                    continue;
                }
            };

            if meta.is_dir() && depth < 2 {
                if let Err(e) = self.walk(&rel, depth + 1) {
                    self.error(&rel, e);
                }
            } else if meta.is_file() {
                self.file(&rel, entry.path(), &meta);
            } else {
                self.report.skipped_unknown += 1;
            }
        }
        Ok(())
    }

    fn file(&mut self, rel: &Path, path: PathBuf, meta: &fs::Metadata) {
        let id = match rel
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(ChunkId::parse)
        {
            Some(id) if !id.is_empty() && id.relative_path() == rel => id.id().to_owned(),
            _ => {
                self.report.skipped_unknown += 1;
                return;
            }
        };

        self.report.scanned += 1;

        if self.live.contains(&id) {
            self.report.kept_live += 1;
            return;
        }

        if is_young(meta, self.now, self.min_age) {
            self.report.kept_young += 1;
            return;
        }

        self.candidates.push(Candidate {
            id,
            path,
            len: meta.len(),
        });
    }

    fn error(&mut self, rel: &Path, e: io::Error) {
        self.report.errors.push(format!("{}: {e}", rel.display()));
    }
}

/// Deletes chunk files that no live record references and that are older
/// than `opts.min_age`. Fails only if the database or the upload dir itself
/// cannot be read; per-file errors are collected in the report.
pub fn collect_garbage(conn: &mut DbConnection, opts: &GcOptions) -> Result<GcReport, GcError> {
    let (report, candidates) = scan(conn, opts)?;
    sweep(conn, opts, report, candidates)
}

/// Walks the upload dir against the current live set and returns the
/// deletion candidates. The live set is dropped on return, so only one is in
/// memory at a time.
fn scan(conn: &mut DbConnection, opts: &GcOptions) -> Result<(GcReport, Vec<Candidate>), GcError> {
    let live = live_set(conn)?;
    let mut scan = Scan {
        root: &opts.upload_dir,
        live: &live,
        min_age: opts.min_age,
        now: SystemTime::now(),
        report: GcReport::default(),
        candidates: Vec::new(),
    };
    scan.walk(Path::new(""), 0)
        .map_err(|e| GcError::Io(opts.upload_dir.clone(), e))?;
    Ok((scan.report, scan.candidates))
}

/// Deletes the candidates that are still unreferenced and untouched.
fn sweep(
    conn: &mut DbConnection,
    opts: &GcOptions,
    mut report: GcReport,
    candidates: Vec<Candidate>,
) -> Result<GcReport, GcError> {
    // A commit may have referenced a candidate while the scan ran.
    let live = live_set(conn)?;

    for candidate in candidates {
        if live.contains(&candidate.id) {
            // Counted as live even though it was not at scan time.
            report.kept_live += 1;
            continue;
        }

        // The delete loop can run long; re-check the file right before
        // removing it. Commits refresh the mtime of chunks they reference.
        match fs::symlink_metadata(&candidate.path) {
            Ok(meta) => {
                if !meta.is_file() {
                    continue;
                }
                if is_young(&meta, SystemTime::now(), opts.min_age) {
                    report.kept_young += 1;
                    continue;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                report
                    .errors
                    .push(format!("{}: {e}", candidate.path.display()));
                continue;
            }
        }

        if !opts.dry_run {
            match fs::remove_file(&candidate.path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => {
                    report
                        .errors
                        .push(format!("{}: {e}", candidate.path.display()));
                    continue;
                }
            }
        }

        report.deleted += 1;
        report.bytes_freed += candidate.len;
        report.deleted_ids.push(candidate.id);
    }

    report.deleted_ids.sort();
    Ok(report)
}

#[cfg(all(test, feature = "database_sqlite"))]
mod tests {
    use super::*;
    use crate::metadata::db::insert_new_record;
    use crate::metadata::middleware::MIGRATIONS;
    use crate::metadata::models::NewFileRecord;
    use diesel::Connection;
    use diesel_migrations::MigrationHarness;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    struct Env {
        conn: DbConnection,
        opts: GcOptions,
        _dirs: (tempfile::TempDir, tempfile::TempDir),
    }

    fn env() -> Env {
        let db = tempfile::TempDir::new().unwrap();
        let upload = tempfile::TempDir::new().unwrap();
        let url = db.path().join("server.sqlite3");
        let mut conn = DbConnection::establish(url.to_str().unwrap()).unwrap();
        conn.run_pending_migrations(MIGRATIONS).unwrap();
        let opts = GcOptions {
            upload_dir: upload.path().to_path_buf(),
            min_age: DAY,
            dry_run: false,
        };
        Env {
            conn,
            opts,
            _dirs: (db, upload),
        }
    }

    fn set_age(path: &Path, age: Duration) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }

    /// Writes the old chunk `abchunk` at its location in the upload dir.
    fn old_chunk(e: &Env) -> PathBuf {
        let path = e.opts.upload_dir.join("a").join("b").join("abchunk");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "abchunk").unwrap();
        set_age(&path, 2 * DAY);
        path
    }

    #[test]
    fn sweep_keeps_a_candidate_that_became_live_during_the_scan() {
        let mut e = env();
        let path = old_chunk(&e);

        let (report, candidates) = scan(&mut e.conn, &e.opts).unwrap();
        assert_eq!(candidates.len(), 1);

        insert_new_record(
            &mut e.conn,
            NewFileRecord {
                user_id: 1,
                chunk_ids: "abchunk".into(),
                deleted: false,
                path: "a.cook".into(),
            },
        )
        .unwrap();

        let report = sweep(&mut e.conn, &e.opts, report, candidates).unwrap();
        assert!(path.exists());
        assert!(report.deleted_ids.is_empty());
        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_live, 1);
    }

    #[test]
    fn sweep_keeps_a_candidate_touched_during_the_scan() {
        let mut e = env();
        let path = old_chunk(&e);

        let (report, candidates) = scan(&mut e.conn, &e.opts).unwrap();
        assert_eq!(candidates.len(), 1);

        set_age(&path, Duration::ZERO);

        let report = sweep(&mut e.conn, &e.opts, report, candidates).unwrap();
        assert!(path.exists());
        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_young, 1);
    }

    #[test]
    fn sweep_ignores_a_candidate_removed_during_the_scan() {
        let mut e = env();
        let path = old_chunk(&e);

        let (report, candidates) = scan(&mut e.conn, &e.opts).unwrap();
        assert_eq!(candidates.len(), 1);

        fs::remove_file(&path).unwrap();

        let report = sweep(&mut e.conn, &e.opts, report, candidates).unwrap();
        assert!(report.errors.is_empty());
        assert_eq!(report.deleted, 0);
        assert!(report.deleted_ids.is_empty());
    }
}
