//! Mirroring a folder to or from another computer (`cl sync`).
//!
//! One side is the source and the other the destination. Each pass lists
//! both folders, compares files by length and modification time, and copies
//! what is missing or different to the destination, giving each copy the
//! source's modification time so the next pass sees the two as the same.
//! With `delete`, what the source lacks is removed from the destination.
//! Nothing flows back from the destination: it is a one-way mirror, and a
//! file changed only at the destination is replaced by the source's copy.
//!
//! The host serves `SyncOp` streams on a `Sync` or `LanSync` connection
//! (`server::serve`); the client lists, plans and drives every change
//! (`engine::pass`). Copies go through the same resumable part files as
//! `cl send`, so a large file cut off part-way continues on the next attempt.
//! Links are never followed or copied.

mod audit;
mod engine;
mod peer;
mod scan;
mod server;

use std::time::Duration;

pub use audit::{
    FolderCompareMode, FolderSyncAudit, FolderSyncCache, FolderSyncMode, FolderSyncProgress,
    FolderSyncReport, MergeConflict, audit_folders, sync_folders_1to1,
};
pub use engine::{Job, Report, get_items, get_items_with_options, once, run, send_files_replace};
pub use peer::{Options, remote_subfolder};
pub use server::{host_folder, serve};

/// Copies in flight at once, so many small files don't wait on each other.
const PARALLEL: usize = 8;
/// Longest path a listing carries; anything longer is left out.
const MAX_PATH: usize = 8 * 1024;
/// Roughly how much of a listing goes in one message.
const LIST_CHUNK: usize = 32 * 1024;
/// How many times in a row a pass reconnects without getting further.
const RETRIES: u32 = 5;
const RECONNECT_FOR: Duration = Duration::from_secs(120);
/// How often `--watch` looks at a local or a remote source for changes.
const WATCH_LOCAL: Duration = Duration::from_secs(2);
const WATCH_REMOTE: Duration = Duration::from_secs(10);
/// `--watch` syncs this often even when the source looks unchanged, which
/// also repairs changes made at the destination.
const RESYNC: Duration = Duration::from_secs(10 * 60);
/// After a pass with failures, how soon `--watch` tries again.
const RETRY_FAILED: Duration = Duration::from_secs(60);

