use std::collections::HashSet;

use rocket::form::FromForm;

use super::models::NewFileRecord;
use crate::chunk_id::ChunkId;

#[derive(Debug, FromForm)]
pub(crate) struct CommitPayload<'r> {
    path: &'r str,
    deleted: bool,
    chunk_ids: &'r str,
}

/// Longer than any path a client can have a file at.
const MAX_PATH_BYTES: usize = 4096;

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
        && path.len() <= MAX_PATH_BYTES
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

    /// The chunks of the file, each once, or `None` if the list is not one a
    /// client sends. The list of a delete or an empty file is empty; inside a
    /// longer one there are no empty ids.
    pub(crate) fn chunks(&self) -> Option<Vec<String>> {
        let mut seen = HashSet::new();
        let mut chunks = Vec::new();
        let mut empty = 0;

        if self.deleted {
            return Some(chunks);
        }

        for c in self.chunk_ids.split(',') {
            let id = ChunkId::parse(c)?;
            if id.is_empty() {
                empty += 1;
            } else if seen.insert(c) {
                chunks.push(c.to_owned());
            }
        }

        // Two, not one, to leave room for a separator at either end.
        (empty <= 2).then_some(chunks)
    }
}

impl NewFileRecord {
    pub(crate) fn from_payload_and_user_id(payload: &CommitPayload<'_>, user_id: i32) -> Self {
        NewFileRecord {
            path: payload.path.into(),
            deleted: payload.deleted,
            // A deleted file has no content, whatever the client says.
            chunk_ids: if payload.deleted {
                String::new()
            } else {
                payload.chunk_ids.into()
            },
            user_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chunk_list_is_read_as_clients_send_it() {
        let chunks = |chunk_ids| {
            CommitPayload {
                path: "a.cook",
                deleted: false,
                chunk_ids,
            }
            .chunks()
        };

        assert_eq!(chunks(""), Some(vec![]));
        assert_eq!(chunks("a1,b2,a1"), Some(vec!["a1".into(), "b2".into()]));
        assert_eq!(chunks("a1,"), Some(vec!["a1".into()]));
        assert_eq!(chunks("a1,,,,b2"), None);
        assert_eq!(chunks("a1,../x"), None);
    }

    #[test]
    fn a_path_can_only_be_so_long() {
        assert!(is_safe_path(&"x".repeat(4096)));
        assert!(!is_safe_path(&"x".repeat(4097)));
    }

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
