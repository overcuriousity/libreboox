//! Text recognition (OCR) of a page image with the server's own Tesseract, for NeoReader's online
//! OCR (`boox::ai::ocr`). Tesseract runs as a child process per page: the PNG goes in on stdin, hOCR
//! with a box per character comes back on stdout. Nothing is written to disk and nothing is sent
//! anywhere. The tablet names no language, so the owner chooses them (`AiSettings::ocr`).

use std::ffi::OsString;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Semaphore;

/// Largest page accepted, in pixels: a 13.3" tablet page at 1.5 times its size has about 16 million.
const MAX_PIXELS: u64 = 40_000_000;
/// Most hOCR read for one page (a dense page has about 1 MiB).
const MAX_OUTPUT: u64 = 32 * 1024 * 1024;
/// Listing the languages takes milliseconds.
const LIST_LIMIT: Duration = Duration::from_secs(5);
/// One page at a time: Tesseract already uses several cores for one.
static PAGES: Semaphore = Semaphore::const_new(1);

/// How Tesseract is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runner {
    /// Looked up on `PATH` unless it is a path (tests name a script).
    pub exe: OsString,
    /// A page is given up after this long, waiting included; the tablet stops listening after 60 s.
    pub limit: Duration,
}

impl Default for Runner {
    fn default() -> Self {
        Self { exe: "tesseract".into(), limit: Duration::from_secs(50) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OcrError {
    /// Tesseract could not be started: not installed, or not on `PATH`.
    Missing,
    /// Not a PNG, or too large.
    Image,
    /// Tesseract took too long.
    Timeout,
    /// Tesseract failed (a language that is no longer installed, for one) or its answer is unreadable.
    Failed,
}

impl OcrError {
    /// For a log line.
    pub fn kind(self) -> &'static str {
        match self {
            Self::Missing => "tesseract-missing",
            Self::Image => "image",
            Self::Timeout => "timeout",
            Self::Failed => "tesseract-failed",
        }
    }
}

/// A character (or a space) and its box in image pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct Char {
    pub text: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// 0 to 1.
    pub score: f32,
}

/// One recognised line, its spaces included as characters.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Line {
    pub chars: Vec<Char>,
}

impl Line {
    pub fn text(&self) -> String {
        self.chars.iter().map(|c| c.text.as_str()).collect()
    }
}

/// A language name as `tesseract --list-langs` prints it (`deu`, `chi_sim`, `script/Latin`). Names
/// become a command argument, so nothing else is accepted.
pub fn is_language(s: &str) -> bool {
    s.len() <= 64
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'/'))
}

fn command(runner: &Runner) -> Command {
    let mut c = Command::new(&runner.exe);
    c.env_clear().stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    for name in ["PATH", "TESSDATA_PREFIX"] {
        if let Some(v) = std::env::var_os(name) {
            c.env(name, v);
        }
    }
    c
}

/// The installed languages, sorted.
pub async fn languages(runner: &Runner) -> Result<Vec<String>, OcrError> {
    let run = command(runner).arg("--list-langs").output();
    let out = match tokio::time::timeout(LIST_LIMIT, run).await {
        Ok(Ok(out)) => out,
        Ok(Err(_)) => return Err(OcrError::Missing),
        Err(_) => return Err(OcrError::Timeout),
    };
    if !out.status.success() {
        return Err(OcrError::Failed);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // `osd` and `equ` detect orientation and formulas; they read no text. The heading has spaces.
    let mut langs: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| is_language(l) && !matches!(*l, "osd" | "equ"))
        .map(Into::into)
        .collect();
    langs.sort();
    langs.dedup();
    Ok(langs)
}

/// The size a PNG declares; `None` when it is no PNG.
fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    let ihdr = png.strip_prefix(b"\x89PNG\r\n\x1a\n")?.get(4..)?.strip_prefix(b"IHDR")?;
    let n = |i: usize| ihdr.get(i..i + 4)?.try_into().ok().map(u32::from_be_bytes);
    Some((n(0)?, n(4)?))
}

