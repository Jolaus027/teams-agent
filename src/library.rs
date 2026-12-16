//! Decides which library files belong into the Nextcloud folder and where.

use anyhow::{Result, bail};
use regex::Regex;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use crate::config::{Config, Subject};
use crate::sharepoint::RemoteFile;
use crate::text::fold;

/// Files smaller than this are too common to be recognised by size alone.
const DISTINCT_SIZE: u64 = 10_000;

/// Why a file is not downloaded, or `None` when it should be.
pub fn skip_reason(config: &Config, subject: &Subject, file: &RemoteFile) -> Option<String> {
    let extension = extension(&file.path);
    if subject.kind != "subject" {
        return Some("faculty board".into());
    }
    if *file.modified < *config.since.to_string() {
        return Some("older than this semester".into());
    }
    let folded = fold(&format!("/{}", file.path));
    if let Some(pattern) = config.files.skip.iter().find(|p| Regex::new(p).is_ok_and(|re| re.is_match(&folded))) {
        return Some(format!("skip rule \"{pattern}\""));
    }
    if !config.files.extensions.iter().any(|e| *e == extension) {
        return Some(format!(".{extension} files are not downloaded"));
    }
    if file.size > config.files.max_mb * 1_000_000 {
        return Some(format!("{} MB is over the limit", file.size / 1_000_000));
    }
    None
}

/// Folder for a file, below the Nextcloud root.
pub fn folder_for(subject: &Subject, path: &str) -> PathBuf {
    let mut folder = PathBuf::from(&subject.folder);
    for route in &subject.routes {
        let Ok(pattern) = Regex::new(&route.path) else { continue };
        if let Some(caps) = pattern.captures(path) {
            let mut to = String::new();
            caps.expand(&route.to, &mut to);
            folder.push(to);
            return folder;
        }
    }
    folder.push(&subject.other);
    folder
}

pub fn extension(path: &str) -> String {
    path.rsplit('/').next().and_then(|name| name.rsplit_once('.')).map(|(_, e)| e.to_lowercase()).unwrap_or_default()
}

/// A file name that is safe on every system Nextcloud syncs to.
pub fn safe_name(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or_default();
    let clean: String = name
        .chars()
        .map(|c| if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') { '_' } else { c })
        .collect();
    let clean = clean.trim().trim_start_matches('.').trim_end_matches(['.', ' ']);
    if clean.is_empty() { "file".into() } else { clean.to_owned() }
}

/// Files the user already has, found by size.
pub struct Shelf {
    by_size: HashMap<(u64, String), Vec<PathBuf>>,
}

impl Shelf {
    pub fn scan(folder: &Path) -> Shelf {
        let mut by_size: HashMap<_, Vec<PathBuf>> = HashMap::new();
        let mut open = vec![folder.to_path_buf()];
        while let Some(folder) = open.pop() {
            for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
                let Ok(kind) = entry.file_type() else { continue };
                let name = entry.file_name().to_string_lossy().into_owned();
                if kind.is_dir() && !matches!(name.as_str(), ".git" | "node_modules" | "target" | "build") {
                    open.push(entry.path());
                } else if kind.is_file() {
                    let size = entry.metadata().map_or(0, |m| m.len());
                    by_size.entry((size, extension(&name))).or_default().push(entry.path());
                }
            }
        }
        Shelf { by_size }
    }

    /// An existing copy: same size and type, and the same name unless the size is distinctive.
    pub fn find(&self, file: &RemoteFile) -> Option<&PathBuf> {
        let wanted = fold(&safe_name(&file.path));
        let stem = wanted.rsplit_once('.').map_or(wanted.as_str(), |(stem, _)| stem);
        let copies = self.by_size.get(&(file.size, extension(&file.path)))?;
        copies.iter().find(|path| {
            let name = fold(&crate::text::nfc(&path.file_name().unwrap_or_default().to_string_lossy()));
            name == wanted || (file.size >= DISTINCT_SIZE && name.starts_with(stem))
        })
    }
}

/// Writes a download below `root` without ever replacing a file of the user. When the name is
/// taken the year is added, as the user does by hand, then the full date. `own` is a path this
/// program wrote before for the same file, with the hash it had: an unchanged copy is updated.
/// Also tells whether anything was written, the user may have had this very file already.
pub fn place(root: &Path, folder: &Path, file: &RemoteFile, bytes: &[u8], own: Option<(&Path, &str)>) -> Result<(PathBuf, bool)> {
    if folder.components().any(|c| !matches!(c, Component::Normal(_))) {
        bail!("bad destination {}", folder.display());
    }
    if !root.is_dir() {
        bail!("{} does not exist", root.display());
    }
    let folder = root.join(folder);
    std::fs::create_dir_all(&folder)?;
    if let Some((path, hash)) = own {
        let unchanged = path.starts_with(root) && std::fs::read(path).is_ok_and(|old| crate::docs::hash(&old) == hash);
        if unchanged {
            return Ok((write(path.to_path_buf(), bytes, true)?, true));
        }
    }
    let name = safe_name(&file.path);
    let (stem, extension) = name.rsplit_once('.').map_or((name.as_str(), String::new()), |(s, e)| (s, format!(".{e}")));
    let date = file.modified.get(..10).unwrap_or("new");
    let names = [
        name.clone(),
        format!("{stem}-{}{extension}", &date[..4.min(date.len())]),
        format!("{stem}-{date}{extension}"),
        format!("{stem}-{date}-{}{extension}", &crate::docs::hash(bytes)[..8]),
    ];
    for name in names {
        let path = folder.join(name);
        match std::fs::read(&path) {
            Ok(existing) if existing == bytes => return Ok((path, false)),
            Ok(_) => continue,
            Err(_) if path.symlink_metadata().is_ok() => continue,
            Err(_) => return Ok((write(path, bytes, false)?, true)),
        }
    }
    bail!("every name for {name} is taken")
}

