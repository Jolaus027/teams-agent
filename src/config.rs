//! User configuration: ~/.config/teams-agent/config.toml

use anyhow::{Context, Result};
use chrono::{DateTime, Local, NaiveDate, NaiveTime, TimeZone};
use regex::Regex;
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG: &str = include_str!("../packaging/config.toml");

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// First day of the semester. Older messages and files are ignored.
    pub since: NaiveDate,
    pub mcp_url: String,
    pub tenant_host: String,
    pub browser_port: u16,
    #[serde(default)]
    pub me: Me,
    #[serde(default)]
    pub notifications: Notifications,
    #[serde(default)]
    pub boards: Boards,
    pub files: Files,
    pub replies: Replies,
    #[serde(default)]
    pub assistant: Assistant,
    #[serde(default)]
    pub review: Review,
    /// Students who teach: their posts count like a teacher's.
    #[serde(default)]
    pub staff: Vec<String>,
    #[serde(default)]
    pub ignore_audience: Vec<String>,
    #[serde(default)]
    pub subjects: Vec<Subject>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Notifications {
    pub quiet_from: NaiveTime,
    pub quiet_to: NaiveTime,
    /// Hours before a deadline at which to remind.
    pub remind_hours: Vec<i64>,
}

impl Default for Notifications {
    fn default() -> Self {
        Notifications {
            quiet_from: NaiveTime::from_hms_opt(22, 30, 0).unwrap(),
            quiet_to: NaiveTime::from_hms_opt(7, 0, 0).unwrap(),
            remind_hours: vec![168, 48, 24, 3],
        }
    }
}

/// How to recognise the user in tables of results. The name comes from Teams.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Me {
    /// Student number. Stays on this computer.
    pub number: String,
}

/// The daily check of the rules by a model.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Review {
    pub enabled: bool,
    pub at: NaiveTime,
    pub model: String,
    /// Writes new rules when there was a mistake.
    pub learn_model: String,
    /// Who the messages should matter to.
    pub about: String,
}

impl Default for Review {
    fn default() -> Self {
        Review {
            enabled: true,
            at: NaiveTime::from_hms_opt(18, 0, 0).unwrap(),
            model: "claude-haiku-5-5".into(),
            learn_model: "claude-sonnet-5-5".into(),
            about: "a university student".into(),
        }
    }
}

/// The chat in the window.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assistant {
    pub model: String,
}

impl Default for Assistant {
    fn default() -> Self {
        Assistant { model: "claude-haiku-5-5".into() }
    }
}

/// Faculty-wide boards are mostly advertising: a post is hidden unless its title matches.
/// Regexes over the folded (lowercase, no diacritics) title.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Boards {
    /// Official business.
    pub important: Vec<String>,
    /// The user's field. Listed without a notification.
    pub interests: Vec<String>,
}

