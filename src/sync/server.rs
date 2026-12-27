//! Host-side `SyncOp` RPC server and filesystem mutations.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use tokio::io::AsyncSeekExt;

use crate::proto::{
    self, FileDigest, SyncEntry, SyncListing, SyncListingStamps, SyncOp, SyncPut, UploadMultipath,
    UploadReply,
};
use crate::transfer::{self, Part, STALL, size};

use super::LIST_CHUNK;
use super::scan::{
    check_no_links, is_part_file, make_parents, millis, rel_path, scan, time, valid_name,
};

// ---------------------------------------------------------------------------
// The host's side

/// Serves sync requests on `conn` until it closes, for the folder `root`.
/// `from` names the other device, to keep its interrupted copies apart.
pub async fn serve(conn: quinn::Connection, from: String, root: PathBuf) {
    let root = Arc::new(root);
    let from: Arc<str> = from.into();
    let mut tasks = tokio::task::JoinSet::new();
    while let Ok((send, recv)) = conn.accept_bi().await {
        let (from, root) = (from.clone(), root.clone());
        tasks.spawn(async move {
            if let Err(e) = serve_op(send, recv, &from, &root).await {
                log::debug!("sync stream ended: {e:#}");
            }
        });
        while tasks.try_join_next().is_some() {}
    }
    // Let copies the connection cut off keep their parts for a resume.
    while tasks.join_next().await.is_some() {}
}

async fn serve_op(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    from: &str,
    root: &Path,
) -> Result<()> {
    let (op, compressed, multipath) = tokio::time::timeout(STALL, proto::read_sync_op(&mut recv))
        .await
        .context("no sync request")??
        .context("no sync request")?;
    match op {
        SyncOp::List { exclude } => {
            let _ = recv.stop(0u32.into());
            serve_list(send, root, exclude).await
        }
        SyncOp::Put(put) => {
            if let Some(UploadMultipath::Lane { transfer_id }) = multipath {
                return transfer::serve_multipath_lane(send, recv, from, transfer_id).await;
            }
            let result = save(
                &mut send, &mut recv, &put, compressed, multipath, from, root,
            )
            .await;
            match &result {
                Ok(_) => log::debug!("synced {} from {from}", put.path),
                Err(e) => log::warn!("could not sync {} from {from}: {e:#}", put.path),
            }
            answer_digest(send, recv, result.map(|sha256| (put.path, sha256))).await
        }
        SyncOp::Get {
            path,
            bytes,
            modified,
            offset,
        } => {
            let _ = recv.stop(0u32.into());
            serve_get(send, from, root, &path, bytes, modified, offset, compressed).await
        }
        SyncOp::MakeDir { path } => {
            let result = make_dir(root, &path).await;
            answer(send, recv, result.map(|()| path)).await
        }
        SyncOp::Delete { path, dir } => {
            let result = remove(root, &path, dir).await;
            if result.is_ok() {
                log::debug!("deleted {path} for {from}");
            }
            answer(send, recv, result.map(|()| path)).await
        }
        SyncOp::Stat { path } => {
            let _ = recv.stop(0u32.into());
            serve_stat(send, root, &path).await
        }
        SyncOp::Hash { path } => {
            let _ = recv.stop(0u32.into());
            serve_hash(send, root, &path).await
        }
    }
}

