//! Finds the user in tables that teachers share: the row with the student number, or else with the
//! name, and the section of a log. No model sees these files, they are about other students too.

use anyhow::{Context, Result, bail};
use calamine::{Data, Reader};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::LazyLock;

use crate::text::{ellipsis, fold};

/// Goes up when this file learns to read more, so every file is read once again.
const READER: u32 = 1;
const LARGEST: u64 = 10_000_000;
const MOST_ROWS: usize = 8;
const LONGEST_VALUE: usize = 200;
const LONGEST_SECTION: usize = 20_000;

/// Who to look for.
#[derive(Debug, Clone)]
pub struct Me {
    number: String,
    /// Words of the name without diacritics.
    name: Vec<String>,
}

/// One row about the user, or their section of a log.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Own {
    pub sheet: String,
    /// Label and value. A label is empty when the table has no readable header.
    pub cells: Vec<(String, String)>,
    /// Found by the name, so it could be a namesake.
    pub by_name: bool,
    /// The whole section, when it comes from a log.
    pub log: String,
}

type Rows = Vec<Vec<String>>;

impl Me {
    /// Nobody to look for without a number and a full name.
    pub fn new(number: &str, name: &str) -> Option<Me> {
        let name: Vec<String> = fold(name.trim_start_matches("STUD - ")).split_whitespace().map(str::to_owned).collect();
        let name = if name.len() >= 2 { name } else { Vec::new() };
        let number = number.trim().to_owned();
        (!number.is_empty() || !name.is_empty()).then_some(Me { number, name })
    }

    /// Changes when a file has to be read again.
    pub fn key(&self, modified: &str) -> String {
        let key = format!("{READER}|{modified}|{}|{}", self.number, self.name.join(" "));
        crate::docs::hash(key.as_bytes())[..16].to_owned()
    }

    /// Whether the text holds the number as a word of its own.
    pub fn numbered_in(&self, text: &str) -> bool {
        let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
        !self.number.is_empty()
            && text.match_indices(&self.number).any(|(at, number)| {
                !digit(text[..at].chars().next_back()) && !digit(text[at + number.len()..].chars().next())
            })
    }

    /// The column that names the user in this row.
    fn column(&self, row: &[String], by_name: bool) -> Option<usize> {
        if !by_name {
            return row.iter().position(|cell| !self.number.is_empty() && *cell == self.number);
        }
        let (first, last) = (self.name.first()?, self.name.last()?);
        let words = |cell: &String| -> Vec<String> {
            // Longer text only mentions the name.
            let cell = if cell.len() > 80 { String::new() } else { fold(cell) };
            cell.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_owned).collect()
        };
        let cells: Vec<Vec<String>> = row.iter().map(words).collect();
        let whole = cells.iter().position(|cell| cell.contains(first) && cell.contains(last));
        whole.or_else(|| {
            let alone = |name: &String| cells.iter().position(|cell| matches!(cell.as_slice(), [word] if word == name));
            alone(first).and(alone(last))
        })
    }

    fn is_identity(&self, value: &str) -> bool {
        let folded = fold(value);
        value == self.number || value.contains('@') || self.name.contains(&folded) || {
            let words: Vec<&str> = folded.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
            words.len() >= 2 && words.iter().all(|word| self.name.iter().any(|name| name == word))
        }
    }
}

/// The rows about the user in a file, whatever its kind.
pub fn read(path: &Path, me: &Me) -> Result<Vec<Own>> {
    if std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?.len() > LARGEST {
        return Ok(Vec::new());
    }
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
    let tables = match extension.as_str() {
        "xlsx" | "xlsm" | "xls" | "xlsb" | "ods" => spreadsheet(path)?,
        "docx" => crate::docs::word_tables(path)?.into_iter().map(|rows| (String::new(), rows)).collect(),
        "txt" | "csv" | "md" => return Ok(in_text(&String::from_utf8_lossy(&std::fs::read(path)?), me)),
        "pdf" => {
            // The plain text is cached. Only a file that names the user is laid out again as a table.
            let text = crate::docs::text_of(path)?;
            let folded = fold(&text);
            if !me.numbered_in(&text) && (me.name.is_empty() || !me.name.iter().all(|word| folded.contains(word))) {
                return Ok(Vec::new());
            }
            return Ok(in_text(&crate::docs::pdf_layout(path)?, me));
        }
        _ => return Ok(Vec::new()),
    };
    let mut found = Vec::new();
    // The number settles it. A name counts only where no table of the file has the number.
    for by_name in [false, true] {
        for (sheet, rows) in &tables {
            found.extend(pick(rows, me, by_name, false).into_iter().map(|own| Own { sheet: sheet.clone(), ..own }));
        }
        if !found.is_empty() {
            break;
        }
    }
    found.truncate(MOST_ROWS);
    Ok(found)
}

