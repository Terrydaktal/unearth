use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

fn main() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    for path in ["src", "Cargo.toml", "Cargo.lock", "build.rs"] {
        println!("cargo:rerun-if-changed={path}");
    }
    let top = git(&root, &["rev-parse", "--show-toplevel"]);
    let own_checkout = top
        .as_deref()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(|path| Path::new(path.trim_end()).canonicalize().ok())
        .zip(root.canonicalize().ok())
        .is_some_and(|(top, root)| top == root);

    let mut sha = "unknown".to_owned();
    let mut dirty = false;
    if own_checkout {
        if let Some(head) = git(&root, &["rev-parse", "--verify", "HEAD"])
            .and_then(|bytes| String::from_utf8(bytes).ok())
        {
            let head = head.trim();
            if matches!(head.len(), 40 | 64) && head.bytes().all(|b| b.is_ascii_hexdigit()) {
                sha = head.to_owned();
            }
        }
        dirty = git(
            &root,
            &["status", "--porcelain=v1", "--untracked-files=normal"],
        )
        .is_some_and(|bytes| !bytes.is_empty());
        for path in ["HEAD", "index", "refs", "packed-refs"] {
            if let Some(path) = git(
                &root,
                &["rev-parse", "--path-format=absolute", "--git-path", path],
            )
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .filter(|path| Path::new(path.trim_end()).exists())
            {
                println!("cargo:rerun-if-changed={}", path.trim_end());
            }
        }
        if let Some(files) = git(
            &root,
            &[
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ],
        ) {
            for file in files.split(|&byte| byte == 0) {
                if let Some(file) = std::str::from_utf8(file).ok().filter(|file| {
                    !file.is_empty()
                        && !file.contains(['\n', '\r'])
                        && root.join(OsStr::new(file)).is_file()
                }) {
                    println!("cargo:rerun-if-changed={file}");
                }
            }
        }
    }
    println!("cargo:rustc-env=FSX_APP_GIT_SHA={sha}");
    println!("cargo:rustc-env=FSX_APP_GIT_DIRTY={dirty}");
}
