//! Moves chunks from the tree that accounts share into folders of their own.
//! With `SYNC_USER_FOLDERS` on, the server does that by itself when an account
//! next syncs (see `storage`); this is for the ones that do not, for a look at
//! what will happen, and for going back.

use std::fmt;
use std::io;
use std::path::Path;
use std::process::ExitCode;

pub use crate::metadata::db::DbConnection;
use crate::metadata::db::{
    chunk_ids_of, chunks_moved, has_accounts, mark_moved, mark_not_moved, release_storage,
    users_with_records,
};
use crate::quota;
use crate::storage;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MigrateOptions {
    /// Link the chunks back into the shared tree.
    pub back: bool,
    /// Only link the chunks, so that there is little left to do when the
    /// accounts are moved. Until then the server does not look at the links.
    pub prepare: bool,
    pub dry_run: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct MigrateReport {
    /// Accounts moved or prepared (or that would be, in a dry run).
    pub moved: u64,
    /// Accounts whose chunks were where they belong already.
    pub skipped: u64,
    /// Accounts that store more chunks or records than they may, or than is
    /// planned if there is no limit yet.
    pub over_quota: Vec<i32>,
    /// Chunks that were not in the folders before.
    pub linked: u64,
    /// How many of them were copied, because they could not be linked.
    pub copied: u64,
    /// Chunks whose content is not what their id names.
    pub damaged: u64,
    /// Chunks that are referenced but not stored.
    pub missing: u64,
    /// Accounts that could not be moved, and why. The run carries on.
    pub errors: Vec<String>,
}

#[derive(Debug)]
pub enum MigrateError {
    Db(diesel::result::Error),
    Io(io::Error),
    NoChunks,
    NoAccounts,
    NoLinks,
}

impl fmt::Display for MigrateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MigrateError::Db(e) => write!(f, "database error: {e}"),
            MigrateError::Io(e) => write!(f, "cannot read the upload dir: {e}"),
            MigrateError::NoChunks => write!(
                f,
                "none of the chunks that the database references are in the upload dir (wrong UPLOAD_DIR?)"
            ),
            MigrateError::NoLinks => write!(
                f,
                "files in the upload dir cannot be linked; preparing would copy all chunks"
            ),
            // A server from before would go on storing chunks in the shared
            // tree, where nobody looks for a moved account.
            MigrateError::NoAccounts => write!(
                f,
                "this server version has not run on the database yet; start it first \
                 (--dry-run works without)"
            ),
        }
    }
}

impl std::error::Error for MigrateError {}

impl From<diesel::result::Error> for MigrateError {
    fn from(e: diesel::result::Error) -> Self {
        MigrateError::Db(e)
    }
}

/// Moves the chunks of every account. `line` is given one line per account.
pub fn migrate(
    conn: &mut DbConnection,
    upload_dir: &Path,
    opts: MigrateOptions,
    mut line: impl FnMut(String),
) -> Result<MigrateReport, MigrateError> {
    std::fs::read_dir(upload_dir).map_err(MigrateError::Io)?;
    let has_accounts = has_accounts(conn)?;
    if !has_accounts && !opts.dry_run {
        return Err(MigrateError::NoAccounts);
    }
    if opts.prepare && !opts.dry_run && !storage::can_link(upload_dir).map_err(MigrateError::Io)? {
        return Err(MigrateError::NoLinks);
    }

    let mut report = MigrateReport::default();
    if opts.back {
        let mut failed = Vec::new();
        for user_id in storage::accounts(upload_dir).map_err(MigrateError::Io)? {
            match storage::move_back(upload_dir, user_id, opts.dry_run) {
                Ok(linked) => {
                    line(format!("account {user_id}: {linked} chunks"));
                    report.moved += 1;
                }
                Err(e) => {
                    failed.push(user_id);
                    report.errors.push(format!("account {user_id}: {e}"));
                }
            }
        }
        if !opts.dry_run {
            // Also the accounts without a folder: they may get chunks in the
            // shared tree now, which have to be moved next time.
            mark_not_moved(conn, &failed)?;
        }
        return Ok(report);
    }

    let has_shared_tree = storage::has_shared_tree(upload_dir);
    for (user_id, record_bytes) in users_with_records(conn)? {
        // An account that was moved is looked at too: a run with the wrong
        // upload dir may have missed some of its chunks.
        let was_moved = has_accounts && chunks_moved(conn, user_id)? == Some(true);
        if was_moved && opts.prepare {
            report.skipped += 1;
            continue;
        }
        let ids = chunk_ids_of(conn, user_id)?;
        let moved = match storage::move_chunks(upload_dir, user_id, &ids, opts.dry_run) {
            Ok(moved) => moved,
            Err(e) => {
                report.errors.push(format!("account {user_id}: {e}"));
                continue;
            }
        };
        if moved.found_nothing() && !has_shared_tree {
            return Err(MigrateError::NoChunks);
        }
        if !opts.dry_run && !opts.prepare {
            if was_moved {
                release_storage(conn, user_id, -moved.linked_bytes)?;
            } else {
                mark_moved(conn, user_id, moved.bytes)?;
            }
        }

        let chunk_limit = quota::chunk_limit().unwrap_or(quota::PLANNED_CHUNK_BYTES);
        let record_limit = quota::record_limit().unwrap_or(quota::PLANNED_RECORD_BYTES);
        let over_chunks = moved.bytes > chunk_limit;
        let over_records = record_bytes > record_limit;
        report.linked += moved.linked;
        report.copied += moved.copied;
        report.damaged += moved.damaged.len() as u64;
        report.missing += moved.missing;
        if over_chunks || over_records {
            report.over_quota.push(user_id);
        }
        if was_moved && moved.linked == 0 {
            report.skipped += 1;
        } else {
            report.moved += 1;
        }

        line(format!(
            "account {user_id}: {moved}; {record_bytes} bytes of records{}{}",
            if over_chunks { "; TOO MANY CHUNKS" } else { "" },
            if over_records {
                "; TOO MANY RECORDS"
            } else {
                ""
            },
        ));
        if !moved.damaged.is_empty() {
            line(format!("  damaged: {}", moved.damaged.join(" ")));
        }
    }
    Ok(report)
}

