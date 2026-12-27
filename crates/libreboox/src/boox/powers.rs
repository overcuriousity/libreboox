//! Account and quota answers that keep the tablet's apps from showing a login or a "disabled" state:
//! the permission map (`userPowers/*`) and the Notes resource check (`boox/resource/*`). Every call
//! needs a signed-in device. Bodies are read only for the named form fields and never stored.

use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use serde_json::{Value, json};

use super::envelope;
use crate::app::AppState;

const BODY_MAX: usize = 64 * 1024;
/// Targets echoed per request, and the longest accepted name or tag.
const TARGETS_MAX: usize = 32;
const NAME_MAX: usize = 64;
const LIMIT: i64 = 999_999;
/// The targets every `useinfo` answer enables: (tag, target).
const DEFAULTS: [(&str, &str); 2] = [("GPT", "chatgptGPT"), ("readerAiAssistant", "normalReaderAiAssistant")];
/// Tags whose bean the app looks up under another target: (tag, target). The translate service
/// asks with tag `FY` and gates the ONYX engine (Volcengine, libreboox's `service/translate*`) on
/// target `feishuFY` (`TranslationProvider.toTarget`, proven from the vendor code). Bing, Google and
/// Baidu call their providers directly and are not enabled here.
/// Speech recognition asks with tag `NLP`; every engine is gated on target `onyxNLP`
/// (`SpeechRecProvider.getQuotaTarget`, proven).
const TAGGED: [(&str, &str); 2] = [("FY", "feishuFY"), ("NLP", "onyxNLP")];

/// Whether `powers::handle` answers this method and (API-relative) path.
pub fn owns(method: &Method, path: &str) -> bool {
    matches!(
        (method, path),
        (
            &Method::POST,
            "/userPowers/useinfo" | "/userPowers/updateUseinfo" | "/userPowers/uselimit" | "/boox/resource/batchUpdate"
        ) | (&Method::GET, "/boox/resource/layout")
    )
}

pub async fn handle(st: &AppState, path: &str, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    // The notes app sends no token here, and `{version:1}` reveals nothing.
    if path == "/boox/resource/layout" {
        return result(json!({"version": 1}));
    }
    if let Err(status) = super::account::authenticate(st, &parts.headers).await {
        return envelope::fail(status);
    }
    // The body is dropped unread unless a form field is needed.
    let bytes = match path {
        "/boox/resource/batchUpdate" => return result(json!({"items": []})),
        _ => match to_bytes(body, BODY_MAX).await {
            Ok(b) => b,
            Err(_) => return envelope::fail(StatusCode::BAD_REQUEST),
        },
    };
    let now_ms = (st.store.clock)().saturating_mul(1000);
    let field = |name: &str| -> Vec<String> {
        url::form_urlencoded::parse(&bytes).filter(|(k, _)| k == name).map(|(_, v)| v.into_owned()).collect()
    };
    let first = |name: &str| field(name).into_iter().next().unwrap_or_default();
    let data = match path {
        "/userPowers/useinfo" => {
            let tag = first("tag");
            let mut list: Vec<(String, String)> =
                DEFAULTS.iter().map(|(t, n)| ((*t).to_owned(), (*n).to_owned())).collect();
            // The app looks permissions up by tag: a tag beyond the defaults gets its own bean.
            if !tag.is_empty() && tag.len() <= NAME_MAX && !list.iter().any(|(t, _)| *t == tag) {
                let target =
                    TAGGED.iter().find(|(t, _)| *t == tag).map_or_else(|| tag.clone(), |(_, n)| (*n).to_owned());
                list.push((tag.clone(), target));
            }
            Value::Array(list.iter().map(|(tag, target)| bean(tag, target, now_ms)).collect())
        }
        "/userPowers/updateUseinfo" => {
            let (tag, target) = (first("tag"), first("target"));
            let tag = if tag.is_empty() { default_tag(&target) } else { tag };
            bean(&tag, &target, now_ms)
        }
        _ => {
            let list: Vec<Value> = names(field("targets").into_iter())
                .iter()
                .map(|target| bean(&default_tag(target), target, now_ms))
                .collect();
            Value::Array(list)
        }
    };
    result(data)
}

/// `{"result_code":0,"code":0,"message":"","data":…}`.
pub(super) fn result(data: Value) -> Response {
    axum::response::IntoResponse::into_response(axum::Json(
        json!({"result_code": 0, "code": 0, "message": "", "data": data}),
    ))
}

/// Comma-separated names, trimmed, bounded in number and length, without repeats.
fn names(values: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in values {
        for n in v.split(',').map(str::trim).filter(|n| !n.is_empty() && n.len() <= NAME_MAX) {
            if out.len() < TARGETS_MAX && !out.iter().any(|o| o == n) {
                out.push(n.to_owned());
            }
        }
    }
    out
}

fn default_tag(target: &str) -> String {
    DEFAULTS
        .iter()
        .chain(TAGGED.iter())
        .find(|(_, t)| *t == target)
        .map(|(tag, _)| (*tag).to_owned())
        .unwrap_or_default()
}

/// A `PermissionInfoBean` that passes the app's gate (`enable && used < limit`).
fn bean(tag: &str, target: &str, now_ms: i64) -> Value {
    let tag = if tag.len() <= NAME_MAX { tag } else { "" };
    let target = if target.len() <= NAME_MAX { target } else { "" };
    json!({
        "name": target, "tag": tag, "target": target, "engine": "", "level": 0, "enable": true,
        "dayTimes": LIMIT, "allTimes": LIMIT, "usedDayTimes": 0, "usedAllTimes": 0,
        "isWarning": false, "updateAt": now_ms,
    })
}
