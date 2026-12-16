//! Ties everything together: sync, classify, download, remind, draft, send.

use anyhow::{Result, bail};
use chrono::{DateTime, Duration, Local, Timelike};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use tracing::{info, warn};

use crate::cache::{Cache, Channel, Conversation, Message, Place, Role};
use crate::classify::{Learned, classify};
use crate::config::{Config, Subject, new_subject};
use crate::dates::{Hit, Kind, extract, unwrap_layout};
use crate::library::{Shelf, folder_for, place, skip_reason};
use crate::mcp::{Mcp, Sent};
use crate::notify::{Notice, Notifier, Target};
use crate::replies;
use crate::results::{self, Me};
use crate::sharepoint::{RemoteFile, Tab, site_prefix};
use crate::store::{Deadline, Draft, File, Found, Item, Store, local, now};
use crate::text::{ellipsis, fold};

const DRAFTS_PER_SYNC: usize = 3;
/// The model is not asked again for this long after it failed.
const PAUSE_AFTER_FAILURE: i64 = 3600;
/// Messages older than this arrive without a notification, for example when a channel is
/// loaded for the first time.
const FRESH: i64 = 36 * 3600;
const INBOX_DAYS: i64 = 14;
const OUTAGE_SECONDS: i64 = 20 * 60;
const NEW_TEAM_BYTES: u64 = 500_000_000;
const LARGEST_LOG: u64 = 20_000_000;
/// Results in a file older than this are listed without a notification.
const FRESH_RESULT: i64 = 4 * 86400;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Status {
    pub messages_at: Option<i64>,
    pub messages_error: Option<String>,
    pub files_at: Option<i64>,
    pub files_error: Option<String>,
    pub allowed_channels: usize,
    pub allowed_chats: usize,
    pub syncing: bool,
    /// The assistant works on an answer.
    #[serde(default)]
    pub thinking: bool,
    /// The daily check is running.
    #[serde(default)]
    pub checking: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelRow {
    pub id: String,
    pub channel: String,
    pub team: String,
    pub hidden: bool,
    pub board: bool,
    pub folder: String,
    pub followed: bool,
}

pub struct App {
    pub config: Config,
    pub store: Store,
    pub mcp: Mcp,
    pub notifier: Notifier,
    pub wake: tokio::sync::Notify,
    /// Only list where new files would go.
    pub plan: bool,
    status: Mutex<Status>,
    /// When Rusty Teams stopped answering, and whether the user was told.
    outage: Mutex<Option<(i64, bool)>>,
    learned: Mutex<Arc<Vec<Learned>>>,
    /// One sync at a time.
    busy: tokio::sync::Mutex<()>,
}

impl App {
    pub fn new(config: Config, store: Store, notifier: Notifier, plan: bool) -> Arc<App> {
        let mcp = Mcp::new(&config.mcp_url);
        let learned = crate::review::ready(&store.rules().unwrap_or_default());
        Arc::new(App {
            config,
            store,
            mcp,
            notifier,
            wake: tokio::sync::Notify::new(),
            plan,
            status: Mutex::default(),
            outage: Mutex::default(),
            learned: Mutex::new(Arc::new(learned)),
            busy: tokio::sync::Mutex::new(()),
        })
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn set_status(&self, change: impl FnOnce(&mut Status)) {
        change(&mut self.status.lock().unwrap_or_else(|e| e.into_inner()));
    }

    /// False when the assistant is busy already.
    pub(crate) fn start_thinking(&self) -> bool {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        !std::mem::replace(&mut status.thinking, true)
    }

    /// False when a check is running already.
    pub(crate) fn start_checking(&self) -> bool {
        let mut status = self.status.lock().unwrap_or_else(|e| e.into_inner());
        !std::mem::replace(&mut status.checking, true)
    }

    /// The learned rules in use.
    pub(crate) fn learned(&self) -> Arc<Vec<Learned>> {
        self.learned.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn reload_rules(&self) -> Result<()> {
        let rules = Arc::new(crate::review::ready(&self.store.rules()?));
        *self.learned.lock().unwrap_or_else(|e| e.into_inner()) = rules;
        Ok(())
    }

    pub fn paused(&self) -> bool {
        self.store.meta("replies_paused").is_some_and(|v| v == "1")
    }

    pub(crate) fn subject_of(&self, team: &str) -> Subject {
        self.config.subject(team).cloned().unwrap_or_else(|| new_subject(team))
    }

    /// Recent messages with their importance today: without a date still ahead it fades.
    pub fn inbox(&self, days: i64) -> Result<Vec<Item>> {
        faded(&self.store, days)
    }

    pub(crate) fn read_messages(&self) -> Result<(Vec<Message>, String)> {
        let cache = Cache::open()?;
        let followed = self.update_followed(&cache)?;
        Ok((cache.messages(&followed, self.config.since(), &self.config.staff)?, cache.me_name))
    }

    /// Follows what Teams shows now: new teams and channels start, hidden ones stop.
    fn update_followed(&self, cache: &Cache) -> Result<Vec<Conversation>> {
        let mut conversations = cache.conversations()?;
        let channels = cache.channels()?;
        if conversations.is_empty() {
            // Signed out or a cache that is being rebuilt, not a user who hid everything.
            return Ok(conversations);
        }
        let follow = followed_channels(&channels, &self.store.seen_visible()?, &self.store.channel_rules()?);
        conversations.retain(|c| matches!(c.place, Place::Chat { .. }) || follow.contains(c.id.as_str()));
        let before = self.store.followed()?;
        let ids: Vec<&str> = conversations.iter().map(|c| c.id.as_str()).collect();
        let visible: Vec<&str> = channels.iter().filter(|c| !c.hidden && !c.team_hidden).map(|c| c.id.as_str()).collect();
        let hidden_sites: HashSet<String> = channels
            .iter()
            .filter(|c| c.team_hidden)
            .filter_map(|c| self.store.meta(&format!("site:{}", c.team_id)))
            .collect();
        self.store.set_followed(&ids, &visible, &hidden_sites.into_iter().collect::<Vec<_>>())?;
        if !before.is_empty() {
            self.announce_changes(&channels, &before, &follow);
        }
        Ok(conversations)
    }

    fn announce_changes(&self, channels: &[Channel], before: &HashSet<String>, follow: &HashSet<&str>) {
        let stopped: BTreeSet<String> = channels
            .iter()
            .filter(|c| before.contains(&c.id) && !follow.contains(c.id.as_str()))
            .map(|c| {
                let code = self.subject_of(&c.team).code;
                if c.team_hidden { code } else { format!("{code} / {}", c.name) }
            })
            .collect();
        if !stopped.is_empty() {
            self.notifier.show(Notice {
                title: format!("No longer following {}", stopped.into_iter().collect::<Vec<_>>().join(", ")),
                body: "It is hidden in Teams or ignored in Teams Agent. Change that under Channels.".into(),
                critical: false,
                target: Target::Channels,
                cancel: None,
            });
        }
        let known: HashSet<&str> = channels.iter().filter(|c| before.contains(&c.id)).map(|c| c.team_id.as_str()).collect();
        let teams: BTreeSet<&str> = channels
            .iter()
            .filter(|c| follow.contains(c.id.as_str()) && !known.contains(c.team_id.as_str()))
            .map(|c| c.team.as_str())
            .collect();
        for team in teams {
            let subject = self.subject_of(team);
            self.notifier.show(Notice {
                title: format!("Now following {}", subject.code),
                body: if subject.folder.is_empty() {
                    "Only posts that concern you will be shown.".into()
                } else {
                    format!("Files go to {}/{}", self.config.files.root, subject.folder)
                },
                critical: false,
                target: Target::Channels,
                cancel: None,
            });
        }
    }

    /// All channels of visible teams with whether they are followed, for the window.
    pub fn channel_list(&self) -> Result<Vec<ChannelRow>> {
        let channels = Cache::open()?.channels()?;
        let follow = followed_channels(&channels, &self.store.seen_visible()?, &self.store.channel_rules()?);
        Ok(channels
            .iter()
            .filter(|c| !c.team_hidden)
            .map(|c| {
                let subject = self.subject_of(&c.team);
                ChannelRow {
                    id: c.id.clone(),
                    channel: c.name.clone(),
                    team: c.team.clone(),
                    hidden: c.hidden,
                    board: subject.kind != "subject",
                    folder: subject.folder,
                    followed: follow.contains(c.id.as_str()),
                }
            })
            .collect())
    }

    // Messages

    pub async fn sync_messages(&self) -> Result<()> {
        let _busy = self.busy.lock().await;
        self.set_status(|s| s.syncing = true);
        let refreshed = self.mcp.refresh(self.config.since()).await;
        self.watch_outage(refreshed.as_ref().err());
        let result = self.store_messages();
        self.set_status(|s| {
            s.syncing = false;
            s.messages_error = match (&refreshed, &result) {
                (_, Err(error)) | (Err(error), _) => Some(format!("{error:#}")),
                (Ok((0, 0)), _) => Some("Rusty Teams allows no conversations: Settings > MCP > Channels and Chats = All".into()),
                _ => None,
            };
            if let Ok((channels, chats)) = refreshed {
                (s.allowed_channels, s.allowed_chats) = (channels, chats);
            }
            if result.is_ok() {
                s.messages_at = Some(now());
            }
        });
        let (messages, me) = result?;
        self.close_answered(&messages)?;
        if self.config.replies.enabled {
            self.draft_replies(&messages, &me).await?;
        }
        Ok(())
    }

    fn store_messages(&self) -> Result<(Vec<Message>, String)> {
        let first_run = self.store.meta("initialized").is_none();
        let (messages, me) = self.read_messages()?;
        let time = Local::now();
        let mut added = 0;
        for message in messages.iter().filter(|m| m.role != Role::Me) {
            let seen = self.store.seen(&message.conversation.id, &message.id);
            if seen == Some(message.edited_at) {
                continue;
            }
            let hits = extract(&format!("{}. {}", message.subject, message.text), message.at);
            let item = self.item(message, &hits, time);
            let old = time.timestamp() - item.at;
            let id = self.store.save_item(&item, first_run || old > FRESH)?;
            if has_tag(&item, "filtered") || (seen.is_none() && old > INBOX_DAYS * 86400) {
                self.store.set_done(id, true)?;
            }
            self.store_message_deadlines(message, &item, &hits)?;
            if seen.is_none() && !first_run && old < FRESH {
                self.check_watches(&Item { id, ..item })?;
            }
            added += 1;
        }
        self.store.close_answered_chats(&last_words(&messages))?;
        if first_run {
            self.store.set_meta("initialized", "1")?;
        }
        if added > 0 {
            info!("{added} new or edited messages");
        }
        Ok((messages, me))
    }

    fn item(&self, message: &Message, hits: &[Hit], time: DateTime<Local>) -> Item {
        let (source, subject, place, team_id, notices) = match &message.conversation.place {
            Place::Channel { team_id, team, channel } => {
                let subject = self.subject_of(team);
                let notices = subject.kind != "subject";
                ("channel", subject.code, channel.clone(), Some(team_id.clone()), notices)
            }
            Place::Chat { title, .. } => ("chat", "Chats".to_owned(), title.trim_start_matches("STUD - ").to_owned(), None, false),
        };
        let me = Me::new(&self.config.me.number, "");
        let context = crate::classify::Context {
            now: time,
            board: notices.then_some(&self.config.boards),
            ignore_audience: &self.config.ignore_audience,
            dates: hits,
            subject: &subject,
            learned: &self.learned(),
            me: me.as_ref(),
        };
        let verdict = classify(message, &context);
        if let Err(error) = self.store.count_hits(&verdict.learned) {
            warn!("{error:#}");
        }
        let files: Vec<_> = message
            .attachments
            .iter()
            .filter_map(|a| Some(serde_json::json!({"name": a.name.clone()?, "url": a.url.clone()?})))
            .collect();
        Item {
            id: 0,
            conversation: message.conversation.id.clone(),
            message: message.id.clone(),
            root: message.root.clone(),
            source: source.into(),
            subject,
            place,
            team_id,
            sender: message.sender.clone(),
            role: if message.role == Role::Teacher { "teacher" } else { "student" }.into(),
            title: headline(message),
            body: message.text.clone(),
            files: files.into(),
            at: message.at.timestamp(),
            edited_at: message.edited_at,
            level: verdict.level.as_str().into(),
            score: verdict.score,
            tags: serde_json::json!(verdict.tags),
            reasons: serde_json::json!(verdict.reasons),
            done: false,
        }
    }

    fn store_message_deadlines(&self, message: &Message, item: &Item, hits: &[Hit]) -> Result<()> {
        let reference = format!("msg:{}:{}", item.conversation, item.message);
        self.store.drop_deadlines(&reference)?;
        let notices = matches!(&message.conversation.place, Place::Channel { team, .. } if self.subject_of(team).kind != "subject");
        let no_deadline = self.learned().iter().any(|rule| rule.no_deadline && rule.matches(&item.subject, message));
        if message.role != Role::Teacher || no_deadline || (notices && !has_tag(item, "official")) {
            return Ok(());
        }
        for hit in hits.iter().filter(|h| h.kind != Kind::Event && !(notices && h.kind == Kind::Exam)) {
            self.add_deadline(hit, &item.subject, &item.title, "post", &reference, message.at)?;
        }
        Ok(())
    }

    fn add_deadline(&self, hit: &Hit, subject: &str, title: &str, source: &str, reference: &str, written: DateTime<Local>) -> Result<bool> {
        if hit.at < written - Duration::days(1) {
            return Ok(false);
        }
        self.store.add_deadline(&Deadline {
            id: 0,
            subject: subject.into(),
            kind: hit.kind.as_str().into(),
            title: title.into(),
            at: hit.at.timestamp(),
            has_time: hit.has_time,
            approximate: hit.approximate,
            snippet: hit.snippet.clone(),
            source: source.into(),
            reference: reference.into(),
            state: String::new(),
            reminded: 0,
        })
    }

    // Files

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
    fn announce_results(&self) -> Result<()> {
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

    // Notifications

    /// Runs every minute: new messages, deadlines that come close, automatic replies that are due.
    /// Says once per outage that nothing new can arrive, so silence is not taken for "no news".
    fn watch_outage(&self, error: Option<&anyhow::Error>) {
        let mut outage = self.outage.lock().unwrap();
        let Some(error) = error else {
            *outage = None;
            return;
        };
        let (since, told) = outage.get_or_insert((now(), false));
        if *told || now() - *since < OUTAGE_SECONDS || self.config.is_quiet(Local::now().time()) {
            return;
        }
        *told = true;
        self.notifier.show(Notice {
            title: "Not receiving new messages".into(),
            body: format!("{error:#}. Start Rusty Teams to continue, missed messages are caught up."),
            critical: false,
            target: Target::Inbox,
            cancel: None,
        });
    }

    pub async fn tick(&self) -> Result<()> {
        let quiet = self.config.is_quiet(Local::now().time());
        self.notify_items(quiet)?;
        if !quiet {
            self.announce_results()?;
        }
        self.remind(quiet)?;
        self.show_reminders()?;
        self.send_planned().await?;
        self.send_due().await
    }

    fn notify_items(&self, quiet: bool) -> Result<()> {
        let mut loud = Vec::new();
        let mut rest: Vec<Item> = Vec::new();
        let mut handled = Vec::new();
        for item in self.store.unnotified()? {
            match item.level.as_str() {
                "critical" => loud.push(item),
                // Stays unnotified, so it is shown in the morning.
                _ if quiet && item.level != "low" => {}
                "high" => loud.push(item),
                // Rusty Teams itself announces ordinary chat messages.
                "normal" if item.source == "chat" || has_tag(&item, "interest") => handled.push(item.id),
                "normal" => rest.push(item),
                _ => handled.push(item.id),
            }
        }
        if loud.len() > 4 {
            rest.extend(loud.split_off(3));
        }
        for item in &loud {
            self.notifier.show(Notice {
                title: format!("{} · {}", item.subject, item.title),
                body: format!("{}: {}", item.sender, ellipsis(&item.body, 220)),
                critical: item.level == "critical",
                target: Target::Item(item.id),
                cancel: None,
            });
        }
        if let [item] = rest.as_slice() {
            self.notifier.show(Notice {
                title: format!("{} · {}", item.subject, item.title),
                body: format!("{}: {}", item.sender, ellipsis(&item.body, 140)),
                critical: false,
                target: Target::Item(item.id),
                cancel: None,
            });
        } else if !rest.is_empty() {
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            for item in &rest {
                *counts.entry(&item.subject).or_default() += 1;
            }
            self.notifier.show(Notice {
                title: format!("{} new messages", rest.len()),
                body: counts.iter().map(|(subject, count)| format!("{subject} {count}")).collect::<Vec<_>>().join(", "),
                critical: false,
                target: Target::Inbox,
                cancel: None,
            });
        }
        handled.extend(loud.iter().chain(&rest).map(|item| item.id));
        self.store.mark_notified(&handled)
    }

    fn remind(&self, quiet: bool) -> Result<()> {
        let time = now();
        for deadline in self.store.deadlines(time)?.into_iter().filter(|d| d.state == "open") {
            let left = (deadline.at - time) / 3600;
            let Some(step) = self.config.notifications.remind_hours.iter().copied().filter(|h| left < *h).min() else { continue };
            if step >= deadline.reminded || (quiet && step > 3) {
                continue;
            }
            self.store.set_reminded(deadline.id, step)?;
            // A cancelled class was already announced when it was posted.
            if deadline.kind == "cancelled" && step > 24 {
                continue;
            }
            let what = match deadline.kind.as_str() {
                "exam" => "Test or exam",
                "cancelled" => "Cancelled",
                _ => "Due",
            };
            self.notifier.show(Notice {
                title: format!("{what} {}: {} {}", until(deadline.at, deadline.has_time || deadline.kind == "deadline"), deadline.subject, deadline.title),
                body: ellipsis(&deadline.snippet, 200),
                critical: step <= 24 && deadline.kind != "cancelled",
                target: Target::Deadlines,
                cancel: None,
            });
        }
        Ok(())
    }

    // Replies

    fn close_answered(&self, messages: &[Message]) -> Result<()> {
        let answered = last_words(messages);
        for draft in self.store.drafts(&["open", "failed"], 100)?.iter().filter(|d| crate::assistant::turn_of(d).is_none()) {
            let asked = draft.message.parse::<i64>().map_or(draft.created_at, |ms| ms / 1000);
            if answered.get(draft.conversation.as_str()).is_some_and(|at| *at > asked) {
                self.store.finish_draft(draft.id, "answered", "")?;
            }
        }
        Ok(())
    }

    async fn draft_replies(&self, messages: &[Message], me: &str) -> Result<()> {
        if self.config.is_quiet(Local::now().time()) {
            return Ok(());
        }
        let waiting = replies::waiting(messages, me, &self.config.replies, Local::now());
        let open = waiting.iter().filter(|w| {
            !self.store.has_draft(&w.conversation, &w.message.id) && self.store.mode(&w.conversation) != "off"
        });
        let retry_at = self.store.meta("drafts_retry_at").and_then(|at| at.parse().ok()).unwrap_or(0);
        let today = self.store.usage_since(midnight())?.drafts;
        let left = if now() < retry_at { 0 } else { (self.config.replies.drafts_per_day - today).max(0) as usize };
        for waiting in open.take(DRAFTS_PER_SYNC.min(left)) {
            if let Err(error) = self.draft_reply(waiting).await {
                warn!("draft: {error:#}");
                self.store.set_meta("drafts_retry_at", &(now() + PAUSE_AFTER_FAILURE).to_string())?;
                break;
            }
        }
        Ok(())
    }

    async fn draft_reply(&self, waiting: &replies::Waiting) -> Result<()> {
        let answer = replies::draft(&self.store, waiting, &self.config.replies).await?;
        let incoming = waiting.incoming();
        let sensitive = answer.sensitive || replies::is_sensitive(&incoming) || replies::is_sensitive(&answer.reply);
        let automatic = self.store.mode(&waiting.conversation) == "auto"
            && !waiting.is_channel
            && !answer.needs_user
            && !sensitive
            && !self.paused();
        let send_at = automatic.then(|| now() + self.config.replies.auto_delay_minutes * 60);
        let title = waiting.title.trim_start_matches("STUD - ").to_owned();
        let id = self.store.add_draft(&Draft {
            id: 0,
            conversation: waiting.conversation.clone(),
            title: title.clone(),
            message: waiting.message.id.clone(),
            reply_to: waiting.reply_to.clone(),
            sender: waiting.message.sender.clone(),
            incoming: incoming.clone(),
            text: answer.reply.clone(),
            note: answer.reason,
            needs_you: answer.needs_user || sensitive,
            state: if answer.reply_expected { "open" } else { "dismissed" }.into(),
            created_at: now(),
            send_at,
            sent_at: None,
            automatic: false,
        })?;
        if !answer.reply_expected {
            return Ok(());
        }
        let (title, body) = match send_at {
            Some(at) => (
                format!("Replying to {title} at {}", local(at).format("%H:%M")),
                format!("They wrote: {}\nReply: {}", ellipsis(&incoming, 120), ellipsis(&answer.reply, 160)),
            ),
            None => (
                format!("You have not answered {title}"),
                format!("They wrote: {}\nDraft: {}", ellipsis(&incoming, 120), ellipsis(&answer.reply, 160)),
            ),
        };
        self.notifier.show(Notice { title, body, critical: false, target: Target::Replies, cancel: send_at.map(|_| id) });
        Ok(())
    }

    /// Sends automatic replies whose waiting time is over, if nothing changed meanwhile.
    async fn send_due(&self) -> Result<()> {
        let due: Vec<Draft> =
            self.store.drafts(&["open"], 100)?.into_iter().filter(|d| d.send_at.is_some_and(|at| at <= now())).collect();
        if due.is_empty() {
            return Ok(());
        }
        self.mcp.refresh(self.config.since()).await?;
        let (messages, _) = self.read_messages()?;
        self.close_answered(&messages)?;
        for draft in due {
            let newest = messages.iter().rfind(|m| m.conversation.id == draft.conversation).map(|m| m.id.as_str());
            let midnight = now() - Local::now().num_seconds_from_midnight() as i64;
            let allowed = self.store.mode(&draft.conversation) == "auto"
                && !self.paused()
                && !draft.needs_you
                && newest == Some(draft.message.as_str())
                && self.store.draft(draft.id)?.is_some_and(|d| d.state == "open" && d.send_at.is_some())
                && self.store.automatic_since(&draft.conversation, midnight)? < self.config.replies.auto_daily_limit;
            if allowed {
                self.send(draft.id, &draft.text, true).await?;
            } else {
                self.store.cancel_automatic(draft.id)?;
            }
        }
        Ok(())
    }

    /// Sends a draft through Rusty Teams. `automatic` is false when the user pressed Send.
    pub async fn send(&self, id: i64, text: &str, automatic: bool) -> Result<String> {
        let text = crate::text::plain(text);
        if text.is_empty() || replies::has_gap(&text) {
            bail!("fill in the part in brackets first");
        }
        let Some(draft) = self.store.draft(id)? else { bail!("unknown draft") };
        if !self.store.claim_draft(id, &text, automatic)? {
            bail!("this reply was already handled");
        }
        match self.mcp.send(&draft.conversation, &text, draft.reply_to.as_deref()).await {
            Ok(sent) => {
                let state = if sent == Sent::Sending { "sent" } else { "in_client" };
                self.store.finish_draft(id, state, "")?;
                info!("reply {id}: {state}, automatic: {automatic}");
                if automatic {
                    self.notifier.show(Notice {
                        title: if sent == Sent::Sending { format!("Replied to {}", draft.title) } else { format!("Confirm the reply to {} in Rusty Teams", draft.title) },
                        body: ellipsis(&text, 200),
                        critical: false,
                        target: Target::Replies,
                        cancel: None,
                    });
                }
                Ok(state.into())
            }
            Err(error) => {
                let message = format!("{error:#}");
                self.store.finish_draft(id, "failed", &message)?;
                bail!("{message}")
            }
        }
    }
}

/// Hidden teams are out. In the others a channel counts unless the user hid it: Teams hides many
/// channels from the start and teachers post there anyway, so only a channel that was visible
/// before and is hidden now was hidden on purpose. A choice in the window wins.
fn followed_channels<'a>(channels: &'a [Channel], seen_visible: &HashSet<String>, rules: &HashMap<String, bool>) -> HashSet<&'a str> {
    channels
        .iter()
        .filter(|c| !c.team_hidden)
        .filter(|c| rules.get(&c.id).copied().unwrap_or(!c.hidden || !seen_visible.contains(&c.id)))
        .map(|c| c.id.as_str())
        .collect()
}

/// There is no local copy yet. Once there is one, only its content tells whether it is current:
/// a corrected list of points often has the same name and size as before.
fn is_new(known: Option<&File>) -> bool {
    known.is_none_or(|f| f.local.is_none())
}

fn has_tag(item: &Item, tag: &str) -> bool {
    item.tags.as_array().is_some_and(|tags| tags.iter().any(|t| t == tag))
}

pub fn faded(store: &Store, days: i64) -> Result<Vec<Item>> {
    let time = now();
    let mut ahead: HashMap<String, bool> = HashMap::new();
    for deadline in store.deadlines(0)? {
        let ends = deadline.at + if deadline.approximate { 5 * 86400 } else if deadline.has_time { 0 } else { 86400 };
        *ahead.entry(deadline.reference).or_default() |= ends >= time && deadline.state == "open";
    }
    let mut items = store.items(time - days * 86400, 600)?;
    for item in &mut items {
        let cap = match (ahead.get(&format!("msg:{}:{}", item.conversation, item.message)), (time - item.at) / 86400) {
            (Some(true), _) => continue,
            (Some(false), _) | (None, 10..) => "normal",
            (None, 4..) => "high",
            _ => continue,
        };
        if item.level == "critical" || (item.level == "high" && cap == "normal") {
            item.level = cap.into();
        }
    }
    Ok(items)
}

/// When the user last wrote in each conversation.
fn last_words(messages: &[Message]) -> HashMap<&str, i64> {
    let mut last: HashMap<&str, i64> = HashMap::new();
    for message in messages.iter().filter(|m| m.role == Role::Me) {
        let newest = last.entry(&message.conversation.id).or_default();
        *newest = (*newest).max(message.at.timestamp());
    }
    last
}

/// Subject of a post, or its first words without the greeting.
fn headline(message: &Message) -> String {
    static GREETING: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s*(?:vazen|mil[iye]|dobr[yeu]|pozdrav|ahoj|zdrav|caute|hello|hi\b|dear)[^.!?\n]{0,160}?[,.!\n]\s*").unwrap()
    });
    if !message.subject.is_empty() {
        return ellipsis(&message.subject, 110);
    }
    let folded = fold(&message.text);
    let mut skip = 0;
    while let Some(greeting) = GREETING.find(&folded[byte_of(&folded, skip)..]) {
        let next = skip + greeting.as_str().chars().count();
        if next >= folded.chars().count() {
            break;
        }
        skip = next;
    }
    let rest: String = message.text.chars().skip(skip).collect();
    static ASIDE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*\([^()]*\)").unwrap());
    let rest = ASIDE.replace_all(rest.trim_start_matches([',', '.', ' ', '\n', '!']), "");
    let sentence = rest.split_inclusive(['\n', '?', '!']).next().unwrap_or(&rest);
    let mut title = ellipsis(sentence, 110);
    if title.is_empty() {
        title = message.attachments.iter().find_map(|a| a.name.clone()).unwrap_or_else(|| "(no text)".into());
    }
    let mut chars = title.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or(title)
}

