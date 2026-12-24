//! Where chunks are on disk.
//!
//! They are in one tree shared by all accounts, `<c0>/<c1>/<id>` in the upload
//! dir, unless `SYNC_USER_FOLDERS` is on (`moves_accounts`).
//!
//! Then every account gets a folder of its own, `users/<user id>/` in the
//! upload dir, and its requests only ever look there: a chunk id is a short
//! hash that anyone can guess or compute, so finding a chunk must not depend
//! on knowing its id alone. The first request that needs an account's chunks
//! links those its own records use into its folder (`open`); `migrate-chunks`
//! does that for the accounts that do not come by. An account that was moved
//! stays in its folder, also if the setting is turned off again. Files are
//! linked, so both places share the bytes: a chunk is only ever replaced by
//! renaming a new file over it, never written in place.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use rocket::http::Status;
use rocket::tokio::sync::{
    Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore, SemaphorePermit,
};
use rocket::tokio::task::spawn_blocking;

use crate::chunk_id::{refresh_mtime, ChunkId};
use crate::metadata::db::{add_account, chunk_ids_of, chunks_moved, mark_moved, LazyDb};
use crate::quota;

/// Not a name a shared chunk can be under: those are one character or `null`.
pub(crate) const USERS_DIR: &str = "users";

/// Ends the name of a chunk whose content is not what its id names.
const DAMAGED: &str = ".damaged";

pub(crate) fn upload_dir() -> PathBuf {
    std::env::var("UPLOAD_DIR")
        .unwrap_or("./upload".into())
        .into()
}

/// Whether accounts are moved into folders of their own. Off unless
/// `SYNC_USER_FOLDERS` is `1` or `true`.
pub(crate) fn moves_accounts() -> bool {
    std::env::var("SYNC_USER_FOLDERS").is_ok_and(|v| is_on(&v))
}

fn is_on(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true")
}

/// Where the chunks of one account are.
#[derive(Clone)]
pub(crate) struct UserChunks {
    dir: PathBuf,
    /// `dir` is the tree of all accounts, not a folder of this one.
    shared: bool,
}

impl UserChunks {
    pub(crate) fn new(upload_dir: &Path, user_id: i32) -> Self {
        UserChunks {
            dir: upload_dir.join(USERS_DIR).join(user_id.to_string()),
            shared: false,
        }
    }

