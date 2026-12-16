//! Text helpers: folding for matching, HTML to text, plain ASCII output.

use regex::Regex;
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;

/// Lowercases and removes diacritics, one output char per input char, so char offsets in the
/// folded text are valid in the (NFC) original.
pub fn fold(text: &str) -> String {
    text.chars().map(fold_char).collect()
}

fn fold_char(c: char) -> char {
    let base = std::iter::once(c).nfd().next().unwrap_or(c);
    let base = match base {
        'đ' | 'Đ' => 'd',
        'ł' | 'Ł' => 'l',
        'ø' | 'Ø' => 'o',
        '\u{a0}' | '\u{202f}' | '\t' | '\r' => ' ',
        '–' | '—' | '‑' => '-',
        other => other,
    };
    base.to_lowercase().next().unwrap_or(base)
}

pub fn nfc(text: &str) -> String {
    text.nfc().collect()
}

/// Removes diacritics and typographic characters but keeps the case, for outgoing replies.
pub fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.nfd() {
        match c {
            '\u{300}'..='\u{36f}' => {}
            '“' | '”' | '„' | '«' | '»' => out.push('"'),
            '‘' | '’' | '‚' => out.push('\''),
            '–' | '—' | '‑' => out.push('-'),
            '…' => out.push_str("..."),
            '\u{a0}' | '\u{202f}' => out.push(' '),
            'đ' => out.push('d'),
            'Đ' => out.push('D'),
            'ł' => out.push('l'),
            'Ł' => out.push('L'),
            other => out.push(other),
        }
    }
    out.trim().to_owned()
}

static BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<br\s*/?>|</(?:p|div|li|tr|h[1-6]|pre|blockquote|codeblock)>").unwrap()
});
static CELL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</t[dh]>").unwrap());
static ITEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<li[^>]*>").unwrap());
static EMOJI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?is)<emoji[^>]*?alt="([^"]*)"[^>]*>(?:</emoji>)?"#).unwrap());
static IMAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)<img\b[^>]*>").unwrap());
static QUOTE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<blockquote[^>]*>.*?</blockquote>").unwrap());
static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]*>").unwrap());
static ENTITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"&(#x[0-9a-fA-F]+|#\d+|[a-zA-Z]+);").unwrap());
static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t\u{a0}]+").unwrap());
static LINES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*\n\s*").unwrap());

pub fn html_to_text(html: &str) -> String {
    let html = html.replace(['\n', '\r'], " ");
    let html = QUOTE.replace_all(&html, "");
    let html = EMOJI.replace_all(&html, "$1");
    // Nobody reads pictures here, so at least say that there is one.
    let html = IMAGE.replace_all(&html, " [picture] ");
    let html = BLOCK.replace_all(&html, "\n");
    let html = CELL.replace_all(&html, " | ");
    let html = ITEM.replace_all(&html, "\n• ");
    let text = TAG.replace_all(&html, "");
    let text = ENTITY.replace_all(&text, |caps: &regex::Captures| entity(&caps[1]));
    let text = SPACES.replace_all(&text, " ");
    nfc(LINES.replace_all(&text, "\n").trim())
}

fn entity(name: &str) -> String {
    if let Some(hex) = name.strip_prefix("#x") {
        return u32::from_str_radix(hex, 16).ok().and_then(char::from_u32).map(String::from).unwrap_or_default();
    }
    if let Some(dec) = name.strip_prefix('#') {
        return dec.parse().ok().and_then(char::from_u32).map(String::from).unwrap_or_default();
    }
    match name {
        "nbsp" => " ", "amp" => "&", "lt" => "<", "gt" => ">", "quot" => "\"", "apos" => "'",
        "ndash" => "–", "mdash" => "—", "hellip" => "…", "bdquo" => "„", "ldquo" => "“", "rdquo" => "”",
        "aacute" => "á", "eacute" => "é", "iacute" => "í", "oacute" => "ó", "uacute" => "ú", "yacute" => "ý",
        "ocirc" => "ô", "auml" => "ä", "scaron" => "š",
        "Aacute" => "Á", "Eacute" => "É", "Iacute" => "Í", "Oacute" => "Ó", "Uacute" => "Ú", "Yacute" => "Ý",
        "Scaron" => "Š",
        _ => " ",
    }
    .to_owned()
}

pub fn ellipsis(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max).collect();
    let cut = cut.rsplit_once(' ').map(|(head, _)| head.to_owned()).filter(|h| h.chars().count() > max / 2).unwrap_or(cut);
    format!("{}…", cut.trim_end_matches([',', '.', ' ']))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_keeps_char_count() {
        let source = "Najneskôr ŽLTÝ – kôň\u{a0}Ďuračík";
        assert_eq!(fold(source).chars().count(), source.chars().count());
        assert_eq!(fold(source), "najneskor zlty - kon duracik");
    }

    #[test]
    fn plain_has_no_diacritics() {
        assert_eq!(plain("Čau, môžeš „hneď“ – ďakujem…"), "Cau, mozes \"hned\" - dakujem...");
    }

    #[test]
    fn html_is_flattened() {
        let html = r#"<p>Dobrý&nbsp;deň <at id="0">ALG</at></p><ul><li>a &amp; b</li></ul><emoji alt="👍"></emoji>"#;
        assert_eq!(html_to_text(html), "Dobrý deň ALG\n• a & b\n👍");
        assert_eq!(html_to_text("<p>&nbsp;</p><p><img src=\"x\"></p>"), "[picture]");
    }
}
