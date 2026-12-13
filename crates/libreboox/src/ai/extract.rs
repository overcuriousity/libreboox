//! The text of an uploaded book, for the book summary (R§6): EPUB (the spine's documents in order,
//! tags stripped), PDF (`pdf-extract`), TXT (UTF-8, invalid bytes replaced).
//!
//! EPUB and PDF are parsed in a child process ([`text_isolated`] runs the hidden
//! `libreboox extract` subcommand, [`child_main`]): the parsers inflate streams without bounds and
//! may panic, so the child runs under an address-space limit ([`CHILD_MEMORY`]) and a CPU limit,
//! is killed after [`Runner::limit`] of wall-clock time, installs no logger (the parsers log text
//! of the file), and its stderr is discarded. The parent reads at most [`MAX_CHARS`] characters of
//! its output; any failure is [`ExtractError::Unreadable`]. TXT is read in process, bounded.
//!
//! EPUB reading is bounded too: at most [`EPUB_CAPS`] entries, spine items and decompressed bytes
//! in all (each entry at most [`ENTRY_MAX`]).

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use tokio::io::AsyncReadExt;

/// The text is cut after this many characters.
pub const MAX_CHARS: usize = 2_000_000;
/// The most bytes read from one EPUB entry (after decompression).
pub const ENTRY_MAX: u64 = 32 * 1024 * 1024;
/// The child's address-space limit.
pub const CHILD_MEMORY: u64 = 1024 * 1024 * 1024;
/// The child's CPU-time limit (seconds), a backstop to [`Runner::limit`].
pub const CHILD_CPU_SECS: u64 = 150;
/// The child's exit code when the file holds no text.
const EXIT_EMPTY: u8 = 3;
/// The child's exit code for every other failure.
const EXIT_FAILED: u8 = 2;

/// Limits on reading an EPUB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpubCaps {
    /// Zip entries in the file; more is unreadable.
    pub entries: usize,
    /// Spine items; more is unreadable.
    pub spine: usize,
    /// Decompressed bytes read across all entries; reading stops there.
    pub budget: u64,
}

pub const EPUB_CAPS: EpubCaps = EpubCaps { entries: 10_000, spine: 5_000, budget: 64 * 1024 * 1024 };

/// Why there is no text; each message is the sentence the tablet shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ExtractError {
    #[error("This format cannot be read.")]
    Unsupported,
    #[error("No text found in this file.")]
    Empty,
    #[error("This file could not be read.")]
    Unreadable,
}

/// How the child process is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runner {
    /// The libreboox binary to run as `<exe> extract --format <f> <path>`; `None`: the running
    /// executable (tests name the built binary).
    pub exe: Option<PathBuf>,
    /// The child is killed after this long.
    pub limit: Duration,
}

impl Default for Runner {
    fn default() -> Self {
        Self { exe: None, limit: Duration::from_secs(120) }
    }
}

fn normal(format: &str) -> String {
    format.trim().trim_start_matches('.').to_ascii_lowercase()
}

/// At most [`MAX_CHARS`] characters of `text`; whitespace only is [`ExtractError::Empty`].
fn finish(mut text: String) -> Result<String, ExtractError> {
    if let Some((i, _)) = text.char_indices().nth(MAX_CHARS) {
        text.truncate(i);
    }
    if text.trim().is_empty() {
        return Err(ExtractError::Empty);
    }
    Ok(text)
}

/// The text of the file at `path` in `format` (`epub`, `pdf`, `txt`; case and a leading dot
/// ignored), at most [`MAX_CHARS`] characters, parsed in this process. Whitespace-only text is
/// [`ExtractError::Empty`]. Blocking; the server uses [`text_isolated`].
pub fn text(path: &Path, format: &str) -> Result<String, ExtractError> {
    let text = match normal(format).as_str() {
        "epub" => epub(path, EPUB_CAPS)?,
        "pdf" => pdf(path)?,
        "txt" => txt(path)?,
        _ => return Err(ExtractError::Unsupported),
    };
    finish(text)
}

/// [`text`], with EPUB and PDF parsed in a child process (see the module docs).
pub async fn text_isolated(runner: &Runner, path: &Path, format: &str) -> Result<String, ExtractError> {
    let format = normal(format);
    match format.as_str() {
        "txt" => {
            let path = path.to_owned();
            tokio::task::spawn_blocking(move || text(&path, "txt")).await.map_err(|_| ExtractError::Unreadable)?
        }
        "epub" | "pdf" => child(runner, path, &format).await,
        _ => Err(ExtractError::Unsupported),
    }
}