fn spreadsheet(path: &Path) -> Result<Vec<(String, Rows)>> {
    let mut book = calamine::open_workbook_auto(path)?;
    let names = book.sheet_names();
    let many = names.len() > 1;
    let mut tables = Vec::new();
    for name in names {
        // A broken or empty sheet does not spoil the others.
        let Ok(range) = book.worksheet_range(&name) else { continue };
        tables.push((if many { name } else { String::new() }, range.rows().map(|row| row.iter().map(cell).collect()).collect()));
    }
    Ok(tables)
}

fn cell(data: &Data) -> String {
    let text = match data {
        Data::Empty | Data::Error(_) => String::new(),
        Data::Float(number) => plain_number(*number),
        Data::DateTime(date) if date.is_duration() => plain_number(date.as_f64()),
        Data::DateTime(date) => date.as_datetime().map_or(String::new(), |at| {
            let midnight = at.time() == chrono::NaiveTime::MIN;
            at.format(if midnight { "%Y-%m-%d" } else { "%Y-%m-%d %H:%M" }).to_string()
        }),
        other => other.to_string(),
    };
    crate::text::nfc(text.split_whitespace().collect::<Vec<_>>().join(" ").as_str())
}

fn plain_number(number: f64) -> String {
    let text = format!("{number:.2}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// Tables in plain text: with separators, or columns made with spaces.
fn in_text(text: &str, me: &Me) -> Vec<Own> {
    static WIDE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s{2,}|\t").unwrap());
    let lines: Vec<&str> = text.lines().collect();
    let mut without_header = Vec::new();
    for by_name in [false, true] {
        for way in ["\t", ";", "|", ",", "wide", "space"] {
            let rows: Rows = match way {
                "wide" => lines.iter().map(|line| WIDE.split(line.trim()).map(str::to_owned).collect()).collect(),
                // A name has spaces of its own.
                "space" if by_name => continue,
                "space" => lines.iter().map(|line| line.split_whitespace().map(str::to_owned).collect()).collect(),
                mark => lines.iter().map(|line| split(line, mark.chars().next().unwrap_or(';'))).collect(),
            };
            let found = pick(&rows, me, by_name, true);
            if found.iter().any(|own| own.cells.iter().any(|(label, _)| !label.is_empty())) {
                return found;
            }
            if without_header.is_empty() {
                without_header = found;
            }
        }
        if !without_header.is_empty() {
            break;
        }
    }
    without_header
}

/// Splits a line, but not inside quotes.
fn split(line: &str, mark: char) -> Vec<String> {
    let mut cells = vec![String::new()];
    let mut quoted = false;
    for c in line.trim_matches(|c: char| c.is_whitespace() && c != mark).chars() {
        match c {
            '"' => quoted = !quoted,
            c if c == mark && !quoted => cells.push(String::new()),
            c => cells.last_mut().unwrap().push(c),
        }
    }
    cells.iter().map(|cell| cell.trim().to_owned()).collect()
}

/// The rows of the user with the labels of their columns. In text a header has as many cells as the
/// row, or it is none.
fn pick(rows: &Rows, me: &Me, by_name: bool, text: bool) -> Vec<Own> {
    static ORDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:p|por|porad)\.? ?c|^#$|^no\.?$").unwrap());
    let mut found = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let Some(column) = me.column(row, by_name).filter(|_| row.len() > 1) else { continue };
        let header = header(rows, i, column, by_name, text);
        let labels: Vec<String> = header.map_or(Vec::new(), |h| rows[h].iter().map(|label| ellipsis(label, 60)).collect());
        let columns = if header.is_some() { span(&labels, column) } else { 0..row.len() };
        let cells: Vec<(String, String)> = columns
            .filter(|&c| c != column)
            .filter_map(|c| {
                let value = row.get(c).filter(|value| !value.is_empty() && !me.is_identity(value))?;
                let label = labels.get(c).cloned().unwrap_or_default();
                let label = header.filter(|_| text).and_then(|h| legend(&rows[..h], &label)).unwrap_or(label);
                (!ORDER.is_match(&fold(&label))).then(|| (label, ellipsis(value, LONGEST_VALUE)))
            })
            .collect();
        if !cells.is_empty() {
            found.push(Own { cells, by_name, ..Default::default() });
        }
        if found.len() == MOST_ROWS {
            break;
        }
    }
    found
}

