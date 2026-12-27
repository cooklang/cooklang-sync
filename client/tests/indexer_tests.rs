//! Integration tests for `cooklang_sync_client::indexer::check_index_once`.
//!
//! Each test creates a fresh `TempDir`, drops files into it, runs
//! `check_index_once`, and asserts the resulting state of `file_records`.

mod common;

use cooklang_sync_client::connection::get_connection;
use cooklang_sync_client::errors::SyncError;
use cooklang_sync_client::indexer::check_index_once;
use cooklang_sync_client::models::{CreateForm, FileRecord};
use cooklang_sync_client::registry;
use cooklang_sync_client::schema::file_records;
use diesel::prelude::*;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use tempfile::TempDir;
use time::OffsetDateTime;

const NS: i32 = 1;

/// Build an empty storage tempdir the indexer can scan.
fn storage_dir() -> TempDir {
    TempDir::new().expect("tempdir")
}

fn write(storage: &TempDir, rel: &str, bytes: &[u8]) -> PathBuf {
    let full = storage.path().join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&full, bytes).unwrap();
    full
}

#[test]
fn check_index_once_records_new_file() {
    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();
    write(&storage, "recipes/soup.cook", b"title: Soup\n");

    let changed = check_index_once(&pool, storage.path(), NS).expect("scan");
    assert!(changed, "new file must cause an update");

    let conn = &mut get_connection(&pool).unwrap();
    let live = registry::non_deleted(conn, NS).unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].path, "recipes/soup.cook");
    assert!(!live[0].deleted);
    assert!(live[0].jid.is_none(), "indexer records are always unsynced");
    assert!(live[0].size > 0);
    assert_eq!(live[0].namespace_id, NS, "row must be scoped to the requested namespace");
}

#[test]
fn check_index_once_is_noop_when_nothing_changed() {
    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();
    write(&storage, "a.cook", b"hello");

    assert!(check_index_once(&pool, storage.path(), NS).unwrap());
    assert!(!check_index_once(&pool, storage.path(), NS).unwrap(),
        "second scan with no FS changes must return false");

    let conn = &mut get_connection(&pool).unwrap();
    let rows: i64 = file_records::table
        .count()
        .get_result(conn)
        .unwrap();
    assert_eq!(rows, 1, "no duplicate row appended on no-op scan");
}

#[test]
fn check_index_once_appends_a_new_row_when_file_is_modified() {
    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();
    let path = write(&storage, "a.cook", b"v1");
    assert!(check_index_once(&pool, storage.path(), NS).unwrap());

    // Rewrite content with a different size and advance mtime by >=1 second
    // so truncate_to_seconds still produces a distinguishable value.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(&path, b"v2-longer").unwrap();

    assert!(check_index_once(&pool, storage.path(), NS).unwrap());

    let conn = &mut get_connection(&pool).unwrap();
    let rows: Vec<FileRecord> = file_records::table
        .filter(file_records::path.eq("a.cook"))
        .select(FileRecord::as_select())
        .order(file_records::id.asc())
        .load(conn)
        .unwrap();
    assert_eq!(rows.len(), 2, "modified file => new CreateForm appended, not in-place update");
    // The test deliberately changed BOTH the content length and the mtime, so
    // both signals must differ; asserting each catches regressions where only
    // one diff path survives.
    assert_ne!(rows[0].size, rows[1].size);
    assert!(
        rows[1].modified_at > rows[0].modified_at,
        "mtime must strictly advance after the >=1.1s sleep; if equal, either the \
         sleep was too short or truncate_to_seconds collapsed both readings"
    );

    // non_deleted yields the newer row.
    let live = registry::non_deleted(conn, NS).unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].id, rows[1].id);
}

#[test]
fn check_index_once_records_delete_when_file_is_removed() {
    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();
    let path = write(&storage, "gone.cook", b"bye");
    assert!(check_index_once(&pool, storage.path(), NS).unwrap());

    fs::remove_file(&path).unwrap();
    assert!(check_index_once(&pool, storage.path(), NS).unwrap());

    let conn = &mut get_connection(&pool).unwrap();
    let live = registry::non_deleted(conn, NS).unwrap();
    assert!(live.is_empty(), "removed file must be absent from non_deleted");

    let rows: Vec<FileRecord> = file_records::table
        .filter(file_records::path.eq("gone.cook"))
        .select(FileRecord::as_select())
        .order(file_records::id.asc())
        .load(conn)
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!(!rows[0].deleted);
    assert!(rows[1].deleted);
}

