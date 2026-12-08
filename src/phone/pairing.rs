//! Single-use enrollment codes and revocable browser sessions shared with the launcher.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Deserializer, Serialize};
use time::OffsetDateTime;
use zeroize::Zeroize;

use crate::settings;

pub const CODE_LIFETIME: Duration = Duration::from_secs(5 * 60);
const SESSION_LIFETIME: Duration = Duration::from_secs(365 * 24 * 60 * 60);
/// Soft cap so a busy phone cannot grow `pairings.json` without bound.
const MAX_SESSIONS: usize = 32;
const FAIL_LIMIT: u32 = 20;
const FAIL_WINDOW: Duration = Duration::from_secs(60);
const BLOCK_FOR: Duration = Duration::from_secs(60);

static REDEEM_LIMIT: LazyLock<Mutex<HashMap<IpAddr, FailureWindow>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone, Copy)]
struct FailureWindow {
    count: u32,
    window_start: Instant,
    blocked_until: Option<Instant>,
}

#[derive(Default, Deserialize, Serialize)]
struct Pairings {
    pending: Option<Credential>,
    sessions: Vec<Credential>,
}

#[derive(Deserialize, Serialize)]
struct Credential {
    #[serde(alias = "token", deserialize_with = "read_digest")]
    digest: [u8; 32],
    address: SocketAddr,
    owner: u64,
    expires: i64,
}

impl Credential {
    fn new(token: &str, address: SocketAddr, owner: u64, lifetime: Duration) -> Self {
        Self {
            digest: token_digest(token),
            address,
            owner,
            expires: OffsetDateTime::now_utc().unix_timestamp() + lifetime.as_secs() as i64,
        }
    }

    fn matches(&self, token: &str, address: SocketAddr, owner: u64, now: i64) -> bool {
        // Always hash and compare so a wrong token costs the same whether the
        // address, owner or expiry already ruled this credential out.
        let digest_ok = eq_secret(&self.digest, &token_digest(token));
        digest_ok && self.address == address && self.owner == owner && self.expires > now
    }
}

fn token_digest(token: &str) -> [u8; 32] {
    ring::digest::digest(&ring::digest::SHA256, token.as_bytes())
        .as_ref()
        .try_into()
        .expect("SHA-256 digests are 32 bytes")
}

/// Constant-time equality for digests and other fixed-length secrets.
fn eq_secret(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in a.iter().zip(b) {
        diff |= left ^ right;
    }
    diff == 0
}

fn read_digest<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[u8; 32], D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StoredToken {
        Digest([u8; 32]),
        LegacyToken(String),
    }
    Ok(match StoredToken::deserialize(deserializer)? {
        StoredToken::Digest(digest) => digest,
        StoredToken::LegacyToken(token) => token_digest(&token),
    })
}

fn token() -> Result<String> {
    use std::fmt::Write as _;

    let mut bytes = [0; 32];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| anyhow!("could not generate a phone pairing token"))?;
    let mut token = String::with_capacity(64);
    for byte in bytes {
        write!(token, "{byte:02x}")?;
    }
    bytes.zeroize();
    Ok(token)
}

fn allow_attempt(ip: IpAddr) -> bool {
    let now = Instant::now();
    let mut map = REDEEM_LIMIT.lock().unwrap();
    match map.get(&ip) {
        Some(window) if window.blocked_until.is_some_and(|until| until > now) => false,
        Some(window) if now.duration_since(window.window_start) >= FAIL_WINDOW => {
            map.remove(&ip);
            true
        }
        _ => true,
    }
}

fn record_failure(ip: IpAddr) {
    let now = Instant::now();
    let mut map = REDEEM_LIMIT.lock().unwrap();
    let window = map.entry(ip).or_insert(FailureWindow {
        count: 0,
        window_start: now,
        blocked_until: None,
    });
    if window.blocked_until.is_some_and(|until| until > now) {
        return;
    }
    if now.duration_since(window.window_start) >= FAIL_WINDOW {
        *window = FailureWindow {
            count: 0,
            window_start: now,
            blocked_until: None,
        };
    }
    window.count = window.count.saturating_add(1);
    if window.count >= FAIL_LIMIT {
        window.blocked_until = Some(now + BLOCK_FOR);
        window.count = 0;
        window.window_start = now;
    }
}

