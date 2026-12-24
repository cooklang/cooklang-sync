use rocket::async_stream::stream;
use rocket::fairing::AdHoc;
use rocket::form::Form;
use rocket::futures::Stream;
use rocket::http::{ContentType, Status};
use rocket::response::stream::ByteStream;
use rocket::serde::json::{self, Json};
use rocket::{Shutdown, State};

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::auth::user::User;
use crate::auth::EntitledUser;
use crate::in_time::InTime;
use crate::{quota, storage};

mod client_version;
pub(crate) mod db;
pub(crate) mod middleware;
pub(crate) mod models;
mod notification;
mod request;
mod response;
mod schema;

use client_version::ClientVersion;
use db::{
    has_files as db_has_files, history_for_path, insert_new_record, latest_for_path,
    list as db_list, records as db_records, Db, LazyDb, Page,
};
use models::{FileRecord, NewFileRecord};

use notification::ActiveClients;

#[derive(Responder)]
enum CommitError {
    #[response(status = 400)]
    BadRequest(&'static str),
    Other(Status),
}

impl From<Status> for CommitError {
    fn from(status: Status) -> Self {
        CommitError::Other(status)
    }
}

// check if all hashes are present
// if any not present return back need more and list of hashes
// if present all insert into db path and chunk hashes and return back a new jid
#[post("/commit?<uuid>", data = "<commit_payload>")]
async fn commit(
    user: EntitledUser,
    client_version: ClientVersion,
    clients: &State<Mutex<ActiveClients>>,
    db: LazyDb<'_>,
    uuid: String,
    commit_payload: InTime<Form<request::CommitPayload<'_>>>,
) -> Result<Json<response::CommitResultStatus>, CommitError> {
    let commit_payload = commit_payload.0;
    let user_id = user.id;

    if !request::is_safe_path(commit_payload.path()) {
        // A client that was sent such a record before they were refused marks
        // the file deleted. Success stops it retrying; nothing is stored.
        if commit_payload.is_delete() {
            let path = commit_payload.path().to_owned();
            let existing = db
                .run(move |conn| latest_for_path(conn, user_id, &path))
                .await?;
            if let Some(existing) = existing {
                return Ok(Json(response::CommitResultStatus::Success(existing.id)));
            }
        }
        rocket::warn!(
            "refused commit of a path outside the sync folder: user_id={} path={:?}",
            user_id,
            commit_payload.path().chars().take(200).collect::<String>()
        );
        return Err(CommitError::BadRequest("invalid path"));
    }

    let referenced = commit_payload
        .chunks()
        .ok_or(CommitError::BadRequest("invalid chunk id"))?;

    let stored = storage::open(user_id, &db).await?;
    let missing = storage::blocking(move || stored.missing(referenced)).await?;
    if !missing.is_empty() {
        return Ok(Json(response::CommitResultStatus::NeedChunks(
            missing.join(","),
        )));
    }

    let r = NewFileRecord::from_payload_and_user_id(&commit_payload, user_id);

    // Dedup: if the latest record for (user_id, path) already has the
    // same chunk_ids and deleted flag, this commit is a no-op. Return
    // the existing id without inserting or notifying other clients.
    // Guards against buggy / outdated clients that re-commit unchanged
    // files in a loop.
    let existing = {
        let path = r.path.clone();
        db.run(move |conn| latest_for_path(conn, user_id, &path))
            .await?
    };

    if let Some(existing) = &existing {
        // A delete from a client that does not sync the file's type
        // is ignored: it only means the client's disk walk skipped
        // the file. Applying it would remove the file from every
        // device. Answering success stops the client retrying.
        if r.deleted && !client_version.syncs_type_of(&r.path) {
            rocket::info!(
                "ignored delete from a client that does not sync the type: \
                 user_id={} path={:?} client_version={:?} existing_id={}",
                r.user_id,
                r.path,
                client_version,
                existing.id
            );
            return Ok(Json(response::CommitResultStatus::Success(existing.id)));
        }

        if existing.chunk_ids == r.chunk_ids && existing.deleted == r.deleted {
            rocket::info!(
                "dedup: no-op commit user_id={} path={:?} existing_id={}",
                r.user_id,
                r.path,
                existing.id
            );
            return Ok(Json(response::CommitResultStatus::Success(existing.id)));
        }
    }

    // Deleting a file is how an account gets back under its limits, so that
    // always goes through. There is one such delete at most for every record
    // that was counted.
    let deletes_a_file = r.deleted && existing.is_some_and(|e| !e.deleted);
    let limit = quota::record_limit().filter(|_| !deletes_a_file);

    let id = db
        .run(move |conn| insert_new_record(conn, r, limit))
        .await?;
    let Some(id) = id else {
        rocket::warn!("rejecting commit over the records quota: user_id={user_id}");
        return Err(CommitError::Other(Status::InsufficientStorage));
    };

    clients.lock().unwrap().notify(user_id, &uuid);

    Ok(Json(response::CommitResultStatus::Success(id)))
}

#[get("/has_files")]
async fn has_files(db: LazyDb<'_>, user: User) -> Result<Json<bool>, Status> {
    let result = db.run(move |conn| db_has_files(conn, user.id)).await?;

    Ok(Json(result))
}

/// A JSON array of records, sent as they are read.
type Records<S> = (ContentType, ByteStream<S>);

/// Most records, and about how many bytes of them, that are in memory for one
/// request at a time.
const PAGE_RECORDS: usize = 500;
const PAGE_BYTES: usize = 1024 * 1024;

/// Sends the records in `page` that `keep` accepts. A connection is only taken
/// to read the next few, not while a slow client receives them.
fn send_records<'r>(
    db: LazyDb<'r>,
    user_id: i32,
    page: Page,
    mut keep: impl FnMut(&FileRecord) -> bool + Send + 'r,
) -> Records<impl Stream<Item = Vec<u8>> + 'r> {
    let stream = stream! {
        let mut page = page.into_iter().peekable();
        let mut sent = b'[';
        while page.peek().is_some() {
            let mut bytes = 0;
            let mut ids = Vec::new();
            while let Some((id, len)) = page.next_if(|(_, len)| {
                ids.is_empty() || (ids.len() < PAGE_RECORDS && bytes + *len as usize <= PAGE_BYTES)
            }) {
                bytes += len as usize;
                ids.push(id);
            }

            let Ok(records) = db.run(move |conn| db_records(conn, user_id, &ids)).await else {
                // The array is not closed, so no client takes it for all
                // there is.
                return;
            };
            let mut out = Vec::new();
            for record in records.iter().filter(|r| keep(r)) {
                let Ok(json) = json::to_string(record) else {
                    return;
                };
                out.push(sent);
                out.extend_from_slice(json.as_bytes());
                sent = b',';
            }
            if !out.is_empty() {
                yield out;
            }
        }
        yield if sent == b'[' { b"[]".to_vec() } else { b"]".to_vec() };
    };
    (ContentType::JSON, ByteStream(stream))
}