#[test]
fn check_index_once_skips_ineligible_files_and_recurses_into_subdirs() {
    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();

    // eligible (chunker::is_text / is_binary):
    write(&storage, "top.cook", b"a");
    write(&storage, "nested/dir/inner.md", b"b");
    write(&storage, "photo.jpg", &[0xff, 0xd8, 0xff]);
    write(&storage, "IMG_0001.HEIC", b"ftypheic");
    write(&storage, "web.webp", b"RIFF");
    // ineligible extensions:
    write(&storage, "notes.txt", b"c");
    write(&storage, "script.rs", b"d");

    assert!(check_index_once(&pool, storage.path(), NS).unwrap());

    let conn = &mut get_connection(&pool).unwrap();
    let mut paths: Vec<String> = registry::non_deleted(conn, NS)
        .unwrap()
        .into_iter()
        .map(|r| r.path)
        .collect();
    paths.sort();
    assert_eq!(paths, vec![
        "IMG_0001.HEIC".to_string(),
        "nested/dir/inner.md".to_string(),
        "photo.jpg".to_string(),
        "top.cook".to_string(),
        "web.webp".to_string(),
    ]);
}

#[test]
fn check_index_once_indexes_dotfiles_on_the_is_text_allowlist() {
    // Pins current chunker::is_text behavior: `.shopping-list`,
    // `.shopping-checked`, `.bookmarks` are explicitly allowed even though
    // they have no extension and start with a dot.
    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();

    write(&storage, ".shopping-list", b"milk");
    write(&storage, ".hidden-random", b"not included");

    assert!(check_index_once(&pool, storage.path(), NS).unwrap());

    let conn = &mut get_connection(&pool).unwrap();
    let mut paths: Vec<String> = registry::non_deleted(conn, NS)
        .unwrap()
        .into_iter()
        .map(|r| r.path)
        .collect();
    paths.sort();
    assert_eq!(paths, vec![".shopping-list".to_string()]);
}

#[cfg(unix)]
#[test]
fn check_index_once_skips_symlinks() {
    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();

    let target = write(&storage, "real.cook", b"r");
    let link = storage.path().join("link.cook");
    symlink(&target, &link).expect("symlink");

    assert!(check_index_once(&pool, storage.path(), NS).unwrap());

    let conn = &mut get_connection(&pool).unwrap();
    let mut paths: Vec<String> = registry::non_deleted(conn, NS)
        .unwrap()
        .into_iter()
        .map(|r| r.path)
        .collect();
    paths.sort();
    assert_eq!(paths, vec!["real.cook".to_string()],
        "symlink entry must be skipped by filter_eligible");
}

#[test]
fn check_index_once_does_not_tombstone_just_downloaded_file() {
    // Regression test for https://github.com/cooklang/cooklang-sync/issues/18.
    //
    // The downloader inserts FileRecord rows using forward-slash paths from
    // server responses. The indexer builds its on-disk view by walking the
    // filesystem and converting Path values to strings. If the indexer keys
    // paths differently from the downloader, `compare_records` treats the
    // same file as both "missing on disk" (-> DeleteForm) and "new on disk"
    // (-> CreateForm), which uploads a tombstone to the server. On Windows
    // this destroys recipes on first sync.
    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();

    // Simulate what the downloader does: write the file to disk with a
    // forward-slash relative path and insert a non-deleted FileRecord
    // with the same forward-slash path (this is the server's canonical form).
    let rel = "plats/pates-carbo.cook";
    let content = b"-- a recipe --";
    let full = write(&storage, rel, content);

    let modified_at = {
        let meta = fs::metadata(&full).expect("stat file");
        let m = OffsetDateTime::from(meta.modified().expect("modified mtime"));
        m.replace_nanosecond(0).unwrap_or(m) // match build_file_record's truncate_to_seconds
    };

    {
        let conn = &mut get_connection(&pool).unwrap();
        let form = CreateForm {
            jid: Some(42), // downloaded records carry a server jid
            path: rel.to_string(),
            deleted: false,
            size: content.len() as i64,
            modified_at,
            namespace_id: NS,
        };
        registry::create(conn, &vec![form]).expect("seed registry");
    }

    // Run the indexer's filesystem-vs-registry comparison.
    check_index_once(&pool, storage.path(), NS).expect("check_index_once");

    // The downloaded file must still be the only active row, and it must
    // not have been soft-deleted by a spurious DeleteForm.
    let conn = &mut get_connection(&pool).unwrap();
    let live = registry::non_deleted(conn, NS).unwrap();
    assert_eq!(live.len(), 1, "expected exactly one active row, got {:?}", live);
    assert_eq!(live[0].path, rel);
    assert!(!live[0].deleted, "downloaded file must not be soft-deleted by the indexer");
}

