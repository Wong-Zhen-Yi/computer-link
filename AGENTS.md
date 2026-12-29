# Repository Guidelines

## Platform Support

Every feature must work on Windows, Linux, and macOS unless the user explicitly narrows the scope. Use platform-specific implementations where needed to provide the same user-facing behavior. Verify each platform and report any verification gaps before calling the feature complete.

## Project Structure

Computer Link (formerly Open Remote Desktop, ORD) is a Rust 2024 project that builds one `computer-link` binary, installed as `cl`, plus a legacy `ord` binary that only exists so copies from before the rename keep updating. Linux X11 is the primary target. `src/lib.rs` dispatches CLI commands, `src/gui/` contains launcher UI modules. Chrome extension code and icons live in `chrome-extension/`, and launcher mockups live in `design-prototypes/`. Consult `docs/design.md` for connection and protocol changes and `docs/always-on-hosting.md` for background host changes.

## Build and Development

Install Rust and the GStreamer development packages listed in the README’s Build section.

- `cargo build --release` builds the executable at `target/release/computer-link`.
- `./target/release/computer-link config --check` reports dependency, encoder, and network diagnostics.
- `cargo fmt --check` checks formatting. Run `cargo fmt` to apply fixes.
- `bash scripts/check.sh [TEST FILTER]` runs formatting, clippy (with `CARGO_INCREMENTAL=0` so lints do not leave separate incremental caches), and the tests, one after another, with the dev profile, then prunes stale worktree and dependency build artifacts via `scripts/prune-target.sh`. Run it before a commit.
- `bash scripts/prune-target.sh [--now]` removes stale worktree, updater, and dependency build hashes and old incremental caches without forcing a clean dependency rebuild.
- `cargo test --lib MODULE` checks one module while you work.

Don't add `--release` to `clippy` or `test`. It costs several times the CPU and shares nothing with the dev build. Keep it for a program you will run, install or time. One compiler for this crate uses several GB of memory, so never run cargo commands in parallel.

In a linked T3 Code worktree, `scripts/check.sh` first runs `scripts/share-worktree-cargo.sh`. Run that script yourself before any other first Cargo build, or have T3 Code run it when it creates a worktree. Without it, the worktree compiles every dependency again. It adds a local Cargo config pointing to `target/t3-worktrees` in the main checkout. Use `cargo metadata --format-version 1 --no-deps` to find the configured output directory. It also gives the worktree its own codegen-unit count, which keeps Cargo from running another worktree's build of this crate as yours, so never set the shared `target-dir` by hand. Dependencies and the finished program's path are shared, so copy a binary out before building another branch if you need to keep it. A clean of the shared target affects every linked worktree that uses it.

## Coding Conventions

Use rustfmt’s four-space indentation, `snake_case` for Rust modules and functions, and `PascalCase` for Rust types. Match the surrounding JavaScript style in the Chrome extension. Append protocol variants in `src/proto.rs` and preserve existing discriminant positions because postcard encodes variants by index.

## Testing

Use Rust’s built-in test harness. Give test functions descriptive `snake_case` names that state the expected behavior. Don’t add tests that restate a constant or label, repeat what the compiler or a derive already guarantees, or check that something removed is still gone. Run `cargo test` for unit tests and Linux CLI integration tests in `tests/linux_cli.rs`. The CLI tests isolate home and XDG paths in temporary directories. See the README’s Tests section for the ignored desktop smoke tests that require a second host.

## Commits and Pull Requests

Use concise imperative subjects, as in “Add clipboard sync to desktop sessions.” In pull requests, summarize the behavior change, list the checks run, link related issues when available, and include screenshots for visible UI changes. Update `README.md` and `docs/design.md` when behavior changes.
