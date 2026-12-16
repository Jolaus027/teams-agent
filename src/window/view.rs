//! Turns the state of the service into the rows of the window. No window needed, so it can be tested.

use chrono::Datelike;
use slint::{ModelRc, SharedString, VecModel};
use std::collections::{BTreeSet, HashMap, HashSet};

use super::{ChannelRow, ChatRow, Due, FileRow, FindingRow, RuleRow, Link, Nav, Next, Plan, Reply, ResultCell, ResultRow, Row, SentRow, TalkRow};
use crate::assistant::{condition, turn_of};
use crate::api::Snapshot;
use crate::store::{Action, Deadline, Draft, Found, Item, Reminder, Usage, local};
use crate::text::fold;

pub const INBOX: i32 = 0;
pub const DEADLINES: i32 = 1;
pub const REPLIES: i32 = 2;
pub const FILES: i32 = 3;
pub const CHANNELS: i32 = 4;
pub const ASSISTANT: i32 = 5;
pub const RULES: i32 = 6;
pub const RESULTS: i32 = 7;
// Kinds of rows in the talk.
pub const MINE: i32 = 0;
pub const ANSWER: i32 = 1;
pub const CARD: i32 = 2;
pub const LINE: i32 = 3;
pub const QUESTION: i32 = 4;
pub const FILE: i32 = 5;
/// Stands for the group of unimportant messages in `toggle`.
pub const LOW: i64 = -1;
/// Ids of results in `toggle` count down from here, those of messages are positive.
const FIRST_RESULT: i64 = -100;
pub const MODES: [&str; 3] = ["off", "ask", "auto"];
const LEVELS: [(&str, &str, &str); 4] =
    [("critical", "Critical", "Act on these first"), ("high", "Important", ""), ("normal", "Normal", ""), ("low", "Low", "")];

/// What the user chose in the window, and the last state of the service.
#[derive(Default)]
pub struct View {
    pub state: Snapshot,
    pub page: i32,
    pub subject: String,
    pub search: String,
    pub chat_search: String,
    pub show_done: bool,
    pub show_skipped: bool,
    pub show_low: bool,
    pub open: HashSet<i64>,
    /// Replies changed by the user and not sent yet.
    pub edits: HashMap<i64, String>,
    pub sending: HashSet<i64>,
    pub downloading: HashSet<i64>,
}

/// A post, or a chat with its newest message first.
pub struct Entry<'a> {
    /// Id of the oldest message, so it stays the same when a chat goes on.
    pub id: i64,
    pub all: Vec<&'a Item>,
    pub level: usize,
}

impl Entry<'_> {
    pub fn newest(&self) -> &Item {
        self.all[0]
    }

    pub fn ids(&self) -> Vec<i64> {
        self.all.iter().map(|i| i.id).collect()
    }

    pub fn key(&self) -> String {
        format!("item-{}", self.id)
    }
}

fn level_of(item: &Item) -> usize {
    LEVELS.iter().position(|(name, ..)| *name == item.level).unwrap_or(LEVELS.len() - 1)
}

fn strings(value: &serde_json::Value) -> Vec<&str> {
    value.as_array().into_iter().flatten().filter_map(|v| v.as_str()).collect()
}

fn edges(index: usize, count: usize) -> (bool, bool) {
    (index == 0, index + 1 == count)
}

impl View {
    fn days_to(&self, at: i64) -> i64 {
        (local(at).date_naive() - local(self.state.now).date_naive()).num_days()
    }

    pub fn ago(&self, at: i64) -> String {
        let minutes = (self.state.now - at + 30).div_euclid(60);
        match (minutes, self.days_to(at)) {
            (..1, _) => "now".into(),
            (1..60, _) => format!("{minutes} min ago"),
            (_, 0) => clock(at),
            (_, -1) => format!("yesterday {}", clock(at)),
            _ => date(at),
        }
    }

    fn matches(words: &str, text: &str) -> bool {
        let text = fold(text);
        fold(words).split_whitespace().all(|word| text.contains(word))
    }