/// The row above that says what the columns mean. Over a number stands a word. Over a name stands
/// another name, so only a known word or the first row of the table will do.
fn header(rows: &Rows, hit: usize, column: usize, by_name: bool, text: bool) -> Option<usize> {
    static LABEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:meno|priezvisko|student|name|surname|first name|last name)\b").unwrap());
    let fits = |row: &Vec<String>| row.get(column).is_some_and(|c| !c.is_empty()) && (!text || row.len() == rows[hit].len());
    let mut above = (0..hit).rev().filter(|&i| fits(&rows[i]));
    if by_name {
        let known = above.find(|&i| LABEL.is_match(&fold(&rows[i][column])));
        return known.or_else(|| (0..hit).find(|&i| fits(&rows[i]) && rows[i].iter().filter(|c| !c.is_empty()).count() > 1));
    }
    above.find(|&i| rows[i][column].chars().any(char::is_alphabetic))
}

/// The columns that belong to the table around `column`. Two tables can stand side by side with an
/// empty column between them, then the labels start over.
fn span(labels: &[String], column: usize) -> std::ops::Range<usize> {
    let filled = |i: usize| labels.get(i).is_some_and(|label| !label.is_empty());
    let mut range = column..column + 1;
    while range.start > 0 && filled(range.start - 1) {
        range.start -= 1;
    }
    while filled(range.end) {
        range.end += 1;
    }
    let repeats = |range: &std::ops::Range<usize>, label: &String| labels[range.clone()].contains(label);
    // Beyond a gap: part of this table, unless a label comes again.
    let mut next = range.end;
    while let Some(start) = (next..labels.len()).find(|&i| filled(i)) {
        let end = (start..labels.len()).find(|&i| !filled(i)).unwrap_or(labels.len());
        if start > range.end + 1 || labels[start..end].iter().any(|label| repeats(&range, label)) {
            break;
        }
        range.end = end;
        next = end;
    }
    range
}

/// Short labels are often explained above the table: "h    (2b)   graph".
fn legend(above: &[Vec<String>], label: &str) -> Option<String> {
    if label.is_empty() || label.chars().count() > 2 {
        return None;
    }
    let line = above.iter().find(|row| row.len() > 1 && row[0] == label)?;
    Some(ellipsis(&line[1..].join(" "), 60)).filter(|text| text.chars().any(char::is_alphabetic))
}

/// The section of a log that is about the user. Sections start with lines of the same shape that
/// differ only in digits, such as "# 123456 123456:".
pub fn section(text: &str, me: &Me) -> Option<Own> {
    let shape = |line: &str| -> String { line.trim_end().chars().map(|c| if c.is_ascii_digit() { '0' } else { c }).collect() };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.iter().position(|line| {
        line.len() < 100 && me.numbered_in(line) && {
            let wanted = shape(line);
            lines.iter().filter(|other| *other != line && shape(other) == wanted).take(2).count() == 2
        }
    })?;
    let wanted = shape(lines[start]);
    let end = (start + 1..lines.len()).find(|&i| shape(lines[i]) == wanted).unwrap_or(lines.len());
    let log: String = lines[start + 1..end].join("\n").trim().chars().take(LONGEST_SECTION).collect();
    Some(Own { cells: verdict(&log), log, ..Default::default() })
}

