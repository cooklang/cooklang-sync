#![cfg(feature = "database_sqlite")]

//! What accounts can store and see of each other. Drives the real server over
//! HTTP.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use diesel::{Connection, QueryableByName, RunQueryDsl};
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rocket::http::{ContentType, Header as HttpHeader, Status};
use rocket::local::blocking::Client;
use rocket::serde::json::json;

const JWT_SECRET: &str = "chunk-upload-test-secret";

/// UPLOAD_DIR and the other settings are process-wide, so one server at a time.
static ENV: Mutex<()> = Mutex::new(());

struct Server {
    client: Client,
    upload: tempfile::TempDir,
    db: tempfile::TempDir,
    _env: MutexGuard<'static, ()>,
}

/// Accounts have folders of their own.
fn server(quota: Option<&str>) -> Server {
    start(quota, true)
}

/// As the server is by default.
fn shared_server(quota: Option<&str>) -> Server {
    start(quota, false)
}

fn start(quota: Option<&str>, user_folders: bool) -> Server {
    let env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let upload = tempfile::TempDir::new().unwrap();
    let db = tempfile::TempDir::new().unwrap();
    std::env::set_var("UPLOAD_DIR", upload.path());
    std::env::set_var("JWT_SECRET", JWT_SECRET);
    std::env::remove_var("SYNC_ENFORCEMENT");
    if user_folders {
        std::env::set_var("SYNC_USER_FOLDERS", "1");
    } else {
        std::env::remove_var("SYNC_USER_FOLDERS");
    }
    match quota {
        Some(quota) => std::env::set_var("SYNC_STORAGE_QUOTA_BYTES", quota),
        None => std::env::remove_var("SYNC_STORAGE_QUOTA_BYTES"),
    }

    let url = db.path().join("server.sqlite3");
    let figment = rocket::Config::figment()
        .merge(("databases.metadata.url", url.to_str().unwrap()))
        .merge(("databases.metadata.timeout", 10));
    let rocket = rocket::custom(figment)
        .attach(cooklang_sync_server::chunks::stage())
        .attach(cooklang_sync_server::metadata::stage());
    Server {
        client: Client::tracked(rocket).expect("valid rocket instance"),
        upload,
        db,
        _env: env,
    }
}

fn token(uid: i32) -> HttpHeader<'static> {
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let token = encode(
        &Header::new(Algorithm::HS256),
        &json!({ "uid": uid, "exp": exp }),
        &EncodingKey::from_secret(JWT_SECRET.as_bytes()),
    )
    .unwrap();
    HttpHeader::new("authorization", format!("Bearer {token}"))
}

fn id_of(content: &[u8], len: usize) -> String {
    use sha2::{Digest, Sha256};
    let hex: String = Sha256::digest(content)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    hex[..len].to_string()
}

