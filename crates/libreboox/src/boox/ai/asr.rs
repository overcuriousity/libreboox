//! Transcription of recordings (R§9b): `service/asr/languages|createTask|getTask` and the result URL `GET service/asr/result/{id}` (no bearer).
//!
//! Not implemented yet: answers what `docs/endpoints.md` lists as "Today".

use axum::extract::Request;
use axum::response::Response;

use crate::app::AppState;

/// Every route of this feature (see `super::ROUTES`); `key` is the API-relative path.
pub async fn handle(st: &AppState, key: &str, req: Request) -> Response {
    let _ = key;
    super::today(st, req.method(), req.uri().path()).await
}
