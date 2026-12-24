use std::{env, path::Path, process::Command};

/// Stamps the version: `VERSION` wins, then a tag of this repository, then the
/// package version. A bare commit hash (a repository without tags) says less
/// than the package version, so it is not used.
fn main() {
    println!("cargo:rerun-if-env-changed=VERSION");
    for path in [".git/HEAD", ".git/refs/tags", ".git/packed-refs"] {
        if Path::new(path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    println!("cargo:rerun-if-changed=build.rs");

    let version = env::var("VERSION")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(tag)
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap());
    println!("cargo:rustc-env=FLARESOLVERR_VERSION={}", version.trim());
}

fn tag() -> Option<String> {
    if !Path::new(".git").exists() {
        return None;
    }
    let output = Command::new("git")
        .args(["describe", "--tags"])
        .output()
        .ok()?;
    let version = String::from_utf8(output.stdout).ok()?;
    (output.status.success() && !version.trim().is_empty()).then_some(version)
}
