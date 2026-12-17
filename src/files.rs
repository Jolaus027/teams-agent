//! Course files and the user's results in them: scan the libraries, download, read, announce.

use anyhow::{Result, bail};
use chrono::{DateTime, Local};
use regex::Regex;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use tracing::{info, warn};

use crate::cache::Cache;
use crate::config::Subject;
use crate::dates::{Kind, extract, unwrap_layout};
use crate::engine::App;
use crate::library::{Shelf, folder_for, place, skip_reason};
use crate::notify::{Notice, Target};
use crate::results::{self, Me};
use crate::sharepoint::{RemoteFile, Tab, site_prefix};
use crate::store::{File, Found, now};
use crate::text::{ellipsis, fold};

const NEW_TEAM_BYTES: u64 = 500_000_000;
const LARGEST_LOG: u64 = 20_000_000;
/// Results in a file older than this are listed without a notification.
const FRESH_RESULT: i64 = 4 * 86400;

impl App {
    pub async fn sync_files(&self) -> Result<()> {
        let _busy = self.busy.lock().await;
        self.set_status(|s| s.syncing = true);
        // What was saved before does not need the browser.
        if let Err(error) = self.me().and_then(|me| self.read_results(me.as_ref())) {
            warn!("results: {error:#}");
        }
        let result = self.scan_libraries().await;
        self.set_status(|s| {
            s.syncing = false;
            s.files_error = result.as_ref().err().map(|error| format!("{error:#}"));
            if result.is_ok() {
                s.files_at = Some(now());
            }
        });
        result
    }

    async fn scan_libraries(&self) -> Result<()> {
        let teams = Cache::open()?.teams()?;
        let me = self.me()?;
        let subjects: Vec<(String, Subject)> = teams
            .into_iter()
            .map(|team| (team.id, self.subject_of(&team.name)))
            .filter(|(_, subject)| subject.kind == "subject" && !subject.folder.is_empty())
            .collect();
        let mut tab = Tab::open(self.config.browser_port, &self.config.tenant_host).await?;
        let mut problems = Vec::new();
        let mut news: Vec<File> = Vec::new();
        let mut sites: Vec<(String, Subject)> = Vec::new();
        for (team_id, subject) in subjects {
            let key = format!("site:{team_id}");
            let site = match self.store.meta(&key) {
                Some(site) => site,
                None => match tab.site_of_team(&team_id).await {
                    Ok(site) => {
                        self.store.set_meta(&key, &site)?;
                        site
                    }
                    Err(error) => {
                        problems.push(format!("{}: {error:#}", subject.code));
                        continue;
                    }
                },
            };
            sites.push((site, subject));
        }
        // Private channels have a site of their own. Its address shows up in attachments.
        for (site, code) in self.sites_in_messages()? {
            if !sites.iter().any(|(known, _)| *known == site) {
                if let Some((_, subject)) = sites.iter().find(|(_, s)| s.code == code).cloned() {
                    sites.push((site, subject));
                }
            }
        }
        for (site, subject) in &sites {
            if let Err(error) = self.scan_library(&mut tab, site, subject, me.as_ref(), &mut news).await {
                warn!("{}: {error:#}", subject.code);
                problems.push(format!("{}: {error:#}", subject.code));
            }
        }
        tab.close().await;
        self.read_results(me.as_ref())?;
        if me.is_some() {
            self.store.set_meta("results_initialized", "1")?;
        }
        self.announce_files(&news)?;
        if !problems.is_empty() {
            bail!("{}", problems.join("; "));
        }
        Ok(())
    }

    fn sites_in_messages(&self) -> Result<HashSet<(String, String)>> {
        let prefix = format!("https://{}", self.config.tenant_host);
        let mut sites = HashSet::new();
        for item in self.store.items(self.config.since().timestamp(), 10_000)? {
            for url in item.files.as_array().into_iter().flatten().filter_map(|f| f["url"].as_str()) {
                if let Some(site) = url.strip_prefix(&prefix).and_then(site_prefix) {
                    sites.insert((site, item.subject.clone()));
                }
            }
        }
        Ok(sites)
    }