async fn child(runner: &Runner, path: &Path, format: &str) -> Result<String, ExtractError> {
    let exe = match &runner.exe {
        Some(e) => e.clone(),
        None => std::env::current_exe().map_err(|_| ExtractError::Unreadable)?,
    };
    let mut child = tokio::process::Command::new(exe)
        .arg("extract")
        .arg("--format")
        .arg(format)
        .arg(path)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| ExtractError::Unreadable)?;
    let mut stdout = child.stdout.take().ok_or(ExtractError::Unreadable)?;
    let cap = MAX_CHARS as u64 * 4;
    // `Ok(None)`: the output reached the cap and the child was killed; else its exit status.
    let run = async {
        let mut out = Vec::new();
        (&mut stdout).take(cap).read_to_end(&mut out).await?;
        if out.len() as u64 >= cap {
            // Enough text: the rest is not needed.
            child.kill().await?;
            return Ok::<_, std::io::Error>((out, None));
        }
        Ok((out, Some(child.wait().await?)))
    };
    match tokio::time::timeout(runner.limit, run).await {
        // Cut at the cap: a character split there decodes as a trailing U+FFFD.
        Ok(Ok((out, None))) => finish(String::from_utf8_lossy(&out).trim_end_matches('\u{fffd}').to_owned()),
        Ok(Ok((out, Some(s)))) if s.success() => finish(String::from_utf8_lossy(&out).into_owned()),
        // Only an exit with the code, never a signal (abort, SIGXCPU, SIGSEGV), means "no text".
        Ok(Ok((_, Some(s)))) if s.code() == Some(i32::from(EXIT_EMPTY)) => Err(ExtractError::Empty),
        Ok(Ok(_)) => Err(ExtractError::Unreadable),
        Ok(Err(_)) | Err(_) => {
            let _ = child.kill().await;
            Err(ExtractError::Unreadable)
        }
    }
}

/// The hidden `libreboox extract` subcommand: limits itself, parses the file and writes its text
/// to stdout. Exit 0 with text, 3 when there is none, 2 on any other failure. No logger is
/// installed and nothing else is written.
pub fn child_main(path: &Path, format: &str) -> ExitCode {
    if !limit_child() {
        return ExitCode::from(EXIT_FAILED);
    }
    match text(path, format) {
        Ok(t) => {
            let mut out = std::io::stdout().lock();
            if out.write_all(t.as_bytes()).and_then(|()| out.flush()).is_err() {
                return ExitCode::from(EXIT_FAILED);
            }
            ExitCode::SUCCESS
        }
        Err(ExtractError::Empty) => ExitCode::from(EXIT_EMPTY),
        Err(_) => ExitCode::from(EXIT_FAILED),
    }
}

/// Limits this process to [`CHILD_MEMORY`] of address space and [`CHILD_CPU_SECS`] of CPU time
/// (never above the hard limits); `false` if a limit could not be set. The hidden child
/// subcommand `extract` calls it first.
pub fn limit_child() -> bool {
    limit_child_to(CHILD_MEMORY)
}

/// [`limit_child`] with `memory` bytes of address space instead (the child `annotate`, whose
/// limit grows with its input).
pub fn limit_child_to(memory: u64) -> bool {
    let limit = |r: rlimit::Resource, n: u64| {
        let (_, hard) = r.get()?;
        let n = n.min(hard);
        r.set(n, n)
    };
    limit(rlimit::Resource::AS, memory).is_ok() && limit(rlimit::Resource::CPU, CHILD_CPU_SECS).is_ok()
}

fn txt(path: &Path) -> Result<String, ExtractError> {
    let f = File::open(path).map_err(|_| ExtractError::Unreadable)?;
    let mut bytes = Vec::new();
    // A character is at most 4 bytes: this is enough for MAX_CHARS.
    f.take(MAX_CHARS as u64 * 4).read_to_end(&mut bytes).map_err(|_| ExtractError::Unreadable)?;
    let s = String::from_utf8_lossy(&bytes);
    Ok(s.strip_prefix('\u{feff}').unwrap_or(&s).to_owned())
}

