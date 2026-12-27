//! QUIC peer transport for folder sync, plus the `SyncPeer` seam for tests.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail, ensure};

use crate::lan::Route;
use crate::proto::{
    self, FileDigest, Request, SyncEntry, SyncListing, SyncListingStamps, SyncOp, SyncPut,
    UploadMultipath, UploadReply,
};
use crate::transfer::{self, Part, STALL, size};

use super::RECONNECT_FOR;
use super::engine::Job;
use super::scan::{
    FileFingerprint, Meta, Scan, check_no_links, fingerprint_from_meta, make_parents, millis,
    rel_path, scan, time, valid_name,
};
use super::server::{make_dir, remove};

// ---------------------------------------------------------------------------
// The client's side

/// Transport-independent seam used by the sync engine (`pass`, `verify_push`)
/// so sync logic can be tested deterministically without QUIC sockets.
pub(super) trait SyncPeer: Clone + Send + Sync + 'static {
    fn is_pull(&self) -> bool;
    fn local_root(&self) -> &Path;
    fn cache_id(&self) -> Option<&str> {
        None
    }
    fn is_connection_lost(&self) -> bool;
    fn list_local(
        &self,
        exclude: &[String],
    ) -> impl std::future::Future<Output = Result<Scan>> + Send;
    fn list_remote(
        &self,
        exclude: &[String],
    ) -> impl std::future::Future<Output = Result<Scan>> + Send;
    fn hash_local(&self, rel: &str) -> impl std::future::Future<Output = Result<[u8; 32]>> + Send;
    fn hash_remote(
        &self,
        rel: &str,
    ) -> impl std::future::Future<Output = Result<Option<[u8; 32]>>> + Send;
    fn copy(
        &self,
        rel: &str,
        meta: Meta,
        require_verify: bool,
        folder: Option<&transfer::FolderProgress>,
        modified_override: Option<i64>,
    ) -> impl std::future::Future<Output = Result<u64>> + Send;
    fn put(
        &self,
        rel: &str,
        planned_bytes: u64,
        require_verify: bool,
        folder: Option<&transfer::FolderProgress>,
        modified_override: Option<i64>,
    ) -> impl std::future::Future<Output = Result<u64>> + Send;
    fn delete(&self, rel: &str, dir: bool) -> impl std::future::Future<Output = Result<()>> + Send;
    fn make_dir(&self, rel: &str) -> impl std::future::Future<Output = Result<()>> + Send;
}

impl SyncPeer for Peer {
    fn is_pull(&self) -> bool {
        self.pull
    }

    fn local_root(&self) -> &Path {
        &self.local
    }

    fn cache_id(&self) -> Option<&str> {
        self.cache_id.as_deref()
    }

    fn is_connection_lost(&self) -> bool {
        self.conn.close_reason().is_some()
    }

    fn list_local(
        &self,
        exclude: &[String],
    ) -> impl std::future::Future<Output = Result<Scan>> + Send {
        Peer::list_local(self, exclude)
    }

    fn list_remote(
        &self,
        exclude: &[String],
    ) -> impl std::future::Future<Output = Result<Scan>> + Send {
        Peer::list_remote(self, exclude)
    }

    fn hash_local(&self, rel: &str) -> impl std::future::Future<Output = Result<[u8; 32]>> + Send {
        Peer::hash_local(self, rel)
    }

    fn hash_remote(
        &self,
        rel: &str,
    ) -> impl std::future::Future<Output = Result<Option<[u8; 32]>>> + Send {
        Peer::hash_remote(self, rel)
    }

    fn copy(
        &self,
        rel: &str,
        meta: Meta,
        require_verify: bool,
        folder: Option<&transfer::FolderProgress>,
        modified_override: Option<i64>,
    ) -> impl std::future::Future<Output = Result<u64>> + Send {
        Peer::copy(self, rel, meta, require_verify, folder, modified_override)
    }

    fn put(
        &self,
        rel: &str,
        planned_bytes: u64,
        require_verify: bool,
        folder: Option<&transfer::FolderProgress>,
        modified_override: Option<i64>,
    ) -> impl std::future::Future<Output = Result<u64>> + Send {
        Peer::put(
            self,
            rel,
            planned_bytes,
            require_verify,
            folder,
            modified_override,
        )
    }

    fn delete(&self, rel: &str, dir: bool) -> impl std::future::Future<Output = Result<()>> + Send {
        Peer::delete(self, rel, dir)
    }

