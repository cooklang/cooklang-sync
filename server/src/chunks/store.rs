//! Writes uploaded chunks to the upload dir.

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::Path;

use multer::bytes::Bytes;
use rocket::http::Status;
use rocket::tokio::sync::Mutex;
use rocket::tokio::task::spawn_blocking;

use super::quota;
use crate::chunk_id::{refresh_mtime, ChunkId};
use crate::metadata::db::{release_chunks_of, reserve_chunks, LazyDb};

type Chunk = (String, Bytes);

/// Uploads of one account are counted one at a time, so that all of them see
/// what the others added. Taken before a database connection: uploads waiting
/// for their turn must not use up the connections everyone shares.
fn turn_of(user_id: i32) -> &'static Mutex<()> {
    static TURNS: [Mutex<()>; 64] = [const { Mutex::const_new(()) }; 64];
    &TURNS[user_id.rem_euclid(64) as usize]
}

/// Stores `received` for `user_id`. Fails if any chunk is not the content its
/// id names; the chunks before it are stored.
pub(super) async fn store(
    user_id: i32,
    lazy_db: &LazyDb<'_>,
    received: Vec<Chunk>,
) -> Result<(), Status> {
    let (new, outcome) = blocking(move || select_new(received)).await?;
    let new = new.map_err(io_error)?;
    if new.is_empty() {
        return outcome;
    }

    let mut sizes: Vec<(String, i64)> = new
        .iter()
        .map(|(id, content)| (id.clone(), quota::charge(content.len())))
        .collect();
    // Two transactions that add the same rows in different orders deadlock on
    // Postgres. Turns prevent that within this process, the order prevents it
    // between processes.
    sizes.sort();
    let turn = turn_of(user_id).lock().await;
    let db = lazy_db.get().await.ok_or(Status::ServiceUnavailable)?;
    let within_quota = db
        .run(move |conn| reserve_chunks(conn, user_id, &sizes, quota::limit()))
        .await
        .map_err(|e| {
            error!("storage quota error: {:?}", e);
            Status::InternalServerError
        })?;
    // Writing can take a while, and others need the connection.
    drop(turn);
    drop(db);
    if !within_quota {
        warn!("rejecting chunk upload over the storage quota: user_id={user_id}");
        return Err(Status::InsufficientStorage);
    }

    let (unwritten, written) = blocking(move || write_all(new)).await?;
    if let Err(e) = written {
        release(lazy_db, user_id, unwritten).await;
        return Err(io_error(e));
    }

    outcome
}

async fn release(db: &LazyDb<'_>, user_id: i32, ids: Vec<String>) {
    let Some(db) = db.get().await else {
        error!("storage quota error: no database connection");
        return;
    };
    let released = db
        .run(move |conn| release_chunks_of(conn, user_id, &ids))
        .await;
    if let Err(e) = released {
        error!("storage quota error: {:?}", e);
    }
}

async fn blocking<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> Result<T, Status> {
    spawn_blocking(job).await.map_err(|e| {
        error!("chunk storage task failed: {:?}", e);
        Status::InternalServerError
    })
}

fn io_error(e: io::Error) -> Status {
    error!("chunk storage error: {:?}", e);
    Status::InternalServerError
}

/// The received chunks that are not stored yet, each once, up to the first
/// one whose content is not what its id names.
fn select_new(received: Vec<Chunk>) -> (io::Result<Vec<Chunk>>, Result<(), Status>) {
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
        match keep_stored(&chunk_id) {
            Ok(true) => {}
            Ok(false) => new.push((id, content)),
            Err(e) => return (Err(e), Ok(())),
        }
    }

    (Ok(new), Ok(()))
}

/// Whether the chunk is stored intact. If so it stays as it is, and counts as
/// just referenced: a client uploads what its next commit needs. A chunk with
/// other content was damaged before uploads were checked, and is replaced.
fn keep_stored(chunk_id: &ChunkId<'_>) -> io::Result<bool> {
    let path = chunk_id.file_path();
    let stored = match std::fs::read(&path) {
        Ok(stored) if chunk_id.matches(&stored) => stored,
        _ => return Ok(false),
    };

    let refreshed = std::fs::metadata(&path).is_ok_and(|meta| refresh_mtime(&path, &meta));
    if !refreshed {
        // The commit asked for this chunk for the same reason: the file
        // cannot be touched. A copy of it can.
        write(&path, &stored)?;
    }
    Ok(true)
}

/// Writes chunks until one fails. Returns the ids of those not written.
fn write_all(chunks: Vec<Chunk>) -> (Vec<String>, io::Result<()>) {
    let mut chunks = chunks.into_iter();
    while let Some((id, content)) = chunks.next() {
        // Selected by `select_new`, so the id is valid.
        let Some(chunk_id) = ChunkId::parse(&id) else {
            continue;
        };
        if let Err(e) = write(&chunk_id.file_path(), &content) {
            let mut unwritten = vec![id];
            unwritten.extend(chunks.map(|(id, _)| id));
            return (unwritten, Err(e));
        }
    }
    (Vec::new(), Ok(()))
}

/// Writes `path` in one step: a reader sees the old file or all of the new
/// one, and a failed write leaves nothing behind.
fn write(path: &Path, content: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;

    let mut builder = tempfile::Builder::new();
    // Not a valid chunk id, so an unfinished file can never be downloaded.
    builder.prefix(".upload-");
    #[cfg(unix)]
    {
        // As `File::create` would, not private to this user: gc-chunks may
        // run as another one.
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }

    let mut file = builder.tempfile_in(dir)?;
    file.write_all(content)?;
    file.persist(path)?;
    Ok(())
}
