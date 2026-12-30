//! Records the commit and source checkout this build came from, so Computer
//! Link can tell whether GitHub has a newer version and where to build it.
//!
//! - `COMPUTER_LINK_COMMIT`: the full commit hash, when built from a git
//!   checkout.
//! - `COMPUTER_LINK_REPO`: the main checkout, even when built in a linked
//!   worktree.
//! - `COMPUTER_LINK_VERSION`: the version shown by `cl --version`.
//!
//! Debug builds (`cargo test`, `cargo clippy` and `cargo build` without
//! `--release`) record none of these. Cargo recompiles the whole crate
//! whenever this script runs again, so following `HEAD` there would cost a
//! full rebuild after every commit. Installed programs are release builds.
//!
//! A build without `COMPUTER_LINK_COMMIT` can't update itself, so this tries
//! hard to find it: `git` first, then the files in `.git` when `git` can't run. When
//! both fail, the script runs again on the next build instead of leaving
//! the missing commit in cargo's cache.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

fn git(args: &[&str], root: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let text = text.trim();
    (out.status.success() && !text.is_empty()).then(|| text.to_string())
}

/// Package root for this build script run. Must be read at runtime: cargo may
/// reuse a build-script binary compiled for another checkout that shares the
/// same `build.rs`, and `env!("CARGO_MANIFEST_DIR")` would stay stuck on that
/// other path (notably the main clone vs `target/update/src`).
fn manifest_dir() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

/// Reruns this script when `path` changes. A path that doesn't exist would
/// rerun it on every build, so those are skipped.
fn watch(path: &Path) {
    if path.exists() {
        println!("cargo:rerun-if-changed={}", normalize(path).display());
    }
}

/// Where git keeps this checkout's files, found without running git.
struct GitDir {
    /// `HEAD` lives here: `.git`, or `.git/worktrees/<name>` in a worktree.
    own: PathBuf,
    /// Refs and `packed-refs` live here: `.git` in both cases.
    common: PathBuf,
}

impl GitDir {
    fn find(root: &Path) -> Option<Self> {
        let dot_git = root.join(".git");
        let own = if dot_git.is_dir() {
            dot_git
        } else {
            // A linked worktree's `.git` is a file: `gitdir: <path>`.
            let text = fs::read_to_string(&dot_git).ok()?;
            let path = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
            if path.is_absolute() {
                path
            } else {
                root.join(path)
            }
        };
        let common = match fs::read_to_string(own.join("commondir")) {
            Ok(text) => own.join(text.trim()),
            Err(_) => own.clone(),
        };
        Some(Self { own, common })
    }

    /// The symbolic ref `HEAD` points to, like `refs/heads/master`.
    fn head_ref(&self) -> Option<String> {
        let head = fs::read_to_string(self.own.join("HEAD")).ok()?;
        Some(head.trim().strip_prefix("ref:")?.trim().to_string())
    }

    /// The commit `HEAD` names, read from `HEAD`, the loose ref or `packed-refs`.
    fn head_commit(&self) -> Option<String> {
        let is_hash = |s: &str| s.len() >= 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
        let Some(name) = self.head_ref() else {
            let head = fs::read_to_string(self.own.join("HEAD")).ok()?;
            return Some(head.trim().to_string()).filter(|h| is_hash(h));
        };
        if let Ok(text) = fs::read_to_string(self.common.join(&name)) {
            return Some(text.trim().to_string()).filter(|h| is_hash(h));
        }
        let packed = fs::read_to_string(self.common.join("packed-refs")).ok()?;
        packed.lines().find_map(|line| {
            let (hash, refname) = line.split_once(' ')?;
            (refname.trim() == name && is_hash(hash)).then(|| hash.to_string())
        })
    }
}

/// Resolves `.` and `..` in `path` without touching the disk.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Compiles `src/input_helper/main.rs` into the program that `src/input_helper`
/// embeds. It is not a cargo binary because the updater builds and replaces
/// only the main program. Checks run on another OS embed an empty file.
fn build_input_helper(root: &Path) {
    let source = root.join("src/input_helper/main.rs");
    watch(&source);
    watch(&root.join("src/input_helper/wire.rs"));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let exe = out.join("computer-link-input.exe");
    if !cfg!(windows) {
        fs::write(&exe, []).expect("could not write the input helper placeholder");
        return;
    }
    let mut rustc = Command::new(std::env::var_os("RUSTC").expect("RUSTC"));
    rustc
        .args(["--edition", "2024", "--crate-name", "computer_link_input"])
        .args(["-O", "-C", "panic=abort", "-C", "strip=symbols"])
        .args(["-C", "target-feature=+crt-static", "--target"])
        .arg(std::env::var_os("TARGET").expect("TARGET"))
        .arg("-o")
        .arg(&exe)
        .arg(&source);
    if let Some(linker) = std::env::var_os("RUSTC_LINKER") {
        let mut flag = std::ffi::OsString::from("linker=");
        flag.push(linker);
        rustc.arg("-C").arg(flag);
    }
    let status = rustc.status().expect("could not run rustc");
    assert!(status.success(), "could not build the input helper");
}

