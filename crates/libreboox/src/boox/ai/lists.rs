//! The model and prompt lists: `GET service/ai/modelConfig` and `GET ai/prompt/list` (both without a
//! bearer, R§3: ksync sends none).
//!
//! Both answer from the owner's settings (`AiSettings.tablet_models`, `prompts`) and never call the
//! endpoint. With AI not set up (no endpoint or no chat model) they keep today's answer.
//!
//! - `modelConfig`: `ok({"count":n,"list":[…]})`, one row per tablet model (`uniqueId` and `model`
//!   are its id, `engine` is `libreboox`, `isNormal` marks the default, `level` 0); `page` and
//!   `pageSize` slice the list when given, `count` stays the total. With no tablet models: one row
//!   `default`.
//! - `prompt/list`: not the `ok()` envelope (R§3): `{"result_code":0,"message":"","data":{pageCount,
//!   pageSize,rowCount,rows:[{key,desc,scene}],unloginCacheDays,wordCount}}`; rows are the prompts
//!   of the query's `scene` (default `conversation`), or one `default` row when none is stored.
//!   ksync reads each row as `PromptInfo` and keeps `key` (the name it sends back) and `desc` (the
//!   chip's text); `name`/`title` left the chips blank (tablet, 2026-12-15).
//!   `unloginCacheDays` 30 and `wordCount` 100000 are guesses; paging is not applied.

use axum::Json;
use axum::extract::Request;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::{ok, today};
use crate::ai::seen::{self, Kind};
use crate::app::AppState;
use crate::settings::Feature;

const PAGE_SIZE_DEFAULT: i64 = 20;
const ENGINE: &str = "libreboox";

fn query(req: &Request) -> Vec<(String, String)> {
    url::form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn number(q: &[(String, String)], key: &str) -> Option<i64> {
    q.iter().find(|(k, _)| k == key).and_then(|(_, v)| v.trim().parse().ok())
}

fn model_row(id: &str, name: &str, default: bool, at: i64) -> Value {
    json!({
        "uniqueId": id, "createdAt": at, "updatedAt": at, "name": name, "engine": ENGINE, "model": id,
        "isNormal": default, "isShow": true, "level": 0,
    })
}

fn model_config(st: &AppState, q: &[(String, String)]) -> Response {
    let models = st.settings.current().ai.tablet_models.clone();
    let at = st.store.now().saturating_mul(1000);
    let mut rows: Vec<Value> = models.iter().map(|m| model_row(&m.id, &m.name, m.default, at)).collect();
    if rows.is_empty() {
        rows.push(model_row("default", ENGINE, true, at));
    }
    let count = rows.len() as i64;
    if let Some(size) = number(q, "pageSize").filter(|n| *n > 0) {
        let page = number(q, "page").unwrap_or(1).max(1);
        let skip = usize::try_from((page - 1).saturating_mul(size)).unwrap_or(usize::MAX);
        rows = rows.into_iter().skip(skip).take(usize::try_from(size).unwrap_or(usize::MAX)).collect();
    }
    ok(json!({"count": count, "list": rows}))
}

fn prompt_list(st: &AppState, q: &[(String, String)]) -> Response {
    let scene = q.iter().find(|(k, _)| k == "scene").map_or("conversation", |(_, v)| v.as_str());
    let scene = if scene.is_empty() { "conversation" } else { scene };
    let mut rows: Vec<Value> = st
        .settings
        .current()
        .ai
        .prompts
        .iter()
        .filter(|p| p.scene == scene)
        .map(|p| json!({"key": p.name, "desc": p.title, "scene": p.scene}))
        .collect();
    if rows.is_empty() {
        rows.push(json!({"key": "default", "desc": "Ask", "scene": scene}));
    }
    let size = number(q, "pageSize").filter(|n| *n > 0).unwrap_or(PAGE_SIZE_DEFAULT);
    Json(json!({
        "result_code": 0,
        "message": "",
        "data": {
            "pageCount": 1, "pageSize": size, "rowCount": rows.len(), "rows": rows,
            "unloginCacheDays": 30, "wordCount": 100_000,
        },
    }))
    .into_response()
}

/// Every route of this feature (see `super::ROUTES`); `key` is the API-relative path.
pub async fn handle(st: &AppState, key: &str, req: Request) -> Response {
    if st.settings.current().ai.model_for(Feature::Chat).is_none() {
        return today(st, req.method(), req.uri().path()).await;
    }
    let q = query(&req);
    match key {
        "/service/ai/modelConfig" => model_config(st, &q),
        "/ai/prompt/list" => {
            if let Some((_, scene)) = q.iter().find(|(k, _)| k == "scene") {
                seen::record(&st.store, Kind::ListScene, scene).await;
            }
            prompt_list(st, &q)
        }
        _ => today(st, req.method(), req.uri().path()).await,
    }
}