    pub fn entries(&self) -> Vec<Entry<'_>> {
        let mut list: Vec<Entry> = Vec::new();
        let mut chats: HashMap<&str, usize> = HashMap::new();
        for item in self.state.items.iter().filter(|i| i.done == self.show_done) {
            if item.source == "chat" {
                if let Some(&at) = chats.get(item.conversation.as_str()) {
                    let chat = &mut list[at];
                    chat.all.push(item);
                    chat.id = item.id;
                    chat.level = chat.level.min(level_of(item));
                    continue;
                }
                chats.insert(&item.conversation, list.len());
            }
            list.push(Entry { id: item.id, all: vec![item], level: level_of(item) });
        }
        list.retain(|entry| {
            let newest = entry.newest();
            let text = || {
                let mut text = [&newest.title, &newest.sender, &newest.place, &newest.subject].map(String::as_str).join(" ");
                entry.all.iter().for_each(|i| {
                    text.push(' ');
                    text += &i.body;
                });
                text
            };
            (self.subject.is_empty() || newest.subject == self.subject) && (self.search.is_empty() || Self::matches(&self.search, &text()))
        });
        list
    }

    pub fn upcoming(&self) -> Vec<&Deadline> {
        let ahead = |d: &Deadline| d.at >= self.state.now || (!d.has_time && self.days_to(d.at) >= if d.approximate { -4 } else { 0 });
        self.state.deadlines.iter().filter(|d| d.state == "open" && ahead(d)).collect()
    }

    /// Drafts for messages the user forgot. What the assistant prepared is on its own page.
    pub fn drafts(&self) -> Vec<&Draft> {
        self.state.drafts.iter().filter(|d| turn_of(d).is_none() && matches!(d.state.as_str(), "open" | "failed" | "sending")).collect()
    }

    /// Cards of the assistant that wait for a decision.
    fn undecided(&self) -> usize {
        let messages = self.state.drafts.iter().filter(|d| turn_of(d).is_some() && matches!(d.state.as_str(), "proposed" | "failed"));
        messages.count() + self.state.actions.iter().filter(|a| a.state == "proposed").count()
    }

    pub fn nav(&self) -> Vec<Nav> {
        let important: BTreeSet<String> = self
            .state
            .items
            .iter()
            .filter(|i| !i.done && level_of(i) <= 1)
            .map(|i| if i.source == "chat" { i.conversation.clone() } else { i.id.to_string() })
            .collect();
        let due = self.upcoming().iter().filter(|d| d.kind != "cancelled").count();
        [
            (INBOX, "Inbox", important.len()),
            (ASSISTANT, "Assistant", self.undecided()),
            (DEADLINES, "Deadlines", due),
            (RESULTS, "Results", 0),
            (REPLIES, "Replies", self.drafts().len()),
            (FILES, "Files", 0),
            (CHANNELS, "Channels", 0),
            (RULES, "Rules", 0),
        ]
        .into_iter()
        .map(|(page, name, count)| Nav { page, name: name.into(), count: count as i32, hot: page == INBOX })
        .collect()
    }

    /// Subjects to filter by on this page.
    pub fn subjects(&self) -> Vec<SharedString> {
        let names: BTreeSet<&str> = match self.page {
            FILES => self.state.files.iter().map(|f| f.subject.as_str()).collect(),
            _ => self.state.items.iter().map(|i| i.subject.as_str()).collect(),
        };
        names.into_iter().map(Into::into).collect()
    }

    fn unfiltered(&self) -> bool {
        self.subject.is_empty() && self.search.trim().is_empty() && !self.show_done
    }

    pub fn next(&self) -> Vec<Next> {
        if !self.unfiltered() {
            return Vec::new();
        }
        self.upcoming()
            .into_iter()
            .filter(|d| d.kind != "cancelled" || self.days_to(d.at) <= 7)
            .take(4)
            .map(|d| {
                let days = self.days_to(d.at).max(0);
                Next {
                    number: days.to_string().into(),
                    unit: ["today", "day", "days"][days.min(2) as usize].into(),
                    title: d.title.clone().into(),
                    meta: format!("{} · {} {}", d.subject, kind(d), when(d)).into(),
                    soon: d.kind != "cancelled" && days <= 1,
                }
            })
            .collect()
    }

    pub fn rows(&self) -> Vec<Row> {
        let entries = self.entries();
        let mut rows = Vec::new();
        for (level, (name, label, hint)) in LEVELS.into_iter().enumerate() {
            let group: Vec<&Entry> = entries.iter().filter(|e| e.level == level).collect();
            if group.is_empty() {
                continue;
            }
            let can_fold = level == 3 && self.unfiltered();
            let folded = can_fold && !self.show_low;
            rows.push(Row {
                key: format!("group-{name}").into(),
                header: format!("{label} ({})", group.len()).into(),
                hint: hint.into(),
                level: level as i32,
                can_finish: !self.show_done && level >= 2,
                can_fold,
                folded,
                id: LOW as i32,
                ..Default::default()
            });
            if !folded {
                rows.extend(group.iter().enumerate().map(|(i, entry)| self.row(entry, edges(i, group.len()))));
            }
        }
        rows
    }

    fn row(&self, entry: &Entry, (first, last): (bool, bool)) -> Row {
        let newest = entry.newest();
        let chat = newest.source == "chat";
        let tags = strings(&newest.tags);
        let links: Vec<Link> = entry
            .all
            .iter()
            .flat_map(|i| i.files.as_array().into_iter().flatten())
            .filter_map(|f| Some((f["name"].as_str()?, f["url"].as_str().filter(|u| u.starts_with("https://"))?)))
            .map(|(name, url)| Link { name: name.into(), url: url.into() })
            .collect();
        let meta = match (chat, entry.all.len()) {
            (true, 1) => String::new(),
            (true, count) => format!("{count} messages"),
            (false, _) if links.is_empty() => format!("{} · {}", newest.place, newest.sender),
            (false, _) => format!("{} · {} · {} attached", newest.place, newest.sender, links.len()),
        };
        let expanded = self.open.contains(&entry.id);
        let body = match (expanded, chat) {
            (false, _) => String::new(),
            (true, false) => newest.body.clone(),
            (true, true) => {
                let stamp = |at| if self.days_to(at) == 0 { clock(at) } else { format!("{}, {}", date(at), clock(at)) };
                entry.all.iter().rev().map(|i| format!("{}\n{}", stamp(i.at), i.body)).collect::<Vec<_>>().join("\n\n")
            }
        };
        Row {
            key: entry.key().into(),
            first,
            last,
            level: entry.level as i32,
            id: entry.id as i32,
            title: if chat { &newest.place } else { &newest.title }.into(),
            time: self.ago(newest.at).into(),
            subject: newest.subject.clone().into(),
            meta: meta.into(),
            tag: if strings(&newest.reasons).iter().any(|r| r.starts_with("daily check")) { "Daily check" } else if tags.contains(&"moodle") { "On Moodle" } else if tags.contains(&"interest") { "Your field" } else { "" }.into(),
            excerpt: one_line(&newest.body, 400).into(),
            body: body.into(),
            why: format!("Why {}: {}", LEVELS[entry.level].1.to_lowercase(), strings(&newest.reasons).join(", ")).into(),
            links: ModelRc::new(VecModel::from(links)),
            expanded,
            done: newest.done,
            ..Default::default()
        }
    }

    pub fn dues(&self) -> Vec<Due> {
        let active = self.upcoming();
        let ids: HashSet<i64> = active.iter().map(|d| d.id).collect();
        let past: Vec<&Deadline> = self.state.deadlines.iter().rev().filter(|d| !ids.contains(&d.id)).collect();
        let row = |d: &Deadline, ahead: bool, (first, last): (bool, bool)| {
            let soon = ahead && d.kind != "cancelled" && self.days_to(d.at) <= 2;
            Due {
                key: format!("due-{}", d.id).into(),
                first,
                last,
                id: d.id as i32,
                level: if !ahead { 3 } else if d.kind == "cancelled" { 2 } else { i32::from(!soon) },
                title: d.title.clone().into(),
                when: when(d).into(),
                subject: d.subject.clone().into(),
                meta: format!("{} · {}", kind(d), match d.source.as_str() { "file" => "found in a document", "user" => "added by you", "check" => "read by the daily check, check the date", _ => "found in a message" }).into(),
                snippet: one_line(&d.snippet, 400).into(),
                open: d.state == "open",
                faded: !ahead,
                soon,
                ..Default::default()
            }
        };
        let mut rows: Vec<Due> = active.iter().enumerate().map(|(i, d)| row(d, true, edges(i, active.len()))).collect();
        if !past.is_empty() {
            rows.push(Due { key: "past".into(), header: "Past week and finished".into(), ..Default::default() });
            rows.extend(past.iter().enumerate().map(|(i, d)| row(d, false, edges(i, past.len()))));
        }
        rows
    }

    pub fn replies(&self) -> Vec<Reply> {
        self.drafts()
            .into_iter()
            .map(|d| {
                let waiting = d.state == "open" && d.send_at.is_some();
                let (note, tone) = match d.send_at {
                    _ if d.state == "failed" => (format!("Not sent: {}", d.note), 2),
                    Some(at) if waiting => (format!("Goes out automatically at {}. Editing stops that.", clock(at)), 1),
                    _ if d.needs_you => (format!("Needs your input. {}", d.note), 1),
                    _ => (d.note.clone(), 0),
                };
                Reply {
                    key: format!("draft-{}", d.id).into(),
                    id: d.id as i32,
                    title: d.title.clone().into(),
                    time: self.ago(d.created_at).into(),
                    incoming: d.incoming.clone().into(),
                    text: self.edits.get(&d.id).unwrap_or(&d.text).into(),
                    note: note.into(),
                    tone,
                    waiting,
                    sending: d.state == "sending" || self.sending.contains(&d.id),
                }
            })
            .collect()
    }

    pub fn chats(&self) -> Vec<ChatRow> {
        let mut chats: Vec<_> = self.state.chats.iter().filter(|c| Self::matches(&self.chat_search, &c.title)).collect();
        chats.sort_by_key(|c| (c.mode != "auto", fold(&c.title)));
        let count = chats.len();
        chats
            .into_iter()
            .enumerate()
            .map(|(i, c)| {
                let (first, last) = edges(i, count);
                let title = if c.title.is_empty() { "(unnamed chat)" } else { &c.title };
                ChatRow {
                    key: c.id.clone().into(),
                    first,
                    last,
                    name: format!("{title}{}", if c.group { " (group)" } else { "" }).into(),
                    mode: MODES.iter().position(|m| *m == c.mode).unwrap_or(0) as i32,
                }
            })
            .collect()
    }

    pub fn sent(&self) -> Vec<SentRow> {
        let sent: Vec<&Draft> = self.state.drafts.iter().filter(|d| matches!(d.state.as_str(), "sent" | "in_client")).collect();
        let state = |d: &Draft| match d.state.as_str() {
            "in_client" => "confirm in Rusty Teams".to_owned(),
            _ if d.automatic => format!("automatic, {}", self.ago(d.sent_at.unwrap_or(d.created_at))),
            _ => self.ago(d.sent_at.unwrap_or(d.created_at)),
        };
        let row = |(i, d): (usize, &&Draft)| {
            let (first, last) = edges(i, sent.len());
            SentRow { key: format!("sent-{}", d.id).into(), first, last, title: d.title.clone().into(), text: d.text.clone().into(), state: state(d).into() }
        };
        sent.iter().enumerate().map(row).collect()
    }

    pub fn files(&self) -> Vec<FileRow> {
        let list: Vec<_> = self
            .state
            .files
            .iter()
            .filter(|f| self.show_skipped || f.state != "skipped")
            .filter(|f| self.subject.is_empty() || f.subject == self.subject)
            .filter(|f| Self::matches(&self.search, &f.path))
            .collect();
        let row = |(i, f): (usize, &&crate::store::File)| {
            let (first, last) = edges(i, list.len());
            let state = match f.state.as_str() {
                "saved" => "Downloaded",
                "updated" => "New version downloaded",
                "have" => "You already have it",
                "failed" => "Failed",
                "skipped" => "Not downloaded",
                other => other,
            };
            let note = if f.note.is_empty() { String::new() } else { format!(": {}", f.note) };
            let modified = chrono::DateTime::parse_from_rfc3339(&f.modified).map_or(String::new(), |t| format!(" · {}", date(t.timestamp())));
            FileRow {
                key: format!("file-{}", f.id).into(),
                first,
                last,
                id: f.id as i32,
                name: f.local.as_ref().unwrap_or(&f.path).rsplit('/').next().unwrap_or_default().into(),
                meta: format!("{} · {state}{note} · {}{modified}", f.subject, size(f.size)).into(),
                local: f.local.is_some(),
                busy: self.downloading.contains(&f.id),
            }
        };
        list.iter().enumerate().map(row).collect()
    }

    /// Rows about the user by subject: tables first, then logs of checks.
    pub fn results(&self) -> Vec<ResultRow> {
        let mut subjects: std::collections::BTreeMap<&str, Vec<&Found>> = Default::default();
        for found in &self.state.results {
            subjects.entry(&found.subject).or_default().push(found);
        }
        let mut rows = Vec::new();
        for (subject, mut group) in subjects {
            group.sort_by_key(|f| if f.own.log.is_empty() { (false, -f.changed_at, "") } else { (true, 0, f.path.as_str()) });
            rows.push(ResultRow { key: format!("results-{subject}").into(), header: subject.into(), ..Default::default() });
            rows.extend(group.iter().enumerate().map(|(i, found)| self.result(found, edges(i, group.len()))));
        }
        rows
    }

    fn result(&self, found: &Found, (first, last): (bool, bool)) -> ResultRow {
        let name = found.path.rsplit('/').next().unwrap_or_default();
        let name = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
        let is_log = !found.own.log.is_empty();
        let result = found.own.cells.first().map_or("", |(_, value)| value);
        let doubt = self.state.doubts.contains(&found.id);
        let fresh = !found.before.is_empty() && self.days_to(found.changed_at) >= -7;
        let mut meta = vec![if is_log { format!("Check {result}") } else { format!("Changed {}", date(found.changed_at)) }];
        meta.extend((!found.own.sheet.is_empty()).then(|| found.own.sheet.clone()));
        meta.extend(found.own.by_name.then(|| "found by your name".to_owned()));
        let cells: Vec<ResultCell> = found
            .own
            .cells
            .iter()
            .filter(|_| !is_log)
            .map(|(label, value)| ResultCell {
                label: label.into(),
                value: value.into(),
                changed: fresh && !found.before.contains(&(label.clone(), value.clone())),
            })
            .collect();
        let letters = |text: &SharedString| text.chars().count() as f32;
        let wide = cells.iter().map(|c| (letters(&c.label) * 7.4).max(letters(&c.value) * 9.2)).fold(0.0, f32::max);
        let toggle = FIRST_RESULT - found.id;
        ResultRow {
            key: format!("result-{}", found.id).into(),
            header: SharedString::new(),
            first,
            last,
            id: toggle as i32,
            file: found.file as i32,
            title: name.into(),
            meta: meta.join(" · ").into(),
            note: if doubt {
                "The check passed, but the table has 0 points for it. Worth asking the teacher.".into()
            } else if is_log {
                found.own.cells.get(1).map_or(SharedString::new(), |(_, why)| why.into())
            } else {
                SharedString::new()
            },
            doubt,
            cell_width: (wide + 18.0).clamp(58.0, 240.0),
            cells: ModelRc::new(VecModel::from(cells)),
            log: if self.open.contains(&toggle) { found.own.log.clone().into() } else { SharedString::new() },
            expanded: self.open.contains(&toggle),
            is_log,
            local: self.state.files.iter().any(|f| f.id == found.file && f.local.is_some()),
        }
    }

    pub fn channels(&self) -> Vec<ChannelRow> {
        let mut rows = Vec::new();
        for team in self.state.channels.chunk_by(|a, b| a.team == b.team) {
            rows.push(ChannelRow {
                key: format!("team-{}", team[0].team).into(),
                header: team[0].team.clone().into(),
                note: if team[0].board {
                    "Faculty board: only official posts and your field are shown.".into()
                } else {
                    format!("Files go to {}", team[0].folder).into()
                },
                ..Default::default()
            });
            rows.extend(team.iter().enumerate().map(|(i, c)| {
                let (first, last) = edges(i, team.len());
                ChannelRow {
                    key: c.id.clone().into(),
                    first,
                    last,
                    name: format!("{}{}", c.channel, if c.hidden { " (hidden in Teams)" } else { "" }).into(),
                    followed: c.followed,
                    ..Default::default()
                }
            }));
        }
        rows
    }

    /// The talk with the assistant: what was said, and below it what came of it.
    pub fn talk(&self) -> Vec<TalkRow> {
        let state = &self.state;
        let known: HashSet<i64> = state.talk.iter().map(|t| t.id).collect();
        let cards = || state.drafts.iter().rev().filter_map(|d| Some((turn_of(d)?, d)));
        // Nothing that waits may get lost with an old turn.
        let mut rows: Vec<TalkRow> = cards()
            .filter(|(turn, d)| !known.contains(turn) && matches!(d.state.as_str(), "proposed" | "failed" | "sending"))
            .map(|(_, d)| self.card(d))
            .collect();
        rows.extend(state.actions.iter().filter(|a| !known.contains(&a.turn) && a.state == "proposed").map(|a| self.action(a)));
        for turn in &state.talk {
            rows.push(TalkRow {
                key: format!("turn-{}", turn.id).into(),
                kind: if turn.who == "me" { MINE } else { ANSWER },
                text: turn.text.clone().into(),
                time: self.ago(turn.at).into(),
                ..Default::default()
            });
            rows.extend(cards().filter(|(id, _)| *id == turn.id).map(|(_, d)| self.card(d)));
            rows.extend(state.actions.iter().filter(|a| a.turn == turn.id).map(|a| self.action(a)));
            rows.extend(state.reminders.iter().filter(|r| r.turn == turn.id).map(|r| self.reminder(r)));
        }
        rows
    }

    fn card(&self, d: &Draft) -> TalkRow {
        let row = TalkRow { key: format!("card-{}", d.id).into(), id: d.id as i32, ..Default::default() };
        let line = |text: String, tone: i32| TalkRow { kind: LINE, text: text.into(), tone, ..row.clone() };
        match d.state.as_str() {
            "sent" => return line(format!("Sent to {}: {}", d.title, d.text), 1),
            "in_client" => return line(format!("Press Send in Rusty Teams, message to {}: {}", d.title, d.text), 1),
            "dismissed" => return line(format!("Discarded, message to {}", d.title), 0),
            _ => {}
        }
        let at = d.send_at.filter(|at| *at > self.state.now);
        let moment = at.map(|at| format!("{}, {}", date(at), clock(at)));
        let (note, tone) = match (&moment, d.state.as_str()) {
            (_, "failed") => (format!("Not sent: {}", d.note), 2),
            (Some(at), "scheduled") => (format!("Goes out on {at}. Editing stops that."), 1),
            (None, _) if d.send_at.is_some() => ("The planned time is over.".into(), 1),
            _ if crate::replies::has_gap(&d.text) => ("Fill in the part in brackets.".into(), 1),
            _ => (String::new(), 0),
        };
        TalkRow {
            kind: CARD,
            title: format!("Message to {}", d.title).into(),
            text: self.edits.get(&d.id).unwrap_or(&d.text).into(),
            note: note.into(),
            tone,
            at: moment.unwrap_or_default().into(),
            waiting: d.state == "scheduled",
            busy: d.state == "sending" || self.sending.contains(&d.id),
            ..row
        }
    }

    fn action(&self, a: &Action) -> TalkRow {
        let file = a.data["file"].as_i64().filter(|_| a.kind == "file");
        let local = file.is_some_and(|id| self.state.files.iter().any(|f| f.id == id && f.local.is_some()));
        let (text, tone) = match a.state.as_str() {
            "failed" if a.note.is_empty() => (format!("Not done: {}", a.label), 2),
            "failed" => (format!("{}. Not done: {}", a.label, a.note), 2),
            "dismissed" => (format!("{}: no", a.label), 0),
            "done" if !a.note.is_empty() => (format!("{}: {}", a.label, a.note), 1),
            "done" => (a.label.clone(), 1),
            _ => (format!("{}?", a.label), 1),
        };
        TalkRow {
            key: format!("action-{}", a.id).into(),
            kind: match (file, a.state.as_str()) {
                (Some(_), _) => FILE,
                (_, "proposed" | "working") => QUESTION,
                _ => LINE,
            },
            id: file.unwrap_or(a.id) as i32,
            text: text.into(),
            tone,
            local,
            busy: a.state == "working" || file.is_some_and(|id| self.downloading.contains(&id)),
            ..Default::default()
        }
    }

    fn reminder(&self, r: &Reminder) -> TalkRow {
        let when = self.reminder_time(r);
        TalkRow {
            key: format!("reminder-{}", r.id).into(),
            kind: LINE,
            text: format!("{when}: {}{}", r.text, if r.state == "done" { " (done)" } else { "" }).into(),
            tone: i32::from(r.state == "open"),
            ..Default::default()
        }
    }

    fn reminder_time(&self, r: &Reminder) -> String {
        r.at.map_or_else(|| format!("On {}", condition(r)), |at| format!("{}, {}", date(at), clock(at)))
    }

    /// Reminders and messages that wait for their time.
    pub fn plans(&self) -> Vec<Plan> {
        let mut plans: Vec<(i64, Plan)> = Vec::new();
        for d in self.state.drafts.iter().filter(|d| d.state == "scheduled") {
            let at = d.send_at.unwrap_or_default();
            let plan = Plan {
                key: format!("card-{}", d.id).into(),
                id: d.id as i32,
                message: true,
                text: format!("To {}: {}", d.title, one_line(&d.text, 160)).into(),
                when: format!("{}, {}", date(at), clock(at)).into(),
                ..Default::default()
            };
            plans.push((at, plan));
        }
        for r in self.state.reminders.iter().filter(|r| r.state == "open") {
            let plan = Plan {
                key: format!("reminder-{}", r.id).into(),
                id: r.id as i32,
                text: r.text.clone().into(),
                when: self.reminder_time(r).into(),
                ..Default::default()
            };
            plans.push((r.at.unwrap_or(i64::MAX), plan));
        }
        plans.sort_by_key(|(at, _)| *at);
        let count = plans.len();
        plans
            .into_iter()
            .enumerate()
            .map(|(i, (_, plan))| {
                let (first, last) = edges(i, count);
                Plan { first, last, ..plan }
            })
            .collect()
    }

    /// How the last daily check went.
    pub fn check(&self) -> (String, bool) {
        let check = &self.state.check;
        if !check.error.is_empty() {
            return (format!("The last check failed: {}", check.error), true);
        }
        let last = check.at.map_or("No check yet.".into(), |at| format!("Last check {}: {}.", self.ago(at), check.summary));
        let next = if check.enabled { format!(" Runs every day at {}.", check.time) } else { " Switched off in the settings.".into() };
        (last + &next, false)
    }

    /// Learned rules, those in use first.
    pub fn rules(&self) -> Vec<RuleRow> {
        // Of those that failed the test only the newest few, to see what was tried.
        let rejected: HashSet<i64> = self.state.rules.iter().filter(|r| r.state == "rejected").take(3).map(|r| r.id).collect();
        let mut rules: Vec<_> = self.state.rules.iter().filter(|r| r.state != "rejected" || rejected.contains(&r.id)).collect();
        rules.sort_by_key(|r| ["on", "off", "dropped", "rejected"].iter().position(|s| *s == r.state));
        let count = rules.len();
        let row = |(i, r): (usize, &crate::store::Rule)| {
            let (first, last) = edges(i, count);
            let mut parts = vec![if r.subject.is_empty() { "Everywhere".to_owned() } else { r.subject.clone() }];
            if !r.sender.is_empty() {
                parts.push(format!("from {}", r.sender));
            }
            parts.push(format!("\u{201c}{}\u{201d}", r.pattern));
            parts.push(if r.no_deadline { "no deadline".into() } else { format!("{:+} points", r.points) });
            parts.push(match r.state.as_str() {
                "rejected" => format!("not used: {}", r.note),
                "dropped" => format!("replaced: {}", r.note),
                _ => format!("applied {} times since {}", r.hits, date(r.created_at)),
            });
            RuleRow {
                key: format!("rule-{}", r.id).into(),
                first,
                last,
                id: r.id as i32,
                title: r.reason.clone().into(),
                meta: parts.join(" · ").into(),
                on: r.state == "on",
                can_switch: matches!(r.state.as_str(), "on" | "off" | "dropped"),
            }
        };
        rules.into_iter().enumerate().map(row).collect()
    }

    pub fn findings(&self) -> Vec<FindingRow> {
        let count = self.state.findings.len();
        let row = |(i, f): (usize, &crate::store::Finding)| {
            let (first, last) = edges(i, count);
            let what = match (f.kind.as_str(), f.wanted.as_str()) {
                ("missing_deadline", _) => "Deadline added".to_owned(),
                ("wrong_deadline", _) => "Probably not a deadline".into(),
                (_, wanted) => {
                    let label = LEVELS.iter().find(|(name, ..)| *name == wanted).map_or(wanted, |(_, label, _)| label);
                    format!("Should be {}", label.to_lowercase())
                }
            };
            let who = if f.source == "user" { "you" } else { "daily check" };
            FindingRow {
                key: format!("finding-{}", f.id).into(),
                first,
                last,
                item: f.item.filter(|id| self.state.items.iter().any(|i| i.id == *id)).unwrap_or(0) as i32,
                title: f.title.clone().into(),
                note: if f.source == "user" { String::new() } else { f.note.clone() }.into(),
                meta: format!("{what} · {who}, {}", self.ago(f.at)).into(),
            }
        };
        self.state.findings.iter().enumerate().map(row).collect()
    }

    /// What the model has used, on one line.
    pub fn usage(&self) -> String {
        let part = |u: &Usage| {
            let tokens = if u.tokens >= 1_000_000 { format!("{:.1}M", u.tokens as f64 / 1e6) } else { format!("{}k", (u.tokens + 500) / 1000) };
            format!("{} model {}, {tokens} tokens", u.calls, if u.calls == 1 { "call" } else { "calls" })
        };
        let month = &self.state.usage_month;
        format!("Today: {}. Last 30 days: {}, ${:.2} at API prices.", part(&self.state.usage_today), part(month), month.cost)
    }

    /// Why the page has no rows, or nothing.
    pub fn empty(&self, rows: usize) -> &'static str {
        match self.page {
            _ if rows > 0 => "",
            INBOX if !self.search.trim().is_empty() || !self.subject.is_empty() => "No message matches this filter.",
            INBOX if self.show_done => "Nothing is marked as done.",
            INBOX => "Nothing needs your attention.",
            DEADLINES => "No upcoming deadlines.",
            FILES => "No files match.",
            RESULTS => "Nothing yet. Tables of results and logs are searched for your student number and your name as soon as they appear in Teams.",
            _ => "",
        }
    }
}

