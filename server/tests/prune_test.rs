#![cfg(feature = "database_sqlite")]

//! Version pruning against a real sqlite file, followed by chunk GC.

use std::fs::{self, File};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use cooklang_sync_server::gc::{collect_garbage, GcOptions};
use cooklang_sync_server::prune::{prune_versions, DbConnection, PruneOptions};
use diesel::sql_types::{Bool, Integer, Text};
use diesel::{Connection, QueryableByName, RunQueryDsl};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(QueryableByName, Debug, PartialEq)]
struct Row {
    #[diesel(sql_type = Integer)]
    id: i32,
    #[diesel(sql_type = Text)]
    path: String,
    #[diesel(sql_type = Bool)]
    deleted: bool,
    #[diesel(sql_type = Text)]
    chunk_ids: String,
}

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

    fn rows(&mut self) -> Vec<Row> {
        diesel::sql_query("SELECT id, path, deleted, chunk_ids FROM file_records ORDER BY id")
            .load(&mut self.conn)
            .unwrap()
    }

    fn chunk(&self, id: &str) -> PathBuf {
        let path = self
            .upload
            .path()
            .join(Path::new(&id[0..1]).join(&id[1..2]).join(id));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, id).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - 2 * DAY)
            .unwrap();
        path
    }

    fn prune(&mut self, keep: u32, dry_run: bool) -> cooklang_sync_server::prune::PruneReport {
        let opts = PruneOptions {
            keep: NonZeroU32::new(keep).unwrap(),
            dry_run,
        };
        prune_versions(&mut self.conn, &opts).unwrap()
    }
}

fn row(id: i32, path: &str, deleted: bool, chunk_ids: &str) -> Row {
    Row {
        id,
        path: path.into(),
        deleted,
        chunk_ids: chunk_ids.into(),
    }
}

#[test]
fn prunes_old_versions_then_gc_collects_their_chunks() {
    let mut e = env();
    e.record(1, "a.cook", false, "aa1,shared"); // 1
    e.record(1, "a.cook", false, "aa1,shared"); // 2, unchanged re-commit
    e.record(1, "a.cook", false, "aa2,shared"); // 3
    e.record(1, "a.cook", false, "aa3,shared"); // 4
    e.record(1, "b.cook", false, "bb1"); // 5
    e.record(1, "b.cook", true, ""); // 6
    e.record(2, "a.cook", false, "aa1"); // 7, other user keeps aa1 alive

    let chunks: Vec<_> = ["aa1", "aa2", "aa3", "shared", "bb1"]
        .iter()
        .map(|id| e.chunk(id))
        .collect();

    let report = e.prune(2, false);
    assert_eq!(report.files, 3);
    assert_eq!(report.rows, 7);
    assert_eq!(report.files_pruned, 1);
    assert_eq!(report.rows_deleted, 2);
    assert_eq!(
        e.rows(),
        vec![
            row(3, "a.cook", false, "aa2,shared"),
            row(4, "a.cook", false, "aa3,shared"),
            row(5, "b.cook", false, "bb1"),
            row(6, "b.cook", true, ""),
            row(7, "a.cook", false, "aa1"),
        ]
    );

    // b.cook's delete is not a version, so its last content stays
    // restorable.
    let report = e.prune(1, false);
    assert_eq!(report.rows_deleted, 1);
    assert_eq!(
        e.rows(),
        vec![
            row(4, "a.cook", false, "aa3,shared"),
            row(5, "b.cook", false, "bb1"),
            row(6, "b.cook", true, ""),
            row(7, "a.cook", false, "aa1"),
        ]
    );

    let gc = GcOptions {
        upload_dir: e.upload.path().to_path_buf(),
        min_age: DAY,
        dry_run: false,
    };
    let report = collect_garbage(&mut e.conn, &gc).unwrap();
    assert_eq!(report.deleted_ids, vec!["aa2"]);
    let [aa1, aa2, aa3, shared, bb1] = &chunks[..] else {
        unreachable!()
    };
    assert!(aa1.exists() && aa3.exists() && shared.exists() && bb1.exists());
    assert!(!aa2.exists());
}

#[test]
fn dry_run_reports_but_deletes_nothing() {
    let mut e = env();
    e.record(1, "a.cook", false, "aa1");
    e.record(1, "a.cook", false, "aa2");
    e.record(1, "a.cook", false, "aa3");

    let dry = e.prune(1, true);
    assert_eq!(dry.rows_deleted, 2);
    assert_eq!(e.rows().len(), 3);

    let real = e.prune(1, false);
    assert_eq!(dry, real);
    assert_eq!(e.rows(), vec![row(3, "a.cook", false, "aa3")]);
}

#[test]
fn deletes_more_rows_than_one_batch() {
    let mut e = env();
    for i in 0..1200 {
        e.record(1, "a.cook", false, &format!("c{i}"));
    }

    let report = e.prune(3, false);
    assert_eq!(report.rows_deleted, 1197);
    let ids: Vec<i32> = e.rows().into_iter().map(|r| r.id).collect();
    assert_eq!(ids, vec![1198, 1199, 1200]);
}
