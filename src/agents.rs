//! Registers Computer Link's MCP server (`cl mcp`) with the coding agents installed for
//! this account, so they can list devices, send files and start sessions:
//!
//! - Claude Code, through its own `claude mcp add --scope user`, which
//!   writes `~/.claude.json`. That file is large and Claude Code rewrites it
//!   while it runs, so Computer Link only reads it.
//! - Codex, by adding `[mcp_servers.computer-link]` to `~/.codex/config.toml` (or
//!   `$CODEX_HOME/config.toml`) and keeping the rest of the file as it is.
//!
//! Both point at the program `cl config` installs, so the registration keeps
//! working across updates.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use toml_edit::{DocumentMut, Item, Table, value};

use crate::config::find_program;
use crate::mcp::{LEGACY_NAME, NAME, is_program};

/// Codex stops waiting for a tool after 60 s by default, which a large file
/// can take to send.
const CODEX_TOOL_TIMEOUT_SECS: i64 = 600;

#[derive(Clone, Copy)]
pub enum Agent {
    Claude,
    Codex,
}

/// How an agent stands with Computer Link's server.
#[derive(Debug, PartialEq)]
pub enum Status {
    NotInstalled,
    Registered,
    Unregistered,
    /// It runs an older or moved Computer Link program or other arguments, or
    /// a registration from before the rename is left.
    Outdated(String),
    /// A server with Computer Link's name that is not Computer Link.
    Taken(String),
}

/// What is registered under a name.
struct Entry {
    command: String,
    args: Vec<String>,
}

impl Entry {
    fn status(entry: Option<Self>, exe: &Path) -> Status {
        let Some(entry) = entry else {
            return Status::Unregistered;
        };
        if !is_program(Path::new(&entry.command)) {
            return Status::Taken(entry.command);
        }
        if Path::new(&entry.command) == exe && entry.args == ["mcp"] {
            Status::Registered
        } else {
            Status::Outdated(format!("{} {}", entry.command, entry.args.join(" ")))
        }
    }
}

impl Agent {
    pub const ALL: [Agent; 2] = [Agent::Claude, Agent::Codex];

