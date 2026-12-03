//! Typing text from other apps into the focused viewer (`cl type`).
//!
//! While its window is focused, a viewer (`cl connect`) owns a per-user local
//! endpoint: a Unix socket in `XDG_RUNTIME_DIR` (or the temporary folder), or
//! the named pipe `\\.\pipe\computer-link-type-<user>` on Windows. It lets go
//! of the endpoint when the window loses focus, so text always goes to the
//! session the user is looking at.
//!
//! A request is a little-endian `u32` length and that many bytes of JSON
//! `{"app", "text"}`. The answer is framed the same way: `{"Ok": null}` once
//! the text was handed to the session, or `{"Err": reason}`. Senders turned
//! off in the linked-apps registry are refused; a sender seen for the first
//! time is recorded there as allowed.

use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;

use crate::linked::Registry;

/// The largest text one request may carry.
pub const MAX_TEXT: usize = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Serialize, Deserialize)]
struct TypeRequest {
    app: String,
    text: String,
}

type Answer = Result<(), String>;

/// This account's endpoint name: a socket path, or a pipe name on Windows.
pub fn endpoint() -> String {
    let user = sanitized(
        &std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" }).unwrap_or_default(),
    );
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\computer-link-type-{user}")
    }
    #[cfg(unix)]
    {
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(std::env::temp_dir);
        dir.join(format!("computer-link-type-{user}.sock"))
            .display()
            .to_string()
    }
}

