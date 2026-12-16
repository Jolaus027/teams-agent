//! Rule-based importance. Costs no model tokens and every decision has readable reasons.
//!
//! The rules here are fixed. Learned ones (see `review.rs`) come from the database and add or take
//! points on top, so they can be switched off at any time.

use chrono::{DateTime, Duration, Local};
use regex::Regex;
use serde::Serialize;
use std::sync::LazyLock;

use crate::cache::{Message, Place, Role};
use crate::config::Boards;
use crate::dates::{Hit, Kind};
use crate::results::Me;
use crate::text::fold;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Low,
    Normal,
    High,
    Critical,
}

impl Level {
    pub fn parse(name: &str) -> Level {
        [Level::Critical, Level::High, Level::Normal].into_iter().find(|level| level.as_str() == name).unwrap_or(Level::Low)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Level::Low => "low",
            Level::Normal => "normal",
            Level::High => "high",
            Level::Critical => "critical",
        }
    }

    fn of(score: i32) -> Level {
        match score {
            80.. => Level::Critical,
            55.. => Level::High,
            30.. => Level::Normal,
            _ => Level::Low,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Verdict {
    pub level: Level,
    pub score: i32,
    pub tags: Vec<&'static str>,
    pub reasons: Vec<String>,
    /// Ids of the learned rules that applied.
    pub learned: Vec<i64>,
}

/// A rule that was learned from mistakes, ready for use.
#[derive(Debug, Clone)]
pub struct Learned {
    pub id: i64,
    pub pattern: Regex,
    /// Code of the subject, or empty for all. "Chats" stands for chats.
    pub subject: String,
    /// Part of the name of the sender without diacritics, or empty.
    pub sender: String,
    pub points: i32,
    /// Dates in such a message are no deadlines. Has no points.
    pub no_deadline: bool,
    pub reason: String,
}

impl Learned {
    pub fn matches(&self, subject: &str, message: &Message) -> bool {
        (self.subject.is_empty() || self.subject == subject)
            && (self.sender.is_empty() || fold(&message.sender).contains(&self.sender))
            && self.pattern.is_match(&fold(&format!("{}\n{}", message.subject, message.text)))
    }
}

struct Signal {
    tag: &'static str,
    pattern: Regex,
    points: i32,
}

static SIGNALS: LazyLock<Vec<Signal>> = LazyLock::new(|| {
    let signal = |tag, pattern: &str, points| Signal { tag, pattern: Regex::new(pattern).unwrap(), points };
    vec![
        signal("cancelled", r"odpada|odpadne|zrusen[aey]|\bnebude (?:prednaska|cvicenie)|(?:prednaska|cvicenie|cvicenia) nebud|neuskutocni|cancel+ed", 35),
        signal("exam", r"\btest(?:u|y|ov|e)?\b|\bchallenge\b|pisomk|\bskus(?:ka|ku|ky|ke|kou)\b|predtermin|zapoct|\bexam\b|midterm", 35),
        signal("assignment", r"\bzadani[ea]\b|odovzd|semestraln|vypracuj|assignment|submit", 30),
        signal("deadline", r"najneskor|deadline|uzavierk|termin(?:e|om|u)? (?:do|na|odovzdania|registracie)|\bdo (?:pondelk|utork|stredy|stvrtk|piatk|soboty|nedele|\d)", 25),
        signal("change", r"\bzmen(?:a|u|y|ou|en\w*|il\w*)\b|presuva|presunut|posuva|mimoriadne|vynimocne|\bonline forma|bude prebiehat online|prebiehat online|namiesto|preloz", 25),
        signal("mandatory", r"co najskor|povinn[aey]|musite|je potrebne|nezabudnite|prineste|doneste", 15),
        signal("grades", r"\bbod(?:y|ov|ove)\b|\bznamk|hodnoteni|vysledk|pripusten", 12),
        signal("thesis", r"bakalarsk\w+ prac|zaverecn\w+ prac", 10),
        signal("outage", r"vypadok|vypadku|odstavk|nejde prihlas|nefunguje|mimo prevadzky", 12),
        signal("material", r"prezentaci[au]|v prilohe|slajdy|nahravk", 0),
        // Files there have to be downloaded by hand, so the window points it out.
        signal("moodle", r"moodl", 5),
        signal("offer", r"pozvank|pozyvame|workshop|hackathon|e-?sport|prilezitost|anket|dotaznik|veltrh|trhovisko|mobilit|erasmus|\bbip\b|stipendijn|sutaz|seminar|brigad|ples\b|prednasku z praxe", -15),
    ]
});

pub struct Context<'a> {
    pub now: DateTime<Local>,
    /// Set when the channel is a faculty-wide board, not a subject.
    pub board: Option<&'a Boards>,
    pub ignore_audience: &'a [String],
    pub dates: &'a [Hit],
    pub subject: &'a str,
    pub learned: &'a [Learned],
    /// The student number of the user, when it is known.
    pub me: Option<&'a Me>,
}

impl Context<'_> {
    /// Why the message names the user, if it does.
    fn names_me(&self, message: &Message) -> Option<&'static str> {
        let numbered = || self.me.is_some_and(|me| me.numbered_in(&message.subject) || me.numbered_in(&message.text));
        if message.mentions_me { Some("mentions you") } else { numbered().then_some("names your student number") }
    }
}

