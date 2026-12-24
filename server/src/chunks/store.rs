//! Writes uploaded chunks to where the account's chunks are.

use std::collections::HashSet;
use std::io;

use multer::bytes::Bytes;
use rocket::http::Status;

use crate::chunk_id::ChunkId;
use crate::metadata::db::{release_storage, reserve_storage, LazyDb};
use crate::quota;
use crate::storage::{self, blocking, io_error, UserChunks};

type Chunk = (String, Bytes);

/// Stores `received` for `user_id`. Fails if any chunk is not the content its
/// id names; the chunks before it are stored.
pub(super) async fn store(
    user_id: i32,
    db: &LazyDb<'_>,
    received: Vec<Chunk>,
) -> Result<(), Status> {
    if received.is_empty() {
        return Ok(());
    }
    let chunks = storage::open(user_id, db).await?;

    // Until the chunks are written, so that a second upload of the same ones
    // finds them and does not count them again.
    let turn = storage::turn_of(user_id).await;
    let (new, outcome) = {
        let chunks = chunks.clone();
        blocking(move || select_new(&chunks, received)).await?
    };
    let new = new.map_err(io_error)?;
    if new.is_empty() {
        return outcome;
    }

    let bytes = new.iter().map(|(_, c)| quota::charge(c.len() as u64)).sum();
    let within_quota = db
        .run(move |conn| reserve_storage(conn, user_id, bytes, quota::chunk_limit()))
        .await?;
    if !within_quota {
        warn!("rejecting chunk upload over the storage quota: user_id={user_id}");
        return Err(Status::InsufficientStorage);
    }

    // Holds the turn, because it runs on if the client gives up.
    let (_turn, unwritten, written) = blocking(move || {
        let (unwritten, written) = write_all(&chunks, new);
        (turn, unwritten, written)
    })
    .await?;
    if let Err(e) = written {
        // gc-chunks counts again, should this fail too.
        let _ = db
            .run(move |conn| release_storage(conn, user_id, unwritten))
            .await;
        return Err(io_error(e));
    }

    outcome
}

/// The received chunks that are not stored yet, each once, up to the first
/// one whose content is not what its id names.
fn select_new(
    chunks: &UserChunks,
    received: Vec<Chunk>,
) -> (io::Result<Vec<Chunk>>, Result<(), Status>) {
    let mut seen = HashSet::new();
    let mut new = Vec::new();

    for (id, content) in received {
        let Some(chunk_id) = ChunkId::parse(&id).filter(|c| c.matches(&content)) else {
            warn!("rejecting chunk upload: content does not match chunk id {id:?}");
            return (Ok(new), Err(Status::BadRequest));
        };
        if !seen.insert(id.clone()) {
            continue;
        }
        match chunks.keep_stored(&chunk_id) {
            Ok(true) => {}
            Ok(false) => new.push((id, content)),
            Err(e) => return (Err(e), Ok(())),
        }
    }

    (Ok(new), Ok(()))
}

/// Writes chunks until one fails. Returns what those not written count for.
fn write_all(chunks: &UserChunks, new: Vec<Chunk>) -> (i64, io::Result<()>) {
    for (i, (id, content)) in new.iter().enumerate() {
        // Selected by `select_new`, so the id is valid.
        let Some(id) = ChunkId::parse(id) else {
            continue;
        };
        if let Err(e) = chunks.save(&id, content) {
            let unwritten = new[i..].iter();
            return (
                unwritten.map(|(_, c)| quota::charge(c.len() as u64)).sum(),
                Err(e),
            );
        }
    }
    (0, Ok(()))
}
