#![cfg(feature = "database_sqlite")]

//! Chunks are shared by all accounts, so an upload must never change what
//! another account downloads. Drives the real server over HTTP.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use diesel::{Connection, QueryableByName, RunQueryDsl};
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rocket::http::{ContentType, Header as HttpHeader, Status};
use rocket::local::blocking::Client;
use rocket::serde::json::json;

const JWT_SECRET: &str = "chunk-upload-test-secret";

/// UPLOAD_DIR and the quota are process-wide, so one server at a time.
static ENV: Mutex<()> = Mutex::new(());

struct Server {
    client: Client,
    upload: tempfile::TempDir,
    db: tempfile::TempDir,
    _env: MutexGuard<'static, ()>,
}

fn server(quota: Option<&str>) -> Server {
    let env = ENV.lock().unwrap_or_else(|e| e.into_inner());
    let upload = tempfile::TempDir::new().unwrap();
    let db = tempfile::TempDir::new().unwrap();
    std::env::set_var("UPLOAD_DIR", upload.path());
    std::env::set_var("JWT_SECRET", JWT_SECRET);
    std::env::remove_var("SYNC_ENFORCEMENT");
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
            .header("multipart/form-data; boundary=bound".parse::<ContentType>().unwrap())
            .header(token(uid))
            .body(body)
            .dispatch()
            .status()
    }

    fn upload(&self, uid: i32, parts: &[(&str, &[u8])]) -> Status {
        self.post("/chunks/upload", uid, body(parts))
    }

    fn file(&self, id: &str) -> PathBuf {
        self.upload.path().join(&id[0..1]).join(&id[1..2]).join(id)
    }

    fn stored(&self, id: &str) -> Option<Vec<u8>> {
        std::fs::read(self.file(id)).ok()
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
        let url = self.db.path().join("server.sqlite3");
        let mut conn =
            cooklang_sync_server::gc::DbConnection::establish(url.to_str().unwrap()).unwrap();
        diesel::sql_query(format!(
            "SELECT CAST(COALESCE(SUM(size), 0) AS BIGINT) AS total \
             FROM chunk_usage WHERE user_id = {uid}"
        ))
        .get_result::<Row>(&mut conn)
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
    assert_eq!(server.stored(&text).as_deref(), Some(&b"Eggs\n"[..]));
    assert_eq!(server.stored(&binary), Some(photo));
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
    assert_eq!(server.stored(&id).as_deref(), Some(&b"Eggs\n"[..]));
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

    assert_eq!(server.stored(&id).as_deref(), Some(&b"Eggs\n"[..]));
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

    assert!(server.stored(&eggs).is_some());
    assert!(server.stored(&milk).is_none());
}

#[test]
fn a_damaged_chunk_is_repaired_by_an_upload() {
    let server = server(None);
    let id = id_of(b"Eggs\n", 10);
    std::fs::create_dir_all(server.file(&id).parent().unwrap()).unwrap();
    std::fs::write(server.file(&id), "Poison\n").unwrap();

    assert_eq!(server.upload(1, &[(&id, b"Eggs\n")]), Status::Ok);

    assert_eq!(server.stored(&id).as_deref(), Some(&b"Eggs\n"[..]));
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
    let file = std::fs::File::options().write(true).open(server.file(&id)).unwrap();
    file.set_modified(old).unwrap();
    std::fs::set_permissions(server.file(&id), std::fs::Permissions::from_mode(0o444)).unwrap();

    assert_eq!(server.upload(1, &[(&id, b"Eggs\n")]), Status::Ok);

    let modified = std::fs::metadata(server.file(&id)).unwrap().modified().unwrap();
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
    assert!(server.stored(part(2).0).is_none());
    assert_eq!(server.usage(1), 2048, "a refused upload is not counted");

    // What is stored already takes no more space, whoever sends it.
    assert_eq!(server.upload(1, &[part(0), part(0)]), Status::Ok);
    assert_eq!(server.upload(2, &[part(0)]), Status::Ok);
    assert_eq!((server.usage(1), server.usage(2)), (2048, 0));

    // Another account has its own quota.
    assert_eq!(server.upload(2, &[part(3)]), Status::Ok);
}

#[test]
fn a_quota_of_zero_is_no_quota() {
    let server = server(Some("0"));
    let photo = vec![1u8; 1024 * 1024];
    assert_eq!(server.upload(1, &[(&id_of(&photo, 32), &photo)]), Status::Ok);
    assert_eq!(server.usage(1), 1024 * 1024, "counted, so it can be turned on later");
}

#[test]
fn a_failed_write_is_not_counted() {
    let server = server(None);
    let id = id_of(b"Eggs\n", 10);
    // A file where the chunk's folder has to go.
    std::fs::write(server.upload.path().join(&id[0..1]), "").unwrap();

    assert_eq!(server.upload(1, &[(&id, b"Eggs\n")]), Status::InternalServerError);

    assert_eq!(server.usage(1), 0);
}

#[test]
fn commits_of_paths_outside_the_sync_folder_are_refused() {
    let server = server(None);
    for path in ["../x.cook", "a/../../x.cook", "/tmp/x.cook", "..%5Cx.cook", "C:%5Cx.cook", ""] {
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
    let url = server.db.path().join("server.sqlite3");
    let mut conn =
        cooklang_sync_server::gc::DbConnection::establish(url.to_str().unwrap()).unwrap();
    diesel::sql_query(
        "INSERT INTO file_records (user_id, path, deleted, chunk_ids) \
         VALUES (1, '../x.cook', 0, ''), (1, 'y.cook', 0, '')",
    )
    .execute(&mut conn)
    .unwrap();
    let list = || {
        let response = server.client.get("/metadata/list?jid=0").header(token(1)).dispatch();
        response.into_string().unwrap()
    };

    assert!(!list().contains("x.cook") && list().contains("y.cook"));
    // A client that has the record already commits this until it succeeds.
    assert_eq!(server.commit("../x.cook", true), Status::Ok);
    assert_eq!(server.commit("../x.cook", false), Status::BadRequest);
}
