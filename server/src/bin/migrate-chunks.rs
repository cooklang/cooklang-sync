//! Moves chunks into the folders of their accounts. See `migrate::run_cli`.

fn main() -> std::process::ExitCode {
    cooklang_sync_server::migrate::run_cli()
}
