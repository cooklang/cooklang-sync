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
