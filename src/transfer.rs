//! Sending files to a host.
//!
//! Each file travels on its own bidirectional stream: the sender writes an
//! `Upload` header followed by exactly `bytes` raw bytes and finishes the
//! stream, and the host answers with one `UploadReply` once the file is saved.
//! Streams arrive either on a desktop session's connection (files dropped on
//! the session window, which also works over the LAN) or on a connection
//! opened with `Request::Files` (`ord send`, the launcher).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::proto::{self, Hello, Reply, Request, Upload, UploadReply};
use crate::settings::Settings;
use crate::{client, net};

const CHUNK: usize = 256 * 1024;
/// How long either side waits for the other to make progress.
const STALL: Duration = Duration::from_secs(30);
const PROGRESS_EVERY: Duration = Duration::from_secs(5);

/// Where this computer saves files sent to it: the folder chosen in the
/// launcher, or Downloads. Read for every file, so changes apply at once.
pub fn folder() -> Result<PathBuf> {
    match Settings::read()?.received {
        Some(dir) => {
            // Don't recreate a chosen folder, which may be on a missing drive.
            ensure!(
                dir.is_dir(),
                "the folder for received files, {}, is unavailable",
                dir.display()
            );
            Ok(dir)
        }
        None => downloads(),
    }
}

/// This computer's Downloads folder.
pub fn downloads() -> Result<PathBuf> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE");
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    let home = PathBuf::from(home.context("could not find the home folder")?);
    #[cfg(target_os = "linux")]
    if let Some(dir) = xdg_download_dir(&home) {
        return Ok(dir);
    }
    Ok(home.join("Downloads"))
}

/// Reads `XDG_DOWNLOAD_DIR` from `user-dirs.dirs`, as `xdg-user-dir` does.
#[cfg(target_os = "linux")]
fn xdg_download_dir(home: &Path) -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let text = std::fs::read_to_string(config.join("user-dirs.dirs")).ok()?;
    parse_user_dirs(&text, home)
}

#[cfg(target_os = "linux")]
fn parse_user_dirs(text: &str, home: &Path) -> Option<PathBuf> {
    let value = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("XDG_DOWNLOAD_DIR="))
        .next_back()?
        .trim()
        .strip_prefix('"')?
        .strip_suffix('"')?;
    let dir = match value.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(value),
    };
    // Pointing a user directory at $HOME means it is disabled.
    (dir.is_absolute() && dir != home).then_some(dir)
}

/// Makes a file name from another computer safe to create here.
pub fn safe_name(name: &str) -> Result<String> {
    let mut clean: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // Windows drops trailing dots and spaces, and "." / ".." are not names.
    clean = clean.trim().trim_end_matches(['.', ' ']).to_string();
    ensure!(!clean.is_empty(), "invalid file name `{name}`");
    ensure!(clean.len() <= 240, "the file name is too long");
    let stem = clean.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        clean.insert(0, '_');
    }
    Ok(clean)
}

/// `name`, then `name (1)`, `name (2)`… keeping the extension at the end.
fn candidate(name: &str, n: u32) -> String {
    if n == 0 {
        return name.to_string();
    }
    match name.rfind('.').filter(|&dot| dot > 0) {
        Some(dot) => format!("{} ({n}){}", &name[..dot], &name[dot..]),
        None => format!("{name} ({n})"),
    }
}

/// Moves a finished download into place without replacing an existing file.
fn persist(mut temp: tempfile::TempPath, folder: &Path, name: &str) -> Result<String> {
    for n in 0..1000 {
        let name = candidate(name, n);
        match temp.persist_noclobber(folder.join(&name)) {
            Ok(()) => return Ok(name),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => temp = e.path,
            Err(e) => return Err(e.error).context("could not save the file"),
        }
    }
    bail!("too many files named {name}")
}

/// Accepts files on `conn` until it closes. Never fails the connection.
pub async fn receive_all(conn: quinn::Connection, from: String) {
    receive_into(conn, from, folder).await
}

async fn receive_into(conn: quinn::Connection, from: String, folder: fn() -> Result<PathBuf>) {
    while let Ok((send, recv)) = conn.accept_bi().await {
        if let Err(e) = receive(send, recv, &from, folder).await {
            log::debug!("file transfer stream ended: {e:#}");
        }
    }
}