fn pdf(path: &Path) -> Result<String, ExtractError> {
    // The parser panics on some broken files; a panic is an unreadable file.
    let path = path.to_owned();
    match std::panic::catch_unwind(move || pdf_extract::extract_text(&path)) {
        Ok(Ok(s)) => Ok(s),
        _ => Err(ExtractError::Unreadable),
    }
}

fn epub(path: &Path, caps: EpubCaps) -> Result<String, ExtractError> {
    let f = File::open(path).map_err(|_| ExtractError::Unreadable)?;
    let mut zip = zip::ZipArchive::new(BufReader::new(f)).map_err(|_| ExtractError::Unreadable)?;
    if zip.len() > caps.entries {
        return Err(ExtractError::Unreadable);
    }
    let mut budget = caps.budget;
    let container = entry(&mut zip, "META-INF/container.xml", &mut budget).ok_or(ExtractError::Unreadable)?;
    let opf_path = {
        let doc = roxmltree::Document::parse(&container).map_err(|_| ExtractError::Unreadable)?;
        let root = doc.descendants().find(|n| n.has_tag_name("rootfile")).ok_or(ExtractError::Unreadable)?;
        root.attribute("full-path").ok_or(ExtractError::Unreadable)?.to_owned()
    };
    let opf = entry(&mut zip, &opf_path, &mut budget).ok_or(ExtractError::Unreadable)?;
    let docs = spine(&opf, &opf_path, caps.spine)?;
    let mut out = String::new();
    for name in docs {
        if budget == 0 || out.len() > MAX_CHARS * 4 {
            break;
        }
        let Some(xhtml) = entry(&mut zip, &name, &mut budget) else {
            continue;
        };
        strip_tags(&xhtml, &mut out);
        out.push('\n');
    }
    Ok(out)
}

/// The zip entries of the spine's documents, in reading order; more than `max` is unreadable.
fn spine(opf: &str, opf_path: &str, max: usize) -> Result<Vec<String>, ExtractError> {
    let doc = roxmltree::Document::parse(opf).map_err(|_| ExtractError::Unreadable)?;
    let base = opf_path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let items: HashMap<&str, &str> = doc
        .descendants()
        .filter(|n| n.has_tag_name("item"))
        .filter_map(|n| Some((n.attribute("id")?, n.attribute("href")?)))
        .collect();
    let mut out = Vec::new();
    for r in doc.descendants().filter(|n| n.has_tag_name("itemref")) {
        if out.len() == max {
            return Err(ExtractError::Unreadable);
        }
        let Some(idref) = r.attribute("idref") else { continue };
        if let Some(href) = items.get(idref) {
            out.push(resolve(base, href));
        }
    }
    Ok(out)
}

/// `href` (percent-encoded, relative to the OPF's folder `base`) as a zip entry name.
fn resolve(base: &str, href: &str) -> String {
    let href = href.split('#').next().unwrap_or("");
    let href = percent_encoding::percent_decode_str(href).decode_utf8_lossy();
    let mut parts: Vec<&str> = base.split('/').filter(|s| !s.is_empty()).collect();
    for seg in href.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.iter().collect::<PathBuf>().to_string_lossy().replace('\\', "/")
}

