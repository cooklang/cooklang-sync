use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use diesel::dsl::sql;
use diesel::prelude::*;
use rocket::http::Status;
use rocket::request::{FromRequest, Outcome, Request};
use rocket::{Orbit, Rocket};
use rocket_sync_db_pools::database;

use super::models::*;
use super::schema::*;

#[cfg(feature = "database_sqlite")]
pub type DbConnection = diesel::SqliteConnection;

#[cfg(feature = "database_postgres")]
pub type DbConnection = diesel::PgConnection;

#[database("metadata")]
pub(crate) struct Db(DbConnection);

/// A connection taken when it is needed. The `Db` guard takes one before the
/// request body is read and holds it until the body has arrived, however
/// slowly the client sends it.
pub(crate) struct LazyDb<'r>(&'r Rocket<Orbit>);

impl LazyDb<'_> {
    /// Runs `f` with a connection, which is given back right after.
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut DbConnection) -> Result<T> + Send + 'static,
    ) -> Result<T, Status> {
        let db = Db::get_one(self.0)
            .await
            .ok_or(Status::ServiceUnavailable)?;
        db.run(f).await.map_err(|e| {
            error!("database error: {:?}", e);
            Status::InternalServerError
        })
    }
}

#[rocket::async_trait]
impl<'r> FromRequest<'r> for LazyDb<'r> {
    type Error = std::convert::Infallible;

    async fn from_request(request: &'r Request<'_>) -> Outcome<Self, Self::Error> {
        Outcome::Success(LazyDb(request.rocket()))
    }
}

#[cfg(feature = "database_postgres")]
#[allow(dead_code)]
pub type DieselBackend = diesel::pg::Pg;

#[cfg(feature = "database_sqlite")]
#[allow(dead_code)]
pub type DieselBackend = diesel::sqlite::Sqlite;

type Result<T, E = diesel::result::Error> = std::result::Result<T, E>;

/// What a record counts for: its text, and about as much as the row and its
/// index entries take up besides. The migration that adds `accounts` has the
/// same sum.
pub fn record_size(path: &str, chunk_ids: &str) -> i64 {
    (path.len() + chunk_ids.len() + 100) as i64
}

