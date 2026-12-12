//! Integrations → Tablet apps: upload, replace and remove the APKs the USB setup installs.
//!
//! The upload is a plain multipart form (htmx does not show a refusal's 400). The file is streamed to
//! a part file in the data directory and hashed on the way, then inspected; nothing is held in memory.

use std::path::{Path as FsPath, PathBuf};

use askama::Template;
use axum::Router;
use axum::extract::multipart::{Field, Multipart, MultipartError};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use oc_kit::OcError;
use oc_kit::ui::{Button, Html, HxAttrs, Notice};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use super::{Ctx, everyday, when};
use crate::apk;
use crate::app::AppState;
use crate::error::Error;
use crate::tablet_apps::{AppKind, Restore, Upload};

/// The upload route; `app::build` raises the body limit for this prefix only.
pub const UPLOAD_PREFIX: &str = "/integrations/apps/upload";
const PAGE: &str = "/integrations/apps";
const TOO_LATE: &str = "Undo is no longer possible. Upload the APK again.";
const NO_FILE: &str = "Choose an APK file.";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(PAGE, get(page))
        .route("/integrations/apps/upload/{kind}", post(upload))
        .route("/integrations/apps/{kind}/remove", post(remove))
        .route("/integrations/apps/{kind}/restore", post(restore))
}

struct Shown {
    version: String,
    sha256: String,
    cert: String,
    uploaded: String,
}

struct Row {
    kind: &'static str,
    label: &'static str,
    stored: Option<Shown>,
}

#[derive(Template)]
#[template(path = "tablet_apps.html")]
struct View {
    rows: Vec<Row>,
    notice: Option<Html>,
}

async fn view(st: &AppState, notice: Option<Notice>) -> Result<View, Error> {
    let mut rows = Vec::new();
    for kind in AppKind::ALL {
        let stored = st.tablet_apps.stored(kind).await?.map(|s| Shown {
            version: match s.info.version_name.as_str() {
                "" => format!("({})", s.info.version_code),
                name => format!("{name} ({})", s.info.version_code),
            },
            sha256: s.info.sha256,
            cert: s.info.cert_sha256,
            uploaded: format!("{} UTC", when(Some(s.uploaded_at))),
        });
        rows.push(Row { kind: kind.as_str(), label: kind.label(), stored });
    }
    Ok(View { rows, notice: notice.map(Html::from) })
}

async fn whole(st: &AppState, ctx: &Ctx, notice: Option<Notice>) -> Result<Response, Error> {
    let body = Html::render(&view(st, notice).await?);
    Ok(everyday(ctx, "/integrations", "Tablet apps", body).into_response())
}

/// The section alone, for htmx, plus an out-of-band notice.
async fn section(st: &AppState, notice: Option<Notice>) -> Result<Response, Error> {
    let mut parts = vec![Html::render(&view(st, None).await?)];
    parts.extend(notice.map(Notice::oob));
    Ok(Html::join(parts).into_response())
}

fn kind(s: &str) -> Result<AppKind, Error> {
    AppKind::parse(s).ok_or(Error::Kit(OcError::NotFound))
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    whole(&st, &ctx, None).await
}

/// Deletes the part file when the upload ends, whatever happened (after a rename it is gone already).
struct PartFile(PathBuf);

impl Drop for PartFile {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.0)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("Could not delete an upload's part file: {e}");
        }
    }
}

enum Received {
    /// The SHA-256 of what was written.
    File(String),
    NoFile,
}

/// A failed read of the body: 413 past the limit, else 400.
fn body_error(e: &MultipartError) -> Response {
    let status = e.status();
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        return status.into_response();
    }
    (StatusCode::BAD_REQUEST, "The upload could not be read. Try again.").into_response()
}