/// Sends the outcome of an operation and finishes the stream.
async fn answer(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    result: Result<String>,
) -> Result<()> {
    let reply = match result {
        Ok(name) => UploadReply::Saved { name },
        Err(e) => UploadReply::Failed(format!("{e:#}")),
    };
    // Stop the sender if a file was refused part-way.
    let _ = recv.stop(0u32.into());
    tokio::time::timeout(Duration::from_secs(5), async {
        proto::write_msg(&mut send, &reply).await?;
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await?
}

/// Sends `UploadReply::Saved` with its `FileDigest` extension, or `Failed`.
async fn answer_digest(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    result: Result<(String, [u8; 32])>,
) -> Result<()> {
    let _ = recv.stop(0u32.into());
    tokio::time::timeout(Duration::from_secs(5), async {
        match result {
            Ok((name, sha256)) => {
                proto::write_msg_with(
                    &mut send,
                    &UploadReply::Saved { name },
                    &FileDigest {
                        sha256: Some(sha256),
                    },
                )
                .await?;
            }
            Err(e) => {
                proto::write_msg(&mut send, &UploadReply::Failed(format!("{e:#}"))).await?;
            }
        }
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await?
}

async fn write_listing_chunk(
    send: &mut quinn::SendStream,
    chunk: Vec<SyncEntry>,
    stamps: Vec<[u8; 16]>,
) -> Result<()> {
    let msg = SyncListing::Entries(chunk);
    let ext = SyncListingStamps { stamps };
    // Append per-entry identity stamps when they fit inside the frame limit;
    // older clients ignore the extension and we fall back to plain entries if a
    // single very long path would exceed MAX_MESSAGE with stamps attached.
    let mut frame = vec![0u8; 4];
    frame = postcard::to_extend(&msg, frame)?;
    let msg_end = frame.len();
    if msg_end - 4 > proto::MAX_MESSAGE {
        anyhow::bail!("message too large ({} bytes)", msg_end - 4);
    }
    if let Ok(with_ext) = postcard::to_extend(&ext, frame) {
        if with_ext.len() - 4 <= proto::MAX_MESSAGE {
            frame = with_ext;
        } else {
            frame = with_ext;
            frame.truncate(msg_end);
        }
    } else {
        return proto::write_msg(send, &msg).await;
    }
    let body_len = (frame.len() - 4) as u32;
    frame[..4].copy_from_slice(&body_len.to_le_bytes());
    send.write_all(&frame).await?;
    Ok(())
}

async fn serve_list(mut send: quinn::SendStream, root: &Path, exclude: Vec<String>) -> Result<()> {
    let dir = root.to_path_buf();
    let scanned = tokio::task::spawn_blocking(move || scan(&dir, &exclude, true)).await?;
    let scan = match scanned {
        Ok(scan) => scan,
        Err(e) => {
            proto::write_msg(&mut send, &SyncListing::Failed(format!("{e:#}"))).await?;
            send.finish()?;
            return Ok(());
        }
    };
    let mut chunk = Vec::new();
    let mut stamps = Vec::new();
    let mut used = 0;
    for (path, meta) in scan.entries {
        let entry_bytes = path.len() + 40;
        if !chunk.is_empty() && used + entry_bytes > LIST_CHUNK {
            write_listing_chunk(
                &mut send,
                std::mem::take(&mut chunk),
                std::mem::take(&mut stamps),
            )
            .await?;
            used = 0;
        }
        used += entry_bytes;
        let stamp = if meta.dir {
            [0u8; 16]
        } else {
            scan.stamps.get(&path).copied().unwrap_or([0u8; 16])
        };
        chunk.push(SyncEntry {
            path,
            dir: meta.dir,
            bytes: meta.bytes,
            modified: meta.modified,
        });
        stamps.push(stamp);
    }
    if !chunk.is_empty() {
        write_listing_chunk(&mut send, chunk, stamps).await?;
    }
    proto::write_msg(
        &mut send,
        &SyncListing::Done {
            incomplete: scan.incomplete,
        },
    )
    .await?;
    send.finish()?;
    let _ = tokio::time::timeout(Duration::from_secs(5), send.stopped()).await;
    Ok(())
}

/// Receives a file into a part beside its place and swaps it in.
/// Returns the SHA-256 digest of the saved file.
#[allow(clippy::too_many_arguments)]
async fn save(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    put: &SyncPut,
    compressed: bool,
    multipath: Option<UploadMultipath>,
    from: &str,
    root: &Path,
) -> Result<[u8; 32]> {
    let dest = rel_path(root, &put.path)?;
    if let Ok(meta) = tokio::fs::symlink_metadata(&dest).await {
        ensure!(
            !meta.file_type().is_symlink(),
            "{} is a link, and sync doesn't follow links",
            dest.display()
        );
        ensure!(!meta.is_dir(), "{} is a folder", dest.display());
    }
    let parent = make_parents(root, &dest).await?;
    let id = transfer::part_id(from, &put.key, &put.path, put.bytes);
    let mut part = Part::open(&parent, Some(id), put.bytes).await?;
    if part.written > 0 {
        log::info!(
            "resuming {} from {from} at {} of {}",
            put.path,
            size(part.written),
            size(put.bytes)
        );
    }
    let mut tracker = transfer::TransferTracker::start(
        transfer::Direction::Incoming,
        from,
        &put.path,
        &root.display().to_string(),
        part.written,
        put.bytes,
    );
    let received = if let Some(UploadMultipath::Primary { transfer_id }) = multipath {
        part.receive_multipath(
            send,
            recv,
            from,
            transfer_id,
            put.bytes,
            compressed,
            Some(&mut tracker),
        )
        .await
    } else {
        transfer::reply_resume(send, part.written, compressed).await?;
        part.wait_for_sender_hash();
        part.receive(recv, put.bytes, compressed, None, Some(&mut tracker), None)
            .await
    };
    if let Err(e) = received {
        part.interrupted().await;
        return Err(e);
    }
    drop(tracker);
    part.finish_replacing(&dest, time(put.modified)).await
}

/// Sends a file the client saw in a listing, from `offset`.
#[allow(clippy::too_many_arguments)]
async fn serve_get(
    mut send: quinn::SendStream,
    from: &str,
    root: &Path,
    rel: &str,
    bytes: u64,
    modified: i64,
    offset: u64,
    compressed: bool,
) -> Result<()> {
    let opened = async {
        let path = rel_path(root, rel)?;
        check_no_links(root, &path)?;
        let meta = tokio::fs::symlink_metadata(&path)
            .await
            .with_context(|| format!("cannot read {rel}"))?;
        ensure!(meta.is_file(), "{rel} is not a file");
        let now = meta.modified().map(millis).unwrap_or(0);
        ensure!(
            meta.len() == bytes && now == modified,
            "{rel} changed since it was listed"
        );
        ensure!(offset <= bytes, "asked for more than the file holds");
        let mut file = tokio::fs::File::open(&path)
            .await
            .with_context(|| format!("cannot open {rel}"))?;
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        anyhow::Ok(file)
    }
    .await;
    let mut file = match opened {
        Ok(file) => file,
        Err(e) => {
            proto::write_msg(&mut send, &UploadReply::Failed(format!("{e:#}"))).await?;
            send.finish()?;
            return Ok(());
        }
    };
    transfer::reply_resume(&mut send, offset, compressed).await?;
    let mut tracker = transfer::TransferTracker::start(
        transfer::Direction::Outgoing,
        from,
        rel,
        &root.display().to_string(),
        offset,
        bytes,
    );
    let mut buf = vec![
        0u8;
        if compressed {
            transfer::CHUNK
        } else {
            transfer::RAW_CHUNK
        }
    ];
    let mut encoded = Vec::new();
    let mut sent = offset;
    while sent < bytes {
        let want = (bytes - sent).min(buf.len() as u64) as usize;
        let count = transfer::write_chunk(
            &mut file,
            &mut send,
            &mut buf[..want],
            compressed,
            &mut encoded,
        )
        .await
        .with_context(|| format!("could not send {rel}"))?;
        sent += count as u64;
        tracker.update(sent);
    }
    drop(tracker);
    log::info!("sent {rel} ({}) to {from}", size(bytes));
    send.finish()?;
    let _ = tokio::time::timeout(Duration::from_secs(5), send.stopped()).await;
    Ok(())
}

/// Describes one file or folder under `root`, for downloading individual files
/// or distinguishing files from folders.
async fn serve_stat(mut send: quinn::SendStream, root: &Path, rel: &str) -> Result<()> {
    let reply = match stat_entry(root, rel).await {
        Ok(entry) => SyncListing::Entries(vec![entry]),
        Err(e) => SyncListing::Failed(format!("{e:#}")),
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        proto::write_msg(&mut send, &reply).await?;
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await?
}

async fn stat_entry(root: &Path, rel: &str) -> Result<SyncEntry> {
    let path = rel_path(root, rel)?;
    check_no_links(root, &path)?;
    let meta = tokio::fs::symlink_metadata(&path)
        .await
        .with_context(|| format!("cannot read {rel}"))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "{rel} is a link, which cannot be transferred"
    );
    if meta.is_dir() {
        Ok(SyncEntry {
            path: rel.to_string(),
            dir: true,
            bytes: 0,
            modified: 0,
        })
    } else if meta.is_file() {
        Ok(SyncEntry {
            path: rel.to_string(),
            dir: false,
            bytes: meta.len(),
            modified: meta.modified().map(millis).unwrap_or(0),
        })
    } else {
        bail!("{rel} is neither a file nor a folder");
    }
}

/// Computes the SHA-256 digest of one regular file under `root`.
async fn serve_hash(mut send: quinn::SendStream, root: &Path, rel: &str) -> Result<()> {
    let result = hash_entry(root, rel).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        match result {
            Ok(sha256) => {
                proto::write_msg_with(
                    &mut send,
                    &UploadReply::Saved {
                        name: rel.to_string(),
                    },
                    &FileDigest {
                        sha256: Some(sha256),
                    },
                )
                .await?;
            }
            Err(e) => {
                proto::write_msg(&mut send, &UploadReply::Failed(format!("{e:#}"))).await?;
            }
        }
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await?
}

async fn hash_entry(root: &Path, rel: &str) -> Result<[u8; 32]> {
    let path = rel_path(root, rel)?;
    check_no_links(root, &path)?;
    let meta = tokio::fs::symlink_metadata(&path)
        .await
        .with_context(|| format!("cannot read {rel}"))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "{rel} is a link, which cannot be verified"
    );
    ensure!(meta.is_file(), "{rel} is not a file");
    tokio::task::spawn_blocking(move || transfer::hash_file(&path)).await?
}

/// The folder a `Request::Sync` names on this computer: `subfolder` in
/// `folder`, or in the received-files folder. `folder` must exist;
/// `subfolder` may not yet.
pub fn host_folder(folder: Option<&str>, subfolder: Option<&str>) -> Result<PathBuf> {
    let base = match folder.map(str::trim).filter(|f| !f.is_empty()) {
        Some(path) => transfer::chosen_folder(path)?,
        None => transfer::folder()?,
    };
    // `check_no_links` starts below the root, so a symlink root would let
    // sync write through to its target. Refuse links here instead.
    ensure_real_dir(&base)?;
    match subfolder {
        None => Ok(base),
        Some(name) => {
            ensure!(valid_name(name), "`{name}` is not a usable folder name");
            let root = base.join(name);
            if let Ok(meta) = std::fs::symlink_metadata(&root) {
                ensure!(
                    !meta.file_type().is_symlink(),
                    "{} is a link, and sync doesn't follow links",
                    root.display()
                );
                ensure!(meta.is_dir(), "{} is not a folder", root.display());
            }
            Ok(root)
        }
    }
}

fn ensure_real_dir(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "{} is a link, and sync doesn't follow links",
        path.display()
    );
    ensure!(meta.is_dir(), "{} is not a folder", path.display());
    Ok(())
}

pub(super) async fn make_dir(root: &Path, rel: &str) -> Result<()> {
    let path = rel_path(root, rel)?;
    check_no_links(root, &path)?;
    tokio::fs::create_dir_all(&path)
        .await
        .with_context(|| format!("could not create {}", path.display()))
}

pub(super) async fn remove(root: &Path, rel: &str, dir: bool) -> Result<()> {
    let path = rel_path(root, rel)?;
    check_no_links(root, &path)?;
    let mut result = if dir {
        tokio::fs::remove_dir(&path).await
    } else {
        tokio::fs::remove_file(&path).await
    };
    if let Err(e) = &result {
        if !dir && e.kind() == std::io::ErrorKind::PermissionDenied {
            // Windows (and NTFS read-only files) refuse deletion until the
            // read-only bit is cleared.
            if let Ok(meta) = tokio::fs::metadata(&path).await {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    #[allow(clippy::permissions_set_readonly_false)]
                    perms.set_readonly(false);
                    let _ = tokio::fs::set_permissions(&path, perms).await;
                    result = tokio::fs::remove_file(&path).await;
                }
            }
        } else if dir && e.kind() == std::io::ErrorKind::DirectoryNotEmpty {
            // Leftover `.ord-*.part` / `.resume` files are excluded from sync
            // listings; remove only those so an otherwise-empty folder can be deleted.
            if let Ok(mut entries) = tokio::fs::read_dir(&path).await {
                while let Ok(Some(entry)) = entries.next_entry().await {
                    if let Ok(name) = entry.file_name().into_string()
                        && is_part_file(&name)
                    {
                        let _ = tokio::fs::remove_file(entry.path()).await;
                    }
                }
            }
            result = tokio::fs::remove_dir(&path).await;
        }
    }
    match result {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("could not delete {}", path.display())),
    }
}