/// The body clients since 0.2.0 send.
fn body(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    for (id, content) in parts {
        body.extend_from_slice(
            format!(
                "--bound\r\nContent-Disposition: form-data; name=\"{id}\"\r\n\
                 Content-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(content);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"--bound--\r\n");
    body
}

impl Server {
    fn post(&self, uri: &str, uid: i32, body: Vec<u8>) -> Status {
        self.client
            .post(uri.to_string())
            .header(
                "multipart/form-data; boundary=bound"
                    .parse::<ContentType>()
                    .unwrap(),
            )
            .header(token(uid))
            .body(body)
            .dispatch()
            .status()
    }

    fn upload(&self, uid: i32, parts: &[(&str, &[u8])]) -> Status {
        self.post("/chunks/upload", uid, body(parts))
    }

    fn file(&self, uid: i32, id: &str) -> PathBuf {
        let dir = self.upload.path().join("users").join(uid.to_string());
        dir.join(&id[0..1]).join(id)
    }

    fn stored(&self, uid: i32, id: &str) -> Option<Vec<u8>> {
        std::fs::read(self.file(uid, id)).ok()
    }

    /// Stores a chunk where servers up to 0.4.3 did.
    fn store_shared(&self, id: &str, content: &[u8]) -> PathBuf {
        let path = self.upload.path().join(&id[0..1]).join(&id[1..2]).join(id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }

    fn sql(&self, sql: &str) {
        diesel::sql_query(sql).execute(&mut self.conn()).unwrap();
    }

    fn conn(&self) -> cooklang_sync_server::gc::DbConnection {
        let url = self.db.path().join("server.sqlite3");
        cooklang_sync_server::gc::DbConnection::establish(url.to_str().unwrap()).unwrap()
    }

    /// The status and the body.
    fn commit_chunks(&self, uid: i32, path: &str, chunk_ids: &str) -> (Status, String) {
        let response = self
            .client
            .post("/metadata/commit?uuid=test")
            .header(ContentType::Form)
            .header(token(uid))
            .body(format!("path={path}&deleted=false&chunk_ids={chunk_ids}"))
            .dispatch();
        (
            response.status(),
            response.into_string().unwrap_or_default(),
        )
    }

    fn download(&self, uid: i32, id: &str) -> (Status, String) {
        let response = self
            .client
            .post("/chunks/download")
            .header(ContentType::Form)
            .header(token(uid))
            .body(format!("chunk_ids[]={id}"))
            .dispatch();
        (
            response.status(),
            response.into_string().unwrap_or_default(),
        )
    }

    fn list(&self, uid: i32, jid: i32) -> rocket::serde::json::Value {
        let uri = format!("/metadata/list?jid={jid}");
        let response = self.client.get(uri).header(token(uid)).dispatch();
        assert_eq!(response.status(), Status::Ok);
        assert_eq!(response.content_type(), Some(ContentType::JSON));
        rocket::serde::json::from_str(&response.into_string().unwrap()).unwrap()
    }

    /// Every file under the upload dir, unfinished ones included.
    fn files(&self) -> usize {
        fn count(dir: PathBuf) -> usize {
            std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .map(|p| if p.is_dir() { count(p) } else { 1 })
                .sum()
        }
        count(self.upload.path().to_path_buf())
    }

    fn commit(&self, path: &str, deleted: bool) -> Status {
        self.client
            .post("/metadata/commit?uuid=test")
            .header(ContentType::Form)
            .header(token(1))
            .body(format!("path={path}&deleted={deleted}&chunk_ids="))
            .dispatch()
            .status()
    }

    /// What `uid` is counted as storing.
    fn usage(&self, uid: i32) -> i64 {
        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = diesel::sql_types::BigInt)]
            total: i64,
        }
        diesel::sql_query(format!(
            "SELECT stored_bytes AS total FROM accounts WHERE user_id = {uid}"
        ))
        .get_result::<Row>(&mut self.conn())
        .unwrap()
        .total
    }
}

#[test]
fn stores_text_and_binary_chunks_under_their_hash() {
    let server = server(None);
    let photo = vec![0xffu8; 1024 * 1024];
    let (text, binary) = (id_of(b"Eggs\n", 10), id_of(&photo, 32));

    let status = server.upload(1, &[(&text, b"Eggs\n"), (&binary, &photo)]);

    assert_eq!(status, Status::Ok);
    assert_eq!(server.stored(1, &text).as_deref(), Some(&b"Eggs\n"[..]));
    assert_eq!(server.stored(1, &binary), Some(photo));
}

#[test]
fn refuses_content_that_does_not_match_its_id() {
    let server = server(None);
    let id = id_of(b"Eggs\n", 10);

    // Whether or not the chunk is stored already.
    assert_eq!(server.upload(2, &[(&id, b"Poison\n")]), Status::BadRequest);
    assert_eq!(server.files(), 0);

    assert_eq!(server.upload(1, &[(&id, b"Eggs\n")]), Status::Ok);
    assert_eq!(server.upload(2, &[(&id, b"Poison\n")]), Status::BadRequest);
    assert_eq!(server.upload(2, &[(&id, b"")]), Status::BadRequest);
    assert_eq!(server.stored(1, &id).as_deref(), Some(&b"Eggs\n"[..]));
}

#[test]
fn refuses_ids_too_short_to_name_one_content() {
    let server = server(None);
    // The digest does start with these digits.
    let digest = id_of(b"Eggs\n", 64);
    for len in [1, 2, 9, 11, 64] {
        assert_eq!(
            server.upload(1, &[(&digest[..len], b"Eggs\n")]),
            Status::BadRequest,
            "accepted {len} digits"
        );
    }
    assert_eq!(server.files(), 0);
}

#[test]
fn an_upload_cut_off_midway_leaves_the_stored_chunk_alone() {
    let server = server(None);
    let id = id_of(b"Eggs\n", 10);
    assert_eq!(server.upload(1, &[(&id, b"Eggs\n")]), Status::Ok);

    let mut cut = body(&[(&id, b"Eggs\n")]);
    cut.truncate(cut.len() - 14);
    assert_ne!(server.post("/chunks/upload", 2, cut), Status::Ok);

    assert_eq!(server.stored(1, &id).as_deref(), Some(&b"Eggs\n"[..]));
    assert_eq!(server.files(), 1);
}

#[test]
fn an_upload_cut_off_midway_keeps_the_chunks_that_arrived() {
    // A first sync larger than one request may be gets through only if every
    // attempt makes progress.
    let server = server(None);
    let (eggs, milk) = (id_of(b"Eggs\n", 10), id_of(b"Milk\n", 10));

    let mut cut = body(&[(&eggs, b"Eggs\n"), (&milk, b"Milk\n")]);
    cut.truncate(cut.len() - 14);
    assert_ne!(server.post("/chunks/upload", 1, cut), Status::Ok);

    assert!(server.stored(1, &eggs).is_some());
    assert!(server.stored(1, &milk).is_none());
}

#[test]
fn a_damaged_chunk_is_repaired_by_an_upload() {
    let server = server(None);
    let id = id_of(b"Eggs\n", 10);
    std::fs::create_dir_all(server.file(1, &id).parent().unwrap()).unwrap();
    std::fs::write(server.file(1, &id), "Poison\n").unwrap();

    assert_eq!(server.upload(1, &[(&id, b"Eggs\n")]), Status::Ok);

    assert_eq!(server.stored(1, &id).as_deref(), Some(&b"Eggs\n"[..]));
}

#[cfg(unix)]
#[test]
fn a_stored_chunk_that_cannot_be_touched_is_rewritten() {
    // A commit reports such a chunk missing, because it cannot show the
    // garbage collection that the chunk is in use. The upload must fix that.
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, SystemTime};

    let server = server(None);
    let id = id_of(b"Eggs\n", 10);
    assert_eq!(server.upload(1, &[(&id, b"Eggs\n")]), Status::Ok);
    let old = SystemTime::now() - Duration::from_secs(48 * 60 * 60);
    let file = std::fs::File::options()
        .write(true)
        .open(server.file(1, &id))
        .unwrap();
    file.set_modified(old).unwrap();
    std::fs::set_permissions(server.file(1, &id), std::fs::Permissions::from_mode(0o444)).unwrap();

    assert_eq!(server.upload(1, &[(&id, b"Eggs\n")]), Status::Ok);

    let modified = std::fs::metadata(server.file(1, &id))
        .unwrap()
        .modified()
        .unwrap();
    assert!(modified > old + Duration::from_secs(47 * 60 * 60));
}

