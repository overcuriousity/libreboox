//! The owner's account: appearance and passkeys.

use askama::Template;
use axum::Router;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use oc_kit::auth::passkeys;
use oc_kit::ui::{Fact, Facts, Html, HxAttrs, PasskeyList, Select};

use super::{Ctx, everyday};
use crate::app::AppState;
use crate::error::Error;

pub fn routes() -> Router<AppState> {
    Router::new().route("/account", get(page))
}

#[derive(Template)]
#[template(path = "account.html")]
struct AccountPage {
    who: Facts,
    theme: Select,
    density: Select,
    passkeys: Html,
}

fn options(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(v, t)| ((*v).to_owned(), (*t).to_owned())).collect()
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    let theme = Select {
        name: "theme".into(),
        label: "Theme".into(),
        options: options(&[("system", "Follow the system"), ("light", "Light"), ("dark", "Dark")]),
        selected: ctx.prefs.theme.as_str().into(),
        attrs: HxAttrs::new().with("data-oc-pref-select", "theme"),
    };
    let density = Select {
        name: "density".into(),
        label: "Text size".into(),
        options: options(&[("default", "Default"), ("compact", "Compact")]),
        selected: ctx.prefs.density.as_str().into(),
        attrs: HxAttrs::new().with("data-oc-pref-select", "density"),
    };
    let passkeys = Html::from(PasskeyList {
        passkeys: passkeys::list_items(st.store.pool(), ctx.user.id).await?,
        enabled: st.auth.webauthn.is_some(),
    });
    let who = Facts { rows: vec![Fact::new("Username", ctx.user.username.clone()).mono().copy()] };
    let body = Html::render(&AccountPage { who, theme, density, passkeys });
    Ok(everyday(&ctx, "/account", "Account", body).into_response())
}
