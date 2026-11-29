//! Requests and responses between the web listener and the Videos service.

use std::path::Path;
use std::pin::Pin;
use std::time::UNIX_EPOCH;

use serde::Serialize;
use tokio::io::AsyncRead;

pub struct Request {
    pub method: String,
    /// The decoded path, starting with `/videos`.
    pub path: String,
    pub query: Vec<(String, String)>,
    /// Lowercase names.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn query(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> Result<serde_json::Value, HttpError> {
        if self.body.is_empty() {
            return Ok(serde_json::json!({}));
        }
        serde_json::from_slice(&self.body)
            .map_err(|_| HttpError::new(400, "Request body is not valid JSON."))
    }
}

pub enum Body {
    Empty,
    Bytes(Vec<u8>),
    /// `len` bytes from the file's current position.
    File {
        file: tokio::fs::File,
        len: u64,
    },
    /// Read until the end, sent chunked. `guard` is dropped with the body,
    /// which stops whatever produces it.
    Stream {
        reader: Pin<Box<dyn AsyncRead + Send>>,
        guard: Box<dyn Send>,
    },
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Body,
}

impl Response {
    pub fn new(status: u16, content_type: &str, body: Body) -> Self {
        Self {
            status,
            headers: vec![("Content-Type", content_type.to_string())],
            body,
        }
    }

    pub fn json(value: &impl Serialize) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"null".to_vec());
        Self::new(200, "application/json; charset=utf-8", Body::Bytes(body))
            .with("Cache-Control", "no-store")
    }

    pub fn error(status: u16, message: &str) -> Self {
        let mut response = Self::json(&serde_json::json!({ "error": message }));
        response.status = status;
        response
    }

    pub fn redirect(location: &str) -> Self {
        Self::new(301, "text/plain", Body::Empty).with("Location", location)
    }

    pub fn with(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Debug)]
pub struct HttpError {
    pub status: u16,
    pub message: String,
}

impl HttpError {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl From<anyhow::Error> for HttpError {
    fn from(e: anyhow::Error) -> Self {
        log::warn!("videos: {e:#}");
        Self::new(
            500,
            "The host hit an unexpected error. Check the host log for details.",
        )
    }
}

impl From<rusqlite::Error> for HttpError {
    fn from(e: rusqlite::Error) -> Self {
        anyhow::Error::from(e).into()
    }
}

pub type Reply = Result<Response, HttpError>;

pub fn mime_for(file: &Path) -> &'static str {
    match super::parse::extension(&file.to_string_lossy()).as_str() {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "vtt" => "text/vtt; charset=utf-8",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        _ => "application/octet-stream",
    }
}

/// `bytes=a-b`, `bytes=a-` or `bytes=-n`, as an inclusive range within
/// `size`. `Err` means the range can't be satisfied.
pub fn parse_range(header: &str, size: u64) -> Result<(u64, u64), ()> {
    let spec = header.trim().strip_prefix("bytes=").ok_or(())?;
    let (a, b) = spec.split_once('-').ok_or(())?;
    let number = |s: &str| -> Result<Option<u64>, ()> {
        if s.is_empty() {
            Ok(None)
        } else if s.bytes().all(|c| c.is_ascii_digit()) {
            s.parse().map(Some).map_err(|_| ())
        } else {
            Err(())
        }
    };
    let (start, end) = match (number(a)?, number(b)?) {
        (None, None) => return Err(()),
        (Some(start), end) => (start, end.unwrap_or(u64::MAX).min(size.saturating_sub(1))),
        (None, Some(n)) => (size.saturating_sub(n), size.saturating_sub(1)),
    };
    if size == 0 || start > end || start >= size {
        return Err(());
    }
    Ok((start, end))
}

/// A file with range support, which seeking in direct play needs.
pub async fn send_file(req: &Request, file: &Path, content_type: &str, cache: &str) -> Reply {
    use tokio::io::AsyncSeekExt;
    let meta = match tokio::fs::metadata(file).await {
        Ok(meta) if meta.is_file() => meta,
        _ => return Err(HttpError::new(404, "File not found on disk.")),
    };
    let size = meta.len();
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis());
    let etag = format!("\"{size:x}-{mtime:x}\"");
    let base = |status| {
        Response::new(status, content_type, Body::Empty)
            .with("Accept-Ranges", "bytes")
            .with("ETag", etag.clone())
            .with("Cache-Control", cache)
    };
    if req.header("if-none-match") == Some(etag.as_str()) {
        return Ok(base(304));
    }
    let (status, start, end) = match req.header("range") {
        Some(range) => match parse_range(range, size) {
            Ok((start, end)) => (206, start, end),
            Err(()) => {
                return Ok(Response::new(416, "text/plain", Body::Empty)
                    .with("Content-Range", format!("bytes */{size}")));
            }
        },
        None => (200, 0, size.saturating_sub(1)),
    };
    let len = if size == 0 { 0 } else { end - start + 1 };
    let mut response = base(status);
    if status == 206 {
        response = response.with("Content-Range", format!("bytes {start}-{end}/{size}"));
    }
    if req.method == "HEAD" || len == 0 {
        return Ok(response.with("Content-Length", len.to_string()));
    }
    let mut handle = tokio::fs::File::open(file)
        .await
        .map_err(|_| HttpError::new(404, "File not found on disk."))?;
    if start > 0 {
        handle
            .seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(anyhow::Error::from)?;
    }
    response.body = Body::File { file: handle, len };
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-", 100), Ok((0, 99)));
        assert_eq!(parse_range("bytes=10-19", 100), Ok((10, 19)));
        assert_eq!(parse_range("bytes=90-500", 100), Ok((90, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Ok((90, 99)));
        assert_eq!(parse_range("bytes=100-", 100), Err(()));
        assert_eq!(parse_range("bytes=5-2", 100), Err(()));
        assert_eq!(parse_range("bytes=-", 100), Err(()));
        assert_eq!(parse_range("bytes=1-2,4-5", 100), Err(()));
        assert_eq!(parse_range("items=0-", 100), Err(()));
    }
}