#[test]
fn the_route_of_0_1_clients_is_gone() {
    let server = server(None);
    let id = id_of(b"Eggs\n", 10);
    let status = server.post("/chunks/", 1, body(&[(&id, b"Eggs\n")]));
    assert_eq!(status, Status::NotFound);
    assert_eq!(server.files(), 0);
}

#[test]
fn an_account_cannot_store_more_than_its_quota() {
    let server = server(Some("3000"));
    let lines: Vec<(String, Vec<u8>)> = (0..4)
        .map(|i| format!("line {i}\n").into_bytes())
        .map(|line| (id_of(&line, 10), line))
        .collect();
    let part = |i: usize| (lines[i].0.as_str(), lines[i].1.as_slice());

    // Each counts for 1024 bytes.
    assert_eq!(server.upload(1, &[part(0), part(1)]), Status::Ok);
    assert_eq!(server.usage(1), 2048);
    assert_eq!(server.upload(1, &[part(2)]), Status::InsufficientStorage);
    assert!(server.stored(1, part(2).0).is_none());
    assert_eq!(server.usage(1), 2048, "a refused upload is not counted");

    // What the account has already takes no more space.
    assert_eq!(server.upload(1, &[part(0), part(0)]), Status::Ok);
    assert_eq!(server.usage(1), 2048);

    // Another account has its own quota, also for the same content.
    assert_eq!(server.upload(2, &[part(0), part(3)]), Status::Ok);
    assert_eq!(server.usage(2), 2048);
}