/// One zip entry as text (invalid UTF-8 replaced): at most [`ENTRY_MAX`] bytes and what is left of
/// `budget`, which shrinks by the bytes read.
fn entry<R: Read + std::io::Seek>(zip: &mut zip::ZipArchive<R>, name: &str, budget: &mut u64) -> Option<String> {
    let f = zip.by_name(name).ok()?;
    let mut bytes = Vec::new();
    f.take(ENTRY_MAX.min(*budget)).read_to_end(&mut bytes).ok()?;
    *budget = budget.saturating_sub(bytes.len() as u64);
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Tags whose end (or start) ends a line of text.
const BLOCKS: &[&str] = &[
    "p",
    "div",
    "br",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "li",
    "tr",
    "blockquote",
    "section",
    "pre",
    "hr",
    "dd",
    "dt",
];

/// Appends the text of an (X)HTML document's body to `out`: tags removed, `script`, `style` and
/// `head` left out, entities decoded, a line break after each block, spaces collapsed.
fn strip_tags(html: &str, out: &mut String) {
    let mut rest = html;
    let mut skip: Option<&'static str> = None;
    let mut line = String::new();
    let flush = |line: &mut String, out: &mut String| {
        let t = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !t.is_empty() {
            out.push_str(&t);
            out.push('\n');
        }
        line.clear();
    };
    while !rest.is_empty() {
        let Some(lt) = rest.find('<') else {
            if skip.is_none() {
                line.push_str(&decode_entities(rest));
            }
            break;
        };
        if skip.is_none() {
            line.push_str(&decode_entities(&rest[..lt]));
        }
        rest = &rest[lt..];
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = after.find("-->").map_or("", |i| &after[i + 3..]);
            continue;
        }
        let end = rest.find('>').map_or(rest.len(), |i| i + 1);
        let tag = &rest[1..end.saturating_sub(1).max(1)];
        rest = &rest[end..];
        let closing = tag.starts_with('/');
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == ':')
            .collect::<String>()
            .to_ascii_lowercase();
        let name = name.rsplit(':').next().unwrap_or("").to_owned();
        if let Some(s) = skip {
            if closing && name == s {
                skip = None;
            }
            continue;
        }
        match name.as_str() {
            "script" | "style" | "head" | "title" if !closing && !tag.ends_with('/') => {
                skip = Some(match name.as_str() {
                    "script" => "script",
                    "style" => "style",
                    "head" => "head",
                    _ => "title",
                });
            }
            n if BLOCKS.contains(&n) => flush(&mut line, out),
            _ => line.push(' '),
        }
    }
    flush(&mut line, out);
}