/// Seeds the registry the way the downloader does: a live row that carries a
/// server jid, for a file another client committed.
fn seed_downloaded(pool: &cooklang_sync_client::connection::ConnectionPool, rel: &str, size: i64) {
    let conn = &mut get_connection(pool).unwrap();
    let form = CreateForm {
        jid: Some(42),
        path: rel.to_string(),
        deleted: false,
        size,
        modified_at: OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap(),
        namespace_id: NS,
    };
    registry::create(conn, &vec![form]).expect("seed registry");
}

#[test]
fn check_index_once_does_not_tombstone_a_downloaded_file_of_a_type_it_does_not_index() {
    // A newer client can sync a file type this one does not know. The
    // downloader saves it and records it, but the disk walk skips it, so the
    // comparison saw a recorded file "missing from disk" and committed a
    // delete: the older client removed the file from every device. That is
    // what 0.6.2 did to the HEIC and WebP images 0.6.3 started to sync.
    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();
    let rel = "photos/IMG_0001.jxl";
    write(&storage, rel, b"not an indexed type");
    seed_downloaded(&pool, rel, 19);

    assert!(
        !check_index_once(&pool, storage.path(), NS).unwrap(),
        "nothing changed for the types this client indexes"
    );

    let conn = &mut get_connection(&pool).unwrap();
    let rows: Vec<FileRecord> = file_records::table
        .filter(file_records::path.eq(rel))
        .select(FileRecord::as_select())
        .load(conn)
        .unwrap();
    assert_eq!(rows.len(), 1, "no delete row may be added, got {:?}", rows);
    assert!(!rows[0].deleted);
    assert_eq!(rows[0].jid, Some(42), "nothing left to upload for the file");
}

#[test]
fn check_index_once_leaves_a_recorded_file_of_an_unindexed_type_alone_when_it_is_gone() {
    // Changes to a type this client does not index are another client's to
    // report, a delete included: the walk could not have seen the file either
    // way, so its absence says nothing.
    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();
    seed_downloaded(&pool, "IMG_0001.jxl", 19);

    assert!(!check_index_once(&pool, storage.path(), NS).unwrap());

    let conn = &mut get_connection(&pool).unwrap();
    let live = registry::non_deleted(conn, NS).unwrap();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].path, "IMG_0001.jxl");
}

#[test]
fn check_index_once_still_tombstones_an_indexed_type_next_to_an_unindexed_one() {
    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();
    write(&storage, "IMG_0001.jxl", b"not an indexed type");
    seed_downloaded(&pool, "IMG_0001.jxl", 19);
    seed_downloaded(&pool, "gone.cook", 3);

    assert!(check_index_once(&pool, storage.path(), NS).unwrap());

    let conn = &mut get_connection(&pool).unwrap();
    let live: Vec<String> = registry::non_deleted(conn, NS)
        .unwrap()
        .into_iter()
        .map(|r| r.path)
        .collect();
    assert_eq!(live, vec!["IMG_0001.jxl".to_string()]);
}

#[test]
fn check_index_once_on_empty_dir_is_noop() {
    let (pool, _dir) = common::fresh_client_pool();
    let storage = TempDir::new().expect("tempdir");

    let changed = check_index_once(&pool, storage.path(), 1).expect("check_index_once");
    assert!(!changed, "empty dir must return Ok(false)");

    let conn = &mut get_connection(&pool).expect("checkout");
    let rows = registry::non_deleted(conn, 1).expect("non_deleted");
    assert!(rows.is_empty(), "empty dir must not produce any registry rows");
}