#[test]
fn a_quota_of_zero_is_no_quota() {
    let server = server(Some("0"));
    let photo = vec![1u8; 1024 * 1024];
    assert_eq!(
        server.upload(1, &[(&id_of(&photo, 32), &photo)]),
        Status::Ok
    );
    assert_eq!(
        server.usage(1),
        1024 * 1024,
        "counted, so it can be turned on later"
    );
}

#[test]
fn a_failed_write_is_not_counted() {
    let server = server(None);
    let id = id_of(b"Eggs\n", 10);
    // A file where the chunk's folder has to go.
    let dir = server.file(1, &id).parent().unwrap().to_owned();
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::write(dir, "").unwrap();

    assert_eq!(
        server.upload(1, &[(&id, b"Eggs\n")]),
        Status::InternalServerError
    );

    assert_eq!(server.usage(1), 0);
}

#[test]
fn commits_of_paths_outside_the_sync_folder_are_refused() {
    let server = server(None);
    for path in [
        "../x.cook",
        "a/../../x.cook",
        "/tmp/x.cook",
        "..%5Cx.cook",
        "C:%5Cx.cook",
        "",
    ] {
        for deleted in [false, true] {
            assert_eq!(server.commit(path, deleted), Status::BadRequest, "{path:?}");
        }
    }
    assert_eq!(server.commit("Soups/Borscht.cook", false), Status::Ok);
    assert_eq!(server.commit(".obsidian/notes.md", true), Status::Ok);
}

#[test]
fn unsafe_paths_stored_earlier_are_not_listed_and_can_be_deleted() {
    let server = server(None);
    server.sql(
        "INSERT INTO file_records (user_id, path, deleted, chunk_ids) \
         VALUES (1, '../x.cook', 0, ''), (1, 'y.cook', 0, '')",
    );

    let list = server.list(1, 0);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["path"], "y.cook");
    // A client that has the record already commits this until it succeeds.
    assert_eq!(server.commit("../x.cook", true), Status::Ok);
    assert_eq!(server.commit("../x.cook", false), Status::BadRequest);
}

#[test]
fn an_account_cannot_find_out_or_read_what_another_stores() {
    let server = server(None);
    let id = id_of(b"My secret\n", 10);
    assert_eq!(server.upload(1, &[(&id, b"My secret\n")]), Status::Ok);
    assert_eq!(server.commit_chunks(1, "a.cook", &id).0, Status::Ok);
    assert!(server.download(1, &id).1.contains("My secret"));

    // The same answers as for a line nobody has.
    let nobodys = id_of(b"Nobody has this\n", 10);
    for id in [&id, &nobodys] {
        let need = format!("{{\"NeedChunks\":\"{id}\"}}");
        assert_eq!(server.commit_chunks(2, "a.cook", id), (Status::Ok, need));
        assert_eq!(server.download(2, id).0, Status::NotFound);
        let one = server
            .client
            .get(format!("/chunks/{id}"))
            .header(token(2))
            .dispatch();
        assert_eq!(one.status(), Status::NotFound);
    }
}

