#![cfg(feature = "database_sqlite")]

//! Chunk garbage collection against a real sqlite file and upload dir.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use cooklang_sync_server::gc::{collect_garbage, DbConnection, GcOptions};
use diesel::{Connection, RunQueryDsl};
use diesel_migrations::{embed_migrations, EmbeddedMigrations, MigrationHarness};

const MIGRATIONS: EmbeddedMigrations = embed_migrations!("src/metadata/migrations/sqlite");
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

struct Env {
    conn: DbConnection,
    upload: tempfile::TempDir,
    _db: tempfile::TempDir,
}

fn env() -> Env {
    let db = tempfile::TempDir::new().unwrap();
    let url = db.path().join("server.sqlite3");
    let mut conn = DbConnection::establish(url.to_str().unwrap()).unwrap();
    conn.run_pending_migrations(MIGRATIONS).unwrap();
    Env {
        conn,
        upload: tempfile::TempDir::new().unwrap(),
        _db: db,
    }
}

impl Env {
    fn record(&mut self, user_id: i32, path: &str, deleted: bool, chunk_ids: &str) {
        diesel::sql_query(format!(
            "INSERT INTO file_records (user_id, path, deleted, chunk_ids) \
             VALUES ({user_id}, '{path}', {}, '{chunk_ids}')",
            deleted as i32
        ))
        .execute(&mut self.conn)
        .unwrap();
    }

    /// Writes a file at `rel` under the upload dir, `age` old.
    fn file_at(&self, rel: &Path, content: &str, age: Duration) -> PathBuf {
        let path = self.upload.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
        path
    }

    /// Writes chunk `id` where the server stores it, `age` old.
    fn chunk(&self, id: &str, age: Duration) -> PathBuf {
        let rel = if id.len() < 2 {
            Path::new("null").join(id)
        } else {
            Path::new(&id[0..1]).join(&id[1..2]).join(id)
        };
        self.file_at(&rel, id, age)
    }

    fn opts(&self, dry_run: bool) -> GcOptions {
        GcOptions {
            upload_dir: self.upload.path().to_path_buf(),
            min_age: DAY,
            dry_run,
        }
    }
}

#[test]
fn deletes_only_chunks_no_record_references() {
    let mut e = env();
    e.record(1, "a.cook", false, "aaold,shared");
    e.record(1, "a.cook", false, "aanew,shared");
    e.record(1, "b.cook", false, "bbgone");
    e.record(1, "b.cook", true, "");
    e.record(2, "c.cook", false, "ccother");

    let old = 2 * DAY;
    // Every version stays restorable: superseded and deleted files keep
    // their chunks.
    let kept = [
        e.chunk("aaold", old),
        e.chunk("aanew", old),
        e.chunk("shared", old),
        e.chunk("bbgone", old),
        e.chunk("ccother", old),
    ];
    // Never committed.
    let orphan = e.chunk("orphan", old);
    let short = e.chunk("z", old); // lives in null/

    let opts = e.opts(false);
    let report = collect_garbage(&mut e.conn, &opts).unwrap();

    assert_eq!(report.deleted_ids, vec!["orphan", "z"]);
    assert_eq!(report.deleted, 2);
    assert_eq!(report.bytes_freed, ("orphan".len() + "z".len()) as u64);
    assert_eq!(report.scanned, 7);
    assert_eq!(report.kept_referenced, 5);
    assert!(report.errors.is_empty());
    assert!(!orphan.exists() && !short.exists());
    for f in kept {
        assert!(f.exists(), "{f:?} was deleted");
    }
}

#[test]
fn keeps_unreferenced_chunks_younger_than_min_age() {
    let mut e = env();
    let fresh = e.chunk("ffresh", Duration::from_secs(60));

    let opts = e.opts(false);
    let report = collect_garbage(&mut e.conn, &opts).unwrap();

    assert_eq!(report.kept_young, 1);
    assert_eq!(report.deleted, 0);
    assert!(fresh.exists());
}

