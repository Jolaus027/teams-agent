mod api;
mod assistant;
mod cache;
mod classify;
mod claude;
mod config;
mod dates;
mod desktop;
mod docs;
mod engine;
mod files;
mod library;
mod mcp;
mod notify;
mod replies;
mod results;
mod review;
mod sharepoint;
mod store;
mod text;
mod tray;
mod window;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, interval, sleep_until};
use tracing::{info, warn};

use engine::App;
use notify::{Notifier, Pressed, Target};

const MESSAGES_EVERY: Duration = Duration::from_secs(3 * 60);
const FILES_EVERY: Duration = Duration::from_secs(20 * 60);

#[derive(Parser)]
#[command(version, about = "Watches Microsoft Teams through Rusty Teams and tells you what matters")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the background service (normally started by systemd)
    Daemon,
    /// Open the window
    Open {
        /// Page: inbox, deadlines, results, replies, files, channels, assistant or rules
        #[arg(long, default_value = "inbox")]
        at: String,
    },
    /// Sync once without the service
    Sync {
        /// Skip the document libraries
        #[arg(long)]
        no_files: bool,
        /// Only print which files would be downloaded and where they would go
        #[arg(long)]
        plan: bool,
    },
    /// Ask the assistant. Messages it prepares wait for your confirmation in the window
    Ask { text: Vec<String> },
    /// Print what matters now, short enough for a terminal or an AI agent
    Digest {
        #[arg(long, default_value_t = 14)]
        days: i64,
    },
    /// Print the text of a PDF, Word, PowerPoint or text file (cached)
    Text { file: PathBuf },
    /// Print the deadlines found in a file
    Dates { file: PathBuf },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn,teams_agent=info".into()))
        .without_time()
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
    match Cli::parse().command {
        // The window needs the main thread for itself.
        Command::Open { at } => window::run(Target::parse(&at)),
        Command::Ask { text } => {
            print(&assistant::ask_from_terminal(&text.join(" "))?);
            Ok(())
        }
        command => tokio::runtime::Runtime::new()?.block_on(run(command)),
    }
}

async fn run(command: Command) -> Result<()> {
    match command {
        Command::Open { .. } | Command::Ask { .. } => unreachable!("handled in main"),
        Command::Daemon => daemon().await,
        Command::Sync { no_files, plan } => {
            let _lock = lock()?;
            let (notifier, _) = Notifier::new(false);
            let app = App::new(config::Config::load()?, store::Store::open()?, notifier, plan);
            app.sync_messages().await?;
            if let Some(problem) = app.status().messages_error {
                warn!("{problem}");
            }
            if !no_files {
                app.sync_files().await?;
            }
            if plan {
                return Ok(());
            }
            digest(&app.store, 14)
        }
        Command::Digest { days } => digest(&store::Store::open()?, days),
        Command::Text { file } => {
            print(&docs::text_of(&file)?);
            Ok(())
        }
        Command::Dates { file } => {
            let modified = std::fs::metadata(&file)?.modified()?.into();
            for hit in dates::extract(&dates::unwrap_layout(&docs::text_of(&file)?), modified) {
                println!("{:9} {}  {}", hit.kind.as_str(), hit.at.format("%Y-%m-%d %H:%M"), hit.snippet);
            }
            Ok(())
        }
    }
}

/// Only one process writes the state.
fn lock() -> Result<std::fs::File> {
    let folder = config::data_dir();
    config::private_dir(&folder)?;
    let file = std::fs::File::create(folder.join("lock"))?;
    if file.try_lock().is_err() {
        bail!("teams-agent is already running");
    }
    Ok(file)
}

