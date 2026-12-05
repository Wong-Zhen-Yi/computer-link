//! Single-use enrollment codes and revocable browser sessions shared with the launcher.

use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::settings;

pub const CODE_LIFETIME: Duration = Duration::from_secs(5 * 60);
const SESSION_LIFETIME: Duration = Duration::from_secs(365 * 24 * 60 * 60);

#[derive(Default, Deserialize, Serialize)]
struct Pairings {
    pending: Option<Credential>,
    sessions: Vec<Credential>,
}

#[derive(Deserialize, Serialize)]
struct Credential {
    token: String,
    address: SocketAddr,
    owner: u64,
    expires: i64,
}

impl Credential {
    fn new(token: String, address: SocketAddr, owner: u64, lifetime: Duration) -> Self {
        Self {
            token,
            address,
            owner,
            expires: OffsetDateTime::now_utc().unix_timestamp() + lifetime.as_secs() as i64,
        }
    }

    fn matches(&self, token: &str, address: SocketAddr, owner: u64, now: i64) -> bool {
        self.address == address
            && self.owner == owner
            && self.expires > now
            && same_secret(&self.token, token)
    }
}

/// Compares two secrets without the time taken revealing how much of a guess
/// was right: it compares their SHA-256 digests, so an early mismatch tells a
/// guesser nothing about the secret itself.
fn same_secret(a: &str, b: &str) -> bool {
    let digest = |s: &str| ring::digest::digest(&ring::digest::SHA256, s.as_bytes());
    digest(a).as_ref() == digest(b).as_ref()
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
    Ok(token)
}

fn token_shape(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn new_link(address: SocketAddr, owner: u64) -> Result<String> {
    let code = token()?;
    let pending = Credential::new(code.clone(), address, owner, CODE_LIFETIME);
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
    if !token_shape(code) {
        return Ok(None);
    }
    Store::open()?.redeem(code, address, owner)
}

pub(super) fn valid(token: &str, address: SocketAddr, owner: u64) -> bool {
    if !token_shape(token) {
        return false;
    }
    let result = Store::open().and_then(|store| store.valid(token, address, owner));
    result.unwrap_or_else(|e| {
        log::warn!("could not verify phone pairing: {e:#}");
        false
    })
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

    fn read(&self) -> Result<Pairings> {
        match fs::read(&self.file) {
            Ok(data) => serde_json::from_slice(&data).context("invalid phone pairings"),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Pairings::default()),
            Err(e) => Err(e).context("could not read phone pairings"),
        }
    }

    fn update<T>(
        &self,
        change: impl FnOnce(&mut Pairings) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let dir: &Path = self.file.parent().context("missing phone data directory")?;
        fs::create_dir_all(dir)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("pairings.lock"))?;
        lock.lock()?;
        let mut pairings = self.read()?;
        let result = change(&mut pairings)?;
        if result.is_some() {
            settings::atomic_write(&self.file, |file| {
                serde_json::to_writer(file, &pairings)?;
                Ok(())
            })?;
        }
        Ok(result)
    }

    fn redeem(&self, code: &str, address: SocketAddr, owner: u64) -> Result<Option<String>> {
        self.update(|pairings| {
            let now = OffsetDateTime::now_utc().unix_timestamp();
            if pairings
                .pending
                .as_ref()
                .is_none_or(|pending| !pending.matches(code, address, owner, now))
            {
                return Ok(None);
            }
            let session = token()?;
            pairings.pending = None;
            pairings.sessions.retain(|session| session.expires > now);
            pairings.sessions.push(Credential::new(
                session.clone(),
                address,
                owner,
                SESSION_LIFETIME,
            ));
            Ok(Some(session))
        })
    }

    fn valid(&self, token: &str, address: SocketAddr, owner: u64) -> Result<bool> {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        Ok(self
            .read()?
            .sessions
            .iter()
            .any(|session| session.matches(token, address, owner, now)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_match_only_when_identical() {
        let token = "ab".repeat(32);
        assert!(same_secret(&token, &token.clone()));
        assert!(!same_secret(&token, &"ab".repeat(31)));
        assert!(!same_secret(&token, &format!("ac{}", "ab".repeat(31))));
        assert!(!same_secret(&token, ""));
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
            pairings.pending = Some(Credential::new(code.clone(), address, owner, CODE_LIFETIME));
            Ok(Some(()))
        })?;
        assert!(store.redeem(&code, other, owner)?.is_none());
        assert!(store.redeem(&code, address, owner + 1)?.is_none());
        let session = store
            .redeem(&code, address, owner)?
            .context("enrollment failed")?;
        assert!(store.redeem(&code, address, owner)?.is_none());
        let reopened = Store { file };
        assert!(reopened.valid(&session, address, owner)?);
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
            pairings.pending = Some(Credential::new(code.clone(), address, 7, Duration::ZERO));
            Ok(Some(()))
        })?;
        assert!(store.redeem(&code, address, 7)?.is_none());
        Ok(())
    }
}
