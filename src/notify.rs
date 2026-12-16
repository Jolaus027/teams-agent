//! Desktop notifications. A click opens the window at the right place.

use std::sync::OnceLock;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Inbox,
    Item(i64),
    Deadlines,
    Replies,
    Files,
    Channels,
    Assistant,
    Rules,
    Results,
}

impl Target {
    /// Reads what `fragment` wrote. Anything else is the inbox.
    pub fn parse(text: &str) -> Target {
        match text {
            "deadlines" => Target::Deadlines,
            "replies" => Target::Replies,
            "files" => Target::Files,
            "channels" => Target::Channels,
            "assistant" => Target::Assistant,
            "rules" => Target::Rules,
            "results" => Target::Results,
            _ => text.strip_prefix("inbox/").and_then(|id| id.parse().ok()).map_or(Target::Inbox, Target::Item),
        }
    }

    pub fn fragment(&self) -> String {
        match self {
            Target::Inbox => "inbox".into(),
            Target::Item(id) => format!("inbox/{id}"),
            Target::Deadlines => "deadlines".into(),
            Target::Replies => "replies".into(),
            Target::Files => "files".into(),
            Target::Channels => "channels".into(),
            Target::Assistant => "assistant".into(),
            Target::Rules => "rules".into(),
            Target::Results => "results".into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Notice {
    pub title: String,
    pub body: String,
    pub critical: bool,
    pub target: Target,
    /// An automatic reply that a button can stop.
    pub cancel: Option<i64>,
}

/// What the user pressed.
#[derive(Debug)]
pub enum Pressed {
    Open(Target),
    CancelReply(i64),
}

pub struct Notifier {
    /// Off for one-shot commands and tests, which print nothing to the desktop.
    enabled: bool,
    pressed: UnboundedSender<Pressed>,
}

static ICON: &str = "teams-agent";

impl Notifier {
    pub fn new(enabled: bool) -> (Notifier, UnboundedReceiver<Pressed>) {
        let (pressed, receiver) = unbounded_channel();
        (Notifier { enabled, pressed }, receiver)
    }

    pub fn show(&self, notice: Notice) {
        tracing::info!("notify: {}", notice.title);
        if !self.enabled {
            return;
        }
        let pressed = self.pressed.clone();
        // Waiting for a click blocks until the notification is gone.
        std::thread::spawn(move || {
            let mut notification = notify_rust::Notification::new();
            notification
                .appname("Teams Agent")
                .icon(ICON)
                .summary(&notice.title)
                .body(&escape(&notice.body))
                .hint(notify_rust::Hint::DesktopEntry("teams-agent".into()))
                .urgency(if notice.critical { notify_rust::Urgency::Critical } else { notify_rust::Urgency::Normal })
                .action("default", "Open")
                .action("open", if notice.cancel.is_some() { "Review" } else { "Open" });
            if notice.cancel.is_some() {
                notification.action("cancel", "Don't send");
            }
            match notification.show() {
                Ok(handle) => {
                    let answer = OnceLock::new();
                    handle.wait_for_action(|action| {
                        let _ = answer.set(action.to_owned());
                    });
                    let _ = match (answer.get().map(String::as_str), notice.cancel) {
                        (Some("cancel"), Some(id)) => pressed.send(Pressed::CancelReply(id)),
                        (Some("default" | "open"), _) => pressed.send(Pressed::Open(notice.target)),
                        _ => Ok(()),
                    };
                }
                Err(error) => tracing::warn!("notification: {error}"),
            }
        });
    }
}

/// Notification bodies allow markup, message text must not use it.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}
