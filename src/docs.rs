//! Text of PDF, Office and plain files. The text is cached, so nobody has to read a PDF twice.

use anyhow::{Context, Result, bail};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

const MAX_XML: u64 = 40 * 1024 * 1024;
/// A PDF with less text than this per page is most likely a scan.
const MIN_CHARS: usize = 40;

pub fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn text_path(hash: &str) -> PathBuf {
    crate::config::cache_dir().join("text").join(format!("{hash}.txt"))
}

/// The text of a file, from the cache when it was read before.
pub fn text_of(path: &Path) -> Result<String> {
    let hash = hash(&std::fs::read(path).with_context(|| format!("reading {}", path.display()))?);
    let cached = text_path(&hash);
    if let Ok(text) = std::fs::read_to_string(&cached) {
        return Ok(text);
    }
    let text = convert(path)?;
    if let Some(parent) = cached.parent() {
        crate::config::private_dir(parent)?;
    }
    std::fs::write(&cached, &text)?;
    Ok(text)
}

fn convert(path: &Path) -> Result<String> {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
    match extension.as_str() {
        "pdf" => pdf(path),
        "docx" => office(path, |name| name == "word/document.xml"),
        "pptx" => office(path, |name| name.starts_with("ppt/slides/slide") && name.ends_with(".xml")),
        "txt" | "md" | "csv" | "conf" | "json" => Ok(String::from_utf8_lossy(&std::fs::read(path)?).into_owned()),
        other => bail!("no text from .{other} files"),
    }
}

fn run(command: &mut Command) -> Result<Vec<u8>> {
    let name = command.get_program().to_string_lossy().into_owned();
    let output = command.output().with_context(|| format!("{name} is not installed"))?;
    if !output.status.success() {
        bail!("{name}: {}", String::from_utf8_lossy(&output.stderr).lines().next().unwrap_or("failed"));
    }
    Ok(output.stdout)
}

/// A PDF with its columns kept in place.
pub fn pdf_layout(path: &Path) -> Result<String> {
    let text = run(Command::new("pdftotext").args(["-enc", "UTF-8", "-layout"]).arg(path).arg("-"))?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

fn pdf(path: &Path) -> Result<String> {
    let text = run(Command::new("pdftotext").args(["-enc", "UTF-8"]).arg(path).arg("-"))?;
    let text = String::from_utf8_lossy(&text).into_owned();
    let pages = text.matches('\u{c}').count().max(1);
    let letters = text.chars().filter(|c| c.is_alphabetic()).count();
    if letters >= MIN_CHARS * pages.min(5) {
        return Ok(text);
    }
    Ok(ocr(path).unwrap_or(text))
}

/// Reads the first pages of a scan, when tesseract has a fitting language.
fn ocr(path: &Path) -> Result<String> {
    let languages = String::from_utf8_lossy(&run(Command::new("tesseract").arg("--list-langs"))?).into_owned();
    let usable: Vec<&str> = ["slk", "ces", "eng"].into_iter().filter(|l| languages.lines().any(|x| x == *l)).collect();
    if usable.is_empty() {
        bail!("no OCR language installed");
    }
    let folder = crate::config::cache_dir().join(format!("ocr-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&folder)?;
    let result = (|| {
        run(Command::new("pdftoppm").args(["-r", "200", "-l", "8", "-gray", "-png"]).arg(path).arg(folder.join("p")))?;
        let mut pages: Vec<PathBuf> = std::fs::read_dir(&folder)?.flatten().map(|e| e.path()).collect();
        pages.sort();
        let mut text = String::new();
        for page in pages {
            let out = run(Command::new("tesseract").arg(&page).arg("-").args(["-l", &usable.join("+")]))?;
            text.push_str(&String::from_utf8_lossy(&out));
            text.push('\u{c}');
        }
        Ok(text)
    })();
    let _ = std::fs::remove_dir_all(&folder);
    result
}

/// The tables of a Word document.
pub fn word_tables(path: &Path) -> Result<Vec<Vec<Vec<String>>>> {
    let part = |name: &str| Regex::new(&format!(r"(?s)<w:{name}[ >].*?</w:{name}>")).unwrap();
    let (tables, rows, cells) = (part("tbl"), part("tr"), part("tc"));
    let mut xml = String::new();
    zip::ZipArchive::new(std::fs::File::open(path)?)?.by_name("word/document.xml")?.take(MAX_XML).read_to_string(&mut xml)?;
    let text = |cell: regex::Match| crate::text::html_to_text(&cell.as_str().replace("</w:p>", " ")).trim().to_owned();
    let row = |row: regex::Match| cells.find_iter(row.as_str()).map(text).collect();
    Ok(tables.find_iter(&xml).map(|table| rows.find_iter(table.as_str()).map(row).collect()).collect())
}

fn office(path: &Path, wanted: impl Fn(&str) -> bool) -> Result<String> {
    static BREAK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"</(?:w|a):p>|<w:br/>|<w:tab/>").unwrap());
    let mut archive = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let mut names: Vec<String> = archive.file_names().flatten().map(|n| n.into_owned()).filter(|n| wanted(n)).collect();
    names.sort_by_key(|name| (name.chars().filter(char::is_ascii_digit).collect::<String>().parse::<u32>().unwrap_or(0), name.clone()));
    let mut text = String::new();
    for name in names {
        let mut xml = String::new();
        archive.by_name(&name)?.take(MAX_XML).read_to_string(&mut xml)?;
        let broken = BREAK.replace_all(&xml, "<br/>");
        text.push_str(&crate::text::html_to_text(&broken));
        text.push_str("\n\u{c}\n");
    }
    Ok(text)
}
