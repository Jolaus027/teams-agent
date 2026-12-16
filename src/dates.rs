//! Finds deadlines, exams and schedule changes in Slovak and English text.

use chrono::{DateTime, Datelike, Days, Local, NaiveDate, NaiveTime, TimeZone, Weekday};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

use crate::text::fold;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Deadline,
    Exam,
    Cancelled,
    Event,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Deadline => "deadline",
            Kind::Exam => "exam",
            Kind::Cancelled => "cancelled",
            Kind::Event => "event",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub kind: Kind,
    /// When it is due or starts. All-day hits are 23:59 for deadlines, 00:00 for the rest.
    pub at: DateTime<Local>,
    pub has_time: bool,
    /// The text names a week or a range, not one day.
    pub approximate: bool,
    pub snippet: String,
}

macro_rules! re {
    ($name:ident, $pattern:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).unwrap());
    };
}

const MONTHS: &str = "januar\\w*|februar\\w*|marc\\w*|april\\w*|maj[ae]?|jun[ae]?|jul[ayi]?|august\\w*|septemb\\w*|oktob\\w*|octob\\w*|novemb\\w*|decemb\\w*|january|february|march|may|june|july";

re!(RANGE, r"(\d{1,2})\.\s?(?:(\d{1,2})\.)?\s?(20\d{2})?\s?(?:az|-|do)\s?(\d{1,2})\.\s?(\d{1,2})\b\.?\s?(20\d{2})?");
re!(NUMERIC, r"(\d{1,2})\.\s?(\d{1,2})\.(?:\s?(20\d{2}))?");
re!(ISO, r"(20\d{2})-(\d{2})-(\d{2})");
static DAY_MONTH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"\b(\d{{1,2}})(?:\.|st|nd|rd|th)?\s?(?:of\s)?({MONTHS})\b(?:,?\s?(20\d{{2}}))?")).unwrap());
static MONTH_DAY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"\b({MONTHS})\s(\d{{1,2}})(?:st|nd|rd|th)?\b(?:,?\s?(20\d{{2}}))?")).unwrap());
re!(UNTIL_WEEKDAY, r"\b(?:do|by|until)\s(?:tejto\s|tohto\s|tento\s|this\s)?(pondelk\w|utork\w|stredy|stvrtk\w|piatk\w|soboty|nedele|monday|tuesday|wednesday|thursday|friday|saturday|sunday)\b");
re!(RELATIVE, r"\b(dnes|dneska|zajtra|today|tomorrow|pozajtra)\b");
re!(WEEK, r"\b(tento|buduci|this|next)\s(?:tyzden|week)\b|\bv\s(tomto|buducom)\styzdni\b");
re!(TIME_BEFORE, r"(\d{1,2})[:.](\d{2})(?::\d{2})?\s?(?:h|hod)?\.?,?\s*(?:dna\s)?$");
// "o 8 00", from a superscript in "8<sup>00</sup>", and "o 8 h".
re!(HOUR_AFTER, r"^\s?,?\s?(?:o|od|at)\s(\d{1,2})(?:\s(00|15|30|45)\b|\s?(?:h|hod)\b)");
re!(UPDATED, r"(?:update|aktualiz|pridan|upraven|doplnen|zmenen)\w*\W+(?:\w+\W+)?$");
re!(TIME_AFTER, r"^\s?(?:\([a-z]+\))?\s?[,-]?\s?(?:o|od|do|v case od|at|before|by)?\s?(\d{1,2})[:.](\d{2})\b");

re!(DEADLINE, r"najneskor|odovzd|termin|deadline|uzavierk|submit|\bdue\b|no later than|do konca|registraci|prihlasit sa|prihlasovani");
re!(EXAM, r"\btest(?:u|y|ov|e|om|ik)?\b|pisomk|\bskus(?:ka|ku|ky|ke|kou)\b|predtermin|zapoct|\bexam|midterm|challenge|\bquiz|obhajob");
re!(CANCELLED, r"odpada|odpadne|odpadnu|zrusen|nebude\b|nebudu\b|neuskutocni|cancel");
re!(EVENT, r"uskutocn|prednask|cviceni|stretnuti|meeting|pozvank|pozyva|workshop|turnaj|seminar|lecture|privitame|konzultaci|otvoreny");
re!(UNTIL, r"\b(?:do|until|by|before)\s*(?:dna\s*)?$");