    async fn scan_library(&self, tab: &mut Tab, site: &str, subject: &Subject, me: Option<&Me>, news: &mut Vec<File>) -> Result<()> {
        let (library, root, changed) = tab.library(site).await?;
        let key = format!("library:{site}");
        // Somebody else to look for: go through the logs again.
        let changed = format!("{changed} {}", me.map_or(String::new(), |me| me.key("")));
        if self.store.meta(&key).as_deref() == Some(&changed) {
            return Ok(());
        }
        let shelf = Shelf::scan(&self.config.root().join(&subject.folder));
        let mut failed = 0;
        let mut saved = 0;
        for remote in tab.files(site, &library, &root).await? {
            let known = self.store.file(&remote.reference)?;
            let looks = me.filter(|_| remote.size < LARGEST_LOG && self.looks_up(&remote));
            if let Some(known) = known.as_ref().filter(|f| f.modified == remote.modified && f.state != "failed") {
                failed += u32::from(!self.look_up(tab, site, &remote, known.id, looks).await);
                continue;
            }
            let mut file = File {
                id: 0,
                reference: remote.reference.clone(),
                site: site.into(),
                subject: subject.code.clone(),
                path: remote.path.clone(),
                size: remote.size as i64,
                modified: remote.modified.clone(),
                state: "skipped".into(),
                note: String::new(),
                local: None,
                hash: None,
                own: false,
                changed_at: now(),
            };
            if let Some(reason) = skip_reason(&self.config, subject, &remote) {
                file.note = reason;
            } else if let Some(path) = shelf.find(&remote).filter(|_| is_new(known.as_ref())) {
                file.state = "have".into();
                file.local = Some(path.to_string_lossy().into_owned());
            } else if subject.automatic && saved + remote.size > NEW_TEAM_BYTES {
                file.note = "a new team gets at most 500 MB until it has an entry in the config".into();
            } else if self.plan {
                let folder = folder_for(subject, &remote.path);
                println!("{:8.2} MB  {}  ->  {}", remote.size as f64 / 1e6, remote.path, folder.display());
                continue;
            } else if let Err(error) = self.fetch(tab, site, subject, &remote, known.as_ref(), &mut file).await {
                failed += 1;
                file.state = "failed".into();
                file.note = format!("{error:#}");
                warn!("{}: {error:#}", remote.path);
            } else {
                saved += remote.size;
                if file.state != "have" {
                    news.push(file.clone());
                }
            }
            self.store.save_file(&file)?;
            self.read_deadlines(&file)?;
            let id = self.store.file(&file.reference)?.map_or(0, |f| f.id);
            failed += u32::from(!self.look_up(tab, site, &remote, id, looks.filter(|_| file.local.is_none())).await);
        }
        if failed == 0 && !self.plan {
            self.store.set_meta(&key, &changed)?;
        }
        Ok(())
    }

    async fn fetch(&self, tab: &mut Tab, site: &str, subject: &Subject, remote: &RemoteFile, known: Option<&File>, file: &mut File) -> Result<()> {
        let bytes = tab.download(site, remote).await?;
        let own = known.filter(|f| f.own).and_then(|f| Some((PathBuf::from(f.local.clone()?), f.hash.clone()?)));
        let own = own.as_ref().map(|(path, hash)| (path.as_path(), hash.as_str()));
        let (path, written) = place(&self.config.root(), &folder_for(subject, &remote.path), remote, &bytes, own)?;
        if written {
            info!("saved {}", path.display());
        }
        file.state = match (written, is_new(known)) {
            (false, _) => "have",
            (true, true) => "saved",
            (true, false) => "updated",
        }
        .into();
        file.local = Some(path.to_string_lossy().into_owned());
        file.hash = Some(crate::docs::hash(&bytes));
        // A copy that the user put there stays theirs.
        file.own = written || known.is_some_and(|f| f.own && f.local == file.local);
        Ok(())
    }

    // Results

    /// The user, for tables and logs. Nobody while Teams is signed out, so a moment without a name
    /// does not count as another person.
    fn me(&self) -> Result<Option<Me>> {
        let name = Cache::open()?.me_name;
        Ok(Me::new(&self.config.me.number, &name).filter(|_| !name.is_empty()))
    }

