//! Garbage collection of chunk files.
//!
//! A chunk in an account's folder is needed while a file record of that
//! account references it: every record is a version of a file that can be
//! restored. One in the tree that accounts share is needed while any record
//! does. Every other chunk file in the upload dir that is older
//! than `min_age` is deleted.
//! `min_age` protects uploads whose commit has not landed yet: clients upload
//! chunks first and commit right after.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use crate::chunk_id::{ChunkId, REFERENCE_REFRESH};
pub use crate::metadata::db::DbConnection;
use crate::metadata::db::{
    accounts_in_shared_tree, add_ids, chunk_ids_of, correct_storage, for_each_referenced_chunk_ids,
    has_accounts, has_references, release_storage, stored_bytes,
};
use crate::quota;
use crate::storage::{self, UserChunks, USERS_DIR};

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
    /// Chunk files a record references.
    pub kept_referenced: u64,
    /// Unreferenced chunk files newer than `min_age`.
    pub kept_young: u64,
    /// Entries that are not chunk files or chunk directories (non-chunk
    /// files, symlinks, directories chunk ids cannot produce, directories
    /// below the walked depth); counted and never read or touched.
    pub skipped_unknown: u64,
    /// Chunk files deleted (or that would be, in a dry run).
    pub deleted: u64,
    pub bytes_freed: u64,
    /// The deleted chunks, sorted: `<user id>/<chunk id>` in an account's
    /// folder, only the id in the shared tree.
    pub deleted_ids: Vec<String>,
    /// Per-file I/O errors; the run carries on past them.
    pub errors: Vec<String>,
}

#[derive(Debug)]
pub enum GcError {
    Db(diesel::result::Error),
    Io(PathBuf, io::Error),
    NoReferences,
}

impl fmt::Display for GcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GcError::Db(e) => write!(f, "database error: {e}"),
            GcError::Io(path, e) => write!(f, "{}: {e}", path.display()),
            GcError::NoReferences => write!(
                f,
                "no file record references any chunk; refusing to delete chunks (wrong database?)"
            ),
        }
    }
}

impl std::error::Error for GcError {}

impl From<diesel::result::Error> for GcError {
    fn from(e: diesel::result::Error) -> Self {
        GcError::Db(e)
    }
}

fn referenced_set(conn: &mut DbConnection) -> Result<HashSet<String>, GcError> {
    let mut referenced = HashSet::new();
    for_each_referenced_chunk_ids(conn, |ids| add_ids(&mut referenced, ids))?;
    Ok(referenced)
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
    /// How the report names it.
    label: String,
    path: PathBuf,
    len: u64,
}

struct Scan<'a> {
    root: &'a Path,
    referenced: &'a HashSet<String>,
    min_age: Duration,
    now: SystemTime,
    report: GcReport,
    candidates: Vec<Candidate>,
    /// What each chunk that is kept counts for.
    kept: HashMap<String, i64>,
}

impl Scan<'_> {
    /// Chunks live at `<c0>/<c1>/<id>` or `null/<id>` (ids are ASCII
    /// alphanumeric), so only two directory levels are walked, and only
    /// directories with names chunk ids can produce.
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

            if depth == 0 && entry.file_name() == USERS_DIR {
                continue;
            }

            if meta.is_dir() && depth < 2 {
                let name = entry.file_name();
                let name = name.to_str().unwrap_or("");
                let plausible = if depth == 0 {
                    name.chars().count() == 1 || name == "null"
                } else {
                    name.chars().count() == 1 && rel_dir != Path::new("null")
                };
                if !plausible {
                    self.report.skipped_unknown += 1;
                    continue;
                }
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

        let referenced = self.referenced.contains(&id);
        if referenced || is_young(meta, self.now, self.min_age) {
            if referenced {
                self.report.kept_referenced += 1;
            } else {
                self.report.kept_young += 1;
            }
            self.kept.insert(id, quota::charge(meta.len()));
            return;
        }

        self.candidates.push(Candidate {
            label: id.clone(),
            id,
            path,
            len: meta.len(),
        });
    }

    fn error(&mut self, rel: &Path, e: io::Error) {
        self.report.errors.push(format!("{}: {e}", rel.display()));
    }
}

