//! `GET /metadata/history` returns what the journal holds for one path.
//!
//! Drives the real `metadata::stage()` over HTTP against a fresh sqlite file
//! per test.

use std::sync::Once;

use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rocket::http::{ContentType, Header as HttpHeader, Status};
use rocket::local::blocking::Client;
use rocket::serde::json::{json, Value};

const JWT_SECRET: &str = "history-test-secret";

/// The environment is read on every request and shared by every test in this
/// file, so it is set once, before any client exists.
static ENV: Once = Once::new();

/// Chunks a commit may name: the server refuses to record any it doesn't have.
const CHUNKS: [&str; 3] = ["aaaaaaaaaa", "bbbbbbbbbb", "cccccccccc"];

struct Server {
    client: Client,
    _db: tempfile::TempDir,
}

fn server() -> Server {
    ENV.call_once(|| {
        let upload = tempfile::TempDir::new().unwrap().keep();
        for id in CHUNKS {
            let dir = upload.join(&id[0..1]).join(&id[1..2]);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(id), id).unwrap();
        }
        std::env::set_var("UPLOAD_DIR", upload);
        std::env::set_var("JWT_SECRET", JWT_SECRET);
    });

    let db = tempfile::TempDir::new().unwrap();
    let url = db.path().join("server.sqlite3");
    let figment = rocket::Config::figment()
        .merge(("databases.metadata.url", url.to_str().unwrap()))
        .merge(("databases.metadata.timeout", 10));
    let rocket = rocket::custom(figment).attach(cooklang_sync_server::metadata::stage());

    Server {
        client: Client::tracked(rocket).expect("valid rocket instance"),
        _db: db,
    }
}

fn bearer(user_id: i32) -> HttpHeader<'static> {
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let token = encode(
        &Header::new(Algorithm::HS256),
        &json!({ "uid": user_id, "exp": exp }),
        &EncodingKey::from_secret(JWT_SECRET.as_bytes()),
    )
    .unwrap();
    HttpHeader::new("authorization", format!("Bearer {}", token))
}

impl Server {
    fn commit(&self, user_id: i32, path: &str, deleted: bool, chunk_ids: &str) -> i64 {
        let response = self
            .client
            .post("/metadata/commit?uuid=test-client")
            .header(ContentType::Form)
            .header(bearer(user_id))
            .body(format!(
                "path={}&deleted={}&chunk_ids={}",
                path, deleted, chunk_ids
            ))
            .dispatch();
        assert_eq!(response.status(), Status::Ok);
        let body: Value = response.into_json().expect("JSON body");
        body["Success"]
            .as_i64()
            .unwrap_or_else(|| panic!("expected Success, got {}", body))
    }

    /// `(id, deleted, chunk_ids)` of every record returned, in order.
    fn history(&self, user_id: i32, path: &str) -> Vec<(i64, bool, String)> {
        let response = self
            .client
            .get(format!("/metadata/history?path={}", path))
            .header(bearer(user_id))
            .dispatch();
        assert_eq!(response.status(), Status::Ok);
        let body: Value = response.into_json().expect("JSON body");
        body.as_array()
            .expect("a list")
            .iter()
            .map(|r| {
                (
                    r["id"].as_i64().unwrap(),
                    r["deleted"].as_bool().unwrap(),
                    r["chunk_ids"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }
}

#[test]
fn returns_every_version_oldest_first() {
    let server = server();
    let first = server.commit(1, "Soup.cook", false, "aaaaaaaaaa");
    let second = server.commit(1, "Soup.cook", false, "aaaaaaaaaa,bbbbbbbbbb");
    let third = server.commit(1, "Soup.cook", false, "cccccccccc");

    assert_eq!(
        server.history(1, "Soup.cook"),
        vec![
            (first, false, "aaaaaaaaaa".to_string()),
            (second, false, "aaaaaaaaaa,bbbbbbbbbb".to_string()),
            (third, false, "cccccccccc".to_string()),
        ]
    );
}

#[test]
fn keeps_deletes_and_what_came_after_them() {
    let server = server();
    let created = server.commit(1, "Soup.cook", false, "aaaaaaaaaa");
    let deleted = server.commit(1, "Soup.cook", true, "");
    let restored = server.commit(1, "Soup.cook", false, "aaaaaaaaaa");

    assert_eq!(
        server.history(1, "Soup.cook"),
        vec![
            (created, false, "aaaaaaaaaa".to_string()),
            (deleted, true, String::new()),
            (restored, false, "aaaaaaaaaa".to_string()),
        ]
    );
}

#[test]
fn returns_only_the_path_asked_for() {
    let server = server();
    let soup = server.commit(1, "Soups/Leek%20%26%20Potato.cook", false, "aaaaaaaaaa");
    server.commit(1, "Soups/Leek.cook", false, "bbbbbbbbbb");

    assert_eq!(
        server.history(1, "Soups/Leek%20%26%20Potato.cook"),
        vec![(soup, false, "aaaaaaaaaa".to_string())]
    );
    assert!(server.history(1, "Soups").is_empty());
    assert!(server.history(1, "Never.cook").is_empty());
}

#[test]
fn never_returns_another_users_records() {
    let server = server();
    server.commit(1, "Soup.cook", false, "aaaaaaaaaa");
    let theirs = server.commit(2, "Soup.cook", false, "bbbbbbbbbb");

    assert_eq!(
        server.history(2, "Soup.cook"),
        vec![(theirs, false, "bbbbbbbbbb".to_string())]
    );
    assert!(server.history(3, "Soup.cook").is_empty());
}

#[test]
fn refuses_a_request_without_a_token() {
    let server = server();

    let response = server
        .client
        .get("/metadata/history?path=Soup.cook")
        .dispatch();

    assert_eq!(response.status(), Status::Unauthorized);
}
