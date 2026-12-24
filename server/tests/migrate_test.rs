#![cfg(feature = "database_sqlite")]

//! Moving chunks into account folders, from the database an older server left.

use std::path::{Path, PathBuf};

use cooklang_sync_server::migrate::{migrate, DbConnection, MigrateOptions, MigrateReport};
use diesel::connection::SimpleConnection;
use diesel::{Connection, QueryableByName, RunQueryDsl};
use diesel_migrations::{embed_migrations, EmbeddedMigrations, MigrationHarness};
use sha2::{Digest, Sha256};

const MIGRATIONS: EmbeddedMigrations = embed_migrations!("src/metadata/migrations/sqlite");

#[derive(QueryableByName, Debug, PartialEq)]
struct Account {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    user_id: i32,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    chunks_moved: bool,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    stored_bytes: i64,
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    record_bytes: i64,
}

struct Env {
    conn: DbConnection,
    upload: tempfile::TempDir,
}

fn id_of(content: &str) -> String {
    let digest = Sha256::digest(content);
    digest.iter().take(5).map(|b| format!("{b:02x}")).collect()
}

/// Two accounts, as server 0.4.3 stored them.
fn env() -> Env {
    let mut conn = DbConnection::establish(":memory:").unwrap();
    for name in [
        "2024-01-31-141105_create_files",
        "2026-04-14-100000_file_records_user_path_index",
    ] {
        let sql = Path::new("src/metadata/migrations/sqlite")
            .join(name)
            .join("up.sql");
        conn.batch_execute(&std::fs::read_to_string(sql).unwrap())
            .unwrap();
        let version = name.split('_').next().unwrap().replace('-', "");
        conn.batch_execute(&format!(
            "CREATE TABLE IF NOT EXISTS __diesel_schema_migrations (
               version VARCHAR(50) PRIMARY KEY NOT NULL,
               run_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP);
             INSERT INTO __diesel_schema_migrations (version) VALUES ('{version}')"
        ))
        .unwrap();
    }
    let e = Env {
        conn,
        upload: tempfile::TempDir::new().unwrap(),
    };
    let mut e = e;
    e.store("eggs", "eggs");
    e.store("milk", "milk");
    e.store("salt", "not salt");
    let ids = |of: &[&str]| of.iter().map(|c| id_of(c)).collect::<Vec<_>>().join(",");
    for (user, path, deleted, chunks) in [
        (1, "a.cook", 0, ids(&["eggs", "gone"])),
        (1, "a.cook", 1, String::new()),
        (2, "\u{e9}.cook", 0, ids(&["eggs", "milk", "salt"])),
    ] {
        e.conn
            .batch_execute(&format!(
                "INSERT INTO file_records (user_id, path, deleted, chunk_ids) \
                 VALUES ({user}, '{path}', {deleted}, '{chunks}')"
            ))
            .unwrap();
    }
    e
}

impl Env {
    fn shared(&self, name: &str) -> PathBuf {
        let id = id_of(name);
        self.upload.path().join(&id[0..1]).join(&id[1..2]).join(id)
    }