/// Deletes chunk files that no record references and that are older
/// than `opts.min_age`. Fails only if the database or the upload dir itself
/// cannot be read; per-file errors are collected in the report.
pub fn collect_garbage(conn: &mut DbConnection, opts: &GcOptions) -> Result<GcReport, GcError> {
    // Read before the files are: an upload meanwhile changes the count.
    let counted = if !opts.dry_run && has_accounts(conn)? {
        accounts_in_shared_tree(conn)?
    } else {
        Vec::new()
    };
    let (mut report, candidates, kept) = scan(conn, opts)?;
    if !candidates.is_empty() {
        // A commit may have referenced a candidate while the scan ran.
        let referenced = referenced_set(conn)?;
        if referenced.is_empty() {
            return Err(GcError::NoReferences);
        }
        sweep(opts, &mut report, candidates, &referenced);
    }
    if report.errors.is_empty() {
        recount(conn, counted, &kept)?;
    }
    drop(kept);

    let accounts = storage::accounts(&opts.upload_dir)
        .map_err(|e| GcError::Io(opts.upload_dir.join(USERS_DIR), e))?;
    for user_id in accounts {
        collect_account(conn, opts, user_id, &mut report)?;
    }

    report.deleted_ids.sort();
    Ok(report)
}

/// Counts again what the accounts in the shared tree store. A file there does
/// not say who uploaded it, so each account counts for the chunks that its
/// records use, as it will in a folder of its own.
fn recount(
    conn: &mut DbConnection,
    counted: Vec<(i32, i64)>,
    kept: &HashMap<String, i64>,
) -> Result<(), GcError> {
    for (user_id, was) in counted {
        let ids = chunk_ids_of(conn, user_id)?;
        let is = ids.iter().filter_map(|id| kept.get(id)).sum();
        if is != was {
            // Not if something was uploaded meanwhile. The next run can.
            correct_storage(conn, user_id, was, is)?;
        }
    }
    Ok(())
}

/// Collects garbage in one account's folder, and counts again what is in it.
fn collect_account(
    conn: &mut DbConnection,
    opts: &GcOptions,
    user_id: i32,
    report: &mut GcReport,
) -> Result<(), GcError> {
    let counted = stored_bytes(conn, user_id)?;
    let referenced = chunk_ids_of(conn, user_id)?;
    let chunks = UserChunks::new(&opts.upload_dir, user_id);
    let files = storage::list(&chunks).map_err(|e| GcError::Io(chunks.dir().into(), e))?;

    let now = SystemTime::now();
    let mut total = 0;
    let mut complete = true;
    let mut candidates = Vec::new();
    for file in files {
        let file = match file {
            Ok(file) => file,
            Err(e) => {
                complete = false;
                report
                    .errors
                    .push(format!("{}: {e}", chunks.dir().display()));
                continue;
            }
        };
        let Some((id, path)) = file.chunk else {
            report.skipped_unknown += 1;
            continue;
        };
        report.scanned += 1;
        total += quota::charge(file.meta.len());
        if referenced.contains(&id) {
            report.kept_referenced += 1;
        } else if is_young(&file.meta, now, opts.min_age) {
            report.kept_young += 1;
        } else {
            candidates.push(Candidate {
                label: format!("{user_id}/{id}"),
                id,
                path,
                len: file.meta.len(),
            });
        }
    }

    let mut freed = 0;
    if !candidates.is_empty() {
        if !has_references(conn)? {
            return Err(GcError::NoReferences);
        }
        // A commit may have referenced a candidate while the scan ran.
        let referenced = chunk_ids_of(conn, user_id)?;
        freed = sweep(opts, report, candidates, &referenced);
    }

    if opts.dry_run {
        return Ok(());
    }
    if let Some(counted) = counted {
        // Not if something was uploaded meanwhile: that may be missing from
        // `total`. The next run gets another chance to count.
        let corrected = complete && correct_storage(conn, user_id, counted, total - freed)?;
        if !corrected {
            release_storage(conn, user_id, freed)?;
        }
    }
    Ok(())
}

