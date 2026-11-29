//! On-demand media browsing and playback over authorized ORD connections.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
#[cfg(target_os = "linux")]
use tokio::process::Command;

use crate::proto::{
    self, FILE_CHUNK, FileRead, Hello, LibraryReply, LibraryRequest, LibraryRoot, MediaEntry,
    MediaPath, Reply, Request,
};
use crate::settings::Settings;
use crate::{client, net};

pub const MAX_ROOTS: usize = 64;
const PAGE: usize = 100;
const CONTROL_TIMEOUT: Duration = Duration::from_secs(8);
const FILE_IDLE: Duration = Duration::from_secs(60 * 60);

pub async fn open(
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
    request: LibraryRequest,
) -> Result<(
    quinn::Connection,
    quinn::SendStream,
    quinn::RecvStream,
    LibraryReply,
)> {
    let conn = client::open(endpoint, addr).await?;
    let (mut send, mut recv) = conn.open_bi().await?;
    proto::write_msg(
        &mut send,
        &Hello {
            version: proto::VERSION,
            request: Request::Library(request),
        },
    )
    .await?;
    let reply = tokio::time::timeout(CONTROL_TIMEOUT, proto::read_msg(&mut recv))
        .await
        .context("the media library did not respond")??;
    match reply {
        Some(Reply::Library(reply)) => Ok((conn, send, recv, reply)),
        Some(Reply::Refused(reason)) => bail!("{reason}"),
        _ => bail!("this host did not answer the Video request; update ORD on the host"),
    }
}

pub async fn browse(device: String, port: u16, request: LibraryRequest) -> Result<LibraryReply> {
    let (addr, _) = tokio::task::spawn_blocking(move || client::resolve(&device, port)).await??;
    let endpoint = net::client()?;
    let (conn, _, _, reply) = open(&endpoint, addr, request).await?;
    conn.close(0u32.into(), b"listing received");
    Ok(reply)
}

pub async fn serve(
    conn: quinn::Connection,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    request: LibraryRequest,
) -> Result<()> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut prepared = tokio::task::spawn_blocking({
        let cancelled = cancelled.clone();
        move || {
            let settings =
                Settings::read().context("the host could not load its media libraries")?;
            prepare(&settings, request, &cancelled)
        }
    });
    let result = match tokio::select! {
        _ = conn.closed() => {
            cancelled.store(true, Ordering::Release);
            let _ = prepared.await;
            return Ok(());
        }
        result = &mut prepared => result?,
    } {
        Ok(Prepared::Listing(list)) => send_reply(&mut send, Reply::Library(list)).await,
        Ok(Prepared::File(file, format, start_ms)) => match start_ms {
            None => original(&conn, &mut send, &mut recv, file).await,
            Some(start) => transcode(&conn, &mut send, file, format, start).await,
        },
        Err(e) => send_reply(&mut send, Reply::Refused(e.to_string())).await,
    };
    conn.close(0u32.into(), b"media request ended");
    result
}

async fn send_reply(send: &mut quinn::SendStream, reply: Reply) -> Result<()> {
    tokio::time::timeout(CONTROL_TIMEOUT, async {
        proto::write_msg(send, &reply).await?;
        send.finish()?;
        let _ = send.stopped().await?;
        anyhow::Ok(())
    })
    .await?
}

