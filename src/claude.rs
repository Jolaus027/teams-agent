//! Runs the `claude` CLI once: no tools, no session, and an answer in a fixed format.
//!
//! This is the only place that uses tokens, and every call is counted.

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;

use crate::store::{Call, Store, now};

/// What to ask. `purpose` is "draft" or "assistant".
pub struct Question<'a> {
    pub purpose: &'static str,
    pub model: &'a str,
    pub system: &'a str,
    pub schema: &'a str,
    pub prompt: &'a str,
}

pub async fn ask<T: DeserializeOwned>(store: &Store, question: Question<'_>) -> Result<T> {
    let folder = crate::config::cache_dir().join("empty");
    std::fs::create_dir_all(&folder)?;
    let mut child = tokio::process::Command::new("claude")
        .args(["-p", "--model", question.model, "--tools", "", "--strict-mcp-config", "--setting-sources", ""])
        .args(["--disable-slash-commands", "--no-session-persistence", "--output-format", "json"])
        .args(["--json-schema", question.schema, "--system-prompt", question.system])
        // Writing to the cache costs twice as much as reading once, and these questions are rarely repeated.
        .env("DISABLE_PROMPT_CACHING", "1")
        .current_dir(folder)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("starting the claude CLI")?;
    child.stdin.take().context("no stdin")?.write_all(question.prompt.as_bytes()).await?;
    let output = tokio::time::timeout(std::time::Duration::from_secs(120), child.wait_with_output())
        .await
        .context("the claude CLI took too long")??;
    let value: Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).context("unexpected output of the claude CLI")?;
    // An answer that cannot be used has cost something too.
    store.add_call(&usage(&value, question.purpose))?;
    parse(&value)
}

fn usage(value: &Value, purpose: &str) -> Call {
    let count = |name: &str| value["usage"][name].as_i64().unwrap_or(0);
    Call {
        at: now(),
        purpose: purpose.into(),
        input: count("input_tokens") + count("cache_creation_input_tokens"),
        cached: count("cache_read_input_tokens"),
        output: count("output_tokens"),
        cost: value["total_cost_usd"].as_f64().unwrap_or(0.0),
    }
}

fn parse<T: DeserializeOwned>(value: &Value) -> Result<T> {
    if value["is_error"].as_bool() == Some(true) {
        bail!("claude: {}", value["result"].as_str().unwrap_or("failed"));
    }
    Ok(match &value["structured_output"] {
        Value::Null => serde_json::from_str(value["result"].as_str().unwrap_or_default())?,
        structured => serde_json::from_value(structured.clone())?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cli_output() {
        let value = json!({"is_error": false, "result": "", "structured_output": {"reply": "Ahoj"}, "total_cost_usd": 0.5,
            "usage": {"input_tokens": 2, "cache_creation_input_tokens": 1000, "cache_read_input_tokens": 300, "output_tokens": 40}});
        assert_eq!(parse::<Value>(&value).unwrap()["reply"], "Ahoj");
        let call = usage(&value, "draft");
        assert_eq!((call.input, call.cached, call.output, call.cost), (1002, 300, 40, 0.5));
        assert_eq!(parse::<Value>(&json!({"result": "{\"reply\":\"Ahoj\"}"})).unwrap()["reply"], "Ahoj");
        assert!(parse::<Value>(&json!({"is_error": true, "result": "limit"})).is_err());
    }
}
