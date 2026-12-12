//! The Template Hub: the page the notes app opens at `/templates/hub`, and the owner's template files
//! it links to. The page has no script (the app hands its web view a token bridge, so none may run)
//! and sets its own CSP; the stylesheet is an embedded asset served from quire's own origin.

use std::path::{Path, PathBuf};

use askama::Template;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use tokio_util::io::ReaderStream;

use crate::app::{AppState, assets};
use crate::settings::TemplateSource;

const CSP: &str = "default-src 'none'; style-src 'self'; img-src 'self'";

/// Everything but the unreserved characters is escaped in a link's path segment.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
/// RFC 5987 `attr-char`: what `filename*` may carry unescaped.
const ATTR: &AsciiSet = &NON_ALPHANUMERIC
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

struct Entry {
    name: String,
    href: String,
}

#[derive(Template)]
#[template(path = "hub.html")]
struct Hub<'a> {
    lang: &'a str,
    heading: &'a str,
    intro: &'a str,
    empty: &'a str,
    css: String,
    files: Vec<Entry>,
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
    let (_, ext) = name.rsplit_once('.')?;
    match ext.to_ascii_lowercase().as_str() {
        "pdf" => Some("application/pdf"),
        "png" => Some("image/png"),
        _ => None,
    }
}

/// The owner's local template directory. A Nextcloud source is resolved in a later task and
/// lists nothing until then, like no source at all.
fn local_dir(st: &AppState) -> Option<PathBuf> {
    match &st.settings.current().templates {
        TemplateSource::Local(dir) => Some(dir.clone()),
        TemplateSource::None | TemplateSource::Nextcloud { .. } => None,
    }
}

/// The regular `.pdf`/`.png` files directly in `dir`, by name. Symlinks are not followed (the file
/// type comes from the directory entry itself), so nothing outside the directory is listed.
pub(crate) async fn list(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else {
        return names;
    };
    while let Ok(Some(e)) = rd.next_entry().await {
        let is_file = e.file_type().await.is_ok_and(|t| t.is_file());
        if let (true, Ok(name)) = (is_file, e.file_name().into_string())
            && content_type(&name).is_some()
        {
            names.push(name);
        }
    }
    names.sort();
    names
}

pub async fn hub(st: &AppState, method: &Method, headers: &HeaderMap) -> Response {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return method_not_allowed();
    }
    let de = german(headers);
    let names = match local_dir(st) {
        Some(dir) => list(&dir).await,
        None => Vec::new(),
    };
    let files = names
        .into_iter()
        .map(|name| {
            let href = format!("/templates/files/{}", utf8_percent_encode(&name, SEGMENT));
            Entry { name, href }
        })
        .collect();
    let page = if de {
        Hub {
            lang: "de",
            heading: "Vorlagen",
            intro: "Tippe auf eine Vorlage, um sie herunterzuladen, und importiere sie dann in Notizen.",
            empty: "Keine Vorlagen eingerichtet.",
            css: assets().0.url("hub.css"),
            files,
        }
    } else {
        Hub {
            lang: "en",
            heading: "Templates",
            intro: "Tap a template to download it, then import it in Notes.",
            empty: "No templates configured.",
            css: assets().0.url("hub.css"),
            files,
        }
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

/// `raw` is the path after `/templates/files/`, still percent-encoded. It must name one listed file,
/// so a name with `/`, `..` or a NUL never matches anything.
pub async fn file(st: &AppState, method: &Method, raw: &str) -> Response {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return method_not_allowed();
    }
    let not_found = || StatusCode::NOT_FOUND.into_response();
    let (Some(dir), Ok(name)) = (local_dir(st), percent_decode_str(raw).decode_utf8()) else {
        return not_found();
    };
    let (Some(ctype), true) = (content_type(&name), list(&dir).await.iter().any(|n| *n == name)) else {
        return not_found();
    };
    let Ok(f) = tokio::fs::File::open(dir.join(&*name)).await else {
        return not_found();
    };
    let len = f.metadata().await.map(|m| m.len()).ok();
    let mut res = Response::new(Body::from_stream(ReaderStream::new(f)));
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    if let Some(l) = len {
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(l));
    }
    let disp = format!("attachment; filename*=UTF-8''{}", utf8_percent_encode(&name, ATTR));
    if let Ok(v) = HeaderValue::from_str(&disp) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn method_not_allowed() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET, HEAD")]).into_response()
}