enum Prepared {
    Listing(LibraryReply),
    File(File, &'static str, Option<u64>),
}

fn root_id(path: &Path) -> u64 {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    hasher.finish()
}

fn prepare(
    settings: &Settings,
    request: LibraryRequest,
    cancelled: &AtomicBool,
) -> Result<Prepared> {
    match request {
        LibraryRequest::Roots => Ok(Prepared::Listing(LibraryReply::Roots(
            settings
                .libraries
                .iter()
                .take(MAX_ROOTS)
                .map(|path| LibraryRoot {
                    id: root_id(path),
                    name: path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("Media")
                        .chars()
                        .take(100)
                        .collect(),
                })
                .collect(),
        ))),
        LibraryRequest::Browse { path, after } => {
            let (root, target) = resolve(settings, &path)?;
            #[cfg(target_os = "linux")]
            let (_directory, directory_path) = {
                let pinned = open_path(&root, &target, libc::O_DIRECTORY)
                    .context("media folder is unavailable")?;
                let path = fd_path(&pinned);
                (pinned, path)
            };
            #[cfg(not(target_os = "linux"))]
            let directory_path = target;
            let mut entries = BTreeMap::new();
            for entry in fs::read_dir(directory_path)
                .context("could not read the media folder")?
                .flatten()
            {
                if cancelled.load(Ordering::Acquire) {
                    bail!("media request cancelled");
                }
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if after.as_ref().is_some_and(|after| &name <= after) {
                    continue;
                }
                let Ok(path) = entry.path().canonicalize() else {
                    continue;
                };
                if !path.starts_with(&root) {
                    continue;
                }
                let directory = path.is_dir();
                if directory || (format(&entry.path()).is_some() && path.is_file()) {
                    entries.insert(name, directory);
                    if entries.len() > PAGE + 1 {
                        entries.pop_last();
                    }
                }
            }
            let more = entries.len() > PAGE;
            let entries = entries
                .into_iter()
                .take(PAGE)
                .map(|(name, directory)| MediaEntry { name, directory })
                .collect();
            Ok(Prepared::Listing(LibraryReply::Entries { entries, more }))
        }
        LibraryRequest::Open { path, start_ms } => {
            let (root, resolved) = resolve(settings, &path)?;
            let format = path
                .parts
                .last()
                .and_then(|name| format(Path::new(name)))
                .context("unsupported media file extension")?;
            ensure!(resolved.is_file(), "media file is unavailable");
            let file =
                open_file(&root, &resolved).context("could not open the shared media file")?;
            ensure!(file.metadata()?.is_file(), "media must be a regular file");
            Ok(Prepared::File(file, format, start_ms))
        }
    }
}

fn resolve(settings: &Settings, path: &MediaPath) -> Result<(PathBuf, PathBuf)> {
    let root = settings
        .libraries
        .iter()
        .take(MAX_ROOTS)
        .find(|root| root_id(root) == path.library)
        .context("that media library is no longer shared")?;
    ensure!(
        root.is_absolute() && root.canonicalize().is_ok_and(|actual| actual == *root),
        "the shared media folder is unavailable"
    );
    let mut target = root.clone();
    ensure!(path.parts.len() <= 128, "media path is too deep");
    for part in &path.parts {
        let mut components = Path::new(part).components();
        ensure!(
            matches!(components.next(), Some(Component::Normal(name)) if name == part.as_str())
                && components.next().is_none(),
            "invalid media path"
        );
        target.push(part);
    }
    let target = target.canonicalize().context("media path is unavailable")?;
    ensure!(
        target.starts_with(root),
        "the requested media is outside the shared folder"
    );
    Ok((root.clone(), target))
}

#[cfg(target_os = "linux")]
fn fd_path(file: &File) -> PathBuf {
    use std::os::fd::AsRawFd;
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(target_os = "linux")]
fn open_file(root: &Path, target: &Path) -> Result<File> {
    open_path(root, target, libc::O_NONBLOCK)
}

#[cfg(target_os = "linux")]
fn open_path(root: &Path, target: &Path, flags: i32) -> Result<File> {
    // Following symlinks while resolving the requested file is fine. Open the
    // resolved path without symlinks, relative to the pinned shared directory.
    let slash = File::open("/")?;
    let target = target.strip_prefix(root)?;
    let root = open_beneath(&slash, root.strip_prefix("/")?, libc::O_DIRECTORY)?;
    open_beneath(&root, target, flags)
}

#[cfg(target_os = "linux")]
fn open_beneath(dir: &File, path: &Path, flags: i32) -> Result<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    let path = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: open_how is an integer-only kernel ABI structure.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_RDONLY | libc::O_CLOEXEC | flags) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS;
    // SAFETY: path and how live for the call. Only a newly opened descriptor
    // is converted to File.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir.as_raw_fd(),
            path.as_ptr(),
            &how,
            std::mem::size_of_val(&how),
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

