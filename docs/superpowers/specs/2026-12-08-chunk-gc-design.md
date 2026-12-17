# Chunk Garbage Collection

## Problem

The server stores chunks under `UPLOAD_DIR/<c0>/<c1>/<id>` (or `null/<id>`
for ids shorter than two characters, see `ChunkId::file_path` in
`server/src/chunk_id.rs`) and never deletes them. `file_records` is
append-only: every commit inserts a row, and every row is a version of a file
that we want people to be able to open and restore. Chunks of uploads that
were never committed stay on disk forever.

We want a job that can be run periodically (cron) to delete chunk files that
the database no longer needs.

## Goals

- Delete chunk files that no row in `file_records` references.
- Never delete a chunk a record references, including when a commit lands
  while the job runs.
- Be safe to run on production: dry-run mode, a printed summary, no touching of
  files that are not chunks.
- Work with both the SQLite and the Postgres feature.

## Non-goals

- Pruning old `file_records` rows: that is `prune-versions`, a separate job
  (see `2026-12-17-prune-versions-design.md`), whose removed rows this GC then
  collects.
- Removing empty directories under `UPLOAD_DIR`.
- Running GC inside the Rocket server process.
- Per-user accounting or quotas.

## Definitions

- **Referenced set:** the union of chunk ids (split on `,`, empty strings
  dropped) across all rows, `SELECT chunk_ids FROM file_records`. Superseded
  rows and rows from before a file was deleted are versions people can
  restore, so they count. Chunks are content-addressed and shared across users
  and paths, so the set is global.
- **Chunk file:** a regular file whose name passes `is_valid_chunk_id`, is
  non-empty, and whose location equals `ChunkId::parse(name).file_path()`
  relative to `UPLOAD_DIR`. Anything else is an *unknown* file and is never
  deleted.

## Design

### Library: `server/src/gc.rs` (`pub mod gc`)

```rust
pub struct GcOptions {
    pub upload_dir: PathBuf,
    pub min_age: Duration,   // default 24h
    pub dry_run: bool,
}

#[derive(Default, Debug)]
pub struct GcReport {
    pub scanned: u64,          // chunk files seen
    pub kept_referenced: u64,  // referenced by a record
    pub kept_young: u64,       // unreferenced but newer than min_age
    pub skipped_unknown: u64,  // files that are not chunk files
    pub deleted: u64,          // deleted (or would be, in dry-run)
    pub bytes_freed: u64,
    pub deleted_ids: Vec<String>, // sorted; printed by the CLI
    pub errors: Vec<String>,      // per-file I/O errors
}

pub fn collect_garbage(conn: &mut DbConnection, opts: &GcOptions)
    -> Result<GcReport, GcError>;

pub fn run_cli() -> std::process::ExitCode;
```

Algorithm:

1. Load the referenced set.
2. Walk `upload_dir` (two directory levels plus `null/`). For each chunk file:
   in referenced set → `kept_referenced`; mtime newer than `now - min_age` → `kept_young`;
   otherwise it becomes a deletion candidate.
3. Reload the referenced set (a commit may have referenced a candidate during the
   scan).
4. For each candidate absent from the fresh set: unless `dry_run`, remove the
   file; count it in `deleted` / `bytes_freed`, log it at info level. Per-file
   errors are recorded in `errors` and do not stop the run. A file that
   is already gone counts as neither deleted nor error.

`min_age` protects uploads whose commit has not landed yet: clients upload
chunks first and commit right after, so for a short window a valid chunk is
unreferenced.

### Commit refreshes chunk mtime

`ChunkId::is_present`, which the commit path uses to check that referenced
chunks exist, bumps the mtime of a present chunk that is older than 1 hour
(`REFERENCE_REFRESH`). `min_age` therefore counts from the last upload or the
last commit that referenced the chunk, so a commit that re-references an old
chunk (rename, revert, restore) protects it from a running GC. `min_age` must
stay well above 1 hour. If the refresh fails (file vanished, or not owned by
the server user), `is_present` reports the chunk missing, so the client
re-uploads it with a fresh mtime; the commit itself never fails because of it.

