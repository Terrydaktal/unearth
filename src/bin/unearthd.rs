use std::process::ExitCode;

#[path = "../../build-support/app_version_runtime.rs"]
mod app_version_runtime;

fn main() -> ExitCode {
    app_version_runtime::handle_cli();
    unearth::run_fsxd()
}
