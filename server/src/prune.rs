//! Pruning of old file versions.
//!
//! Every `file_records` row is a version of a file. This keeps the newest
//! `keep` versions of each `(user_id, path)` and deletes the rows of older
//! ones; `gc-chunks` then collects the chunks no row references any more.
//!
//! Versions are counted the way cook.md's history page shows them: a version
//! is a change of content. Deletes and emptied files are not versions, and a
//! row that repeats the content before it (skipping deletes and emptied
//! files) is the same version: older clients re-committed unchanged files.
//! Once a file has more than `keep` versions, the row that starts the next
//! older one and every row older than it are deleted. The latest row of a
//! path is never deleted (`list` needs it).

use std::fmt;
use std::num::NonZeroU32;
use std::process::ExitCode;

pub use crate::metadata::db::DbConnection;
use crate::metadata::db::{delete_records, for_each_record_newest_first_per_path};
use crate::metadata::models::FileRecord;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneOptions {
    /// Versions to keep per `(user_id, path)`, the latest included.
    pub keep: NonZeroU32,
    pub dry_run: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PruneReport {
    /// Distinct `(user_id, path)` seen.
    pub files: u64,
    /// Rows seen.
    pub rows: u64,
    /// Files that had rows deleted (or would have, in a dry run).
    pub files_pruned: u64,
    /// Rows deleted (or that would be, in a dry run).
    pub rows_deleted: u64,
}

#[derive(Debug)]
pub struct PruneError(diesel::result::Error);

impl fmt::Display for PruneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "database error: {}", self.0)
    }
}

impl std::error::Error for PruneError {}

impl From<diesel::result::Error> for PruneError {
    fn from(e: diesel::result::Error) -> Self {
        PruneError(e)
    }
}

/// Decides which rows to delete. Fed rows ordered by `(user_id, path)` and
/// newest first within a path.
struct Planner {
    keep: u32,
    current: Option<(i32, String)>,
    /// `chunk_ids` of the oldest version counted so far in this file.
    content: Option<String>,
    versions: u32,
    /// Set once the file's versions exceed `keep`: this row and every older
    /// one are deleted.
    cut: bool,
    report: PruneReport,
    doomed: Vec<i32>,
}

/// The content of a row, or None for a delete or an emptied file. Matches
/// cook.md's history page (`RecipeHistory`), which splits on `,` and so
/// ignores trailing separators.
fn content(row: &FileRecord) -> Option<&str> {
    let ids = row.chunk_ids.trim_end_matches(',');
    (!row.deleted && !ids.is_empty()).then_some(ids)
}

impl Planner {
    fn new(keep: NonZeroU32) -> Self {
        Planner {
            keep: keep.get(),
            current: None,
            content: None,
            versions: 0,
            cut: false,
            report: PruneReport::default(),
            doomed: Vec::new(),
        }
    }

    fn row(&mut self, row: FileRecord) {
        self.report.rows += 1;

        let same_file = self
            .current
            .as_ref()
            .is_some_and(|(user_id, path)| *user_id == row.user_id && *path == row.path);

        if !same_file {
            self.report.files += 1;
            self.current = Some((row.user_id, row.path.clone()));
            self.content = None;
            self.versions = 0;
            self.cut = false;
        }

        if !self.cut {
            let Some(ids) = content(&row) else {
                // Deletes and emptied files are not versions.
                return;
            };
            if self.content.as_deref() == Some(ids) {
                return;
            }
            self.versions += 1;
            if self.versions <= self.keep {
                self.content = Some(ids.to_owned());
                return;
            }
            self.cut = true;
            self.report.files_pruned += 1;
        }

        self.report.rows_deleted += 1;
        self.doomed.push(row.id);
    }
}

/// Deletes the rows of all but the newest `opts.keep` versions of every
/// file. Rows are planned from one streamed read, then deleted in batches; a
/// commit landing meanwhile only adds newer versions, so a planned row stays
/// beyond the limit.
pub fn prune_versions(
    conn: &mut DbConnection,
    opts: &PruneOptions,
) -> Result<PruneReport, PruneError> {
    let mut planner = Planner::new(opts.keep);
    for_each_record_newest_first_per_path(conn, |row| planner.row(row))?;

    if !opts.dry_run {
        delete_records(conn, &planner.doomed)?;
    }
    Ok(planner.report)
}

