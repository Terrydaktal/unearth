#[path = "build-support/app_version.rs"]
mod app_version;

use std::path::PathBuf;
use std::process::Command;

fn main() {
    app_version::emit(".", "rust:.");
    // Use the snapshot already reserved by the adapter; a second Git query
    // could disagree with that snapshot and would repeat work on every build.
    let record =
        PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo OUT_DIR")).join("app-version.json");
    let output = Command::new(std::env::var_os("APP_VERSION_PYTHON").unwrap_or_else(|| "python3".into()))
        .arg("-c")
        .arg("import json, sys; dirty = json.load(open(sys.argv[1]))['dirty']; assert type(dirty) is bool; print(str(dirty).lower())")
        .arg(record)
        .output()
        .expect("read frozen application version record");
    assert!(
        output.status.success(),
        "invalid application version record: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dirty = std::str::from_utf8(&output.stdout).expect("boolean").trim();
    assert!(matches!(dirty, "true" | "false"), "invalid dirty field");
    println!("cargo:rustc-env=FSX_APP_GIT_DIRTY={dirty}");
}
