//! The window, a process of its own: `teams-agent open`. Closing it frees everything, the service goes on.

mod view;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use slint::{ComponentHandle, Global, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::HashSet;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

use crate::api::{self, Request, Snapshot};
use crate::config::{private_dir, runtime_dir};
use crate::desktop;
use crate::notify::Target;
use view::{ASSISTANT, CHANNELS, DEADLINES, FILES, INBOX, LOW, MODES, REPLIES, RESULTS, RULES, View};

slint::include_modules!();

const TOAST: Duration = Duration::from_secs(6);

/// What a second start tells the window that is already open.
#[derive(Serialize, Deserialize)]
struct Visit {
    at: String,
    /// Wayland lets a window come to the front only with the token of the click that asked for it.
    token: Option<String>,
}

struct Models {
    nav: Rc<VecModel<Nav>>,
    subjects: Rc<VecModel<SharedString>>,
    next: Rc<VecModel<Next>>,
    rows: Rc<VecModel<Row>>,
    dues: Rc<VecModel<Due>>,
    replies: Rc<VecModel<Reply>>,
    chats: Rc<VecModel<ChatRow>>,
    sent: Rc<VecModel<SentRow>>,
    files: Rc<VecModel<FileRow>>,
    channels: Rc<VecModel<ChannelRow>>,
    talk: Rc<VecModel<TalkRow>>,
    plans: Rc<VecModel<Plan>>,
    rules: Rc<VecModel<RuleRow>>,
    findings: Rc<VecModel<FindingRow>>,
    results: Rc<VecModel<ResultRow>>,
}

struct Window {
    ui: MainWindow,
    view: RefCell<View>,
    models: Models,
    /// Where to go once the first state arrives.
    pending: RefCell<Option<Target>>,
    poll: Sender<()>,
    toast: slint::Timer,
}

thread_local! {
    static WINDOW: RefCell<Option<Rc<Window>>> = const { RefCell::new(None) };
}

/// Runs on the thread of the window, from any thread.
fn on_window(action: impl FnOnce(&Rc<Window>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || with_window(action));
}

fn with_window(action: impl FnOnce(&Rc<Window>)) {
    if let Some(window) = WINDOW.with_borrow(Clone::clone) {
        action(&window);
    }
}

pub fn run(target: Target) -> Result<()> {
    private_dir(&runtime_dir())?;
    let socket = runtime_dir().join("window.sock");
    let visit = Visit { at: target.fragment(), token: std::env::var("XDG_ACTIVATION_TOKEN").ok() };
    if hand_over(&socket, &visit).is_ok() {
        return Ok(());
    }
    prefer_colour_emoji();
    // No GPU context: little memory, and fast enough for lists.
    slint::BackendSelector::new().backend_name("winit".into()).renderer_name("software".into()).select()?;
    // Matches teams-agent.desktop, for the name and icon in the task bar.
    slint::set_xdg_app_id("teams-agent")?;
    let (poll, polled) = channel();
    let window = Window::new(poll, target)?;
    window.ui.window().on_close_requested(|| {
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::HideWindow
    });
    window.ui.show()?;
    WINDOW.set(Some(window));
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).context("opening the socket of the window")?;
    std::thread::spawn(move || listen(listener));
    std::thread::spawn(move || poll_service(polled));
    slint::run_event_loop_until_quit()?;
    let _ = std::fs::remove_file(&socket);
    Ok(())
}

/// Without a hint Slint takes emoji from any font that has the character, in black and white.
/// The hint replaces the fallback fonts, so it needs the font that `app.slint` asks for by name.
fn prefer_colour_emoji() {
    let find = |family: &str| {
        let output = std::process::Command::new("fc-match").args(["-f", "%{file}", family]).output().ok()?;
        String::from_utf8(output.stdout).ok().filter(|path| !path.is_empty())
    };
    if let (Some(_), Some(emoji)) = (find("Noto Sans").filter(|path| path.contains("NotoSans")), find("emoji")) {
        // SAFETY: called before any other thread is started.
        unsafe { std::env::set_var("SLINT_FONT_PATH", emoji) };
    }
}

