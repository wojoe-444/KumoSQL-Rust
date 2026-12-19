//! Records the git commit of a source checkout in `KUMOSQL_GIT_COMMIT` for proof records.
//!
//! Offline and read-only: it runs `git rev-parse HEAD` in this crate's directory, and only when
//! the crate's own `Cargo.toml` is tracked by that repository, so a build from a packaged crate
//! (which has no checkout, or sits inside someone else's) records no commit. When there is no
//! `git`, no checkout or no commit, the variable is left unset and records carry `null`.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim().to_owned())
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=KUMOSQL_GIT_COMMIT");
    if std::env::var_os("KUMOSQL_GIT_COMMIT").is_some() {
        return; // set by a packager
    }
    let dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    if git(&dir, &["ls-files", "--error-unmatch", "Cargo.toml"]).is_none() {
        return;
    }
    let Some(commit) = git(&dir, &["rev-parse", "HEAD"]) else {
        return;
    };
    if commit.len() < 12 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    // a new commit moves the branch file; a checkout moves HEAD
    let mut watched = vec!["HEAD".to_owned()];
    if let Some(branch) = git(&dir, &["symbolic-ref", "-q", "HEAD"]) {
        watched.push(branch);
    }
    for name in watched {
        if let Some(path) = git(&dir, &["rev-parse", "--git-path", &name]) {
            let path = dir.join(path);
            if path.exists() {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
    println!("cargo:rustc-env=KUMOSQL_GIT_COMMIT={commit}");
}