    fn make_dir(&self, rel: &str) -> impl std::future::Future<Output = Result<()>> + Send {
        Peer::make_dir(self, rel)
    }
}

/// Talks to the host's `serve` on one connection (plus optional secondary
/// simultaneous LAN connections when speed is unlimited).
#[derive(Clone)]
pub(super) struct Peer {
    pub(super) conn: quinn::Connection,
    pub(super) extra: Vec<quinn::Connection>,
    pub(super) multipath: bool,
    pub(super) next_conn: Arc<AtomicUsize>,
    /// This computer's folder.
    pub(super) local: Arc<PathBuf>,
    /// The host's name, to keep interrupted pulls from different hosts apart.
    pub(super) host: Arc<str>,
    /// Stable `(host, remote_folder, local_folder)` key for `--fresh-mtime` sync cache.
    pub(super) cache_id: Option<Arc<str>>,
    pub(super) pull: bool,
    #[cfg(test)]
    pub(super) local_hashes: Arc<AtomicUsize>,
    #[cfg(test)]
    pub(super) remote_hashes: Arc<AtomicUsize>,
    #[cfg(test)]
    pub(super) local_lists: Arc<AtomicUsize>,
    #[cfg(test)]
    pub(super) remote_lists: Arc<AtomicUsize>,
}

