//! Deletes file records beyond the newest N versions. See `prune::run_cli`.

fn main() -> std::process::ExitCode {
    cooklang_sync_server::prune::run_cli()
}