/// Walks the upload dir against the current referenced set and returns the
/// deletion candidates, and what the other chunks count for. The set is dropped on return, so only one is in
/// memory at a time.
#[allow(clippy::type_complexity)]
fn scan(
    conn: &mut DbConnection,
    opts: &GcOptions,
) -> Result<(GcReport, Vec<Candidate>, HashMap<String, i64>), GcError> {
    let referenced = referenced_set(conn)?;
    let mut scan = Scan {
        root: &opts.upload_dir,
        referenced: &referenced,
        min_age: opts.min_age,
        now: SystemTime::now(),
        report: GcReport::default(),
        candidates: Vec::new(),
        kept: HashMap::new(),
    };
    scan.walk(Path::new(""), 0)
        .map_err(|e| GcError::Io(opts.upload_dir.clone(), e))?;
    Ok((scan.report, scan.candidates, scan.kept))
}

/// Deletes the candidates that are still unreferenced and untouched. Returns
/// what they counted for.
fn sweep(
    opts: &GcOptions,
    report: &mut GcReport,
    candidates: Vec<Candidate>,
    referenced: &HashSet<String>,
) -> i64 {
    let mut freed = 0;
    for candidate in candidates {
        if referenced.contains(&candidate.id) {
            // Counted as referenced even though it was not at scan time.
            report.kept_referenced += 1;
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
        report.deleted_ids.push(candidate.label);
        freed += quota::charge(candidate.len);
    }
    freed
}

const USAGE: &str = "\
Usage: gc-chunks [--dry-run] [--min-age-hours N]

Deletes chunk files that no file record references.

  --dry-run           report what would be deleted, delete nothing
  --min-age-hours N   keep unreferenced chunks touched in the last N hours
                      (default 24, at least 2)

Database: databases.metadata.url from Rocket.toml / ROCKET_DATABASES.
Chunks:   UPLOAD_DIR (default ./upload).";

/// Parses command-line arguments (without the program name).
pub fn parse_args(args: &[String], upload_dir: PathBuf) -> Result<GcOptions, String> {
    let mut opts = GcOptions {
        upload_dir,
        min_age: DEFAULT_MIN_AGE,
        dry_run: false,
    };

    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dry-run" => opts.dry_run = true,
            "--min-age-hours" => {
                let hours: u64 = args
                    .next()
                    .ok_or("--min-age-hours needs a value")?
                    .parse()
                    .map_err(|_| "--min-age-hours needs a whole number of hours")?;
                opts.min_age = Duration::from_secs(hours.saturating_mul(3600));
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    // Commits refresh a chunk's mtime only once it is older than
    // REFERENCE_REFRESH, so a shorter min_age could delete chunks in use.
    if opts.min_age <= REFERENCE_REFRESH {
        return Err(format!(
            "--min-age-hours must be above {}",
            REFERENCE_REFRESH.as_secs() / 3600
        ));
    }

    Ok(opts)
}

/// Entry point of the `gc-chunks` binary. Exits 0 on success, 1 if the run
/// failed or any file could not be deleted, 2 on bad arguments.
pub fn run_cli() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }

    let opts = match parse_args(&args, storage::upload_dir()) {
        Ok(opts) => opts,
        Err(msg) => {
            eprintln!("{msg}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    let mut conn = match crate::cli::connect() {
        Ok(conn) => conn,
        Err(code) => return code,
    };

    let report = match collect_garbage(&mut conn, &opts) {
        Ok(report) => report,
        Err(e) => {
            eprintln!("chunk gc failed: {e}");
            return ExitCode::FAILURE;
        }
    };

    let verb = if opts.dry_run {
        "would delete"
    } else {
        "deleted"
    };
    for id in &report.deleted_ids {
        println!("{verb} {id}");
    }
    for error in &report.errors {
        eprintln!("error: {error}");
    }
    println!(
        "{} chunks scanned in {}: {} referenced, {} touched in the last {}h, {verb} {} ({} bytes); \
         {} other entries skipped; {} errors",
        report.scanned,
        opts.upload_dir.display(),
        report.kept_referenced,
        report.kept_young,
        opts.min_age.as_secs() / 3600,
        report.deleted,
        report.bytes_freed,
        report.skipped_unknown,
        report.errors.len(),
    );

    if report.errors.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_args_defaults() {
        let opts = parse_args(&args(&[]), PathBuf::from("/up")).unwrap();
        assert_eq!(opts.upload_dir, PathBuf::from("/up"));
        assert_eq!(opts.min_age, DEFAULT_MIN_AGE);
        assert!(!opts.dry_run);
    }

    #[test]
    fn parse_args_flags() {
        let opts = parse_args(
            &args(&["--dry-run", "--min-age-hours", "48"]),
            PathBuf::from("/up"),
        )
        .unwrap();
        assert!(opts.dry_run);
        assert_eq!(opts.min_age, Duration::from_secs(48 * 3600));
    }

    #[test]
    fn parse_args_rejects_junk() {
        let up = PathBuf::from("/up");
        assert!(parse_args(&args(&["--min-age-hours"]), up.clone()).is_err());
        assert!(parse_args(&args(&["--min-age-hours", "x"]), up.clone()).is_err());
        assert!(parse_args(&args(&["--force"]), up).is_err());
    }

    #[test]
    fn parse_args_rejects_min_age_not_above_reference_refresh() {
        let up = PathBuf::from("/up");
        assert!(parse_args(&args(&["--min-age-hours", "0"]), up.clone()).is_err());
        assert!(parse_args(&args(&["--min-age-hours", "1"]), up.clone()).is_err());
        assert!(parse_args(&args(&["--min-age-hours", "2"]), up).is_ok());
    }
}

#[cfg(all(test, feature = "database_sqlite"))]
mod tests {
    use super::*;
    use crate::metadata::db::{insert_new_record, mark_moved};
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

    fn insert(e: &mut Env, user_id: i32, chunk_ids: &str) {
        mark_moved(&mut e.conn, user_id, 0).unwrap();
        let record = NewFileRecord {
            user_id,
            chunk_ids: chunk_ids.into(),
            deleted: false,
            path: "a.cook".into(),
        };
        insert_new_record(&mut e.conn, record, None)
            .unwrap()
            .unwrap();
    }

    fn insert_unrelated(e: &mut Env) {
        insert(e, 99, "unrelated");
    }

    #[test]
    fn sweep_keeps_a_candidate_referenced_during_the_scan() {
        let mut e = env();
        let path = old_chunk(&e);

        let (mut report, candidates, _) = scan(&mut e.conn, &e.opts).unwrap();
        assert_eq!(candidates.len(), 1);

        insert(&mut e, 1, "abchunk");

        let referenced = referenced_set(&mut e.conn).unwrap();
        sweep(&e.opts, &mut report, candidates, &referenced);
        assert!(path.exists());
        assert!(report.deleted_ids.is_empty());
        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_referenced, 1);
    }

    #[test]
    fn sweep_keeps_a_candidate_touched_during_the_scan() {
        let mut e = env();
        insert_unrelated(&mut e);
        let path = old_chunk(&e);

        let (mut report, candidates, _) = scan(&mut e.conn, &e.opts).unwrap();
        assert_eq!(candidates.len(), 1);

        set_age(&path, Duration::ZERO);

        let referenced = referenced_set(&mut e.conn).unwrap();
        sweep(&e.opts, &mut report, candidates, &referenced);
        assert!(path.exists());
        assert_eq!(report.deleted, 0);
        assert_eq!(report.kept_young, 1);
    }

    #[test]
    fn sweep_ignores_a_candidate_removed_during_the_scan() {
        let mut e = env();
        insert_unrelated(&mut e);
        let path = old_chunk(&e);

        let (mut report, candidates, _) = scan(&mut e.conn, &e.opts).unwrap();
        assert_eq!(candidates.len(), 1);

        fs::remove_file(&path).unwrap();

        let referenced = referenced_set(&mut e.conn).unwrap();
        sweep(&e.opts, &mut report, candidates, &referenced);
        assert!(report.errors.is_empty());
        assert_eq!(report.deleted, 0);
        assert!(report.deleted_ids.is_empty());
    }
}