impl Peer {
    #[allow(dead_code)]
    pub(super) fn single(
        conn: quinn::Connection,
        local: Arc<PathBuf>,
        host: Arc<str>,
        pull: bool,
    ) -> Self {
        Self {
            conn,
            extra: Vec::new(),
            multipath: false,
            next_conn: Arc::new(AtomicUsize::new(0)),
            local,
            host,
            cache_id: None,
            pull,
            #[cfg(test)]
            local_hashes: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            remote_hashes: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            local_lists: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            remote_lists: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[cfg(test)]
    pub(super) fn hash_counts(&self) -> (usize, usize) {
        (
            self.local_hashes.load(Ordering::Relaxed),
            self.remote_hashes.load(Ordering::Relaxed),
        )
    }

    #[cfg(test)]
    pub(super) fn reset_hash_counts(&self) {
        self.local_hashes.store(0, Ordering::Relaxed);
        self.remote_hashes.store(0, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(super) fn list_counts(&self) -> (usize, usize) {
        (
            self.local_lists.load(Ordering::Relaxed),
            self.remote_lists.load(Ordering::Relaxed),
        )
    }

    #[cfg(test)]
    pub(super) fn reset_list_counts(&self) {
        self.local_lists.store(0, Ordering::Relaxed);
        self.remote_lists.store(0, Ordering::Relaxed);
    }

    fn next_live_conn(&self) -> quinn::Connection {
        if self.extra.is_empty() {
            return self.conn.clone();
        }
        let mut live = Vec::with_capacity(1 + self.extra.len());
        if self.conn.close_reason().is_none() {
            live.push(&self.conn);
        }
        for c in &self.extra {
            if c.close_reason().is_none() {
                live.push(c);
            }
        }
        if live.len() >= 2 {
            live[self.next_conn.fetch_add(1, Ordering::Relaxed) % live.len()].clone()
        } else {
            live.first().copied().unwrap_or(&self.conn).clone()
        }
    }

    async fn open(&self, op: &SyncOp) -> Result<(quinn::SendStream, quinn::RecvStream)> {
        self.open_on(&self.conn, op).await
    }

    async fn open_on(
        &self,
        conn: &quinn::Connection,
        op: &SyncOp,
    ) -> Result<(quinn::SendStream, quinn::RecvStream)> {
        let (mut send, recv) = conn.open_bi().await?;
        match op {
            SyncOp::Put(put) => {
                proto::write_sync_op(&mut send, op, transfer::should_compress(&put.path), None)
                    .await?;
            }
            SyncOp::Get { path, .. } => {
                proto::write_sync_op(&mut send, op, transfer::should_compress(path), None).await?;
            }
            _ => {
                proto::write_msg(&mut send, op).await?;
            }
        }
        Ok((send, recv))
    }

    /// Runs an operation that is answered `Saved` or `Failed`.
    pub(super) async fn simple(&self, op: SyncOp) -> Result<()> {
        let (mut send, mut recv) = self.open(&op).await?;
        send.finish()?;
        let reply = tokio::time::timeout(STALL, proto::read_msg(&mut recv))
            .await
            .context("the host did not answer")??;
        match reply {
            Some(UploadReply::Saved { .. }) => Ok(()),
            Some(UploadReply::Failed(why)) => bail!("{why}"),
            _ => bail!("the host did not answer"),
        }
    }

    pub(super) async fn list_remote(&self, exclude: &[String]) -> Result<Scan> {
        #[cfg(test)]
        self.remote_lists.fetch_add(1, Ordering::Relaxed);
        let op = SyncOp::List {
            exclude: exclude.to_vec(),
        };
        let (mut send, mut recv) = self.open(&op).await?;
        send.finish()?;
        let mut scan = Scan::default();
        loop {
            let msg = tokio::time::timeout(
                Duration::from_secs(120),
                proto::read_msg_with::<SyncListing, SyncListingStamps>(&mut recv),
            )
            .await
            .context("the host did not finish listing the folder")??;
            match msg {
                Some((SyncListing::Entries(entries), ext)) => {
                    let has_stamps = ext.stamps.len() == entries.len();
                    for (idx, e) in entries.into_iter().enumerate() {
                        let meta = Meta {
                            dir: e.dir,
                            bytes: e.bytes,
                            modified: e.modified,
                        };
                        if has_stamps && !e.dir {
                            let stamp = ext.stamps[idx];
                            if stamp != [0u8; 16] {
                                scan.stamps.insert(e.path.clone(), stamp);
                            }
                        }
                        scan.entries.insert(e.path, meta);
                    }
                }
                Some((SyncListing::Done { incomplete }, _)) => {
                    scan.incomplete = incomplete;
                    return Ok(scan);
                }
                Some((SyncListing::Failed(why), _)) => {
                    bail!("the host could not list the folder: {why}")
                }
                None => bail!("the host stopped listing the folder part-way"),
            }
        }
    }

    pub(super) async fn list_local(&self, exclude: &[String]) -> Result<Scan> {
        #[cfg(test)]
        self.local_lists.fetch_add(1, Ordering::Relaxed);
        let (root, exclude, pull) = (self.local.clone(), exclude.to_vec(), self.pull);
        // A pull creates its folder on the first write.
        tokio::task::spawn_blocking(move || scan(&root, &exclude, pull)).await?
    }

    pub(super) async fn list_source(&self, exclude: &[String]) -> Result<Scan> {
        if self.pull {
            self.list_remote(exclude).await
        } else {
            #[cfg(test)]
            self.local_lists.fetch_add(1, Ordering::Relaxed);
            let (root, exclude) = (self.local.clone(), exclude.to_vec());
            tokio::task::spawn_blocking(move || super::scan::scan_entries(&root, &exclude, false))
                .await?
        }
    }

    pub(super) async fn delete(&self, rel: &str, dir: bool) -> Result<()> {
        if self.pull {
            remove(&self.local, rel, dir).await
        } else {
            let path = rel.to_string();
            self.simple(SyncOp::Delete { path, dir }).await
        }
    }

    pub(super) async fn make_dir(&self, rel: &str) -> Result<()> {
        if self.pull {
            make_dir(&self.local, rel).await
        } else {
            let path = rel.to_string();
            self.simple(SyncOp::MakeDir { path }).await
        }
    }

    /// Copies a file from the source to the destination. Returns its length.
    pub(super) async fn copy(
        &self,
        rel: &str,
        meta: Meta,
        require_verify: bool,
        folder: Option<&transfer::FolderProgress>,
        modified_override: Option<i64>,
    ) -> Result<u64> {
        if self.pull {
            self.get(rel, meta, folder).await.map(|()| meta.bytes)
        } else {
            self.put(rel, meta.bytes, require_verify, folder, modified_override)
                .await
        }
    }

    pub(super) async fn put(
        &self,
        rel: &str,
        planned_bytes: u64,
        require_verify: bool,
        folder: Option<&transfer::FolderProgress>,
        modified_override: Option<i64>,
    ) -> Result<u64> {
        let path = rel_path(&self.local, rel)?;
        check_no_links(&self.local, &path)?;
        let mut file = tokio::fs::File::open(&path)
            .await
            .with_context(|| format!("could not open {}", path.display()))?;
        // The file as it is now, which may have changed since the listing.
        let meta = file.metadata().await?;
        ensure!(meta.is_file(), "{} is not a file", path.display());
        let bytes = meta.len();
        if let Some(folder) = folder {
            folder.adjust_total(planned_bytes, bytes);
        }
        let key = transfer::file_key(&path, &meta).unwrap_or_else(random_key);
        let modified =
            modified_override.unwrap_or_else(|| meta.modified().map(millis).unwrap_or(0));
        let put = SyncPut {
            path: rel.to_string(),
            bytes,
            modified,
            key,
        };
        let mut live = Vec::with_capacity(1 + self.extra.len());
        if self.conn.close_reason().is_none() {
            live.push(self.conn.clone());
        }
        for c in &self.extra {
            if c.close_reason().is_none() {
                live.push(c.clone());
            }
        }
        if self.multipath && live.len() >= 2 && bytes >= transfer::MULTIPATH_MIN_BYTES {
            drop(file);
            let transfer_id = transfer::random_transfer_id();
            let (mut send, mut recv) = live[0].open_bi().await?;
            proto::write_sync_op(
                &mut send,
                &SyncOp::Put(put),
                transfer::should_compress(rel),
                Some(UploadMultipath::Primary { transfer_id }),
            )
            .await?;
            let start = transfer::await_resume(&mut recv, bytes).await?;
            let mut reached = 0;
            transfer::stream_file_multipath(
                &live,
                &path,
                &mut send,
                &mut recv,
                rel,
                bytes,
                start,
                transfer_id,
                require_verify,
                &mut reached,
                folder,
                |conn, tid| async move {
                    let (mut s, r) = conn.open_bi().await?;
                    let lane_put = SyncOp::Put(SyncPut {
                        path: String::new(),
                        bytes: 0,
                        modified: 0,
                        key: [0; 16],
                    });
                    proto::write_sync_op(
                        &mut s,
                        &lane_put,
                        false,
                        Some(UploadMultipath::Lane { transfer_id: tid }),
                    )
                    .await?;
                    Ok((s, r))
                },
            )
            .await?;
            return Ok(bytes);
        }
        let target_conn = if live.len() >= 2 {
            &live[self.next_conn.fetch_add(1, Ordering::Relaxed) % live.len()]
        } else {
            &self.conn
        };
        let (mut send, mut recv) = self.open_on(target_conn, &SyncOp::Put(put)).await?;
        let start = transfer::await_resume(&mut recv, bytes).await?;
        let mut reached = 0;
        transfer::stream_file(
            &mut file,
            &path,
            &mut send,
            &mut recv,
            rel,
            bytes,
            start,
            require_verify,
            &mut reached,
            folder,
        )
        .await?;
        Ok(bytes)
    }

    /// Asks the host for the SHA-256 of `rel` on disk. Returns `Ok(None)` when
    /// the host is too old to understand `SyncOp::Hash`.
    pub(super) async fn hash_remote(&self, rel: &str) -> Result<Option<[u8; 32]>> {
        self.hash_remote_sized(rel, 0).await
    }

    /// Asks the host for the SHA-256 of `rel` on disk, scaling the timeout for
    /// multi-gigabyte files on slower or encrypted storage.
    pub(super) async fn hash_remote_sized(
        &self,
        rel: &str,
        bytes: u64,
    ) -> Result<Option<[u8; 32]>> {
        #[cfg(test)]
        self.remote_hashes.fetch_add(1, Ordering::Relaxed);
        let (mut send, mut recv) = self
            .open(&SyncOp::Hash {
                path: rel.to_string(),
            })
            .await?;
        send.finish()?;
        let timeout_secs = (180 + bytes / (5 * 1024 * 1024)).min(3600);
        let reply = tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            proto::read_msg_with::<UploadReply, FileDigest>(&mut recv),
        )
        .await
        .context("the host did not finish verifying the file")?;
        match reply {
            Ok(Some((UploadReply::Saved { .. }, FileDigest { sha256 }))) => Ok(sha256),
            Ok(Some((UploadReply::Failed(why), _))) => bail!("{why}"),
            Ok(None) if self.conn.close_reason().is_none() => Ok(None),
            Err(_) if self.conn.close_reason().is_none() => Ok(None),
            Ok(None) => bail!("the connection closed while verifying {rel}"),
            Err(e) => Err(e.context(format!("could not verify {rel}"))),
            Ok(Some(_)) => Ok(None),
        }
    }

    pub(super) async fn hash_local(&self, rel: &str) -> Result<[u8; 32]> {
        #[cfg(test)]
        self.local_hashes.fetch_add(1, Ordering::Relaxed);
        let path = rel_path(&self.local, rel)?;
        check_no_links(&self.local, &path)?;
        tokio::task::spawn_blocking(move || transfer::hash_file(&path)).await?
    }

    /// Hashes `rel` locally and reports whether its on-disk fingerprint matched
    /// `expected` both before and after hashing so torn reads are never cached.
    pub(super) async fn hash_local_checked(
        &self,
        rel: &str,
        expected: FileFingerprint,
    ) -> Result<([u8; 32], bool)> {
        #[cfg(test)]
        self.local_hashes.fetch_add(1, Ordering::Relaxed);
        let path = rel_path(&self.local, rel)?;
        check_no_links(&self.local, &path)?;
        tokio::task::spawn_blocking(move || {
            let before = std::fs::symlink_metadata(&path)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| fingerprint_from_meta(&m));
            let digest = transfer::hash_file(&path)?;
            let after = std::fs::symlink_metadata(&path)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| fingerprint_from_meta(&m));
            let stable = before == Some(expected) && after == Some(expected);
            Ok((digest, stable))
        })
        .await?
    }

    pub(super) async fn get(
        &self,
        rel: &str,
        meta: Meta,
        folder: Option<&transfer::FolderProgress>,
    ) -> Result<()> {
        let dest = rel_path(&self.local, rel)?;
        if tokio::fs::symlink_metadata(&dest)
            .await
            .is_ok_and(|m| m.is_dir())
        {
            bail!("{} is a folder", dest.display());
        }
        let parent = make_parents(&self.local, &dest).await?;
        // This version of the file on the host.
        let mut key = [0u8; 16];
        key[..8].copy_from_slice(&meta.modified.to_le_bytes());
        let id = transfer::part_id(&self.host, &key, rel, meta.bytes);
        let part = Part::open(&parent, Some(id), meta.bytes).await?;
        let part = self.receive_file(rel, meta, part, folder).await?;
        let _ = part.finish_replacing(&dest, time(meta.modified)).await?;
        Ok(())
    }

    pub(super) async fn stat(&self, rel: &str) -> Result<SyncEntry> {
        let (mut send, mut recv) = self
            .open(&SyncOp::Stat {
                path: rel.to_string(),
            })
            .await?;
        send.finish()?;
        let reply: Option<SyncListing> = tokio::time::timeout(
            Duration::from_secs(30),
            proto::read_msg(&mut recv),
        )
        .await
        .context("the host did not answer")?
        .context(
            "the host does not support getting individual files; update Computer Link on the host",
        )?;
        match reply {
            Some(SyncListing::Entries(mut entries)) if entries.len() == 1 => Ok(entries.remove(0)),
            Some(SyncListing::Failed(why)) => bail!("{why}"),
            _ => bail!(
                "the host does not support getting individual files; update Computer Link on the host"
            ),
        }
    }

    /// Returns `true` when `local_rel` already exists as a regular file with
    /// the expected byte length and the same SHA-256 digest as `remote_rel`.
    pub(super) async fn local_matches_remote(
        &self,
        local_rel: &str,
        remote_rel: &str,
        bytes: u64,
    ) -> bool {
        let dest = self.local.join(local_rel);
        let Ok(existing) = tokio::fs::metadata(&dest).await else {
            return false;
        };
        if !existing.is_file() || existing.len() != bytes {
            return false;
        }
        let (local_hash, remote_hash) =
            tokio::join!(self.hash_local(local_rel), self.hash_remote(remote_rel));
        matches!((local_hash, remote_hash), (Ok(l), Ok(Some(r))) if l == r)
    }

    /// Downloads one file into `self.local` under a unique non-overwriting name,
    /// resuming a partial copy when present. Skips downloading if an identical
    /// file (matching size and SHA-256) already exists at the destination.
    pub(super) async fn get_unique(&self, rel: &str, meta: Meta) -> Result<String> {
        let safe = transfer::safe_name(rel)?;
        if self.local_matches_remote(&safe, rel, meta.bytes).await {
            log::info!("skipped {safe} (already identical)");
            return Ok(safe);
        }
        let mut key = [0u8; 16];
        key[..8].copy_from_slice(&meta.modified.to_le_bytes());
        let id = transfer::part_id(&self.host, &key, rel, meta.bytes);
        let part = Part::open(&self.local, Some(id), meta.bytes).await?;
        let part = self.receive_file(rel, meta, part, None).await?;
        let (saved, _) = part.finish(&self.local, &safe).await?;
        Ok(saved)
    }

    /// Downloads one file into `self.local`, atomically replacing any existing
    /// file with the same name and verifying its SHA-256 against the host.
    /// Skips downloading if the existing local file is already identical.
    pub(super) async fn get_replace(&self, rel: &str, meta: Meta) -> Result<String> {
        let safe = transfer::safe_name(rel)?;
        if self.local_matches_remote(&safe, rel, meta.bytes).await {
            log::info!("skipped {safe} (already identical)");
            return Ok(safe);
        }
        let dest = self.local.join(&safe);
        if tokio::fs::symlink_metadata(&dest)
            .await
            .is_ok_and(|m| m.is_dir())
        {
            bail!("{} is a folder", dest.display());
        }
        let mut key = [0u8; 16];
        key[..8].copy_from_slice(&meta.modified.to_le_bytes());
        let id = transfer::part_id(&self.host, &key, rel, meta.bytes);
        let part = Part::open(&self.local, Some(id), meta.bytes).await?;
        let part = self.receive_file(rel, meta, part, None).await?;
        let local_sha256 = part.finish_replacing(&dest, time(meta.modified)).await?;
        if let Ok(Some(remote_sha256)) = self.hash_remote(rel).await {
            ensure!(
                remote_sha256 == local_sha256,
                "the received copy of {safe} did not match the source"
            );
        }
        Ok(safe)
    }

    async fn receive_file(
        &self,
        rel: &str,
        meta: Meta,
        mut part: Part,
        folder: Option<&transfer::FolderProgress>,
    ) -> Result<Part> {
        let op = SyncOp::Get {
            path: rel.to_string(),
            bytes: meta.bytes,
            modified: meta.modified,
            offset: part.written,
        };
        let received = async {
            let target_conn = self.next_live_conn();
            let (mut send, mut recv) = self.open_on(&target_conn, &op).await?;
            send.finish()?;
            let start = transfer::await_resume(&mut recv, meta.bytes).await?;
            ensure!(
                start.offset == part.written,
                "the host sent the wrong file offset"
            );
            if part.written > 0 {
                if let Some(folder) = folder {
                    folder.add_resumed(part.written);
                    log::debug!(
                        "resuming folder file {rel} at {} of {}",
                        size(part.written),
                        size(meta.bytes)
                    );
                } else {
                    let percent = (meta.bytes > 0)
                        .then(|| ((part.written * 100) / meta.bytes).min(100) as u8);
                    let summary = format!(
                        "receiving {rel}: resuming at {} of {}",
                        size(part.written),
                        size(meta.bytes)
                    );
                    log::info!("{summary}");
                    crate::events::emit(&crate::events::ChildEvent::TransferResuming {
                        pull: true,
                        file: rel.to_string(),
                        percent,
                        done_bytes: part.written,
                        total_bytes: meta.bytes,
                        summary,
                    });
                }
            }
            part.receive(
                &mut recv,
                meta.bytes,
                start.compressed,
                Some(rel),
                None,
                folder,
            )
            .await
        }
        .await;
        if let Err(e) = received {
            part.interrupted().await;
            return Err(e);
        }
        Ok(part)
    }
}

fn random_key() -> [u8; 16] {
    use ring::rand::SecureRandom;
    let mut key = [0u8; 16];
    // A fresh key only means the copy can't resume; zeros would be shared.
    if ring::rand::SystemRandom::new().fill(&mut key).is_err() {
        key = millis(SystemTime::now())
            .to_le_bytes()
            .repeat(2)
            .try_into()
            .unwrap();
    }
    key
}

/// A `cl sync` request.
#[derive(Debug, Clone)]
pub struct Options {
    pub device: String,
    pub port: u16,
    pub route: Route,
    /// The folder on this computer.
    pub local: PathBuf,
    /// The folder on the host is `subfolder` in `folder` (see `Request::Sync`).
    pub folder: Option<String>,
    pub subfolder: Option<String>,
    /// Copy from the host to this computer.
    pub pull: bool,
    pub job: Job,
}

impl Options {
    /// Checks a sync between `local` and `remote` on `device`. Without
    /// `remote`, a push goes to a folder named like `local` in the host's
    /// received-files folder.
    pub fn new(
        device: String,
        port: u16,
        route: Route,
        local: &Path,
        remote: Option<&str>,
        pull: bool,
        job: Job,
    ) -> Result<Self> {
        let local = std::path::absolute(local)
            .with_context(|| format!("cannot find {}", local.display()))?;
        let local = if pull {
            if local.exists() {
                ensure!(local.is_dir(), "{} is not a folder", local.display());
            } else {
                let parent = local.parent().context("name a folder to pull into")?;
                ensure!(
                    parent.is_dir(),
                    "there is no folder {} to create {} in",
                    parent.display(),
                    local.display()
                );
            }
            local
        } else {
            ensure!(local.is_dir(), "{} is not a folder", local.display());
            local
                .canonicalize()
                .with_context(|| format!("cannot open {}", local.display()))?
        };
        let (folder, subfolder) = match remote.map(str::trim).filter(|r| !r.is_empty()) {
            Some(remote) => split_remote(remote),
            None if pull => bail!("name the folder on {device} to pull from"),
            None => {
                let name = local
                    .file_name()
                    .and_then(|n| n.to_str())
                    .with_context(|| format!("name the folder on {device} to sync into"))?;
                (None, Some(name.to_string()))
            }
        };
        if let Some(sub) = &subfolder {
            ensure!(valid_name(sub), "`{sub}` is not a usable folder name");
        }
        Ok(Self {
            device,
            port,
            route,
            local,
            folder,
            subfolder,
            pull,
            job,
        })
    }