const USAGE: &str = "\
Usage: prune-versions --keep N [--dry-run]

Deletes file records older than the newest N versions of each file. A version
is a change of content, as cook.md's history page shows it: unchanged
re-commits count once, and deletes and emptied files do not count. Run
gc-chunks afterwards to delete the chunks they used.

  --keep N    versions to keep per file, the latest included (at least 1)
  --dry-run   report what would be deleted, delete nothing

Database: databases.metadata.url from Rocket.toml / ROCKET_DATABASES.";

/// Parses command-line arguments (without the program name).
pub fn parse_args(args: &[String]) -> Result<PruneOptions, String> {
    let mut keep = None;
    let mut dry_run = false;

    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--keep" => {
                let n: NonZeroU32 = args
                    .next()
                    .ok_or("--keep needs a value")?
                    .parse()
                    .map_err(|_| "--keep needs a whole number of at least 1")?;
                keep = Some(n);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    Ok(PruneOptions {
        keep: keep.ok_or("--keep is required")?,
        dry_run,
    })
}

/// Entry point of the `prune-versions` binary. Exits 0 on success, 1 if the
/// run failed, 2 on bad arguments.
pub fn run_cli() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }

    let opts = match parse_args(&args) {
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

    let report = match prune_versions(&mut conn, &opts) {
        Ok(report) => report,
        Err(e) => {
            eprintln!("prune failed: {e}");
            return ExitCode::FAILURE;
        }
    };

    let verb = if opts.dry_run {
        "would delete"
    } else {
        "deleted"
    };
    println!(
        "{} records of {} files scanned, keeping {} versions per file: \
         {verb} {} records of {} files",
        report.rows, report.files, opts.keep, report.rows_deleted, report.files_pruned,
    );
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(id: i32, user_id: i32, path: &str, deleted: bool, chunk_ids: &str) -> FileRecord {
        FileRecord {
            id,
            user_id,
            path: path.into(),
            deleted,
            chunk_ids: chunk_ids.into(),
        }
    }

    /// Plans over `rows` given oldest first, as they were committed.
    fn plan(keep: u32, mut rows: Vec<FileRecord>) -> (Vec<i32>, PruneReport) {
        rows.sort_by(|a, b| {
            (a.user_id, &a.path)
                .cmp(&(b.user_id, &b.path))
                .then(b.id.cmp(&a.id))
        });
        let mut planner = Planner::new(NonZeroU32::new(keep).unwrap());
        for row in rows {
            planner.row(row);
        }
        planner.doomed.sort();
        (planner.doomed, planner.report)
    }

    #[test]
    fn keeps_newest_versions_and_deletes_older_rows() {
        let (doomed, report) = plan(
            2,
            vec![
                rec(1, 1, "a", false, "c1"),
                rec(2, 1, "a", false, "c2"),
                rec(3, 1, "a", false, "c3"),
            ],
        );
        assert_eq!(doomed, vec![1]);
        assert_eq!(report.files, 1);
        assert_eq!(report.rows, 3);
        assert_eq!(report.files_pruned, 1);
        assert_eq!(report.rows_deleted, 1);
    }

    #[test]
    fn unchanged_recommits_are_one_version() {
        let (doomed, _) = plan(
            2,
            vec![
                rec(1, 1, "a", false, "c1"),
                rec(2, 1, "a", false, "c2"),
                rec(3, 1, "a", false, "c2"),
                rec(4, 1, "a", false, "c2"),
            ],
        );
        assert!(doomed.is_empty());

        // All rows of a pruned version go.
        let (doomed, report) = plan(
            1,
            vec![
                rec(1, 1, "a", false, "c1"),
                rec(2, 1, "a", false, "c1"),
                rec(3, 1, "a", false, "c2"),
                rec(4, 1, "a", false, "c2"),
            ],
        );
        assert_eq!(doomed, vec![1, 2]);
        assert_eq!(report.rows_deleted, 2);
        assert_eq!(report.files_pruned, 1);
    }

    #[test]
    fn a_revert_is_a_new_version() {
        let (doomed, _) = plan(
            2,
            vec![
                rec(1, 1, "a", false, "c1"),
                rec(2, 1, "a", false, "c2"),
                rec(3, 1, "a", false, "c1"),
            ],
        );
        assert_eq!(doomed, vec![1]);
    }

    #[test]
    fn deletes_and_emptied_files_are_not_versions() {
        // Editors that save by truncating or replacing a file leave an empty
        // commit or a delete between edits.
        let (doomed, _) = plan(
            2,
            vec![
                rec(1, 1, "a", false, "c1"),
                rec(2, 1, "a", false, ""),
                rec(3, 1, "a", false, "c2"),
                rec(4, 1, "a", true, ""),
                rec(5, 1, "a", false, "c3"),
                rec(6, 1, "a", false, ""),
            ],
        );
        assert_eq!(doomed, vec![1]);
    }

    #[test]
    fn content_repeated_across_a_delete_is_one_version() {
        let (doomed, _) = plan(
            2,
            vec![
                rec(1, 1, "a", false, "c1"),
                rec(2, 1, "a", false, "c2"),
                rec(3, 1, "a", true, ""),
                rec(4, 1, "a", false, "c2,"),
                rec(5, 1, "a", false, "c3"),
            ],
        );
        assert_eq!(doomed, vec![1]);
    }

    #[test]
    fn the_latest_row_is_kept_even_when_it_is_a_delete() {
        let (doomed, report) = plan(
            1,
            vec![
                rec(1, 1, "a", false, "c1"),
                rec(2, 1, "a", false, "c2"),
                rec(3, 1, "a", true, ""),
                rec(4, 1, "a", true, ""),
            ],
        );
        assert_eq!(doomed, vec![1]);
        assert_eq!(report.files_pruned, 1);

        // Only deletes: nothing to count, nothing deleted.
        let (doomed, _) = plan(1, vec![rec(1, 1, "a", true, ""), rec(2, 1, "a", true, "")]);
        assert!(doomed.is_empty());
    }

    #[test]
    fn rows_older_than_the_cut_go_whatever_they_hold() {
        let (doomed, _) = plan(
            1,
            vec![
                rec(1, 1, "a", true, ""),
                rec(2, 1, "a", false, "c1"),
                rec(3, 1, "a", false, ""),
                rec(4, 1, "a", false, "c2"),
            ],
        );
        assert_eq!(doomed, vec![1, 2]);
    }

    #[test]
    fn files_and_users_are_independent() {
        let (doomed, report) = plan(
            1,
            vec![
                rec(1, 1, "a", false, "c1"),
                rec(2, 1, "b", false, "c1"),
                rec(3, 2, "a", false, "c1"),
                rec(4, 1, "a", false, "c2"),
                rec(5, 2, "a", false, "c2"),
            ],
        );
        assert_eq!(doomed, vec![1, 3]);
        assert_eq!(report.files, 3);
        assert_eq!(report.files_pruned, 2);
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parse_args_requires_keep() {
        assert!(parse_args(&args(&[])).is_err());
        assert!(parse_args(&args(&["--dry-run"])).is_err());
    }

    #[test]
    fn parse_args_flags() {
        let opts = parse_args(&args(&["--keep", "10", "--dry-run"])).unwrap();
        assert_eq!(opts.keep.get(), 10);
        assert!(opts.dry_run);
    }

    #[test]
    fn parse_args_rejects_junk() {
        assert!(parse_args(&args(&["--keep"])).is_err());
        assert!(parse_args(&args(&["--keep", "0"])).is_err());
        assert!(parse_args(&args(&["--keep", "-1"])).is_err());
        assert!(parse_args(&args(&["--keep", "x"])).is_err());
        assert!(parse_args(&args(&["--keep", "3", "--force"])).is_err());
    }
}
