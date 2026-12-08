use diesel::dsl::sql;
use diesel::prelude::*;
use rocket_sync_db_pools::database;

use super::models::*;
use super::schema::*;

#[cfg(feature = "database_sqlite")]
pub type DbConnection = diesel::SqliteConnection;

#[cfg(feature = "database_postgres")]
pub type DbConnection = diesel::PgConnection;

#[database("metadata")]
pub(crate) struct Db(DbConnection);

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

/// Calls `f` with the `chunk_ids` of every live record: the latest record
/// for each `(user_id, path)`, unless that record is a delete. Chunks
/// referenced only by older records are never served again (`list` returns
/// latest only). Rows are streamed, not collected.
pub fn for_each_live_chunk_ids(conn: &mut DbConnection, mut f: impl FnMut(&str)) -> Result<()> {
    let latest = file_records::table
        .group_by((file_records::user_id, file_records::path))
        .select(diesel::dsl::max(file_records::id))
        .into_boxed()
        .select(sql::<diesel::sql_types::Integer>("max(id)"));

    let rows = file_records::table
        .filter(file_records::deleted.eq(false))
        .filter(file_records::id.eq_any(latest))
        .select(file_records::chunk_ids)
        .load_iter::<String, StreamingMode>(conn)?;

    for row in rows {
        f(&row?);
    }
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
    fn for_each_live_chunk_ids_visits_latest_non_deleted_row_per_user_and_path() {
        let mut conn = conn();
        insert(&mut conn, 1, "a.cook", false, "old1,old2");
        insert(&mut conn, 1, "a.cook", false, "new1");
        insert(&mut conn, 1, "b.cook", false, "gone");
        insert(&mut conn, 1, "b.cook", true, "");
        // Same path, other user: independent history.
        insert(&mut conn, 2, "a.cook", false, "u2");

        let mut live = Vec::new();
        for_each_live_chunk_ids(&mut conn, |ids| live.push(ids.to_string())).unwrap();
        live.sort();
        assert_eq!(live, vec!["new1".to_string(), "u2".to_string()]);
    }
}
