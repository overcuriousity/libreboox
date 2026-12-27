//! Integrations → Sharing: where the QR codes point that NeoReader shows for a shared file. With a
//! bitvault set they open a paste there ([`crate::bitvault`]), otherwise a link of libreboox's own
//! ([`crate::boox::share`]).

use askama::Template;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Form, Router};
use oc_kit::ui::{Html, Notice};
use serde::Deserialize;
use url::Url;

use super::integrations::without_userinfo;
use super::{Ctx, everyday};
use crate::app::AppState;
use crate::bitvault;
use crate::error::Error;
use crate::settings::{BITVAULT_PASSWORD, Field};

const PAGE: &str = "/integrations/sharing";

pub fn routes() -> Router<AppState> {
    Router::new().route(PAGE, get(page).post(save))
}

/// The Integrations overview's line.
pub fn summary(st: &AppState) -> String {
    match st.settings.current().share.bitvault.as_ref().and_then(Url::host_str) {
        Some(host) => format!("QR codes open bitvault at {host}"),
        None => "QR codes open libreboox links".to_owned(),
    }
}

#[derive(Template)]
#[template(path = "sharing.html")]
struct View {
    /// The address stored, or the one just refused.
    url: String,
    has_password: bool,
    error: Option<Html>,
}

async fn section(st: &AppState, refused: Option<(String, String)>) -> Result<Html, Error> {
    let stored = st.settings.current().share.bitvault.as_ref().map(ToString::to_string).unwrap_or_default();
    let (url, error) = refused.map_or((stored, None), |(url, why)| (url, Some(Html::from(Notice::danger(why)))));
    let has_password = st.store.secret(BITVAULT_PASSWORD).await?.is_some();
    Ok(Html::render(&View { url, has_password, error }))
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    Ok(everyday(&ctx, "/integrations", "Sharing", section(&st, None).await?).into_response())
}

#[derive(Deserialize)]
struct SaveForm {
    #[serde(default)]
    url: String,
    #[serde(default)]
    password: String,
}

/// An empty address turns bitvault off. An empty password keeps the stored one, unless the address
/// changed: a password never goes to a server it was not entered for.
async fn save(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<SaveForm>) -> Result<Response, Error> {
    let typed = without_userinfo(&f.url);
    let url = match typed.as_str() {
        "" => None,
        t => match Url::parse(t) {
            Ok(u) => Some(u),
            Err(_) => {
                let why = "The bitvault address must be http or https.".to_owned();
                return Ok(section(&st, Some((typed, why))).await?.into_response());
            }
        },
    };
    let moved = st.settings.current().share.bitvault != url;
    let next = url.clone();
    match st.settings.update(&st.store, move |i| i.share.bitvault = next).await {
        Ok(()) => {}
        Err(Error::Invalid { field: Field::BitvaultUrl, msg }) => {
            return Ok(section(&st, Some((typed, msg))).await?.into_response());
        }
        Err(e) => return Err(e),
    }
    if moved || url.is_none() {
        st.store.delete_secret(BITVAULT_PASSWORD).await?;
    }
    if url.is_some() && !f.password.is_empty() {
        st.store.set_secret(BITVAULT_PASSWORD, &f.password).await?;
    }
    let notice = match url {
        None => Notice::success("Saved. QR codes open libreboox links."),
        Some(u) => {
            let has_password = st.store.secret(BITVAULT_PASSWORD).await?.is_some();
            match bitvault::check(&u, has_password).await {
                Ok(()) => Notice::success("Saved. bitvault answered."),
                Err(e) => Notice::warning(format!("Saved, but sharing will not work yet. {e}")),
            }
        }
    };
    Ok(Html::join([section(&st, None).await?, notice.oob()]).into_response())
}
