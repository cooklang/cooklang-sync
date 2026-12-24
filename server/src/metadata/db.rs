use diesel::dsl::sql;
use diesel::prelude::*;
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
    pub(crate) async fn get(&self) -> Option<Db> {
        Db::get_one(self.0).await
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

pub fn insert_new_record(conn: &mut DbConnection, record: NewFileRecord) -> Result<i32> {
    diesel::insert_into(file_records::table)
        .values(record)
        .returning(file_records::id)
        .get_result(conn)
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

/// Every version of `path` this user has committed, oldest first, deletes
/// included. A record that repeats the one before it is left out: older
/// clients re-committed unchanged files. The first record of such a run is
/// the one kept, so its id does not change when the file is committed again.
pub fn history_for_path(
    conn: &mut DbConnection,
    user_id: i32,
    path: &str,
) -> Result<Vec<FileRecord>> {
    let mut records = file_records::table
        .filter(file_records::user_id.eq(user_id))
        .filter(file_records::path.eq(path))
        .order(file_records::id.asc())
        .select(FileRecord::as_select())
        .load::<FileRecord>(conn)?;

    records.dedup_by(|next, kept| next.chunk_ids == kept.chunk_ids && next.deleted == kept.deleted);

    Ok(records)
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

pub fn list(conn: &mut DbConnection, user_id: i32, jid: i32) -> Result<Vec<FileRecord>> {
    let subquery = file_records::table
        .filter(file_records::user_id.eq(user_id))
        .group_by(file_records::path)
        .select(diesel::dsl::max(file_records::id))
        .into_boxed()
        .select(sql::<diesel::sql_types::Integer>("max(id)"));

    file_records::table
        .filter(file_records::id.gt(jid))
        .filter(file_records::id.eq_any(subquery))
        .select(FileRecord::as_select())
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

/// Calls `f` with every record, ordered by `(user_id, path)` and newest
/// first within a path (the order of `idx_file_records_user_path_id`). Rows
/// are streamed, not collected.
pub fn for_each_record_newest_first_per_path(
    conn: &mut DbConnection,
    mut f: impl FnMut(FileRecord),
) -> Result<()> {
    let rows = file_records::table
        .order((
            file_records::user_id.asc(),
            file_records::path.asc(),
            file_records::id.desc(),
        ))
        .select(FileRecord::as_select())
        .load_iter::<FileRecord, StreamingMode>(conn)?;

    for row in rows {
        f(row?);
    }
    Ok(())
}

/// Deletes the records with the given ids, in batches small enough for any
/// backend's bind-parameter limit. Returns how many rows were deleted.
pub fn delete_records(conn: &mut DbConnection, ids: &[i32]) -> Result<usize> {
    let mut deleted = 0;
    for batch in ids.chunks(500) {
        deleted += diesel::delete(file_records::table.filter(file_records::id.eq_any(batch)))
            .execute(conn)?;
    }
    Ok(deleted)
}

/// Counts `chunks` (id and size) against the quota of `user_id`. Returns
/// false, and counts nothing, if that would take the account over `limit`.
/// Chunks already counted for this account are not counted again.
pub fn reserve_chunks(
    conn: &mut DbConnection,
    user_id: i32,
    chunks: &[(String, i64)],
    limit: Option<i64>,
) -> Result<bool> {
    let result = conn.transaction(|conn| {
        // Written before the sum is read: on SQLite this takes the write lock
        // first, so two uploads cannot both see room for themselves.
        let mut added = 0;
        for batch in chunks.chunks(500) {
            let rows: Vec<_> = batch
                .iter()
                .map(|(id, size)| {
                    (
                        chunk_usage::user_id.eq(user_id),
                        chunk_usage::chunk_id.eq(id),
                        chunk_usage::size.eq(size),
                    )
                })
                .collect();
            #[cfg(feature = "database_sqlite")]
            let insert = diesel::insert_or_ignore_into(chunk_usage::table).values(rows);
            #[cfg(feature = "database_postgres")]
            let insert = diesel::insert_into(chunk_usage::table)
                .values(rows)
                .on_conflict_do_nothing();
            added += insert.execute(conn)?;
        }

        if let (true, Some(limit)) = (added > 0, limit) {
            if stored_bytes(conn, user_id)? > limit {
                return Err(diesel::result::Error::RollbackTransaction);
            }
        }
        Ok(())
    });

    match result {
        Ok(()) => Ok(true),
        Err(diesel::result::Error::RollbackTransaction) => Ok(false),
        Err(e) => Err(e),
    }
}

/// What the account is counted as storing.
fn stored_bytes(conn: &mut DbConnection, user_id: i32) -> Result<i64> {
    chunk_usage::table
        .filter(chunk_usage::user_id.eq(user_id))
        .select(sql::<diesel::sql_types::BigInt>(
            "CAST(COALESCE(SUM(size), 0) AS BIGINT)",
        ))
        .get_result(conn)
}

/// Stops counting chunks for one account, because storing them failed.
pub fn release_chunks_of(conn: &mut DbConnection, user_id: i32, ids: &[String]) -> Result<()> {
    for batch in ids.chunks(500) {
        diesel::delete(
            chunk_usage::table
                .filter(chunk_usage::user_id.eq(user_id))
                .filter(chunk_usage::chunk_id.eq_any(batch)),
        )
        .execute(conn)?;
    }
    Ok(())
}

/// Stops counting a chunk for every account, because it is being deleted.
pub fn release_chunk(conn: &mut DbConnection, id: &str) -> Result<()> {
    diesel::delete(chunk_usage::table.filter(chunk_usage::chunk_id.eq(id))).execute(conn)?;
    Ok(())
}

#[cfg(all(test, feature = "database_sqlite"))]
mod tests {
    use super::*;
    use diesel::Connection;

    fn conn() -> DbConnection {
        let mut conn = DbConnection::establish(":memory:").unwrap();
        diesel::sql_query(
            "CREATE TABLE file_records (
               id INTEGER PRIMARY KEY NOT NULL,
               user_id INTEGER NOT NULL,
               path VARCHAR NOT NULL,
               deleted BOOL DEFAULT 0 NOT NULL,
               chunk_ids VARCHAR NOT NULL)",
        )
        .execute(&mut conn)
        .unwrap();
        conn
    }

    fn insert(conn: &mut DbConnection, user_id: i32, path: &str, deleted: bool, chunk_ids: &str) {
        insert_new_record(
            conn,
            NewFileRecord {
                user_id,
                path: path.into(),
                deleted,
                chunk_ids: chunk_ids.into(),
            },
        )
        .unwrap();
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
    fn history_leaves_out_repeats_and_keeps_the_first_of_each_run() {
        let mut conn = conn();
        // Commits can no longer repeat a record, but rows from before that
        // check do. Ids are given in order, from 1.
        insert(&mut conn, 1, "Soup.cook", false, "a");
        insert(&mut conn, 1, "Soup.cook", false, "a");
        insert(&mut conn, 1, "Other.cook", false, "z");
        insert(&mut conn, 1, "Soup.cook", false, "a");
        insert(&mut conn, 1, "Soup.cook", false, "b");
        insert(&mut conn, 1, "Soup.cook", false, "a");
        insert(&mut conn, 1, "Soup.cook", true, "");
        insert(&mut conn, 1, "Soup.cook", true, "");
        insert(&mut conn, 1, "Soup.cook", false, "");

        let ids: Vec<i32> = history_for_path(&mut conn, 1, "Soup.cook")
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect();

        assert_eq!(ids, vec![1, 5, 6, 7, 9]);
    }
}
