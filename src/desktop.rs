//! Starts other programs: the window of Teams Agent, files, folders and links.

use anyhow::{Result, bail};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::notify::Target;

pub fn open_window(target: &Target) {
    let start = || detached(&std::env::current_exe()?.to_string_lossy(), &["open", "--at", &target.fragment()]);
    if let Err(error) = start() {
        tracing::warn!("opening the window: {error:#}");
    }
}

/// Opens a file or folder below `root`, the Nextcloud folder of the files.
pub fn open_path(path: &Path, root: &Path) -> Result<()> {
    let (Ok(path), Ok(root)) = (path.canonicalize(), root.canonicalize()) else { bail!("the file is not on this computer any more") };
    if !path.starts_with(root) {
        bail!("the file is outside of the files folder");
    }
    detached("xdg-open", &[&path.to_string_lossy()])
}

pub fn open_url(url: &str) -> Result<()> {
    if !url.to_lowercase().starts_with("https://") {
        bail!("only https links can be opened");
    }
    detached("xdg-open", &[url])
}

fn detached(program: &str, arguments: &[&str]) -> Result<()> {
    // A scope of its own, so restarting the service does not close what it opened.
    let mut child = Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect", "--", program])
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}