async fn receive(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    from: &str,
    folder: fn() -> Result<PathBuf>,
) -> Result<()> {
    let upload: Upload = tokio::time::timeout(STALL, proto::read_msg(&mut recv))
        .await
        .context("no file header")??
        .context("no file header")?;
    let result = save(&mut recv, &upload, folder).await;
    let reply = match &result {
        Ok((name, folder)) => {
            log::info!(
                "received {name} ({}) from {from} in {}",
                size(upload.bytes),
                folder.display()
            );
            UploadReply::Saved { name: name.clone() }
        }
        Err(e) => {
            log::warn!("could not receive {} from {from}: {e:#}", upload.name);
            UploadReply::Failed(format!("{e:#}"))
        }
    };
    // Stop the sender if the file was refused part-way.
    let _ = recv.stop(0u32.into());
    tokio::time::timeout(Duration::from_secs(5), async {
        proto::write_msg(&mut send, &reply).await?;
        send.finish()?;
        let _ = send.stopped().await;
        anyhow::Ok(())
    })
    .await?
}

async fn save(
    recv: &mut quinn::RecvStream,
    upload: &Upload,
    folder: fn() -> Result<PathBuf>,
) -> Result<(String, PathBuf)> {
    let name = safe_name(&upload.name)?;
    let folder = folder()?;
    tokio::fs::create_dir_all(&folder)
        .await
        .with_context(|| format!("could not create {}", folder.display()))?;
    let temp = tempfile::Builder::new()
        .prefix(".ord-")
        .suffix(".part")
        .tempfile_in(&folder)
        .with_context(|| format!("could not write to {}", folder.display()))?;
    let (file, path) = temp.into_parts();
    let mut file = tokio::fs::File::from_std(file);
    let mut buf = vec![0u8; CHUNK];
    let mut left = upload.bytes;
    while left > 0 {
        let want = left.min(CHUNK as u64) as usize;
        let read = tokio::time::timeout(STALL, recv.read(&mut buf[..want]))
            .await
            .context("the sender stopped sending")??;
        let Some(count) = read else {
            bail!(
                "the sender stopped after {} of {}",
                size(upload.bytes - left),
                size(upload.bytes)
            );
        };
        file.write_all(&buf[..count])
            .await
            .context("could not write the file")?;
        left -= count as u64;
    }
    let extra = tokio::time::timeout(STALL, recv.read(&mut buf[..1]))
        .await
        .context("the sender did not finish")??;
    ensure!(extra.is_none(), "the sender sent more than it announced");
    file.sync_all().await.context("could not write the file")?;
    drop(file);
    let saved = tokio::task::spawn_blocking({
        let folder = folder.clone();
        move || persist(path, &folder, &name)
    })
    .await??;
    Ok((saved, folder))
}

/// Sends one file on `conn` and returns the name the host saved it under.
pub async fn send_file(conn: &quinn::Connection, path: &Path) -> Result<String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("could not open {}", path.display()))?;
    let meta = file.metadata().await?;
    ensure!(
        meta.is_file(),
        "{} is a folder; only files can be sent",
        path.display()
    );
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("{} has no usable file name", path.display()))?
        .to_string();
    let bytes = meta.len();
    let (mut send, mut recv) = conn.open_bi().await?;
    proto::write_msg(
        &mut send,
        &Upload {
            name: name.clone(),
            bytes,
        },
    )
    .await?;

    let copied = async {
        let mut buf = vec![0u8; CHUNK];
        let mut sent = 0u64;
        let mut report = Instant::now() + PROGRESS_EVERY;
        while sent < bytes {
            let want = (bytes - sent).min(CHUNK as u64) as usize;
            let count = file.read(&mut buf[..want]).await?;
            ensure!(count > 0, "{name} got shorter while it was being sent");
            tokio::time::timeout(STALL, send.write_all(&buf[..count]))
                .await
                .context("the host stopped accepting the file; update ORD on the host")??;
            sent += count as u64;
            if Instant::now() >= report && sent < bytes {
                report = Instant::now() + PROGRESS_EVERY;
                log::info!(
                    "sending {name}: {}%, {} of {}",
                    sent * 100 / bytes,
                    size(sent),
                    size(bytes)
                );
            }
        }
        send.finish()?;
        anyhow::Ok(())
    }
    .await;

    // When the host refuses part-way, its reply says why.
    let wait = if copied.is_ok() {
        Duration::from_secs(60)
    } else {
        Duration::from_secs(2)
    };
    let reply = tokio::time::timeout(wait, proto::read_msg::<UploadReply>(&mut recv)).await;
    match (reply, copied) {
        (Ok(Ok(Some(UploadReply::Saved { name }))), Ok(())) => Ok(name),
        (Ok(Ok(Some(UploadReply::Failed(why)))), _) => bail!("the host could not save it: {why}"),
        (_, Err(e)) => Err(e),
        (Err(_), Ok(())) => bail!("the host did not confirm the file"),
        (Ok(Err(e)), Ok(())) => Err(e.context("the host did not confirm the file")),
        (Ok(Ok(_)), Ok(())) => bail!("the host closed the transfer without confirming it"),
    }
}