#[test]
fn the_first_sync_moves_an_accounts_own_chunks() {
    let server = server(None);
    let [eggs, milk, salt] = [&b"Eggs\n"[..], b"Milk\n", b"Salt\n"].map(|c| id_of(c, 10));
    let shared = server.store_shared(&eggs, b"Eggs\n");
    server.store_shared(&milk, b"Milk\n");
    server.store_shared(&salt, b"Salt\n");
    server.sql(&format!(
        "INSERT INTO file_records (user_id, path, deleted, chunk_ids) VALUES \
         (1, 'a.cook', 0, '{eggs}'), (1, 'a.cook', 0, '{milk}'), (2, 'b.cook', 0, '{eggs},{salt}')"
    ));

    // Every version stays readable, and nobody else's chunk is.
    assert!(server.download(1, &eggs).1.contains("Eggs"));
    assert!(server.download(1, &milk).1.contains("Milk"));
    assert_eq!(server.download(1, &salt).0, Status::NotFound);
    assert_eq!(server.usage(1), 2048);

    // Files are linked, so a change by one account must not reach the other.
    assert!(server.download(2, &eggs).1.contains("Eggs"));
    std::fs::remove_file(server.file(1, &eggs)).unwrap();
    assert_eq!(server.upload(1, &[(&eggs, b"Eggs\n")]), Status::Ok);
    assert_eq!(server.stored(2, &eggs).as_deref(), Some(&b"Eggs\n"[..]));

    // Once moved, the shared tree is not looked at again.
    std::fs::remove_file(shared).unwrap();
    assert!(server.download(2, &eggs).1.contains("Eggs"));
    assert!(server
        .commit_chunks(1, "c.cook", &salt)
        .1
        .contains("NeedChunks"));
}

#[test]
fn a_chunk_damaged_before_the_move_is_sent_but_asked_for_again() {
    // Clients up to 0.7.0 end their sync if a chunk is missing.
    let server = server(None);
    let id = id_of(b"Eggs\n", 10);
    let shared = server.store_shared(&id, b"Poison\n");
    server.sql(&format!(
        "INSERT INTO file_records (user_id, path, deleted, chunk_ids) VALUES \
         (1, 'a.cook', 0, '{id}'), (2, 'a.cook', 0, '{id}')"
    ));

    assert!(server.download(1, &id).1.contains("Poison"));
    assert!(server.download(2, &id).1.contains("Poison"));

    assert!(server
        .commit_chunks(1, "b.cook", &id)
        .1
        .contains("NeedChunks"));
    assert_eq!(server.upload(1, &[(&id, b"Eggs\n")]), Status::Ok);
    assert!(server.commit_chunks(1, "b.cook", &id).1.contains("Success"));
    assert!(server.download(1, &id).1.contains("Eggs"));
    // Not in place: the file is linked from elsewhere.
    assert_eq!(std::fs::read(shared).unwrap(), b"Poison\n");
    assert!(server.download(2, &id).1.contains("Poison"));
}

#[test]
fn records_have_a_limit_but_a_file_can_always_be_deleted() {
    let server = server(None);
    // Read on every commit; this server holds the lock on the environment.
    std::env::set_var("SYNC_RECORDS_QUOTA_BYTES", "250");
    let commits = [
        server.commit("a.cook", false),
        server.commit("b.cook", false),
        server.commit("c.cook", false),
        server.commit("a.cook", true),
        server.commit("a.cook", false),
        server.commit("never-there.cook", true),
    ];
    std::env::remove_var("SYNC_RECORDS_QUOTA_BYTES");

    let full = Status::InsufficientStorage;
    assert_eq!(
        commits,
        [Status::Ok, Status::Ok, full, Status::Ok, full, full]
    );
}

#[test]
fn a_padded_chunk_list_is_refused() {
    let server = server(None);
    let padded = server.commit_chunks(1, "a.cook", ",,,,,,,,");
    assert_eq!(padded.0, Status::BadRequest);
}

#[test]
fn a_long_list_arrives_whole_and_in_order() {
    let server = server(None);
    // More records than are read at once, some of them long.
    server.sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1300) \
         INSERT INTO file_records (user_id, path, deleted, chunk_ids) \
         SELECT 1, 'f' || i || '.cook', 0, \
                CASE WHEN i % 400 = 0 THEN hex(zeroblob(400000)) ELSE 'a' || i END FROM n",
    );

    let list = server.list(1, 0);
    let list = list.as_array().unwrap();
    let ids: Vec<i64> = list.iter().map(|r| r["id"].as_i64().unwrap()).collect();
    assert_eq!(ids, (1..=1300).collect::<Vec<_>>());
    assert_eq!(list[399]["chunk_ids"].as_str().unwrap().len(), 800_000);
    assert_eq!(server.list(1, 1299).as_array().unwrap().len(), 1);
    assert_eq!(server.list(1, 1300), json!([]));
    assert_eq!(server.list(2, 0), json!([]));
}