#[test]
fn dry_run_reports_but_deletes_nothing() {
    let mut e = env();
    e.record(1, "a.cook", false, "aanew");
    let aaold = e.chunk("aaold", 2 * DAY);
    e.chunk("aanew", 2 * DAY);

    let dry = {
        let opts = e.opts(true);
        collect_garbage(&mut e.conn, &opts)
    }
    .unwrap();

    assert_eq!(dry.deleted_ids, vec!["aaold"]);
    assert_eq!(dry.bytes_freed, 5);
    assert!(aaold.exists());

    let real = {
        let opts = e.opts(false);
        collect_garbage(&mut e.conn, &opts)
    }
    .unwrap();

    assert_eq!(dry, real);
    assert!(!aaold.exists());
}

#[cfg(unix)]
#[test]
fn symlinks_are_never_followed_or_deleted() {
    let mut e = env();
    let outside = tempfile::TempDir::new().unwrap();
    let target = outside.path().join("target");
    fs::write(&target, "outside").unwrap();
    File::options()
        .write(true)
        .open(&target)
        .unwrap()
        .set_modified(SystemTime::now() - 2 * DAY)
        .unwrap();

    let link_dir = e.upload.path().join("a").join("b");
    fs::create_dir_all(&link_dir).unwrap();
    let link = link_dir.join("abtarget");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let report = {
        let opts = e.opts(false);
        collect_garbage(&mut e.conn, &opts)
    }
    .unwrap();

    assert!(fs::symlink_metadata(&link).is_ok());
    assert!(target.exists());
    assert_eq!(report.skipped_unknown, 1);
    assert_eq!(report.deleted, 0);
}

#[test]
fn empty_segments_in_chunk_ids_are_ignored() {
    let mut e = env();
    e.record(1, "a.cook", false, "aakeep,,bbkeep,");
    let aakeep = e.chunk("aakeep", 2 * DAY);
    let bbkeep = e.chunk("bbkeep", 2 * DAY);

    let report = {
        let opts = e.opts(false);
        collect_garbage(&mut e.conn, &opts)
    }
    .unwrap();

    assert_eq!(report.deleted, 0);
    assert_eq!(report.kept_referenced, 2);
    assert!(aakeep.exists() && bbkeep.exists());
}

#[test]
fn leaves_files_that_are_not_chunks_alone() {
    let mut e = env();
    let old = 2 * DAY;
    let files = [
        e.file_at(Path::new("a/b/xyz"), "misplaced", old), // valid id, wrong dir
        e.file_at(Path::new("a/b/ab.tmp"), "bad name", old),
        e.file_at(Path::new("README"), "top level", old),
        e.file_at(Path::new("a/b/c/abc"), "too deep", old),
        e.file_at(Path::new("lost+found/abc"), "foreign dir", old),
    ];

    let opts = e.opts(false);
    let report = collect_garbage(&mut e.conn, &opts).unwrap();

    assert_eq!(report.scanned, 0);
    assert_eq!(report.skipped_unknown, 5);
    assert_eq!(report.deleted, 0);
    for f in files {
        assert!(f.exists(), "{f:?} was deleted");
    }
}

#[test]
fn missing_upload_dir_is_an_error() {
    let mut e = env();
    let mut opts = e.opts(false);
    opts.upload_dir = e.upload.path().join("does-not-exist");

    assert!(collect_garbage(&mut e.conn, &opts).is_err());
}

#[test]
fn refuses_to_delete_when_no_record_references_a_chunk() {
    let mut e = env();
    let old = e.chunk("aaold", 2 * DAY);

    for dry_run in [true, false] {
        let opts = e.opts(dry_run);
        assert!(collect_garbage(&mut e.conn, &opts).is_err());
        assert!(old.exists());
    }
}