/// Paths recorded as deleted, whether or not the server knows yet.
fn tombstones(pool: &cooklang_sync_client::connection::ConnectionPool) -> Vec<String> {
    let conn = &mut get_connection(pool).unwrap();
    let mut paths: Vec<String> = file_records::table
        .filter(file_records::deleted.eq(true))
        .select(file_records::path)
        .load(conn)
        .unwrap();
    paths.sort();
    paths
}

// A disconnected share or drive looks like a folder whose files were all
// deleted. Taking it for that deletes them from every device.

#[test]
fn check_index_once_fails_without_deleting_when_the_folder_is_gone() {
    let (pool, _db_dir) = common::fresh_client_pool();
    let share = storage_dir();
    let storage = share.path().join("recipes");
    fs::create_dir(&storage).unwrap();
    fs::write(storage.join("a.cook"), b"a").unwrap();
    assert!(check_index_once(&pool, &storage, NS).unwrap());

    fs::remove_dir_all(&storage).unwrap();

    let err = check_index_once(&pool, &storage, NS).expect_err("a missing folder is an error");
    assert!(
        matches!(&err, SyncError::IoError { source, .. } if source.kind() == std::io::ErrorKind::NotFound),
        "got {err:?}"
    );
    assert!(tombstones(&pool).is_empty());
}

#[test]
fn check_index_once_fails_without_deleting_when_the_folder_is_a_bare_mountpoint() {
    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();
    let a = write(&storage, "a.cook", b"a");
    let b = write(&storage, "b.cook", b"b");
    assert!(check_index_once(&pool, storage.path(), NS).unwrap());

    fs::remove_file(a).unwrap();
    fs::remove_file(b).unwrap();
    // Finder leaves one behind; it says nothing about the recipes.
    write(&storage, ".DS_Store", b"x");

    let err = check_index_once(&pool, storage.path(), NS).expect_err("an emptied folder is an error");
    assert!(
        matches!(&err, SyncError::IoError { source, .. } if source.kind() == std::io::ErrorKind::NotFound),
        "got {err:?}"
    );
    assert!(tombstones(&pool).is_empty());
}

#[test]
fn check_index_once_deletes_everything_when_a_subfolder_shows_the_folder_is_there() {
    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();
    let a = write(&storage, "soups/a.cook", b"a");
    let b = write(&storage, "soups/b.cook", b"b");
    assert!(check_index_once(&pool, storage.path(), NS).unwrap());

    fs::remove_file(a).unwrap();
    fs::remove_file(b).unwrap();

    assert!(check_index_once(&pool, storage.path(), NS).unwrap());
    assert_eq!(tombstones(&pool), ["soups/a.cook", "soups/b.cook"]);
}

#[cfg(unix)]
#[test]
fn check_index_once_keeps_files_of_a_subfolder_it_cannot_read() {
    use std::os::unix::fs::PermissionsExt;

    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();
    write(&storage, "soups/a.cook", b"a");
    // Shares the prefix, not the folder.
    let gone = write(&storage, "soups-old.cook", b"b");
    assert!(check_index_once(&pool, storage.path(), NS).unwrap());

    let soups = storage.path().join("soups");
    fs::remove_file(gone).unwrap();
    fs::set_permissions(&soups, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(&soups).is_ok() {
        return; // root reads it anyway
    }
    let scan = check_index_once(&pool, storage.path(), NS);
    fs::set_permissions(&soups, fs::Permissions::from_mode(0o755)).unwrap();

    assert!(scan.unwrap());
    assert_eq!(tombstones(&pool), ["soups-old.cook"]);
}

#[test]
fn check_index_once_counts_synced_dotfiles_as_content() {
    let (pool, _db_dir) = common::fresh_client_pool();
    let storage = storage_dir();
    write(&storage, ".shopping-list", b"eggs");
    let gone = write(&storage, "a.cook", b"a");
    assert!(check_index_once(&pool, storage.path(), NS).unwrap());

    fs::remove_file(gone).unwrap();

    assert!(check_index_once(&pool, storage.path(), NS).unwrap());
    assert_eq!(tombstones(&pool), ["a.cook"]);
}
