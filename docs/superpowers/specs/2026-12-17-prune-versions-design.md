# Version Pruning

## Problem

`file_records` is append-only and every row is a restorable version of a file.
Since chunk GC keeps every chunk a row references (see
`2026-12-08-chunk-gc-design.md`), history and storage grow without bound. We
want to cap history at the newest N versions per file.

## Rules

- Versions are counted the way cook.md's history page (`RecipeHistory`)
  shows them. A **version** is a change of content: deletes and emptied files
  (no chunk ids) are not versions, and a row whose `chunk_ids` equal the
  version before it, skipping deletes and emptied files, belongs to that
  version. Older clients re-committed unchanged files, and some editors save
  by truncating or replacing a file, which leaves an empty commit or a delete
  between edits. A revert to earlier content is a new version.
- Walking a file newest first, the row that starts version `N + 1` and every
  older row are deleted, whatever they hold. Deletes and emptied files newer
  than that row are kept.
- The latest row is never deleted (`/metadata/list` depends on it), and
  neither is the latest content, even when the file was deleted since.
- Revised 2026-12-17: the first version counted a delete as a version and an
  emptied file as content, so a file saved through empty commits or deletes
  kept far fewer versions than the history page showed (14 shown became 4).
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