/// Writes beside the target first, so Nextcloud never syncs half a file.
fn write(path: PathBuf, bytes: &[u8], replace: bool) -> Result<PathBuf> {
    let partial = path.with_file_name(format!(".~teams-agent-{:016x}.tmp", rand::random::<u64>()));
    std::fs::write(&partial, bytes)?;
    let moved = if replace { std::fs::rename(&partial, &path) } else { std::fs::hard_link(&partial, &path) };
    let _ = std::fs::remove_file(&partial);
    moved?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DEFAULT_CONFIG;

    fn file(path: &str, size: u64, modified: &str) -> RemoteFile {
        RemoteFile { reference: format!("/sites/x/{path}"), path: path.into(), size, modified: modified.into() }
    }

    #[test]
    fn files_go_where_the_user_keeps_them() {
        let config = Config::parse(DEFAULT_CONFIG).unwrap();
        let algebra = config.subject("Algebra 1 [2026/2027]").unwrap();
        for (path, expected) in [
            ("Cvičenia/11 Matice.pdf", "Algebra/Cvicenia/11"),
            ("Prednášky/12 Opakovanie.pdf", "Algebra/Prednasky"),
            ("Hodnotenie/03 Projekt.pdf", "Algebra/Zadanie_3"),
            ("Hodnotenie/body.txt", "Algebra/Hodnotenie"),
            ("General/Pravidlá.pdf", "Algebra"),
            ("Elsewhere/x.pdf", "Algebra/Other"),
        ] {
            assert_eq!(folder_for(algebra, path).components().collect::<PathBuf>(), PathBuf::from(expected), "{path}");
        }
    }

    #[test]
    fn unwanted_files_are_skipped() {
        let config = Config::parse(DEFAULT_CONFIG).unwrap();
        let physics = config.subject("vzdel-FRI-1AB0028-fyzika_1").unwrap();
        let skipped = |path: &str, size, date: &str| skip_reason(&config, physics, &file(path, size, date)).is_some();
        assert!(skipped("General/server-key.pem", 100, "2026-10-08T00:00:00Z"));
        assert!(skipped("General/priklad_doku/x.pdf", 100, "2026-10-08T00:00:00Z"));
        assert!(skipped("General/old.pdf", 100, "2021-10-08T00:00:00Z"));
        assert!(skipped("General/huge.zip", 90_000_000, "2026-10-08T00:00:00Z"));
        assert!(!skipped("General/kyvadlo_cvicenie.pdf", 100, "2026-12-07T00:00:00Z"));
    }

    #[test]
    fn user_files_are_never_replaced() {
        let root = std::env::temp_dir().join(format!("teams-agent-test-{}", rand::random::<u64>()));
        std::fs::create_dir_all(root.join("A")).unwrap();
        std::fs::write(root.join("A/x.pdf"), b"mine").unwrap();
        let remote = file("x.pdf", 3, "2026-12-07T10:00:00Z");
        let (first, written) = place(&root, Path::new("A"), &remote, b"new", None).unwrap();
        assert_eq!((&first, written), (&root.join("A/x-2026.pdf"), true));
        assert_eq!(place(&root, Path::new("A"), &remote, b"mine", None).unwrap(), (root.join("A/x.pdf"), false));
        assert_eq!(std::fs::read(root.join("A/x.pdf")).unwrap(), b"mine");
        // Our own copy is updated in place, unless the user edited it.
        let hash = crate::docs::hash(b"new");
        assert_eq!(place(&root, Path::new("A"), &remote, b"newer", Some((&first, &hash))).unwrap(), (first.clone(), true));
        std::fs::write(&first, b"edited").unwrap();
        let (third, _) = place(&root, Path::new("A"), &remote, b"latest", Some((&first, &hash))).unwrap();
        assert_eq!(third, root.join("A/x-2026-12-07.pdf"));
        assert_eq!(std::fs::read(&first).unwrap(), b"edited");
        assert!(place(&root, Path::new("../B"), &remote, b"x", None).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn names_are_safe() {
        assert_eq!(safe_name("a/../..hid:den?.pdf"), "hid_den_.pdf");
        assert_eq!(safe_name("a/.."), "file");
    }
}