const BEFORE: usize = 110;
const AFTER: usize = 70;

/// Joins words that a PDF hyphenated across lines and collapses the rest of the layout.
pub fn unwrap_layout(text: &str) -> String {
    static HYPHEN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(\p{L})[-\u{ad}]\s*\n\s*(\p{Ll})").unwrap());
    let joined = HYPHEN.replace_all(text, "$1$2");
    crate::text::nfc(&joined.split_whitespace().collect::<Vec<_>>().join(" "))
}

struct Found {
    start: usize,
    end: usize,
    first: NaiveDate,
    last: NaiveDate,
    approximate: bool,
    /// "do piatku": the wording itself says deadline.
    until: bool,
}

/// All dates of `text` that a keyword nearby gives a meaning. `reference` is when it was written.
pub fn extract(text: &str, reference: DateTime<Local>) -> Vec<Hit> {
    let original: Vec<char> = text.chars().collect();
    let folded = fold(&text.replace('\n', " "));
    let mut found: Vec<Found> = Vec::new();
    let today = reference.date_naive();
    let taken = |found: &[Found], start: usize, end: usize| found.iter().any(|f| start < f.end && end > f.start);

    for caps in RANGE.captures_iter(&folded) {
        let whole = caps.get(0).unwrap();
        if glued(&folded, whole.start(), whole.end()) {
            continue;
        }
        let number = |index: usize| caps.get(index).and_then(|m| m.as_str().parse::<u32>().ok());
        let year = caps.get(6).and_then(|m| m.as_str().parse().ok());
        let (Some(last_day), Some(last_month)) = (number(4), number(5)) else { continue };
        let Some(last) = resolve(last_day, last_month, year, today) else { continue };
        let first_month = number(2).unwrap_or(last_month);
        let Some(first) = number(1).and_then(|day| {
            let year = if first_month > last.month() { last.year() - 1 } else { last.year() };
            NaiveDate::from_ymd_opt(year, first_month, day)
        }) else { continue };
        if first <= last && (last - first).num_days() < 60 {
            found.push(Found { start: whole.start(), end: whole.end(), first, last, approximate: first != last, until: false });
        }
    }
    for caps in NUMERIC.captures_iter(&folded) {
        let whole = caps.get(0).unwrap();
        if taken(&found, whole.start(), whole.end()) || glued(&folded, whole.start(), whole.end()) {
            continue;
        }
        let year = caps.get(3).and_then(|m| m.as_str().parse().ok());
        let (day, month) = (caps[1].parse().unwrap_or(0), caps[2].parse().unwrap_or(0));
        if let Some(date) = resolve(day, month, year, today) {
            found.push(single(whole.start(), whole.end(), date));
        }
    }
    for caps in ISO.captures_iter(&folded) {
        let whole = caps.get(0).unwrap();
        if let Some(date) = NaiveDate::from_ymd_opt(
            caps[1].parse().unwrap_or(0),
            caps[2].parse().unwrap_or(0),
            caps[3].parse().unwrap_or(0),
        ) {
            found.push(single(whole.start(), whole.end(), date));
        }
    }
    for (pattern, day_group, month_group) in [(&*DAY_MONTH, 1, 2), (&*MONTH_DAY, 2, 1)] {
        for caps in pattern.captures_iter(&folded) {
            let whole = caps.get(0).unwrap();
            if taken(&found, whole.start(), whole.end()) {
                continue;
            }
            let year = caps.get(3).and_then(|m| m.as_str().parse().ok());
            let Some(month) = month_number(&caps[month_group]) else { continue };
            if let Some(date) = resolve(caps[day_group].parse().unwrap_or(0), month, year, today) {
                found.push(single(whole.start(), whole.end(), date));
            }
        }
    }
    for caps in UNTIL_WEEKDAY.captures_iter(&folded) {
        let whole = caps.get(0).unwrap();
        if let Some(weekday) = weekday(&caps[1]) {
            found.push(Found { until: true, ..single(whole.start(), whole.end(), next_weekday(today, weekday)) });
        }
    }
    for caps in RELATIVE.captures_iter(&folded) {
        let whole = caps.get(0).unwrap();
        let days = match &caps[1] {
            "zajtra" | "tomorrow" => 1,
            "pozajtra" => 2,
            _ => 0,
        };
        found.push(single(whole.start(), whole.end(), today + Days::new(days)));
    }
    for caps in WEEK.captures_iter(&folded) {
        let whole = caps.get(0).unwrap();
        let word = caps.get(1).or(caps.get(2)).map(|m| m.as_str()).unwrap_or_default();
        let monday = today - Days::new(today.weekday().num_days_from_monday() as u64);
        let next = word.starts_with("buduc") || word == "next";
        let first = if next { monday + Days::new(7) } else { today };
        let last = monday + Days::new(if next { 11 } else { 4 });
        found.push(Found { start: whole.start(), end: whole.end(), first, last: last.max(first), approximate: true, until: false });
    }

    let mut hits: Vec<Hit> = Vec::new();
    found.sort_by_key(|f| f.start);
    for f in &found {
        let before = window_before(&folded, f.start, BEFORE);
        let after = window_after(&folded, f.end, AFTER);
        // "update textu 16.12. o 13:42" dates the edit, not the event.
        if UPDATED.is_match(before) {
            continue;
        }
        // A vague week only matters for something to prepare for.
        let week = f.approximate && folded[f.start..f.end].chars().all(|c| !c.is_ascii_digit());
        let kind = if week {
            Some(Kind::Exam).filter(|_| EXAM.is_match(before) || EXAM.is_match(after))
        } else if f.until {
            Some(Kind::Deadline)
        } else {
            meaning(before, after)
        };
        let Some(kind) = kind else { continue };
        let time = TIME_BEFORE
            .captures(before)
            .or_else(|| TIME_AFTER.captures(after))
            .or_else(|| HOUR_AFTER.captures(after))
            .and_then(|caps| {
                let minute = caps.get(2).map_or(Some(0), |m| m.as_str().parse().ok())?;
                NaiveTime::from_hms_opt(caps[1].parse().ok()?, minute, 0)
            })
            .filter(|_| !f.approximate);
        let (date, fallback) = match kind {
            Kind::Deadline => (f.last, NaiveTime::from_hms_opt(23, 59, 0).unwrap()),
            _ => (f.first, NaiveTime::MIN),
        };
        let Some(at) = Local.from_local_datetime(&date.and_time(time.unwrap_or(fallback))).earliest() else {
            continue;
        };
        let start = folded[..f.start].chars().count();
        let end = folded[..f.end].chars().count();
        let hit = Hit { kind, at, has_time: time.is_some(), approximate: f.approximate, snippet: snippet(&original, start, end) };
        if !hits.iter().any(|other| other.kind == hit.kind && other.at.date_naive() == hit.at.date_naive()) {
            hits.push(hit);
        }
    }
    hits
}