const USAGE: &str = "\
Usage: migrate-chunks [--dry-run] [--prepare | --back]

Moves chunks into the folders of the accounts that use them. The server does
the same for an account when it next syncs, so this is only for the others.
Both only happen with SYNC_USER_FOLDERS=1. Set it for the server first.

  --prepare   only link the chunks into the folders, and leave the accounts
              and the server as they are. Works without the setting, while the
              server runs, and as often as you like: each run adds what is new.
              Moving the accounts later then takes little time

  --dry-run   report what would be done, change nothing; works without the
              setting, and before the new server version is deployed.
              Also names the accounts that store more than 10 GiB of chunks or
              200 MiB of file records, or than SYNC_STORAGE_QUOTA_BYTES and
              SYNC_RECORDS_QUOTA_BYTES if those are set
  --back      put the chunks back where server versions up to 0.4.3 look for
              them. Stop the server first.

Database: databases.metadata.url from Rocket.toml / ROCKET_DATABASES.
Chunks:   UPLOAD_DIR (default ./upload).";

/// Parses command-line arguments (without the program name).
pub fn parse_args(args: &[String]) -> Result<MigrateOptions, String> {
    let mut opts = MigrateOptions::default();
    for arg in args {
        match arg.as_str() {
            "--dry-run" => opts.dry_run = true,
            "--back" => opts.back = true,
            "--prepare" => opts.prepare = true,
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if opts.prepare && opts.back {
        return Err("--prepare and --back exclude each other".into());
    }
    Ok(opts)
}

/// Entry point of the `migrate-chunks` binary. Exits 0 on success, 1 if the
/// run failed or an account could not be moved, 2 on bad arguments.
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
    if !(opts.dry_run || opts.back || opts.prepare || storage::moves_accounts()) {
        eprintln!(
            "not moving chunks: SYNC_USER_FOLDERS is off. Turn it on for the server and restart \
             that first, or use --dry-run or --prepare."
        );
        return ExitCode::FAILURE;
    }
    let mut conn = match crate::cli::connect() {
        Ok(conn) => conn,
        Err(code) => return code,
    };

    let upload_dir = storage::upload_dir();
    let report = match migrate(&mut conn, &upload_dir, opts, |line| println!("{line}")) {
        Ok(report) => report,
        Err(e) => {
            eprintln!("moving chunks failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    for error in &report.errors {
        eprintln!("error: {error}");
    }
    println!(
        "{} accounts {}, {} moved before; {} chunks {}, {} of them copied; \
         {} damaged and {} missing chunks; \
         over a limit: {:?}; {} errors",
        report.moved,
        match (opts.prepare, opts.dry_run) {
            (false, false) => "moved",
            (false, true) => "to move",
            (true, false) => "prepared",
            (true, true) => "to prepare",
        },
        report.skipped,
        report.linked,
        if opts.dry_run { "to link" } else { "linked" },
        report.copied,
        report.damaged,
        report.missing,
        report.over_quota,
        report.errors.len(),
    );
    if report.errors.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
