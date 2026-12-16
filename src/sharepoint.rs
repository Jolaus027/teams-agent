//! Reads team document libraries through the browser that Rusty Teams keeps signed in.
//!
//! One temporary background tab opens a SharePoint page, so the existing sign-in applies, and
//! requests run as same-origin `fetch` calls in it. No token or cookie leaves the browser.

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const CHUNK: u64 = 4 * 1024 * 1024;
const CALL_TIMEOUT: Duration = Duration::from_secs(60);

pub struct Tab {
    http: reqwest::Client,
    base: String,
    host: String,
    id: String,
    socket: Socket,
    next: u64,
}

#[derive(Debug, Clone)]
pub struct RemoteFile {
    /// Server-relative path, the identity of the file.
    pub reference: String,
    /// Path inside the library, for example "Cvičenia/01 Matice.pdf".
    pub path: String,
    pub size: u64,
    pub modified: String,
}

#[derive(Deserialize)]
struct Row {
    #[serde(rename = "FileRef")]
    file_ref: String,
    #[serde(rename = "FSObjType")]
    folder: Value,
    #[serde(rename = "Modified")]
    modified: String,
    #[serde(rename = "File")]
    file: Option<Length>,
}

#[derive(Deserialize)]
struct Length {
    #[serde(rename = "Length")]
    length: Option<Value>,
}