#[test]
fn a_poll_with_an_overlong_uuid_is_refused() {
    let server = server(None);
    let poll = |uuid: &str| {
        let uri = format!("/metadata/poll?seconds=0&uuid={uuid}");
        server.client.get(uri).header(token(1)).dispatch().status()
    };
    assert_eq!(poll(&"x".repeat(64)), Status::Ok);
    assert_eq!(poll(&"x".repeat(65)), Status::BadRequest);
}

#[test]
fn a_delete_is_stored_without_the_chunks_it_names() {
    let server = server(None);
    assert_eq!(server.commit("a.cook", false), Status::Ok);
    let response = server
        .client
        .post("/metadata/commit?uuid=test")
        .header(ContentType::Form)
        .header(token(1))
        .body("path=a.cook&deleted=true&chunk_ids=a1b2,a1b2,a1b2")
        .dispatch();
    assert_eq!(response.status(), Status::Ok);
    assert_eq!(server.list(1, 0)[0]["chunk_ids"], "");
}

#[test]
fn chunks_of_a_file_that_is_not_complete_are_not_kept_in_use() {
    use std::time::{Duration, SystemTime};
    let server = server(None);
    let [eggs, milk] = [&b"Eggs\n"[..], b"Milk\n"].map(|c| id_of(c, 10));
    let day = Duration::from_secs(24 * 60 * 60);
    let age = || {
        let modified = std::fs::metadata(server.file(1, &eggs))
            .unwrap()
            .modified()
            .unwrap();
        SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default()
    };
    assert_eq!(server.upload(1, &[(&eggs, b"Eggs\n")]), Status::Ok);
    let file = std::fs::File::options()
        .write(true)
        .open(server.file(1, &eggs))
        .unwrap();
    file.set_modified(SystemTime::now() - 2 * day).unwrap();

    let both = format!("{eggs},{milk}");
    assert!(server
        .commit_chunks(1, "a.cook", &both)
        .1
        .contains("NeedChunks"));
    assert!(age() > day);
    assert_eq!(server.upload(1, &[(&milk, b"Milk\n")]), Status::Ok);
    assert!(server
        .commit_chunks(1, "a.cook", &both)
        .1
        .contains("Success"));
    assert!(age() < day);
}

#[test]
fn an_empty_upload_dir_does_not_lose_an_accounts_chunks() {
    let server = server(None);
    let id = id_of(b"Eggs\n", 10);
    server.sql(&format!(
        "INSERT INTO file_records (user_id, path, deleted, chunk_ids) VALUES (1, 'a.cook', 0, '{id}')"
    ));
    assert_eq!(server.download(1, &id).0, Status::InternalServerError);

    // The right folder is back.
    server.store_shared(&id, b"Eggs\n");
    assert!(server.download(1, &id).1.contains("Eggs"));
}

#[test]
fn chunks_stay_in_the_shared_tree_by_default() {
    let server = shared_server(None);
    let old = id_of(b"Old\n", 10);
    server.store_shared(&old, b"Old\n");
    let eggs = id_of(b"Eggs\n", 10);

    let both = format!("{old},{eggs}");
    let (_, answer) = server.commit_chunks(1, "a.cook", &both);
    assert!(answer.contains("NeedChunks") && answer.contains(&eggs) && !answer.contains(&old));
    assert_eq!(server.upload(1, &[(&eggs, b"Bacon\n")]), Status::BadRequest);
    assert_eq!(server.upload(1, &[(&eggs, b"Eggs\n")]), Status::Ok);
    assert!(server
        .commit_chunks(1, "a.cook", &both)
        .1
        .contains("Success"));
    assert!(server.download(1, &eggs).1.contains("Eggs"));
    assert!(server.download(1, &old).1.contains("Old"));

    let shared = |id: &str| {
        server
            .upload
            .path()
            .join(&id[0..1])
            .join(&id[1..2])
            .join(id)
    };
    assert_eq!(std::fs::read(shared(&eggs)).unwrap(), b"Eggs\n");
    assert!(!server.upload.path().join("users").exists());

    // A chunk that was damaged is repaired in place.
    std::fs::write(shared(&eggs), b"damaged").unwrap();
    assert_eq!(server.upload(1, &[(&eggs, b"Eggs\n")]), Status::Ok);
    assert_eq!(std::fs::read(shared(&eggs)).unwrap(), b"Eggs\n");
}