/// Decodes the XML entities and the common HTML ones; unknown entities stay as written.
fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(semi) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..semi];
        let c = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            "mdash" => Some('\u{2014}'),
            "ndash" => Some('\u{2013}'),
            "hellip" => Some('\u{2026}'),
            n if n.starts_with("#x") || n.starts_with("#X") => {
                u32::from_str_radix(&n[2..], 16).ok().and_then(char::from_u32)
            }
            n if n.starts_with('#') => n[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match c {
            Some(c) => {
                out.push(if c == '\u{a0}' { ' ' } else { c });
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ai").join(name)
    }

    #[test]
    fn extract_epub_spine_order() {
        let t = text(&fixture("book.epub"), "EPUB").unwrap();
        let one = t.find("Chapter One").expect(&t);
        let two = t.find("Chapter Two").expect(&t);
        assert!(one < two, "spine order: {t}");
        assert!(t.contains("The keeper climbed the stairs & lit the lamp."), "{t}");
        assert!(t.contains("Fog rolled in from the sea \u{2014} slowly."), "{t}");
        assert!(t.contains("A ship answered with three short horns."), "{t}");
        for absent in ["<", "Head title", "color: red", "script text", "Not in the spine", "margin"] {
            assert!(!t.contains(absent), "{absent:?} in {t}");
        }
    }

    #[test]
    fn extract_pdf_text() {
        let t = text(&fixture("book.pdf"), ".pdf").unwrap();
        assert!(t.contains("The lighthouse keeper wrote in his log."), "{t}");
        assert!(t.contains("Second line of the page."), "{t}");
    }

    #[test]
    fn extract_txt_lossy() {
        let t = text(&fixture("book.txt"), "txt").unwrap();
        assert!(t.starts_with("The keeper\u{2019}s log, day one.\nCalm sea. "), "{t}");
        assert!(t.contains('\u{fffd}') && t.ends_with(" broken bytes.\n"), "{t}");
    }

    #[test]
    fn other_formats_empty_and_broken_files_fail() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x");
        std::fs::write(&p, "words").unwrap();
        assert_eq!(text(&p, "mobi"), Err(ExtractError::Unsupported));
        assert_eq!(ExtractError::Unsupported.to_string(), "This format cannot be read.");
        std::fs::write(&p, " \n\t ").unwrap();
        assert_eq!(text(&p, "txt"), Err(ExtractError::Empty));
        assert_eq!(ExtractError::Empty.to_string(), "No text found in this file.");
        std::fs::write(&p, "not a zip").unwrap();
        assert_eq!(text(&p, "epub"), Err(ExtractError::Unreadable));
        assert_eq!(text(&p, "pdf"), Err(ExtractError::Unreadable));
        assert_eq!(text(&dir.path().join("missing"), "txt"), Err(ExtractError::Unreadable));
    }

    #[test]
    fn long_text_is_cut_at_max_chars() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("long.txt");
        std::fs::write(&p, "\u{e9}".repeat(MAX_CHARS + 10)).unwrap();
        assert_eq!(text(&p, "txt").unwrap().chars().count(), MAX_CHARS);
    }

    /// An EPUB (stored, no compression) with `chapters` spine documents of `size` bytes each,
    /// and `extra` empty entries.
    fn crafted(dir: &Path, chapters: usize, size: usize, extra: usize) -> PathBuf {
        use zip::write::SimpleFileOptions;
        let p = dir.join(format!("c{chapters}-{size}-{extra}.epub"));
        let mut z = zip::ZipWriter::new(File::create(&p).unwrap());
        let o = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        z.start_file("META-INF/container.xml", o).unwrap();
        z.write_all(br#"<container><rootfiles><rootfile full-path="c.opf"/></rootfiles></container>"#).unwrap();
        let items: String = (0..chapters).map(|i| format!(r#"<item id="i{i}" href="{i}.html"/>"#)).collect();
        let refs: String = (0..chapters).map(|i| format!(r#"<itemref idref="i{i}"/>"#)).collect();
        z.start_file("c.opf", o).unwrap();
        z.write_all(format!("<package><manifest>{items}</manifest><spine>{refs}</spine></package>").as_bytes())
            .unwrap();
        for i in 0..chapters {
            z.start_file(format!("{i}.html"), o).unwrap();
            let body = format!("<p>CH{i} {}</p>", "x".repeat(size));
            z.write_all(body.as_bytes()).unwrap();
        }
        for i in 0..extra {
            z.start_file(format!("e{i}"), o).unwrap();
        }
        z.finish().unwrap();
        p
    }

    #[test]
    fn epub_caps_entries_spine_and_bytes() {
        let dir = tempfile::tempdir().unwrap();
        // The real caps: over 10 000 entries, over 5 000 spine items.
        let many = crafted(dir.path(), 1, 1, EPUB_CAPS.entries);
        assert_eq!(epub(&many, EPUB_CAPS), Err(ExtractError::Unreadable));
        assert!(epub(&crafted(dir.path(), 1, 1, EPUB_CAPS.entries - 3), EPUB_CAPS).is_ok());
        let long = crafted(dir.path(), EPUB_CAPS.spine + 1, 1, 0);
        assert_eq!(epub(&long, EPUB_CAPS), Err(ExtractError::Unreadable));
        assert!(epub(&crafted(dir.path(), EPUB_CAPS.spine, 1, 0), EPUB_CAPS).is_ok());
        // The byte budget across entries: reading stops when it is spent.
        let three = crafted(dir.path(), 3, 1000, 0);
        let caps = EpubCaps { budget: 1600, ..EPUB_CAPS };
        let t = epub(&three, caps).unwrap();
        assert!(t.contains("CH0") && t.contains("CH1") && !t.contains("CH2"), "{}", t.len());
        assert!(t.len() < 1600, "{}", t.len());
        assert!(epub(&three, EPUB_CAPS).unwrap().contains("CH2"));
    }

    /// Output cut at the cap inside a character keeps no trailing U+FFFD.
    #[tokio::test]
    async fn output_cut_at_the_cap_drops_a_split_character() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // One ASCII byte, then 3-byte characters forever: the cap (a multiple of 4) splits one.
        let exe = dir.path().join("flood.sh");
        std::fs::write(&exe, "#!/bin/sh\nprintf a\nwhile :; do printf '\\342\\202\\254\\342\\202\\254\\342\\202\\254\\342\\202\\254'; done\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runner = Runner { exe: Some(exe), limit: Duration::from_secs(60) };
        let t = text_isolated(&runner, dir.path(), "pdf").await.unwrap();
        assert!(t.starts_with("a\u{20ac}"), "{}", &t[..8]);
        assert!(!t.ends_with('\u{fffd}'));
        assert!(t.chars().skip(1).all(|c| c == '\u{20ac}'));
    }

    #[test]
    fn entities_and_paths() {
        assert_eq!(decode_entities("a &amp; b &#65;&#x42; &unknown; & c"), "a & b AB &unknown; & c");
        assert_eq!(resolve("OEBPS", "text/a%20b.xhtml#x"), "OEBPS/text/a b.xhtml");
        assert_eq!(resolve("OEBPS/text", "../c.xhtml"), "OEBPS/c.xhtml");
        assert_eq!(resolve("", "c.xhtml"), "c.xhtml");
    }
}