impl Tab {
    pub async fn open(port: u16, host: &str) -> Result<Tab> {
        let base = format!("http://127.0.0.1:{port}");
        let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).no_proxy().build()?;
        let target: Value = http
            .put(format!("{base}/json/new?about:blank"))
            .send()
            .await
            .map_err(|_| anyhow!("the browser of Rusty Teams is not running"))?
            .json()
            .await?;
        let id = target["id"].as_str().context("no tab id")?.to_owned();
        let url = target["webSocketDebuggerUrl"].as_str().context("no debugger url")?;
        let config = WebSocketConfig::default().max_message_size(None).max_frame_size(None);
        let (socket, _) = tokio_tungstenite::connect_async_with_config(url, Some(config), false).await?;
        Ok(Tab { http, base, host: host.to_owned(), id, socket, next: 0 })
    }

    pub async fn close(mut self) {
        let _ = self.http.get(format!("{}/json/close/{}", self.base, self.id)).send().await;
        let _ = self.socket.close(None).await;
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        self.socket.send(Message::text(json!({"id": id, "method": method, "params": params}).to_string())).await?;
        let answer = tokio::time::timeout(CALL_TIMEOUT, async {
            while let Some(message) = self.socket.next().await {
                if let Message::Text(text) = message? {
                    let value: Value = serde_json::from_str(&text)?;
                    if value["id"] == id {
                        return Ok(value);
                    }
                }
            }
            bail!("the browser closed the tab")
        })
        .await
        .map_err(|_| anyhow!("the browser did not answer in time"))??;
        if let Some(error) = answer["error"]["message"].as_str() {
            bail!("browser: {error}");
        }
        Ok(answer["result"].clone())
    }

    async fn eval(&mut self, expression: &str) -> Result<Value> {
        let params = json!({"expression": expression, "awaitPromise": true, "returnByValue": true});
        let result = self.call("Runtime.evaluate", params).await?;
        if let Some(details) = result.get("exceptionDetails") {
            bail!("page script: {}", details["exception"]["description"].as_str().unwrap_or("failed"));
        }
        Ok(result["result"]["value"].clone())
    }

    /// Opens a page and waits until the sign-in redirects end on SharePoint. Returns its path.
    async fn visit(&mut self, path: &str, settled: impl Fn(&str) -> bool) -> Result<String> {
        let url = format!("https://{}{path}", self.host);
        self.call("Page.navigate", json!({"url": url})).await?;
        let mut seen = String::new();
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let Ok(Value::String(now)) = self.eval("location.host + '\\n' + location.pathname + '\\n' + document.readyState").await
            else { continue };
            let mut parts = now.split('\n');
            let (host, path, ready) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            if host == self.host && ready == "complete" && settled(path) {
                return Ok(path.to_owned());
            }
            seen = host.to_owned();
        }
        if seen.starts_with("login.") {
            bail!("SharePoint asks for a sign-in, open Rusty Teams and sign in again");
        }
        bail!("SharePoint did not open (stopped at {seen:?})")
    }

    /// The site of a team, for example "/sites/some-team".
    pub async fn site_of_team(&mut self, team_id: &str) -> Result<String> {
        if !team_id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            bail!("unexpected team id");
        }
        let path = format!("/_layouts/15/groupstatus.aspx?id={team_id}&target=documents");
        let landed = self.visit(&path, |path| site_prefix(path).is_some()).await?;
        site_prefix(&landed).context("no site")
    }

    async fn get_json(&mut self, url: &str) -> Result<Value> {
        let script = format!(
            "(async () => {{ const r = await fetch({}, {{headers: {{accept: 'application/json;odata=nometadata'}}}});
               return {{status: r.status, body: await r.text()}}; }})()",
            json!(url)
        );
        let answer = self.eval(&script).await?;
        let status = answer["status"].as_u64().unwrap_or(0);
        if status != 200 {
            bail!("SharePoint answered {status}");
        }
        Ok(serde_json::from_str(answer["body"].as_str().unwrap_or_default())?)
    }

    /// Opens the site once so its session exists, then returns the library id, its folder and when
    /// anything in it last changed.
    pub async fn library(&mut self, site: &str) -> Result<(String, String, String)> {
        let url = format!(
            "{site}/_api/web/DefaultDocumentLibrary?$select=Id,LastItemModifiedDate,RootFolder/ServerRelativeUrl&$expand=RootFolder"
        );
        let on_host = self.eval("location.host").await.ok().and_then(|v| v.as_str().map(|h| h == self.host)).unwrap_or(false);
        let first = if on_host { self.get_json(&url).await } else { Err(anyhow!("not open")) };
        let library = match first {
            Ok(library) => library,
            Err(_) => {
                self.visit(site, |path| site_prefix(path).is_some()).await?;
                self.get_json(&url).await?
            }
        };
        let text = |value: &Value| value.as_str().map(str::to_owned).context("unexpected library answer");
        Ok((text(&library["Id"])?, text(&library["RootFolder"]["ServerRelativeUrl"])?, text(&library["LastItemModifiedDate"])?))
    }

    pub async fn files(&mut self, site: &str, library: &str, root: &str) -> Result<Vec<RemoteFile>> {
        let mut url = Some(format!(
            "{site}/_api/web/lists(guid'{library}')/items?$select=FileRef,FSObjType,Modified,File/Length&$expand=File&$top=2000"
        ));
        let mut files = Vec::new();
        while let Some(next) = url.take() {
            let page = self.get_json(&next).await?;
            url = page["odata.nextLink"].as_str().map(str::to_owned);
            for row in page["value"].as_array().cloned().unwrap_or_default() {
                let Ok(row) = serde_json::from_value::<Row>(row) else { continue };
                if number(&row.folder) != 0 {
                    continue;
                }
                let path = row.file_ref.strip_prefix(root).unwrap_or(&row.file_ref).trim_start_matches('/');
                files.push(RemoteFile {
                    path: crate::text::nfc(path),
                    size: row.file.and_then(|f| f.length).map_or(0, |v| number(&v)),
                    modified: row.modified,
                    reference: row.file_ref,
                });
            }
        }
        Ok(files)
    }

    pub async fn download(&mut self, site: &str, file: &RemoteFile) -> Result<Vec<u8>> {
        let path = file.reference.replace('\'', "''");
        let mut bytes: Vec<u8> = Vec::with_capacity(file.size as usize);
        loop {
            let from = bytes.len() as u64;
            let script = format!(
                "(async () => {{
                   const url = {site} + \"/_api/web/GetFileByServerRelativePath(decodedurl='\" + encodeURIComponent({path}) + \"')/$value\";
                   const r = await fetch(url, {{headers: {{Range: 'bytes={from}-{to}'}}, cache: 'no-store'}});
                   if (!r.ok) return {{status: r.status}};
                   const b = new Uint8Array(await r.arrayBuffer());
                   let s = '';
                   for (let i = 0; i < b.length; i += 0x8000) s += String.fromCharCode.apply(null, b.subarray(i, i + 0x8000));
                   return {{status: r.status, data: btoa(s)}};
                 }})()",
                site = json!(site),
                path = json!(path),
                to = from + CHUNK - 1,
            );
            let answer = self.eval(&script).await?;
            let status = answer["status"].as_u64().unwrap_or(0);
            let chunk = base64::engine::general_purpose::STANDARD.decode(answer["data"].as_str().unwrap_or_default())?;
            match status {
                200 => {
                    bytes = chunk;
                    break;
                }
                206 => {
                    let short = (chunk.len() as u64) < CHUNK;
                    bytes.extend(chunk);
                    if short || bytes.len() as u64 >= file.size {
                        break;
                    }
                }
                _ => bail!("download answered {status}"),
            }
        }
        if bytes.is_empty() || (file.size > 0 && bytes.len() as u64 != file.size) {
            bail!("incomplete download: {} of {} bytes", bytes.len(), file.size);
        }
        Ok(bytes)
    }
}

fn number(value: &Value) -> u64 {
    value.as_u64().or_else(|| value.as_str()?.parse().ok()).unwrap_or(0)
}

/// "/sites/name" of a SharePoint path.
pub fn site_prefix(path: &str) -> Option<String> {
    let mut parts = path.trim_start_matches('/').split('/');
    let kind = parts.next().filter(|k| *k == "sites" || *k == "teams")?;
    let name = parts.next().filter(|n| !n.is_empty())?;
    Some(format!("/{kind}/{name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_of_a_path() {
        assert_eq!(site_prefix("/sites/a-b/Zdielane dokumenty/x.pdf").as_deref(), Some("/sites/a-b"));
        assert_eq!(site_prefix("/_layouts/15/x.aspx"), None);
        assert_eq!(site_prefix("/sites/"), None);
    }
}