/// The lines of the page `png` shows, read in `languages` (at least one).
pub async fn read_page(runner: &Runner, png: &[u8], languages: &[String]) -> Result<Vec<Line>, OcrError> {
    let (w, h) = png_size(png).ok_or(OcrError::Image)?;
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(OcrError::Image);
    }
    if languages.is_empty() || !languages.iter().all(|l| is_language(l)) {
        return Err(OcrError::Failed);
    }
    // Dropping the future on a timeout kills the child.
    let hocr = tokio::time::timeout(runner.limit, async {
        let _one = PAGES.acquire().await.map_err(|_| OcrError::Failed)?;
        run(runner, png, languages).await
    })
    .await
    .map_err(|_| OcrError::Timeout)??;
    parse(&hocr)
}

async fn run(runner: &Runner, png: &[u8], languages: &[String]) -> Result<String, OcrError> {
    let mut child = command(runner)
        .args(["stdin", "stdout", "-l", &languages.join("+"), "-c", "hocr_char_boxes=1", "hocr"])
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|_| OcrError::Missing)?;
    let mut stdin = child.stdin.take().ok_or(OcrError::Failed)?;
    let stdout = child.stdout.take().ok_or(OcrError::Failed)?;
    let mut out = Vec::new();
    // A child that stops reading early breaks the pipe; its exit status tells why.
    let feed = async {
        let _ = stdin.write_all(png).await;
        drop(stdin);
    };
    let mut stdout = stdout.take(MAX_OUTPUT);
    let ((), read) = tokio::join!(feed, stdout.read_to_end(&mut out));
    read.map_err(|_| OcrError::Failed)?;
    if out.len() as u64 >= MAX_OUTPUT || !child.wait().await.map_err(|_| OcrError::Failed)?.success() {
        return Err(OcrError::Failed);
    }
    String::from_utf8(out).map_err(|_| OcrError::Failed)
}

/// Scripts written without spaces between words: Tesseract still splits their lines into words.
fn unspaced(s: &str) -> bool {
    s.chars().all(|c| matches!(c, '\u{3000}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ff00}'..='\u{ffef}'))
}

/// A space right after `c`, as narrow as the ones the tablet adds itself.
fn space_after(c: &Char) -> Char {
    Char { text: " ".into(), x: c.x + c.width, y: c.y, width: 2, height: c.height, score: c.score }
}

/// Reads `x_bboxes left top right bottom; x_conf percent`.
fn character(n: roxmltree::Node<'_, '_>) -> Option<Char> {
    let text = n.text()?.trim();
    let mut parts = n.attribute("title")?.split(';').map(str::trim);
    let mut boxes = parts.next()?.strip_prefix("x_bboxes ")?.split(' ').map(|v| v.parse::<i32>().ok());
    let (l, t, r, b) = (boxes.next()??, boxes.next()??, boxes.next()??, boxes.next()??);
    let conf = parts.find_map(|p| p.strip_prefix("x_conf ")?.parse::<f32>().ok()).unwrap_or(0.0);
    let score = (conf / 100.0).clamp(0.0, 1.0);
    (!text.is_empty()).then(|| Char {
        text: text.into(),
        x: l,
        y: t,
        width: (r - l).max(0),
        height: (b - t).max(0),
        score,
    })
}