#[cfg(not(target_os = "linux"))]
fn open_file(root: &Path, target: &Path) -> Result<File> {
    ensure!(
        target.canonicalize()?.starts_with(root),
        "media path is outside the shared folder"
    );
    Ok(File::open(target)?)
}

// Restrict the transcoder to ordinary single-file containers. Playlist formats
// can reference other files or network addresses.
fn format(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "mp4" | "m4v" | "mov" | "3gp" => Some("mov"),
        "mkv" | "webm" => Some("matroska"),
        "avi" => Some("avi"),
        "ts" | "m2ts" => Some("mpegts"),
        "mpg" | "mpeg" | "vob" => Some("mpeg"),
        "flv" => Some("flv"),
        "wmv" | "asf" => Some("asf"),
        "ogv" => Some("ogg"),
        _ => None,
    }
}

async fn original(
    conn: &quinn::Connection,
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    file: File,
) -> Result<()> {
    let bytes = file.metadata()?.len();
    proto::write_msg(send, &Reply::Library(LibraryReply::Original { bytes })).await?;
    let mut file = tokio::fs::File::from_std(file);
    let mut buf = vec![0; FILE_CHUNK as usize];
    loop {
        let request = tokio::select! {
            _ = conn.closed() => return Ok(()),
            read = tokio::time::timeout(FILE_IDLE, proto::read_msg::<FileRead>(recv)) => read??,
        };
        let Some(FileRead {
            offset,
            bytes: count,
        }) = request
        else {
            return Ok(());
        };
        ensure!(
            count > 0
                && count <= FILE_CHUNK
                && offset <= bytes
                && u64::from(count) <= bytes - offset,
            "invalid media read"
        );
        let buf = &mut buf[..count as usize];
        file.seek(std::io::SeekFrom::Start(offset)).await?;
        file.read_exact(buf).await?;
        tokio::time::timeout(CONTROL_TIMEOUT, send.write_all(buf)).await??;
    }
}

#[cfg(target_os = "linux")]
fn media_command(binary: &str, file: File, format: &str) -> Command {
    let mut command = Command::new(binary);
    command
        .args([
            "-v",
            "error",
            "-protocol_whitelist",
            "fd,pipe",
            "-f",
            format,
        ])
        .stdin(Stdio::from(file))
        .kill_on_drop(true);
    command
}