    /// Whether only the section of the user is taken from this file.
    fn looks_up(&self, remote: &RemoteFile) -> bool {
        let path = fold(&format!("/{}", remote.path));
        *remote.modified >= *self.config.since.to_string()
            && matches!(crate::library::extension(&remote.path).as_str(), "log" | "txt")
            && self.config.files.look_up.iter().any(|p| Regex::new(p).is_ok_and(|re| re.is_match(&path)))
    }

    /// Reads a log without saving it. False when it has to be tried again.
    async fn look_up(&self, tab: &mut Tab, site: &str, remote: &RemoteFile, id: i64, me: Option<&Me>) -> bool {
        let Some((me, key)) = me.map(|me| (me, me.key(&remote.modified))) else { return true };
        if self.plan || self.store.looked(id).as_ref() == Some(&key) {
            return true;
        }
        let result = match tab.download(site, remote).await {
            Ok(bytes) => {
                let own: Vec<_> = results::section(&String::from_utf8_lossy(&bytes), me).into_iter().collect();
                self.save_results(id, &own, &remote.modified, &key)
            }
            Err(error) => Err(error),
        };
        if let Err(error) = &result {
            warn!("{}: {error:#}", remote.path);
        }
        result.is_ok()
    }

    /// Looks for the user in every downloaded file that is new or changed.
    fn read_results(&self, me: Option<&Me>) -> Result<()> {
        let Some(me) = me.filter(|_| !self.plan) else { return Ok(()) };
        for file in self.store.files(100_000)? {
            let Some(path) = file.local.as_deref() else { continue };
            let key = me.key(&file.modified);
            if self.store.looked(file.id).as_ref() == Some(&key) {
                continue;
            }
            // A file that cannot be read now, for example a locked PDF, cannot be read later either.
            let own = results::read(Path::new(path), me).unwrap_or_else(|error| {
                info!("no table in {path}: {error:#}");
                Vec::new()
            });
            self.save_results(file.id, &own, &file.modified, &key)?;
        }
        Ok(())
    }

    fn save_results(&self, id: i64, own: &[results::Own], modified: &str, key: &str) -> Result<()> {
        let at = DateTime::parse_from_rfc3339(modified).map_or_else(|_| now(), |d| d.timestamp());
        let quiet = self.store.meta("results_initialized").is_none() || at < now() - FRESH_RESULT;
        self.store.save_results(id, own, at, quiet)?;
        self.store.set_looked(id, key)
    }

    /// Rows about the user in the files of this semester, newest first.
    pub fn results(&self) -> Result<Vec<Found>> {
        self.store.results(&self.config.since.to_string())
    }

    /// One notification per subject: what is new in the rows of the user.
    pub(crate) fn announce_results(&self) -> Result<()> {
        let all = self.results()?;
        let mut news: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for found in all.iter().filter(|f| !f.told) {
            let name = crate::library::safe_name(&found.path);
            let name = name.rsplit_once('.').map_or(name.as_str(), |(stem, _)| stem);
            let text = if self.missing_points(found, &all) {
                format!("{name}: the check passed, but the table has 0 points")
            } else {
                format!("{name}: {}", ellipsis(&results::changes(&found.before, &found.own.cells), 160))
            };
            news.entry(&found.subject).or_default().push(text);
        }
        if news.is_empty() {
            return Ok(());
        }
        for (subject, lines) in &news {
            self.notifier.show(Notice {
                title: format!("{subject}: your results"),
                body: lines.join("\n"),
                critical: false,
                target: Target::Results,
                cancel: None,
            });
        }
        self.store.mark_results_told()
    }

    /// A log says that the check passed, but the table has no points for it.
    pub fn missing_points(&self, log: &Found, all: &[Found]) -> bool {
        !log.own.log.is_empty()
            && results::disagreement(
                &results::column_of_log(&log.path),
                &log.own.cells,
                all.iter().filter(|f| f.subject == log.subject && f.own.log.is_empty()).map(|f| f.own.cells.as_slice()),
            )
    }