/// The fixed rules in words, for the model that adds to them.
pub fn describe() -> String {
    let mut text = String::from(
        "Level by points: critical 80 and more, high 55 to 79, normal 30 to 54, low below 30.\n\
         Start: teacher's post +35, teacher's reply +25, post of a student +22, reply of a student +8, direct message from a teacher +55, \
         direct message +32, group chat +22. Mentions the student +30. For another group -30. Muted -20. Marked important +8.\n\
         Date of a deadline or exam within 48 hours +25, within a week +12, already over -30.\n\
         Words, only a quarter of the points in replies and questions of students:\n",
    );
    for signal in SIGNALS.iter() {
        text += &format!("{} {:+}: {}\n", signal.tag, signal.points, signal.pattern);
    }
    text
}

/// Adds the learned rules. They can lift a message to any level, but lower it only to normal, so
/// it never disappears. On a board, where most is advertising, they can hide it.
fn finish(message: &Message, context: &Context, mut score: i32, mut tags: Vec<&'static str>, mut reasons: Vec<String>) -> Verdict {
    let base = Level::of(score);
    let mut learned = Vec::new();
    for rule in context.learned.iter().filter(|rule| !rule.no_deadline && rule.matches(context.subject, message)) {
        if rule.points < 0 && context.names_me(message).is_some() {
            continue;
        }
        score += rule.points;
        reasons.push(format!("learned: {} {:+}", rule.reason.trim_end_matches('.'), rule.points));
        learned.push(rule.id);
    }
    let mut level = Level::of(score);
    if level < base && context.board.is_none() {
        level = level.max(base.min(Level::Normal));
    }
    if context.board.is_some() && !learned.is_empty() {
        tags = vec![if level == Level::Low { "filtered" } else { "learned" }];
    }
    Verdict { level, score, tags, reasons, learned }
}

