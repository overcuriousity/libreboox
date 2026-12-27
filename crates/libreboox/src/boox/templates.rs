//! The Template Hub: the page the notes app opens at `/templates/hub`, and the template files.
//!
//! The app's web view injects a `window.native` bridge; a template reaches Notes only when the page
//! calls `native.downloadLibrary(json)`. Each button carries that JSON (a `LibraryBean`, built here
//! with serde) in `data-library`, and the one same-origin script `hub.js` hands it over. The script
//! uses no other bridge call that reveals the account; the page loads nothing from another origin.

use askama::Template;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio_util::io::ReaderStream;

use super::template_store::{self as tstore, StoredTemplate};
use crate::app::{AppState, assets};

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'";

/// Everything but the unreserved characters is escaped in a link's path segment.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
/// RFC 5987 `attr-char`: what `filename*` may carry unescaped.
pub(super) const ATTR: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'!')
    .remove(b'#')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b'-')
    .remove(b'.')
    .remove(b'^')
    .remove(b'_')
    .remove(b'`')
    .remove(b'|')
    .remove(b'~');

/// One button on the page.
struct Item {
    id: String,
    /// Escaped for an element or attribute (see [`escape`]).
    title: String,
    /// The `LibraryBean` JSON, escaped for the `data-library` attribute.
    library: String,
}

/// The page's words in one language.
struct Copy {
    lang: &'static str,
    heading: &'static str,
    intro: &'static str,
    empty: &'static str,
    no_bridge: &'static str,
    add: &'static str,
    added: &'static str,
    retry: &'static str,
}

const EN: Copy = Copy {
    lang: "en",
    heading: "Templates",
    intro: "Tap Add to put a template into Notes.",
    empty: "No templates configured.",
    no_bridge: "Open this page from Notes on the tablet.",
    add: "Add",
    added: "Added",
    retry: "Retry",
};

const DE: Copy = Copy {
    lang: "de",
    heading: "Vorlagen",
    intro: "Tippe auf Hinzufügen, um eine Vorlage in Notizen zu übernehmen.",
    empty: "Keine Vorlagen eingerichtet.",
    no_bridge: "Öffne diese Seite in Notizen auf dem Tablet.",
    add: "Hinzufügen",
    added: "Hinzugefügt",
    retry: "Erneut",
};

#[derive(Template)]
#[template(path = "hub.html")]
struct Hub<'a> {
    c: &'a Copy,
    css: String,
    js: String,
    items: Vec<Item>,
}

/// What the notes app's `native.downloadLibrary` parses (fastjson2 `LibraryBean`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Library<'a> {
    id: &'a str,
    name: &'a str,
    #[serde(rename = "type")]
    kind: u8,
    resource_type: &'static str,
    version: i64,
    group_name: [Title<'a>; 1],
    deleted: bool,
    attachments: [Attachment<'a>; 1],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Attachment<'a> {
    unique_id: &'a str,
    name: &'a str,
    value: String,
    md5: &'a str,
    size: u64,
    format: &'static str,
    display_name: [Title<'a>; 1],
}

#[derive(Serialize)]
struct Title<'a> {
    locale: &'static str,
    value: &'a str,
}

/// Escaped text for an element or attribute value. Beyond the HTML specials, `:`, `#` and `=` are
/// character references too, so the bean's https URL and odd names do not read as links, colours or
/// handlers to `oc-check`. A browser decodes them before `dataset` returns the value, so the app gets
/// the JSON exactly.
fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + s.len() / 4);
    for c in s.chars() {
        match c {
            '&' => o.push_str("&#38;"),
            '<' => o.push_str("&#60;"),
            '>' => o.push_str("&#62;"),
            '"' => o.push_str("&#34;"),
            '\'' => o.push_str("&#39;"),
            ':' => o.push_str("&#58;"),
            '#' => o.push_str("&#35;"),
            '=' => o.push_str("&#61;"),
            c => o.push(c),
        }
    }
    o
}