    pub fn name(self) -> &'static str {
        match self {
            Agent::Claude => "Claude Code",
            Agent::Codex => "Codex",
        }
    }

    /// The file that holds the registration.
    pub fn location(self) -> Result<PathBuf> {
        match self {
            Agent::Claude => claude_config(),
            Agent::Codex => Ok(codex_home()?.join("config.toml")),
        }
    }

    /// What is registered under `name` in the agent's settings.
    fn entry(self, name: &str) -> Result<Option<Entry>> {
        match self {
            Agent::Claude => claude_entry(&self.location()?, name),
            Agent::Codex => codex_entry(&read_optional(&self.location()?)?, name),
        }
    }

    fn installed(self) -> Result<bool> {
        Ok(match self {
            Agent::Claude => claude_program().is_some(),
            Agent::Codex => codex_program().is_some() || codex_home()?.is_dir(),
        })
    }

    /// The registration under the name from before the rename to Computer
    /// Link, when it runs Computer Link.
    fn legacy(self) -> Result<Option<Entry>> {
        Ok(self
            .entry(LEGACY_NAME)?
            .filter(|entry| is_program(Path::new(&entry.command))))
    }

    pub fn status(self, exe: &Path) -> Result<Status> {
        if !self.installed()? {
            return Ok(Status::NotInstalled);
        }
        let status = Entry::status(self.entry(NAME)?, exe);
        Ok(match (status, self.legacy()?) {
            (Status::Registered | Status::Unregistered, Some(old)) => Status::Outdated(format!(
                "{LEGACY_NAME}: {} {}",
                old.command,
                old.args.join(" ")
            )),
            (status, _) => status,
        })
    }

    /// Points the agent's `computer-link` server at `exe mcp`, replacing an
    /// older registration, including one under the name from before the
    /// rename. Never replaces a server that is not Computer Link.
    pub fn register(self, exe: &Path) -> Result<()> {
        match self.status(exe)? {
            Status::NotInstalled => bail!("{} is not installed", self.name()),
            Status::Registered => return Ok(()),
            Status::Taken(command) => bail!(
                "an MCP server named {NAME} that runs {command} is already registered; \
                 remove it to use Computer Link's"
            ),
            Status::Outdated(_) | Status::Unregistered => {}
        }
        if Entry::status(self.entry(NAME)?, exe) != Status::Registered {
            match self {
                Agent::Claude => {
                    let claude = claude_program().context("cannot find the claude command")?;
                    if self.entry(NAME)?.is_some() {
                        run(&claude, &["mcp", "remove", "--scope", "user", NAME])?;
                    }
                    let exe = exe
                        .to_str()
                        .context("Computer Link's path is not valid Unicode")?;
                    run(
                        &claude,
                        &["mcp", "add", "--scope", "user", NAME, "--", exe, "mcp"],
                    )?;
                }
                Agent::Codex => {
                    let path = self.location()?;
                    let text = codex_register(&read_optional(&path)?, exe)?;
                    write_atomic(&path, &text)?;
                }
            }
        }
        self.remove(LEGACY_NAME)?;
        Ok(())
    }

    /// Removes the agent's Computer Link servers, under its name and its name
    /// from before the rename. Returns whether one was removed.
    pub fn unregister(self) -> Result<bool> {
        let new = self.remove(NAME)?;
        let old = self.remove(LEGACY_NAME)?;
        Ok(new || old)
    }

    /// Removes the server called `name` if it runs Computer Link. Returns
    /// whether it was removed.
    fn remove(self, name: &str) -> Result<bool> {
        match self {
            Agent::Claude => {
                let Some(claude) = claude_program() else {
                    return Ok(false);
                };
                match claude_entry(&self.location()?, name)? {
                    Some(entry) if is_program(Path::new(&entry.command)) => {
                        run(&claude, &["mcp", "remove", "--scope", "user", name])?;
                        Ok(true)
                    }
                    _ => Ok(false),
                }
            }
            Agent::Codex => {
                let path = self.location()?;
                let text = read_optional(&path)?;
                match codex_unregister(&text, name)? {
                    Some(text) => write_atomic(&path, &text).map(|()| true),
                    None => Ok(false),
                }
            }
        }
    }
}

fn home() -> Result<PathBuf> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE");
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    Ok(PathBuf::from(
        home.context("could not find the home folder")?,
    ))
}

fn non_empty_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Claude Code's user settings, `~/.claude.json` unless `CLAUDE_CONFIG_DIR`
/// moves them.
fn claude_config() -> Result<PathBuf> {
    match non_empty_env("CLAUDE_CONFIG_DIR") {
        Some(dir) => Ok(dir.join(".claude.json")),
        None => Ok(home()?.join(".claude.json")),
    }
}

fn codex_home() -> Result<PathBuf> {
    match non_empty_env("CODEX_HOME") {
        Some(dir) => Ok(dir),
        None => Ok(home()?.join(".codex")),
    }
}

/// The agent's command. npm installs a `.cmd` on Windows, which Rust runs
/// through cmd.exe.
fn agent_program(name: &str) -> Option<PathBuf> {
    find_program(name).or_else(|| {
        cfg!(windows)
            .then(|| find_program(&format!("{name}.cmd")))
            .flatten()
    })
}

fn claude_program() -> Option<PathBuf> {
    agent_program("claude")
}

fn codex_program() -> Option<PathBuf> {
    agent_program("codex")
}

fn read_optional(path: &Path) -> Result<String> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("could not read {}", path.display())),
    }
}

/// Replaces `path` in one step, so the agent never reads half a file.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().context("the config file has no folder")?;
    fs::create_dir_all(dir)?;
    let temp = dir.join(format!(".config.toml.computer-link-{}", std::process::id()));
    fs::write(&temp, text).with_context(|| format!("could not write {}", temp.display()))?;
    fs::rename(&temp, path).with_context(|| format!("could not replace {}", path.display()))
}

