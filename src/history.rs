//! Bounded, local operation metadata. Never store file paths or error text.
use crate::{Command, settings};
use anyhow::Result;
use std::{
    fs::{self, File},
    time::Instant,
};

pub struct Operation {
    kind: &'static str,
    peer: String,
    start: Instant,
}

impl Operation {
    pub fn new(kind: &'static str, peer: &str) -> Self {
        Self {
            kind,
            peer: peer.chars().filter(|c| !c.is_control()).take(128).collect(),
            start: Instant::now(),
        }
    }
    pub fn for_command(command: &Command) -> Option<Self> {
        let (kind, peer): (&str, &str) = match command {
            Command::Connect { device, .. } => ("desktop", device),
            Command::Send { device, .. } => ("send", device),
            Command::Get { device, .. } => ("get", device),
            Command::Sync { device, .. } => ("sync", device),
            Command::Update { .. } => ("update", "local"),
            Command::Health {
                retry: Some(device),
                ..
            } => ("remote update", device),
            Command::Backup { command } => command.event(),
            _ => return None,
        };
        Some(Self::new(kind, peer))
    }

    pub fn finish(self, ok: bool) {
        if cfg!(test) || std::env::var_os("COMPUTER_LINK_NO_HISTORY").is_some() {
            return;
        }
        if let Err(e) = self.record(ok) {
            log::warn!("Could not record operation: {e}");
        }
    }
    fn record(self, ok: bool) -> Result<()> {
        let dir = settings::data_dir()?;
        fs::create_dir_all(&dir)?;
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("history.lock"))?;
        // Concurrent file completions must not silently replace each other's rows.
        for attempt in 0..=20 {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if attempt < 20 => {
                    std::thread::sleep(std::time::Duration::from_millis(5))
                }
                Err(e) => return Err(e.into()),
            }
        }
        let file = dir.join("history.log");
        let past = read(&file)?;
        let now = time::OffsetDateTime::now_utc();
        let line = format!(
            "{} {:02}:{:02}:{:02} UTC   {:<14} {:<6} {:>7.1}s   {}\n",
            now.date(),
            now.hour(),
            now.minute(),
            now.second(),
            self.kind,
            if ok { "ok" } else { "failed" },
            self.start.elapsed().as_secs_f64(),
            self.peer
        );
        settings::atomic_write(&file, |out| {
            use std::io::Write;
            out.write_all(line.as_bytes())?;
            for row in past.lines().take(999) {
                writeln!(out, "{row}")?;
            }
            Ok(())
        })
    }
}

fn read(file: &std::path::Path) -> Result<String> {
    match fs::read_to_string(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        result => Ok(result?),
    }
}

pub fn show(query: Option<&str>) -> Result<()> {
    let text = read(&settings::data_dir()?.join("history.log"))?;
    let query = query.unwrap_or_default().to_lowercase();
    let mut found = false;
    for row in text.lines().filter(|r| r.to_lowercase().contains(&query)) {
        found = true;
        println!("{row}");
    }
    if !found {
        println!("No matching completed operations on this computer.");
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn removes_line_breaks_and_escape_codes_from_peer_names() {
    assert_eq!(Operation::new("desktop", "test\n\x1bhost").peer, "testhost");
}