/// `libreboox-` plus the first 16 hex characters of SHA-256 of the name: stable per name.
fn library_id(name: &str) -> String {
    let h = hex::encode(Sha256::digest(name.as_bytes()));
    format!("libreboox-{}", &h[..16])
}

fn item(base: &str, t: &StoredTemplate) -> Option<Item> {
    let id = library_id(&t.name);
    let title = t.title();
    let lib = Library {
        id: &id,
        name: &t.name,
        kind: 2,
        resource_type: "TEMPLATE",
        version: t.version,
        group_name: [Title { locale: "en", value: "libreboox" }],
        deleted: false,
        attachments: [Attachment {
            unique_id: &id,
            name: &t.name,
            value: format!("{base}/templates/files/{}", utf8_percent_encode(&t.name, SEGMENT)),
            md5: &t.md5,
            size: t.size,
            format: tstore::format(&t.name)?,
            display_name: [Title { locale: "en", value: title }],
        }],
    };
    let json = serde_json::to_string(&lib).ok()?;
    Some(Item { title: escape(&t.name), library: escape(&json), id })
}

/// German when the first language preference is German; anything else gets English.
fn german(headers: &HeaderMap) -> bool {
    let first = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(|t| t.split(';').next().unwrap_or("").trim().to_ascii_lowercase());
    first.is_some_and(|t| t == "de" || t.starts_with("de-"))
}

fn content_type(name: &str) -> Option<&'static str> {
    match tstore::format(name)? {
        "pdf" => Some("application/pdf"),
        _ => Some("image/png"),
    }
}

/// The live uploads, by name.
pub async fn hub(st: &AppState, method: &Method, headers: &HeaderMap) -> Response {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return method_not_allowed();
    }
    let Ok(mut listing) = st.templates.list().await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    listing.sort_by(|a, b| a.name.cmp(&b.name));
    let base = st.cfg.public_url.as_str().trim_end_matches('/');
    let Some(items) = listing.iter().map(|t| item(base, t)).collect::<Option<Vec<_>>>() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let page = Hub {
        c: if german(headers) { &DE } else { &EN },
        css: assets().0.url("hub.css"),
        js: assets().0.url("hub.js"),
        items,
    };
    let Ok(html) = page.render() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut res = html.into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::VARY, HeaderValue::from_static("accept-language"));
    res
}

/// `raw` is the path after `/templates/files/`, still percent-encoded. It must name one live
/// template, so a name with `/`, `..` or a NUL never matches anything. The bytes come from the file
/// the advertised MD5 was computed over.
pub async fn file(st: &AppState, method: &Method, raw: &str) -> Response {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return method_not_allowed();
    }
    let not_found = || StatusCode::NOT_FOUND.into_response();
    let Ok(name) = percent_decode_str(raw).decode_utf8() else {
        return not_found();
    };
    let t = match st.templates.get(&name).await {
        Ok(Some(t)) => t,
        Ok(None) => return not_found(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    serve(&t, method, Disposition::Attachment).await
}

/// How a template file is handed to the browser.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Shown in the browser (the owner's preview).
    Inline,
    /// Saved under its name.
    Attachment,
}

/// The template's bytes, with its type, length and name.
pub async fn serve(t: &StoredTemplate, method: &Method, disposition: Disposition) -> Response {
    let not_found = || StatusCode::NOT_FOUND.into_response();
    let (Some(ctype), Ok(f)) = (content_type(&t.name), tokio::fs::File::open(&t.file).await) else {
        return not_found();
    };
    let len = f.metadata().await.map(|m| m.len()).ok();
    let body = if *method == Method::HEAD { Body::empty() } else { Body::from_stream(ReaderStream::new(f)) };
    let mut res = Response::new(body);
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    if let Some(l) = len {
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(l));
    }
    let kind = if disposition == Disposition::Inline { "inline" } else { "attachment" };
    let disp = format!("{kind}; filename*=UTF-8''{}", utf8_percent_encode(&t.name, ATTR));
    if let Ok(v) = HeaderValue::from_str(&disp) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

pub(super) fn method_not_allowed() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET, HEAD")]).into_response()
}
