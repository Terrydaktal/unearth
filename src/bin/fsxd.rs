use std::process::ExitCode;

#[path = "../../build-support/app_version_runtime.rs"]
mod app_version_runtime;

fn main() -> ExitCode {
    app_version_runtime::handle_cli();
    unearth::run_fsxd_with_identity(env!("CARGO_BIN_NAME"), env!("CARGO_PKG_VERSION"))
}