    /// Builds sync options for two existing folders open in the two-pane
    /// browser without validating the remote folder's own name against the
    /// client OS's filename rules.
    pub(super) fn for_existing_pair(
        device: String,
        port: u16,
        route: Route,
        local: &Path,
        remote: &str,
        pull: bool,
        job: Job,
    ) -> Result<Self> {
        let local = std::path::absolute(local)
            .with_context(|| format!("cannot find {}", local.display()))?;
        ensure!(local.is_dir(), "{} is not a folder", local.display());
        let local = local
            .canonicalize()
            .with_context(|| format!("cannot open {}", local.display()))?;
        let remote = remote.trim();
        ensure!(!remote.is_empty(), "name the folder on {device} to sync");
        Ok(Self {
            device,
            port,
            route,
            local,
            folder: Some(remote.to_string()),
            subfolder: None,
            pull,
            job,
        })
    }
}

/// Splits a folder on the host into the folder it is in, which must exist,
/// and its own name, which is created when missing. `~`, a drive and the
/// root have no name and must exist themselves.
pub(super) fn split_remote(remote: &str) -> (Option<String>, Option<String>) {
    let bare = remote.trim_end_matches(['/', '\\']);
    let whole = || (Some(remote.to_string()), None);
    if bare.is_empty() {
        return whole();
    }
    let (parent, name) = match bare.rfind(['/', '\\']) {
        Some(i) => (&bare[..=i], &bare[i + 1..]),
        None => ("~", bare),
    };
    if matches!(name, "~" | "." | "..") || name.ends_with(':') {
        return whole();
    }
    (Some(parent.to_string()), Some(name.to_string()))
}

/// A sync connection, reopened when it drops.
pub(super) struct Remote {
    pub(super) endpoint: quinn::Endpoint,
    pub(super) extra_endpoints: Vec<quinn::Endpoint>,
    pub(super) peer: Peer,
    pub(super) host: String,
    /// The folder on the host.
    pub(super) folder: String,
    pub(super) via: &'static str,
}

impl Remote {
    pub(super) async fn connect(opts: &Options) -> Result<Self> {
        Self::connect_with_multi(opts, true).await
    }