async fn daemon() -> Result<()> {
    let _lock = lock()?;
    // With a data folder of its own it is a test: nothing on the desktop.
    let visible = std::env::var_os("TEAMS_AGENT_DATA").is_none();
    let (notifier, mut pressed) = Notifier::new(visible);
    let app = App::new(config::Config::load()?, store::Store::open()?, notifier, false);
    app.store.recover()?;

    let server = tokio::spawn(api::serve(app.clone()));
    let clicks = app.clone();
    tokio::spawn(async move {
        while let Some(action) = pressed.recv().await {
            match action {
                Pressed::Open(target) => desktop::open_window(&target),
                Pressed::CancelReply(id) => {
                    if let Err(error) = clicks.store.cancel_automatic(id) {
                        warn!("{error:#}");
                    }
                }
            }
        }
    });
    if visible {
        tokio::spawn(show_tray(app.clone()));
    }

    // Automatic replies and reminders must not wait for a slow download.
    let ticker = app.clone();
    tokio::spawn(async move {
        let mut every = interval(Duration::from_secs(60));
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        every.tick().await;
        loop {
            every.tick().await;
            if let Err(error) = ticker.tick().await {
                warn!("{error:#}");
            }
        }
    });

    let check = app.clone();
    tokio::spawn(async move {
        // The first sync comes first.
        let mut every = tokio::time::interval_at(Instant::now() + Duration::from_secs(120), Duration::from_secs(300));
        loop {
            every.tick().await;
            if check.check_due()
                && let Err(error) = check.check().await
            {
                warn!("daily check: {error:#}");
            }
        }
    });

    let sync = app.clone();
    tokio::spawn(async move {
        let mut files_at = Instant::now();
        loop {
            if let Err(error) = sync.sync_messages().await {
                warn!("messages: {error:#}");
            }
            if Instant::now() >= files_at {
                if let Err(error) = sync.sync_files().await {
                    warn!("files: {error:#}");
                }
                files_at = Instant::now() + FILES_EVERY;
            }
            tokio::select! {
                _ = sleep_until(Instant::now() + MESSAGES_EVERY) => {}
                // "Sync now" also looks at the files.
                _ = sync.wake.notified() => files_at = Instant::now(),
            }
        }
    });
    info!("running, open the window with: teams-agent open");
    let mut stop = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        result = server => result?.context("the window cannot connect"),
        _ = stop.recv() => Ok(()),
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}

async fn show_tray(app: Arc<App>) {
    use ksni::TrayMethods;
    let tray = tray::Tray { app: app.clone(), important: 0, drafts: 0, next: String::new(), problem: None };
    let handle = match tray.spawn().await {
        Ok(handle) => handle,
        Err(error) => return warn!("no tray icon: {error}"),
    };
    let mut every = interval(Duration::from_secs(20));
    loop {
        every.tick().await;
        let items = app.inbox(45).unwrap_or_default();
        let important = items.iter().filter(|i| !i.done && matches!(i.level.as_str(), "critical" | "high")).count();
        let drafts = app.store.drafts(&["open", "failed"], 100).map_or(0, |d| d.iter().filter(|d| assistant::turn_of(d).is_none()).count());
        let next = app.store.deadlines(store::now()).unwrap_or_default().into_iter().find(|d| d.state == "open" && d.kind != "cancelled");
        let next = next.map_or(String::new(), |d| format!("Next: {} {}, {}", d.subject, d.title, engine::until(d.at, d.has_time)));
        let status = app.status();
        let problem = status.messages_error.or(status.files_error);
        handle
            .update(|tray| (tray.important, tray.drafts, tray.next, tray.problem) = (important, drafts, next, problem))
            .await;
    }
}

fn digest(store: &store::Store, days: i64) -> Result<()> {
    use std::fmt::Write;
    let time = store::now();
    let mut out = String::new();
    writeln!(out, "DEADLINES")?;
    for d in store.deadlines(time)?.iter().filter(|d| d.state == "open") {
        let approximate = if d.approximate { " (week of)" } else { "" };
        writeln!(out, "  {:9} {}{approximate}  [{}] {}", d.kind, store::local(d.at).format("%a %d.%m. %H:%M"), d.subject, d.title)?;
    }
    let drafts = store.drafts(&["open", "failed"], 20)?;
    if !drafts.is_empty() {
        writeln!(out, "REPLIES TO REVIEW")?;
        for d in drafts {
            writeln!(out, "  {}: {}", d.title, text::ellipsis(&d.incoming, 100))?;
        }
    }
    let items = engine::faded(store, days)?;
    for level in ["critical", "high", "normal"] {
        writeln!(out, "{}", level.to_uppercase())?;
        for i in items.iter().filter(|i| i.level == level && !i.done) {
            writeln!(out, "  {} [{} / {}] {}: {}", store::local(i.at).format("%d.%m. %H:%M"), i.subject, i.place, i.sender, i.title)?;
        }
    }
    let low = items.iter().filter(|i| i.level == "low" && !i.done).count();
    writeln!(out, "LOW {low}")?;
    print(&out);
    Ok(())
}

/// Like `print!`, but a closed pipe such as `| head` is not an error.
fn print(text: &str) {
    use std::io::Write;
    let _ = std::io::stdout().write_all(text.as_bytes());
}
