//! `/chunks/download` answers 404 when a requested chunk is gone (e.g.
//! garbage-collected after the client listed), instead of panicking.

use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rocket::http::{ContentType, Header as HttpHeader, Status};
use rocket::local::blocking::Client;
use rocket::serde::json::json;

const JWT_SECRET: &str = "chunk-download-test-secret";

// One test only: UPLOAD_DIR and JWT_SECRET are process-wide.
#[test]
fn download_returns_404_for_missing_chunk_and_streams_present_ones() {
    let upload = tempfile::TempDir::new().unwrap();
    let db = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(upload.path().join("a/b")).unwrap();
    std::fs::write(upload.path().join("a/b/abpresent"), "hello").unwrap();
    std::env::set_var("UPLOAD_DIR", upload.path());
    std::env::set_var("JWT_SECRET", JWT_SECRET);
    std::env::remove_var("SYNC_ENFORCEMENT");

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

    let url = db.path().join("server.sqlite3");
    let figment = rocket::Config::figment()
        .merge(("databases.metadata.url", url.to_str().unwrap()))
        .merge(("databases.metadata.timeout", 10));
    let rocket = rocket::custom(figment)
        .attach(cooklang_sync_server::chunks::stage())
        .attach(cooklang_sync_server::metadata::stage());
    let client = Client::tracked(rocket).expect("valid rocket instance");
    let download = |body: &str| {
        client
            .post("/chunks/download")
            .header(ContentType::Form)
            .header(HttpHeader::new("authorization", format!("Bearer {token}")))
            .body(body)
            .dispatch()
    };

    let missing = download("chunk_ids[]=abpresent&chunk_ids[]=cdmissing");
    assert_eq!(missing.status(), Status::NotFound);

    let present = download("chunk_ids[]=abpresent");
    assert_eq!(present.status(), Status::Ok);
    let body = present.into_string().unwrap();
    assert!(body.contains("hello"), "body: {body}");
    assert!(body.contains("abpresent"), "body: {body}");
}