/// What a checker said, in a few words.
fn verdict(log: &str) -> Vec<(String, String)> {
    static ERROR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)[^/\\\s]*\s?\berror: .*$").unwrap());
    static FAILED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bfail(?:ed|ure)\b").unwrap());
    static NONE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b0 (?:tests? )?failed|failed:? 0\b").unwrap());
    let failed: Vec<&str> = log.lines().filter(|line| FAILED.is_match(line) && !NONE.is_match(line)).collect();
    let cell = |result: &str, why: String| vec![("result".to_owned(), result.to_owned()), ("why".to_owned(), why)];
    if failed.is_empty() {
        let passed = fold(log).contains("passed");
        return vec![("result".into(), if passed { "passed" } else { "see the log" }.into())];
    }
    let why = ERROR.find(log).map_or_else(
        || failed.iter().take(4).map(|line| line.trim().trim_start_matches(['=', '>', ' '])).collect::<Vec<_>>().join(" "),
        |error| error.as_str().to_owned(),
    );
    cell("failed", ellipsis(&why, LONGEST_VALUE))
}

/// What is different now, for a notification: "t03 7, sum 15 → 22".
pub fn changes(before: &[(String, String)], after: &[(String, String)]) -> String {
    let old = |i: usize, label: &str| {
        let same = if label.is_empty() { before.get(i) } else { before.iter().find(|(l, _)| l == label) };
        same.map(|(_, value)| value.as_str())
    };
    let part = |(i, (label, value)): (usize, &(String, String))| {
        let change = match old(i, label) {
            Some(was) if was == value => return None,
            Some(was) => format!("{was} → {value}"),
            None => value.clone(),
        };
        Some(format!("{label} {change}").trim().to_owned())
    };
    after.iter().enumerate().filter_map(part).collect::<Vec<_>>().join(", ")
}

/// "labs 3, tests 15"
pub fn line(cells: &[(String, String)]) -> String {
    changes(&[], cells)
}

/// "w08" for "Vysledky/logs/w08-all.log": the column in a table that the log belongs to.
pub fn column_of_log(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or_default();
    name.split(|c: char| !c.is_alphanumeric()).next().unwrap_or_default().to_lowercase()
}

/// The column of a table that a log disagrees with: the check passed, but there are no points.
pub fn disagreement<'a>(column: &str, log: &[(String, String)], tables: impl Iterator<Item = &'a [(String, String)]>) -> bool {
    let passed = log.first().is_some_and(|(_, result)| result == "passed");
    let zero = |value: &str| value.parse::<f64>() == Ok(0.0);
    passed && tables.flatten().any(|(label, value)| fold(label) == column && zero(value))
}