fn single(start: usize, end: usize, date: NaiveDate) -> Found {
    Found { start, end, first: date, last: date, approximate: false, until: false }
}

/// Part of a longer number such as an IP address or a version: not a date.
fn glued(text: &str, start: usize, end: usize) -> bool {
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    before.is_some_and(|c| c.is_ascii_digit() || c == '.') || after.is_some_and(|c| c.is_ascii_digit())
}

/// Without a year the date closest to when the text was written, preferring the future.
fn resolve(day: u32, month: u32, year: Option<i32>, today: NaiveDate) -> Option<NaiveDate> {
    if let Some(year) = year {
        return NaiveDate::from_ymd_opt(year, month, day);
    }
    let date = NaiveDate::from_ymd_opt(today.year(), month, day)?;
    let days = (date - today).num_days();
    if days < -150 {
        NaiveDate::from_ymd_opt(today.year() + 1, month, day)
    } else if days > 215 {
        NaiveDate::from_ymd_opt(today.year() - 1, month, day)
    } else {
        Some(date)
    }
}

fn month_number(word: &str) -> Option<u32> {
    let months = ["jan", "feb", "mar", "apr", "ma", "jun", "jul", "aug", "sep", "okt", "nov", "dec"];
    if word.starts_with("oct") {
        return Some(10);
    }
    months.iter().position(|m| word.starts_with(m)).map(|i| i as u32 + 1)
}

