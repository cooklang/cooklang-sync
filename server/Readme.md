# Storage quota

An account can store 1 GiB. Set `SYNC_STORAGE_QUOTA_BYTES` to change that, or
to `0` for no quota. An upload that would go over it is refused with 507, and
the account's sync stops until there is room.

What counts is the chunks an account uploaded that the server still stores, at
least 1 KiB each. A chunk that was already stored counts for whoever uploaded
it first. Chunks uploaded before the quota existed do not count. Deleting a
file does not free space by itself, because its versions stay restorable: space
is freed when `gc-chunks` deletes the chunks, after `prune-versions` dropped
the versions that used them. The latest content of a file is never pruned, so
deleting files alone does not get an account back under its quota.

`gc-chunks` needs a table that the server creates when it starts: deploy the
server first. Until then the job fails without deleting anything.

# Chunk garbage collection

`gc-chunks` deletes chunk files that no file record references. Every record
is a version of a file that can be restored, so superseded and deleted files
keep their chunks; use `prune-versions` to drop old versions. Unreferenced chunks
touched in the last `--min-age-hours` (default 24, must be above 1) are kept:
clients upload chunks before they commit, and commits refresh the mtime of
chunks they reference.

Deploy and restart the server version that ships `gc-chunks` before scheduling
it: the GC relies on that server refreshing the mtime of chunks that commits
reference. It refuses to delete anything if no record references any chunk
(e.g. pointed at the wrong database).

    gc-chunks --dry-run          # report only
    gc-chunks                    # delete
    gc-chunks --min-age-hours 72

It reads the database from the same Rocket config as the server
(`Rocket.toml` / `ROCKET_DATABASES`) and chunks from `UPLOAD_DIR`
(default `./upload`), and prints every deleted id plus a summary. Exit code 1
means some file could not be deleted or the run failed; 2 means bad
arguments. Run it from cron, e.g.
`docker compose run --rm sync-server /output/gc-chunks`.

A wrapper crate ships the same binary with:

    fn main() -> std::process::ExitCode {
        cooklang_sync_server::gc::run_cli()
    }

# Version pruning

`prune-versions --keep N` deletes file records older than the newest `N`
versions of each file (per user and path). Versions are counted the way
cook.md's history page shows them: a version is a change of content,
re-commits of unchanged content count once, and deletes and emptied files do
not count. The latest record of a file is always kept, because
`/metadata/list` returns it, and so is its latest content, even if the file
was deleted since. `--keep` is required and must be at least 1.

    prune-versions --keep 10 --dry-run   # report only
    prune-versions --keep 10             # delete

It reads the database like `gc-chunks` and prints a summary. Pruned records
are gone for good. Their chunks stay until the next `gc-chunks` run, so
schedule it after `prune-versions`:

    prune-versions --keep 10 && gc-chunks

A wrapper crate ships it with `cooklang_sync_server::prune::run_cli()`.

# TODO

- Error rendering
- use async instead of db_sync
