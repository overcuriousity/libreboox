//! The companion app's API under `/api/v1/companion`.

use axum::Json;
use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::app::AppState;
use crate::boox::{cluster, envelope};
use crate::reference;

const BODY_MAX: usize = 64 * 1024;
/// A full report: every asked host (rows and custom entries), each with up to 16 IPv6 addresses.
const PROBE_BODY_MAX: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct EnrollBody {
    code: String,
    installation_id: String,
    native_device_id: String,
    model: String,
}

pub async fn handle(st: &AppState, req: Request) -> Response {
    let path = req.uri().path().trim_end_matches('/').to_owned();
    let method = req.method().clone();
    let Some(route) = path.strip_prefix("/api/v1/companion/") else {
        return envelope::fail(StatusCode::NOT_FOUND);
    };
    let allowed = match route {
        "enroll" | "revoke" | "probe" | "notes" => Method::POST,
        "endpoints" | "reference" | "filter" => Method::GET,
        _ => return envelope::fail(StatusCode::NOT_FOUND),
    };
    if method != allowed {
        return envelope::fail(StatusCode::METHOD_NOT_ALLOWED);
    }
    if route == "enroll" {
        return enroll(st, req).await;
    }
    let device = match authenticate(st, req.headers()).await {
        Ok(id) => id,
        Err(res) => return res,
    };
    match route {
        "endpoints" => Json(json!({
            "version": 1,
            "nativeUid": st.store.uid(),
            "cluster": cluster::cluster(&st.cfg, st.store.uid(), &st.store.bucket()),
        }))
        .into_response(),
        "reference" => Json(reference::request(&st.settings.current().filter.custom)).into_response(),
        "filter" => Json(json!({
            "version": 1,
            "listed": reference::listed(),
            "custom": st.settings.current().filter.custom,
        }))
        .into_response(),
        "probe" => probe(st, &device, req).await,
        "notes" => notes(st, &device, req).await,
        _ => revoke(st, &device).await,
    }
}

/// Stores what the companion measured and answers the judged rows, for the companion to show.
async fn probe(st: &AppState, device: &str, req: Request) -> Response {
    let Ok(bytes) = to_bytes(req.into_body(), PROBE_BODY_MAX).await else {
        return envelope::fail(StatusCode::PAYLOAD_TOO_LARGE);
    };
    let Ok(mut report) = serde_json::from_slice::<reference::Report>(&bytes) else {
        return envelope::fail(StatusCode::BAD_REQUEST);
    };
    if !report.sanitize(&st.settings.current().filter.custom) {
        return envelope::fail(StatusCode::BAD_REQUEST);
    }
    if let Err(e) = reference::save(&st.store, device, &report).await {
        return internal(&e);
    }
    let custom = st.settings.current().filter.custom.clone();
    let rows = reference::judge(&st.cfg, st.store.uid(), &st.store.bucket(), Some(&report), &custom);
    let problems = reference::problems(&rows);
    Json(json!({
        "rows": rows,
        "verdict": if problems == 0 { "ok" } else { "problems" },
        "problems": problems,
        "notMeasured": reference::NOT_MEASURED,
    }))
    .into_response()
}

/// Stores how many notebooks and folders the companion counted on the tablet (counts only).
async fn notes(st: &AppState, device: &str, req: Request) -> Response {
    let Ok(bytes) = to_bytes(req.into_body(), BODY_MAX).await else {
        return envelope::fail(StatusCode::PAYLOAD_TOO_LARGE);
    };
    let Ok(count) = serde_json::from_slice::<crate::notes::Count>(&bytes) else {
        return envelope::fail(StatusCode::BAD_REQUEST);
    };
    if !count.valid() {
        return envelope::fail(StatusCode::BAD_REQUEST);
    }
    match crate::notes::save(&st.store, device, &count).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => internal(&e),
    }
}

async fn revoke(st: &AppState, device: &str) -> Response {
    match crate::devices::revoke(st, device, crate::devices::Revoker::Companion).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => internal(&e),
    }
}

fn internal(e: &crate::error::Error) -> Response {
    tracing::error!("companion request failed: {e}");
    envelope::fail(StatusCode::INTERNAL_SERVER_ERROR)
}

/// The id of the device whose companion token the request carries.
async fn authenticate(st: &AppState, headers: &HeaderMap) -> Result<String, Response> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|t| !t.is_empty())
        .ok_or_else(|| envelope::fail(StatusCode::UNAUTHORIZED))?;
    match st.store.device_by_companion(token).await {
        Ok(Some(id)) => Ok(id),
        Ok(None) => Err(envelope::fail(StatusCode::UNAUTHORIZED)),
        Err(e) => Err(internal(&e)),
    }
}

async fn enroll(st: &AppState, req: Request) -> Response {
    let Ok(bytes) = to_bytes(req.into_body(), BODY_MAX).await else {
        return envelope::fail(StatusCode::PAYLOAD_TOO_LARGE);
    };
    let Ok(body) = serde_json::from_slice::<EnrollBody>(&bytes) else {
        return envelope::fail(StatusCode::BAD_REQUEST);
    };
    let Ok(installation) = Uuid::parse_str(&body.installation_id) else {
        return envelope::fail(StatusCode::BAD_REQUEST);
    };
    if body.code.len() > 128
        || body.native_device_id.is_empty()
        || body.native_device_id.len() > 200
        || body.model.len() > 100
    {
        return envelope::fail(StatusCode::BAD_REQUEST);
    }
    let installation = installation.hyphenated().to_string();
    match st.store.enroll(&body.code, &installation, &body.native_device_id, &body.model).await {
        Ok(Some(e)) => Json(cluster::profile(
            &st.cfg,
            &e.device_id,
            st.store.uid(),
            &st.store.bucket(),
            &e.companion,
            (&e.account, &e.login),
        ))
        .into_response(),
        Ok(None) => envelope::fail(StatusCode::UNAUTHORIZED),
        Err(e) => internal(&e),
    }
}
