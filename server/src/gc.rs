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
    /// Files and directories that are not chunk files; never touched.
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

        // A file without a readable mtime, or one from the future, is
        // treated as young.
        let young = meta
            .modified()
            .ok()
            .and_then(|mtime| self.now.duration_since(mtime).ok())
            .is_none_or(|age| age < self.min_age);
        if young {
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
    // The first live set is dropped at the end of this block, before the
    // second one is loaded, so only one is in memory at a time.
    let (mut report, candidates) = {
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
        (scan.report, scan.candidates)
    };

    // A commit may have referenced a candidate while the scan ran.
    let live = live_set(conn)?;

    for candidate in candidates {
        if live.contains(&candidate.id) {
            report.kept_live += 1;
            continue;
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
