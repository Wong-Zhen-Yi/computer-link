//! Stage the dynamic plugins for the actual platform pipelines. The GStreamer
//! runtime, linked libraries and vendor GPU drivers remain system components.
use super::*;
use anyhow::ensure;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

fn plugins() -> Result<BTreeMap<std::path::PathBuf, gst::Plugin>> {
    let encoders = encoder_candidates();
    let decoders = decoder_candidates();
    let sinks = video_sink_candidates();
    ensure!(
        !encoders.is_empty() && !decoders.is_empty() && !sinks.is_empty(),
        "install a working H.264 encoder, decoder and video sink before bundling"
    );
    let mut pipelines = vec![
        host_preview(1920),
        client_audio(),
        "videotestsrc".into(),
        "opusenc".into(),
    ];
    pipelines.extend(host_audio(Profile::Work));
    for encoder in encoders {
        pipelines.push(host_video(encoder, 60));
    }
    for decoder in decoders {
        for sink in &sinks {
            pipelines.push(client_video_with_sink(decoder, sink, Profile::Game));
        }
    }
    // Device-created audio elements and the X11 fallback are not always
    // present in descriptions generated on the packaging machine.
    let devices: &[&str] = if cfg!(windows) {
        &["wasapi2src", "wasapi2sink"]
    } else if cfg!(target_os = "macos") {
        &["osxaudiosrc", "osxaudiosink"]
    } else {
        &["pulsesrc", "pulsesink", "ximagesrc"]
    };
    if audio_sink() == "autoaudiosink" && available("alsasink") {
        pipelines.push("alsasink".into());
    }
    pipelines.extend(
        devices
            .iter()
            .filter(|s| available(s))
            .map(|s| s.to_string()),
    );
    let mut plugins = BTreeMap::new();
    for name in pipelines.iter().flat_map(|p| elements(p)) {
        if name == "clxshmsrc" {
            continue;
        }
        let factory =
            gst::ElementFactory::find(&name).with_context(|| format!("missing element {name}"))?;
        if let Some(plugin) = factory.plugin()
            && let Some(file) = plugin.filename()
        {
            plugins.insert(file, plugin);
        }
    }
    Ok(plugins)
}

pub fn stage(destination: &Path) -> Result<()> {
    init()?;
    ensure!(
        !destination.try_exists()?,
        "choose a new directory for the bundle"
    );
    let plugins = plugins()?;
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let stage = tempfile::tempdir_in(parent)?;
    let dir = stage.path().join("plugins");
    fs::create_dir(&dir)?;
    let mut manifest = String::from("file\tplugin\tversion\tlicense\tsha256\n");
    for (path, plugin) in &plugins {
        let name = path.file_name().context("missing plugin filename")?;
        let output = dir.join(name);
        ensure!(!output.try_exists()?, "duplicate plugin file {name:?}");
        fs::copy(path, &output).with_context(|| format!("copying {}", path.display()))?;
        let hash = ring::digest::digest(&ring::digest::SHA256, &fs::read(output)?);
        let hex: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        manifest.push_str(&format!(
            "{}\t{}\t{}\t{}\t{hex}\n",
            name.to_string_lossy(),
            plugin.plugin_name(),
            plugin.version(),
            plugin.license()
        ));
    }
    fs::write(stage.path().join("plugins.tsv"), manifest)?;
    let executable = if cfg!(windows) {
        "computer-link.exe"
    } else {
        "computer-link"
    };
    fs::copy(std::env::current_exe()?, stage.path().join(executable))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let launcher = stage.path().join("cl");
        fs::write(
            &launcher,
            r#"#!/bin/sh
set -eu
base=$(CDPATH= cd -P -- "$(dirname -- "$0")" && pwd)
unset GST_PLUGIN_PATH GST_PLUGIN_PATH_1_0
export GST_PLUGIN_SYSTEM_PATH_1_0="$base/plugins"
exec "$base/computer-link" "$@"
"#,
        )?;
        fs::set_permissions(launcher, fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(windows)]
    fs::write(
        stage.path().join("cl.cmd"),
        r#"@echo off
setlocal
set "GST_PLUGIN_PATH="
set "GST_PLUGIN_PATH_1_0="
set "GST_PLUGIN_SYSTEM_PATH_1_0=%~dp0plugins"
"%~dp0computer-link.exe" %*
"#,
    )?;
    fs::rename(stage.path(), destination)?;
    println!(
        "Staged {} GStreamer plugins in {}",
        plugins.len(),
        destination.display()
    );
    Ok(())
}