#[cfg(test)]
mod tests {
    use super::audit::{
        FolderSyncBaseline, audit_peer_folders, load_folder_baseline_from, save_folder_baseline_to,
        sync_peer_folders_1to1,
    };
    use super::engine::{Done, pass, summary, verify_push};
    use super::peer::{Peer, split_remote};
    use super::scan::{
        Listing, Meta, excluded, glob, is_valid_windows_name, plan, rel_path, same_time, scan,
    };
    #[cfg(unix)]
    use super::scan::{check_no_links, make_parents};
    #[cfg(unix)]
    use super::server::make_dir;
    use super::server::remove;
    use super::*;
    use crate::net::{self, Traffic};
    use crate::proto::{self, SyncEntry, SyncListing, SyncOp};
    use crate::transfer;
    use anyhow::Result;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime};

    fn file(bytes: u64, modified: i64) -> Meta {
        Meta {
            dir: false,
            bytes,
            modified,
        }
    }

    fn listing(entries: &[(&str, Meta)]) -> Listing {
        entries.iter().map(|(p, m)| (p.to_string(), *m)).collect()
    }

    #[test]
    fn matches_globs() {
        assert!(glob("*.tmp", "a.tmp"));
        assert!(glob("*.tmp", ".tmp"));
        assert!(!glob("*.tmp", "a.tmp.txt"));
        assert!(glob("node_modules", "node_modules"));
        assert!(glob("a*b*c", "aXXbYYc"));
        assert!(!glob("a*b*c", "aXXbYY"));
        assert!(glob("?.txt", "a.txt"));
        assert!(!glob("?.txt", "ab.txt"));
        assert!(glob("*", ""));
        assert!(excluded(".ord-1234.part", &[]));
        assert!(!excluded(".ord-notes.txt", &[]));
    }

    #[test]
    fn splits_remote_folders() {
        let s = |r| split_remote(r);
        let both = |a: &str, b: &str| (Some(a.to_string()), Some(b.to_string()));
        assert_eq!(s("~/Backup/Photos"), both("~/Backup/", "Photos"));
        assert_eq!(s("~/Backup/Photos/"), both("~/Backup/", "Photos"));
        assert_eq!(s("Photos"), both("~", "Photos"));
        assert_eq!(s("/srv/data"), both("/srv/", "data"));
        assert_eq!(s("/data"), both("/", "data"));
        assert_eq!(s(r"C:\Users\me\Docs"), both(r"C:\Users\me\", "Docs"));
        assert_eq!(s("~"), (Some("~".into()), None));
        assert_eq!(s("~/"), (Some("~/".into()), None));
        assert_eq!(s("/"), (Some("/".into()), None));
        assert_eq!(s(r"D:\"), (Some(r"D:\".into()), None));
        assert_eq!(s("Docs/.."), (Some("Docs/..".into()), None));
    }

    #[test]
    fn refuses_paths_that_leave_the_folder() {
        let root = Path::new("/sync");
        assert_eq!(
            rel_path(root, "a/b.txt").unwrap(),
            root.join("a").join("b.txt")
        );
        for bad in [
            "",
            "../x",
            "a/../../x",
            "/etc/passwd",
            "a//b",
            "a/./b",
            "a\\b",
        ] {
            assert!(rel_path(root, bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn compares_times_at_the_drive_precision() {
        assert!(same_time(1_700_000_000_123, 1_700_000_000_123));
        assert!(!same_time(1_700_000_000_123, 1_700_000_000_124));
        // A FAT or HFS+ copy keeps whole seconds.
        assert!(same_time(1_700_000_000_500, 1_700_000_000_000));
        assert!(same_time(1_700_000_001_500, 1_700_000_002_000));
        assert!(!same_time(1_700_000_000_500, 1_700_000_003_000));
    }

    #[test]
    fn plans_only_what_changed() {
        let src = listing(&[
            ("same.txt", file(5, 1_000_123)),
            ("newer.txt", file(5, 2_000_123)),
            ("new.txt", file(1, 1)),
            ("docs", Meta::DIR),
            ("docs/a.txt", file(1, 1)),
            ("empty", Meta::DIR),
            ("empty/deeper", Meta::DIR),
        ]);
        let dst = listing(&[
            ("same.txt", file(5, 1_000_123)),
            ("newer.txt", file(5, 1_000_123)),
            ("stale.txt", file(1, 1)),
            ("old", Meta::DIR),
            ("old/x", file(1, 1)),
        ]);
        let p = plan(&src, &dst, false);
        let copied: Vec<_> = p.copy.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(copied, ["docs/a.txt", "new.txt", "newer.txt"]);
        // `docs` is created by its file; only the innermost empty folder is made.
        assert_eq!(p.mkdir, ["empty/deeper"]);
        assert!(p.delete.is_empty());

        let p = plan(&src, &dst, true);
        assert_eq!(
            p.delete,
            [
                ("stale.txt".to_string(), false),
                ("old/x".to_string(), false),
                ("old".to_string(), true),
            ]
        );
        assert!(plan(&src, &src, true).is_empty());
    }

    #[test]
    fn replaces_mismatched_kinds() {
        let src = listing(&[("a", file(1, 1)), ("b", Meta::DIR)]);
        let dst = listing(&[("a", Meta::DIR), ("a/x", file(1, 1)), ("b", file(1, 1))]);
        let p = plan(&src, &dst, false);
        // A file is replaced by a folder, but a folder only goes with `delete`.
        assert_eq!(p.blocked, ["a"]);
        assert_eq!(p.delete, [("b".to_string(), false)]);
        assert_eq!(p.mkdir, ["b"]);
        let p = plan(&src, &dst, true);
        assert!(p.blocked.is_empty());
        assert_eq!(
            p.delete,
            [
                ("b".to_string(), false),
                ("a/x".to_string(), false),
                ("a".to_string(), true),
            ]
        );
        assert_eq!(p.copy, [("a".to_string(), file(1, 1))]);
    }

    #[test]
    fn scans_and_excludes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("a/node_modules/x"))?;
        std::fs::write(dir.path().join("a/keep.txt"), "hi")?;
        std::fs::write(dir.path().join("a/skip.tmp"), "")?;
        std::fs::write(dir.path().join(".ord-abc.part"), "")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc", dir.path().join("link"))?;
        let found = scan(dir.path(), &["node_modules".into(), "*.tmp".into()], false)?;
        let paths: Vec<_> = found.entries.keys().map(String::as_str).collect();
        assert_eq!(paths, ["a", "a/keep.txt"]);
        assert_eq!(found.entries["a/keep.txt"].bytes, 2);
        assert!(!found.incomplete);
        assert!(scan(&dir.path().join("missing"), &[], false).is_err());
        assert!(
            scan(&dir.path().join("missing"), &[], true)?
                .entries
                .is_empty()
        );
        Ok(())
    }

    fn tree(root: &Path) -> Vec<(String, String)> {
        let mut out: Vec<_> = scan(root, &[], false)
            .unwrap()
            .entries
            .into_iter()
            .map(|(p, m)| {
                let body = if m.dir {
                    "/".into()
                } else {
                    std::fs::read_to_string(root.join(&p)).unwrap()
                };
                (p, body)
            })
            .collect();
        out.sort();
        out
    }

    #[tokio::test]
    async fn pushes_and_pulls_over_quic() -> Result<()> {
        let hosted = tempfile::tempdir()?;
        let root = hosted.path().join("mirror");
        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let serving = root.clone();
        tokio::spawn(async move {
            while let Some(incoming) = server.accept().await {
                let conn = incoming.await.unwrap();
                tokio::spawn(serve(conn, "laptop".into(), serving.clone()));
            }
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;

        let src = tempfile::tempdir()?;
        std::fs::create_dir_all(src.path().join("docs/empty"))?;
        std::fs::write(src.path().join("a.txt"), "alpha")?;
        std::fs::write(src.path().join("docs/b.txt"), "bravo")?;
        let big: String = (0..3 * transfer::CHUNK + 5)
            .map(|i| (b'a' + (i % 26) as u8) as char)
            .collect();
        std::fs::write(src.path().join("docs/big.txt"), &big)?;
        let push = Peer::single(
            conn.clone(),
            Arc::new(src.path().to_path_buf()),
            "desk".into(),
            false,
        );
        let job = Job::default();

        // The first push creates the folder and copies everything.
        let mut done = Done::default();
        assert!(pass(&push, &job, &mut done).await?.is_empty());
        assert_eq!((done.copied, done.folders), (3, 1));
        assert_eq!(tree(&root), tree(src.path()));
        // Copies keep the source's times, so a second pass has nothing to do.
        let mut done = Done::default();
        pass(&push, &job, &mut done).await?;
        assert_eq!(done.progress(), 0);

        // Only the changed file goes; a removed one stays without `delete`.
        std::fs::write(src.path().join("a.txt"), "ALPHA, longer")?;
        std::fs::remove_file(src.path().join("docs/b.txt"))?;
        let mut done = Done::default();
        pass(&push, &job, &mut done).await?;
        assert_eq!((done.copied, done.deleted), (1, 0));
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt"))?,
            "ALPHA, longer"
        );
        assert!(root.join("docs/b.txt").exists());

        // A dry run changes nothing; `delete` then removes it.
        let deleting = Job {
            delete: true,
            ..Job::default()
        };
        let dry = Job {
            dry_run: true,
            ..deleting.clone()
        };
        let mut done = Done::default();
        pass(&push, &dry, &mut done).await?;
        assert_eq!(done.events, ["would delete docs/b.txt"]);
        assert!(root.join("docs/b.txt").exists());
        let mut done = Done::default();
        pass(&push, &deleting, &mut done).await?;
        assert_eq!(done.deleted, 1);
        assert_eq!(tree(&root), tree(src.path()));

        // A pull mirrors the host's folder into a new local one.
        let back = tempfile::tempdir()?;
        let pulled = back.path().join("copy");
        let pull = Peer {
            local: Arc::new(pulled.clone()),
            pull: true,
            ..push.clone()
        };
        let mut done = Done::default();
        assert!(pass(&pull, &job, &mut done).await?.is_empty());
        assert_eq!(tree(&pulled), tree(src.path()));
        let mut done = Done::default();
        pass(&pull, &job, &mut done).await?;
        assert_eq!(done.progress(), 0);

        // An empty source never wipes the destination.
        let empty = tempfile::tempdir()?;
        let wiper = Peer {
            local: Arc::new(empty.path().to_path_buf()),
            ..push.clone()
        };
        assert!(pass(&wiper, &deleting, &mut Done::default()).await.is_err());
        assert_eq!(tree(&root), tree(src.path()));

        // Nothing unfinished is left behind on either side.
        let leftovers = |dir: &Path| {
            walk(dir)
                .into_iter()
                .filter(|n| n.starts_with(transfer::PART_PREFIX))
                .count()
        };
        assert_eq!(leftovers(&root) + leftovers(&pulled), 0);
        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn stat_and_get_unique_download_single_files_without_overwriting() -> Result<()> {
        use crate::net::{self, Traffic};

        let host_dir = tempfile::tempdir()?;
        let local_dir = tempfile::tempdir()?;
        std::fs::write(host_dir.path().join("report.pdf"), b"remote-version")?;
        std::fs::create_dir_all(host_dir.path().join("Photos"))?;
        // Pre-existing local file must be kept, not overwritten.
        std::fs::write(local_dir.path().join("report.pdf"), b"local-version")?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = host_dir.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });

        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local_dir.path().to_path_buf()),
            Arc::from("studio"),
            true,
        );

        let dir_entry = peer.stat("Photos").await?;
        assert!(dir_entry.dir);

        let file_entry = peer.stat("report.pdf").await?;
        assert!(!file_entry.dir);
        assert_eq!(file_entry.bytes, b"remote-version".len() as u64);

        let saved = peer
            .get_unique(
                "report.pdf",
                Meta {
                    dir: false,
                    bytes: file_entry.bytes,
                    modified: file_entry.modified,
                },
            )
            .await?;
        assert_eq!(saved, "report (1).pdf");
        assert_eq!(
            std::fs::read(local_dir.path().join("report.pdf"))?,
            b"local-version"
        );
        assert_eq!(
            std::fs::read(local_dir.path().join("report (1).pdf"))?,
            b"remote-version"
        );
        conn.close(0u32.into(), b"done");
        Ok(())
    }

    /// Every name under `dir`, links and part files included.
    fn walk(dir: &Path) -> Vec<String> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            names.push(entry.file_name().into_string().unwrap());
            if entry.file_type().unwrap().is_dir() {
                names.extend(walk(&entry.path()));
            }
        }
        names
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_refuses_writes_through_links() -> Result<()> {
        let root = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        std::os::unix::fs::symlink(outside.path(), root.path().join("out"))?;
        assert!(make_dir(root.path(), "out/x").await.is_err());
        assert!(remove(root.path(), "out/y", false).await.is_err());
        assert!(
            make_parents(root.path(), &root.path().join("out/z.txt"))
                .await
                .is_err()
        );
        assert!(make_dir(root.path(), "fine/deeper").await.is_ok());
        // A symlink leaf at the destination path is refused too.
        std::fs::write(outside.path().join("secret"), "x")?;
        std::os::unix::fs::symlink(outside.path().join("secret"), root.path().join("file.txt"))?;
        assert!(
            check_no_links(root.path(), &root.path().join("file.txt")).is_err(),
            "symlink file destinations must be refused"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn host_folder_refuses_symlink_subfolders() -> Result<()> {
        let base = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        std::os::unix::fs::symlink(outside.path(), base.path().join("escape"))?;
        let err =
            server::host_folder(Some(base.path().to_str().unwrap()), Some("escape")).unwrap_err();
        assert!(
            err.to_string().contains("link"),
            "symlink subfolder should be refused: {err:#}"
        );
        // A missing subfolder is still fine: the first sync creates it.
        assert!(server::host_folder(Some(base.path().to_str().unwrap()), Some("fresh")).is_ok());
        Ok(())
    }

    #[test]
    fn summarises() {
        let mut done = Done::default();
        assert_eq!(summary(&done, 0, false), "in sync: nothing changed");
        assert_eq!(summary(&done, 0, true), "dry run: already in sync");
        done.copied = 2;
        done.bytes = 2048;
        done.deleted = 1;
        assert_eq!(
            summary(&done, 0, false),
            "in sync: copied 2 files (2.0 KB), deleted 1"
        );
        assert_eq!(
            summary(&done, 1, false),
            "not fully in sync: 1 file failed; copied 2 files (2.0 KB), deleted 1"
        );
        assert_eq!(
            summary(&done, 0, true),
            "dry run: would copy 2 files (2.0 KB), delete 1"
        );
    }

    #[tokio::test]
    async fn verify_push_detects_and_repairs_content_differences_and_checks_extras() -> Result<()> {
        use crate::net::{self, Traffic};

        let host_dir = tempfile::tempdir()?;
        let root = host_dir.path().join("dest");
        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let serve_root = root.clone();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "laptop".into(), serve_root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;

        let src = tempfile::tempdir()?;
        std::fs::create_dir_all(src.path().join("sub"))?;
        std::fs::write(src.path().join("a.txt"), b"original-aaaa")?;
        std::fs::write(src.path().join("sub/b.txt"), b"original-bbbb")?;

        let peer = Peer::single(
            conn.clone(),
            Arc::new(src.path().to_path_buf()),
            "desk".into(),
            false,
        );
        let job = Job {
            verify: true,
            strict_verify: false,
            ..Job::default()
        };

        // Initial push + verify succeeds with both files verified identical.
        let mut done = Done::default();
        assert!(pass(&peer, &job, &mut done).await?.is_empty());
        assert!(verify_push(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(done.verified, 2);
        assert_eq!(done.repaired, 0);
        assert_eq!(tree(&root), tree(src.path()));

        // Corrupt `sub/b.txt` at destination while keeping the exact same size and mtime,
        // so `plan()` alone would skip it.
        let dst_b = root.join("sub/b.txt");
        let orig_mtime = std::fs::metadata(&dst_b)?.modified()?;
        std::fs::write(&dst_b, b"CORRUPTD-bbbb")?;
        std::fs::File::options()
            .write(true)
            .open(&dst_b)?
            .set_modified(orig_mtime)?;

        let mut done = Done::default();
        assert!(pass(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(done.copied, 0, "size and mtime match so pass() skips it");
        assert!(verify_push(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(done.repaired, 1);
        assert_eq!(done.verified, 2);
        assert_eq!(std::fs::read(&dst_b)?, b"original-bbbb");

        // Extra file at destination: allowed with a warning in default mode,
        // rejected in strict `--verify` mode.
        std::fs::write(root.join("extra.txt"), b"stray")?;
        let mut done = Done::default();
        assert!(verify_push(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(done.verified, 2);

        let strict_job = Job {
            verify: true,
            strict_verify: true,
            ..Job::default()
        };
        let mut done = Done::default();
        let failed = verify_push(&peer, &strict_job, &mut done).await?;
        assert_eq!(failed.len(), 1);
        assert!(
            failed[0].contains("extra.txt"),
            "expected extra.txt in failure: {:?}",
            failed
        );

        // `hash_remote` returns exact SHA-256 for files and rejects directories.
        let expected = transfer::hash_file(&src.path().join("a.txt"))?;
        assert_eq!(peer.hash_remote("a.txt").await?, Some(expected));
        assert!(peer.hash_remote("sub").await.is_err());

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn partial_folder_transfer_skips_already_transferred_files_even_when_mtime_differs()
    -> Result<()> {
        use crate::net::{self, Traffic};

        let host_dir = tempfile::tempdir()?;
        let root = host_dir.path().join("dest");
        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let serve_root = root.clone();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "laptop".into(), serve_root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;

        let src = tempfile::tempdir()?;
        std::fs::write(src.path().join("a.txt"), b"alpha")?;
        std::fs::write(src.path().join("b.txt"), b"bravo")?;

        let peer = Peer::single(
            conn.clone(),
            Arc::new(src.path().to_path_buf()),
            "desk".into(),
            false,
        );
        let job = Job {
            verify: true,
            strict_verify: false,
            ..Job::default()
        };

        // Simulate a partial transfer where `a.txt` and `b.txt` were already copied.
        let mut done = Done::default();
        assert!(pass(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(done.copied, 2);

        // Shift `b.txt`'s mtime at destination while keeping its bytes identical,
        // and add a third untransferred file `c.txt` to the source.
        let dst_b = root.join("b.txt");
        let older = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&dst_b)?
            .set_modified(older)?;
        std::fs::write(src.path().join("c.txt"), b"charlie")?;

        // Next run skips both `a.txt` (same size+mtime) and `b.txt` (same size+SHA-256),
        // transferring only `c.txt`.
        let mut done = Done::default();
        assert!(pass(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(done.copied, 1);
        assert_eq!(done.skipped, 2);
        assert!(verify_push(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(done.verified, 3);
        assert_eq!(done.repaired, 0);
        assert_eq!(tree(&root), tree(src.path()));

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn get_unique_skips_identical_and_get_replace_overwrites_differing_file() -> Result<()> {
        use crate::net::{self, Traffic};

        let host_dir = tempfile::tempdir()?;
        let local_dir = tempfile::tempdir()?;
        std::fs::write(host_dir.path().join("same.bin"), b"identical-payload")?;
        std::fs::write(local_dir.path().join("same.bin"), b"identical-payload")?;
        std::fs::write(host_dir.path().join("clip.mp4"), b"new-full-quality-clip")?;
        std::fs::write(local_dir.path().join("clip.mp4"), b"old-partial")?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = host_dir.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });

        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local_dir.path().to_path_buf()),
            Arc::from("studio"),
            true,
        );

        // `get_unique` skips an already-identical file without creating `(1)`.
        let same_entry = peer.stat("same.bin").await?;
        let saved_same = peer
            .get_unique(
                "same.bin",
                Meta {
                    dir: false,
                    bytes: same_entry.bytes,
                    modified: same_entry.modified,
                },
            )
            .await?;
        assert_eq!(saved_same, "same.bin");
        assert!(!local_dir.path().join("same (1).bin").exists());

        // `get_replace` overwrites a differing file in place without `(1)`.
        let clip_entry = peer.stat("clip.mp4").await?;
        let saved_clip = peer
            .get_replace(
                "clip.mp4",
                Meta {
                    dir: false,
                    bytes: clip_entry.bytes,
                    modified: clip_entry.modified,
                },
            )
            .await?;
        assert_eq!(saved_clip, "clip.mp4");
        assert!(!local_dir.path().join("clip (1).mp4").exists());
        assert_eq!(
            std::fs::read(local_dir.path().join("clip.mp4"))?,
            b"new-full-quality-clip"
        );

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn multipath_sync_push_transfers_large_and_small_files_across_two_connections()
    -> Result<()> {
        let src = tempfile::tempdir()?;
        let dst = tempfile::tempdir()?;
        let large: Vec<u8> = (0..(4 * 1024 * 1024 + 4096))
            .map(|i| ((i * 19 + 3) % 251) as u8)
            .collect();
        std::fs::write(src.path().join("large.bin"), &large)?;
        for idx in 0..4 {
            std::fs::write(
                src.path().join(format!("small_{idx}.txt")),
                format!("payload-{idx}"),
            )?;
        }

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = dst.path().to_path_buf();
        let host = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            for _ in 0..2 {
                if let Some(incoming) = server.accept().await
                    && let Ok(conn) = incoming.await
                {
                    let root = root.clone();
                    tasks.spawn(async move {
                        serve(conn, "laptop".into(), root).await;
                    });
                }
            }
            while tasks.join_next().await.is_some() {}
        });

        let client1 = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let client2 = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn1 = client1.connect(addr, net::CERT_NAME)?.await?;
        let conn2 = client2.connect(addr, net::CERT_NAME)?.await?;

        let peer = Peer {
            conn: conn1.clone(),
            extra: vec![conn2.clone()],
            multipath: true,
            next_conn: Arc::new(AtomicUsize::new(0)),
            local: Arc::new(src.path().to_path_buf()),
            host: "desk".into(),
            cache_id: None,
            pull: false,
            local_hashes: Arc::new(AtomicUsize::new(0)),
            remote_hashes: Arc::new(AtomicUsize::new(0)),
            local_lists: Arc::new(AtomicUsize::new(0)),
            remote_lists: Arc::new(AtomicUsize::new(0)),
        };
        let job = Job {
            verify: true,
            strict_verify: true,
            ..Default::default()
        };
        let mut done = Done::default();
        assert!(pass(&peer, &job, &mut done).await?.is_empty());
        assert!(verify_push(&peer, &job, &mut done).await?.is_empty());
        assert_eq!(std::fs::read(dst.path().join("large.bin"))?, large);
        for idx in 0..4 {
            assert_eq!(
                std::fs::read_to_string(dst.path().join(format!("small_{idx}.txt")))?,
                format!("payload-{idx}")
            );
        }

        conn1.close(0u32.into(), b"done");
        conn2.close(0u32.into(), b"done");
        host.await?;
        Ok(())
    }

    #[tokio::test]
    async fn sync_1to1_mirror_and_merge_resolve_all_issues() -> Result<()> {
        // 1) Mirror local -> remote resolves content mismatch, size mismatch,
        //    only_local, and only_remote, while treating numbered files like
        //    `same (1).txt` as ordinary files so sync reaches 100%.
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        std::fs::write(local.path().join("same.txt"), b"identical")?;
        std::fs::write(remote.path().join("same.txt"), b"identical")?;
        std::fs::write(local.path().join("corrupt.bin"), b"abcd")?;
        std::fs::write(remote.path().join("corrupt.bin"), b"wxyz")?;
        std::fs::write(local.path().join("only_local.txt"), b"local")?;
        std::fs::write(local.path().join("same (1).txt"), b"identical")?;
        std::fs::write(remote.path().join("only_remote.txt"), b"remote")?;
        std::fs::write(remote.path().join("same (1).txt"), b"identical")?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = remote.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local.path().to_path_buf()),
            "desk".into(),
            false,
        );

        let cancel = AtomicBool::new(false);
        let mut cache = FolderSyncCache::default();
        let mut baseline = FolderSyncBaseline::default();
        let audit = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::DeepHash,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert!(!audit.is_synced());
        assert!(audit.deep_verified);
        assert_eq!(audit.verified_files, 2);
        assert_eq!(audit.content_mismatch, vec!["corrupt.bin"]);
        assert_eq!(audit.only_local, vec!["only_local.txt"]);
        assert_eq!(audit.only_remote, vec!["only_remote.txt"]);

        let force: BTreeSet<&str> = audit.content_mismatch.iter().map(String::as_str).collect();
        let mut report = FolderSyncReport::default();
        peer.reset_list_counts();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MirrorLocalToRemote,
            FolderCompareMode::Standard,
            &force,
            &mut cache,
            &mut baseline,
            &cancel,
            &mut report,
            &mut |_| {},
        )
        .await?;
        assert_eq!(
            peer.list_counts(),
            (1, 1),
            "single listing pass, no verify pass"
        );
        assert!(report.failed.is_empty(), "failed: {:?}", report.failed);
        assert!(report.audit.is_synced(), "audit: {:?}", report.audit);
        assert_eq!(report.audit.percent(), 100);
        assert_eq!(std::fs::read(remote.path().join("corrupt.bin"))?, b"abcd");
        assert_eq!(
            std::fs::read(remote.path().join("only_local.txt"))?,
            b"local"
        );
        assert!(!remote.path().join("only_remote.txt").exists());
        assert!(local.path().join("same (1).txt").exists());
        assert!(remote.path().join("same (1).txt").exists());
        conn.close(0u32.into(), b"done");

        // 2) Merge both ways keeps unique files from both sides (including numbered
        //    files) and resolves conflicts.
        let local2 = tempfile::tempdir()?;
        let remote2 = tempfile::tempdir()?;
        std::fs::write(local2.path().join("from_local.txt"), b"L")?;
        std::fs::write(remote2.path().join("from_remote.txt"), b"R")?;
        std::fs::write(local2.path().join("shared.txt"), b"local_ver")?;
        std::fs::write(remote2.path().join("shared.txt"), b"remote_version")?;
        std::fs::write(remote2.path().join("from_remote (1).txt"), b"R")?;

        let (server2, cert2) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr2 = server2.local_addr()?;
        let root2 = remote2.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server2.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root2).await;
        });
        let client2 = net::lan_client("127.0.0.1:0".parse()?, cert2.to_vec(), Traffic::Files)?;
        let conn2 = client2.connect(addr2, net::CERT_NAME)?.await?;
        let peer2 = Peer::single(
            conn2.clone(),
            Arc::new(local2.path().to_path_buf()),
            "desk".into(),
            false,
        );
        let mut merge_cache = FolderSyncCache::default();
        let mut merge_baseline = FolderSyncBaseline::default();
        let mut merge_report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer2,
            FolderSyncMode::MergeBothWays {
                conflict: MergeConflict::Remote,
            },
            FolderCompareMode::Standard,
            &BTreeSet::new(),
            &mut merge_cache,
            &mut merge_baseline,
            &cancel,
            &mut merge_report,
            &mut |_| {},
        )
        .await?;
        assert_eq!(peer2.list_counts(), (1, 1));
        assert!(
            merge_report.failed.is_empty(),
            "failed: {:?}",
            merge_report.failed
        );
        assert!(
            merge_report.audit.is_synced(),
            "audit: {:?}",
            merge_report.audit
        );
        assert_eq!(merge_report.audit.percent(), 100);
        assert_eq!(std::fs::read(remote2.path().join("from_local.txt"))?, b"L");
        assert_eq!(std::fs::read(local2.path().join("from_remote.txt"))?, b"R");
        assert_eq!(
            std::fs::read(local2.path().join("shared.txt"))?,
            b"remote_version"
        );
        assert_eq!(
            std::fs::read(local2.path().join("from_remote (1).txt"))?,
            b"R"
        );
        assert!(remote2.path().join("from_remote (1).txt").exists());
        conn2.close(0u32.into(), b"done");

        Ok(())
    }

    #[test]
    fn windows_name_validation_allows_leading_spaces_and_long_utf8_within_utf16_limit() {
        assert!(is_valid_windows_name(" leading space clip.mp4"));
        // 90 CJK chars = 270 UTF-8 bytes (> 240), but only 94 UTF-16 code units (<= 255).
        let long_cjk = format!("{}.mp4", "字".repeat(90));
        assert!(long_cjk.len() > 240);
        assert!(is_valid_windows_name(&long_cjk));

        assert!(!is_valid_windows_name("trailing. "));
        assert!(!is_valid_windows_name("trailing."));
        assert!(!is_valid_windows_name("bad:name.mp4"));
        assert!(!is_valid_windows_name("CON.txt"));
        assert!(!is_valid_windows_name("COM1"));
        assert!(!is_valid_windows_name("LPT³.txt"));
        assert!(is_valid_windows_name("Room³.txt"));
        assert!(!is_valid_windows_name(&"a".repeat(256)));
    }

    #[tokio::test]
    async fn remove_clears_readonly_files_and_leftover_part_files_in_deleted_dirs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ro = dir.path().join("readonly.txt");
        std::fs::write(&ro, b"locked")?;
        let mut perms = std::fs::metadata(&ro)?.permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&ro, perms)?;
        remove(dir.path(), "readonly.txt", false).await?;
        assert!(!ro.exists());

        let extra_dir = dir.path().join("stale_dir");
        std::fs::create_dir(&extra_dir)?;
        std::fs::write(extra_dir.join(".ord-abc123.part"), b"partial")?;
        remove(dir.path(), "stale_dir", true).await?;
        assert!(!extra_dir.exists());
        Ok(())
    }

    #[tokio::test]
    async fn standard_sync_skips_identical_diff_timestamp_files_without_repeat_hashing()
    -> Result<()> {
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        std::fs::create_dir_all(local.path().join("nested"))?;
        std::fs::create_dir_all(remote.path().join("nested"))?;

        std::fs::write(
            local.path().join("same_diff_mtime.bin"),
            b"identical-payload-1",
        )?;
        std::fs::write(
            remote.path().join("same_diff_mtime.bin"),
            b"identical-payload-1",
        )?;
        std::fs::write(
            local.path().join("nested/also_same.txt"),
            b"identical-payload-2",
        )?;
        std::fs::write(
            remote.path().join("nested/also_same.txt"),
            b"identical-payload-2",
        )?;
        std::fs::write(local.path().join("only_local.txt"), b"new-file")?;

        // Give the identical files clearly distinct modification times on remote.
        let older_1 = SystemTime::now() - Duration::from_secs(3600);
        let older_2 = SystemTime::now() - Duration::from_secs(7200);
        std::fs::File::options()
            .write(true)
            .open(remote.path().join("same_diff_mtime.bin"))?
            .set_modified(older_1)?;
        std::fs::File::options()
            .write(true)
            .open(remote.path().join("nested/also_same.txt"))?
            .set_modified(older_2)?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = remote.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local.path().to_path_buf()),
            "desk".into(),
            false,
        );

        let cancel = AtomicBool::new(false);
        // Initial Standard audit hashes each diff-timestamp file once on each side.
        let mut cache = FolderSyncCache::default();
        let mut baseline = FolderSyncBaseline::default();
        let audit = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::Standard,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert_eq!(audit.verified_files, 2);
        assert_eq!(audit.only_local, vec!["only_local.txt"]);
        assert!(audit.content_mismatch.is_empty());
        assert_eq!(peer.hash_counts(), (2, 2));

        // Mirror apply skips the identical files, does zero re-hashing, and lists once.
        peer.reset_hash_counts();
        peer.reset_list_counts();
        let mut report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MirrorLocalToRemote,
            FolderCompareMode::Standard,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut report,
            &mut |_| {},
        )
        .await?;
        assert_eq!(peer.list_counts(), (1, 1));
        assert!(report.failed.is_empty(), "failed: {:?}", report.failed);
        assert_eq!(report.copied_to_remote, 1);
        assert!(report.audit.is_synced(), "audit: {:?}", report.audit);
        assert_eq!(report.audit.verified_files, 3);
        assert_eq!(
            peer.hash_counts(),
            (0, 0),
            "unchanged files should not be re-hashed during mirror apply"
        );
        assert_eq!(
            std::fs::read(remote.path().join("only_local.txt"))?,
            b"new-file"
        );

        // Re-scan, MergeBothWays, and MirrorRemoteToLocal also do zero re-hashing for unchanged files.
        let rescan = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::Standard,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert!(rescan.is_synced());
        assert_eq!(rescan.verified_files, 3);
        assert_eq!(peer.hash_counts(), (0, 0));

        let mut merge_report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MergeBothWays {
                conflict: MergeConflict::Newer,
            },
            FolderCompareMode::Standard,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut merge_report,
            &mut |_| {},
        )
        .await?;
        assert_eq!(merge_report.copied_to_local, 0);
        assert_eq!(merge_report.copied_to_remote, 0);
        assert!(merge_report.audit.is_synced());
        assert_eq!(peer.hash_counts(), (0, 0));

        let mut pull_report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MirrorRemoteToLocal,
            FolderCompareMode::Standard,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut pull_report,
            &mut |_| {},
        )
        .await?;
        assert_eq!(pull_report.copied_to_local, 0);
        assert!(pull_report.audit.is_synced());
        assert_eq!(peer.hash_counts(), (0, 0));

        // Explicit Deep verify bypasses the cache and hashes every file fresh from disk.
        let deep = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::DeepHash,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert!(deep.is_synced());
        assert!(deep.deep_verified);
        assert_eq!(deep.verified_files, 3);
        assert_eq!(peer.hash_counts(), (3, 3));

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn standard_sync_rechecks_when_files_change_between_audit_and_apply() -> Result<()> {
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;

        let t_local = SystemTime::now() - Duration::from_secs(7200);
        let t_remote = SystemTime::now() - Duration::from_secs(3600);
        let set_time = |path: &Path, t: SystemTime| -> Result<()> {
            std::fs::File::options()
                .write(true)
                .open(path)?
                .set_modified(t)?;
            Ok(())
        };

        for name in [
            "local_edit.bin",
            "remote_edit.bin",
            "replaced_same_mtime.bin",
        ] {
            std::fs::write(local.path().join(name), b"same-bytes")?;
            std::fs::write(remote.path().join(name), b"same-bytes")?;
            set_time(&local.path().join(name), t_local)?;
            set_time(&remote.path().join(name), t_remote)?;
        }
        // Also seed a same-time content mismatch that will be fixed before apply.
        std::fs::write(local.path().join("fixed_before_apply.bin"), b"good-12345")?;
        std::fs::write(remote.path().join("fixed_before_apply.bin"), b"bad!-12345")?;
        set_time(&local.path().join("fixed_before_apply.bin"), t_local)?;
        set_time(&remote.path().join("fixed_before_apply.bin"), t_local)?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = remote.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local.path().to_path_buf()),
            "desk".into(),
            false,
        );

        let cancel = AtomicBool::new(false);
        let mut cache = FolderSyncCache::default();
        let mut baseline = FolderSyncBaseline::default();
        let audit = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::DeepHash,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert_eq!(audit.verified_files, 3);
        assert_eq!(audit.content_mismatch, vec!["fixed_before_apply.bin"]);
        let force: BTreeSet<&str> = audit.content_mismatch.iter().map(String::as_str).collect();

        // Mutate files between audit and apply:
        // 1) Local same-size edit with shifted mtime (even shifted to match remote's mtime!).
        std::fs::write(local.path().join("local_edit.bin"), b"LOCAL-EDIT")?;
        set_time(&local.path().join("local_edit.bin"), t_remote)?;

        // 2) Remote same-size edit with shifted mtime.
        std::fs::write(remote.path().join("remote_edit.bin"), b"REMOT-EDIT")?;
        set_time(
            &remote.path().join("remote_edit.bin"),
            t_remote + Duration::from_secs(60),
        )?;

        // 3) Atomic replacement on local that preserves exact byte size AND exact old mtime
        //    (changes file identity / inode+ctime on Unix, creation_time on Windows).
        let staging = local.path().join(".staging-tmp");
        std::fs::write(&staging, b"ATOMC-EDIT")?;
        set_time(&staging, t_local)?;
        std::fs::rename(&staging, local.path().join("replaced_same_mtime.bin"))?;

        // 4) Fix `fixed_before_apply.bin` on remote with a fresh mtime so apply should recheck and skip it.
        std::fs::write(remote.path().join("fixed_before_apply.bin"), b"good-12345")?;
        set_time(
            &remote.path().join("fixed_before_apply.bin"),
            t_remote + Duration::from_secs(120),
        )?;

        peer.reset_hash_counts();
        let mut report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MirrorLocalToRemote,
            FolderCompareMode::Standard,
            &force,
            &mut cache,
            &mut baseline,
            &cancel,
            &mut report,
            &mut |_| {},
        )
        .await?;
        assert!(report.failed.is_empty(), "failed: {:?}", report.failed);
        assert!(report.audit.is_synced(), "audit: {:?}", report.audit);
        // Only the 3 changed/differing files should have been copied; `fixed_before_apply.bin` was skipped.
        assert_eq!(report.copied_to_remote, 3);
        assert_eq!(
            std::fs::read(remote.path().join("local_edit.bin"))?,
            b"LOCAL-EDIT"
        );
        assert_eq!(
            std::fs::read(remote.path().join("remote_edit.bin"))?,
            b"same-bytes"
        );
        assert_eq!(
            std::fs::read(remote.path().join("replaced_same_mtime.bin"))?,
            b"ATOMC-EDIT"
        );
        assert_eq!(
            std::fs::read(remote.path().join("fixed_before_apply.bin"))?,
            b"good-12345"
        );
        // Only the changed side of each modified pair should have been re-hashed
        // (2 local: local_edit + replaced_same_mtime; 2 remote: remote_edit + fixed_before_apply).
        assert_eq!(peer.hash_counts(), (2, 2));

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn unavailable_hashes_on_old_peer_never_report_unverified_files_as_identical()
    -> Result<()> {
        // Minimal mock of an older host: answers `SyncOp::List` without `SyncListingStamps`
        // and closes the stream on `SyncOp::Hash` without returning a `FileDigest`.
        async fn serve_old_peer(conn: quinn::Connection, root: PathBuf) {
            while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                let root = root.clone();
                tokio::spawn(async move {
                    let Ok(Some((op, _, _))) = proto::read_sync_op(&mut recv).await else {
                        return;
                    };
                    match op {
                        SyncOp::List { exclude } => {
                            let _ = recv.stop(0u32.into());
                            let scanned = scan(&root, &exclude, true).unwrap();
                            let entries: Vec<SyncEntry> = scanned
                                .entries
                                .into_iter()
                                .map(|(path, meta)| SyncEntry {
                                    path,
                                    dir: meta.dir,
                                    bytes: meta.bytes,
                                    modified: meta.modified,
                                })
                                .collect();
                            if !entries.is_empty() {
                                let _ = proto::write_msg(&mut send, &SyncListing::Entries(entries))
                                    .await;
                            }
                            let _ = proto::write_msg(
                                &mut send,
                                &SyncListing::Done {
                                    incomplete: scanned.incomplete,
                                },
                            )
                            .await;
                            let _ = send.finish();
                        }
                        SyncOp::Hash { .. } => {
                            // Older host doesn't know `SyncOp::Hash` and closes the stream.
                            let _ = send.finish();
                        }
                        _ => {
                            let _ = send.finish();
                        }
                    }
                });
            }
        }

        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        let t_same = SystemTime::now() - Duration::from_secs(3600);
        let t_other = SystemTime::now() - Duration::from_secs(7200);

        std::fs::write(local.path().join("same_time.txt"), b"same-content")?;
        std::fs::write(remote.path().join("same_time.txt"), b"same-content")?;
        std::fs::File::options()
            .write(true)
            .open(local.path().join("same_time.txt"))?
            .set_modified(t_same)?;
        std::fs::File::options()
            .write(true)
            .open(remote.path().join("same_time.txt"))?
            .set_modified(t_same)?;

        std::fs::write(local.path().join("diff_time.txt"), b"local-bytes!")?;
        std::fs::write(remote.path().join("diff_time.txt"), b"remot-bytes!")?;
        std::fs::File::options()
            .write(true)
            .open(local.path().join("diff_time.txt"))?
            .set_modified(t_same)?;
        std::fs::File::options()
            .write(true)
            .open(remote.path().join("diff_time.txt"))?
            .set_modified(t_other)?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = remote.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve_old_peer(conn, root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local.path().to_path_buf()),
            "legacy".into(),
            false,
        );

        let cancel = AtomicBool::new(false);
        // Standard audit: `diff_time.txt` cannot be verified and must NOT be counted as identical.
        let mut cache = FolderSyncCache::default();
        let mut baseline = FolderSyncBaseline::default();
        let audit = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::Standard,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert!(!audit.hash_supported);
        assert!(!audit.is_synced());
        assert_eq!(audit.percent(), 0);
        assert_eq!(audit.verified_files, 1);
        assert_eq!(audit.unverified_files, 1);
        assert!(cache.remote.is_empty());

        // Deep verify on old peer: zero files reported identical or deep_verified.
        let deep = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::DeepHash,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert!(!deep.hash_supported);
        assert!(!deep.deep_verified);
        assert!(!deep.is_synced());
        assert_eq!(deep.verified_files, 0);
        assert_eq!(deep.unverified_files, 2);

        // Merge on old peer does not mark unverified diff-time files as synced.
        let mut merge_report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MergeBothWays {
                conflict: MergeConflict::Newer,
            },
            FolderCompareMode::Standard,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut merge_report,
            &mut |_| {},
        )
        .await?;
        assert!(!merge_report.audit.hash_supported);
        assert!(!merge_report.audit.is_synced());
        assert_eq!(merge_report.audit.unverified_files, 1);

        // Fast sync (names and sizes) works against old peers without calling `SyncOp::Hash`.
        peer.reset_hash_counts();
        let fast = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::NamesAndSizes,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert!(fast.is_synced());
        assert_eq!(fast.verified_files, 2);
        assert_eq!(fast.unverified_files, 0);
        assert_eq!(peer.hash_counts(), (0, 0));

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn fast_sync_names_and_sizes_skips_same_size_edits_with_zero_hashing() -> Result<()> {
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        let older = SystemTime::now() - Duration::from_secs(5400);

        // Same path, same type, same byte size, different timestamps AND different contents.
        std::fs::write(local.path().join("same_size.bin"), b"AAAA1111")?;
        std::fs::write(remote.path().join("same_size.bin"), b"ZZZZ9999")?;
        std::fs::File::options()
            .write(true)
            .open(remote.path().join("same_size.bin"))?
            .set_modified(older)?;

        // Different size, one-sided extras, and a numbered file that counts as an ordinary file.
        std::fs::write(local.path().join("diff_size.txt"), b"longer-local-copy")?;
        std::fs::write(remote.path().join("diff_size.txt"), b"short")?;
        std::fs::write(local.path().join("only_local.txt"), b"local-only")?;
        std::fs::write(remote.path().join("only_remote.txt"), b"remote-only")?;
        std::fs::write(local.path().join("same_size (1).bin"), b"AAAA1111")?;

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = remote.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local.path().to_path_buf()),
            "desk".into(),
            false,
        );

        let cancel = AtomicBool::new(false);
        let mut cache = FolderSyncCache::default();
        let mut baseline = FolderSyncBaseline::default();
        let audit = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::NamesAndSizes,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert_eq!(peer.hash_counts(), (0, 0));
        assert_eq!(audit.compare_mode, FolderCompareMode::NamesAndSizes);
        assert!(!audit.deep_verified);
        assert_eq!(audit.verified_files, 1);
        assert!(audit.content_mismatch.is_empty());
        assert_eq!(audit.size_mismatch, vec!["diff_size.txt"]);
        assert_eq!(
            audit.only_local,
            vec!["only_local.txt", "same_size (1).bin"]
        );
        assert_eq!(audit.only_remote, vec!["only_remote.txt"]);

        // Mirror local -> remote in Fast sync mode: single pass, zero comparison hashes, skips same_size.bin.
        peer.reset_list_counts();
        let mut report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MirrorLocalToRemote,
            FolderCompareMode::NamesAndSizes,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut report,
            &mut |_| {},
        )
        .await?;
        assert_eq!(peer.list_counts(), (1, 1));
        assert_eq!(peer.hash_counts(), (0, 0));
        assert!(report.failed.is_empty(), "failed: {:?}", report.failed);
        assert_eq!(report.copied_to_remote, 3);
        assert!(report.audit.is_synced(), "audit: {:?}", report.audit);
        assert_eq!(report.audit.percent(), 100);
        assert_eq!(report.audit.compare_mode, FolderCompareMode::NamesAndSizes);
        assert!(!report.audit.deep_verified);
        assert_eq!(
            std::fs::read(remote.path().join("same_size.bin"))?,
            b"ZZZZ9999",
            "Fast sync must skip copying same-path/type/size files even when contents differ"
        );
        assert_eq!(
            std::fs::read(remote.path().join("diff_size.txt"))?,
            b"longer-local-copy"
        );
        assert_eq!(
            std::fs::read(remote.path().join("only_local.txt"))?,
            b"local-only"
        );
        assert_eq!(
            std::fs::read(remote.path().join("same_size (1).bin"))?,
            b"AAAA1111"
        );
        assert!(!remote.path().join("only_remote.txt").exists());

        // Merge in Fast sync mode also skips same-size differing files with zero hashing and one listing pass.
        std::fs::write(remote.path().join("extra_from_remote.txt"), b"R2")?;
        peer.reset_list_counts();
        let mut merge_report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MergeBothWays {
                conflict: MergeConflict::Local,
            },
            FolderCompareMode::NamesAndSizes,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut merge_report,
            &mut |_| {},
        )
        .await?;
        assert_eq!(peer.list_counts(), (1, 1));
        assert_eq!(peer.hash_counts(), (0, 0));
        assert_eq!(merge_report.copied_to_local, 1);
        assert_eq!(merge_report.copied_to_remote, 0);
        assert!(merge_report.audit.is_synced());
        assert_eq!(merge_report.audit.percent(), 100);
        assert_eq!(
            std::fs::read(remote.path().join("same_size.bin"))?,
            b"ZZZZ9999"
        );
        assert_eq!(
            std::fs::read(local.path().join("extra_from_remote.txt"))?,
            b"R2"
        );

        // Explicit Deep verify still catches the same-size edit!
        let deep = audit_peer_folders(
            &peer,
            "Checking…",
            FolderCompareMode::DeepHash,
            &mut cache,
            &cancel,
            &mut |_| {},
        )
        .await?;
        assert!(deep.deep_verified);
        assert!(!deep.is_synced());
        assert_eq!(deep.content_mismatch, vec!["same_size.bin"]);

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn saved_baseline_resolves_single_side_edits_despite_clock_skew() -> Result<()> {
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        let store_dir = tempfile::tempdir()?;
        let store_path = store_dir.path().join("folder-sync-state.json");

        let base_time = SystemTime::now() - Duration::from_secs(3600);
        let older_clock = SystemTime::now() - Duration::from_secs(7200);
        let set_time = |path: &Path, t: SystemTime| -> Result<()> {
            std::fs::File::options()
                .write(true)
                .open(path)?
                .set_modified(t)?;
            Ok(())
        };

        std::fs::write(local.path().join("doc_a.txt"), b"v1-original")?;
        std::fs::write(remote.path().join("doc_a.txt"), b"v1-original")?;
        std::fs::write(local.path().join("doc_b.txt"), b"v1-original")?;
        std::fs::write(remote.path().join("doc_b.txt"), b"v1-original")?;
        for name in ["doc_a.txt", "doc_b.txt"] {
            set_time(&local.path().join(name), base_time)?;
            set_time(&remote.path().join(name), base_time)?;
        }

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = remote.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local.path().to_path_buf()),
            "desk".into(),
            false,
        );

        // First sync records the baseline for both common files and persists it.
        let cancel = AtomicBool::new(false);
        let mut cache = FolderSyncCache::default();
        let mut baseline = FolderSyncBaseline::default();
        let mut report1 = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MergeBothWays {
                conflict: MergeConflict::Newer,
            },
            FolderCompareMode::NamesAndSizes,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut report1,
            &mut |_| {},
        )
        .await?;
        assert!(report1.audit.is_synced());
        assert_eq!(baseline.files.len(), 2);

        save_folder_baseline_to(&store_path, "Room-PC", local.path(), "D:\\Docs", &baseline)?;
        let mut loaded =
            load_folder_baseline_from(&store_path, "room-pc", local.path(), "D:\\Docs");
        assert_eq!(loaded.files.len(), 2);

        // Edit doc_a.txt on REMOTE only, with a clock 1 hour BEHIND local.
        std::fs::write(remote.path().join("doc_a.txt"), b"v2-edited-on-remote")?;
        set_time(&remote.path().join("doc_a.txt"), older_clock)?;

        // Edit doc_b.txt on LOCAL only, with a clock 1 hour BEHIND remote.
        std::fs::write(local.path().join("doc_b.txt"), b"v2-edited-on-local-side")?;
        set_time(&local.path().join("doc_b.txt"), older_clock)?;

        // Second sync uses the saved baseline to pick the edited side for both files!
        peer.reset_list_counts();
        let mut report2 = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MergeBothWays {
                conflict: MergeConflict::Newer,
            },
            FolderCompareMode::NamesAndSizes,
            &BTreeSet::new(),
            &mut cache,
            &mut loaded,
            &cancel,
            &mut report2,
            &mut |_| {},
        )
        .await?;
        assert_eq!(peer.list_counts(), (1, 1));
        assert!(report2.audit.is_synced());
        assert_eq!(report2.copied_to_local, 1);
        assert_eq!(report2.copied_to_remote, 1);
        assert_eq!(
            std::fs::read(local.path().join("doc_a.txt"))?,
            b"v2-edited-on-remote"
        );
        assert_eq!(
            std::fs::read(remote.path().join("doc_b.txt"))?,
            b"v2-edited-on-local-side"
        );

        conn.close(0u32.into(), b"done");
        Ok(())
    }

    #[tokio::test]
    async fn merge_cancel_stops_before_remaining_files_and_marks_cancelled() -> Result<()> {
        let local = tempfile::tempdir()?;
        let remote = tempfile::tempdir()?;
        for i in 0..20 {
            std::fs::write(
                local.path().join(format!("file_{i:02}.txt")),
                format!("data-{i}"),
            )?;
        }

        let (server, cert) = net::test_server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let root = remote.path().to_path_buf();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            serve(conn, "viewer".into(), root).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec(), Traffic::Files)?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;
        let peer = Peer::single(
            conn.clone(),
            Arc::new(local.path().to_path_buf()),
            "desk".into(),
            false,
        );

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_on_progress = cancel.clone();
        let mut cache = FolderSyncCache::default();
        let mut baseline = FolderSyncBaseline::default();
        let mut report = FolderSyncReport::default();
        sync_peer_folders_1to1(
            &peer,
            FolderSyncMode::MergeBothWays {
                conflict: MergeConflict::Newer,
            },
            FolderCompareMode::NamesAndSizes,
            &BTreeSet::new(),
            &mut cache,
            &mut baseline,
            &cancel,
            &mut report,
            &mut move |progress| {
                if progress.done >= 1 {
                    cancel_on_progress.store(true, Ordering::Relaxed);
                }
            },
        )
        .await?;

        assert!(report.cancelled);
        assert!(report.audit.cancelled);
        assert!(!report.audit.is_synced());
        assert!(report.audit.percent() < 100);
        assert!(
            report.copied_to_remote > 0 && report.copied_to_remote < 20,
            "expected partial progress before stopping, got {}",
            report.copied_to_remote
        );
        assert_eq!(baseline.files.len(), report.copied_to_remote);

        conn.close(0u32.into(), b"done");
        Ok(())
    }
}