async fn write_field(mut field: Field<'_>, path: &FsPath) -> Result<Result<String, Response>, Error> {
    let mut out =
        tokio::fs::File::create(path).await.map_err(|e| Error::Config(format!("Cannot store an upload: {e}.")))?;
    let mut hash = Sha256::new();
    loop {
        match field.chunk().await {
            Ok(Some(chunk)) => {
                hash.update(&chunk);
                out.write_all(&chunk).await.map_err(|e| Error::Config(format!("Cannot store an upload: {e}.")))?;
            }
            Ok(None) => break,
            Err(e) => return Ok(Err(body_error(&e))),
        }
    }
    out.sync_all().await.map_err(|e| Error::Config(format!("Cannot store an upload: {e}.")))?;
    Ok(Ok(hex::encode(hash.finalize())))
}

async fn receive(mp: &mut Multipart, path: &FsPath) -> Result<Result<Received, Response>, Error> {
    let mut got = Received::NoFile;
    loop {
        let field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => return Ok(Ok(got)),
            Err(e) => return Ok(Err(body_error(&e))),
        };
        if field.name() == Some("apk") && matches!(got, Received::NoFile) {
            match write_field(field, path).await? {
                Ok(sha) => got = Received::File(sha),
                Err(r) => return Ok(Err(r)),
            }
        } else {
            // Read and dropped: other fields carry nothing libreboox wants.
            let mut field = field;
            loop {
                match field.chunk().await {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) => return Ok(Err(body_error(&e))),
                }
            }
        }
    }
}

async fn refused(st: &AppState, ctx: &Ctx, why: String) -> Result<Response, Error> {
    let page = whole(st, ctx, Some(Notice::danger(why))).await?;
    Ok((StatusCode::BAD_REQUEST, page).into_response())
}

async fn upload(
    State(st): State<AppState>,
    ctx: Ctx,
    Path(k): Path<String>,
    mut mp: Multipart,
) -> Result<Response, Error> {
    let kind = kind(&k)?;
    let part = PartFile(st.tablet_apps.part_path());
    let sha = match receive(&mut mp, &part.0).await? {
        Err(r) => return Ok(r),
        Ok(Received::NoFile) => return refused(&st, &ctx, NO_FILE.into()).await,
        Ok(Received::File(sha)) => sha,
    };
    let path = part.0.clone();
    let inspected = tokio::task::spawn_blocking(move || apk::inspect_hashed(&path, sha))
        .await
        .map_err(|e| Error::Config(format!("Inspecting an upload failed: {e}.")))?;
    let info = match inspected {
        Ok(info) => info,
        Err(apk::ApkError::Io(e)) => return Err(Error::Config(format!("Cannot read an upload: {e}."))),
        Err(e) => return refused(&st, &ctx, e.to_string()).await,
    };
    match st.tablet_apps.store(kind, &part.0, info, (st.store.clock)()).await? {
        Upload::Stored(_) => Ok(Redirect::to(PAGE).into_response()),
        Upload::Refused(why) => refused(&st, &ctx, why).await,
    }
}

async fn remove(State(st): State<AppState>, _ctx: Ctx, Path(k): Path<String>) -> Result<Response, Error> {
    let kind = kind(&k)?;
    let Some(_) = st.tablet_apps.remove(kind).await? else {
        return section(&st, None).await;
    };
    let undo = Button::default("Undo").attrs(
        HxAttrs::post(format!("/integrations/apps/{}/restore", kind.as_str())).target("#tablet-apps").swap("outerHTML"),
    );
    let notice =
        Notice::success(format!("Removed the {} APK", kind.label())).action(undo).autohide(oc_kit::trash::UNDO_MS);
    section(&st, Some(notice)).await
}

async fn restore(State(st): State<AppState>, _ctx: Ctx, Path(k): Path<String>) -> Result<Response, Error> {
    let kind = kind(&k)?;
    match st.tablet_apps.restore(kind).await? {
        Restore::Restored | Restore::Present => section(&st, None).await,
        Restore::TooLate => section(&st, Some(Notice::danger(TOO_LATE))).await,
    }
}
