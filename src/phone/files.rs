//! Phone panel file browser, upload/download, received files, folder sync, and backups.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};

use crate::client;
use crate::lan::Route;
use crate::net;
use crate::proto::{RemoteFile, Request};
use crate::settings;
use crate::sync;
use crate::transfer;

/// Maximum upload/download body size served through the phone HTTP bridge.
pub(crate) const MAX_UPLOAD_BYTES: usize = 512 * 1024 * 1024;
const MAX_DOWNLOAD_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RemoteDirView {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub places: Vec<String>,
    pub folders: Vec<String>,
    pub files: Vec<RemoteFileView>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RemoteFileView {
    pub name: String,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ReceivedListView {
    pub folder: String,
    pub files: Vec<RemoteFileView>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SyncRequest {
    pub address: Ipv4Addr,
    pub port: std::num::NonZeroU16,
    pub local_folder: String,
    #[serde(default)]
    pub remote_folder: Option<String>,
    #[serde(default)]
    pub pull: bool,
    #[serde(default)]
    pub delete: bool,
    #[serde(default)]
    pub verify: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SyncResultView {
    pub summary: String,
    pub source: String,
    pub destination: String,
    pub failed: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredBackupOutcome {
    at: i64,
    ok: bool,
    text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredBackup {
    id: u64,
    device: String,
    folder: PathBuf,
    remote: Option<String>,
    every: String,
    last_ok: Option<i64>,
    outcome: Option<StoredBackupOutcome>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct BackupView {
    pub id: u64,
    pub device: String,
    pub name: String,
    pub folder: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    pub every: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_ok: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    pub last_ok_flag: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct BackupRunRequest {
    pub id: u64,
    #[serde(default)]
    pub port: Option<std::num::NonZeroU16>,
}

/// Lists folders and files in `path` on the remote host (or its default folder when `None`).
pub(crate) async fn list_remote(
    address: Ipv4Addr,
    port: u16,
    path: Option<String>,
) -> Result<RemoteDirView> {
    let device = address.to_string();
    let (list, files, dates) = transfer::remote_dir_with_dates(&device, port, path).await?;
    let files = files
        .files
        .into_iter()
        .enumerate()
        .map(|(i, RemoteFile { name, bytes })| RemoteFileView {
            name,
            bytes,
            modified: dates.files.get(i).copied().filter(|&t| t > 0),
        })
        .collect();
    Ok(RemoteDirView {
        path: list.path,
        parent: list.parent,
        places: list.places,
        folders: list.folders,
        files,
    })
}

/// Streams an uploaded file to the remote host's `folder` (or its received-files folder).
pub(crate) async fn upload_remote(
    address: Ipv4Addr,
    port: u16,
    folder: Option<String>,
    filename: &str,
    data: &[u8],
) -> Result<String> {
    let safe = transfer::safe_name(filename)?;
    let dir = tempfile::tempdir().context("could not create temporary upload folder")?;
    let temp_path = dir.path().join(&safe);
    tokio::fs::write(&temp_path, data)
        .await
        .context("could not stage uploaded file")?;
    let target_folder = folder
        .map(|f| f.trim().to_owned())
        .filter(|f| !f.is_empty());
    let endpoint = net::client()?;
    let addr = SocketAddr::new(IpAddr::V4(address), port);
    let conn = client::open(&endpoint, addr).await?;
    let request = match target_folder {
        Some(folder) => Request::FilesTo {
            folder: Some(folder),
        },
        None => Request::Files,
    };
    let (host, saved_folder, features, _) = transfer::start_files(&conn, request).await?;
    let failed = transfer::send_files(&conn, &host, &[temp_path], features.resume).await;
    conn.close(0u32.into(), b"phone upload done");
    ensure!(failed == 0, "Could not send {safe} to {host}.");
    Ok(format!("Sent {safe} to {host} ({saved_folder})."))
}

/// Downloads a single file from the remote host and returns `(safe_name, bytes)`.
pub(crate) async fn download_remote(
    address: Ipv4Addr,
    port: u16,
    remote_path: &str,
) -> Result<(String, Vec<u8>)> {
    let trimmed = remote_path.trim();
    ensure!(!trimmed.is_empty(), "Choose a file to download.");
    let dir = tempfile::tempdir().context("could not create temporary download folder")?;
    let device = address.to_string();
    let report = sync::get_items(
        &device,
        port,
        Route::Tailscale,
        &[trimmed.to_owned()],
        dir.path(),
    )
    .await?;
    let item = report
        .items
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("The host did not send that file."))?;
    let saved_path = {
        let p = std::path::Path::new(&item.saved);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            dir.path().join(p)
        }
    };
    let meta = tokio::fs::metadata(&saved_path)
        .await
        .context("could not read downloaded file")?;
    ensure!(
        meta.is_file(),
        "Only individual files can be downloaded directly."
    );
    ensure!(
        meta.len() <= MAX_DOWNLOAD_BYTES,
        "That file is larger than the 256 MB browser download limit."
    );
    let name = saved_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_owned());
    let bytes = tokio::fs::read(&saved_path)
        .await
        .context("could not read downloaded file")?;
    Ok((name, bytes))
}

/// Lists files in this relay computer's received-files folder.
pub(crate) fn list_received() -> Result<ReceivedListView> {
    let dir = transfer::folder()?;
    let mut files = Vec::new();
    if dir.is_dir() {
        for entry in
            std::fs::read_dir(&dir).with_context(|| format!("could not list {}", dir.display()))?
        {
            let Ok(entry) = entry else { continue };
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64);
            files.push(RemoteFileView {
                name,
                bytes: meta.len(),
                modified,
            });
        }
    }
    files.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(ReceivedListView {
        folder: dir.display().to_string(),
        files,
    })
}

/// Reads a single file from this relay computer's received-files folder.
pub(crate) fn read_received(name: &str) -> Result<(String, Vec<u8>)> {
    let safe = transfer::safe_name(name)?;
    let dir = transfer::folder()?;
    let path = dir.join(&safe);
    let meta = std::fs::metadata(&path)
        .with_context(|| format!("cannot find {safe} in received files"))?;
    ensure!(meta.is_file(), "{safe} is not a file.");
    ensure!(
        meta.len() <= MAX_DOWNLOAD_BYTES,
        "That file is larger than the 256 MB browser download limit."
    );
    let bytes = std::fs::read(&path).with_context(|| format!("cannot read {safe}"))?;
    Ok((safe, bytes))
}

/// Runs a one-way folder sync between this relay computer and the selected host.
pub(crate) async fn run_folder_sync(req: SyncRequest) -> Result<SyncResultView> {
    let local = expand_local_folder(&req.local_folder)?;
    let remote = req
        .remote_folder
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let opts = sync::Options::new(
        req.address.to_string(),
        req.port.get(),
        Route::Tailscale,
        &local,
        remote,
        req.pull,
        sync::Job {
            delete: req.delete,
            dry_run: false,
            exclude: Vec::new(),
            verify: req.verify,
            strict_verify: false,
            ..Default::default()
        },
    )?;
    let report = sync::once(&opts).await?;
    Ok(SyncResultView {
        summary: report.summary,
        source: report.source,
        destination: report.destination,
        failed: report.failed,
    })
}

fn expand_local_folder(input: &str) -> Result<PathBuf> {
    let trimmed = input.trim();
    ensure!(!trimmed.is_empty(), "Enter a local folder path.");
    transfer::chosen_folder(trimmed)
}

fn backups_path() -> Result<PathBuf> {
    Ok(settings::data_dir()?.join("backups.json"))
}

fn read_stored_backups() -> Result<Vec<StoredBackup>> {
    let path = backups_path()?;
    match std::fs::read(&path) {
        Ok(bytes) => {
            let list: Vec<StoredBackup> =
                serde_json::from_slice(&bytes).context("could not read backups.json")?;
            Ok(list)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("could not read {}", path.display())),
    }
}

/// Lists scheduled backups configured in the launcher on this relay computer.
pub(crate) fn list_backups() -> Result<Vec<BackupView>> {
    let list = read_stored_backups()?;
    Ok(list
        .into_iter()
        .map(|b| {
            let name = b
                .folder
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| b.folder.display().to_string());
            let (last_status, last_ok_flag) = match b.outcome {
                Some(o) => (Some(o.text), Some(o.ok)),
                None => (None, None),
            };
            BackupView {
                id: b.id,
                device: b.device,
                name,
                folder: b.folder.display().to_string(),
                remote: b.remote,
                every: b.every,
                last_ok: b.last_ok,
                last_status,
                last_ok_flag,
            }
        })
        .collect())
}

/// Runs one configured backup immediately.
pub(crate) async fn run_backup(req: BackupRunRequest) -> Result<SyncResultView> {
    let list = read_stored_backups()?;
    let backup = list
        .into_iter()
        .find(|b| b.id == req.id)
        .ok_or_else(|| anyhow!("No scheduled backup with id {}.", req.id))?;
    let port = req.port.map_or(crate::proto::DEFAULT_PORT, |p| p.get());
    let opts = sync::Options::new(
        backup.device.clone(),
        port,
        Route::Tailscale,
        &backup.folder,
        backup.remote.as_deref(),
        false,
        sync::Job {
            delete: false,
            dry_run: false,
            exclude: Vec::new(),
            verify: false,
            strict_verify: false,
            ..Default::default()
        },
    )?;
    let report = sync::once(&opts).await?;
    Ok(SyncResultView {
        summary: report.summary,
        source: report.source,
        destination: report.destination,
        failed: report.failed,
    })
}

/// Builds a safe Content-Disposition filename header value.
pub(crate) fn content_disposition(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| match c {
            '"' | '\\' | '\r' | '\n' => '_',
            c if c.is_ascii_control() => '_',
            c => c,
        })
        .collect();
    format!("attachment; filename=\"{clean}\"")
}

/// Joins a remote folder path and filename using the folder's separator style.
#[cfg(test)]
fn join_remote(folder: &str, name: &str) -> String {
    let sep = if folder.contains('\\') && !folder.contains('/') {
        '\\'
    } else {
        '/'
    };
    if folder.ends_with(sep) {
        format!("{folder}{name}")
    } else {
        format!("{folder}{sep}{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_disposition_strips_quotes_and_newlines() {
        assert_eq!(
            content_disposition("notes \"1\"\r\n.txt"),
            "attachment; filename=\"notes _1___.txt\""
        );
    }

    #[test]
    fn join_remote_preserves_windows_and_unix_separators() {
        assert_eq!(join_remote("/home/alice", "a.txt"), "/home/alice/a.txt");
        assert_eq!(
            join_remote("C:\\Users\\Alice", "a.txt"),
            "C:\\Users\\Alice\\a.txt"
        );
    }

    #[test]
    fn read_received_rejects_path_traversal() {
        assert!(read_received("../secret.txt").is_err());
        assert!(read_received("sub/file.txt").is_err());
    }
}