    fn shared(upload_dir: PathBuf) -> Self {
        UserChunks {
            dir: upload_dir,
            shared: true,
        }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Where the chunk is stored: `<c0>/<id>` in the account's folder. One
    /// level of 16 directories is enough for one account, and most have few
    /// chunks.
    pub(crate) fn path(&self, id: &ChunkId<'_>) -> PathBuf {
        if self.shared {
            return self.dir.join(id.relative_path());
        }
        self.dir.join(first(id.id())).join(id.id())
    }

    /// Only used in an account's folder. Moving chunks there is what finds
    /// damaged ones; in the shared tree they have their usual name.
    fn damaged_path(&self, id: &ChunkId<'_>) -> PathBuf {
        self.dir
            .join(first(id.id()))
            .join(format!("{}{DAMAGED}", id.id()))
    }

    /// The file to send for a chunk. A damaged one is still sent: clients up
    /// to 0.7.0 end their sync if a chunk is missing, newer ones notice and
    /// leave out the file.
    pub(crate) fn readable(&self, id: &ChunkId<'_>) -> Option<PathBuf> {
        let damaged = (!self.shared).then(|| self.damaged_path(id));
        std::iter::once(self.path(id))
            .chain(damaged)
            .find(|path| path.is_file())
    }

    /// Which of the chunks a commit references have to be uploaded first. A
    /// damaged one has to be, which replaces it.
    ///
    /// If none are missing, their mtimes are brought up to date, because
    /// garbage collection takes recently touched chunks for in use. Not
    /// before: a file that never fits in the account would keep the chunks
    /// that did fit forever. A chunk whose mtime cannot be refreshed is
    /// reported missing, so that the client uploads it again.
    pub(crate) fn missing(&self, ids: Vec<String>) -> Vec<String> {
        let without = |ok: &dyn Fn(&Path) -> bool| -> Vec<String> {
            let is_ok = |id: &String| ChunkId::parse(id).is_some_and(|id| ok(&self.path(&id)));
            ids.iter().filter(|id| !is_ok(id)).cloned().collect()
        };
        let missing = without(&|path| path.is_file());
        if !missing.is_empty() {
            return missing;
        }
        without(&|path| std::fs::metadata(path).is_ok_and(|meta| refresh_mtime(path, &meta)))
    }

    /// Whether the chunk is stored intact. If so it stays as it is, and counts
    /// as just referenced: a client uploads what its next commit needs.
    pub(crate) fn keep_stored(&self, id: &ChunkId<'_>) -> io::Result<bool> {
        let path = self.path(id);
        let stored = match std::fs::read(&path) {
            Ok(stored) if id.matches(&stored) => stored,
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

    pub(crate) fn save(&self, id: &ChunkId<'_>, content: &[u8]) -> io::Result<()> {
        write(&self.path(id), content)?;
        if !self.shared {
            let _ = std::fs::remove_file(self.damaged_path(id));
        }
        Ok(())
    }

    /// The chunk a file at `<dir>/<name>` in this folder is, if it is one.
    pub(crate) fn chunk_at<'a>(dir: &str, name: &'a str) -> Option<ChunkId<'a>> {
        let id = ChunkId::parse(name.strip_suffix(DAMAGED).unwrap_or(name))?;
        (!id.is_empty() && first(id.id()) == dir).then_some(id)
    }
}

/// Chunk ids are ASCII, so this never splits a character.
fn first(id: &str) -> &str {
    &id[..id.len().min(1)]
}

/// Work on one account's folder that must not run twice at once: moving
/// chunks in, and counting uploads against the quota. Taken before a database
/// connection: requests waiting for their turn must not use up the
/// connections everyone shares.
pub(crate) async fn turn_of(user_id: i32) -> OwnedMutexGuard<()> {
    static TURNS: LazyLock<std::sync::Mutex<HashMap<i32, Arc<Mutex<()>>>>> =
        LazyLock::new(Default::default);

    let turn = {
        let mut turns = TURNS.lock().unwrap_or_else(|e| e.into_inner());
        turns.retain(|_, turn| Arc::strong_count(turn) > 1);
        turns.entry(user_id).or_default().clone()
    };
    turn.lock_owned().await
}

/// Room to hold one upload in memory. Taken before the body is read, so that
/// many uploads at once wait outside instead of filling the memory.
pub(crate) struct UploadSlot {
    _account: OwnedSemaphorePermit,
    _server: SemaphorePermit<'static>,
}

pub(crate) async fn upload_slot(user_id: i32) -> Result<UploadSlot, Status> {
    const PER_ACCOUNT: usize = 4;
    static SERVER: Semaphore = Semaphore::const_new(32);
    static ACCOUNTS: LazyLock<std::sync::Mutex<HashMap<i32, Arc<Semaphore>>>> =
        LazyLock::new(Default::default);

    let account = {
        let mut accounts = ACCOUNTS.lock().unwrap_or_else(|e| e.into_inner());
        accounts.retain(|_, slots| Arc::strong_count(slots) > 1);
        let new = || Arc::new(Semaphore::new(PER_ACCOUNT));
        accounts.entry(user_id).or_insert_with(new).clone()
    };
    // Neither is ever closed. The account's first: one account waiting for
    // itself must not hold up the others.
    let closed = |_| Status::ServiceUnavailable;
    Ok(UploadSlot {
        _account: account.acquire_owned().await.map_err(closed)?,
        _server: SERVER.acquire().await.map_err(closed)?,
    })
}

/// Where the account's chunks are, after moving them if they are to be.
///
/// If the client gives up while they are being moved, the move runs on, and
/// the next request finds what is done so far.
pub(crate) async fn open(user_id: i32, db: &LazyDb<'_>) -> Result<UserChunks, Status> {
    let upload_dir = upload_dir();
    let chunks = UserChunks::new(&upload_dir, user_id);
    let moved = db.run(move |conn| chunks_moved(conn, user_id)).await?;
    if moved == Some(true) {
        return Ok(chunks);
    }
    if !moves_accounts() {
        if moved.is_none() {
            db.run(move |conn| add_account(conn, user_id)).await?;
        }
        return Ok(UserChunks::shared(upload_dir));
    }

    let turn = turn_of(user_id).await;
    if db.run(move |conn| chunks_moved(conn, user_id)).await? == Some(true) {
        return Ok(chunks);
    }

    let ids = db.run(move |conn| chunk_ids_of(conn, user_id)).await?;
    let (_turn, moved, has_shared_tree) = blocking(move || {
        let moved = move_chunks(&upload_dir, user_id, &ids, false);
        (turn, moved, has_shared_tree(&upload_dir))
    })
    .await?;
    let moved = moved.map_err(io_error)?;
    if moved.found_nothing() && !has_shared_tree {
        // Marked as moved, the account would never get its chunks back.
        error!("not moving chunks: UPLOAD_DIR is empty or wrong: user_id={user_id}");
        return Err(Status::InternalServerError);
    }
    info!("moved the chunks of an account: user_id={user_id} {moved}");
    if !moved.damaged.is_empty() {
        warn!("damaged chunks: user_id={user_id} {:?}", moved.damaged);
    }

    db.run(move |conn| mark_moved(conn, user_id, moved.bytes))
        .await?;
    Ok(chunks)
}

/// What moving an account's chunks did, or would do.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Moved {
    pub(crate) chunks: u64,
    /// How many of them were not in the account's folder before.
    pub(crate) linked: u64,
    /// What those count for.
    pub(crate) linked_bytes: i64,
    /// As counted against the quota.
    pub(crate) bytes: i64,
    /// How many had to be copied, because they could not be linked.
    pub(crate) copied: u64,
    /// Referenced, but not stored anywhere.
    pub(crate) missing: u64,
    pub(crate) damaged: Vec<String>,
}