    /// Downloads a file that the rules skipped, because the user asked for it.
    pub async fn download_now(&self, id: i64) -> Result<String> {
        let Some(mut file) = self.store.file_by_id(id)? else { bail!("unknown file") };
        let teams = Cache::open()?.teams()?;
        let Some(subject) = teams.iter().map(|team| self.subject_of(&team.name)).find(|s| s.code == file.subject) else {
            bail!("this team is hidden in Teams")
        };
        if file.size > 1_500_000_000 {
            bail!("too large to download here, open it in SharePoint");
        }
        let _busy = self.busy.lock().await;
        let remote = RemoteFile {
            reference: file.reference.clone(),
            path: file.path.clone(),
            size: file.size as u64,
            modified: file.modified.clone(),
        };
        let mut tab = Tab::open(self.config.browser_port, &self.config.tenant_host).await?;
        let site = file.site.clone();
        let known = file.clone();
        let result = match tab.library(&site).await {
            Ok(_) => self.fetch(&mut tab, &site, &subject, &remote, Some(&known), &mut file).await,
            Err(error) => Err(error),
        };
        tab.close().await;
        result?;
        file.note = String::new();
        file.changed_at = now();
        self.store.save_file(&file)?;
        Ok(file.local.unwrap_or_default())
    }

    fn read_deadlines(&self, file: &File) -> Result<()> {
        static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"zadani|priebezne hodnotenie|assignment|semestral|pravidla|podmienky|harmonogram|syllab|termin").unwrap()
        });
        let Some(path) = file.local.as_deref() else { return Ok(()) };
        if !ASSIGNMENT.is_match(&fold(&file.path)) {
            return Ok(());
        }
        let text = match crate::docs::text_of(Path::new(path)) {
            Ok(text) => unwrap_layout(&text),
            Err(error) => {
                info!("no text of {path}: {error:#}");
                return Ok(());
            }
        };
        let reference = format!("file:{}", file.reference);
        self.store.drop_deadlines(&reference)?;
        let written = DateTime::parse_from_rfc3339(&file.modified).map_or_else(|_| Local::now(), |d| d.with_timezone(&Local));
        let name = crate::library::safe_name(&file.path);
        let title = name.rsplit_once('.').map_or(name.as_str(), |(stem, _)| stem);
        for hit in extract(&text, written).iter().filter(|h| h.kind == Kind::Deadline) {
            self.add_deadline(hit, &file.subject, title, "file", &reference, written)?;
        }
        Ok(())
    }

    fn announce_files(&self, news: &[File]) -> Result<()> {
        let first = self.store.meta("files_initialized").is_none();
        self.store.set_meta("files_initialized", "1")?;
        // A table of results has a notification of its own, and none when only others changed.
        let listed = self.store.files_with_results()?;
        let mut other = Vec::new();
        for file in news {
            let id = self.store.file(&file.reference)?.map_or(0, |f| f.id);
            if first || !listed.contains(&id) {
                other.push(file);
            }
        }
        let news = other;
        if news.is_empty() {
            return Ok(());
        }
        let mut by_subject: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for file in &news {
            let name = crate::library::safe_name(&file.path);
            by_subject.entry(&file.subject).or_default().push(if file.state == "updated" { format!("{name} (new version)") } else { name });
        }
        let body = by_subject
            .iter()
            .map(|(subject, names)| match names.len() {
                1..=3 => format!("{subject}: {}", names.join(", ")),
                count => format!("{subject}: {count} files"),
            })
            .collect::<Vec<_>>()
            .join("\n");
        let title = match (first, news.len()) {
            (true, count) => format!("Nextcloud is up to date, {count} files added"),
            (false, count) if news.iter().all(|f| f.state == "updated") => {
                if count == 1 { "File updated".to_owned() } else { format!("{count} files updated") }
            }
            (false, 1) => "New file".to_owned(),
            (false, count) => format!("{count} new files"),
        };
        self.notifier.show(Notice { title, body, critical: false, target: Target::Files, cancel: None });
        Ok(())
    }
}

/// There is no local copy yet. Once there is one, only its content tells whether it is current:
/// a corrected list of points often has the same name and size as before.
fn is_new(known: Option<&File>) -> bool {
    known.is_none_or(|f| f.local.is_none())
}
