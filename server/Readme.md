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

# TODO

- Error rendering
- use async instead of db_sync
