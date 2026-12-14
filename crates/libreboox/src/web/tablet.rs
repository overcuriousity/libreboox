//! Integrations → Tablet: the values the tablet is given (captive portal check, time server), the
//! link to Tablet apps, the block list, and the reference (`crate::reference`): every host and
//! setting with how it is handled, the features behind the cluster entry, and what each tablet's
//! companion last measured (Troubleshooting → Check connections), judged against the reference.

use askama::Template;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Form, Router};
use oc_kit::ui::{Html, Icon, Notice};
use serde::Deserialize;
use url::Url;

use super::integrations::{addr, badge, done, field_message, utc};
use super::{Ctx, everyday};
use crate::app::AppState;
use crate::boox::cluster::DEFAULT_NTP;
use crate::error::Error;
use crate::reference::{self, Judged, State as Measure};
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
    features: Vec<FeatureRow>,
    /// One per tablet with a measurement, newest first.
    measured: Vec<Measured>,
    /// The reference without measurement (shown when no tablet sent one).
    reference: Vec<RowView>,
}

struct FeatureRow {
    f: reference::Feature,
    badge: Html,
}

impl View {
    fn err(&self, name: &str) -> Option<Html> {
        self.errors.iter().find(|(n, _)| *n == name).map(|(_, m)| Html::from(Notice::danger(m.clone())))
    }
}

struct LineView {
    badge: Html,
    item: String,
    via: &'static str,
    expected: String,
    result: String,
}

/// An area of the table: its first line carries the area cell (`rowspan` = `lines.len()`).
struct RowView {
    label: &'static str,
    set_by: &'static str,
    lines: Vec<LineView>,
}

struct Measured {
    device: String,
    received: String,
    rows: Vec<RowView>,
    summary: String,
}

fn state_badge(s: Measure) -> Html {
    match s {
        Measure::Ok => badge("success", Icon::Success, "OK"),
        Measure::Warn => badge("warning", Icon::Warning, "Check"),
        Measure::Fail => badge("danger", Icon::Danger, "Wrong"),
        Measure::Info => badge("none", Icon::Info, "Info"),
    }
}

fn row_view(j: Judged, measured: bool) -> RowView {
    RowView {
        label: j.label,
        set_by: j.set_by,
        lines: j
            .lines
            .into_iter()
            .map(|l| LineView {
                badge: if measured { state_badge(l.state) } else { Html::raw("") },
                item: l.item,
                via: l.via,
                expected: l.expected,
                result: l.result,
            })
            .collect(),
    }
}

/// The page with `form` (the saved values when `None`) and the messages of refused fields.
async fn view(st: &AppState, form: Option<TabletForm>, errors: Vec<(&'static str, String)>) -> Result<View, Error> {
    let integ = st.settings.current();
    let form = form.unwrap_or_else(|| TabletForm {
        captive: integ.captive_portal_url.as_ref().map(|u| u.to_string()).unwrap_or_default(),
        ntp: integ.ntp_override.clone().unwrap_or_default(),
    });
    let latest = reference::latest(&st.store).await?;
    Ok(View {
        captive: addr(&form.captive),
        captive_default: addr(&format!("{}/generate_204", st.cfg.base())),
        ntp: form.ntp,
        ntp_default: DEFAULT_NTP.join(", "),
        blocklist: super::blocklist::LIST,
        blocklist_hosts: super::blocklist::HOSTS,
        errors,
        features: reference::features(&integ)
            .into_iter()
            .map(|f| FeatureRow { badge: state_badge(f.state), f })
            .collect(),
        measured: latest
            .into_iter()
            .map(|(id, model, at, r)| {
                let rows = reference::judge(&st.cfg, &integ, st.store.uid(), &st.store.bucket(), Some(&r));
                let count = |s: Measure| rows.iter().flat_map(|j| &j.lines).filter(|l| l.state == s).count();
                let summary = format!(
                    "{} OK, {} to check, {} wrong.",
                    count(Measure::Ok),
                    count(Measure::Warn),
                    count(Measure::Fail)
                );
                Measured {
                    device: format!(
                        "{} ({})",
                        if model.is_empty() { "Tablet" } else { &model },
                        &id[..id.len().min(8)]
                    ),
                    received: utc(at),
                    summary,
                    rows: rows.into_iter().map(|j| row_view(j, true)).collect(),
                }
            })
            .collect(),
        reference: reference::judge(&st.cfg, &integ, st.store.uid(), &st.store.bucket(), None)
            .into_iter()
            .map(|j| row_view(j, false))
            .collect(),
    })
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    Ok(everyday(&ctx, "/integrations", "Tablet", Html::render(&view(&st, None, vec![]).await?)).into_response())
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
                return Ok(answer(&view(&st, Some(f), vec![(name, msg.into())]).await?, None));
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
        Ok(_) => Ok(answer(&view(&st, None, vec![]).await?, Some(done("Saved.".into())))),
        Err(Error::Invalid { field, .. }) => {
            let (name, msg) = field_message(field);
            Ok(answer(&view(&st, Some(f), vec![(name, msg.into())]).await?, None))
        }
        Err(e) => Err(e),
    }
}
