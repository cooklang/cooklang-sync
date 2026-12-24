#![cfg(feature = "database_sqlite")]

//! Chunk garbage collection against a real sqlite file and upload dir.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use cooklang_sync_server::gc::{collect_garbage, DbConnection, GcOptions};
use diesel::{Connection, RunQueryDsl};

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
    diesel::sql_query(
        "CREATE TABLE file_records (
           id INTEGER PRIMARY KEY NOT NULL,
           user_id INTEGER NOT NULL,
           path VARCHAR NOT NULL,
           deleted BOOL DEFAULT 0 NOT NULL,
           chunk_ids VARCHAR NOT NULL)",
    )
    .execute(&mut conn)
    .unwrap();
    diesel::sql_query(
        "CREATE TABLE chunk_usage (
           user_id INTEGER NOT NULL,
           chunk_id VARCHAR NOT NULL,
           size BIGINT NOT NULL,
           PRIMARY KEY (user_id, chunk_id))",
    )
    .execute(&mut conn)
    .unwrap();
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
fn deleted_chunks_no_longer_count_against_a_quota() {
    #[derive(diesel::QueryableByName)]
    struct Row {
        #[diesel(sql_type = diesel::sql_types::Text)]
        chunk_id: String,
    }

    let mut e = env();
    e.record(1, "a.cook", false, "aakept");
    e.chunk("aakept", 2 * DAY);
    e.chunk("orphan", 2 * DAY);
    diesel::sql_query(
        "INSERT INTO chunk_usage VALUES (1, 'aakept', 1024), (1, 'orphan', 1024), (2, 'orphan', 1024)",
    )
    .execute(&mut e.conn)
    .unwrap();
    let counted = |conn: &mut DbConnection| -> Vec<String> {
        diesel::sql_query("SELECT chunk_id FROM chunk_usage ORDER BY chunk_id")
            .load::<Row>(conn)
            .unwrap()
            .into_iter()
            .map(|row| row.chunk_id)
            .collect()
    };

    let dry_run = e.opts(true);
    collect_garbage(&mut e.conn, &dry_run).unwrap();
    assert_eq!(counted(&mut e.conn).len(), 3, "a dry run changes nothing");

    let opts = e.opts(false);
    let report = collect_garbage(&mut e.conn, &opts).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!(counted(&mut e.conn), vec!["aakept"]);
}
