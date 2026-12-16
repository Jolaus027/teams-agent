//! Read-only view of the local cache that Rusty Teams keeps in SQLite.

use anyhow::{Context, Result};
use chrono::{DateTime, Local, TimeZone};
use rusqlite::{Connection, OpenFlags, params};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;

use crate::text::html_to_text;

pub struct Cache {
    db: Connection,
    pub me: String,
    pub me_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    Channel { team_id: String, team: String, channel: String },
    Chat { title: String, group: bool },
}

#[derive(Debug, Clone)]
pub struct Conversation {
    pub id: String,
    pub place: Place,
    pub muted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Me,
    Teacher,
    Student,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub conversation: Conversation,
    pub id: String,
    pub root: Option<String>,
    pub sender: String,
    pub role: Role,
    pub at: DateTime<Local>,
    pub edited_at: i64,
    pub subject: String,
    pub text: String,
    pub high: bool,
    pub mentions_me: bool,
    pub reacted_by_me: bool,
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Attachment {
    #[serde(default)]
    pub content_type: Option<String>,
    pub name: Option<String>,
    pub url: Option<String>,
    #[serde(default)]
    pub content: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Mention {
    user_id: Option<String>,
    #[serde(default)]
    group: serde_json::Value,
}

/// A channel with what the user did to it in Teams.
#[derive(Debug, Clone)]
pub struct Channel {
    pub id: String,
    pub name: String,
    pub team_id: String,
    pub team: String,
    pub hidden: bool,
    pub team_hidden: bool,
}

#[derive(Debug, Clone)]
pub struct Team {
    pub id: String,
    pub name: String,
}

impl Cache {
    pub fn path() -> PathBuf {
        std::env::var_os("TEAMS_AGENT_CACHE").map(PathBuf::from).unwrap_or_else(|| {
            dirs::data_dir().unwrap_or_default().join("rustyteams/cache.sqlite3")
        })
    }

    pub fn open() -> Result<Cache> {
        let path = Cache::path();
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let db = Connection::open_with_flags(&path, flags)
            .with_context(|| format!("opening the Rusty Teams cache {}", path.display()))?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        let mut cache = Cache { db, me: String::new(), me_name: String::new() };
        cache.me = cache.meta("me_user_id")?.unwrap_or_default();
        cache.me_name = cache.meta("me_display_name")?.unwrap_or_default();
        Ok(cache)
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        let mut query = self.db.prepare("SELECT value FROM meta WHERE key = ?1")?;
        let mut rows = query.query([key])?;
        Ok(rows.next()?.map(|row| row.get(0)).transpose()?)
    }

    /// Access token of the local MCP server. Kept in memory only.
    pub fn mcp_token(&self) -> Result<String> {
        self.meta("agents.token")?.filter(|t| !t.is_empty()).context("MCP was never enabled in Rusty Teams")
    }

    /// Teams the user did not hide. Hidden teams are past semesters.
    pub fn teams(&self) -> Result<Vec<Team>> {
        let mut query = self.db.prepare(
            "SELECT t.id, t.name FROM teams t LEFT JOIN team_layout l ON l.team_id = t.id
             WHERE COALESCE(l.hidden, 0) = 0 ORDER BY l.position",
        )?;
        let rows = query.query_map([], |row| Ok(Team { id: row.get(0)?, name: row.get(1)? }))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Every channel, also of hidden teams.
    pub fn channels(&self) -> Result<Vec<Channel>> {
        let mut query = self.db.prepare(
            "SELECT c.id, c.name, t.id, t.name, COALESCE(h.hidden, 0), COALESCE(l.hidden, 0)
             FROM channels c JOIN teams t ON t.id = c.team_id LEFT JOIN team_layout l ON l.team_id = t.id
             LEFT JOIN channel_layout h ON h.channel_id = c.id ORDER BY l.position, t.name, c.name",
        )?;
        let rows = query.query_map([], |row| {
            Ok(Channel {
                id: row.get(0)?,
                name: row.get(1)?,
                team_id: row.get(2)?,
                team: row.get(3)?,
                hidden: row.get(4)?,
                team_hidden: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// All channels of visible teams, hidden channels included, and all chats.
    pub fn conversations(&self) -> Result<Vec<Conversation>> {
        let mut list = Vec::new();
        let mut query = self.db.prepare(
            "SELECT c.id, c.name, t.id, t.name FROM channels c JOIN teams t ON t.id = c.team_id
             LEFT JOIN team_layout l ON l.team_id = t.id WHERE COALESCE(l.hidden, 0) = 0",
        )?;
        let rows = query.query_map([], |row| {
            Ok(Conversation {
                id: row.get(0)?,
                place: Place::Channel { channel: row.get(1)?, team_id: row.get(2)?, team: row.get(3)? },
                muted: false,
            })
        })?;
        for row in rows {
            list.push(row?);
        }
        let mut query = self.db.prepare("SELECT id, title, member_summary, kind, muted FROM chats")?;
        let rows = query.query_map([], |row| {
            let (title, members): (String, String) = (row.get(1)?, row.get(2)?);
            Ok(Conversation {
                id: row.get(0)?,
                place: Place::Chat {
                    title: if title.trim().is_empty() { members } else { title },
                    group: row.get::<_, String>(3)? != "oneOnOne",
                },
                muted: row.get(4)?,
            })
        })?;
        for row in rows {
            list.push(row?);
        }
        Ok(list)
    }

    fn roles(&self) -> Result<HashMap<String, Role>> {
        #[derive(Deserialize)]
        struct Profile {
            user_id: Option<String>,
            email: Option<String>,
            user_principal_name: Option<String>,
        }
        let profiles: serde_json::Value =
            serde_json::from_str(&self.meta("native_profiles")?.unwrap_or_else(|| "[]".into())).unwrap_or_default();
        let list: Vec<serde_json::Value> = match profiles {
            serde_json::Value::Array(list) => list,
            serde_json::Value::Object(map) => map.into_values().collect(),
            _ => vec![],
        };
        let mut roles = HashMap::new();
        for profile in list.into_iter().filter_map(|v| serde_json::from_value::<Profile>(v).ok()) {
            let address = profile.email.or(profile.user_principal_name).unwrap_or_default().to_lowercase();
            let Some(id) = profile.user_id else { continue };
            if let Some(role) = role_of_address(&address) {
                roles.insert(id, role);
            }
        }
        Ok(roles)
    }

    /// `staff` names students who teach, so their posts count as official.
    pub fn messages(&self, conversations: &[Conversation], since: DateTime<Local>, staff: &[String]) -> Result<Vec<Message>> {
        let roles = self.roles()?;
        let mut all = Vec::new();
        for conversation in conversations {
            let is_channel = matches!(conversation.place, Place::Channel { .. });
            let mut query = self.db.prepare_cached(
                "SELECT message_id, reply_to_id, sender_id, sender_name, created_at, COALESCE(edited_at, 0), body_html,
                        attachments_json, mentions_json, reactions_json, COALESCE(subject, ''), COALESCE(importance, '')
                 FROM messages WHERE conversation_id = ?1 AND created_at >= ?2 AND deleted = 0 ORDER BY created_at",
            )?;
            let mut rows = query.query(params![conversation.id, since.timestamp_millis()])?;
            while let Some(row) = rows.next()? {
                let sender_id: Option<String> = row.get(2)?;
                let sender: Option<String> = row.get(3)?;
                let text = html_to_text(&row.get::<_, String>(6)?);
                let attachments: Vec<Attachment> = serde_json::from_str(&row.get::<_, String>(7)?).unwrap_or_default();
                let mut subject: String = row.get(10)?;
                // Announcement posts carry their headline in a banner card.
                let banner = attachments.iter().find_map(banner_title);
                if subject.trim().is_empty() {
                    subject = banner.unwrap_or_default();
                }
                let attachments: Vec<Attachment> =
                    attachments.into_iter().filter(|a| a.content_type.as_deref() == Some("reference")).collect();
                if sender.is_none() || (text.is_empty() && subject.is_empty() && attachments.is_empty()) {
                    continue;
                }
                let sender = sender.unwrap_or_default();
                // The tenant prefixes every student's display name.
                let (sender, student) = match sender.strip_prefix("STUD - ") {
                    Some(name) => (name.to_owned(), true),
                    None => (sender, false),
                };
                let role = match sender_id.as_deref() {
                    Some(id) if id == self.me => Role::Me,
                    _ if staff.contains(&sender) => Role::Teacher,
                    _ if student => Role::Student,
                    Some(id) => roles.get(id).copied().unwrap_or(Role::Teacher),
                    None => Role::Student,
                };
                let mentions: Vec<Mention> = serde_json::from_str(&row.get::<_, String>(8)?).unwrap_or_default();
                let reactions: String = row.get(9)?;
                all.push(Message {
                    id: row.get(0)?,
                    root: row.get::<_, Option<String>>(1)?.filter(|_| is_channel),
                    sender,
                    role,
                    at: Local.timestamp_millis_opt(row.get(4)?).single().unwrap_or_else(Local::now),
                    edited_at: row.get(5)?,
                    subject: crate::text::nfc(subject.trim()),
                    text,
                    high: row.get::<_, String>(11)? == "high",
                    mentions_me: mentions.iter().any(|m| {
                        m.user_id.as_deref() == Some(&self.me) && !matches!(m.group, serde_json::Value::Bool(true))
                    }),
                    reacted_by_me: !self.me.is_empty() && reactions.contains(&self.me),
                    attachments,
                    conversation: conversation.clone(),
                });
            }
        }
        Ok(all)
    }
}

fn role_of_address(address: &str) -> Option<Role> {
    let domain = address.rsplit_once('@')?.1;
    if domain.starts_with("stud.") {
        Some(Role::Student)
    } else if domain == "uniza.sk" || domain.ends_with(".uniza.sk") {
        Some(Role::Teacher)
    } else {
        None
    }
}

fn banner_title(attachment: &Attachment) -> Option<String> {
    let content = attachment.content.as_ref()?;
    let card: serde_json::Value = match content {
        serde_json::Value::String(text) => serde_json::from_str(text).ok()?,
        other => other.clone(),
    };
    card["title"].as_str().filter(|_| card["cardImageType"].is_string()).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_come_from_the_mail_domain() {
        assert_eq!(role_of_address("a.b@fri.uniza.sk"), Some(Role::Teacher));
        assert_eq!(role_of_address("x1@stud.uniza.sk"), Some(Role::Student));
        assert_eq!(role_of_address("x@eviluniza.sk"), None);
    }
}
