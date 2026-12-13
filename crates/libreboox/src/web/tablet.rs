//! Integrations → Tablet: the values the tablet is given (captive portal check, time server), the
//! link to Tablet apps, and the block list.

use askama::Template;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Form, Router};
use oc_kit::ui::{Html, Notice};
use serde::Deserialize;
use url::Url;

use super::integrations::{addr, done, field_message};
use super::{Ctx, everyday};
use crate::app::AppState;
use crate::boox::cluster::DEFAULT_NTP;
use crate::error::Error;
use crate::settings::Field;

const PAGE: &str = "/integrations/tablet";

pub fn routes() -> Router<AppState> {
    Router::new().route(PAGE, get(page).post(save))
}

#[derive(Deserialize, Default)]
struct TabletForm {
    #[serde(default)]
    captive: String,
    #[serde(default)]
    ntp: String,
}

#[derive(Template)]
#[template(path = "tablet.html")]
struct View {
    captive: Html,
    captive_default: Html,
    ntp: String,
    ntp_default: String,
    blocklist: &'static str,
    blocklist_hosts: &'static str,
    errors: Vec<(&'static str, String)>,
}

impl View {
    fn err(&self, name: &str) -> Option<Html> {
        self.errors.iter().find(|(n, _)| *n == name).map(|(_, m)| Html::from(Notice::danger(m.clone())))
    }
}

/// The page with `form` (the saved values when `None`) and the messages of refused fields.
fn view(st: &AppState, form: Option<TabletForm>, errors: Vec<(&'static str, String)>) -> View {
    let integ = st.settings.current();
    let form = form.unwrap_or_else(|| TabletForm {
        captive: integ.captive_portal_url.as_ref().map(|u| u.to_string()).unwrap_or_default(),
        ntp: integ.ntp_override.clone().unwrap_or_default(),
    });
    View {
        captive: addr(&form.captive),
        captive_default: addr(&format!("{}/generate_204", st.cfg.base())),
        ntp: form.ntp,
        ntp_default: DEFAULT_NTP.join(", "),
        blocklist: super::blocklist::LIST,
        blocklist_hosts: super::blocklist::HOSTS,
        errors,
    }
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Response {
    everyday(&ctx, "/integrations", "Tablet", Html::render(&view(&st, None, vec![]))).into_response()
}

fn answer(v: &View, notice: Option<Notice>) -> Response {
    Html::join(std::iter::once(Html::render(v)).chain(notice.map(Notice::oob))).into_response()
}

async fn save(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<TabletForm>) -> Result<Response, Error> {
    let captive = match f.captive.trim() {
        "" => None,
        s => match Url::parse(s) {
            Ok(u) => Some(u),
            Err(_) => {
                let (name, msg) = field_message(Field::CaptivePortal);
                return Ok(answer(&view(&st, Some(f), vec![(name, msg.into())]), None));
            }
        },
    };
    let ntp = Some(f.ntp.trim().to_owned()).filter(|s| !s.is_empty());
    let result = st
        .settings
        .update(&st.store, |i| {
            i.captive_portal_url = captive;
            i.ntp_override = ntp;
        })
        .await;
    match result {
        Ok(_) => Ok(answer(&view(&st, None, vec![]), Some(done("Saved.".into())))),
        Err(Error::Invalid { field, .. }) => {
            let (name, msg) = field_message(field);
            Ok(answer(&view(&st, Some(f), vec![(name, msg.into())]), None))
        }
        Err(e) => Err(e),
    }
}