#[test]
fn an_accounts_folder_is_kept_by_its_own_records_only() {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        stored_bytes: i64,
    }

    let mut e = env();
    e.record(1, "a.cook", false, "aakept");
    e.record(2, "a.cook", false, "bbonly2,ccdamaged");
    // Counted wrong on purpose: what is there is counted again.
    diesel::sql_query(
        "INSERT INTO accounts (user_id, chunks_moved, stored_bytes) \
         VALUES (1, 1, 99999), (2, 1, 0), (3, 1, 5000)",
    )
    .execute(&mut e.conn)
    .unwrap();
    let old = 2 * DAY;
    let at = |rel: &str, age| e.file_at(&Path::new("users").join(rel), "x", age);
    let kept = [
        at("1/a/aakept", old),
        at("1/f/fresh", Duration::ZERO),
        at("2/b/bbonly2", old),
        at("2/c/ccdamaged.damaged", old),
        at("1/a/bbmisplaced", old),
        at("1/a/.upload-x", old),
    ];
    // Account 2's record does not keep a chunk account 1 no longer uses, and
    // neither do records of accounts that are gone.
    let deleted = [at("1/b/bbonly2", old), at("3/a/aakept", old)];

    let opts = e.opts(true);
    let dry = collect_garbage(&mut e.conn, &opts).unwrap();
    assert!(deleted.iter().all(|f| f.exists()));

    let opts = e.opts(false);
    let report = collect_garbage(&mut e.conn, &opts).unwrap();

    assert_eq!(report, dry);
    assert_eq!(report.deleted_ids, vec!["1/bbonly2", "3/aakept"]);
    assert_eq!(report.skipped_unknown, 2);
    assert!(kept.iter().all(|f| f.exists()));
    assert!(!deleted.iter().any(|f| f.exists()));
    let counted: Vec<i64> = diesel::sql_query("SELECT stored_bytes FROM accounts ORDER BY user_id")
        .load::<Row>(&mut e.conn)
        .unwrap()
        .into_iter()
        .map(|row| row.stored_bytes)
        .collect();
    assert_eq!(counted, vec![2048, 2048, 0]);
}

#[test]
fn an_accounts_folder_is_safe_from_a_wrong_database() {
    let mut e = env();
    let chunk = e.file_at(Path::new("users/1/a/aaold"), "x", 2 * DAY);
    let opts = e.opts(false);
    assert!(collect_garbage(&mut e.conn, &opts).is_err());
    assert!(chunk.exists());
}

#[test]
fn accounts_in_the_shared_tree_are_counted_again() {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        stored_bytes: i64,
    }

    let mut e = env();
    let big = "a".repeat(64);
    e.record(1, "a.cook", false, "abone,abboth");
    e.record(2, "a.cook", false, &format!("abboth,{big},gone"));
    for id in ["abone", "abboth", "abunused"] {
        e.chunk(id, 2 * DAY);
    }
    let path = e.chunk(&big, 2 * DAY);
    fs::write(path, vec![0; 5000]).unwrap();
    diesel::sql_query(
        "INSERT INTO accounts (user_id, stored_bytes) VALUES (1, 77), (2, 0), (3, 9)",
    )
    .execute(&mut e.conn)
    .unwrap();
    let mut counted = |dry_run| -> Vec<i64> {
        let opts = e.opts(dry_run);
        collect_garbage(&mut e.conn, &opts).unwrap();
        diesel::sql_query("SELECT stored_bytes FROM accounts ORDER BY user_id")
            .load::<Row>(&mut e.conn)
            .unwrap()
            .into_iter()
            .map(|row| row.stored_bytes)
            .collect()
    };
    assert_eq!(counted(true), vec![77, 0, 9]);
    assert_eq!(counted(false), vec![2048, 1024 + 5000, 0]);
}

/// `migrate-chunks --prepare` leaves folders that the server does not use yet.
#[test]
fn a_prepared_folder_is_cleaned_but_not_counted() {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        stored_bytes: i64,
    }

    let mut e = env();
    // "aanew" was uploaded after the folder was prepared, "aaold" was pruned.
    e.record(1, "a.cook", false, "aakept,aanew");
    let old = 2 * DAY;
    let mut kept = vec![e.chunk("aanew", old)];
    let mut deleted = Vec::new();
    for (id, files) in [("aakept", &mut kept), ("aaold", &mut deleted)] {
        let shared = e.chunk(id, old);
        let link = e.upload.path().join("users/1/a").join(id);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        fs::hard_link(&shared, &link).unwrap();
        files.extend([shared, link]);
    }
    diesel::sql_query("INSERT INTO accounts (user_id, stored_bytes) VALUES (1, 77)")
        .execute(&mut e.conn)
        .unwrap();

    // The second run starts from a count that is right already.
    for _ in 0..2 {
        let opts = e.opts(false);
        let report = collect_garbage(&mut e.conn, &opts).unwrap();
        assert!(report.errors.is_empty());
        assert!(kept.iter().all(|f| f.exists()));
        assert!(!deleted.iter().any(|f| f.exists()));
        let row: Row = diesel::sql_query("SELECT stored_bytes FROM accounts")
            .get_result(&mut e.conn)
            .unwrap();
        assert_eq!(row.stored_bytes, 2 * 1024);
    }
}
