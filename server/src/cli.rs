//! Shared setup for the maintenance binaries (`gc-chunks`, `prune-versions`).

use std::process::ExitCode;

use diesel::Connection;

use crate::metadata::db::DbConnection;

/// Connects to `databases.metadata.url` from the same Rocket config as the
/// server (`Rocket.toml` / `ROCKET_DATABASES`). Prints the reason and returns
/// the exit code on failure. Never prints the URL: it carries the password.
pub(crate) fn connect() -> Result<DbConnection, ExitCode> {
    let url: String = match rocket::Config::figment().extract_inner("databases.metadata.url") {
        Ok(url) => url,
        Err(e) => {
            eprintln!("no database configured (databases.metadata.url): {e}");
            return Err(ExitCode::FAILURE);
        }
    };
    DbConnection::establish(&url).map_err(|_| {
        eprintln!("cannot connect to the database at databases.metadata.url (check the URL and that the database is reachable)");
        ExitCode::FAILURE
    })
}
