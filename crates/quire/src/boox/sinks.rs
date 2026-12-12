//! Answers that keep the tablet quiet, and the record of what it asked for.
//!
//! The record holds the method, the path template (see [`super::template`]), a category, a count and
//! two times. It never reads the body, the query, a header or the client address.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{Method, StatusCode};
use axum::response::Response;
use oc_kit::OcError;

use super::{envelope, template};
use crate::error::Error;
use crate::store::Store;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Telemetry,
    Refused,
    Unknown,
}

impl Category {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Telemetry => "telemetry",
            Self::Refused => "refused",
            Self::Unknown => "unknown",
        }
    }
}

/// Distinct (method, template) rows kept. Later new ones are counted in the overflow row, which does
/// not count toward the cap.
pub const MAX_ROWS: i64 = 2000;
const OVERFLOW_METHOD: &str = "*";
const OVERFLOW_TEMPLATE: &str = "{overflow}";
const OVERFLOW_CATEGORY: &str = "overflow";
/// Longest method stored; HTTP allows any token.
const METHOD_MAX: usize = 16;

/// Records one request. Best effort: a failure is logged with the category only and never changes
/// the answer.
pub async fn record(store: &Store, method: &Method, path: &str, category: Category) {
    if let Err(e) = try_record(store, method, path, category).await {
        tracing::warn!(route = category.as_str(), error = %e, "Could not record a request.");
    }
}

/// Records the request and answers `404` in the envelope (telemetry and refused routes).
pub async fn refuse(store: &Store, method: &Method, path: &str, category: Category) -> Response {
    record(store, method, path, category).await;
    envelope::fail(StatusCode::NOT_FOUND)
}

async fn try_record(store: &Store, method: &Method, path: &str, category: Category) -> Result<(), Error> {
    let method = truncate(method.as_str(), METHOD_MAX);
    let tpl = template(path);
    let cat = category.as_str();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    // One statement, so the count and the insert see the same table (SQLite serialises writers).
    let done = sqlx::query!(
        r#"INSERT INTO unknown_request (method, template, category, count, first_seen, last_seen)
           SELECT ?1, ?2, ?3, 1, ?4, ?4
           WHERE EXISTS (SELECT 1 FROM unknown_request WHERE method = ?1 AND template = ?2)
              OR (SELECT COUNT(*) FROM unknown_request WHERE NOT (method = ?5 AND template = ?6)) < ?7
           ON CONFLICT (method, template) DO UPDATE SET count = count + 1, last_seen = excluded.last_seen"#,
        method,
        tpl,
        cat,
        now,
        OVERFLOW_METHOD,
        OVERFLOW_TEMPLATE,
        MAX_ROWS,
    )
    .execute(store.pool())
    .await
    .map_err(OcError::from)?;
    if done.rows_affected() == 0 {
        sqlx::query!(
            r#"INSERT INTO unknown_request (method, template, category, count, first_seen, last_seen)
               VALUES (?1, ?2, ?3, 1, ?4, ?4)
               ON CONFLICT (method, template) DO UPDATE SET count = count + 1, last_seen = excluded.last_seen"#,
            OVERFLOW_METHOD,
            OVERFLOW_TEMPLATE,
            OVERFLOW_CATEGORY,
            now,
        )
        .execute(store.pool())
        .await
        .map_err(OcError::from)?;
    }
    Ok(())
}

fn truncate(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