/// Writes `OUT_DIR/build_info.rs` instead of emitting `cargo:rustc-env` so a
/// new git commit only invalidates `src/build_info.rs` rather than busting
/// rustc's incremental cache for the entire crate.
fn write_build_info(commit: Option<&str>, repo: Option<&str>, version: &str) {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let path = out.join("build_info.rs");
    let opt = |value: Option<&str>| match value {
        Some(v) => format!("Some({v:?})"),
        None => "None".to_string(),
    };
    let contents = format!(
        "pub(crate) const COMMIT: Option<&str> = {};\n\
         pub(crate) const REPO: Option<&str> = {};\n\
         pub(crate) const VERSION: &str = {version:?};\n",
        opt(commit),
        opt(repo),
    );
    if fs::read_to_string(&path).ok().as_deref() != Some(&contents) {
        fs::write(&path, contents).expect("could not write build_info.rs");
    }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let version = env!("CARGO_PKG_VERSION");
    let root = manifest_dir();
    // Windows gives the main thread 1 MiB of stack where Linux and macOS give 8.
    // Unoptimized builds need more than 1 MiB just to parse the command line.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        build_input_helper(&root);
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let adapter = root.join("src/media/desktop_audio.m");
        watch(&adapter);
        // Rust-only cross-checks on machines without the Apple SDK skip the
        // adapter. Linking a Mac executable still requires the actual SDK.
        if cfg!(target_os = "macos") || std::env::var_os("SDKROOT").is_some() {
            let gst = pkg_config::Config::new()
                .cargo_metadata(false)
                .probe("gstreamer-app-1.0")
                .expect("GStreamer app headers");
            cc::Build::new()
                .file(adapter)
                .includes(gst.include_paths)
                .flag("-fobjc-arc")
                .flag("-fblocks")
                .compile("cl_audio");
        }
        for framework in ["Foundation", "CoreMedia", "AudioToolbox", "CoreFoundation"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
        let info = root.join("src/Info.plist");
        watch(&info);
        // The viewer runs as a standalone executable outside an app bundle.
        println!(
            "cargo:rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,{}",
            info.display()
        );
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        // Loading gio starts a GLib thread that scans the registry for app
        // associations, which costs 1 to 2 s of CPU in every process. Only
        // media code calls gio, so load it on the first call instead.
        println!("cargo:rustc-link-arg=/DELAYLOAD:gio-2.0-0.dll");
        println!("cargo:rustc-link-arg=delayimp.lib");
        // Targets that don't import gio would warn that the flag is unused.
        println!("cargo:rustc-link-arg=/IGNORE:4199");
    }
    // Cargo sets PROFILE to `debug` for the dev and test profiles, and to
    // `release` for release and release-update.
    if std::env::var("PROFILE").as_deref() == Ok("debug") {
        write_build_info(None, None, &format!("{version} (debug build)"));
        return;
    }
    // The updater writes this after checking out a commit in the private
    // worktree so a shared `CARGO_TARGET_DIR` can't keep a stale commit env.
    watch(&root.join(".computer-link-commit"));
    let dir = GitDir::find(&root);
    if let Some(dir) = &dir {
        watch(&dir.own.join("HEAD"));
        watch(&dir.common.join("packed-refs"));
        if let Some(name) = dir.head_ref() {
            watch(&dir.common.join(name));
        }
    }

    let commit = git(&["rev-parse", "HEAD"], &root).or_else(|| dir.as_ref()?.head_commit());
    let repo = git(
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        &root,
    )
    .map(PathBuf::from)
    .or_else(|| dir.as_ref().map(|d| normalize(&d.common)))
    .and_then(|common| common.parent().map(Path::to_path_buf));

    let Some(commit) = commit else {
        if dir.is_some() {
            println!(
                "cargo:warning=could not read the git commit, so this build of Computer Link can't \
                 update itself. Cargo retries on the next build"
            );
            // A path that never exists makes cargo rerun this script on
            // every build until the commit is found.
            println!("cargo:rerun-if-changed=.git/computer-link-commit-not-found");
        }
        write_build_info(None, None, &format!("{version} (local build)"));
        return;
    };
    let repo = repo.map(|repo| {
        // Git prints forward slashes on Windows too.
        let repo = repo.display().to_string();
        if cfg!(windows) {
            repo.replace('/', "\\")
        } else {
            repo
        }
    });
    let short = &commit[..commit.len().min(7)];
    // Installed updaters require the last parenthesized field to be the commit alone.
    let date = git(&["show", "-s", "--format=%cs", &commit], &root)
        .map_or_else(String::new, |date| format!(" {date}"));
    let version_label = format!("{version}{date} ({short})");
    write_build_info(Some(&commit), repo.as_deref(), &version_label);
}
