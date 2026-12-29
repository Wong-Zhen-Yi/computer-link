//! Optional foreground MCP adapter, installed on the computer being controlled.
use super::{
    Answer, BRAIN_EXIT, IDLE_LIMIT_SECONDS, MAX_PROMPT, MAX_TURNS, START_WAIT, TASK_LIMIT_SECONDS,
};
use anyhow::{Context, Result, ensure};
use std::{path::PathBuf, process::Stdio};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdout};

fn bin() -> Result<PathBuf> {
    Ok(crate::settings::data_dir()?
        .join("foreground")
        .join(if cfg!(windows) { "Scripts" } else { "bin" }))
}

pub(super) fn status() -> Result<()> {
    let dir = bin()?;
    println!("Foreground tools in {}:", dir.display());
    for name in ["linux-computer-use", "mcp-pyautogui"] {
        if name == "linux-computer-use" && !cfg!(target_os = "linux") {
            continue;
        }
        let path = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        println!(
            "  {name}: {}",
            if path.is_file() {
                "installed"
            } else {
                "not found"
            }
        );
    }
    Ok(())
}

pub(super) fn python() -> Result<PathBuf> {
    let path = bin()?.join(if cfg!(windows) {
        "python.exe"
    } else {
        "python"
    });
    ensure!(
        path.is_file(),
        "install the foreground tools first (missing {})",
        path.display()
    );
    Ok(path)
}

pub(super) struct Session {
    child: Child,
    output: BufReader<ChildStdout>,
    _directory: tempfile::TempDir,
}

impl Session {
    pub(super) fn start(app: &str) -> Result<Self> {
        let python = python()?;
        // Keep full-screen temporary files private and remove them on cancellation.
        let directory = tempfile::tempdir()?;
        let mut child = super::command(&python)
            .args(["-I", "-u", "-c", include_str!("foreground.py"), app])
            .arg(IDLE_LIMIT_SECONDS.to_string())
            .arg(TASK_LIMIT_SECONDS.to_string())
            .arg(MAX_TURNS.to_string())
            .arg(crate::settings::data_dir()?.join("foreground.lock"))
            .current_dir(directory.path())
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("could not start foreground tools")?;
        let output = BufReader::new(child.stdout.take().unwrap());
        Ok(Self {
            child,
            output,
            _directory: directory,
        })
    }

    pub(super) fn exited(&mut self) -> Result<bool> {
        Ok(self.child.try_wait()?.is_some())
    }

    pub(super) async fn read(&mut self) -> Result<Answer> {
        let mut line = Vec::new();
        let mut stream = (&mut self.output).take(MAX_PROMPT as u64);
        tokio::time::timeout(START_WAIT, stream.read_until(b'\n', &mut line))
            .await
            .context("foreground tool timed out")??;
        ensure!(
            line.ends_with(b"\n"),
            "foreground tool exited or returned an oversized image. Check the desktop and foreground installation."
        );
        let answer: Answer = serde_json::from_slice(&line)?;
        if answer.over {
            self.finish().await;
        }
        Ok(answer)
    }

    pub(super) async fn step(&mut self, line: &str) -> Result<Answer> {
        let input = self.child.stdin.as_mut().unwrap();
        let mut bytes = serde_json::to_vec(line)?;
        bytes.push(b'\n');
        input.write_all(&bytes).await?;
        self.read().await
    }

    pub(super) async fn finish(&mut self) {
        drop(self.child.stdin.take());
        let _ = tokio::time::timeout(BRAIN_EXIT, self.child.wait()).await;
    }
}