    pub(super) async fn connect_with_multi(opts: &Options, allow_multi: bool) -> Result<Self> {
        let want_multi = allow_multi
            && transfer::speed_limit_bytes_per_sec().is_none()
            && opts.route != Route::Tailscale;
        let mut opened = if want_multi {
            crate::peer::open_routes_multi(
                &opts.device,
                opts.port,
                opts.route,
                crate::net::Traffic::Files,
            )
            .await?
        } else {
            vec![
                crate::peer::open_route(
                    &opts.device,
                    opts.port,
                    opts.route,
                    crate::net::Traffic::Files,
                )
                .await?,
            ]
        };
        let first = opened.remove(0);
        let (folder, subfolder) = (opts.folder.clone(), opts.subfolder.clone());
        let request = match first.ticket {
            Some(ticket) => Request::LanSync {
                ticket,
                folder: folder.clone(),
                subfolder: subfolder.clone(),
            },
            None => Request::Sync {
                folder: folder.clone(),
                subfolder: subfolder.clone(),
            },
        };
        let (host, resolved_folder, _, mp) = transfer::start_files(&first.conn, request)
            .await
            .context("could not start syncing")?;

        let mut extra_conns = Vec::new();
        let mut extra_endpoints = Vec::new();
        for other in opened {
            let req = match other.ticket {
                Some(ticket) => Request::LanSync {
                    ticket,
                    folder: folder.clone(),
                    subfolder: subfolder.clone(),
                },
                None => continue,
            };
            match transfer::start_files(&other.conn, req).await {
                Ok(_) => {
                    extra_conns.push(other.conn);
                    extra_endpoints.push(other.endpoint);
                }
                Err(e) => {
                    log::info!("could not start secondary LAN sync path: {e:#}");
                    other.conn.close(0u32.into(), b"secondary path unused");
                }
            }
        }
        let via = if extra_conns.is_empty() && first.via == "LAN + Wi-Fi" {
            "LAN"
        } else {
            first.via
        };
        let cache_id: Arc<str> =
            format!("{host}:{resolved_folder}:{}", opts.local.display()).into();
        let peer = Peer {
            conn: first.conn,
            extra: extra_conns,
            multipath: mp.striped,
            next_conn: Arc::new(AtomicUsize::new(0)),
            local: Arc::new(opts.local.clone()),
            host: host.as_str().into(),
            cache_id: Some(cache_id),
            pull: opts.pull,
            #[cfg(test)]
            local_hashes: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            remote_hashes: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            local_lists: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            remote_lists: Arc::new(AtomicUsize::new(0)),
        };
        Ok(Self {
            endpoint: first.endpoint,
            extra_endpoints,
            peer,
            host,
            folder: resolved_folder,
            via,
        })
    }