fn hand_over(socket: &PathBuf, visit: &Visit) -> Result<()> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    stream.write_all(&serde_json::to_vec(visit)?)?;
    Ok(())
}

fn listen(listener: UnixListener) {
    for stream in listener.incoming().flatten() {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
        let mut text = String::new();
        if stream.take(64 << 10).read_to_string(&mut text).is_err() {
            continue;
        }
        if let Ok(visit) = serde_json::from_str::<Visit>(&text) {
            on_window(move |window| window.come_forward(visit));
        }
    }
}

/// Asks for the state every 10 seconds, and quickly after a change or during a sync.
fn poll_service(poll: Receiver<()>) {
    let mut quick = 0;
    loop {
        let state = api::state();
        let wait = match &state {
            Ok(state) if state.status.syncing || state.status.thinking || state.status.checking || quick > 0 => 700,
            Ok(_) => 10_000,
            Err(_) => 2_000,
        };
        quick = (quick - 1).max(0);
        on_window(move |window| window.receive(state));
        match poll.recv_timeout(Duration::from_millis(wait)) {
            Ok(()) => quick = 3,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        while poll.try_recv().is_ok() {}
    }
}

impl Window {
    fn new(poll: Sender<()>, target: Target) -> Result<Rc<Window>> {
        let ui = MainWindow::new()?;
        let models = Models {
            nav: Rc::default(),
            subjects: Rc::default(),
            next: Rc::default(),
            rows: Rc::default(),
            dues: Rc::default(),
            replies: Rc::default(),
            chats: Rc::default(),
            sent: Rc::default(),
            files: Rc::default(),
            channels: Rc::default(),
            talk: Rc::default(),
            plans: Rc::default(),
            rules: Rc::default(),
            findings: Rc::default(),
            results: Rc::default(),
        };
        let bridge = Bridge::get(&ui);
        bridge.set_nav(models.nav.clone().into());
        bridge.set_subjects(models.subjects.clone().into());
        bridge.set_next(models.next.clone().into());
        bridge.set_rows(models.rows.clone().into());
        bridge.set_dues(models.dues.clone().into());
        bridge.set_replies(models.replies.clone().into());
        bridge.set_chats(models.chats.clone().into());
        bridge.set_sent(models.sent.clone().into());
        bridge.set_files(models.files.clone().into());
        bridge.set_channels(models.channels.clone().into());
        bridge.set_talk(models.talk.clone().into());
        bridge.set_plans(models.plans.clone().into());
        bridge.set_rules(models.rules.clone().into());
        bridge.set_findings(models.findings.clone().into());
        bridge.set_results(models.results.clone().into());
        let window = Rc::new(Window {
            ui: ui.clone_strong(),
            view: RefCell::default(),
            models,
            pending: RefCell::new(Some(target)),
            poll,
            toast: slint::Timer::default(),
        });
        window.connect();
        window.draw();
        Ok(window)
    }

    fn bridge(&self) -> Bridge<'_> {
        Bridge::get(&self.ui)
    }

    fn connect(self: &Rc<Self>) {
        let bridge = self.bridge();
        // Every callback gets the window, unless it is gone.
        macro_rules! on {
            ($setter:ident, |$window:ident $(, $argument:ident)*| $body:expr) => {{
                let weak = Rc::downgrade(self);
                bridge.$setter(move |$($argument),*| {
                    if let Some($window) = weak.upgrade() {
                        $body;
                    }
                });
            }};
        }
        on!(on_go, |window, page| window.go(page));
        on!(on_sync, |window| window.act(Request::Sync, |window, _| window.say("Syncing messages and files")));
        on!(on_start_service, |window| window.start_service());
        on!(on_filter, |window| {
            {
                let mut view = window.view.borrow_mut();
                view.search = window.bridge().get_search().into();
                view.chat_search = window.bridge().get_chat_search().into();
            }
            window.draw()
        });
        on!(on_pick_subject, |window, name| window.change(|view| view.subject = if view.subject == name.as_str() { String::new() } else { name.into() }));
        on!(on_toggle_done, |window| window.change(|view| view.show_done = !view.show_done));
        on!(on_toggle_skipped, |window| window.change(|view| view.show_skipped = !view.show_skipped));
        on!(on_toggle, |window, id| window.change(|view| {
            let id = i64::from(id);
            if id == LOW {
                view.show_low = !view.show_low;
            } else if !view.open.remove(&id) {
                view.open.insert(id);
            }
        }));
        on!(on_finish, |window, id| {
            let request = window.view.borrow().entries().iter().find(|e| e.id == i64::from(id)).map(|e| Request::Items { ids: e.ids(), done: !e.newest().done });
            if let Some(request) = request {
                window.act(request, |_, _| ())
            }
        });
        on!(on_finish_group, |window, level| {
            let ids = window.view.borrow().entries().iter().filter(|e| e.level as i32 == level).flat_map(|e| e.ids()).collect();
            window.act(Request::Items { ids, done: true }, |_, _| ())
        });
        on!(on_open_teams, |window, id| {
            let url = window.view.borrow().entries().iter().find(|e| e.id == i64::from(id)).map(|e| view::teams_url(e.newest()));
            url.into_iter().for_each(|url| window.check(desktop::open_url(&url)))
        });
        on!(on_open_link, |window, url| window.check(desktop::open_url(&url)));
        on!(on_deadline, |window, id, state| window.act(Request::Deadline { id: id.into(), state: state.into() }, |_, _| ()));
        on!(on_edited, |window, id, text| {
            window.view.borrow_mut().edits.insert(id.into(), text.into());
        });
        on!(on_send, |window, id, text| window.send(id.into(), text.into()));
        on!(on_hold, |window, id| window.act(Request::Hold { id: id.into() }, |_, _| ()));
        on!(on_discard, |window, id| window.act(Request::Dismiss { id: id.into() }, |_, _| ()));
        on!(on_rate, |window, id, up| {
            let item = window.view.borrow().entries().iter().find(|e| e.id == i64::from(id)).map(|e| e.newest().id);
            if let Some(id) = item {
                window.act(Request::Rate { id, up }, |window, level| {
                    window.say(&format!("Set to {}. The rules learn from it at the next daily check.", level.as_str().unwrap_or_default()))
                })
            }
        });
        on!(on_switch_rule, |window, id, on| window.act(Request::Rule { id: id.into(), on }, |_, _| ()));
        on!(on_check, |window| window.act(Request::Check, |window, _| window.change(|view| view.state.status.checking = true)));
        on!(on_show_item, |window, id| window.show(&Target::Item(id.into())));
        on!(on_schedule, |window, id, text| window.schedule(id.into(), text.into()));
        on!(on_ask, |window, text| window.question(text.into()));
        on!(on_forget_talk, |window| window.act(Request::ForgetTalk, |_, _| ()));
        on!(on_confirm, |window, id, yes| window.act(Request::Confirm { id: id.into(), yes }, |_, _| ()));
        on!(on_cancel_plan, |window, id, message| {
            let id = id.into();
            window.act(if message { Request::Dismiss { id } } else { Request::CancelReminder { id } }, |_, _| ())
        });
        on!(on_set_mode, |window, chat, mode| {
            let mode = MODES[(mode as usize).min(MODES.len() - 1)].into();
            window.act(Request::Mode { conversation: chat.into(), mode }, |_, _| ())
        });
        on!(on_toggle_paused, |window| {
            let paused = !window.view.borrow().state.paused;
            window.act(Request::Pause { paused }, |_, _| ())
        });
        on!(on_open_file, |window, id| window.open_file(id.into(), false));
        on!(on_open_folder, |window, id| window.open_file(id.into(), true));
        on!(on_download, |window, id| window.download(id.into()));
        on!(on_follow, |window, channel, follow| window.act(Request::Follow { channel: channel.into(), follow }, |_, _| ()));
    }

    /// Asks the service without blocking the window, then refreshes it.
    fn act(&self, request: Request, then: impl FnOnce(&Rc<Window>, Value) + Send + 'static) {
        self.ask(request, |window, answer| match answer {
            Ok(value) => then(window, value),
            Err(error) => window.say(&format!("{error:#}")),
        });
    }

    fn ask(&self, request: Request, then: impl FnOnce(&Rc<Window>, Result<Value>) + Send + 'static) {
        std::thread::spawn(move || {
            let answer = api::call(&request);
            on_window(move |window| {
                then(window, answer);
                let _ = window.poll.send(());
            });
        });
    }

    fn send(&self, id: i64, text: String) {
        self.change(|view| {
            view.edits.insert(id, text.clone());
            view.sending.insert(id);
        });
        self.ask(Request::Send { id, text }, move |window, answer| {
            let title = {
                let mut view = window.view.borrow_mut();
                view.sending.remove(&id);
                if answer.is_ok() {
                    view.edits.remove(&id);
                }
                view.state.drafts.iter().find(|d| d.id == id).map(|d| d.title.clone()).unwrap_or_default()
            };
            window.draw();
            window.say(&match answer {
                Ok(state) if state == "sent" => format!("Sent to {title}"),
                Ok(_) => "Rusty Teams shows the reply as a card, press Send there".into(),
                Err(error) => format!("Not sent: {error:#}"),
            });
        });
    }

    /// Confirms a message for the time it was planned for.
    fn schedule(&self, id: i64, text: String) {
        self.change(|view| {
            view.edits.insert(id, text.clone());
        });
        self.act(Request::Schedule { id, text }, move |window, _| {
            window.view.borrow_mut().edits.remove(&id);
        });
    }

    fn question(&self, text: String) {
        if text.trim().is_empty() || self.view.borrow().state.status.thinking {
            return;
        }
        self.act(Request::Ask { text }, |window, _| {
            window.bridge().set_question(SharedString::new());
            window.change(|view| view.state.status.thinking = true);
        });
    }

    fn download(&self, id: i64) {
        self.change(|view| {
            view.downloading.insert(id);
        });
        self.ask(Request::Download { id }, move |window, answer| {
            window.change(|view| {
                view.downloading.remove(&id);
            });
            window.say(&answer.map_or_else(|error| format!("{error:#}"), |_| "Downloaded".into()));
        });
    }

    fn open_file(&self, id: i64, folder: bool) {
        let path = {
            let view = self.view.borrow();
            let local = view.state.files.iter().find(|f| f.id == id).and_then(|f| f.local.as_ref()).map(PathBuf::from);
            local.map(|path| (if folder { path.parent().map(Into::into).unwrap_or(path) } else { path }, view.state.root.clone()))
        };
        if let Some((path, root)) = path {
            self.check(desktop::open_path(&path, &root));
        }
    }

    fn start_service(&self) {
        std::thread::spawn(|| {
            let started = std::process::Command::new("systemctl").args(["--user", "start", "teams-agent"]).status();
            on_window(move |window| {
                if !started.is_ok_and(|s| s.success()) {
                    window.say("The service did not start. See: journalctl --user -u teams-agent");
                }
                let _ = window.poll.send(());
            });
        });
    }

    fn check(&self, result: Result<()>) {
        if let Err(error) = result {
            self.say(&format!("{error:#}"));
        }
    }

    fn say(&self, text: &str) {
        self.bridge().set_toast(text.into());
        self.toast.start(slint::TimerMode::SingleShot, TOAST, || with_window(|window| window.bridge().set_toast(SharedString::new())));
    }

    fn change(&self, change: impl FnOnce(&mut View)) {
        change(&mut self.view.borrow_mut());
        self.draw();
    }

    fn go(&self, page: i32) {
        if page == self.view.borrow().page {
            return;
        }
        self.change(|view| {
            (view.page, view.subject, view.search) = (page, String::new(), String::new());
        });
        self.bridge().set_to_end(page == ASSISTANT);
        self.bridge().set_search(SharedString::new());
    }

    fn show(&self, target: &Target) {
        self.go(match target {
            Target::Inbox | Target::Item(_) => INBOX,
            Target::Deadlines => DEADLINES,
            Target::Replies => REPLIES,
            Target::Files => FILES,
            Target::Channels => CHANNELS,
            Target::Assistant => ASSISTANT,
            Target::Rules => RULES,
            Target::Results => RESULTS,
        });
        let Target::Item(id) = target else { return };
        let Some(done) = self.view.borrow().state.items.iter().find(|i| i.id == *id).map(|i| i.done) else { return };
        self.change(|view| (view.subject, view.search, view.show_done, view.show_low) = (String::new(), String::new(), done, true));
        self.bridge().set_search(SharedString::new());
        let entry = self.view.borrow().entries().iter().find(|e| e.ids().contains(id)).map(|e| (e.id, e.key()));
        if let Some((entry, key)) = entry {
            self.change(|view| {
                view.open.insert(entry);
            });
            self.bridge().set_reveal(key.into());
        }
    }

    fn come_forward(&self, visit: Visit) {
        // SAFETY: only this thread reads or writes the environment after the start, for the next line:
        // the window is created anew and takes the token from there.
        visit.token.into_iter().for_each(|token| unsafe { std::env::set_var("XDG_ACTIVATION_TOKEN", token) });
        let _ = self.ui.hide().and_then(|()| self.ui.show());
        if self.bridge().get_loading() {
            *self.pending.borrow_mut() = Some(Target::parse(&visit.at));
        } else {
            self.show(&Target::parse(&visit.at));
        }
    }

    fn receive(&self, state: Result<Snapshot>) {
        let bridge = self.bridge();
        bridge.set_offline(state.is_err());
        match state {
            Ok(state) => {
                bridge.set_loading(false);
                let problems = [&state.status.messages_error, &state.status.files_error];
                let mut problems: Vec<SharedString> = problems.into_iter().flatten().map(Into::into).collect();
                problems.dedup();
                bridge.set_problems(ModelRc::new(VecModel::from(problems)));
                self.change(|view| view.state = state);
                if let Some(target) = self.pending.take() {
                    self.show(&target);
                }
            }
            Err(error) => bridge.set_problems(ModelRc::new(VecModel::from(vec![SharedString::from(sentence(&error.to_string()))]))),
        }
    }

    /// Brings the rows of the current page up to date. Rows that stay the same are not touched, so
    /// a selection, the cursor and the scroll position survive.
    fn draw(&self) {
        let view = self.view.borrow();
        let bridge = self.bridge();
        let models = &self.models;
        bridge.set_page(view.page);
        bridge.set_subject(view.subject.clone().into());
        bridge.set_show_done(view.show_done);
        bridge.set_show_skipped(view.show_skipped);
        merge(&models.nav, view.nav(), |r| r.name.clone(), PartialEq::eq);
        let age = |what: &str, at: Option<i64>| format!("{what} {}", at.map_or("not synced yet".into(), |at| view.ago(at)));
        bridge.set_syncing(view.state.status.syncing);
        bridge.set_messages_age(age("Messages", view.state.status.messages_at).into());
        bridge.set_files_age(age("Files", view.state.status.files_at).into());
        let mut count = 0;
        match view.page {
            INBOX => {
                merge(&models.next, view.next(), |r| format!("{}{}", r.title, r.meta), PartialEq::eq);
                let rows = view.rows();
                count = rows.len();
                merge(&models.rows, rows, |r| r.key.clone(), same_row);
            }
            DEADLINES => {
                let rows = view.dues();
                count = view.upcoming().len();
                merge(&models.dues, rows, |r| r.key.clone(), PartialEq::eq);
            }
            REPLIES => {
                let state = &view.state;
                bridge.set_replies_lead(
                    format!("When an important message waits longer than {} hours, a draft appears here. It is sent when you press Send, or on its own in chats set to Auto below.", state.remind_after_hours).into(),
                );
                bridge.set_auto_lead(
                    format!("Auto sends the draft after {} minutes unless you stop it, at most {} per chat a day. Drafts that need your input, or touch exams, schoolwork, money or personal data, always wait for you.", state.auto_delay_minutes, state.auto_daily_limit).into(),
                );
                bridge.set_paused(state.paused);
                merge(&models.replies, view.replies(), |r| r.key.clone(), PartialEq::eq);
                merge(&models.chats, view.chats(), |r| r.key.clone(), PartialEq::eq);
                merge(&models.sent, view.sent(), |r| r.key.clone(), PartialEq::eq);
            }
            FILES => {
                let rows = view.files();
                count = rows.len();
                merge(&models.files, rows, |r| r.key.clone(), PartialEq::eq);
            }
            ASSISTANT => {
                let rows = view.talk();
                let end = |rows: &mut dyn Iterator<Item = TalkRow>| rows.last().map(|r| r.key);
                let moved = end(&mut models.talk.iter()) != end(&mut rows.iter().cloned()) || bridge.get_thinking() != view.state.status.thinking;
                merge(&models.talk, rows, |r| r.key.clone(), PartialEq::eq);
                merge(&models.plans, view.plans(), |r| r.key.clone(), PartialEq::eq);
                bridge.set_thinking(view.state.status.thinking);
                bridge.set_usage(view.usage().into());
                if moved {
                    bridge.set_to_end(true);
                }
            }
            RESULTS => {
                let rows = view.results();
                count = rows.len();
                merge(&models.results, rows, |r| r.key.clone(), same_result);
            }
            RULES => {
                let (text, failed) = view.check();
                bridge.set_check_text(text.into());
                bridge.set_check_failed(failed);
                bridge.set_checking(view.state.status.checking);
                merge(&models.rules, view.rules(), |r| r.key.clone(), PartialEq::eq);
                merge(&models.findings, view.findings(), |r| r.key.clone(), PartialEq::eq);
            }
            _ => merge(&models.channels, view.channels(), |r| r.key.clone(), PartialEq::eq),
        }
        if matches!(view.page, INBOX | FILES) {
            merge(&models.subjects, view.subjects(), |r| r.clone(), PartialEq::eq);
        }
        bridge.set_empty(view.empty(count).into());
    }
}

