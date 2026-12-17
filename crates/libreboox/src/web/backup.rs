//! The Backup tab: download the whole server as one archive.

use askama::Template;
use axum::Router;
use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_ENCODING, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use oc_kit::ui::Html;

use super::status::size;
use super::{Ctx, everyday};
use crate::app::AppState;
use crate::error::Error;

pub fn routes() -> Router<AppState> {
    Router::new().route("/backup", get(page)).route("/backup/download", get(download))
}

#[derive(Template)]
#[template(path = "backup.html")]
struct BackupPage {
    /// "3.2 GiB": the stored files plus the database.
    size: String,
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    let (_, blobs) = st.store.blob_totals().await?;
    let db = std::fs::metadata(st.store.data_dir().join("libreboox.sqlite")).map_or(0, |m| m.len() as i64);
    let body = Html::render(&BackupPage { size: size(blobs + db) });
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
        ],
        body,
    )
        .into_response())
}