#[test]
fn the_quota_covers_uploads_to_the_shared_tree() {
    let server = shared_server(Some("2048"));
    let [a, b, c] = [&b"a\n"[..], b"b\n", b"c\n"].map(|c| (id_of(c, 10), c));
    assert_eq!(server.upload(1, &[(&a.0, a.1), (&b.0, b.1)]), Status::Ok);
    assert_eq!(server.upload(1, &[(&a.0, a.1)]), Status::Ok);
    assert_eq!(
        server.upload(1, &[(&c.0, c.1)]),
        Status::InsufficientStorage
    );
    assert_eq!(server.upload(2, &[(&c.0, c.1)]), Status::Ok);
}

#[test]
fn turning_user_folders_on_moves_accounts_and_off_leaves_them() {
    let server = shared_server(None);
    let eggs = id_of(b"Eggs\n", 10);
    assert_eq!(server.upload(1, &[(&eggs, b"Eggs\n")]), Status::Ok);
    assert!(server
        .commit_chunks(1, "a.cook", &eggs)
        .1
        .contains("Success"));
    assert_eq!(server.stored(1, &eggs), None);

    std::env::set_var("SYNC_USER_FOLDERS", "1");
    assert!(server.download(1, &eggs).1.contains("Eggs"));
    assert!(server.stored(1, &eggs).is_some());
    let milk = id_of(b"Milk\n", 10);
    assert_eq!(server.upload(1, &[(&milk, b"Milk\n")]), Status::Ok);

    // `milk` is only in the folder, so the account has to stay there.
    std::env::remove_var("SYNC_USER_FOLDERS");
    assert!(server.download(1, &milk).1.contains("Milk"));
    assert_eq!(server.download(2, &milk).0, Status::NotFound);
}

#[test]
fn there_are_no_limits_by_default() {
    let server = shared_server(None);
    assert_eq!(server.commit("a.cook", false), Status::Ok);
    server.sql("UPDATE accounts SET stored_bytes = 1000000000000, record_bytes = 1000000000000");
    let eggs = id_of(b"Eggs\n", 10);
    assert_eq!(server.upload(1, &[(&eggs, b"Eggs\n")]), Status::Ok);
    assert!(server
        .commit_chunks(1, "b.cook", &eggs)
        .1
        .contains("Success"));
}

#[test]
fn prepared_folders_are_not_used_until_accounts_are_moved() {
    use cooklang_sync_server::migrate::{migrate, MigrateOptions};
    let server = shared_server(None);
    let [eggs, milk] = [&b"Eggs\n"[..], b"Milk\n"].map(|c| id_of(c, 10));
    assert_eq!(server.upload(1, &[(&eggs, b"Eggs\n")]), Status::Ok);
    assert!(server
        .commit_chunks(1, "a.cook", &eggs)
        .1
        .contains("Success"));
    let opts = MigrateOptions {
        prepare: true,
        ..Default::default()
    };
    migrate(&mut server.conn(), server.upload.path(), opts, |_| ()).unwrap();
    assert!(server.stored(1, &eggs).is_some());

    // Goes to the shared tree, where the account still is.
    assert_eq!(server.upload(1, &[(&milk, b"Milk\n")]), Status::Ok);
    assert!(server
        .commit_chunks(1, "b.cook", &milk)
        .1
        .contains("Success"));
    assert_eq!(server.stored(1, &milk), None);

    std::env::set_var("SYNC_USER_FOLDERS", "1");
    assert!(server.download(1, &milk).1.contains("Milk"));
    assert!(server.download(1, &eggs).1.contains("Eggs"));
    assert!(server.stored(1, &milk).is_some());
    std::env::remove_var("SYNC_USER_FOLDERS");
}