The referenced-set query is added to `server/src/metadata/db.rs` and the
`DbConnection` type alias is made `pub` so `gc` and the binary can use it.

### Binary: `gc-chunks` (`server/src/bin/gc_chunks.rs`)

A one-line `main` calling `cooklang_sync_server::gc::run_cli()`, so the
production wrapper crate can ship an identical binary.

`run_cli`:

- Reads the database URL from Rocket's figment
  (`rocket::Config::figment().extract_inner("databases.metadata.url")`), so it
  uses the same `Rocket.toml` / `ROCKET_DATABASES` configuration as the server.
- Reads the upload dir from `UPLOAD_DIR`, defaulting to `./upload` (same as
  `ChunkId::file_path`).
- Flags: `--dry-run`, `--min-age-hours N` (default 24). Unknown flags print
  usage and exit 2.
- Refuses to delete (also in a dry run) if the referenced set is empty while there
  are candidates, which means a wrong database rather than an empty system.
- Walks only directories chunk ids can produce: top-level `null` or a single
  character, and below a single-character directory, a single character.
  Anything else (e.g. `lost+found`) is counted as unknown and not read.
- Establishes a plain diesel connection; does not run migrations.
- Prints every deleted id and a summary. Exit code: 0 on success, 1 if any
  error was recorded or the run failed, 2 on bad arguments.

### Server hardening: `download_chunks`

Today the stream calls `File::open(..).expect("file present")`, which panics
mid-response when a chunk is missing. A client that listed just before
`prune-versions` and a GC run could request a chunk of a now-pruned record.

- Before streaming, check every requested chunk exists; if any is missing,
  respond `404`. The client treats this as an error and retries on its next
  sync loop, where `/list` returns the newer record.
- If opening a file still fails inside the stream (race), log and yield a
  section whose reader returns an I/O error, then stop. The response body
  errors and the connection is aborted, so the client gets a transport error
  and retries. Ending the stream cleanly is not an option: the client would
  see a valid multipart response with fewer parts and write truncated files.

### Production rollout (follow-up, cook-md/cook-md)

After releasing the server crate:

- Add `src/bin/gc-chunks.rs` calling `cooklang_sync_server::gc::run_cli()` and
  `src/bin/prune-versions.rs` calling `cooklang_sync_server::prune::run_cli()`.
- Copy `/output/target/release/gc-chunks` and
  `/output/target/release/prune-versions` into the image in the Dockerfile.
- Deploy and restart the server first (GC relies on its mtime refresh).
- Run each with `--dry-run` once (`prune-versions --keep N --dry-run`, then
  `gc-chunks --dry-run`), review the summaries, then add a host cron entry
  running `prune-versions --keep N && gc-chunks`.

## Residual risks

- A commit whose presence check runs between GC's re-stat and unlink of the
  same chunk (microseconds). The reload alone would not suffice: the delete
  loop can run for a long time, and re-referenced old chunks were not touched
  before the mtime refresh; the refresh plus the per-candidate re-stat narrow
  the race to that gap. Accepted.
- A client mid-download of a version pruned just before GC gets a failed sync
  once and self-heals on the next loop.
- The GC stat-to-unlink gap versus a concurrent commit's presence check would
  leave a record with a missing chunk; clients then get 404 for batches
  containing it until the file is edited again. Accepted, the window is
  microseconds.

## Follow-ups

- The client's `Chunker::save` truncates the target file before verifying all
  chunks are cached. It should check first and write via a temp file plus
  rename.

## Testing

Integration tests in `server/tests/gc_test.rs` against SQLite with a temp
upload dir and a temp DB (migrations applied in the test). Old mtimes set via
`File::set_modified`.

- Chunks of latest, superseded and deleted-file rows are kept.
- Chunk no row references is deleted, in `<c0>/<c1>/` and in `null/`.
- Unreferenced chunk newer than `min_age` is kept.
- `dry_run` deletes nothing but reports the same counts.
- Unknown files (bad name, wrong location) are left alone.
- Report counts and `bytes_freed` match.

Plus a server test that `/chunks/download` with a missing chunk returns 404
instead of panicking, and `cargo check -p cooklang-sync-server
--no-default-features --features database_postgres`.