pub fn unix_time(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

/// Adds a record and returns its id, or `None` if the account's records would
/// then take up more than `limit`. The account must have a row (`add_account`).
pub fn insert_new_record(
    conn: &mut DbConnection,
    record: NewFileRecord,
    limit: Option<i64>,
) -> Result<Option<i32>> {
    let size = record_size(&record.path, &record.chunk_ids);
    let created_at = unix_time(SystemTime::now());
    conn.transaction(|conn| {
        // First, so that it locks the account's row (or the SQLite database)
        // and two commits cannot both see room for themselves.
        let counted = diesel::update(
            accounts::table
                .find(record.user_id)
                .filter(accounts::record_bytes.le(limit.map_or(i64::MAX, |l| l - size))),
        )
        .set(accounts::record_bytes.eq(accounts::record_bytes + size))
        .execute(conn)?;
        if counted == 0 {
            return Ok(None);
        }
        diesel::insert_into(file_records::table)
            .values((record, file_records::created_at.eq(created_at)))
            .returning(file_records::id)
            .get_result(conn)
            .map(Some)
    })
}

/// Return the most recent record for `(user_id, path)`, or None if this
/// user has never committed that path.
pub fn latest_for_path(
    conn: &mut DbConnection,
    user_id: i32,
    path: &str,
) -> Result<Option<FileRecord>> {
    file_records::table
        .filter(file_records::user_id.eq(user_id))
        .filter(file_records::path.eq(path))
        .order(file_records::id.desc())
        .select(FileRecord::as_select())
        .first::<FileRecord>(conn)
        .optional()
}

/// Which records to read next, and about how large they are.
pub type Page = Vec<(i32, i32)>;

/// Every version of `path` this user has committed, oldest first.
pub fn history_for_path(conn: &mut DbConnection, user_id: i32, path: &str) -> Result<Page> {
    file_records::table
        .filter(file_records::user_id.eq(user_id))
        .filter(file_records::path.eq(path))
        .order(file_records::id.asc())
        .select((file_records::id, length_of_chunk_ids()))
        .load(conn)
}

fn length_of_chunk_ids() -> diesel::expression::SqlLiteral<diesel::sql_types::Integer> {
    sql("LENGTH(chunk_ids)")
}

/// The records with these ids, lowest first. One that was pruned since is
/// left out: there is a newer one for the same path.
pub fn records(conn: &mut DbConnection, user_id: i32, ids: &[i32]) -> Result<Vec<FileRecord>> {
    file_records::table
        .filter(file_records::user_id.eq(user_id))
        .filter(file_records::id.eq_any(ids))
        .order(file_records::id.asc())
        .select(FileRecord::as_select())
        .load(conn)
}

pub fn has_files(conn: &mut DbConnection, user_id: i32) -> Result<bool> {
    let subquery = file_records::table
        .filter(file_records::user_id.eq(user_id))
        .group_by(file_records::path)
        .select(diesel::dsl::max(file_records::id))
        .into_boxed()
        .select(sql::<diesel::sql_types::Integer>("max(id)"));

    let count: i64 = file_records::table
        .filter(file_records::id.eq_any(subquery))
        .filter(file_records::deleted.eq(false))
        .count()
        .get_result(conn)?;

    Ok(count > 0)
}

/// The newest record of every path, if it is newer than `jid`, oldest first.
pub fn list(conn: &mut DbConnection, user_id: i32, jid: i32) -> Result<Page> {
    let subquery = file_records::table
        .filter(file_records::user_id.eq(user_id))
        .group_by(file_records::path)
        .select(diesel::dsl::max(file_records::id))
        .into_boxed()
        .select(sql::<diesel::sql_types::Integer>("max(id)"));

    file_records::table
        .filter(file_records::id.gt(jid))
        .filter(file_records::id.eq_any(subquery))
        .order(file_records::id.asc())
        .select((file_records::id, length_of_chunk_ids()))
        .load(conn)
}

/// Row-by-row loading, so a full-table result is never buffered at once.
/// Diesel's default mode buffers the whole result on Postgres.
#[cfg(feature = "database_sqlite")]
type StreamingMode = diesel::connection::DefaultLoadingMode;
#[cfg(feature = "database_postgres")]
type StreamingMode = diesel::pg::PgRowByRowLoadingMode;

/// Calls `f` with the `chunk_ids` of every record. Every row is a version
/// of a file that can be restored, so a chunk is needed while any row
/// references it. Rows are streamed, not collected.
pub fn for_each_referenced_chunk_ids(
    conn: &mut DbConnection,
    mut f: impl FnMut(&str),
) -> Result<()> {
    let rows = file_records::table
        .select(file_records::chunk_ids)
        .load_iter::<String, StreamingMode>(conn)?;

    for row in rows {
        f(&row?);
    }
    Ok(())
}

/// Every chunk any version of the user's files consists of.
pub fn chunk_ids_of(conn: &mut DbConnection, user_id: i32) -> Result<HashSet<String>> {
    let rows = file_records::table
        .filter(file_records::user_id.eq(user_id))
        .select(file_records::chunk_ids)
        .load_iter::<String, StreamingMode>(conn)?;

    let mut ids = HashSet::new();
    for row in rows {
        add_ids(&mut ids, &row?);
    }
    Ok(ids)
}

pub fn add_ids(ids: &mut HashSet<String>, chunk_ids: &str) {
    for id in chunk_ids.split(',').filter(|id| !id.is_empty()) {
        if !ids.contains(id) {
            ids.insert(id.to_owned());
        }
    }
}

/// Whether any record of any account has content.
pub fn has_references(conn: &mut DbConnection) -> Result<bool> {
    diesel::select(diesel::dsl::exists(
        file_records::table.filter(file_records::chunk_ids.ne("")),
    ))
    .get_result(conn)
}

/// The accounts that have records and what these count for (`record_size`),
/// lowest id first.
pub fn users_with_records(conn: &mut DbConnection) -> Result<Vec<(i32, i64)>> {
    #[cfg(feature = "database_sqlite")]
    let size = "SUM(LENGTH(CAST(path AS BLOB)) + LENGTH(CAST(chunk_ids AS BLOB)) + 100)";
    #[cfg(feature = "database_postgres")]
    let size = "SUM(OCTET_LENGTH(path) + OCTET_LENGTH(chunk_ids) + 100)::BIGINT";
    file_records::table
        .group_by(file_records::user_id)
        .select((
            file_records::user_id,
            sql::<diesel::sql_types::BigInt>(size),
        ))
        .order(file_records::user_id.asc())
        .load(conn)
}

/// What every account's records are counted for.
pub fn counted_records(conn: &mut DbConnection) -> Result<HashMap<i32, i64>> {
    let counted: Vec<(i32, i64)> = accounts::table
        .select((accounts::user_id, accounts::record_bytes))
        .load(conn)?;
    Ok(counted.into_iter().collect())
}

/// Corrects what the account's records are counted for, if it still is `was`.
pub fn correct_records(conn: &mut DbConnection, user_id: i32, was: i64, is: i64) -> Result<()> {
    diesel::update(
        accounts::table
            .find(user_id)
            .filter(accounts::record_bytes.eq(was)),
    )
    .set(accounts::record_bytes.eq(is))
    .execute(conn)?;
    Ok(())
}

/// Gives deletes without a date today's. A server from before the column was
/// added wrote them, so when they were made is not known.
pub fn date_deletes(conn: &mut DbConnection, now: i64) -> Result<()> {
    diesel::update(
        file_records::table
            .filter(file_records::deleted.eq(true))
            .filter(file_records::created_at.is_null()),
    )
    .set(file_records::created_at.eq(now))
    .execute(conn)?;
    Ok(())
}

/// Calls `f` with every record and when it was made, ordered by `(user_id, path)` and newest
/// first within a path (the order of `idx_file_records_user_path_id`). Rows
/// are streamed, not collected.
pub fn for_each_record_newest_first_per_path(
    conn: &mut DbConnection,
    mut f: impl FnMut(FileRecord, Option<i64>),
) -> Result<()> {
    let rows = file_records::table
        .order((
            file_records::user_id.asc(),
            file_records::path.asc(),
            file_records::id.desc(),
        ))
        .select((FileRecord::as_select(), file_records::created_at))
        .load_iter::<(FileRecord, Option<i64>), StreamingMode>(conn)?;

    for row in rows {
        let (record, created_at) = row?;
        f(record, created_at);
    }
    Ok(())
}

/// A record to delete.
pub struct Doomed {
    pub id: i32,
    pub user_id: i32,
    /// See `record_size`.
    pub size: i64,
}

/// Deletes records, in batches small enough for any backend's bind-parameter
/// limit, and stops counting them for their accounts.
pub fn delete_records(conn: &mut DbConnection, doomed: &[Doomed]) -> Result<()> {
    for batch in doomed.chunks(500) {
        let ids: Vec<i32> = batch.iter().map(|d| d.id).collect();
        let mut freed: HashMap<i32, i64> = HashMap::new();
        for d in batch {
            *freed.entry(d.user_id).or_default() += d.size;
        }
        conn.transaction(|conn| {
            for (user_id, size) in freed {
                diesel::update(accounts::table.find(user_id))
                    .set(accounts::record_bytes.eq(accounts::record_bytes - size))
                    .execute(conn)?;
            }
            diesel::delete(file_records::table.filter(file_records::id.eq_any(ids))).execute(conn)
        })?;
    }
    Ok(())
}

/// Whether the server that adds `accounts` has started on this database.
pub fn has_accounts(conn: &mut DbConnection) -> Result<bool> {
    #[cfg(feature = "database_sqlite")]
    let query = "EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'accounts')";
    #[cfg(feature = "database_postgres")]
    let query = "to_regclass('accounts') IS NOT NULL";
    diesel::select(sql::<diesel::sql_types::Bool>(query)).get_result(conn)
}

/// Whether the account's chunks are in its own folder (see `storage`), or
/// `None` if it has no row yet.
pub fn chunks_moved(conn: &mut DbConnection, user_id: i32) -> Result<Option<bool>> {
    accounts::table
        .find(user_id)
        .select(accounts::chunks_moved)
        .get_result(conn)
        .optional()
}

/// Gives the account a row, if it has none.
pub fn add_account(conn: &mut DbConnection, user_id: i32) -> Result<()> {
    #[cfg(feature = "database_sqlite")]
    diesel::insert_or_ignore_into(accounts::table)
        .values(accounts::user_id.eq(user_id))
        .execute(conn)?;
    #[cfg(feature = "database_postgres")]
    diesel::insert_into(accounts::table)
        .values(accounts::user_id.eq(user_id))
        .on_conflict_do_nothing()
        .execute(conn)?;
    Ok(())
}

/// The accounts whose chunks are in the shared tree, and what these are
/// counted for.
pub fn accounts_in_shared_tree(conn: &mut DbConnection) -> Result<Vec<(i32, i64)>> {
    accounts::table
        .filter(accounts::chunks_moved.eq(false))
        .select((accounts::user_id, accounts::stored_bytes))
        .load(conn)
}

/// Records that the account's chunks are in its folder, and what they count
/// for. Does nothing if another process was first.
pub fn mark_moved(conn: &mut DbConnection, user_id: i32, stored_bytes: i64) -> Result<()> {
    add_account(conn, user_id)?;
    diesel::update(
        accounts::table
            .find(user_id)
            .filter(accounts::chunks_moved.eq(false)),
    )
    .set((
        accounts::chunks_moved.eq(true),
        accounts::stored_bytes.eq(stored_bytes),
    ))
    .execute(conn)?;
    Ok(())
}

/// The accounts' chunks are to be moved again when they are next needed, but
/// not those of the accounts in `except`.
pub fn mark_not_moved(conn: &mut DbConnection, except: &[i32]) -> Result<()> {
    diesel::update(accounts::table.filter(accounts::user_id.ne_all(except)))
        .set(accounts::chunks_moved.eq(false))
        .execute(conn)?;
    Ok(())
}

/// What the chunks in the account's folder are counted for.
pub fn stored_bytes(conn: &mut DbConnection, user_id: i32) -> Result<Option<i64>> {
    accounts::table
        .find(user_id)
        .filter(accounts::chunks_moved.eq(true))
        .select(accounts::stored_bytes)
        .get_result(conn)
        .optional()
}

/// Counts `bytes` more for the account. Returns false, and counts nothing, if
/// that would take it over `limit`.
pub fn reserve_storage(
    conn: &mut DbConnection,
    user_id: i32,
    bytes: i64,
    limit: Option<i64>,
) -> Result<bool> {
    let counted = diesel::update(
        accounts::table
            .find(user_id)
            .filter(accounts::stored_bytes.le(limit.map_or(i64::MAX, |l| l - bytes))),
    )
    .set(accounts::stored_bytes.eq(accounts::stored_bytes + bytes))
    .execute(conn)?;
    Ok(counted > 0)
}

/// Counts `bytes` less for the account.
pub fn release_storage(conn: &mut DbConnection, user_id: i32, bytes: i64) -> Result<()> {
    diesel::update(accounts::table.find(user_id))
        .set(accounts::stored_bytes.eq(accounts::stored_bytes - bytes))
        .execute(conn)?;
    Ok(())
}

/// Corrects what the account's chunks are counted for, if it still is `was`.
/// Returns whether it was.
pub fn correct_storage(conn: &mut DbConnection, user_id: i32, was: i64, is: i64) -> Result<bool> {
    let corrected = diesel::update(
        accounts::table
            .find(user_id)
            .filter(accounts::stored_bytes.eq(was)),
    )
    .set(accounts::stored_bytes.eq(is))
    .execute(conn)?;
    Ok(corrected > 0)
}

#[cfg(all(test, feature = "database_sqlite"))]
mod tests {
    use super::*;
    use diesel::Connection;

    fn conn() -> DbConnection {
        use diesel_migrations::MigrationHarness;
        let mut conn = DbConnection::establish(":memory:").unwrap();
        conn.run_pending_migrations(super::super::middleware::MIGRATIONS)
            .unwrap();
        conn
    }

    fn insert(conn: &mut DbConnection, user_id: i32, path: &str, deleted: bool, chunk_ids: &str) {
        mark_moved(conn, user_id, 0).unwrap();
        let id = insert_new_record(
            conn,
            NewFileRecord {
                user_id,
                path: path.into(),
                deleted,
                chunk_ids: chunk_ids.into(),
            },
            None,
        );
        assert!(id.unwrap().is_some());
    }

    #[test]
    fn for_each_referenced_chunk_ids_visits_every_row() {
        let mut conn = conn();
        insert(&mut conn, 1, "a.cook", false, "old1,old2");
        insert(&mut conn, 1, "a.cook", false, "new1");
        insert(&mut conn, 1, "b.cook", false, "gone");
        insert(&mut conn, 1, "b.cook", true, "");
        insert(&mut conn, 2, "a.cook", false, "u2");

        let mut seen = Vec::new();
        for_each_referenced_chunk_ids(&mut conn, |ids| seen.push(ids.to_string())).unwrap();
        seen.sort();
        assert_eq!(seen, vec!["", "gone", "new1", "old1,old2", "u2"]);
    }

    #[test]
    fn records_count_until_they_are_deleted() {
        let mut conn = conn();
        let counted = |conn: &mut DbConnection| -> i64 {
            accounts::table
                .find(1)
                .select(accounts::record_bytes)
                .get_result(conn)
                .unwrap()
        };
        insert(&mut conn, 1, "a.cook", false, "abc");
        insert(&mut conn, 2, "other.cook", false, "abc");
        let size = record_size("a.cook", "abc");
        assert_eq!(counted(&mut conn), size);

        let next = |conn: &mut DbConnection, limit| {
            let record = NewFileRecord {
                user_id: 1,
                path: "b.cook".into(),
                deleted: false,
                chunk_ids: "abc".into(),
            };
            insert_new_record(conn, record, Some(limit)).unwrap()
        };
        assert_eq!(next(&mut conn, 2 * size - 1), None);
        let id = next(&mut conn, 2 * size).unwrap();
        assert_eq!(counted(&mut conn), 2 * size);

        let doomed = Doomed {
            id,
            user_id: 1,
            size,
        };
        delete_records(&mut conn, &[doomed]).unwrap();
        assert_eq!(counted(&mut conn), size);
    }
}