fn weekday(word: &str) -> Option<Weekday> {
    Some(match &word[..2] {
        "po" | "mo" => Weekday::Mon,
        "ut" | "tu" => Weekday::Tue,
        "we" => Weekday::Wed,
        "th" => Weekday::Thu,
        "pi" | "fr" => Weekday::Fri,
        "so" | "sa" => Weekday::Sat,
        "ne" | "su" => Weekday::Sun,
        "st" if word.starts_with("stv") => Weekday::Thu,
        "st" => Weekday::Wed,
        _ => return None,
    })
}

fn next_weekday(from: NaiveDate, weekday: Weekday) -> NaiveDate {
    let ahead = (7 + weekday.num_days_from_monday() - from.weekday().num_days_from_monday()) % 7;
    from + Days::new(ahead as u64)
}

fn window_before(text: &str, at: usize, chars: usize) -> &str {
    let start = text[..at].char_indices().rev().nth(chars - 1).map_or(0, |(i, _)| i);
    &text[start..at]
}

fn window_after(text: &str, at: usize, chars: usize) -> &str {
    let end = text[at..].char_indices().nth(chars).map_or(text.len(), |(i, _)| at + i);
    &text[at..end]
}

/// The keyword closest to the date decides. Text before the date counts for more than text after.
fn meaning(before: &str, after: &str) -> Option<Kind> {
    let mut best: Option<(usize, Kind)> = None;
    if UNTIL.is_match(before) || TIME_BEFORE.find(before).is_some_and(|m| UNTIL.is_match(&before[..m.start()])) {
        best = Some((12, Kind::Deadline));
    }
    for (pattern, kind, handicap) in [
        (&*CANCELLED, Kind::Cancelled, 0),
        (&*EXAM, Kind::Exam, 0),
        (&*DEADLINE, Kind::Deadline, 0),
        (&*EVENT, Kind::Event, 35),
    ] {
        let near_before = pattern.find_iter(before).last().map(|m| before.len() - m.end() + crossing(&before[m.end()..]));
        let near_after = pattern.find(after).map(|m| m.start() + 15 + crossing(&after[..m.start()]));
        if let Some(distance) = near_before.into_iter().chain(near_after).min() {
            let distance = distance + handicap;
            if best.is_none_or(|(current, _)| distance < current) {
                best = Some((distance, kind));
            }
        }
    }
    best.map(|(_, kind)| kind)
}

/// A keyword in another sentence says less about the date.
fn crossing(between: &str) -> usize {
    static SENTENCE_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-z)]{3,}[.!?]\s").unwrap());
    if SENTENCE_END.is_match(between) { 40 } else { 0 }
}

