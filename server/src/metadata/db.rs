use diesel::dsl::sql;
use diesel::prelude::*;
use rocket_sync_db_pools::database;

use super::models::*;
use super::schema::*;

#[cfg(feature = "database_sqlite")]
type DbConnection = diesel::SqliteConnection;

#[cfg(feature = "database_postgres")]
type DbConnection = diesel::PgConnection;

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

#[cfg(all(test, feature = "database_sqlite"))]
mod history_tests {
    use super::*;
    use diesel::Connection;

    /// Commits can no longer repeat a record, but rows from before that check
    /// do, so they are inserted here directly.
    fn insert(conn: &mut DbConnection, path: &str, deleted: bool, chunk_ids: &str) -> i32 {
        insert_new_record(
            conn,
            NewFileRecord {
                user_id: 1,
                path: path.into(),
                deleted,
                chunk_ids: chunk_ids.into(),
            },
        )
        .unwrap()
    }

    #[test]
    fn history_leaves_out_repeats_and_keeps_the_first_of_each_run() {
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

        let a = insert(&mut conn, "Soup.cook", false, "a");
        insert(&mut conn, "Soup.cook", false, "a");
        insert(&mut conn, "Other.cook", false, "z");
        insert(&mut conn, "Soup.cook", false, "a");
        let b = insert(&mut conn, "Soup.cook", false, "b");
        let a_again = insert(&mut conn, "Soup.cook", false, "a");
        let deleted = insert(&mut conn, "Soup.cook", true, "");
        insert(&mut conn, "Soup.cook", true, "");
        let emptied = insert(&mut conn, "Soup.cook", false, "");

        let ids: Vec<i32> = history_for_path(&mut conn, 1, "Soup.cook")
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect();

        assert_eq!(ids, vec![a, b, a_again, deleted, emptied]);
    }
}