fn byte_of(text: &str, chars: usize) -> usize {
    text.char_indices().nth(chars).map_or(text.len(), |(index, _)| index)
}

/// "today at 14:00", "tomorrow", "in 4 days (Sun 20 Dec, 23:59)".
/// The start of this day.
pub fn midnight() -> i64 {
    let start = Local::now().date_naive().and_time(chrono::NaiveTime::MIN).and_local_timezone(Local);
    start.earliest().map_or_else(now, |t| t.timestamp())
}

pub fn until(at: i64, with_time: bool) -> String {
    let at = local(at);
    let time = if with_time { at.format(" at %H:%M").to_string() } else { String::new() };
    match (at.date_naive() - Local::now().date_naive()).num_days() {
        0 => format!("today{time}"),
        1 => format!("tomorrow{time}"),
        days => format!("in {days} days ({}{})", at.format("%a %-d %b"), if with_time { at.format(", %H:%M").to_string() } else { String::new() }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::tests::message;

    #[test]
    fn hiding_a_channel_stops_it() {
        let channel = |id: &str, hidden, team_hidden| Channel {
            id: id.into(), name: id.into(), team_id: "t".into(), team: "T".into(), hidden, team_hidden,
        };
        let seen = HashSet::from(["hidden-by-user".to_owned(), "chosen".to_owned()]);
        let rules = HashMap::from([("chosen".to_owned(), true), ("ignored".to_owned(), false)]);
        let channels = [
            channel("shown", false, false),
            channel("hidden-from-start", true, false),
            channel("hidden-by-user", true, false),
            channel("chosen", true, false),
            channel("ignored", false, false),
            channel("old-year", false, true),
        ];
        assert_eq!(followed_channels(&channels, &seen, &rules), HashSet::from(["shown", "hidden-from-start", "chosen"]));
    }

    #[test]
    fn headlines_skip_the_greeting() {
        let place = Place::Chat { title: "x".into(), group: false };
        let title = |text: &str| headline(&message(place.clone(), Role::Teacher, "", text, Local::now()));
        assert_eq!(
            title("Vážené študentky a študenti Algebra [2026/2027] , v prílohe je druhé zadanie"),
            "V prílohe je druhé zadanie"
        );
        assert_eq!(title("Dobrý deň,\ncvičenie odpadá"), "Cvičenie odpadá");
        assert_eq!(title("ok"), "Ok");
        assert_eq!(title("Kto chýbal (stáva sa... ), nech sa ozve."), "Kto chýbal, nech sa ozve.");
    }
}