impl Boards {
    pub fn matches(patterns: &[String], title: &str) -> bool {
        patterns.iter().any(|p| Regex::new(p).is_ok_and(|re| re.is_match(title)))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Files {
    pub root: String,
    pub max_mb: u64,
    pub extensions: Vec<String>,
    /// Regexes over the folded (lowercase, no diacritics) library path.
    pub skip: Vec<String>,
    /// Logs about all students, as regexes like `skip`. They are not saved, only the section with
    /// the number of the user is kept.
    #[serde(default)]
    pub look_up: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Replies {
    pub enabled: bool,
    pub model: String,
    pub remind_after_hours: i64,
    pub ignore_after_days: i64,
    /// How long an automatic reply waits, so it can be cancelled.
    pub auto_delay_minutes: i64,
    pub auto_daily_limit: i64,
    /// Uses of the model for drafts, whatever happens.
    #[serde(default = "drafts_per_day")]
    pub drafts_per_day: i64,
}

fn drafts_per_day() -> i64 {
    15
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Subject {
    pub code: String,
    /// Regex over the team name.
    pub team: String,
    /// "subject" teams get their files downloaded, "notices" teams are faculty-wide boards.
    #[serde(default = "subject_kind")]
    pub kind: String,
    /// Folder under files.root.
    #[serde(default)]
    pub folder: String,
    /// Where files without a matching route go, under `folder`.
    #[serde(default)]
    pub other: String,
    #[serde(default)]
    pub routes: Vec<Route>,
    /// Made up for a team that the config does not know.
    #[serde(skip)]
    pub automatic: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    /// Regex over the library path, for example "Cvičenia/05 Matice.pdf".
    pub path: String,
    /// Destination folder under the subject folder, may use $1.
    pub to: String,
}

fn subject_kind() -> String {
    "subject".into()
}

impl Config {
    pub fn load() -> Result<Config> {
        let path = config_dir().join("config.toml");
        if !path.exists() {
            std::fs::create_dir_all(config_dir())?;
            std::fs::write(&path, DEFAULT_CONFIG)?;
        }
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        Config::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Config> {
        let config: Config = toml::from_str(text)?;
        for pattern in config
            .files
            .skip
            .iter()
            .chain(&config.files.look_up)
            .chain(&config.boards.important)
            .chain(&config.boards.interests)
            .chain(config.subjects.iter().map(|s| &s.team))
            .chain(config.subjects.iter().flat_map(|s| s.routes.iter().map(|r| &r.path)))
        {
            Regex::new(pattern).with_context(|| format!("bad pattern {pattern:?}"))?;
        }
        crate::results::check_number(&config.me.number)?;
        Ok(config)
    }

    pub fn since(&self) -> DateTime<Local> {
        Local.from_local_datetime(&self.since.and_time(NaiveTime::MIN)).earliest().unwrap_or_else(Local::now)
    }

    pub fn root(&self) -> PathBuf {
        match self.files.root.strip_prefix("~/") {
            Some(rest) => home().join(rest),
            None => PathBuf::from(&self.files.root),
        }
    }

    pub fn subject(&self, team: &str) -> Option<&Subject> {
        self.subjects.iter().find(|s| Regex::new(&s.team).is_ok_and(|re| re.is_match(team)))
    }

    pub fn is_quiet(&self, time: NaiveTime) -> bool {
        let (from, to) = (self.notifications.quiet_from, self.notifications.quiet_to);
        if from <= to { time >= from && time < to } else { time >= from || time < to }
    }
}

/// Sensible settings for a team the user was just added to, so it works without editing the config.
pub fn new_subject(team: &str) -> Subject {
    let name = Regex::new(r"(?i)^(?:vzdel-FRI-|edu-fri-)?(?:20\d\d-)?(?:\d[A-Z]{2}\w?\d{3,4}-)?|\s*[\[(][^\])]*[\])]\s*$").unwrap().replace_all(team, "").replace('_', " ");
    let name = crate::library::safe_name(&name.replace('/', "-"));
    // Boards for everybody, not a subject.
    let board = Regex::new(r"(?i)^edu-.*student").unwrap().is_match(team);
    let route = |path: &str, to: &str| Route { path: path.into(), to: to.into() };
    Subject {
        code: crate::text::ellipsis(&name, 28),
        team: String::new(),
        kind: if board { "notices" } else { "subject" }.into(),
        folder: if board { String::new() } else { name },
        other: String::new(),
        routes: vec![
            route("(?i)predn[aá][sš]k|lecture", "Prednasky"),
            route("(?i)cvi[cč]en|labor", "Cvicenia"),
            route("(?i)zadani|hodnoten|assignment", "Zadania"),
        ],
        automatic: true,
    }
}

pub fn home() -> PathBuf {
    dirs::home_dir().expect("a home directory")
}

pub fn config_dir() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| home().join(".config")).join("teams-agent")
}

pub fn data_dir() -> PathBuf {
    std::env::var_os("TEAMS_AGENT_DATA").map(PathBuf::from).unwrap_or_else(|| {
        dirs::data_dir().unwrap_or_else(|| home().join(".local/share")).join("teams-agent")
    })
}

pub fn cache_dir() -> PathBuf {
    dirs::cache_dir().unwrap_or_else(|| home().join(".cache")).join("teams-agent")
}

/// Sockets. Gone after logging out.
pub fn runtime_dir() -> PathBuf {
    if let Some(folder) = std::env::var_os("TEAMS_AGENT_DATA") {
        return PathBuf::from(folder).join("run");
    }
    dirs::runtime_dir().unwrap_or_else(data_dir).join("teams-agent")
}

/// Creates a directory only the user can enter.
pub fn private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_teams_are_subjects_with_a_folder() {
        for (team, folder) in [
            ("vzdel-FRI-1AB0030-linearna_algebra_4", "linearna algebra 4"),
            ("vzdel-FRI-2027-1AB0046-uvod_do_fyziky", "uvod do fyziky"),
            ("Algebra 4 [2027/2028]", "Algebra 4"),
        ] {
            let subject = new_subject(team);
            assert_eq!((subject.kind.as_str(), subject.folder.as_str()), ("subject", folder), "{team}");
        }
        let folder = new_subject("../evil/..").folder;
        assert!(!folder.contains('/') && !folder.starts_with('.') && !folder.is_empty(), "{folder}");
        assert_eq!(new_subject("edu-fri-studenti-Ing").kind, "notices");
    }

    #[test]
    fn shipped_config_is_valid() {
        let config = Config::parse(DEFAULT_CONFIG).unwrap();
        assert_eq!(config.subject("Algebra 1 [2026/2027]").unwrap().code, "ALG");
        assert!(config.is_quiet(NaiveTime::from_hms_opt(23, 0, 0).unwrap()));
        assert!(!config.is_quiet(NaiveTime::from_hms_opt(12, 0, 0).unwrap()));
    }
}