    fn store(&mut self, name: &str, content: &str) {
        let path = self.shared(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn of(&self, user_id: i32, name: &str) -> PathBuf {
        let id = id_of(name);
        self.upload
            .path()
            .join(format!("users/{user_id}"))
            .join(&id[0..1])
            .join(id)
    }

    fn run(&mut self, back: bool, dry_run: bool) -> MigrateReport {
        let opts = MigrateOptions {
            back,
            dry_run,
            ..Default::default()
        };
        migrate(&mut self.conn, self.upload.path(), opts, |_| ()).unwrap()
    }

    fn prepare(&mut self) -> MigrateReport {
        let opts = MigrateOptions {
            prepare: true,
            ..Default::default()
        };
        migrate(&mut self.conn, self.upload.path(), opts, |_| ()).unwrap()
    }

    fn accounts(&mut self) -> Vec<Account> {
        diesel::sql_query("SELECT * FROM accounts ORDER BY user_id")
            .load(&mut self.conn)
            .unwrap()
    }
}

#[test]
fn a_dry_run_works_on_the_database_of_the_old_server() {
    let mut e = env();
    let report = e.run(false, true);
    assert_eq!((report.moved, report.damaged, report.missing), (2, 1, 1));
    assert!(!e.upload.path().join("users").exists());

    // Moving for real would hide the chunks from a server that still runs.
    let opts = MigrateOptions::default();
    assert!(migrate(&mut e.conn, e.upload.path(), opts, |_| ()).is_err());
}

#[test]
fn moves_every_account_and_back() {
    let mut e = env();
    let dry = e.run(false, true);
    e.conn.run_pending_migrations(MIGRATIONS).unwrap();
    assert_eq!(e.run(false, false), dry);

    let account = |user_id, stored_bytes, record_bytes| Account {
        user_id,
        chunks_moved: true,
        stored_bytes,
        record_bytes,
    };
    assert_eq!(
        e.accounts(),
        vec![
            account(1, 1024, 2 * 106 + 21),
            account(2, 3 * 1024, 107 + 32)
        ]
    );
    assert!(e.of(1, "eggs").exists() && e.of(2, "eggs").exists() && e.of(2, "milk").exists());
    assert!(!e.of(1, "milk").exists() && !e.of(2, "salt").exists());
    assert_eq!(e.run(false, false).skipped, 2);

    // Uploaded since, and the shared tree was removed.
    let new = e.of(1, "new");
    std::fs::create_dir_all(new.parent().unwrap()).unwrap();
    std::fs::write(new, "new").unwrap();
    std::fs::remove_file(e.shared("eggs")).unwrap();
    e.run(true, false);

    for name in ["eggs", "milk", "new"] {
        assert_eq!(std::fs::read_to_string(e.shared(name)).unwrap(), name);
    }
    assert!(e.accounts().iter().all(|a| !a.chunks_moved));
    assert_eq!(e.run(false, false).moved, 2);
}

#[test]
fn an_account_without_a_folder_is_moved_again_after_going_back() {
    let mut e = env();
    e.conn.run_pending_migrations(MIGRATIONS).unwrap();
    let sql = "INSERT INTO accounts (user_id, chunks_moved) VALUES (3, 1)";
    e.conn.batch_execute(sql).unwrap();

    e.run(true, false);

    // The old server stores a file for it.
    e.store("new", "new");
    let sql = "INSERT INTO file_records (user_id, path, deleted, chunk_ids) VALUES (3, 'n', 0, ";
    e.conn
        .batch_execute(&format!("{sql}'{}')", id_of("new")))
        .unwrap();
    e.run(false, false);
    assert!(e.of(3, "new").exists());
}

#[test]
fn a_wrong_upload_dir_does_not_lose_chunks() {
    let mut e = env();
    e.conn.run_pending_migrations(MIGRATIONS).unwrap();
    let empty = tempfile::TempDir::new().unwrap();
    let opts = MigrateOptions::default();
    assert!(migrate(&mut e.conn, empty.path(), opts, |_| ()).is_err());
    assert!(e.accounts().iter().all(|a| !a.chunks_moved));

    // Even an account that was marked can be put right.
    let sql = "UPDATE accounts SET chunks_moved = 1, stored_bytes = 0";
    e.conn.batch_execute(sql).unwrap();
    assert_eq!(e.run(false, false).moved, 2);
    assert!(e.of(2, "milk").exists());
    assert_eq!(e.accounts()[1].stored_bytes, 3 * 1024);
}

#[test]
fn a_dry_run_reports_accounts_with_too_many_records() {
    let mut e = env();
    let sql = "INSERT INTO file_records (user_id, path, deleted, chunk_ids) \
               VALUES (5, 'x', 0, printf('%.*c', 210000000, ','))";
    e.conn.batch_execute(sql).unwrap();
    assert_eq!(e.run(false, true).over_quota, vec![5]);
}

#[test]
fn the_job_only_moves_chunks_once_the_setting_is_on() {
    let run = |args: &[&str], setting: &str| {
        let dir = tempfile::TempDir::new().unwrap();
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_migrate-chunks"))
            .args(args)
            .current_dir(dir.path())
            .env("SYNC_USER_FOLDERS", setting)
            .env("UPLOAD_DIR", dir.path())
            .env("ROCKET_DATABASES", "{metadata={url=\"db.sqlite3\"}}")
            .output()
            .unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };
    let refused = "SYNC_USER_FOLDERS is off";
    assert!(run(&[], "").contains(refused));
    // These get as far as the empty database.
    assert!(!run(&["--dry-run"], "").contains(refused));
    assert!(!run(&["--back"], "").contains(refused));
    assert!(!run(&["--prepare"], "").contains(refused));
    assert!(run(&["--prepare", "--back"], "").contains("exclude"));
    assert!(!run(&[], "1").contains(refused));
}

#[test]
fn preparing_links_the_chunks_and_moves_nobody() {
    let mut e = env();
    e.conn.run_pending_migrations(MIGRATIONS).unwrap();
    let before = e.accounts();

    let report = e.prepare();
    assert_eq!((report.moved, report.linked, report.copied), (2, 4, 0));
    assert!(e.of(1, "eggs").exists() && e.of(2, "milk").exists());
    assert_eq!(e.accounts(), before);
    assert_eq!(e.prepare().linked, 0);
    // Nothing else is left behind.
    let names = |dir: &Path| -> Vec<_> {
        let entries = std::fs::read_dir(dir).unwrap();
        entries.map(|entry| entry.unwrap().file_name()).collect()
    };
    let users = e.upload.path().join("users");
    assert_eq!(names(&users).len(), 2);
    let is_temporary = |n: &std::ffi::OsString| n.to_string_lossy().starts_with(".upload");
    assert!(!names(e.upload.path()).iter().any(is_temporary));

    // Meanwhile a file is added, and a damaged chunk repaired as an upload
    // does it: by putting a new file in its place.
    e.store("new", "new");
    let sql = "INSERT INTO file_records (user_id, path, deleted, chunk_ids) VALUES (1, 'n', 0, ";
    e.conn
        .batch_execute(&format!("{sql}'{}')", id_of("new")))
        .unwrap();
    std::fs::remove_file(e.shared("salt")).unwrap();
    e.store("salt", "salt");

    let report = e.run(false, false);
    assert_eq!((report.moved, report.linked, report.damaged), (2, 2, 0));
    assert_eq!(std::fs::read_to_string(e.of(1, "new")).unwrap(), "new");
    assert_eq!(std::fs::read_to_string(e.of(2, "salt")).unwrap(), "salt");
    let damaged = e.of(2, "salt").with_extension("damaged");
    assert!(!damaged.exists());
    let accounts = e.accounts();
    assert!(accounts.iter().all(|a| a.chunks_moved));
    let stored: Vec<_> = accounts.iter().map(|a| a.stored_bytes).collect();
    assert_eq!(stored, [2 * 1024, 3 * 1024]);

    // Accounts that were moved are left alone.
    assert_eq!(e.prepare().skipped, 2);
}