#[cfg(target_os = "linux")]
async fn transcode(
    conn: &quinn::Connection,
    send: &mut quinn::SendStream,
    file: File,
    format: &str,
    start_ms: u64,
) -> Result<()> {
    const INPUT: &str = "fd:";
    let probe = media_command("ffprobe", file.try_clone()?, format)
        .args([
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
            "-fd",
            "0",
            INPUT,
        ])
        .output();
    let duration_ms = tokio::select! {
        _ = conn.closed() => return Ok(()),
        result = tokio::time::timeout(Duration::from_secs(3), probe) => {
            result.ok().and_then(Result::ok)
                .filter(|out| out.status.success())
                .and_then(|out| String::from_utf8_lossy(&out.stdout).trim().parse::<f64>().ok())
                .filter(|s| s.is_finite() && *s > 0.0)
                .map(|s| (s * 1_000.0) as u64)
        }
    };
    let mut child = match media_command("ffmpeg", file, format)
        .args([
            "-nostdin",
            "-ss",
            &format!("{:.3}", start_ms as f64 / 1_000.0),
            "-threads",
            "2",
            "-fd",
            "0",
            "-i",
            INPUT,
            "-map",
            "0:v:0",
            "-map",
            "0:a:0?",
            "-c:v",
            "libx264",
            "-threads",
            "2",
            "-preset",
            "veryfast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-f",
            "matroska",
            "-live",
            "1",
            "-flush_packets",
            "1",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            return send_reply(
                send,
                Reply::Refused(format!("could not start FFmpeg on the host: {e}")),
            )
            .await;
        }
    };

    let mut output = child
        .stdout
        .take()
        .context("transcoder output is unavailable")?;
    let mut buf = vec![0; 64 * 1024];
    let result = tokio::select! {
        _ = conn.closed() => Ok(()),
        result = async {
            let count = tokio::time::timeout(Duration::from_secs(4), output.read(&mut buf)).await??;
            if count == 0 {
                return send_reply(send, Reply::Refused(
                    "FFmpeg could not transcode this file; check the host log and FFmpeg codecs".into()
                )).await;
            }
            proto::write_msg(send, &Reply::Library(LibraryReply::Transcoded { duration_ms })).await?;
            send.write_all(&buf[..count]).await?;
            loop {
                let count = output.read(&mut buf).await?;
                if count == 0 { break; }
                send.write_all(&buf[..count]).await?;
            }
            ensure!(child.wait().await?.success(), "FFmpeg playback failed");
            send.finish()?;
            let _ = send.stopped().await?;
            Ok(())
        } => result,
    };
    if child.try_wait()?.is_none() {
        child.kill().await?;
    }
    result
}

#[cfg(not(target_os = "linux"))]
async fn transcode(
    _: &quinn::Connection,
    send: &mut quinn::SendStream,
    _: File,
    _: &str,
    _: u64,
) -> Result<()> {
    send_reply(
        send,
        Reply::Refused("server-side transcoding requires a Linux host".into()),
    )
    .await
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::fs::symlink;

    #[test]
    fn lists_and_opens_only_shared_media() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let library = dir.path().join("shared");
        fs::create_dir(&library)?;
        fs::write(dir.path().join("outside.mp4"), "outside")?;
        fs::write(library.join("movie.mp4"), "inside")?;
        fs::write(library.join("notes.txt"), "not a video")?;
        symlink(dir.path().join("outside.mp4"), library.join("escape.mp4"))?;
        symlink(library.join("movie.mp4"), library.join("alias.mp4"))?;
        let settings = Settings {
            libraries: vec![library.clone()],
            ..Default::default()
        };
        let at = |parts: &[&str]| MediaPath {
            library: root_id(&library),
            parts: parts.iter().map(|p| (*p).to_owned()).collect(),
        };
        let cancelled = AtomicBool::new(false);
        let Prepared::Listing(LibraryReply::Entries { entries, more }) = prepare(
            &settings,
            LibraryRequest::Browse {
                path: at(&[]),
                after: None,
            },
            &cancelled,
        )?
        else {
            bail!("expected directory entries");
        };
        assert!(!more);
        assert_eq!(
            entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            ["alias.mp4", "movie.mp4"]
        );
        for parts in [
            &["../outside.mp4"][..],
            &["..", "outside.mp4"],
            &["escape.mp4"],
        ] {
            assert!(
                prepare(
                    &settings,
                    LibraryRequest::Open {
                        path: at(parts),
                        start_ms: None
                    },
                    &cancelled
                )
                .is_err()
            );
        }
        let Prepared::File(mut file, "mov", None) = prepare(
            &settings,
            LibraryRequest::Open {
                path: at(&["alias.mp4"]),
                start_ms: None,
            },
            &cancelled,
        )?
        else {
            bail!("expected an MP4");
        };
        let mut contents = String::new();
        file.read_to_string(&mut contents)?;
        assert_eq!(contents, "inside");
        Ok(())
    }
}
