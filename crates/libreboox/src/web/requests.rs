//! The record of requests libreboox did not serve: unknown paths, telemetry and refused calls.

use askama::Template;
use axum::Router;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use oc_kit::OcError;
use oc_kit::ui::{CopyButton, Html};
use serde::Deserialize;

use super::{Ctx, everyday, when};
use crate::app::AppState;
use crate::error::Error;
use crate::store::Store;

/// Rows shown at most; the record itself holds up to 2000.
pub const SHOWN: i64 = 500;

pub fn routes() -> Router<AppState> {
    Router::new().route("/requests", get(page))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Filter {
    Unknown,
    Telemetry,
    Refused,
}

impl Filter {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Telemetry => "telemetry",
            Self::Refused => "refused",
        }
    }
}

#[derive(Deserialize)]
struct Params {
    category: Option<Filter>,
}

pub struct RequestRow {
    pub method: String,
    pub template: String,
    pub category: String,
    pub count: i64,
    pub first_seen: Option<i64>,
    pub last_seen: Option<i64>,
}

impl Store {
    /// The newest `limit` rows (by last seen) of one category or all, and how many there are.
    pub async fn requests(&self, filter: Option<Filter>, limit: i64) -> Result<(Vec<RequestRow>, i64), Error> {
        let cat = filter.map(Filter::as_str);
        let rows = sqlx::query!(
            r#"SELECT method AS "method!", template AS "template!", category AS "category!", count AS "count!",
                      first_seen, last_seen
               FROM unknown_request WHERE ?1 IS NULL OR category = ?1
               ORDER BY last_seen DESC, method, template LIMIT ?2"#,
            cat,
            limit
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        let total = sqlx::query_scalar!("SELECT COUNT(*) FROM unknown_request WHERE ?1 IS NULL OR category = ?1", cat)
            .fetch_one(self.pool())
            .await
            .map_err(OcError::from)?;
        let rows = rows
            .into_iter()
            .map(|r| RequestRow {
                method: r.method,
                template: r.template,
                category: r.category,
                count: r.count,
                first_seen: r.first_seen,
                last_seen: r.last_seen,
            })
            .collect();
        Ok((rows, total))
    }
}

#[derive(Template)]
#[template(path = "requests.html")]
struct RequestsPage {
    rows: Vec<RequestRow>,
    total: i64,
    /// A category is chosen (the empty state then speaks of the filter).
    filtered: bool,
    filters: Vec<(String, &'static str, bool)>,
}

impl RequestsPage {
    fn when(secs: &Option<i64>) -> String {
        when(*secs)
    }

    fn copy(r: &RequestRow) -> CopyButton {
        CopyButton::new(&r.template, "path")
    }

    fn capped(&self) -> bool {
        self.total > SHOWN
    }

    fn shown(&self) -> i64 {
        SHOWN
    }
}

async fn page(State(st): State<AppState>, ctx: Ctx, Query(p): Query<Params>) -> Result<Response, Error> {
    let (rows, total) = st.store.requests(p.category, SHOWN).await?;
    let filters = [
        (None, "All"),
        (Some(Filter::Unknown), "Unknown"),
        (Some(Filter::Telemetry), "Telemetry"),
        (Some(Filter::Refused), "Refused"),
    ]
    .into_iter()
    .map(|(f, label)| {
        let href = f.map_or_else(|| "/requests".to_owned(), |f| format!("/requests?category={}", f.as_str()));
        (href, label, f == p.category)
    })
    .collect();
    let body = Html::render(&RequestsPage { rows, total, filtered: p.category.is_some(), filters });
    Ok(everyday(&ctx, "/requests", "Requests", body).into_response())
}