fn snippet(original: &[char], start: usize, end: usize) -> String {
    let from = start.saturating_sub(90);
    let to = (end + 60).min(original.len());
    let mut text: String = original[from.min(original.len())..to].iter().collect();
    if from > 0 {
        text = text.split_once(char::is_whitespace).map_or(text.clone(), |(_, rest)| format!("…{rest}"));
    }
    if to < original.len() {
        text = text.rsplit_once(char::is_whitespace).map_or(text.clone(), |(head, _)| format!("{head}…"));
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
    }

    fn first(text: &str, reference: DateTime<Local>) -> Hit {
        extract(text, reference).into_iter().next().unwrap_or_else(|| panic!("nothing in {text:?}"))
    }

    #[test]
    fn deadline_broken_across_pdf_lines() {
        let pdf = "Projekt treba odovzdať na server predmetu aj s dokumentáciou, a to naj-\nneskôr do 23:59:00 20.12.2026. Za posledné riešenie";
        let hit = first(&unwrap_layout(pdf), at(2026, 12, 4, 11, 0));
        assert_eq!((hit.kind, hit.at, hit.has_time), (Kind::Deadline, at(2026, 12, 20, 23, 59), true));
    }

    #[test]
    fn week_range_of_a_test() {
        let hit = first("v týždni 7.12. až 11.12 . píšeme na hodinách druhý test", at(2026, 12, 3, 20, 0));
        assert_eq!((hit.kind, hit.approximate, hit.at.date_naive()), (Kind::Exam, true, NaiveDate::from_ymd_opt(2026, 12, 7).unwrap()));
    }

    #[test]
    fn cancelled_class() {
        let hit = first("Cvicenie 22.10. odpada, som na konferencii.", at(2026, 10, 19, 14, 0));
        assert_eq!((hit.kind, hit.at), (Kind::Cancelled, at(2026, 10, 22, 0, 0)));
    }

    #[test]
    fn edit_notes_are_skipped_and_superscript_minutes_read() {
        let text = "(upravené 16.12. o 13:42, zmeny sú hrubým)\nDobrý deň, vo štvrtok 17.12. o 8 00 bude skúška nanečisto (10 bodov)";
        let hits = extract(text, at(2026, 12, 15, 17, 46));
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].kind, hits[0].at), (Kind::Exam, at(2026, 12, 17, 8, 0)));
        let hit = first("Skúška bude 12.1. o 8 hod.", at(2026, 12, 16, 12, 0));
        assert_eq!(hit.at, at(2027, 1, 12, 8, 0));
    }

    #[test]
    fn a_keyword_of_the_previous_sentence_does_not_count() {
        let text = "v týždni 16.–20.11. sa neuskutočnia cvičenia. Prednáška v stredu 18.11. bude ako obvykle.";
        let hits = extract(text, at(2026, 11, 6, 8, 0));
        let kinds: Vec<Kind> = hits.iter().map(|hit| hit.kind).collect();
        assert_eq!(kinds, [Kind::Cancelled, Kind::Event]);
    }

    #[test]
    fn registration_with_a_month_name() {
        let hit = first("Termín odovzdania prihlášky na bakalársku prácu do 31. októbra 2026", at(2026, 10, 6, 9, 0));
        assert_eq!((hit.kind, hit.at), (Kind::Deadline, at(2026, 10, 31, 23, 59)));
    }

    #[test]
    fn until_a_weekday_and_next_week() {
        let hit = first("Protokol odovzdajte do piatku", at(2026, 10, 21, 22, 0));
        assert_eq!(hit.at.date_naive(), NaiveDate::from_ymd_opt(2026, 10, 23).unwrap());
        let hit = first("Prihlášky na opravný test posielajte do tejto nedele pol noci", at(2026, 12, 11, 7, 0));
        assert_eq!((hit.kind, hit.at), (Kind::Deadline, at(2026, 12, 13, 23, 59)));
        let hit = first("Budúci týždeň budeme na hodine písať prvý krátky test", at(2026, 10, 1, 11, 0));
        assert_eq!((hit.kind, hit.approximate, hit.at.date_naive()), (Kind::Exam, true, NaiveDate::from_ymd_opt(2026, 10, 5).unwrap()));
    }

    #[test]
    fn year_rolls_over_after_new_year() {
        let hit = first("Skúška bude 12.1. o 8:00", at(2026, 12, 16, 12, 0));
        assert_eq!((hit.kind, hit.at), (Kind::Exam, at(2027, 1, 12, 8, 0)));
    }

    #[test]
    fn addresses_and_versions_are_not_dates() {
        for text in ["test na 10.1.1.1 cez ping", "termin verzia 4.6.2", "test 192.168.1.20", "odovzdat cast c. 4.6"] {
            assert_eq!(extract(text, at(2026, 10, 1, 0, 0)), vec![], "{text}");
        }
    }
}