pub fn classify(message: &Message, context: &Context) -> Verdict {
    if let Some(boards) = context.board {
        return classify_board(message, context, boards);
    }
    let mut score = 0;
    let mut tags = Vec::new();
    let mut reasons = Vec::new();
    let mut add = |points: i32, reason: String| {
        score += points;
        reasons.push(format!("{reason} {points:+}"));
    };
    let teacher = message.role == Role::Teacher;
    let subject_channel = matches!(message.conversation.place, Place::Channel { .. });
    match &message.conversation.place {
        Place::Channel { .. } => match (message.root.is_some(), teacher) {
            (false, true) => add(35, "teacher's post".into()),
            (false, false) => add(22, "post".into()),
            (true, true) => add(25, "teacher's reply".into()),
            (true, false) => add(8, "reply".into()),
        },
        Place::Chat { group: false, .. } if teacher => add(55, "direct message from a teacher".into()),
        Place::Chat { group: false, .. } => add(32, "direct message".into()),
        Place::Chat { group: true, .. } => add(22, "group chat".into()),
    }
    if let Some(reason) = context.names_me(message) {
        add(30, reason.into());
        tags.push("mention");
    }
    let text = fold(&format!("{}\n{}", message.subject, message.text));
    // A student asking about a test is not an announcement of one.
    let weight = |points: i32| {
        let official = teacher || (subject_channel && message.root.is_none() && !text.contains('?'));
        if official || points < 0 { points } else { points / 4 }
    };
    for signal in SIGNALS.iter() {
        if signal.pattern.is_match(&text) {
            tags.push(signal.tag);
            let points = weight(signal.points);
            if points != 0 {
                add(points, signal.tag.into());
            }
        }
    }
    if message.high {
        add(8, "marked important".into());
    }
    if message.conversation.muted {
        add(-20, "muted".into());
    }
    if context.ignore_audience.iter().any(|group| text.contains(group.as_str())) {
        add(-30, "for another group".into());
    }
    if subject_channel || teacher {
        let dated = |hit: &&Hit| hit.kind != Kind::Event;
        if let Some(next) = context.dates.iter().filter(dated).filter(|hit| ends(hit) >= context.now).min_by_key(|hit| hit.at) {
            let left = next.at - context.now;
            if left < Duration::hours(48) {
                add(weight(25), "within 48 hours".into());
            } else if left < Duration::days(8) {
                add(weight(12), "within a week".into());
            }
        } else if context.dates.iter().any(|hit| hit.kind != Kind::Event) {
            add(-30, "already over".into());
        }
    }
    let mut verdict = finish(message, context, score, tags, reasons);
    let age = context.now - message.at;
    if age > Duration::days(10) && context.dates.iter().all(|hit| ends(hit) < context.now) {
        verdict.level = verdict.level.min(Level::Normal);
    }
    verdict
}

/// On a board everything counts as advertising until the title says otherwise. The importance mark
/// of Teams means nothing there, nearly every post has it.
fn classify_board(message: &Message, context: &Context, boards: &Boards) -> Verdict {
    let title = fold(if message.subject.is_empty() { &message.text } else { &message.subject });
    let title: String = title.chars().take(160).collect();
    let for_others = context.ignore_audience.iter().any(|group| title.contains(group.as_str()));
    let (score, tag, reason) = if let Some(reason) = context.names_me(message) {
        (60, "mention", reason)
    } else if message.root.is_some() || for_others {
        (0, "filtered", "faculty board, not for you")
    } else if Boards::matches(&boards.important, &title) {
        let soon = context.dates.iter().any(|hit| {
            hit.kind == Kind::Deadline && ends(hit) >= context.now && hit.at - context.now < Duration::days(14)
        });
        (if soon { 60 } else { 40 }, "official", "official faculty business")
    } else if Boards::matches(&boards.interests, &title) {
        (30, "interest", "your field")
    } else {
        (0, "filtered", "faculty board, nothing on your list")
    };
    finish(message, context, score, vec![tag], vec![reason.into()])
}

