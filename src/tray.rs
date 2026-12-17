//! Status icon in the system tray.

use std::sync::Arc;

use crate::engine::App;
use crate::notify::Target;

pub struct Tray {
    pub app: Arc<App>,
    pub important: usize,
    pub drafts: usize,
    pub next: String,
    pub problem: Option<String>,
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "teams-agent".into()
    }

    fn title(&self) -> String {
        "Teams Agent".into()
    }

    fn icon_name(&self) -> String {
        "teams-agent".into()
    }

    // Always visible: Plasma hides a passive icon, and then the service looks as if it did not start.
    fn status(&self) -> ksni::Status {
        ksni::Status::Active
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let mut lines = vec![format!("{} important, {} replies to review", self.important, self.drafts)];
        if !self.next.is_empty() {
            lines.push(self.next.clone());
        }
        lines.extend(self.problem.clone());
        ksni::ToolTip { title: "Teams Agent".into(), description: lines.join("\n"), ..Default::default() }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        crate::desktop::open_window(&Target::Inbox);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        let open = |label: String, target: Target| {
            StandardItem { label, activate: Box::new(move |_: &mut Self| crate::desktop::open_window(&target)), ..Default::default() }.into()
        };
        vec![
            open(format!("Inbox ({} important)", self.important), Target::Inbox),
            open("Assistant".into(), Target::Assistant),
            open("Deadlines".into(), Target::Deadlines),
            open(format!("Replies ({})", self.drafts), Target::Replies),
            ksni::MenuItem::Separator,
            StandardItem {
                label: "Sync now".into(),
                activate: Box::new(|tray: &mut Self| tray.app.wake.notify_one()),
                ..Default::default()
            }
            .into(),
        ]
    }
}
