//! Whether Sync Gateway answers and holds libreboox's database, and what the blob store holds.

use askama::Template;
use axum::Router;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use oc_kit::OcError;
use oc_kit::ui::{Html, Icon, IconSize};

use super::{Ctx, everyday};
use crate::app::AppState;
use crate::error::Error;
use crate::store::Store;

pub fn routes() -> Router<AppState> {
    Router::new().route("/status", get(page))
}

impl Store {
    /// Stored objects and their total size in bytes.
    pub async fn blob_totals(&self) -> Result<(i64, i64), Error> {
        let r =
            sqlx::query!(r#"SELECT COUNT(*) AS "objects!: i64", COALESCE(SUM(size), 0) AS "bytes!: i64" FROM blob"#)
                .fetch_one(self.pool())
                .await
                .map_err(OcError::from)?;
        Ok((r.objects, r.bytes))
    }
}

#[derive(Template)]
#[template(path = "status.html")]
struct StatusPage {
    reachable: bool,
    /// Why the database check failed, if it did.
    database: Option<Html>,
    objects: i64,
    bytes: String,
}

impl StatusPage {
    fn gateway(&self) -> Html {
        state(self.reachable, "Reachable", "Not reachable.")
    }

    fn database(&self) -> Html {
        state(self.database.is_none(), "Set up for libreboox", "Not set up for libreboox.")
    }
}

/// Symbol and words. The failing words end a sentence: what to do follows on its own line.
fn state(ok: bool, yes: &str, no: &str) -> Html {
    let (class, icon, word) = if ok { ("success", Icon::Success, yes) } else { ("danger", Icon::Danger, no) };
    Html::raw(format!(
        "<span class=\"oc-status oc-status--{class}\">{}<span>{word}</span></span>",
        icon.sized(IconSize::Row)
    ))
}

/// Binary units, one decimal from KiB up.
pub(super) fn size(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    let gateway = st.gateway.status().await;
    let (objects, bytes) = st.store.blob_totals().await?;
    let body = Html::render(&StatusPage {
        reachable: gateway.reachable,
        database: gateway.database.err().map(|e| super::code_spans(&e.to_string())),
        objects,
        bytes: size(bytes),
    });
    Ok(everyday(&ctx, "/status", "Status", body).into_response())
}

#[cfg(test)]
mod tests {
    use super::size;

    #[test]
    fn sizes_use_binary_units() {
        assert_eq!(size(0), "0 B");
        assert_eq!(size(1023), "1023 B");
        assert_eq!(size(1024), "1.0 KiB");
        assert_eq!(size(2_501_000), "2.4 MiB");
        assert_eq!(size(5 << 30), "5.0 GiB");
    }
}
