-- What each account has uploaded and the server still stores, for the storage
-- quota. Chunks are shared, so the file itself does not say who uploaded it.
CREATE TABLE chunk_usage (
  user_id INTEGER NOT NULL,
  chunk_id VARCHAR NOT NULL,
  size BIGINT NOT NULL,
  PRIMARY KEY (user_id, chunk_id)
);
-- gc-chunks releases chunks by id, whoever uploaded them.
CREATE INDEX idx_chunk_usage_chunk_id ON chunk_usage (chunk_id);