fn run(program: &Path, args: &[&str]) -> Result<()> {
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::CREATE_NO_WINDOW);
    }
    let out = command
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("could not run {}", program.display()))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        let why = why.trim();
        bail!(
            "`{} {}` failed: {}",
            program.display(),
            args.join(" "),
            if why.is_empty() {
                out.status.to_string()
            } else {
                why.to_string()
            }
        );
    }
    Ok(())
}

fn claude_entry(config: &Path, name: &str) -> Result<Option<Entry>> {
    let text = read_optional(config)?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    let json: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("could not read {}", config.display()))?;
    Ok(claude_entry_in(&json, name))
}

fn claude_entry_in(json: &serde_json::Value, name: &str) -> Option<Entry> {
    let server = json.get("mcpServers")?.get(name)?;
    Some(Entry {
        command: server.get("command")?.as_str()?.to_string(),
        args: server
            .get("args")
            .and_then(|a| a.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    })
}

fn parse_toml(text: &str) -> Result<DocumentMut> {
    text.parse()
        .context("could not read Codex's config.toml; fix it, then run `cl config` again")
}

fn codex_entry(text: &str, name: &str) -> Result<Option<Entry>> {
    let doc = parse_toml(text)?;
    let Some(server) = doc
        .get("mcp_servers")
        .and_then(|s| s.get(name))
        .and_then(Item::as_table_like)
    else {
        return Ok(None);
    };
    let command = server
        .get("command")
        .and_then(Item::as_str)
        .unwrap_or_default()
        .to_string();
    let args = server
        .get("args")
        .and_then(Item::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok(Some(Entry { command, args }))
}

/// `text` with `[mcp_servers.computer-link]` running `exe mcp`. Other settings in
/// that table, such as a timeout the user chose, are kept.
fn codex_register(text: &str, exe: &Path) -> Result<String> {
    let mut doc = parse_toml(text)?;
    let exe = exe
        .to_str()
        .context("Computer Link's path is not valid Unicode")?;
    let servers = doc
        .entry("mcp_servers")
        .or_insert_with(|| {
            let mut t = Table::new();
            t.set_implicit(true);
            Item::Table(t)
        })
        .as_table_mut()
        .context("mcp_servers in Codex's config.toml is not a table")?;
    let server = servers
        .entry(NAME)
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .with_context(|| format!("mcp_servers.{NAME} in Codex's config.toml is not a table"))?;
    server["command"] = value(exe);
    let mut args = toml_edit::Array::new();
    args.push("mcp");
    server["args"] = value(args);
    if !server.contains_key("tool_timeout_sec") {
        server["tool_timeout_sec"] = value(CODEX_TOOL_TIMEOUT_SECS);
    }
    Ok(doc.to_string())
}

/// `text` without an `[mcp_servers.<name>]` that runs Computer Link, or `None` when
/// there is nothing to remove.
fn codex_unregister(text: &str, name: &str) -> Result<Option<String>> {
    match codex_entry(text, name)? {
        Some(entry) if is_program(Path::new(&entry.command)) => {}
        _ => return Ok(None),
    }
    let mut doc = parse_toml(text)?;
    if let Some(servers) = doc.get_mut("mcp_servers").and_then(Item::as_table_mut) {
        servers.remove(name);
    }
    Ok(Some(doc.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = "/home/u/.local/share/computer-link/bin/computer-link";

    #[test]
    fn codex_registration_keeps_the_rest_of_the_file() {
        let before = "# my settings\nmodel = \"o3\"\n\n[mcp_servers.other]\ncommand = \"node\"\n";
        let after = codex_register(before, Path::new(EXE)).unwrap();
        assert!(after.starts_with(before), "{after}");
        assert!(after.contains("[mcp_servers.computer-link]"), "{after}");
        let entry = codex_entry(&after, NAME).unwrap().unwrap();
        assert_eq!(entry.command, EXE);
        assert_eq!(entry.args, ["mcp"]);
        assert!(after.contains("tool_timeout_sec = 600"), "{after}");
        assert_eq!(
            Entry::status(codex_entry(&after, NAME).unwrap(), Path::new(EXE)),
            Status::Registered
        );
        // Registering again changes nothing.
        assert_eq!(codex_register(&after, Path::new(EXE)).unwrap(), after);
    }

    #[test]
    fn codex_registration_updates_an_old_path_and_keeps_user_settings() {
        let before = "[mcp_servers.computer-link]\ncommand = \"/old/computer-link\"\nargs = [\"mcp\"]\n\
                      tool_timeout_sec = 30\n\n[mcp_servers.computer-link.env]\nRUST_LOG = \"computer_link=debug\"\n";
        assert_eq!(
            Entry::status(codex_entry(before, NAME).unwrap(), Path::new(EXE)),
            Status::Outdated("/old/computer-link mcp".into())
        );
        let after = codex_register(before, Path::new(EXE)).unwrap();
        assert_eq!(codex_entry(&after, NAME).unwrap().unwrap().command, EXE);
        assert!(after.contains("tool_timeout_sec = 30"), "{after}");
        assert!(after.contains("RUST_LOG"), "{after}");
    }

    #[test]
    fn codex_registration_starts_an_empty_file() {
        let after = codex_register("", Path::new(EXE)).unwrap();
        assert!(after.starts_with("[mcp_servers.computer-link]"), "{after}");
    }

    #[test]
    fn another_server_with_the_name_is_left_alone() {
        let text = "[mcp_servers.computer-link]\ncommand = \"node\"\nargs = [\"ord.js\"]\n";
        assert_eq!(
            Entry::status(codex_entry(text, NAME).unwrap(), Path::new(EXE)),
            Status::Taken("node".into())
        );
        assert_eq!(codex_unregister(text, NAME).unwrap(), None);
    }

    #[test]
    fn codex_unregistration_removes_only_computer_link() {
        let text =
            codex_register("[mcp_servers.other]\ncommand = \"node\"\n", Path::new(EXE)).unwrap();
        let after = codex_unregister(&text, NAME).unwrap().unwrap();
        assert!(!after.contains("computer-link"), "{after}");
        assert!(after.contains("[mcp_servers.other]"), "{after}");
        assert_eq!(codex_unregister(&after, NAME).unwrap(), None);
    }

    #[test]
    fn codex_registration_from_before_the_rename_is_removed() {
        let text = "[mcp_servers.ord]\ncommand = \"/home/u/.local/share/open-remote-desktop/bin/ord\"\n\
                    args = [\"mcp\"]\n\n[mcp_servers.other]\ncommand = \"node\"\n";
        let after = codex_unregister(text, LEGACY_NAME).unwrap().unwrap();
        assert!(!after.contains("[mcp_servers.ord]"), "{after}");
        assert!(after.contains("[mcp_servers.other]"), "{after}");
        // Another program's `ord` server stays.
        let other = "[mcp_servers.ord]\ncommand = \"node\"\nargs = [\"ord.js\"]\n";
        assert_eq!(codex_unregister(other, LEGACY_NAME).unwrap(), None);
    }

    #[test]
    fn claude_entries_are_read_from_user_settings() {
        let json = serde_json::json!({
            "numStartups": 3,
            "mcpServers": {
                "computer-link": { "type": "stdio", "command": EXE, "args": ["mcp"], "env": {} },
            },
        });
        let entry = claude_entry_in(&json, NAME).unwrap();
        assert_eq!(
            Entry::status(Some(entry), Path::new(EXE)),
            Status::Registered
        );
        assert!(claude_entry_in(&serde_json::json!({ "mcpServers": {} }), NAME).is_none());
    }
}
