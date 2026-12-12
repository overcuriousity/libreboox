//! Integrations → Tablet apps: the companion the USB setup installs, the one bundled with this
//! libreboox release, shown read-only (version, SHA-256, signing certificate). Nothing is uploaded.

use askama::Template;
use axum::Router;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use oc_kit::ui::Html;

use super::{Ctx, everyday};
use crate::app::AppState;
use crate::error::Error;

const PAGE: &str = "/integrations/apps";

pub fn routes() -> Router<AppState> {
    Router::new().route(PAGE, get(page))
}

struct Shown {
    version: String,
    sha256: String,
    cert: String,
}

#[derive(Template)]
#[template(path = "tablet_apps.html")]
struct View {
    shown: Option<Shown>,
    /// Why setup cannot install the companion.
    problem: Option<String>,
    path: String,
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    let bundled = st.companion_apk.status().await;
    let view = View {
        shown: bundled.ready().map(|i| Shown {
            version: match i.version_name.as_str() {
                "" => format!("({})", i.version_code),
                name => format!("{name} ({})", i.version_code),
            },
            sha256: i.sha256.clone(),
            cert: i.cert_sha256.clone(),
        }),
        problem: bundled.problem(st.companion_apk.path()),
        path: st.companion_apk.path().display().to_string(),
    };
    Ok(everyday(&ctx, "/integrations", "Tablet apps", Html::render(&view)).into_response())
}
