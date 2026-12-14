//! Integrations → Templates: the owner's uploaded templates (PDF or PNG, at most 64 MiB each),
//! which the Template Hub offers the tablet. Each can be previewed (a PNG in a dialog, a PDF in a
//! new tab), downloaded, replaced by uploading its name again (Undo) and removed (Undo, then the
//! Removed list for 30 days).
//! See [`crate::boox::template_store`].

use askama::Template;
use axum::Router;
use axum::extract::multipart::MultipartRejection;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::Method;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use oc_kit::trash::undo_notice;
use oc_kit::ui::{Html, HxAttrs, Notice};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use time::OffsetDateTime;

use super::{Ctx, everyday};
use crate::app::AppState;
use crate::boox::template_store::{StoredTemplate, title};
use crate::boox::templates::{Disposition, serve};
use crate::error::Error;

pub const PAGE: &str = "/integrations/templates";
/// The largest upload request (several templates at once).
pub const MAX_BATCH: usize = 512 * 1024 * 1024;

/// Everything but the unreserved characters is escaped in a route's path segment.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(PAGE, get(page))
        .route("/integrations/templates/upload", post(upload).layer(DefaultBodyLimit::disable()))
        .route("/integrations/templates/{name}/file", get(file))
        .route("/integrations/templates/{name}/remove", post(remove))
        .route("/integrations/templates/restore/{token}", post(restore))
        .route("/integrations/templates/undo-replace/{token}", post(undo_replace))
}

/// The Integrations overview's line: how many templates the Template Hub offers.
pub async fn summary(st: &AppState) -> Result<String, Error> {
    Ok(match st.templates.list().await?.len() {
        0 => "No templates yet".to_owned(),
        1 => "1 template on the Template Hub".to_owned(),
        n => format!("{n} templates on the Template Hub"),
    })
}

struct Item {
    /// Unique on the page (the row's id).
    n: i64,
    title: String,
    /// `PDF · 48.0 KiB · uploaded 2026-12-13` / `PNG · 1404 × 1872 · …`.
    facts: String,
    png: bool,
    inline: String,
    download: String,
    remove: String,
}

struct Trashed {
    title: String,
    name: String,
    restore: String,
}

#[derive(Template)]
#[template(path = "templates_page.html")]
struct View {
    items: Vec<Item>,
    trashed: Vec<Trashed>,
}

fn day(secs: i64) -> String {
    let f = time::macros::format_description!("[year]-[month]-[day]");
    OffsetDateTime::from_unix_timestamp(secs).ok().and_then(|t| t.format(&f).ok()).unwrap_or_default()
}

fn route(name: &str, action: &str) -> String {
    format!("{PAGE}/{}/{action}", utf8_percent_encode(name, SEGMENT))
}

fn item(t: &StoredTemplate) -> Item {
    let size = super::status::size(i64::try_from(t.size).unwrap_or(i64::MAX));
    let png = t.format() == "png";
    let facts = match (png, t.width, t.height) {
        (true, Some(w), Some(h)) => format!("PNG · {w} × {h} · {size} · uploaded {}", day(t.uploaded_at)),
        (true, ..) => format!("PNG · {size} · uploaded {}", day(t.uploaded_at)),
        _ => format!("PDF · {size} · uploaded {}", day(t.uploaded_at)),
    };
    Item {
        n: t.id,
        title: t.title().to_owned(),
        facts,
        png,
        inline: format!("{}?disposition=inline", route(&t.name, "file")),
        download: route(&t.name, "file"),
        remove: route(&t.name, "remove"),
    }
}

async fn section(st: &AppState) -> Result<Html, Error> {
    let items = st.templates.list().await?.iter().map(item).collect();
    let trashed = st
        .templates
        .trashed()
        .await?
        .into_iter()
        .map(|t| Trashed { title: t.title().to_owned(), restore: format!("{PAGE}/restore/{}", t.id), name: t.name })
        .collect();
    Ok(Html::render(&View { items, trashed }))
}

/// The section, then the notices out of band.
async fn answer(st: &AppState, notices: Vec<Notice>) -> Result<Response, Error> {
    let mut parts = vec![section(st).await?];
    parts.extend(notices.into_iter().map(Notice::oob));
    Ok(Html::join(parts).into_response())
}

fn target(h: HxAttrs) -> HxAttrs {
    h.target("#templates").swap("outerHTML")
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    Ok(everyday(&ctx, "/integrations", "Templates", section(&st).await?).into_response())
}

/// Each `file` field is stored on its own: a refused one is named with its reason, the others go in.
async fn upload(
    State(st): State<AppState>,
    _ctx: Ctx,
    mp: Result<Multipart, MultipartRejection>,
) -> Result<Response, Error> {
    let Ok(mut mp) = mp else {
        return answer(&st, vec![Notice::danger("The upload could not be read.")]).await;
    };
    let (mut added, mut notices) = (0usize, vec![]);
    loop {
        let field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(_) => {
                notices.push(Notice::danger("The upload broke off."));
                break;
            }
        };
        if field.name() != Some("file") {
            continue;
        }
        let name = field.file_name().unwrap_or("").to_owned();
        if name.is_empty() {
            continue;
        }
        let shown = name.rsplit(['/', '\\']).next().unwrap_or(&name).to_owned();
        match st.templates.put(&st, &name, field).await {
            Ok(r) => {
                added += 1;
                if let Some(token) = r.replaced {
                    let undo = target(HxAttrs::post(format!("{PAGE}/undo-replace/{token}")));
                    notices.push(undo_notice(&format!("Replaced '{}'", title(&shown)), undo));
                }
            }
            Err(e) => notices.push(Notice::danger(format!("{shown}: {e}"))),
        }
    }
    match added {
        0 => {}
        1 => notices.insert(0, Notice::success("Uploaded 1 template.")),
        n => notices.insert(0, Notice::success(format!("Uploaded {n} templates."))),
    }
    answer(&st, notices).await
}

#[derive(Deserialize)]
struct FileQuery {
    #[serde(default)]
    disposition: Option<String>,
}

async fn file(
    State(st): State<AppState>,
    _ctx: Ctx,
    Path(name): Path<String>,
    Query(q): Query<FileQuery>,
) -> Result<Response, Error> {
    let Some(t) = st.templates.get(&name).await? else {
        return Err(oc_kit::OcError::NotFound.into());
    };
    let d = if q.disposition.as_deref() == Some("inline") { Disposition::Inline } else { Disposition::Attachment };
    Ok(serve(&t, &Method::GET, d).await)
}

async fn remove(State(st): State<AppState>, _ctx: Ctx, Path(name): Path<String>) -> Result<Response, Error> {
    let Some(token) = st.templates.delete(&name).await? else {
        return Err(oc_kit::OcError::NotFound.into());
    };
    let restore = target(HxAttrs::post(format!("{PAGE}/restore/{token}")));
    answer(&st, vec![undo_notice(&format!("Removed '{}'", title(&name)), restore)]).await
}

async fn restore(State(st): State<AppState>, _ctx: Ctx, Path(token): Path<String>) -> Result<Response, Error> {
    if !st.templates.restore(&token).await? {
        return Err(oc_kit::OcError::NotFound.into());
    }
    answer(&st, vec![]).await
}

async fn undo_replace(State(st): State<AppState>, _ctx: Ctx, Path(token): Path<String>) -> Result<Response, Error> {
    if !st.templates.undo_replace(&token).await? {
        return Err(oc_kit::OcError::NotFound.into());
    }
    answer(&st, vec![]).await
}
