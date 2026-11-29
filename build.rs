//! Records the commit and source checkout this build came from, so `ord`
//! can tell whether GitHub has a newer version and where to build it.
//!
//! - `ORD_COMMIT`: the full commit hash, when built from a git checkout.
//! - `ORD_REPO`: the main checkout, even when built in a linked worktree.
//! - `ORD_VERSION`: the version shown by `ord --version`.

use std::path::Path;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let text = text.trim();
    (out.status.success() && !text.is_empty()).then(|| text.to_string())
}

/// Reruns this script when `path` changes. A path that doesn't exist would
/// rerun it on every build, so those are skipped.
fn watch(path: Option<String>) {
    if let Some(path) = path.filter(|p| Path::new(p).exists()) {
        println!("cargo:rerun-if-changed={path}");
    }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let version = env!("CARGO_PKG_VERSION");
    let Some(commit) = git(&["rev-parse", "HEAD"]) else {
        println!("cargo:rustc-env=ORD_VERSION={version}");
        return;
    };
    let git_path = |name: &str| git(&["rev-parse", "--path-format=absolute", "--git-path", name]);
    watch(git_path("HEAD"));
    watch(git_path("packed-refs"));
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        watch(git_path(&branch));
    }
    if let Some(repo) = git(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .and_then(|dir| Path::new(&dir).parent().map(|p| p.display().to_string()))
    {
        // Git prints forward slashes on Windows too.
        let repo = if cfg!(windows) {
            repo.replace('/', "\\")
        } else {
            repo
        };
        println!("cargo:rustc-env=ORD_REPO={repo}");
    }
    println!("cargo:rustc-env=ORD_COMMIT={commit}");
    println!(
        "cargo:rustc-env=ORD_VERSION={version} ({})",
        &commit[..commit.len().min(7)]
    );
}
