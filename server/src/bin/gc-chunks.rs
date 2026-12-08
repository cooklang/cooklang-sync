//! Deletes chunk files no live file record references. See `gc::run_cli`.

fn main() -> std::process::ExitCode {
    cooklang_sync_server::gc::run_cli()
}
