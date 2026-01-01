//! Embed the build provenance in the serving binary.
//!
//! The package manifest records the commit, but a running service could not say which
//! commit it was: health only exposed the crate version. The build script captures the
//! git revision (or an explicit `GSWIKI_BUILD_COMMIT`) so operators can match a live
//! process to a build.

use std::{env, path::PathBuf, process::Command};

fn git(cwd: &PathBuf, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn main() {
    println!("cargo:rerun-if-env-changed=GSWIKI_BUILD_COMMIT");
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/index");

    let label = env::var("GSWIKI_BUILD_COMMIT")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let label = label.unwrap_or_else(|| {
        let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
        let commit = git(&manifest, &["rev-parse", "--short=12", "HEAD"])
            .unwrap_or_else(|| "unknown".to_owned());
        let dirty = git(&manifest, &["status", "--porcelain"])
            .map(|status| !status.is_empty())
            .unwrap_or(false);
        if dirty {
            format!("{commit}-dirty")
        } else {
            commit
        }
    });
    println!("cargo:rustc-env=GSWIKI_BUILD_COMMIT={label}");
}