    pub(super) async fn reconnect(&mut self, opts: &Options) -> Result<()> {
        self.reconnect_with_multi(opts, true).await
    }

    pub(super) async fn reconnect_with_multi(
        &mut self,
        opts: &Options,
        allow_multi: bool,
    ) -> Result<()> {
        let deadline = Instant::now() + RECONNECT_FOR;
        let mut wait = Duration::from_secs(1);
        loop {
            tokio::time::sleep(wait).await;
            match Self::connect_with_multi(opts, allow_multi).await {
                Ok(remote) => {
                    *self = remote;
                    return Ok(());
                }
                Err(e) if Instant::now() + wait < deadline => {
                    log::info!("still reconnecting to {}: {e:#}", opts.device);
                    crate::events::emit(&crate::events::ChildEvent::TransferReconnecting);
                    wait = (wait * 2).min(Duration::from_secs(10));
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub(super) fn lost(&self) -> bool {
        self.peer.conn.close_reason().is_some()
    }

    /// "<source> to <destination>".
    pub(super) fn direction(&self) -> (String, String) {
        let local = self.peer.local.display().to_string();
        let remote = format!("{}:{}", self.host, self.folder);
        if self.peer.pull {
            (remote, local)
        } else {
            (local, remote)
        }
    }

    pub(super) async fn close(self) {
        self.peer.conn.close(0u32.into(), b"sync done");
        for conn in &self.peer.extra {
            conn.close(0u32.into(), b"sync done");
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), self.endpoint.wait_idle()).await;
        for endpoint in self.extra_endpoints {
            let _ = tokio::time::timeout(Duration::from_secs(2), endpoint.wait_idle()).await;
        }
    }
}

/// The folder on the host that `folder` copies into: a folder of the same
/// name inside `into`, or `None` for one inside its received-files folder.
pub fn remote_subfolder(folder: &Path, into: Option<&str>) -> Option<String> {
    let name = folder.file_name()?.to_string_lossy();
    let into = into?.trim_end_matches(['/', '\\']);
    // The host's own separator, so the path reads naturally there too.
    let sep = if into.contains('\\') { '\\' } else { '/' };
    Some(format!("{into}{sep}{name}"))
}
