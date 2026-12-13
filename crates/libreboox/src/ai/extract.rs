//! The text of an uploaded book, for the book summary (R§6): EPUB (the spine's documents in order,
//! tags stripped), PDF (`pdf-extract`), TXT (UTF-8, invalid bytes replaced).
//!
//! Every reader is bounded: an EPUB entry is read up to [`ENTRY_MAX`] bytes, and the text stops
//! after [`MAX_CHARS`] characters (more than the summary takes, so a longer book is still seen as
//! too long). Blocking: run it with `tokio::task::spawn_blocking`.

use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

/// The text is cut after this many characters.
pub const MAX_CHARS: usize = 2_000_000;
/// The most bytes read from one EPUB entry (after decompression).
pub const ENTRY_MAX: u64 = 32 * 1024 * 1024;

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

/// The text of the file at `path` in `format` (`epub`, `pdf`, `txt`; case and a leading dot
/// ignored), at most [`MAX_CHARS`] characters. Whitespace-only text is [`ExtractError::Empty`].
pub fn text(path: &Path, format: &str) -> Result<String, ExtractError> {
    let format = format.trim().trim_start_matches('.').to_ascii_lowercase();
    let mut text = match format.as_str() {
        "epub" => epub(path)?,
        "pdf" => pdf(path)?,
        "txt" => txt(path)?,
        _ => return Err(ExtractError::Unsupported),
    };
    if let Some((i, _)) = text.char_indices().nth(MAX_CHARS) {
        text.truncate(i);
    }
    if text.trim().is_empty() {
        return Err(ExtractError::Empty);
    }
    Ok(text)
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
    // The parser panics on some broken files; a panic is an unreadable file, not a crash.
    let path = path.to_owned();
    match std::panic::catch_unwind(move || pdf_extract::extract_text(&path)) {
        Ok(Ok(s)) => Ok(s),
        _ => Err(ExtractError::Unreadable),
    }
}

fn epub(path: &Path) -> Result<String, ExtractError> {
    let f = File::open(path).map_err(|_| ExtractError::Unreadable)?;
    let mut zip = zip::ZipArchive::new(BufReader::new(f)).map_err(|_| ExtractError::Unreadable)?;
    let container = entry(&mut zip, "META-INF/container.xml").ok_or(ExtractError::Unreadable)?;
    let opf_path = {
        let doc = roxmltree::Document::parse(&container).map_err(|_| ExtractError::Unreadable)?;
        let root = doc.descendants().find(|n| n.has_tag_name("rootfile")).ok_or(ExtractError::Unreadable)?;
        root.attribute("full-path").ok_or(ExtractError::Unreadable)?.to_owned()
    };
    let opf = entry(&mut zip, &opf_path).ok_or(ExtractError::Unreadable)?;
    let docs = spine(&opf, &opf_path)?;
    let mut out = String::new();
    for name in docs {
        let Some(xhtml) = entry(&mut zip, &name) else {
            continue;
        };
        strip_tags(&xhtml, &mut out);
        out.push('\n');
        if out.len() > MAX_CHARS * 4 {
            break;
        }
    }
    Ok(out)
}

/// The zip entries of the spine's documents, in reading order.
fn spine(opf: &str, opf_path: &str) -> Result<Vec<String>, ExtractError> {
    let doc = roxmltree::Document::parse(opf).map_err(|_| ExtractError::Unreadable)?;
    let base = opf_path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let items: Vec<(&str, &str)> = doc
        .descendants()
        .filter(|n| n.has_tag_name("item"))
        .filter_map(|n| Some((n.attribute("id")?, n.attribute("href")?)))
        .collect();
    let mut out = Vec::new();
    for r in doc.descendants().filter(|n| n.has_tag_name("itemref")) {
        let Some(idref) = r.attribute("idref") else { continue };
        if let Some((_, href)) = items.iter().find(|(id, _)| *id == idref) {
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

/// One zip entry as text (invalid UTF-8 replaced), at most [`ENTRY_MAX`] bytes.
fn entry<R: Read + std::io::Seek>(zip: &mut zip::ZipArchive<R>, name: &str) -> Option<String> {
    let f = zip.by_name(name).ok()?;
    let mut bytes = Vec::new();
    f.take(ENTRY_MAX).read_to_end(&mut bytes).ok()?;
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

    #[test]
    fn entities_and_paths() {
        assert_eq!(decode_entities("a &amp; b &#65;&#x42; &unknown; & c"), "a & b AB &unknown; & c");
        assert_eq!(resolve("OEBPS", "text/a%20b.xhtml#x"), "OEBPS/text/a b.xhtml");
        assert_eq!(resolve("OEBPS/text", "../c.xhtml"), "OEBPS/c.xhtml");
        assert_eq!(resolve("", "c.xhtml"), "c.xhtml");
    }
}
