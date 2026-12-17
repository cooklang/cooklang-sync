# Version Pruning

## Problem

`file_records` is append-only and every row is a restorable version of a file.
Since chunk GC keeps every chunk a row references (see
`2026-12-08-chunk-gc-design.md`), history and storage grow without bound. We
want to cap history at the newest N versions per file.

## Rules

- A **version** is a run of consecutive rows for one `(user_id, path)` with
  the same `deleted` and `chunk_ids`. Older clients re-committed unchanged
  files, so rows are not versions. A revert to earlier content is a new
  version.
- A delete is a version: it uses one of the N slots.
- Keep the newest `N` versions of each `(user_id, path)`; delete every row of
  older versions. The latest row is always in the newest version, so it is
  never deleted (`/metadata/list` depends on it).
- `N` is given with `--keep N` and is required (N >= 1); there is no default.

## Design

`server/src/prune.rs` (`pub mod prune`), binary `prune-versions` with a
one-line `main` calling `prune::run_cli()`, same shape as `gc-chunks`:

- `prune_versions(conn, &PruneOptions { keep, dry_run }) -> PruneReport`
  (`files`, `rows`, `files_pruned`, `rows_deleted`).
- Streams all rows ordered by `(user_id, path, id DESC)`, the order of
  `idx_file_records_user_path_id`, and plans in Rust (no window functions, so
  both backends share the code). Only the ids to delete are collected.
- Deletes after the read finishes, in batches of 500 ids. A commit landing in
  between only adds a newer version, so planned rows stay beyond the limit.
- CLI: `--keep N`, `--dry-run`; database from the Rocket figment like
  `gc-chunks` (shared `cli::connect`). Prints a summary only, no paths. Exit
  0 / 1 (failure) / 2 (bad arguments).

Chunks of pruned rows are collected by the next `gc-chunks` run. A commit
that re-references such a chunk before then refreshes its mtime, so GC keeps
it.

## Testing

Unit tests of the planner (newest versions kept, unchanged re-commits are one
version, revert is a version, delete is a version, latest row kept, files and
users independent) and argument parsing. SQLite integration tests: prune then
GC deletes exactly the chunks of pruned rows; dry run deletes nothing and
reports the same; more than one delete batch.
