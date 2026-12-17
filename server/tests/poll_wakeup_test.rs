//! A commit wakes the other devices of the same user, and only those.
//!
//! Drives the real `metadata::stage()` over HTTP against a fresh sqlite file
//! per test. Every poll here asks for far longer than a wake-up takes, so a
//! poll that ends early was woken and one that runs to the end was not.

use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use rocket::http::{ContentType, Header as HttpHeader, Status};
use rocket::local::asynchronous::Client;
use rocket::serde::json::json;
use rocket::tokio::{spawn, task::JoinHandle, time::sleep};

const JWT_SECRET: &str = "poll-test-secret";

const ALICE: i32 = 1;
const BOB: i32 = 2;

/// How long a poll that should be woken asks for.
const LONG: u64 = 20;
/// Well above a wake-up on a slow runner, well below `LONG`.
const SOON: Duration = Duration::from_secs(8);

static ENV: Once = Once::new();

struct Server {
    client: Arc<Client>,
    _db: tempfile::TempDir,
}

async fn server() -> Server {
    ENV.call_once(|| std::env::set_var("JWT_SECRET", JWT_SECRET));

    let db = tempfile::TempDir::new().unwrap();
    let url = db.path().join("server.sqlite3");
    let figment = rocket::Config::figment()
        .merge(("databases.metadata.url", url.to_str().unwrap()))
        .merge(("databases.metadata.timeout", 10));
    let rocket = rocket::custom(figment).attach(cooklang_sync_server::metadata::stage());

    Server {
        client: Arc::new(
            Client::untracked(rocket)
                .await
                .expect("valid rocket instance"),
        ),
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
    /// Starts a poll and gives it time to reach the server. The handle
    /// returns how long the poll took.
    async fn start_poll(&self, user_id: i32, uuid: &str, seconds: u64) -> JoinHandle<Duration> {
        let client = Arc::clone(&self.client);
        let uri = format!("/metadata/poll?seconds={}&uuid={}", seconds, uuid);
        let poll = spawn(async move {
            let started = Instant::now();
            let response = client.get(uri).header(bearer(user_id)).dispatch().await;
            assert_eq!(response.status(), Status::Ok);
            started.elapsed()
        });
        sleep(Duration::from_millis(500)).await;
        poll
    }

    /// Commits a new file. The path must be new: the server ignores a commit
    /// that changes nothing.
    async fn commit(&self, user_id: i32, uuid: &str, path: &str) {
        let response = self
            .client
            .post(format!("/metadata/commit?uuid={}", uuid))
            .header(ContentType::Form)
            .header(bearer(user_id))
            .body(format!("path={}&deleted=false&chunk_ids=", path))
            .dispatch()
            .await;
        assert_eq!(response.status(), Status::Ok);
        let body = response.into_string().await.unwrap();
        assert!(body.contains("Success"), "commit refused: {}", body);
    }
}

#[rocket::async_test]
async fn a_commit_wakes_the_users_other_device() {
    let server = server().await;
    let phone = server.start_poll(ALICE, "phone", LONG).await;

    server.commit(ALICE, "laptop", "a.cook").await;

    assert!(phone.await.unwrap() < SOON);
}

/// The client can drop a poll the server still holds (a timeout, a lost
/// connection) and poll again under the same uuid.
#[rocket::async_test]
async fn a_poll_is_woken_after_the_abandoned_one_before_it_ended() {
    let server = server().await;
    let abandoned = server.start_poll(ALICE, "phone", 2).await;
    let phone = server.start_poll(ALICE, "phone", LONG).await;
    abandoned.await.unwrap();

    server.commit(ALICE, "laptop", "a.cook").await;

    assert!(phone.await.unwrap() < SOON);
}

#[rocket::async_test]
async fn a_poll_is_woken_while_the_abandoned_one_before_it_is_still_open() {
    let server = server().await;
    let _abandoned = server.start_poll(ALICE, "phone", LONG).await;
    let phone = server.start_poll(ALICE, "phone", LONG).await;

    server.commit(ALICE, "laptop", "a.cook").await;

    assert!(phone.await.unwrap() < SOON);
}

/// A device that was just woken is downloading, not polling.
#[rocket::async_test]
async fn a_commit_between_two_polls_ends_the_second_at_once() {
    let server = server().await;
    let first = server.start_poll(ALICE, "phone", LONG).await;
    server.commit(ALICE, "laptop", "a.cook").await;
    assert!(first.await.unwrap() < SOON);

    server.commit(ALICE, "laptop", "b.cook").await;
    let second = server.start_poll(ALICE, "phone", LONG).await;
    assert!(second.await.unwrap() < SOON);

    // Told once, not over and over.
    let third = server.start_poll(ALICE, "phone", 2).await;
    assert!(third.await.unwrap() >= Duration::from_secs(2));
}

#[rocket::async_test]
async fn a_commit_does_not_wake_another_users_device() {
    let server = server().await;
    let alice = server.start_poll(ALICE, "phone", 3).await;

    server.commit(BOB, "laptop", "a.cook").await;

    assert!(alice.await.unwrap() >= Duration::from_secs(3));
}

#[rocket::async_test]
async fn a_commit_does_not_wake_the_device_that_made_it() {
    let server = server().await;
    let phone = server.start_poll(ALICE, "phone", 3).await;

    server.commit(ALICE, "phone", "a.cook").await;

    assert!(phone.await.unwrap() >= Duration::from_secs(3));
}