fn sentence(text: &str) -> String {
    let mut letters = text.chars();
    letters.next().map_or(String::new(), |first| format!("{}{}.", first.to_uppercase(), letters.as_str()))
}

fn same_row(a: &Row, b: &Row) -> bool {
    a.links.iter().eq(b.links.iter()) && *a == Row { links: a.links.clone(), ..b.clone() }
}

fn same_result(a: &ResultRow, b: &ResultRow) -> bool {
    a.cells.iter().eq(b.cells.iter()) && *a == ResultRow { cells: a.cells.clone(), ..b.clone() }
}

/// Changes `model` into `rows` with as few changes as possible. A row is the same one when its key is.
fn merge<T: Clone + 'static, K: Eq + std::hash::Hash>(model: &VecModel<T>, rows: Vec<T>, key: impl Fn(&T) -> K, same: impl Fn(&T, &T) -> bool) {
    let wanted: HashSet<K> = rows.iter().map(&key).collect();
    for i in (0..model.row_count()).rev() {
        if model.row_data(i).is_some_and(|row| !wanted.contains(&key(&row))) {
            model.remove(i);
        }
    }
    for (i, row) in rows.into_iter().enumerate() {
        match (i..model.row_count()).find(|&j| model.row_data(j).is_some_and(|old| key(&old) == key(&row))) {
            Some(j) if j == i => {
                if !model.row_data(i).is_some_and(|old| same(&old, &row)) {
                    model.set_row_data(i, row);
                }
            }
            Some(j) => {
                model.remove(j);
                model.insert(i, row);
            }
            None => model.insert(i, row),
        }
    }
}

#[cfg(test)]
mod tests;