fn ends(hit: &Hit) -> DateTime<Local> {
    match (hit.has_time, hit.approximate) {
        (true, _) => hit.at,
        (_, true) => hit.at + Duration::days(5),
        _ => hit.at + Duration::days(1),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::cache::Conversation;
    use crate::dates::extract;
    use chrono::TimeZone;

    pub fn message(place: Place, role: Role, subject: &str, text: &str, at: DateTime<Local>) -> Message {
        Message {
            conversation: Conversation { id: "c".into(), place, muted: false },
            id: "1".into(), root: None, sender: "Someone".into(), role, at, edited_at: 0,
            subject: subject.into(), text: text.into(), high: false, mentions_me: false,
            reacted_by_me: false, attachments: vec![],
        }
    }

    fn channel() -> Place {
        Place::Channel { team_id: "t".into(), team: "T".into(), channel: "General".into() }
    }

    fn level(message: &Message, board: bool) -> Level {
        verdict(message, board).level
    }

    fn verdict(message: &Message, board: bool) -> Verdict {
        with_rules(message, board, &[])
    }

    fn with_rules(message: &Message, board: bool, learned: &[Learned]) -> Verdict {
        let dates = extract(&format!("{}. {}", message.subject, message.text), message.at);
        let ignore = ["prveho rocnika".to_owned()];
        let me = Me::new("500021", "");
        let config = crate::config::Config::parse(crate::config::DEFAULT_CONFIG).unwrap();
        let board = board.then_some(&config.boards);
        classify(message, &Context { now: message.at, board, ignore_audience: &ignore, dates: &dates, subject: "ALG", learned, me: me.as_ref() })
    }

    #[test]
    fn typical_posts_get_the_expected_level() {
        let now = Local.with_ymd_and_hms(2026, 12, 6, 12, 0, 0).unwrap();
        let cases = [
            ("Prednáška 7.12. odpadá", "Nahradíme ju v januári.", false, Level::Critical),
            ("", "v týždni 7.12. až 11.12 . píšeme na hodinách druhý test. Prineste si kalkulačku", false, Level::Critical),
            ("", "v prílohe je druhé zadanie, dá sa zaň získať 20 bodov", false, Level::High),
            ("", "v prílohe je prezentácia k piatej prednáške.", false, Level::Normal),
            ("Pozvánka na šachový turnaj", "hrať sa bude 7.12.", true, Level::Low),
            ("Zmena predmetov", "Pre študentov prvého ročníka, do 7.12.", true, Level::Low),
        ];
        for (subject, text, notices, expected) in cases {
            let message = message(channel(), Role::Teacher, subject, text, now);
            assert_eq!(level(&message, notices), expected, "{subject} {text}");
        }
    }

    #[test]
    fn boards_show_only_what_concerns_the_user() {
        let now = Local.with_ymd_and_hms(2026, 10, 20, 12, 0, 0).unwrap();
        for (title, tag) in [
            ("Zatvorený študijný referát", "official"),
            ("Rektorské voľno", "official"),
            ("Prihlášky na bakalárske a diplomové práce do 31. októbra 2026", "official"),
            ("Rozhodnutia o štipendiu sú pripravené", "official"),
            ("Pozvánka na prednášku z praxe: Linux v dátovom centre", "interest"),
            ("Stretnutie klubu open source", "interest"),
            ("Štúdium v zahraničí: štipendiá pre každého", "filtered"),
            ("Pozvánka na fakultný šachový turnaj", "filtered"),
            ("Nové otváracie hodiny bufetu", "filtered"),
            ("OZNAM pre študentov prvého ročníka: rozvrh", "filtered"),
            ("Hľadáme študentov na prezentáciu fakulty", "filtered"),
        ] {
            let mut post = message(channel(), Role::Teacher, title, "Milé študentky, milí študenti", now);
            post.high = true;
            assert_eq!(verdict(&post, true).tags, [tag], "{title}");
        }
        let thesis = message(channel(), Role::Teacher, "Termín odovzdania prihlášky na bakalársku prácu do 31. októbra 2026", "", now);
        assert_eq!(level(&thesis, true), Level::High);
    }

    #[test]
    fn learned_rules_lift_and_lower_within_limits() {
        let now = Local.with_ymd_and_hms(2026, 12, 6, 12, 0, 0).unwrap();
        let rule = |pattern: &str, points| Learned {
            id: 4, pattern: Regex::new(pattern).unwrap(), subject: "ALG".into(), sender: "someone".into(), points, no_deadline: false, reason: "Why.".into(),
        };
        let exam = message(channel(), Role::Teacher, "", "Test je v utorok, prineste si pero", now);
        assert_eq!(with_rules(&exam, false, &[]).level, Level::Critical);
        let lowered = with_rules(&exam, false, &[rule("prineste", -300)]);
        assert_eq!((lowered.level, lowered.learned), (Level::Normal, vec![4]), "never out of sight");
        assert_eq!(with_rules(&exam, false, &[Learned { subject: "FYZ".into(), ..rule("prineste", -300) }]).level, Level::Critical);

        let board = message(channel(), Role::Teacher, "Laboratórium bude zatvorené", "", now);
        assert_eq!(with_rules(&board, true, &[]).tags, ["filtered"]);
        let lifted = with_rules(&board, true, &[rule("laborator", 60)]);
        assert_eq!((lifted.level, lifted.tags), (Level::High, vec!["learned"]));
        assert!(lifted.reasons.contains(&"learned: Why +60".to_owned()));
        assert!(describe().contains("cancelled +35: odpada"));
    }

    #[test]
    fn a_student_question_is_not_an_announcement() {
        let now = Local.with_ymd_and_hms(2026, 12, 6, 12, 0, 0).unwrap();
        let mut question = message(channel(), Role::Student, "", "Kedy bude test? Je to do 7.12.?", now);
        question.root = Some("0".into());
        assert!(level(&question, false) <= Level::Normal);
    }
}