fn record_success(ip: IpAddr) {
    REDEEM_LIMIT.lock().unwrap().remove(&ip);
}

fn token_shape(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Creates `dir` if needed and keeps it owner-only on Unix, so pairing digests
/// and the lock file are not group- or world-readable.
fn private_dir(dir: &Path) -> Result<()> {
    settings::ensure_private_dir(dir)
}

pub fn new_link(address: SocketAddr, owner: u64) -> Result<String> {
    let code = token()?;
    let pending = Credential::new(&code, address, owner, CODE_LIFETIME);
    Store::open()?.update(|pairings| {
        pairings.pending = Some(pending);
        Ok(Some(()))
    })?;
    Ok(format!(
        "http://{}{}#{code}",
        super::authority(address),
        super::HOME
    ))
}

pub fn unpair_all() -> Result<()> {
    Store::open()?.update(|pairings| {
        *pairings = Pairings::default();
        Ok(Some(()))
    })?;
    Ok(())
}

pub(super) fn redeem(code: &str, address: SocketAddr, owner: u64) -> Result<Option<String>> {
    let ip = address.ip();
    if !allow_attempt(ip) {
        return Ok(None);
    }
    if !token_shape(code) {
        record_failure(ip);
        return Ok(None);
    }
    let session = Store::open()?.redeem(code, address, owner)?;
    if session.is_some() {
        record_success(ip);
    } else {
        record_failure(ip);
    }
    Ok(session)
}

pub(super) fn valid(token: &str, address: SocketAddr, owner: u64) -> bool {
    let ip = address.ip();
    if !allow_attempt(ip) {
        return false;
    }
    if !token_shape(token) {
        record_failure(ip);
        return false;
    }
    let result = Store::open().and_then(|store| store.valid(token, address, owner));
    match result {
        Ok(true) => {
            record_success(ip);
            true
        }
        Ok(false) => {
            record_failure(ip);
            false
        }
        Err(e) => {
            log::warn!("could not verify phone pairing: {e:#}");
            false
        }
    }
}

/// The launcher issues codes while the host redeems them. Serialize writes across
/// both processes so one code can only enroll one browser.
struct Store {
    file: PathBuf,
}

impl Store {
    fn open() -> Result<Self> {
        Ok(Self {
            file: settings::data_dir()?.join("phone-power/pairings.json"),
        })
    }

    fn read(&self) -> Result<(Pairings, bool)> {
        match fs::read(&self.file) {
            Ok(data) => {
                let pairings = serde_json::from_slice(&data).context("invalid phone pairings")?;
                // Older builds stored the raw token under `"token"`.
                let legacy =
                    std::str::from_utf8(&data).is_ok_and(|text| text.contains("\"token\""));
                Ok((pairings, legacy))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok((Pairings::default(), false)),
            Err(e) => Err(e).context("could not read phone pairings"),
        }
    }

    fn update<T>(
        &self,
        change: impl FnOnce(&mut Pairings) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let dir: &Path = self.file.parent().context("missing phone data directory")?;
        private_dir(dir)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options.open(dir.join("pairings.lock"))?;
        lock.lock()?;
        let (mut pairings, legacy) = self.read()?;
        let result = change(&mut pairings)?;
        // Rewrite as soon as a legacy plaintext token is loaded so the secret
        // leaves disk without waiting for the next enroll or unpair.
        if result.is_some() || legacy {
            settings::atomic_write(&self.file, |file| {
                serde_json::to_writer(file, &pairings)?;
                Ok(())
            })?;
            settings::ensure_private_file(&self.file)?;
        }
        Ok(result)
    }

    /// Loads pairings, rewriting any legacy plaintext tokens under the lock.
    fn load(&self) -> Result<Pairings> {
        // `Ok(None)` skips a rewrite unless `update` saw a legacy `"token"` field.
        self.update(|_| Ok(None::<()>))?;
        Ok(self.read()?.0)
    }

    fn redeem(&self, code: &str, address: SocketAddr, owner: u64) -> Result<Option<String>> {
        self.update(|pairings| {
            let now = OffsetDateTime::now_utc().unix_timestamp();
            let accepted = match pairings.pending.as_ref() {
                Some(pending) => pending.matches(code, address, owner, now),
                // Still hash the presented code so "nothing pending" isn't a
                // faster negative than "wrong code".
                None => {
                    let _ = eq_secret(&[0u8; 32], &token_digest(code));
                    false
                }
            };
            if !accepted {
                return Ok(None);
            }
            let session = token()?;
            pairings.pending = None;
            pairings.sessions.retain(|session| session.expires > now);
            pairings
                .sessions
                .push(Credential::new(&session, address, owner, SESSION_LIFETIME));
            if pairings.sessions.len() > MAX_SESSIONS {
                let drop = pairings.sessions.len() - MAX_SESSIONS;
                pairings.sessions.drain(0..drop);
            }
            Ok(Some(session))
        })
    }

    fn valid(&self, token: &str, address: SocketAddr, owner: u64) -> Result<bool> {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        // Check every session so a match's position doesn't change the cost.
        let mut ok = false;
        for session in &self.load()?.sessions {
            if session.matches(token, address, owner, now) {
                ok = true;
            }
        }
        Ok(ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_session_is_rewritten_without_retaining_its_token() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store {
            file: dir.path().join("pairings.json"),
        };
        let address = "100.64.2.3:47820".parse()?;
        let session = token()?;
        fs::write(
            &store.file,
            serde_json::to_vec(&serde_json::json!({
                "pending": null,
                "sessions": [{
                    "token": session,
                    "address": address,
                    "owner": 7,
                    "expires": OffsetDateTime::now_utc().unix_timestamp() + 60,
                }],
            }))?,
        )?;
        assert!(store.valid(&session, address, 7)?);
        let saved = fs::read_to_string(&store.file)?;
        assert!(!saved.contains(&session), "{saved}");
        assert!(!saved.contains("\"token\""), "{saved}");
        assert!(store.valid(&session, address, 7)?);
        Ok(())
    }

    #[test]
    fn enrollment_is_single_use_and_bound_to_the_relay_and_owner() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("pairings.json");
        let store = Store { file: file.clone() };
        let address = "100.64.2.3:47820".parse()?;
        let other = "100.64.2.3:47821".parse()?;
        let owner = 7;
        let code = token()?;
        store.update(|pairings| {
            pairings.pending = Some(Credential::new(&code, address, owner, CODE_LIFETIME));
            Ok(Some(()))
        })?;
        assert!(!fs::read_to_string(&file)?.contains(&code));
        assert!(store.redeem(&code, other, owner)?.is_none());
        assert!(store.redeem(&code, address, owner + 1)?.is_none());
        let session = store
            .redeem(&code, address, owner)?
            .context("enrollment failed")?;
        assert!(store.redeem(&code, address, owner)?.is_none());
        let reopened = Store { file };
        assert!(!fs::read_to_string(&reopened.file)?.contains(&session));
        assert!(reopened.valid(&session, address, owner)?);
        assert!(!reopened.valid(&code, address, owner)?);
        assert!(!reopened.valid(&session, other, owner)?);
        assert!(!reopened.valid(&session, address, owner + 1)?);
        Ok(())
    }

    #[test]
    fn expired_codes_cannot_be_redeemed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store {
            file: dir.path().join("pairings.json"),
        };
        let address = "100.64.2.3:47820".parse()?;
        let code = token()?;
        store.update(|pairings| {
            pairings.pending = Some(Credential::new(&code, address, 7, Duration::ZERO));
            Ok(Some(()))
        })?;
        assert!(store.redeem(&code, address, 7)?.is_none());
        Ok(())
    }
}