/// Refuses a number that would match anything.
pub fn check_number(number: &str) -> Result<()> {
    if !number.is_empty() && (number.len() < 4 || !number.chars().all(|c| c.is_ascii_alphanumeric())) {
        bail!("[me] number has to be your student number, at least 4 letters or digits");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> Me {
        Me::new("500021", "STUD - Ján Novák").unwrap()
    }

    fn cells(own: &Own) -> String {
        line(&own.cells)
    }

    #[test]
    fn columns_made_with_spaces() {
        let text = " os_cislo t01 t02 t03  sum\n   500011  10   7   4   21\n   500021   9   6   -   15\n   500031   1   2   3    6\n";
        let found = in_text(text, &me());
        assert_eq!(found.len(), 1);
        assert_eq!(cells(&found[0]), "t01 9, t02 6, t03 -, sum 15");
        assert!(in_text(text, &Me::new("50002", "").unwrap()).is_empty(), "part of a number is somebody else");
    }

    #[test]
    fn short_labels_are_explained() {
        let text = "x    poslane\na    (1b)   uloha jeden\nz    (10b)  spolu\n\nos_cislo  x    a    z\n500011    1    0    7\n500021    1    1    10\n";
        assert_eq!(cells(&in_text(text, &me())[0]), "poslane 1, (1b) uloha jeden 1, (10b) spolu 10");
    }

    #[test]
    fn separators_and_quotes() {
        let text = "Číslo;Meno;Body;Poznámka\n500011;Eva Malá;7,5;\n500021;\"Novák; Ján\";8,5;\"dobre, ale\"\n";
        assert_eq!(cells(&in_text(text, &me())[0]), "Body 8,5, Poznámka dobre, ale");
        // Without a number the name decides, and that is said.
        let found = in_text("Meno\tBody\nEva Malá\t7\nJán Novák\t9\n", &me());
        assert_eq!((cells(&found[0]).as_str(), found[0].by_name), ("Body 9", true));
        assert!(in_text("Na otázku odpovie Ján Novák alebo Eva Malá.\n", &me()).is_empty());
    }

    fn rows(text: &str) -> Rows {
        text.lines().map(|line| line.split('|').map(|c| c.trim().to_owned()).collect()).collect()
    }

    #[test]
    fn two_tables_side_by_side() {
        let sheet = rows(
            "sk01||||||sk02|||\n|Krúžok|Priezvisko|Meno|Osob. č.|Body||Krúžok|Priezvisko|Meno|Osob. č.|Body\n\
             1|5Z1|Malá|Eva|500011|3|1|5Z2|Novák|Ján|500021|8\n2|5Z1|Veľký|Ivan|500013|4|2|5Z2|Iný|Jozef|500014|5",
        );
        assert_eq!(cells(&pick(&sheet, &me(), false, false)[0]), "Krúžok 5Z2, Body 8");
        assert_eq!(cells(&pick(&sheet, &me(), true, false)[0]), "Krúžok 5Z2, Body 8");
    }

    #[test]
    fn names_in_one_or_two_columns() {
        let labs = rows("Dátum|Meno|Priezvisko|Počet labov\n2026-09-29|Eva|Malá|14\n2026-09-30|Ján|Novák|4\n2026-09-30|Ján|Malý|9");
        assert_eq!(cells(&pick(&labs, &me(), true, false)[0]), "Dátum 2026-09-30, Počet labov 4");
        assert_eq!(pick(&labs, &me(), true, false).len(), 1, "another Ján is not the user");
        let servers = rows("Server|IPv4|Kto|Test 1|Test 2\n|10.0.0.1|E. Malá||\n|10.0.0.2|Ján Novák|-|QoS");
        assert_eq!(cells(&pick(&servers, &me(), true, false)[0]), "IPv4 10.0.0.2, Test 1 -, Test 2 QoS");
    }

    const LOG: &str = "grade at 2026\n\n\n# 500011 500011:\nhash = 1\n===Check passed.\n\n\n# 500021 500021:\nhash = 2\n===Building.\n\
        Execute checker failed: `['ninja', 'x']` failed!\nC:/repos/500021/src/main.cpp:3:10: fatal error: runner.hpp: No such file or directory\n\n\n\
        # 500031 500031:\nhash = 3\n===Check passed.\n";

    #[test]
    fn section_of_a_log() {
        let own = section(LOG, &me()).unwrap();
        assert_eq!(own.cells[0].1, "failed");
        assert!(own.cells[1].1.ends_with("error: runner.hpp: No such file or directory"), "{:?}", own.cells);
        assert!(own.log.starts_with("hash = 2") && !own.log.contains("hash = 3"));
        let other = section(LOG, &Me::new("500011", "").unwrap()).unwrap();
        assert_eq!(other.cells, [("result".to_owned(), "passed".to_owned())]);
        assert!(section(LOG, &Me::new("500099", "").unwrap()).is_none());
    }

    #[test]
    fn points_missing_although_the_check_passed() {
        let pair = |label: &str, value: &str| (label.to_owned(), value.to_owned());
        let table = [pair("w05", "1"), pair("w06", "0"), pair("sum", "3")];
        let passed = [pair("result", "passed")];
        assert_eq!(column_of_log("Vysledky/logs/w06-all.log"), "w06");
        assert!(disagreement("w06", &passed, [&table[..]].into_iter()));
        assert!(!disagreement("w05", &passed, [&table[..]].into_iter()));
        assert!(!disagreement("w06", &[pair("result", "failed")], [&table[..]].into_iter()));
    }

    #[test]
    fn what_changed() {
        let pair = |label: &str, value: &str| (label.to_owned(), value.to_owned());
        let before = [pair("t02", "6"), pair("t03", "-"), pair("sum", "15")];
        let after = [pair("t02", "6"), pair("t03", "7"), pair("sum", "22"), pair("bonus", "1")];
        assert_eq!(changes(&before, &after), "t03 - → 7, sum 15 → 22, bonus 1");
        assert_eq!(changes(&after, &after), "");
    }
}
