//! Minimal MCP client for the local server of Rusty Teams.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::Mutex;

use crate::cache::Cache;

pub struct Mcp {
    url: String,
    http: reqwest::Client,
    session: Mutex<Option<Session>>,
}

#[derive(Clone)]
struct Session {
    id: Option<String>,
    token: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Sent {
    /// Rusty Teams sends it now.
    Sending,
    /// Rusty Teams shows a draft card and waits for the user.
    WaitsInClient,
}

impl Mcp {
    pub fn new(url: &str) -> Mcp {
        let http = reqwest::Client::builder().timeout(Duration::from_secs(45)).no_proxy().build().expect("http client");
        Mcp { url: url.to_owned(), http, session: Mutex::new(None) }
    }

    async fn post(&self, session: &Session, body: Value) -> Result<(reqwest::StatusCode, Option<String>, String)> {
        let mut request = self
            .http
            .post(&self.url)
            .bearer_auth(&session.token)
            .header("accept", "application/json, text/event-stream")
            .json(&body);
        if let Some(id) = &session.id {
            request = request.header("mcp-session-id", id).header("mcp-protocol-version", "2025-06-18");
        }
        let response = request.send().await.map_err(|error| {
            if error.is_connect() { anyhow!("Rusty Teams is not running or its MCP server is off") } else { anyhow!(error.without_url()) }
        })?;
        let status = response.status();
        let id = response.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()).map(str::to_owned);
        Ok((status, id, response.text().await?))
    }

    async fn connect(&self) -> Result<Session> {
        let token = Cache::open()?.mcp_token()?;
        let mut session = Session { id: None, token };
        let hello = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "teams-agent", "version": env!("CARGO_PKG_VERSION")}}});
        let (status, id, _) = self.post(&session, hello).await?;
        if !status.is_success() {
            bail!("the MCP server of Rusty Teams answered {status}");
        }
        session.id = id;
        self.post(&session, json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await?;
        Ok(session)
    }

    /// Never repeats a call that may have reached the server: `write_message` must not run twice.
    pub async fn call(&self, tool: &str, arguments: Value) -> Result<Value> {
        let mut guard = self.session.lock().await;
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": arguments}});
        let mut fresh = false;
        let text = loop {
            let session = match guard.clone() {
                Some(session) => session,
                None => {
                    fresh = true;
                    guard.insert(self.connect().await?).clone()
                }
            };
            let (status, _, text) = match self.post(&session, body.clone()).await {
                Ok(answer) => answer,
                Err(error) => {
                    *guard = None;
                    return Err(error);
                }
            };
            if status.is_success() {
                break text;
            }
            *guard = None;
            // The server restarted and rejected the old session before running anything.
            let rejected = matches!(status.as_u16(), 401 | 404 | 422);
            if fresh || !rejected {
                bail!("the MCP server of Rusty Teams answered {status}");
            }
        };
        let answer = parse_answer(&text)?;
        if let Some(message) = answer["error"]["message"].as_str() {
            bail!("{message}");
        }
        let content = answer["result"]["content"][0]["text"].as_str().unwrap_or_default();
        if answer["result"]["isError"].as_bool() == Some(true) {
            bail!("{content}");
        }
        Ok(serde_json::from_str(content).unwrap_or_else(|_| Value::String(content.to_owned())))
    }

    /// Makes Rusty Teams fetch conversations whose cache is stale. Returns how many channels and
    /// chats the user allowed for agents.
    pub async fn refresh(&self, since: chrono::DateTime<chrono::Local>) -> Result<(usize, usize)> {
        let count = |value: &Value| {
            value.as_array().or_else(|| value.as_object()?.values().find_map(Value::as_array)).map_or(0, Vec::len)
        };
        let channels = count(&self.call("list_channels", json!({})).await?);
        let chats = count(&self.call("list_chats", json!({})).await?);
        if channels + chats > 0 {
            let since = since.with_timezone(&chrono::Utc).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            self.call("recent_messages", json!({"since": since, "limit": 1})).await?;
        }
        Ok((channels, chats))
    }

    pub async fn send(&self, conversation: &str, text: &str, reply_to: Option<&str>) -> Result<Sent> {
        let mut arguments = json!({"conversation_id": conversation, "text": text, "agent": "Teams Agent"});
        if let Some(id) = reply_to {
            arguments["reply_to_message_id"] = json!(id);
        }
        self.propose("write_message", arguments).await
    }

    pub async fn react(&self, conversation: &str, message: &str, emoji: &str) -> Result<Sent> {
        let arguments = json!({"conversation_id": conversation, "message_id": message, "emoji": emoji, "agent": "Teams Agent"});
        self.propose("add_reaction", arguments).await
    }

    async fn propose(&self, tool: &str, arguments: Value) -> Result<Sent> {
        match self.call(tool, arguments).await?["state"].as_str() {
            Some("sending") => Ok(Sent::Sending),
            Some("pending") => Ok(Sent::WaitsInClient),
            _ => bail!("unexpected answer from Rusty Teams"),
        }
    }
}

/// The last JSON message of a plain JSON or an event stream answer.
fn parse_answer(text: &str) -> Result<Value> {
    if let Ok(value) = serde_json::from_str(text) {
        return Ok(value);
    }
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.strip_prefix("data:")?.trim()).ok())
        .rfind(|value| value.get("result").is_some() || value.get("error").is_some())
        .context("the MCP server sent no answer")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_in_both_formats() {
        let stream = "data:\nid: 0\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"x\":1}}\n\n";
        assert_eq!(parse_answer(stream).unwrap()["result"]["x"], 1);
        assert_eq!(parse_answer("{\"result\":{\"x\":2}}").unwrap()["result"]["x"], 2);
        assert!(parse_answer("data: nope").is_err());
    }
}
