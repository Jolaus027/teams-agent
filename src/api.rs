//! What the window asks of the service: one JSON line each way over a socket only the user can open.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

use crate::cache::{Cache, Place};
use crate::config::{private_dir, runtime_dir};
use crate::engine::{App, ChannelRow, Status};
use crate::store::{Action, Finding, Rule, Deadline, Draft, File, Found, Item, Reminder, Turn, Usage, now};

const LARGEST_REQUEST: u64 = 1 << 20;
/// Longer than the service may take to send a reply or to download a file.
const PATIENCE: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Request {
    State,
    Sync,
    Items { ids: Vec<i64>, done: bool },
    Deadline { id: i64, state: String },
    Send { id: i64, text: String },
    Dismiss { id: i64 },
    Hold { id: i64 },
    Download { id: i64 },
    Mode { conversation: String, mode: String },
    Follow { channel: String, follow: bool },
    Pause { paused: bool },
    Ask { text: String },
    ForgetTalk,
    Schedule { id: i64, text: String },
    CancelReminder { id: i64 },
    Confirm { id: i64, yes: bool },
    Rate { id: i64, up: bool },
    Rule { id: i64, on: bool },
    Check,
}

/// The last daily check.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Check {
    pub enabled: bool,
    pub time: String,
    pub at: Option<i64>,
    pub summary: String,
    pub error: String,
}

/// Everything the window shows.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub now: i64,
    pub status: Status,
    pub paused: bool,
    pub auto_delay_minutes: i64,
    pub auto_daily_limit: i64,
    pub remind_after_hours: i64,
    pub root: PathBuf,
    pub items: Vec<Item>,
    pub deadlines: Vec<Deadline>,
    pub drafts: Vec<Draft>,
    pub files: Vec<File>,
    pub chats: Vec<Chat>,
    pub channels: Vec<ChannelRow>,
    pub talk: Vec<Turn>,
    pub reminders: Vec<Reminder>,
    pub actions: Vec<Action>,
    pub rules: Vec<Rule>,
    pub findings: Vec<Finding>,
    #[serde(default)]
    pub results: Vec<Found>,
    /// Ids of results where the check passed, but the table has no points.
    #[serde(default)]
    pub doubts: Vec<i64>,
    pub check: Check,
    pub usage_today: Usage,
    pub usage_month: Usage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chat {
    pub id: String,
    pub title: String,
    pub group: bool,
    pub mode: String,
}

fn socket() -> PathBuf {
    runtime_dir().join("service.sock")
}

pub async fn serve(app: Arc<App>) -> Result<()> {
    private_dir(&runtime_dir())?;
    // Only the process that holds the lock gets here, so an existing socket is a leftover.
    let _ = std::fs::remove_file(socket());
    let listener = tokio::net::UnixListener::bind(socket()).context("opening the socket for the window")?;
    loop {
        let (stream, _) = listener.accept().await?;
        let app = app.clone();
        tokio::spawn(async move {
            let (reader, mut writer) = stream.into_split();
            let mut line = String::new();
            let mut reader = tokio::io::BufReader::new(reader.take(LARGEST_REQUEST));
            if reader.read_line(&mut line).await.is_err() {
                return;
            }
            let answer = match serde_json::from_str(&line) {
                Ok(request) => handle(&app, request).await,
                Err(error) => Err(anyhow!("bad request: {error}")),
            };
            let answer = match answer {
                Ok(value) => serde_json::json!({"ok": value}),
                Err(error) => serde_json::json!({"error": format!("{error:#}")}),
            };
            let _ = writer.write_all(format!("{answer}\n").as_bytes()).await;
        });
    }
}

