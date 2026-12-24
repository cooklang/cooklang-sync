-- What each account stores. The sizes are counted, not summed up on every
-- request. `chunks_moved` is set once the account's chunks are in its own
-- folder; see storage.rs.
CREATE TABLE accounts (
  user_id INTEGER PRIMARY KEY NOT NULL,
  chunks_moved BOOL DEFAULT FALSE NOT NULL,
  stored_bytes BIGINT DEFAULT 0 NOT NULL,
  record_bytes BIGINT DEFAULT 0 NOT NULL
);

-- As `record_size` in db.rs.
INSERT INTO accounts (user_id, record_bytes)
SELECT user_id, SUM(OCTET_LENGTH(path) + OCTET_LENGTH(chunk_ids) + 100)
FROM file_records
GROUP BY user_id;

-- Seconds since 1970. Empty for records from before this column, except
-- deletes: how long ago a file was deleted decides when it is pruned, and for
-- those that starts now.
ALTER TABLE file_records ADD COLUMN created_at BIGINT;
UPDATE file_records SET created_at = EXTRACT(EPOCH FROM NOW())::BIGINT WHERE deleted;
