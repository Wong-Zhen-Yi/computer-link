//! Independent recovery copies. Restore only into a newly created directory.
use crate::{lan::Route, sync, transfer};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

#[derive(clap::Subcommand)]
pub enum Action {
    /// Deep-compare two existing folders over Computer Link without copying.
    Compare {
        device: String,
        local: PathBuf,
        remote: String,
        #[arg(long,default_value_t=crate::proto::DEFAULT_PORT)]
        port: u16,
        #[arg(long, value_enum, default_value = "auto")]
        via: Route,
    },
    /// Copy regular files and empty folders to a new snapshot, then verify it.
    Snapshot { source: PathBuf, snapshot: PathBuf },
    /// Rehash the snapshot and check for missing, changed and extra files.
    Verify { snapshot: PathBuf },
    /// Restore verified contents into a new folder. Never overwrite originals.
    Restore {
        snapshot: PathBuf,
        destination: PathBuf,
    },
}

impl Action {
    pub fn event(&self) -> (&'static str, &str) {
        match self {
            Self::Compare { device, .. } => ("compare", device),
            Self::Snapshot { .. } => ("snapshot", "local"),
            Self::Verify { .. } => ("verify", "local"),
            Self::Restore { .. } => ("restore", "local"),
        }
    }
    pub fn run(self) -> Result<()> {
        match self {
            Self::Compare {
                device,
                local,
                remote,
                port,
                via,
            } => {
                let audit = crate::host_runtime()?.block_on(sync::audit_folders(
                    &device,
                    port,
                    via,
                    &local,
                    &remote,
                    sync::FolderCompareMode::DeepHash,
                    None,
                    Default::default(),
                    |_| {},
                ))?;
                println!(
                    "{} files verified, {} unverified",
                    audit.verified_files, audit.unverified_files
                );
                for (kind, items) in [
                    ("Content", &audit.content_mismatch),
                    ("Size", &audit.size_mismatch),
                    ("Type", &audit.type_mismatch),
                    ("Local only", &audit.only_local),
                    ("Remote only", &audit.only_remote),
                    ("Error", &audit.errors),
                ] {
                    for path in items {
                        println!("{kind}  {path:?}");
                    }
                }
                ensure!(
                    audit.is_synced() && audit.deep_verified,
                    "Folders differ or verification is incomplete"
                );
            }
            Self::Snapshot { source, snapshot } => create(&source, &snapshot)?,
            Self::Verify { snapshot } => {
                verify(&snapshot)?;
            }
            Self::Restore {
                snapshot,
                destination,
            } => restore(&snapshot, &destination)?,
        }
        println!("Verification passed.");
        Ok(())
    }
}

// Paths from a manifest are never used for filesystem access.
type Inventory = BTreeMap<String, Option<[u8; 32]>>;

fn ordinary(path: &Path) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "Unsupported reparse point {}",
            path.display()
        );
    }
    ensure!(
        meta.is_file() || meta.is_dir(),
        "Unsupported link or special file {}",
        path.display()
    );
    Ok(meta)
}

fn scan(root: &Path, output: Option<&Path>) -> Result<Inventory> {
    ensure!(ordinary(root)?.is_dir(), "Expected a directory");
    let mut todo = vec![PathBuf::new()];
    let mut result = Inventory::new();
    while let Some(dir) = todo.pop() {
        for item in fs::read_dir(root.join(&dir))? {
            let item = item?;
            let rel = dir.join(item.file_name());
            let path = item.path();
            let meta = ordinary(&path)?;
            let digest = if meta.is_dir() {
                if let Some(out) = output {
                    fs::create_dir(out.join(&rel))?;
                }
                todo.push(rel.clone());
                None
            } else {
                if let Some(out) = output {
                    let mut file = fs::File::create_new(out.join(&rel))?;
                    std::io::copy(&mut fs::File::open(&path)?, &mut file)?;
                    file.sync_all()?;
                }
                Some(transfer::hash_file(&path)?)
            };
            let key = rel
                .to_str()
                .context("Snapshot needs UTF-8 file names")?
                .replace(std::path::MAIN_SEPARATOR, "/");
            result.insert(key, digest);
        }
    }
    Ok(result)
}

fn new_folder(source: &Path, out: &Path) -> Result<()> {
    let absolute = std::path::absolute(out)?;
    let parent = absolute
        .parent()
        .context("Missing destination parent")?
        .canonicalize()?;
    ensure!(
        !parent.starts_with(source.canonicalize()?),
        "Choose a destination outside the source"
    );
    fs::create_dir(out).context("Choose a new directory under an existing parent")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(out, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn compare(expected: &Inventory, actual: &Inventory) -> Result<()> {
    for key in expected.keys().chain(actual.keys()) {
        ensure!(
            expected.get(key) == actual.get(key),
            "Missing, extra or changed entry {key:?}"
        );
    }
    println!("{} entries checked", expected.len());
    Ok(())
}

fn create(source: &Path, snapshot: &Path) -> Result<()> {
    ensure!(ordinary(source)?.is_dir(), "Expected a source folder");
    new_folder(source, snapshot)?;
    let tree = snapshot.join("files");
    fs::create_dir(&tree)?;
    let expected = scan(source, Some(&tree))?;
    compare(&expected, &scan(&tree, None)?)?;
    crate::settings::atomic_write(&snapshot.join("sha256.json"), |f| {
        Ok(serde_json::to_writer(f, &expected)?)
    })
}

fn verify(snapshot: &Path) -> Result<Inventory> {
    ensure!(ordinary(snapshot)?.is_dir(), "Expected a snapshot folder");
    let file = snapshot.join("sha256.json");
    ensure!(ordinary(&file)?.is_file(), "Missing snapshot manifest");
    let expected = serde_json::from_reader(fs::File::open(file)?)?;
    compare(&expected, &scan(&snapshot.join("files"), None)?)?;
    Ok(expected)
}

fn restore(snapshot: &Path, destination: &Path) -> Result<()> {
    let expected = verify(snapshot)?;
    new_folder(snapshot, destination)?;
    scan(&snapshot.join("files"), Some(destination))?;
    compare(&expected, &scan(destination, None)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_an_extra_file_or_a_missing_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("source");
        let snap = dir.path().join("copy");
        fs::create_dir_all(src.join("folder"))?;
        create(&src, &snap)?;
        fs::remove_dir(snap.join("files/folder"))?;
        assert!(verify(&snap).is_err());
        fs::create_dir(snap.join("files/folder"))?;
        fs::write(snap.join("files/unexpected"), "extra")?;
        assert!(verify(&snap).is_err());
        Ok(())
    }

    #[test]
    fn restores_empty_folders_and_detects_same_size_corruption() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        let snap = dir.path().join("backup");
        let out = dir.path().join("out");
        fs::create_dir_all(src.join("empty"))?;
        fs::write(src.join("data"), "abc")?;
        assert!(create(&src, &src.join("nested")).is_err());
        create(&src, &snap)?;
        assert!(restore(&snap, &src).is_err());
        restore(&snap, &out)?;
        assert!(out.join("empty").is_dir());
        assert_eq!(fs::read(out.join("data"))?, b"abc");
        fs::write(snap.join("files/data"), "def")?;
        assert!(restore(&snap, &dir.path().join("bad")).is_err());
        Ok(())
    }
}