// return back array of jid, path, hashes for all jid since requested
#[get("/list?<jid>")]
async fn list<'r>(
    db: LazyDb<'r>,
    user: EntitledUser,
    jid: i32,
) -> Result<Records<impl Stream<Item = Vec<u8>> + 'r>, Status> {
    let user_id = user.id;
    let page = db.run(move |conn| db_list(conn, user_id, jid)).await?;

    // Unsafe paths were stored before commits of them were refused.
    Ok(send_records(db, user_id, page, |r| {
        request::is_safe_path(&r.path)
    }))
}

/// The versions of one file, oldest first, deletes included. `list` has only
/// the newest record for each path. A record that repeats the one before it is
/// left out: older clients re-committed unchanged files. The first record of
/// such a run is the one kept, so its id does not change when the file is
/// committed again.
#[get("/history?<path>")]
async fn history<'r>(
    db: LazyDb<'r>,
    user: EntitledUser,
    path: String,
) -> Result<Records<impl Stream<Item = Vec<u8>> + 'r>, Status> {
    let user_id = user.id;
    let page = db
        .run(move |conn| history_for_path(conn, user_id, &path))
        .await?;

    let mut kept: Option<(bool, String)> = None;
    Ok(send_records(db, user_id, page, move |r| {
        let repeats = kept
            .as_ref()
            .is_some_and(|(deleted, ids)| *deleted == r.deleted && *ids == r.chunk_ids);
        if !repeats {
            kept = Some((r.deleted, r.chunk_ids.clone()));
        }
        !repeats
    }))
}

/// Returns when another device of the user made a change, or after `seconds`.
#[get("/poll?<seconds>&<uuid>")]
async fn poll(
    user: EntitledUser,
    clients: &State<Mutex<ActiveClients>>,
    uuid: String,
    seconds: u64,
    shutdown: Shutdown,
) -> Result<(), Status> {
    if uuid.len() > notification::MAX_UUID_LEN {
        return Err(Status::BadRequest);
    }
    let seconds = notification::clamp_poll_seconds(seconds);

    let changes = clients
        .lock()
        .unwrap()
        .register(user.id, &uuid, Instant::now());
    let changed = async {
        match changes {
            Some(mut changes) => {
                let _ = changes.changed().await;
            }
            None => std::future::pending().await,
        }
    };

    tokio::select! {
        _ = shutdown => {}
        _ = tokio::time::sleep(Duration::from_secs(seconds)) => {}
        _ = changed => clients.lock().unwrap().told(user.id, &uuid),
    }

    Ok(())
}

pub fn stage() -> AdHoc {
    AdHoc::on_ignite("Diesel DB Stage", |rocket| async {
        let clients = notification::init();

        rocket
            .attach(Db::fairing())
            .attach(AdHoc::on_ignite(
                "Diesel Migrations",
                middleware::run_migrations,
            ))
            .mount("/metadata", routes![commit, has_files, history, list, poll])
            .manage(clients)
    })
}
