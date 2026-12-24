use std::convert::From;

use rocket::form::{Form, FromForm};

use super::models::NewFileRecord;
use crate::chunk_id::ChunkId;

#[derive(Debug, FromForm)]
pub(crate) struct CommitPayload<'r> {
    path: &'r str,
    deleted: bool,
    chunk_ids: &'r str,
}

/// Whether a path stays inside the folder a client joins it to. Clients up to
/// 0.7.0 write to whatever path a record has, so one that leaves the folder
/// must be neither stored nor listed.
///
/// Only what no client produces is refused: a refused commit stops the
/// client's sync. That is why `C:x.cook` passes, which leaves the folder on
/// Windows but is a plain file name elsewhere.
pub(crate) fn is_safe_path(path: &str) -> bool {
    let is_separator = |c| c == '/' || c == '\\';

    let mut start = path.chars();
    let is_drive = start.next().is_some_and(|c| c.is_ascii_alphabetic())
        && start.next() == Some(':')
        && start.next().is_none_or(is_separator);

    !path.is_empty()
        && !path.starts_with(is_separator)
        && !is_drive
        && !path.split(is_separator).any(|part| part == "..")
}

impl<'a> CommitPayload<'a> {
    pub(crate) fn path(&self) -> &str {
        self.path
    }

    pub(crate) fn is_delete(&self) -> bool {
        self.deleted
    }

    /// Returns chunks referenced by this commit that are not stored yet, or
    /// `None` if any of the chunk ids is invalid.
    pub(crate) fn non_local_chunks(&self) -> Option<Vec<ChunkId<'_>>> {
        let mut missing = Vec::new();

        for c in self.chunk_ids.split(',') {
            let id = ChunkId::parse(c)?;
            if !id.is_present() {
                missing.push(id);
            }
        }

        Some(missing)
    }
}

impl NewFileRecord {
    pub(crate) fn from_payload_and_user_id(payload: Form<CommitPayload<'_>>, user_id: i32) -> Self {
        NewFileRecord {
            path: payload.path.into(),
            deleted: payload.deleted,
            chunk_ids: payload.chunk_ids.into(),
            user_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_that_leave_the_folder_are_not_safe() {
        for path in [
            "",
            "..",
            "../x.cook",
            "a/../../x.cook",
            "a/..",
            "/etc/x.conf",
            "..\\x.cook",
            "a\\..\\..\\x.cook",
            "\\\\host\\share\\x.cook",
            "C:\\x.cook",
            "c:/x.cook",
        ] {
            assert!(!is_safe_path(path), "accepted {path:?}");
        }
    }

    #[test]
    fn paths_clients_send_are_safe() {
        for path in [
            "a.cook",
            "Soups/Borscht.cook",
            ".shopping-list",
            ".obsidian/notes.md",
            "Fall~24/a.cook",
            "Sauces: hot.cook",
            "A: first.cook",
            "Wait... what.cook",
            "..hidden/a.cook",
            "Plats\\Pates.cook",
        ] {
            assert!(is_safe_path(path), "refused {path:?}");
        }
    }
}
