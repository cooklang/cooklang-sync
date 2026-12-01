//! Clients up to 0.6.2 do not sync HEIC, HEIF, WebP, AVIF or GIF files, yet
//! they download them from newer clients and record them. Their disk walk
//! then skips the type, so they take the file for deleted and commit a
//! delete, which every other device applies. The server ignores such a
//! delete and answers success, so the old client stops retrying.
//!
//! Drives the real `metadata::stage()` over HTTP against a fresh sqlite file
//! per test.

use std::sync::Once;

use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rocket::http::{ContentType, Header as HttpHeader, Status};
use rocket::local::blocking::Client;
use rocket::serde::json::{json, Value};

const JWT_SECRET: &str = "old-client-deletes-test-secret";

/// `JWT_SECRET` is read from the environment on every request. Every test in
/// this file uses the same value, so it is set once, before any client exists.
static ENV: Once = Once::new();

struct Server {
    client: Client,
    token: String,
    _db: tempfile::TempDir,
}

fn server() -> Server {
    ENV.call_once(|| std::env::set_var("JWT_SECRET", JWT_SECRET));

    let db = tempfile::TempDir::new().unwrap();
    let url = db.path().join("server.sqlite3");
    let figment = rocket::Config::figment()
        .merge(("databases.metadata.url", url.to_str().unwrap()))
        .merge(("databases.metadata.timeout", 10));
    let rocket = rocket::custom(figment).attach(cooklang_sync_server::metadata::stage());
    let client = Client::tracked(rocket).expect("valid rocket instance");

    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let token = encode(
        &Header::new(Algorithm::HS256),
        &json!({ "uid": 1, "exp": exp }),
        &EncodingKey::from_secret(JWT_SECRET.as_bytes()),
    )
    .unwrap();

    Server {
        client,
        token,
        _db: db,
    }
}

impl Server {
    /// Commits `path` the way the client does, and returns the id the server
    /// answers with. `version` is the `x-client-version` header, if any.
    fn commit(&self, version: Option<&str>, path: &str, deleted: bool) -> i32 {
        let mut request = self
            .client
            .post("/metadata/commit?uuid=test-client")
            .header(ContentType::Form)
            .header(HttpHeader::new(
                "authorization",
                format!("Bearer {}", self.token),
            ))
            // An empty chunk list needs no upload: the server always has it.
            .body(format!("path={}&deleted={}&chunk_ids=", path, deleted));
        if let Some(version) = version {
            request = request.header(HttpHeader::new("x-client-version", version.to_string()));
        }

        let response = request.dispatch();
        assert_eq!(response.status(), Status::Ok);
        let body: Value = response.into_json().expect("JSON body");
        body["Success"]
            .as_i64()
            .unwrap_or_else(|| panic!("expected Success, got {}", body)) as i32
    }

    /// The record for `path` that clients download, `(id, deleted)`:
    /// `/metadata/list` returns only the newest record for each path.
    fn latest(&self, path: &str) -> (i32, bool) {
        let response = self
            .client
            .get("/metadata/list?jid=0")
            .header(HttpHeader::new(
                "authorization",
                format!("Bearer {}", self.token),
            ))
            .dispatch();
        assert_eq!(response.status(), Status::Ok);
        let body: Value = response.into_json().expect("JSON body");

        let records: Vec<(i32, bool)> = body
            .as_array()
            .expect("a list")
            .iter()
            .filter(|r| r["path"] == path)
            .map(|r| {
                (
                    r["id"].as_i64().unwrap() as i32,
                    r["deleted"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(records.len(), 1, "one record for {}", path);
        records[0]
    }
}

#[test]
fn a_delete_from_0_6_2_of_a_heic_image_is_ignored() {
    let server = server();
    // iPhones name photos in capitals.
    let created = server.commit(Some("0.6.3"), "IMG_0001.HEIC", false);

    let answered = server.commit(Some("0.6.2"), "IMG_0001.HEIC", true);

    assert_eq!(answered, created, "answers with the record the file has");
    assert_eq!(server.latest("IMG_0001.HEIC"), (created, false));
}

#[test]
fn a_delete_from_an_older_client_of_each_new_type_is_ignored() {
    let server = server();

    for path in ["a.webp", "b.heic", "c.heif", "d.avif", "e.gif"] {
        let created = server.commit(Some("0.6.3"), path, false);

        server.commit(Some("0.5.0"), path, true);

        assert_eq!(server.latest(path), (created, false), "{}", path);
    }
}

#[test]
fn a_delete_without_a_version_header_is_ignored() {
    // Clients before 0.4.12 send no version.
    let server = server();
    let created = server.commit(Some("0.6.3"), "photo.webp", false);

    server.commit(None, "photo.webp", true);

    assert_eq!(server.latest("photo.webp"), (created, false));
}

#[test]
fn a_delete_with_an_unreadable_version_is_ignored() {
    let server = server();
    let created = server.commit(Some("0.6.3"), "photo.webp", false);

    server.commit(Some("not-a-version"), "photo.webp", true);

    assert_eq!(server.latest("photo.webp"), (created, false));
}

#[test]
fn a_delete_from_a_client_that_syncs_the_type_is_applied() {
    let server = server();

    for version in ["0.6.3", "0.6.10", "0.7.0", "1.0.0"] {
        let path = format!("photo-{}.webp", version);
        let created = server.commit(Some("0.6.3"), &path, false);

        let deleted = server.commit(Some(version), &path, true);

        assert_ne!(deleted, created, "{}", version);
        assert_eq!(server.latest(&path), (deleted, true), "{}", version);
    }
}

#[test]
fn a_delete_from_0_6_2_of_a_type_it_syncs_is_applied() {
    let server = server();

    for path in ["photo.png", "photo.JPG", "Pancakes.cook"] {
        let created = server.commit(Some("0.6.2"), path, false);

        let deleted = server.commit(Some("0.6.2"), path, true);

        assert_ne!(deleted, created, "{}", path);
        assert_eq!(server.latest(path), (deleted, true), "{}", path);
    }
}