/// The lines of an hOCR page made with `hocr_char_boxes`. Words are separated by a space, and a line
/// ends in one unless it ends in a hyphen, so text selected across lines keeps its words apart.
fn parse(hocr: &str) -> Result<Vec<Line>, OcrError> {
    let options = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
    let doc = roxmltree::Document::parse_with_options(hocr, options).map_err(|_| OcrError::Failed)?;
    let class = |n: &roxmltree::Node<'_, '_>, c: &str| n.attribute("class") == Some(c);
    let mut lines: Vec<Line> = Vec::new();
    // Headings and captions have line classes of their own: whatever holds words is a line.
    let mut parent = None;
    for word in doc.descendants().filter(|n| class(n, "ocrx_word")) {
        let chars: Vec<Char> = word.descendants().filter(|n| class(n, "ocrx_cinfo")).filter_map(character).collect();
        let Some(first) = chars.first() else { continue };
        if lines.is_empty() || parent != word.parent() {
            parent = word.parent();
            lines.push(Line::default());
        }
        let Some(line) = lines.last_mut() else { continue };
        if let Some(last) = line.chars.last()
            && !(unspaced(&last.text) && unspaced(&first.text))
        {
            let space = space_after(last);
            line.chars.push(space);
        }
        line.chars.extend(chars);
    }
    for line in &mut lines {
        if let Some(last) = line.chars.last()
            && !matches!(last.text.as_str(), "-" | "\u{2010}" | "\u{ad}")
            && !unspaced(&last.text)
        {
            let space = space_after(last);
            line.chars.push(space);
        }
    }
    Ok(lines)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn page(body: &str) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Transitional//EN\"\n \"http://www.w3.org/TR/xhtml1/DTD/xhtml1-transitional.dtd\">\n<html xmlns=\"http://www.w3.org/1999/xhtml\"><body><div class='ocr_page'><p class='ocr_par'>{body}</p></div></body></html>"
        )
    }

    /// A word whose characters are 10 wide and 20 high, from `x`.
    fn word(text: &str, x: i32) -> String {
        let cs: String = text
            .chars()
            .enumerate()
            .map(|(i, c)| {
                let l = x + 10 * i as i32;
                let c = if c == '&' { "&amp;".to_owned() } else { c.to_string() };
                format!("<span class='ocrx_cinfo' title='x_bboxes {l} 5 {} 25; x_conf 98.5'>{c}</span>", l + 10)
            })
            .collect();
        format!("<span class='ocrx_word' title='bbox 0 0 1 1; x_wconf 95'>{cs}</span>\n")
    }

    fn texts(hocr: &str) -> Vec<String> {
        parse(hocr).unwrap().iter().map(Line::text).collect()
    }

    #[test]
    fn hocr_becomes_lines_of_boxed_characters() {
        let hocr = page(&format!(
            "<span class='ocr_header'>{}</span><span class='ocr_line'>{}{}</span><span class='ocr_line'>{}</span>",
            word("Ä&B", 0),
            word("ein", 0),
            word("Wort-", 50),
            word("teil", 0)
        ));
        assert_eq!(texts(&hocr), ["Ä&B ", "ein Wort-", "teil "]);
        let lines = parse(&hocr).unwrap();
        let c = &lines[1].chars;
        assert_eq!(c[0], Char { text: "e".into(), x: 0, y: 5, width: 10, height: 20, score: 0.985 });
        assert_eq!((c[3].text.as_str(), c[3].x, c[3].width), (" ", 30, 2));
        assert_eq!((c[4].text.as_str(), c[4].x), ("W", 50));
    }

    #[test]
    fn scripts_without_spaces_get_none() {
        let hocr =
            page(&format!("<span class='ocr_line'>{}{}{}</span>", word("読書", 0), word("時間", 30), word("ok", 60)));
        assert_eq!(texts(&hocr), ["読書時間 ok "]);
    }

    #[test]
    fn an_empty_page_has_no_lines_and_garbage_is_refused() {
        assert_eq!(parse(&page("")).unwrap(), []);
        assert_eq!(parse("not hocr"), Err(OcrError::Failed));
    }

    #[test]
    fn language_names_cannot_be_options_or_paths() {
        for ok in ["deu", "chi_sim", "script/Latin", "deu-frak"] {
            assert!(is_language(ok), "{ok}");
        }
        for bad in ["", "-c", "/etc/x", "../x", "deu+eng", "a b", "List of available languages (2):"] {
            assert!(!is_language(bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn only_a_png_of_a_sane_size_is_read() {
        let runner = Runner { exe: "/nonexistent/tesseract".into(), ..Runner::default() };
        let png = |w: u32, h: u32| {
            [b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".as_slice(), &w.to_be_bytes(), &h.to_be_bytes(), b"\x08\0\0\0\0"].concat()
        };
        let de = ["deu".to_owned()];
        assert_eq!(read_page(&runner, b"\xff\xd8\xff\xe0JFIF", &de).await, Err(OcrError::Image));
        assert_eq!(read_page(&runner, &png(0, 10), &de).await, Err(OcrError::Image));
        assert_eq!(read_page(&runner, &png(10_000, 10_000), &de).await, Err(OcrError::Image));
        assert_eq!(read_page(&runner, &png(100, 100), &[]).await, Err(OcrError::Failed));
        assert_eq!(read_page(&runner, &png(100, 100), &de).await, Err(OcrError::Missing));
        assert_eq!(languages(&runner).await, Err(OcrError::Missing));
    }
}
