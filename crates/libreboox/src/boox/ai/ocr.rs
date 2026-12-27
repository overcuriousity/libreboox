//! NeoReader's online OCR (page and crop): `POST service/ocr` and `POST service/ocr/file`, proven from
//! the vendor code.
//!
//! The tablet picks its OCR engine from the `pageOcr` cloud-config document (`ai::cloud_config`), which
//! names the one that calls this API. It then uploads the page as a PNG to the own store and sends a
//! form with `bucket` and `resourceKey` (`<uid>/AI/ocr/<uuid>.png#<ms>`); when the upload failed it
//! sends the image itself as the multipart field `file`. The other fields are constants that say
//! nothing about the page (`type` is always `auto`), so they are ignored.
//!
//! The answer is Volcengine's inside the usual envelope: `data.code` 10000, `data.data.chars` a list
//! per line of `{char, x, y, width, height, score}` in image pixels. The app reads the outer code from
//! `resultCode`, unlike everywhere else. A line's spaces are sent as characters, so the app adds none.
//!
//! The uploaded image is deleted once it is read. One the tablet never asked about (OCR cancelled) goes
//! with a later request, after [`LEFT_OVER`].

use std::time::Duration;

use axum::extract::multipart::MultipartRejection;
use axum::extract::{DefaultBodyLimit, Multipart, Request};
use axum::handler::Handler as _;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::{CapError, OTHER, capped, declared_len, error_kind, limit, log_internal, read_form, record_omitted};
use crate::ai::ocr::{Line, read_page};
use crate::app::AppState;
use crate::boox::oss;

const URL: &str = "/service/ocr";
const FILE: &str = "/service/ocr/file";
/// The engine's own success code.
const SUCCESS: i64 = 10_000;
const NOT_SET_UP: &str = "OCR is not set up in libreboox.";
const NOT_READ: &str = "libreboox could not read the page.";
/// Uploads older than this belong to no running request.
const LEFT_OVER: Duration = Duration::from_secs(3600);
/// At most this many left-over uploads are looked at per request.
const SWEEP: usize = 200;

/// Every route of this feature (see `super::ROUTES`); `key` is the API-relative path.
pub async fn handle(st: &AppState, key: &str, req: Request) -> Response {
    if key == FILE {
        return sent(st, req).await;
    }
    match stored(st, req).await {
        Ok(image) => read(st, URL, image).await,
        Err(res) => res,
    }
}

async fn read(st: &AppState, route: &str, image: Option<Vec<u8>>) -> Response {
    let languages = st.settings.current().ai.ocr.clone();
    if languages.is_empty() {
        return fail(super::NOT_SET_UP, NOT_SET_UP);
    }
    let Some(image) = image else {
        log_internal(route, "no-image");
        return fail(OTHER, NOT_READ);
    };
    match read_page(&st.ai.ocr(), &image, &languages).await {
        Ok(lines) => answer(&lines),
        Err(e) => {
            log_internal(route, e.kind());
            fail(OTHER, NOT_READ)
        }
    }
}

/// The uploaded page the form names, deleted from the store; `None` when it is not there.
async fn stored(st: &AppState, req: Request) -> Result<Option<Vec<u8>>, Response> {
    let (_, fields) = read_form(st, URL, req, limit("ocr")).await?;
    let field = |name: &str| fields.iter().find(|(k, _)| k == name).map_or("", |(_, v)| v.as_str());
    // Only the OCR folder: a request must never read or delete another object.
    let folder = format!("{}/AI/ocr/", st.store.uid());
    let key = field("resourceKey");
    let image = if field("bucket") == st.store.bucket() && key.starts_with(&folder) {
        let image = oss::read_key(st, key, limit("ocr") as u64).await.map_err(|e| internal(&e))?;
        // Also one that is too large to read.
        if let Err(e) = oss::delete_own_key(st, key).await {
            tracing::warn!(kind = error_kind(&e), "OCR: a page image could not be deleted");
        }
        image
    } else {
        None
    };
    sweep(st, &folder).await;
    Ok(image)
}

/// Deletes the uploads no request came for: the key ends in the image's time in milliseconds.
async fn sweep(st: &AppState, folder: &str) {
    let before = (st.store.clock)().saturating_mul(1000) - LEFT_OVER.as_millis() as i64;
    let old = |key: &str| key.rsplit_once('#').and_then(|(_, ms)| ms.parse::<i64>().ok()).is_some_and(|ms| ms < before);
    let Ok(objects) = oss::list_prefix(st, folder, SWEEP).await else { return };
    for o in objects.iter().filter(|o| old(&o.key)) {
        let _ = oss::delete_own_key(st, &o.key).await;
    }
}

/// Reads the page sent as the multipart field `file`.
async fn sent(st: &AppState, req: Request) -> Response {
    record_omitted(st, FILE, req.headers(), declared_len(&req).unwrap_or(0)).await;
    let (parts, body) = req.into_parts();
    let (body, flag) = capped(body, limit("ocr"));
    let req = Request::from_parts(parts, body);
    let st = st.clone();
    // The multipart reader's own 2 MiB default is off: `capped` holds the body to its limit.
    let receive = move |mp: Result<Multipart, MultipartRejection>| async move {
        match file(mp).await {
            Ok(image) => read(&st, FILE, image).await,
            Err(()) if flag.exceeded() => CapError::TooLarge(0).response(),
            Err(()) => CapError::Broken.response(),
        }
    };
    receive.layer(DefaultBodyLimit::disable()).call(req, ()).await
}

async fn file(mp: Result<Multipart, MultipartRejection>) -> Result<Option<Vec<u8>>, ()> {
    let mut mp = mp.map_err(|_| ())?;
    while let Some(field) = mp.next_field().await.map_err(|_| ())? {
        if field.name() == Some("file") {
            return field.bytes().await.map(|b| Some(b.to_vec())).map_err(|_| ());
        }
    }
    Ok(None)
}

fn internal(e: &crate::error::Error) -> Response {
    log_internal(URL, error_kind(e));
    fail(OTHER, super::MSG_INTERNAL)
}

fn envelope(code: i64, message: &str, data: Value) -> Response {
    axum::Json(json!({"code": code, "result_code": code, "resultCode": code, "message": message, "data": data}))
        .into_response()
}

fn fail(code: i64, message: &str) -> Response {
    envelope(code, message, Value::Null)
}

fn answer(lines: &[Line]) -> Response {
    let chars: Vec<Vec<Value>> = lines
        .iter()
        .map(|l| {
            l.chars
                .iter()
                .map(|c| {
                    json!({"char": c.text, "x": c.x, "y": c.y, "width": c.width, "height": c.height, "score": c.score})
                })
                .collect()
        })
        .collect();
    let rects: Vec<Value> = lines
        .iter()
        .map(|l| {
            let left = l.chars.iter().map(|c| c.x).min().unwrap_or(0);
            let top = l.chars.iter().map(|c| c.y).min().unwrap_or(0);
            let right = l.chars.iter().map(|c| c.x + c.width).max().unwrap_or(0);
            let bottom = l.chars.iter().map(|c| c.y + c.height).max().unwrap_or(0);
            json!({"x": left, "y": top, "width": right - left, "height": bottom - top})
        })
        .collect();
    let texts: Vec<String> = lines.iter().map(Line::text).collect();
    let data = json!({"line_texts": texts, "line_rects": rects, "chars": chars});
    envelope(0, "", json!({"code": SUCCESS, "message": "Success", "data": data}))
}
