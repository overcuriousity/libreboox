//! The Backup tab: download the whole server as one archive, restore one, and see how the last
//! restore went.

use askama::Template;
use axum::Form;
use axum::Router;
use axum::extract::multipart::MultipartRejection;
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use oc_kit::ui::{Html, HxAttrs, TypedConfirm};

use super::status::size;
use super::{Ctx, everyday, when};
use crate::app::AppState;
use crate::backup::restore::{self, Applied, RestoreError, Summary};
use crate::error::Error;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/backup", get(page))
        .route("/backup/download", get(download))
        .route(UPLOAD, post(upload).layer(DefaultBodyLimit::disable()))
        .route("/backup/restore/cancel", post(cancel))
        .route("/backup/restore/start", post(start))
        .route("/backup/restore/state", get(state))
        .route("/backup/restore/dismiss", post(dismiss))
}

/// The restore upload route, for the body limit (`app::build`).
pub const UPLOAD: &str = "/backup/restore/upload";

#[derive(Template)]
#[template(path = "backup.html")]
struct BackupPage {
    /// "3.2 GiB": the stored files plus the database.
    size: String,
    /// The checked backup that waits for the owner's confirmation (`#restore-staged`).
    staged: Html,
}

/// The summary of a staged backup, the typed confirmation and the cancel button.
#[derive(Template)]
#[template(path = "backup_staged.html")]
struct Staged {
    text: String,
    confirm: TypedConfirm,
}

/// "Backup of 2026-12-17 09:30 UTC from boox.example.org, libreboox 0.9.0: 3 books, ...".
fn describe(s: &Summary) -> String {
    let host = url::Url::parse(&s.public_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| s.public_url.clone());
    format!(
        "Backup of {} UTC from {host}, libreboox {}: {} books, {} templates, {} synced documents, {}.",
        when(Some(s.created_at)),
        s.libreboox_version,
        s.books,
        s.templates,
        s.documents,
        size(i64::try_from(s.bytes).unwrap_or(i64::MAX)),
    )
}

fn staged_block(s: Option<&Summary>) -> Html {
    let Some(s) = s else { return Html::raw("") };
    Html::render(&Staged {
        text: describe(s),
        confirm: TypedConfirm {
            id: "backup-restore".into(),
            title: "Restore this backup".into(),
            text: "Replaces everything on this server with the backup. Tablets set up with this server must be set up again afterwards."
                .into(),
            name_to_type: "restore".into(),
            action_label: "Restore".into(),
            post: HxAttrs::post("/backup/restore/start")
                .target("#backup-restore-error")
                .swap("innerHTML")
                .with("hx-disabled-elt", "find button[type=submit]"),
        },
    })
}

/// What `#restore-staged` holds: the restoring block while a restore runs or waits for the
/// restart, else the result of the last restore and the staged backup, if any.
fn restore_part(st: &AppState) -> Html {
    let data_dir = st.store.data_dir();
    if st.backup.is_restoring() || data_dir.join("restore/ready").exists() {
        return Html::render(&Restoring);
    }
    Html::join([outcome_block(&restore::outcome(data_dir)), staged_block(restore::staged(data_dir).as_ref())])
}

/// The result of the last restore, with "Dismiss".
#[derive(Template)]
#[template(path = "backup_outcome.html")]
struct Outcome {
    ok: bool,
    text: String,
}

fn outcome_block(a: &Applied) -> Html {
    match a {
        Applied::None => Html::raw(""),
        Applied::Restored { created_at } => Html::render(&Outcome {
            ok: true,
            text: format!(
                "Restored the backup of {} UTC. On the tablet, open the libreboox app and press Unenroll, then set it up again: Devices, Set up tablet.",
                when(Some(*created_at))
            ),
        }),
        Applied::Failed(text) => Html::render(&Outcome { ok: false, text: text.clone() }),
    }
}

async fn dismiss(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, RestoreError> {
    let _guard = st.backup.running.try_lock().map_err(|_| RestoreError::Busy)?;
    restore::dismiss(st.store.data_dir());
    Ok(Html::raw("").into_response())
}

/// The block shown after the restore started: it polls `/backup/restore/state`.
#[derive(Template)]
#[template(path = "backup_restoring.html")]
struct Restoring;

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    let (_, blobs) = st.store.blob_totals().await?;
    let db = std::fs::metadata(st.store.data_dir().join("libreboox.sqlite")).map_or(0, |m| m.len() as i64);
    let body = Html::render(&BackupPage { size: size(blobs + db), staged: restore_part(&st) });
    Ok(everyday(&ctx, "/backup", "Backup", body).into_response())
}

async fn download(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    let (name, body) = crate::backup::archive::download(&st).await?;
    Ok((
        [
            (CONTENT_TYPE, "application/x-tar".to_owned()),
            (CACHE_CONTROL, "no-store".to_owned()),
            // The kit's compression layer skips a response that names an encoding: the tar stays as is.
            (CONTENT_ENCODING, "identity".to_owned()),
            (CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
            // nginx passes the archive on as it comes instead of keeping a copy in its temp files.
            (HeaderName::from_static("x-accel-buffering"), "no".to_owned()),
        ],
        body,
    )
        .into_response())
}

/// Takes the backup file, checks it and answers the summary with the confirmation.
async fn upload(
    State(st): State<AppState>,
    _ctx: Ctx,
    headers: HeaderMap,
    mp: Result<Multipart, MultipartRejection>,
) -> Result<Response, RestoreError> {
    let length = headers.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    let mut mp = mp.map_err(|_| RestoreError::Refused("The upload could not be read.".into()))?;
    loop {
        let field = mp
            .next_field()
            .await
            .map_err(|_| RestoreError::Refused("The upload broke off. Try again.".into()))?
            .ok_or_else(|| RestoreError::Refused("Choose the backup file to upload.".into()))?;
        if field.name() != Some("file") {
            continue;
        }
        return match restore::receive(&st, field, length).await {
            Ok(summary) => Ok(staged_block(Some(&summary)).into_response()),
            // Nothing was discarded: what the part showed (the staged backup, or the restoring
            // block that polls) stays, with the sentence above it.
            Err(e @ RestoreError::Busy) => {
                let body = Html::join([Html::raw(format!("<p role=\"alert\">{e}</p>")), restore_part(&st)]);
                Ok((StatusCode::UNPROCESSABLE_ENTITY, body).into_response())
            }
            Err(e) => Err(e),
        };
    }
}

async fn cancel(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, RestoreError> {
    // While an upload is being checked or a restore runs, its files are not ours to delete.
    let _guard = st.backup.running.try_lock().map_err(|_| RestoreError::Busy)?;
    restore::refuse_unfinished(st.store.data_dir())?;
    restore::discard(st.store.data_dir());
    Ok(Html::raw("").into_response())
}

#[derive(serde::Deserialize)]
struct StartForm {
    /// The word typed into the confirmation.
    #[serde(default)]
    name: String,
}

async fn start(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<StartForm>) -> Result<Response, RestoreError> {
    restore::start(&st, &f.name).await?;
    // A refusal lands in the confirmation's `#backup-restore-error`. Once started, the restoring
    // block takes the place of the staged one (the confirmation and its error with it) and polls
    // for the result.
    Ok(([("hx-retarget", "#restore-staged"), ("hx-reswap", "innerHTML")], Html::render(&Restoring)).into_response())
}

/// Polled by the restoring block: it answers the block while the restore runs or waits for the
/// restart, and the normal page part when there is none.
async fn state(State(st): State<AppState>, _ctx: Ctx) -> Response {
    let mut res = restore_part(&st).into_response();
    res.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}
