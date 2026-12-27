//! Integrations → Send to tablet: files that BooxDrop on the tablet lists and downloads
//! ([`crate::boox::push`]).

use askama::Template;
use axum::Router;
use axum::extract::multipart::MultipartRejection;
use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use oc_kit::trash::undo_notice;
use oc_kit::ui::{Html, HxAttrs, Notice};

use super::{Ctx, everyday, when};
use crate::app::AppState;
use crate::boox::push::{self, MAX_FILE};
use crate::error::Error;

const PAGE: &str = "/integrations/send";
/// The upload route, which gets its own body and time limits.
pub const UPLOAD: &str = "/integrations/send/upload";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(PAGE, get(page))
        .route(UPLOAD, post(upload).layer(DefaultBodyLimit::disable()))
        .route("/integrations/send/{id}/remove", post(remove))
        .route("/integrations/send/restore/{id}", post(restore))
}

/// The Integrations overview's line.
pub async fn summary(st: &AppState) -> Result<String, Error> {
    Ok(match push::list(st).await?.len() {
        0 => "Nothing sent yet".to_owned(),
        1 => "1 file for BooxDrop".to_owned(),
        n => format!("{n} files for BooxDrop"),
    })
}

struct Item {
    id: String,
    name: String,
    facts: String,
}

#[derive(Template)]
#[template(path = "send_page.html")]
struct View {
    items: Vec<Item>,
    max: u64,
}

async fn section(st: &AppState) -> Result<Html, Error> {
    let items = push::list(st)
        .await?
        .into_iter()
        .map(|s| Item {
            facts: format!("{} · sent {} UTC", super::status::size(s.size), when(Some(s.at))),
            id: s.id,
            name: s.name,
        })
        .collect();
    Ok(Html::render(&View { items, max: MAX_FILE }))
}

/// The section, then the notices out of band.
async fn answer(st: &AppState, notices: Vec<Notice>) -> Result<Response, Error> {
    let mut parts = vec![section(st).await?];
    parts.extend(notices.into_iter().map(Notice::oob));
    Ok(Html::join(parts).into_response())
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    Ok(everyday(&ctx, "/integrations", "Send to tablet", section(&st).await?).into_response())
}

/// Each `file` field is sent on its own: a refused one is named with its reason, the others go out.
async fn upload(
    State(st): State<AppState>,
    _ctx: Ctx,
    mp: Result<Multipart, MultipartRejection>,
) -> Result<Response, Error> {
    let Ok(mut mp) = mp else {
        return answer(&st, vec![Notice::danger("The upload could not be read.")]).await;
    };
    let (mut done, mut notices) = (0usize, vec![]);
    loop {
        let field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(_) => {
                notices.push(Notice::danger("The upload broke off."));
                break;
            }
        };
        let name = field.file_name().unwrap_or("").to_owned();
        if field.name() != Some("file") || name.is_empty() {
            continue;
        }
        match push::send(&st, &name, field).await {
            Ok(()) => done += 1,
            Err(e) => {
                let shown = name.rsplit(['/', '\\']).next().unwrap_or(&name);
                notices.push(Notice::danger(format!("{shown}: {e}")));
            }
        }
    }
    match done {
        0 => {}
        1 => notices.insert(0, Notice::success("Sent 1 file. The tablet gets it with its next sync.")),
        n => notices.insert(0, Notice::success(format!("Sent {n} files. The tablet gets them with its next sync."))),
    }
    answer(&st, notices).await
}

async fn remove(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let notice = match push::remove(&st, &id).await {
        Ok(Some(s)) => {
            let undo = HxAttrs::post(format!("{PAGE}/restore/{id}")).target("#send").swap("outerHTML");
            undo_notice(&format!("Removed '{}'", s.name), undo)
        }
        Ok(None) => return Err(oc_kit::OcError::NotFound.into()),
        Err(e) => {
            tracing::warn!("Send to tablet: could not remove a file: {e}");
            Notice::danger("The file could not be removed. See Status, then try again.")
        }
    };
    answer(&st, vec![notice]).await
}

async fn restore(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let notices = match push::restore(&st, &id).await {
        Ok(true) => vec![],
        Ok(false) => return Err(oc_kit::OcError::NotFound.into()),
        Err(e) => {
            tracing::warn!("Send to tablet: could not send a removed file again: {e}");
            vec![Notice::danger("The file could not be sent again. See Status, then upload it once more.")]
        }
    };
    answer(&st, notices).await
}