impl Moved {
    pub(crate) fn found_nothing(&self) -> bool {
        self.chunks == 0 && self.missing > 0
    }
}

/// Whether the upload dir has anything that `move_chunks` could find.
pub(crate) fn has_shared_tree(upload_dir: &Path) -> bool {
    std::fs::read_dir(upload_dir)
        .is_ok_and(|mut entries| entries.any(|e| e.is_ok_and(|e| e.file_name().len() == 1)))
}

impl std::fmt::Display for Moved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} chunks, {} bytes, {} damaged, {} missing",
            self.chunks,
            self.bytes,
            self.damaged.len(),
            self.missing
        )
    }
}

/// Links the chunks `ids` from the shared tree into the account's folder.
/// What is there already stays, so a move can be repeated, whether it was cut
/// short or made ahead of time (`migrate-chunks --prepare`). Only a damaged
/// chunk is replaced, if the shared one was repaired since.
pub(crate) fn move_chunks(
    upload_dir: &Path,
    user_id: i32,
    ids: &HashSet<String>,
    dry_run: bool,
) -> io::Result<Moved> {
    let chunks = UserChunks::new(upload_dir, user_id);
    let mut moved = Moved::default();
    let mut dirs = HashSet::new();

    for id in ids {
        let Some(id) = ChunkId::parse(id).filter(|id| !id.is_empty()) else {
            continue;
        };
        let charge_of = |path: &Path| match std::fs::metadata(path) {
            Ok(meta) => Ok(Some(quota::charge(meta.len()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        };
        if let Some(bytes) = charge_of(&chunks.path(&id))? {
            moved.chunks += 1;
            moved.bytes += bytes;
            continue;
        }

        let damaged = chunks.damaged_path(&id);
        let damaged_bytes = charge_of(&damaged)?;
        let from = upload_dir.join(id.relative_path());
        let content = match std::fs::read(&from) {
            Ok(content) => Some(content),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let intact = content.as_ref().is_some_and(|c| id.matches(c));
        if let Some(bytes) = damaged_bytes.filter(|_| !intact) {
            moved.chunks += 1;
            moved.bytes += bytes;
            moved.damaged.push(id.id().to_owned());
            continue;
        }
        let Some(content) = content else {
            moved.missing += 1;
            continue;
        };

        let to = if intact {
            chunks.path(&id)
        } else {
            moved.damaged.push(id.id().to_owned());
            damaged.clone()
        };
        if !dry_run {
            moved.copied += u64::from(!link(&from, &to, &content)?);
            if damaged_bytes.is_some() {
                std::fs::remove_file(&damaged)?;
            }
            dirs.extend(to.parent().map(Path::to_owned));
        }
        let bytes = quota::charge(content.len() as u64);
        moved.chunks += 1;
        moved.linked += 1;
        moved.bytes += bytes;
        moved.linked_bytes += bytes - damaged_bytes.unwrap_or(0);
    }

    // On disk before the database says so: after a crash nobody would look
    // for them in the shared tree again.
    if !dirs.is_empty() {
        dirs.extend([
            chunks.dir.clone(),
            upload_dir.join(USERS_DIR),
            upload_dir.into(),
        ]);
    }
    #[cfg(unix)]
    for dir in dirs {
        // Not every file system can do that.
        if let Err(e) = std::fs::File::open(&dir).and_then(|dir| dir.sync_all()) {
            warn!("could not sync {}: {e}", dir.display());
        }
    }

    moved.damaged.sort();
    Ok(moved)
}

/// Links the account's chunks back into the shared tree, for a server from
/// before accounts had folders. Returns how many were not there.
pub(crate) fn move_back(upload_dir: &Path, user_id: i32, dry_run: bool) -> io::Result<u64> {
    let mut linked = 0;
    for file in list(&UserChunks::new(upload_dir, user_id))? {
        let file = file?;
        let Some((id, path)) = file.chunk else {
            continue;
        };
        let Some(id) = ChunkId::parse(&id) else {
            continue;
        };
        let to = upload_dir.join(id.relative_path());
        let content = std::fs::read(&path)?;
        // A chunk uploaded since may have repaired the shared one.
        let there = std::fs::read(&to).is_ok_and(|c| id.matches(&c) || !id.matches(&content));
        if there {
            continue;
        }
        linked += 1;
        if !dry_run {
            if to.exists() {
                write(&to, &content)?;
            } else {
                link(&path, &to, &content)?;
            }
        }
    }
    Ok(linked)
}

/// A file in an account's folder.
pub(crate) struct StoredFile {
    /// Its id and path, or `None` if it is something else.
    pub(crate) chunk: Option<(String, PathBuf)>,
    pub(crate) meta: std::fs::Metadata,
}

/// Everything in an account's folder. Links are never followed.
pub(crate) fn list(
    chunks: &UserChunks,
) -> io::Result<impl Iterator<Item = io::Result<StoredFile>>> {
    let dirs: Vec<_> = std::fs::read_dir(chunks.dir())?.collect::<io::Result<_>>()?;

    Ok(dirs
        .into_iter()
        .flat_map(|dir| -> Vec<io::Result<StoredFile>> {
            let other = |meta| vec![Ok(StoredFile { chunk: None, meta })];
            let dir_name = dir.file_name().to_string_lossy().into_owned();
            match dir.metadata() {
                Ok(meta) if meta.is_dir() && dir_name.len() == 1 => {}
                Ok(meta) => return other(meta),
                Err(e) => return vec![Err(e)],
            }
            let files = match std::fs::read_dir(dir.path()) {
                Ok(files) => files,
                Err(e) => return vec![Err(e)],
            };
            files
                .map(|file| {
                    let file = file?;
                    let meta = file.metadata()?;
                    let name = file.file_name();
                    let chunk = name
                        .to_str()
                        .filter(|_| meta.is_file())
                        .and_then(|name| UserChunks::chunk_at(&dir_name, name))
                        .map(|id| (id.id().to_owned(), file.path()));
                    Ok(StoredFile { chunk, meta })
                })
                .collect()
        }))
}

/// The accounts that have a folder.
pub(crate) fn accounts(upload_dir: &Path) -> io::Result<Vec<i32>> {
    let entries = match std::fs::read_dir(upload_dir.join(USERS_DIR)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut accounts = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            accounts.extend(
                entry
                    .file_name()
                    .to_str()
                    .and_then(|n| n.parse::<i32>().ok()),
            );
        }
    }
    accounts.sort_unstable();
    Ok(accounts)
}

/// Whether files in the shared tree can be linked into account folders.
pub(crate) fn can_link(upload_dir: &Path) -> io::Result<bool> {
    let users = upload_dir.join(USERS_DIR);
    std::fs::create_dir_all(&users)?;
    let file = tempfile::Builder::new()
        .prefix(".upload-")
        .tempfile_in(upload_dir)?;
    let name = file.path().file_name().unwrap_or_default();
    let link = users.join(name);
    let linked = std::fs::hard_link(file.path(), &link).is_ok();
    if linked {
        std::fs::remove_file(link)?;
    }
    Ok(linked)
}

/// Returns false if the file had to be copied.
fn link(from: &Path, to: &Path, content: &[u8]) -> io::Result<bool> {
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir)?;
    }
    match std::fs::hard_link(from, to) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(true),
        // Not every file system has links, and a file can only have so many.
        Err(_) => write(to, content).map(|()| false),
    }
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

pub(crate) async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Status> {
    spawn_blocking(job).await.map_err(|e| {
        error!("chunk storage task failed: {:?}", e);
        Status::InternalServerError
    })
}

pub(crate) fn io_error(e: io::Error) -> Status {
    error!("chunk storage error: {:?}", e);
    Status::InternalServerError
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_clear_yes_moves_accounts() {
        assert!(is_on("1") && is_on("true") && is_on(" TRUE "));
        assert!(!is_on("") && !is_on("0") && !is_on("false") && !is_on("off") && !is_on("yess"));
    }
}