/// Sends files one after another, logging each result. Returns how many failed.
pub async fn send_files(conn: &quinn::Connection, host: &str, files: &[PathBuf]) -> usize {
    let mut failed = 0;
    for path in files {
        let label = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let size = std::fs::metadata(path).map(|m| size(m.len())).ok();
        log::info!(
            "sending {label}{}",
            size.map(|s| format!(" ({s})")).unwrap_or_default()
        );
        match send_file(conn, path).await {
            Ok(saved) if saved == label => log::info!("sent {label} to {host}"),
            Ok(saved) => log::info!("sent {label} to {host} as {saved}"),
            Err(e) => {
                failed += 1;
                // A warning, so a failed file doesn't read as the session's end.
                log::warn!("could not send {label}: {e:#}");
            }
        }
    }
    failed
}

/// `ord send`: opens a file connection over Tailscale and sends `files`.
pub fn run(device: String, port: u16, files: Vec<PathBuf>) -> Result<()> {
    ensure!(!files.is_empty(), "name at least one file to send");
    for path in &files {
        let meta =
            std::fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
        ensure!(
            meta.is_file(),
            "{} is a folder; only files can be sent",
            path.display()
        );
    }
    tokio::runtime::Runtime::new()?.block_on(async {
        let (addr, _) = client::resolve(&device, port).await?;
        let endpoint = net::client()?;
        let conn = client::open(&endpoint, addr).await?;
        let (mut send, mut recv) = conn.open_bi().await?;
        proto::write_msg(
            &mut send,
            &Hello {
                version: proto::VERSION,
                request: Request::Files,
            },
        )
        .await?;
        let reply = tokio::time::timeout(Duration::from_secs(8), proto::read_msg(&mut recv))
            .await
            .context("the host did not answer")?
            .context("the host does not accept files; update ORD on the host")?;
        let (host, folder) = match reply {
            Some(Reply::Files { host, folder }) => (host, folder),
            Some(Reply::Refused(why)) => bail!("the host refused: {why}"),
            _ => bail!("the host does not accept files; update ORD on the host"),
        };
        log::info!("sending to {host}, which saves files in {folder}");
        let failed = send_files(&conn, &host, &files).await;
        conn.close(0u32.into(), b"files sent");
        endpoint.wait_idle().await;
        match failed {
            0 => Ok(()),
            n => bail!("{n} of {} files were not sent", files.len()),
        }
    })
}

pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_file_names() {
        assert_eq!(safe_name("report.pdf").unwrap(), "report.pdf");
        assert_eq!(safe_name("../../etc/passwd").unwrap(), ".._.._etc_passwd");
        assert_eq!(safe_name("a\\b:c?.txt").unwrap(), "a_b_c_.txt");
        assert_eq!(safe_name("notes.txt. ").unwrap(), "notes.txt");
        assert_eq!(safe_name("CON.txt").unwrap(), "_CON.txt");
        assert_eq!(safe_name("com1").unwrap(), "_com1");
        assert_eq!(safe_name("combo.txt").unwrap(), "combo.txt");
        assert_eq!(safe_name(".bashrc").unwrap(), ".bashrc");
        for bad in ["", ".", "..", "  ", "..."] {
            assert!(safe_name(bad).is_err(), "{bad:?}");
        }
        assert!(safe_name(&"x".repeat(300)).is_err());
    }

    #[test]
    fn numbers_duplicates_before_the_extension() {
        assert_eq!(candidate("a.tar.gz", 0), "a.tar.gz");
        assert_eq!(candidate("photo.jpg", 2), "photo (2).jpg");
        assert_eq!(candidate("README", 1), "README (1)");
        assert_eq!(candidate(".bashrc", 1), ".bashrc (1)");
    }

    #[test]
    fn never_overwrites_existing_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("a.txt"), "old")?;
        let temp = tempfile::NamedTempFile::new_in(dir.path())?;
        std::fs::write(temp.path(), "new")?;
        assert_eq!(
            persist(temp.into_temp_path(), dir.path(), "a.txt")?,
            "a (1).txt"
        );
        assert_eq!(std::fs::read_to_string(dir.path().join("a.txt"))?, "old");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a (1).txt"))?,
            "new"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reads_xdg_download_dir() {
        let home = Path::new("/home/me");
        let parse = |s| parse_user_dirs(s, home);
        assert_eq!(
            parse("# comment\nXDG_DOWNLOAD_DIR=\"$HOME/Telechargements\"\n"),
            Some(home.join("Telechargements"))
        );
        assert_eq!(
            parse("XDG_DOWNLOAD_DIR=\"/data/dl\""),
            Some("/data/dl".into())
        );
        assert_eq!(parse("XDG_DOWNLOAD_DIR=\"$HOME/\""), None);
        assert_eq!(parse("XDG_MUSIC_DIR=\"$HOME/Music\""), None);
    }

    static INBOX: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();

    fn inbox() -> Result<PathBuf> {
        Ok(INBOX.get().unwrap().path().join("Downloads"))
    }

    #[tokio::test]
    async fn sends_files_over_quic() -> Result<()> {
        INBOX.set(tempfile::tempdir()?).unwrap();
        let (server, cert) = net::server("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr()?;
        let host = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            receive_into(conn, "test".into(), inbox).await;
        });
        let client = net::lan_client("127.0.0.1:0".parse()?, cert.to_vec())?;
        let conn = client.connect(addr, net::CERT_NAME)?.await?;

        let src = tempfile::tempdir()?;
        let big: Vec<u8> = (0..3 * CHUNK + 17).map(|i| (i % 251) as u8).collect();
        std::fs::write(src.path().join("big.bin"), &big)?;
        std::fs::write(src.path().join("empty"), "")?;
        assert_eq!(
            send_file(&conn, &src.path().join("big.bin")).await?,
            "big.bin"
        );
        assert_eq!(
            send_file(&conn, &src.path().join("big.bin")).await?,
            "big (1).bin"
        );
        assert_eq!(send_file(&conn, &src.path().join("empty")).await?, "empty");
        assert!(send_file(&conn, src.path()).await.is_err());

        // A sender that stops early leaves nothing behind.
        let (mut send, mut recv) = conn.open_bi().await?;
        let header = Upload {
            name: "short.txt".into(),
            bytes: 10,
        };
        proto::write_msg(&mut send, &header).await?;
        send.write_all(b"abc").await?;
        send.finish()?;
        assert!(matches!(
            proto::read_msg::<UploadReply>(&mut recv).await?,
            Some(UploadReply::Failed(_))
        ));

        conn.close(0u32.into(), b"done");
        host.await?;
        let dir = inbox()?;
        assert_eq!(std::fs::read(dir.join("big.bin"))?, big);
        assert_eq!(std::fs::read(dir.join("big (1).bin"))?, big);
        assert_eq!(std::fs::read(dir.join("empty"))?, b"");
        let mut names: Vec<_> = std::fs::read_dir(&dir)?
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["big (1).bin", "big.bin", "empty"]);
        Ok(())
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(size(512), "512 B");
        assert_eq!(size(1536), "1.5 KB");
        assert_eq!(size(5 * 1024 * 1024 * 1024), "5.0 GB");
    }
}
