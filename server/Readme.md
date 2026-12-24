# Chunk storage

The chunks of all accounts are in one shared tree, `UPLOAD_DIR/<c>/<c>/`.

## Folders per account (off by default)

With `SYNC_USER_FOLDERS=1` every account gets a folder of its own,
`users/<user id>/` in `UPLOAD_DIR`, and only uses what is in there.

To see what turning it on will do, at any time and without changing anything:

    migrate-chunks --dry-run

It lists what each account stores, damaged chunks, and accounts over the limits
below (over 10 GiB and 200 MiB if none are set). It also works on the database
of an older server.

Moving an account means reading all its chunks once. To do that ahead of time:

    migrate-chunks --prepare

It links the chunks into the folders, but no account is moved: the server goes
on with the shared tree and does not look at the links. It can run while the
server does, and again at any time to add what is new. It refuses to run where
files cannot be linked, because it would copy everything. `gc-chunks` removes
links that are no longer needed, and counts the bytes of a chunk for each place
it is deleted from.

To turn it on, set the variable for the server and restart it. An account's
chunks are linked into its folder when it next syncs. Links take almost no
space, but the folder must be on the same file system as the tree, otherwise
files are copied. Then move the accounts that do not sync:

    migrate-chunks

Without the variable that is refused. Turning it off again stops moving
accounts; those that were moved stay in their folders. To put everything back
into the shared tree, or before going back to server 0.4.3 or older, stop the
server, unset the variable and run:

    migrate-chunks --back

That is not needed if the variable was never set.

Once `migrate-chunks` has moved every account without errors, and going back is
no longer an option, everything in `UPLOAD_DIR` except `users` can be deleted.

A damaged chunk, whose content is not what its id says, is moved as
`<id>.damaged`. It is still sent, because clients up to 0.7.0 stop syncing if a
chunk is missing, and replaced when a client next commits a file that uses it.

The chunk routes need the database: attach `metadata::stage()` as well as
`chunks::stage()`. A wrapper crate ships the job with
`cooklang_sync_server::migrate::run_cli()`.

# Limits

There are none by default. What each account stores is counted in the
`accounts` table either way.

| What an account can store | Variable |
|---|---|
| Chunks, at least 1 KiB each | `SYNC_STORAGE_QUOTA_BYTES` |
| File records in the database | `SYNC_RECORDS_QUOTA_BYTES` |

Both are in bytes, and `0` means no limit. What would go over a limit is
refused with 507. Clients after 0.7.0 then keep downloading and try to upload
again later; older ones stop syncing. Files can still be deleted.

In the shared tree, only chunks uploaded since the server was updated are
counted at first. `gc-chunks` then counts all chunks that an account's records
use, so run it once before setting a limit.

Deleting a file does not free space at once, because its versions stay
restorable. Space is freed when `prune-versions` drops old versions and, with
`--deleted-days`, deleted files, and `gc-chunks` then deletes their chunks. Run
both regularly.

# Chunk garbage collection

`gc-chunks` deletes chunk files that no file record references (in the folder of
an account: no record of that account), and counts again how much each account
stores. Every record is a version of a file that can be restored, so superseded
and deleted files keep their chunks; use `prune-versions` to drop old versions. Unreferenced chunks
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

With `--deleted-days N`, files deleted at least `N` days ago lose their content
too and can no longer be restored. Only the record of the delete stays, for
devices that have not seen it yet. Files deleted before the server recorded
dates count from the day it was updated.

    prune-versions --keep 10 --deleted-days 30 --dry-run   # report only
    prune-versions --keep 10 --deleted-days 30             # delete

Start the server version that ships it once before running it.

It reads the database like `gc-chunks` and prints a summary. Pruned records
are gone for good. Their chunks stay until the next `gc-chunks` run, so
schedule it after `prune-versions`:

    prune-versions --keep 10 --deleted-days 30 && gc-chunks

A wrapper crate ships it with `cooklang_sync_server::prune::run_cli()`.

# TODO

- Error rendering
- use async instead of db_sync