fn sanitized(user: &str) -> String {
    user.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// Sends `text` from `app` to the viewer listening on `name`. Fails with the
/// reason when nothing listens there or the viewer refuses the text.
pub async fn send(name: &str, app: &str, text: &str) -> Result<()> {
    if text.len() > MAX_TEXT {
        bail!("the text is longer than {} MB", MAX_TEXT >> 20);
    }
    let body = serde_json::to_vec(&TypeRequest {
        app: app.to_string(),
        text: text.to_string(),
    })?;
    let mut io = platform::connect(name).await?;
    let answer: Answer = tokio::time::timeout(TIMEOUT, async {
        write_frame(&mut io, &body).await?;
        let reply = read_frame(&mut io).await?;
        anyhow::Ok(serde_json::from_slice(&reply)?)
    })
    .await
    .context("the viewer did not answer")??;
    match answer {
        Ok(()) => Ok(()),
        Err(why) => bail!(why),
    }
}

const NO_VIEWER: &str = "no focused Computer Link session to type into";

/// Listens on `name` until dropped, and hands each allowed request's text to
/// `deliver`. Senders are checked against the registry at `registry`. Fails
/// when the endpoint can't be opened, such as when another viewer owns it.
pub async fn serve<F, Fut>(name: &str, registry: PathBuf, deliver: F) -> Result<()>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Answer>,
{
    platform::serve(name, |mut io| {
        let registry = registry.clone();
        let deliver = &deliver;
        async move {
            let answer = match tokio::time::timeout(TIMEOUT, read_frame(&mut io)).await {
                Ok(Ok(body)) => answer(&body, registry, deliver).await,
                Ok(Err(e)) => Err(format!("{e:#}")),
                Err(_) => Err("the request timed out".into()),
            };
            if let Ok(reply) = serde_json::to_vec(&answer) {
                let _ = tokio::time::timeout(TIMEOUT, write_frame(&mut io, &reply)).await;
            }
            io
        }
    })
    .await
}

async fn answer<F, Fut>(body: &[u8], registry: PathBuf, deliver: &F) -> Answer
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Answer>,
{
    let request: TypeRequest =
        serde_json::from_slice(body).map_err(|e| format!("malformed request: {e}"))?;
    if request.text.len() > MAX_TEXT {
        return Err(format!("the text is longer than {} MB", MAX_TEXT >> 20));
    }
    let app = request.app.clone();
    let allowed =
        tokio::task::spawn_blocking(move || Registry::update(&registry, |r| r.allow_sender(&app)))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{e:#}"))?;
    if !allowed {
        return Err(format!(
            "{} is turned off for typing in Computer Link's linked apps",
            request.app
        ));
    }
    deliver(request.text).await
}

#[cfg(unix)]
mod platform {
    use std::future::Future;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result, bail};
    use tokio::net::{UnixListener, UnixStream};

    pub async fn connect(name: &str) -> Result<UnixStream> {
        match UnixStream::connect(name).await {
            Ok(stream) => Ok(stream),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                bail!(super::NO_VIEWER)
            }
            Err(e) => Err(e).context("could not reach the viewer"),
        }
    }

    /// Removes the socket file when the endpoint closes, unless another
    /// viewer has replaced it since.
    struct SocketFile {
        path: PathBuf,
        ino: u64,
    }

    impl Drop for SocketFile {
        fn drop(&mut self) {
            if std::fs::metadata(&self.path).is_ok_and(|m| m.ino() == self.ino) {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    pub async fn serve<H, Fut>(name: &str, handle: H) -> Result<()>
    where
        H: Fn(UnixStream) -> Fut,
        Fut: Future<Output = UnixStream>,
    {
        let path = Path::new(name);
        if UnixStream::connect(path).await.is_ok() {
            bail!("another viewer has the typing endpoint");
        }
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path)
            .with_context(|| format!("could not listen on {}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        let _file = SocketFile {
            path: path.to_path_buf(),
            ino: std::fs::metadata(path)?.ino(),
        };
        loop {
            let (stream, _) = listener.accept().await?;
            drop(handle(stream).await);
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::future::Future;
    use std::time::Duration;

    use anyhow::{Context, Result, bail};
    use tokio::io::AsyncReadExt;
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };

    const ERROR_PIPE_BUSY: i32 = 231;

    pub async fn connect(name: &str) -> Result<NamedPipeClient> {
        let deadline = tokio::time::Instant::now() + super::TIMEOUT;
        loop {
            match ClientOptions::new().open(name) {
                Ok(client) => return Ok(client),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(super::NO_VIEWER),
                Err(e)
                    if e.raw_os_error() == Some(ERROR_PIPE_BUSY)
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => return Err(e).context("could not reach the viewer"),
            }
        }
    }

    pub async fn serve<H, Fut>(name: &str, handle: H) -> Result<()>
    where
        H: Fn(NamedPipeServer) -> Fut,
        Fut: Future<Output = NamedPipeServer>,
    {
        // The first instance fails while another viewer owns the name.
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(name)
            .context("another viewer has the typing endpoint")?;
        loop {
            server.connect().await?;
            let peer = server;
            server = ServerOptions::new()
                .reject_remote_clients(true)
                .create(name)?;
            let mut peer = handle(peer).await;
            // Closing the pipe before the client reads would discard the
            // answer, so wait briefly for the client to hang up.
            let mut rest = [0u8; 1];
            let _ = tokio::time::timeout(Duration::from_millis(500), peer.read(&mut rest)).await;
        }
    }
}

/// Owns this account's endpoint while `focus` is true, handing allowed text
/// to `deliver`. Returns when `focus` closes.
pub async fn follow_focus<F, Fut>(mut focus: watch::Receiver<bool>, deliver: F)
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Answer>,
{
    let name = endpoint();
    let registry = match Registry::path() {
        Ok(path) => path,
        Err(e) => return log::warn!("typing from other apps is unavailable: {e:#}"),
    };
    loop {
        if focus.wait_for(|focused| *focused).await.is_err() {
            return;
        }
        let serving = async {
            // A viewer that just lost focus may still hold the endpoint.
            for _ in 0..10 {
                match serve(&name, registry.clone(), &deliver).await {
                    Ok(()) => return,
                    Err(e) => log::debug!("typing endpoint: {e:#}"),
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            log::info!("another Computer Link window has the typing endpoint");
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = serving => {}
            changed = focus.wait_for(|focused| !*focused) => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

/// Splits `text` into pieces of at most `max` bytes, on character boundaries.
pub fn pieces(text: &str, max: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = rest.len().min(max);
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        let (piece, tail) = rest.split_at(end);
        out.push(piece);
        rest = tail;
    }
    out
}

async fn write_frame(io: &mut (impl AsyncWrite + Unpin), body: &[u8]) -> Result<()> {
    io.write_u32_le(body.len() as u32).await?;
    io.write_all(body).await?;
    io.flush().await?;
    Ok(())
}

async fn read_frame(io: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let len = io.read_u32_le().await? as usize;
    if len > MAX_TEXT + 4096 {
        bail!("request too large");
    }
    let mut body = vec![0; len];
    io.read_exact(&mut body)
        .await
        .context("request cut short")?;
    Ok(body)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::sync::mpsc;

    use super::*;

    /// An endpoint name no other test or viewer uses, and the folder that
    /// holds the registry for it.
    fn unique() -> (String, tempfile::TempDir) {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = tempfile::tempdir().unwrap();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        #[cfg(windows)]
        let name = format!(
            r"\\.\pipe\computer-link-type-test-{}-{n}",
            std::process::id()
        );
        #[cfg(unix)]
        let name = dir
            .path()
            .join(format!("type-{n}.sock"))
            .display()
            .to_string();
        (name, dir)
    }

    /// Serves `name` in the background, delivering into a channel, or
    /// answering `refusal` instead when it is set.
    async fn listen(
        name: &str,
        registry: PathBuf,
        refusal: Option<&'static str>,
    ) -> (
        tokio::task::JoinHandle<Result<()>>,
        mpsc::UnboundedReceiver<String>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let name = name.to_string();
        let task = tokio::spawn(async move {
            serve(&name, registry, move |text| {
                let tx = tx.clone();
                async move {
                    match refusal {
                        Some(why) => Err(why.to_string()),
                        None => tx.send(text).map_err(|e| e.to_string()),
                    }
                }
            })
            .await
        });
        // Let the endpoint open.
        tokio::time::sleep(Duration::from_millis(200)).await;
        (task, rx)
    }

    #[tokio::test]
    async fn typed_text_reaches_the_viewer_and_records_the_sender() {
        let (name, dir) = unique();
        let registry = dir.path().join("linked-apps.json");
        let (task, mut rx) = listen(&name, registry.clone(), None).await;
        send(&name, "Whisper flow", "héllo wörld").await.unwrap();
        assert_eq!(rx.recv().await.unwrap(), "héllo wörld");
        let saved = Registry::load_from(&registry).unwrap();
        assert_eq!(saved.senders.get("Whisper flow"), Some(&true));
        // A second request works on the same endpoint.
        send(&name, "Whisper flow", "again").await.unwrap();
        assert_eq!(rx.recv().await.unwrap(), "again");
        task.abort();
    }

    #[tokio::test]
    async fn a_disabled_sender_is_refused() {
        let (name, dir) = unique();
        let registry = dir.path().join("linked-apps.json");
        let mut off = Registry::default();
        off.senders.insert("Whisper flow".into(), false);
        off.save_to(&registry).unwrap();
        let (task, mut rx) = listen(&name, registry, None).await;
        let e = send(&name, "Whisper flow", "secret").await.unwrap_err();
        assert!(e.to_string().contains("turned off"), "{e:#}");
        assert!(rx.try_recv().is_err());
        task.abort();
    }

    #[tokio::test]
    async fn the_viewers_refusal_reaches_the_sender() {
        let (name, dir) = unique();
        let registry = dir.path().join("linked-apps.json");
        let (task, _rx) = listen(&name, registry, Some("the host is too old")).await;
        let e = send(&name, "Whisper flow", "x").await.unwrap_err();
        assert!(e.to_string().contains("too old"), "{e:#}");
        task.abort();
    }

    #[tokio::test]
    async fn nothing_listening_is_an_error() {
        let (name, _dir) = unique();
        let e = send(&name, "Whisper flow", "x").await.unwrap_err();
        assert!(e.to_string().contains("no focused"), "{e:#}");
    }
}