async fn handle(app: &Arc<App>, request: Request) -> Result<Value> {
    match request {
        Request::State => return Ok(serde_json::to_value(snapshot(app)?)?),
        Request::Sync => app.wake.notify_one(),
        Request::Items { ids, done } => {
            for id in ids {
                app.store.set_done(id, done)?;
            }
        }
        Request::Deadline { id, state } => {
            if !matches!(state.as_str(), "open" | "done" | "dismissed") {
                bail!("unknown state");
            }
            app.judge_deadline(id, &state)?;
        }
        Request::Send { id, text } => return Ok(app.send(id, &text, false).await?.into()),
        Request::Dismiss { id } => app.store.dismiss(id)?,
        Request::Hold { id } => {
            app.store.cancel_automatic(id)?;
            app.store.unschedule(id)?;
        }
        Request::Ask { text } => app.ask(&text)?,
        Request::ForgetTalk => app.store.forget_talk()?,
        Request::Schedule { id, text } => {
            let text = crate::text::plain(&text);
            if text.is_empty() || crate::replies::has_gap(&text) {
                bail!("fill in the part in brackets first");
            }
            if !app.store.schedule(id, &text)? {
                bail!("the time is over or the message was already handled");
            }
        }
        Request::Confirm { id, yes } => app.confirm(id, yes).await?,
        Request::Rate { id, up } => return Ok(app.rate(id, up)?.into()),
        Request::Rule { id, on } => app.switch_rule(id, on)?,
        Request::Check => {
            let app = app.clone();
            tokio::spawn(async move {
                if let Err(error) = app.check().await {
                    tracing::warn!("daily check: {error:#}");
                }
            });
        }
        Request::CancelReminder { id } => {
            app.store.close_reminder(id, "cancelled")?;
        }
        Request::Download { id } => return Ok(app.download_now(id).await?.into()),
        Request::Mode { conversation, mode } => {
            if !matches!(mode.as_str(), "off" | "ask" | "auto") {
                bail!("unknown mode");
            }
            let chats = Cache::open()?.conversations()?;
            if !chats.iter().any(|c| c.id == conversation && matches!(c.place, Place::Chat { .. })) {
                bail!("unknown chat");
            }
            app.store.set_mode(&conversation, &mode)?;
        }
        Request::Follow { channel, follow } => {
            if !Cache::open()?.channels()?.iter().any(|c| c.id == channel) {
                bail!("unknown channel");
            }
            app.store.set_channel_rule(&channel, follow)?;
            app.wake.notify_one();
        }
        Request::Pause { paused } => app.store.set_meta("replies_paused", if paused { "1" } else { "0" })?,
    }
    Ok(Value::Null)
}

fn snapshot(app: &App) -> Result<Snapshot> {
    let chats = Cache::open()
        .and_then(|cache| cache.conversations())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| match c.place {
            Place::Chat { title, group } => {
                Some(Chat { title: title.trim_start_matches("STUD - ").to_owned(), group, mode: app.store.mode(&c.id), id: c.id })
            }
            Place::Channel { .. } => None,
        })
        .collect();
    let results = app.results()?;
    Ok(Snapshot {
        doubts: results.iter().filter(|r| app.missing_points(r, &results)).map(|r| r.id).collect(),
        results,
        now: now(),
        status: app.status(),
        paused: app.paused(),
        auto_delay_minutes: app.config.replies.auto_delay_minutes.into(),
        auto_daily_limit: app.config.replies.auto_daily_limit.into(),
        remind_after_hours: app.config.replies.remind_after_hours.into(),
        root: app.config.root(),
        items: app.inbox(45)?,
        deadlines: app.store.deadlines(now() - 7 * 86400)?,
        drafts: app.store.drafts(&["open", "sending", "failed", "in_client", "sent", "proposed", "scheduled"], 80)?,
        files: app.store.files(500)?,
        chats,
        channels: app.channel_list().unwrap_or_default(),
        talk: app.store.talk(60)?,
        reminders: app.store.reminders(&["open", "done"])?,
        actions: app.store.actions()?,
        rules: app.store.rules()?,
        findings: app.store.findings(false, 30)?,
        check: Check {
            enabled: app.config.review.enabled,
            time: app.config.review.at.format("%H:%M").to_string(),
            at: app.store.meta("checked_at").and_then(|at| at.parse().ok()),
            summary: app.store.meta("check_summary").unwrap_or_default(),
            error: app.store.meta("check_error").unwrap_or_default(),
        },
        usage_today: app.store.usage_since(crate::engine::midnight())?,
        usage_month: app.store.usage_since(now() - 30 * 86400)?,
    })
}

/// Asks the service from another process. Blocks.
pub fn call(request: &Request) -> Result<Value> {
    let mut stream = std::os::unix::net::UnixStream::connect(socket()).context("the service is not running")?;
    stream.set_read_timeout(Some(PATIENCE))?;
    stream.write_all(format!("{}\n", serde_json::to_string(request)?).as_bytes())?;
    let mut line = String::new();
    std::io::BufReader::new(stream.take(256 << 20)).read_line(&mut line)?;
    let mut answer: Value = serde_json::from_str(&line).context("the service stopped answering")?;
    match answer["error"].as_str() {
        Some(error) => bail!("{error}"),
        None => Ok(answer["ok"].take()),
    }
}

pub fn state() -> Result<Snapshot> {
    Ok(serde_json::from_value(call(&Request::State)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_survive_the_wire() {
        let line = serde_json::to_string(&Request::Follow { channel: "19:a".into(), follow: false }).unwrap();
        assert_eq!(line, r#"{"do":"follow","channel":"19:a","follow":false}"#);
        assert!(matches!(serde_json::from_str(&line), Ok(Request::Follow { follow: false, .. })));
        assert!(serde_json::from_str::<Request>(r#"{"do":"shell"}"#).is_err());
    }
}