fn clock(at: i64) -> String {
    local(at).format("%H:%M").to_string()
}

fn date(at: i64) -> String {
    let day = local(at);
    let year = if day.year() == chrono::Local::now().year() { "" } else { " %Y" };
    day.format(&format!("%a %-d %b{year}")).to_string()
}

fn when(d: &Deadline) -> String {
    match d {
        _ if d.approximate => format!("week of {}", date(d.at)),
        _ if d.has_time || d.kind == "deadline" => format!("{}, {}", date(d.at), clock(d.at)),
        _ => date(d.at),
    }
}

fn kind(d: &Deadline) -> &'static str {
    match d.kind.as_str() {
        "deadline" => "Due",
        "exam" => "Test or exam",
        "cancelled" => "Cancelled",
        _ => "Event",
    }
}

fn size(bytes: i64) -> String {
    match bytes as f64 {
        b if b >= 1e9 => format!("{:.1} GB", b / 1e9),
        b if b >= 1e6 => format!("{:.1} MB", b / 1e6),
        b => format!("{:.0} kB", (b / 1e3).max(1.0)),
    }
}

fn one_line(text: &str, most: usize) -> String {
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() {
            line.push(' ');
        }
        line += word;
        if line.len() > most {
            break;
        }
    }
    line
}

/// Link that opens the message in Teams.
pub fn teams_url(item: &Item) -> String {
    let encode = |text: &str| {
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"-_.~".contains(&b);
        text.bytes().map(|b| if plain(b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>()
    };
    let message = format!("https://teams.microsoft.com/l/message/{}/{}", encode(&item.conversation), encode(&item.message));
    if item.source == "chat" {
        return format!("{message}?context=%7B%22contextType%22%3A%22chat%22%7D");
    }
    let parent = item.root.as_ref().unwrap_or(&item.message);
    format!("{message}?groupId={}&parentMessageId={}", encode(item.team_id.as_deref().unwrap_or_default()), encode(parent))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use chrono::{Local, TimeZone};

    fn at(day: u32, hour: u32) -> i64 {
        Local.with_ymd_and_hms(2026, 12, day, hour, 0, 0).unwrap().timestamp()
    }

    fn item(id: i64, source: &str, level: &str, at: i64, body: &str) -> Item {
        Item {
            id,
            conversation: if source == "chat" { "19:chat".into() } else { "19:channel".into() },
            message: format!("{id}"),
            root: None,
            source: source.into(),
            subject: if source == "chat" { "Chats".into() } else { "ALG".into() },
            place: if source == "chat" { "Ján".into() } else { "General".into() },
            team_id: Some("team".into()),
            sender: "Učiteľ".into(),
            role: "teacher".into(),
            title: format!("Title {id}"),
            body: body.into(),
            files: serde_json::json!([{"name": "a.pdf", "url": "https://x/a.pdf"}, {"name": "bad", "url": "file:///etc/passwd"}]),
            at,
            edited_at: 0,
            level: level.into(),
            score: 0,
            tags: serde_json::json!([]),
            reasons: serde_json::json!(["mentions you +30"]),
            done: false,
        }
    }

    pub fn sample() -> View {
        let mut view = View::default();
        view.state.now = at(16, 17);
        view.state.items = vec![
            item(4, "chat", "normal", at(16, 16), "druhá"),
            item(3, "channel", "critical", at(16, 12), "Skúška zajtra"),
            item(2, "chat", "high", at(15, 9), "prvá"),
            item(1, "channel", "low", at(9, 9), "Pozvánka"),
        ];
        let draft = |id: i64, state: &str, send_at| Draft {
            id, conversation: "19:chat".into(), title: "Ján".into(), message: "4".into(), reply_to: None, sender: "Ján".into(),
            incoming: "Ides?".into(), text: "ano".into(), note: "asks a question".into(), needs_you: false, state: state.into(),
            created_at: at(16, 16), send_at, sent_at: None, automatic: false,
        };
        view.state.drafts = vec![draft(1, "open", None), draft(2, "open", Some(at(16, 18))), draft(3, "in_client", None)];
        view
    }

    #[test]
    fn a_chat_is_one_entry_with_its_highest_level() {
        let mut view = sample();
        let entries = view.entries();
        assert_eq!(entries.len(), 3);
        assert_eq!((entries[0].id, entries[0].level, entries[0].newest().id), (2, 1, 4));
        assert_eq!(entries[0].ids(), [4, 2]);
        assert_eq!(view.nav()[0].count, 2);

        view.open.insert(2);
        let rows = view.rows();
        let titles: Vec<&str> = rows.iter().map(|r| if r.header.is_empty() { r.title.as_str() } else { r.header.as_str() }).collect();
        assert_eq!(titles, ["Critical (1)", "Title 3", "Important (1)", "Ján", "Low (1)"]);
        assert_eq!(rows[3].body, "Tue 15 Dec, 09:00\nprvá\n\n16:00\ndruhá");
        assert_eq!(slint::Model::row_count(&rows[1].links), 1, "only https links");
    }

    #[test]
    fn search_ignores_diacritics_and_unfolds_low() {
        let mut view = sample();
        view.search = "pozvanka".into();
        assert_eq!(view.rows().iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), ["", "Title 1"]);
        view.search = "nic take".into();
        assert_eq!(view.empty(view.rows().len()), "No message matches this filter.");
    }

    #[test]
    fn times_read_naturally() {
        let view = sample();
        for (time, text) in [(at(16, 17) - 10, "now"), (at(16, 17) - 300, "5 min ago"), (at(16, 8), "08:00"), (at(15, 9), "yesterday 09:00"), (at(9, 9), "Wed 9 Dec")] {
            assert_eq!(view.ago(time), text);
        }
    }

    #[test]
    fn replies_keep_what_the_user_wrote() {
        let mut view = sample();
        view.edits.insert(1, "nie".into());
        let replies = view.replies();
        assert_eq!((replies.len(), replies[0].text.as_str(), replies[1].text.as_str()), (2, "nie", "ano"));
        assert_eq!((replies[0].waiting, replies[1].waiting), (false, true));
        assert!(replies[1].note.contains("18:00"));
        assert_eq!(view.sent()[0].state, "confirm in Rusty Teams");
    }

    #[test]
    fn what_waits_in_the_talk_is_never_lost() {
        let mut view = sample();
        let turn = |id, who: &str| crate::store::Turn { id, who: who.into(), text: format!("turn {id}"), at: at(16, 16) };
        view.state.talk = vec![turn(7, "me"), turn(8, "agent")];
        let base = view.state.drafts[0].clone();
        let card = |id: i64, turn: i64, state: &str, send_at| Draft { id, message: format!("talk-{turn}-0"), state: state.into(), send_at, ..base.clone() };
        view.state.drafts.splice(0..0, [
            card(24, 2, "sent", None), card(23, 2, "proposed", None), card(22, 8, "scheduled", Some(at(17, 8))), card(21, 8, "proposed", Some(at(16, 9))),
        ]);
        let action = |id, turn, state: &str| Action { id, turn, kind: "react".into(), label: "React".into(), data: serde_json::Value::Null, state: state.into(), note: String::new() };
        view.state.actions = vec![action(1, 2, "done"), action(2, 8, "proposed")];
        view.state.reminders = vec![Reminder { id: 5, turn: 8, text: "Kalkulačka".into(), at: Some(at(17, 7)), state: "open".into(), ..Default::default() }];
        let rows = view.talk();
        assert_eq!(rows.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(), ["card-23", "turn-7", "turn-8", "card-21", "card-22", "action-2", "reminder-5"]);
        assert_eq!((rows[3].note.as_str(), rows[3].at.as_str(), rows[3].waiting), ("The planned time is over.", "", false));
        assert_eq!((rows[4].at.as_str(), rows[4].waiting), ("Thu 17 Dec, 08:00", true));
        assert_eq!((rows[5].kind, rows[5].text.as_str()), (QUESTION, "React?"));
        assert_eq!(view.plans().iter().map(|p| p.key.as_str()).collect::<Vec<_>>(), ["reminder-5", "card-22"]);
        assert_eq!(view.nav().iter().find(|n| n.page == ASSISTANT).unwrap().count, 3);
        assert_eq!(view.replies().len(), 2, "cards of the assistant are not mixed with drafts");
    }

    #[test]
    fn teams_links_are_encoded() {
        let view = sample();
        assert_eq!(teams_url(&view.state.items[1]), "https://teams.microsoft.com/l/message/19%3Achannel/3?groupId=team&parentMessageId=3");
        assert!(teams_url(&view.state.items[0]).ends_with("/4?context=%7B%22contextType%22%3A%22chat%22%7D"));
    }
}
