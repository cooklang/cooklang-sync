use rocket::fairing::AdHoc;
use rocket::form::Form;
use rocket::response::Debug;
use rocket::serde::json::Json;
use rocket::{Shutdown, State};

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::auth::user::User;
use crate::auth::EntitledUser;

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
    list as db_list, Db,
};
use models::{FileRecord, NewFileRecord};

use notification::ActiveClients;

type Result<T, E = Debug<diesel::result::Error>> = std::result::Result<T, E>;

#[derive(Responder)]
enum CommitError {
    #[response(status = 400)]
    BadRequest(&'static str),
    Db(Debug<diesel::result::Error>),
}

impl From<diesel::result::Error> for CommitError {
    fn from(e: diesel::result::Error) -> Self {
        CommitError::Db(Debug(e))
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
    db: Db,
    uuid: String,
    commit_payload: Form<request::CommitPayload<'_>>,
) -> Result<Json<response::CommitResultStatus>, CommitError> {
    if !request::is_safe_path(commit_payload.path()) {
        // A client that was sent such a record before they were refused marks
        // the file deleted. Success stops it retrying; nothing is stored.
        if commit_payload.is_delete() {
            let path = commit_payload.path().to_owned();
            let user_id = user.id;
            let existing = db
                .run(move |conn| latest_for_path(conn, user_id, &path))
                .await?;
            if let Some(existing) = existing {
                return Ok(Json(response::CommitResultStatus::Success(existing.id)));
            }
        }
        rocket::warn!(
            "refused commit of a path outside the sync folder: user_id={} path={:?}",
            user.id,
            commit_payload.path()
        );
        return Err(CommitError::BadRequest("invalid path"));
    }

    let to_be_uploaded = commit_payload
        .non_local_chunks()
        .ok_or(CommitError::BadRequest("invalid chunk id"))?;

    match to_be_uploaded.is_empty() {
        true => {
            let r = NewFileRecord::from_payload_and_user_id(commit_payload, user.id);

            // Dedup: if the latest record for (user_id, path) already has the
            // same chunk_ids and deleted flag, this commit is a no-op. Return
            // the existing id without inserting or notifying other clients.
            // Guards against buggy / outdated clients that re-commit unchanged
            // files in a loop.
            let existing = {
                let user_id = r.user_id;
                let path = r.path.clone();
                db.run(move |conn| latest_for_path(conn, user_id, &path))
                    .await?
            };

            if let Some(existing) = existing {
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

            let id: i32 = db.run(move |conn| insert_new_record(conn, r)).await?;

            clients.lock().unwrap().notify(user.id, &uuid);

            Ok(Json(response::CommitResultStatus::Success(id)))
        }
        false => {
            let to_be_uploaded_strings: Vec<String> = to_be_uploaded
                .iter()
                .map(|chunk_id| chunk_id.id().to_string())
                .collect();

            Ok(Json(response::CommitResultStatus::NeedChunks(
                to_be_uploaded_strings.join(","),
            )))
        }
    }
}

#[get("/has_files")]
async fn has_files(db: Db, user: User) -> Result<Json<bool>> {
    let result = db.run(move |conn| db_has_files(conn, user.id)).await?;

    Ok(Json(result))
}

// return back array of jid, path, hashes for all jid since requested
#[get("/list?<jid>")]
async fn list(db: Db, user: EntitledUser, jid: i32) -> Result<Json<Vec<FileRecord>>> {
    let mut records = db.run(move |conn| db_list(conn, user.id, jid)).await?;
    // Stored before commits of such paths were refused.
    records.retain(|r| request::is_safe_path(&r.path));

    Ok(Json(records))
}

/// The versions of one file, oldest first. `list` has only the newest record
/// for each path.
#[get("/history?<path>")]
async fn history(db: Db, user: EntitledUser, path: String) -> Result<Json<Vec<FileRecord>>> {
    let records = db
        .run(move |conn| history_for_path(conn, user.id, &path))
        .await?;

    Ok(Json(records))
}

/// Returns when another device of the user made a change, or after `seconds`.
#[get("/poll?<seconds>&<uuid>")]
async fn poll(
    user: EntitledUser,
    clients: &State<Mutex<ActiveClients>>,
    uuid: String,
    seconds: u64,
    shutdown: Shutdown,
) -> Result<()> {
    let seconds = notification::clamp_poll_seconds(seconds);

    let mut changes = clients
        .lock()
        .unwrap()
        .register(user.id, &uuid, Instant::now());

    tokio::select! {
        _ = shutdown => {}
        _ = tokio::time::sleep(Duration::from_secs(seconds)) => {}
        _ = changes.changed() => clients.lock().unwrap().told(user.id, &uuid),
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
