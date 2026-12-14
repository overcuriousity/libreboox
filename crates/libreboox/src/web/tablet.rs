//! Integrations → Tablet: the link to Tablet apps, the block list, and the reference (`crate::reference`): every host and
//! setting with how it is handled, the features behind the cluster entry, and what each tablet's
//! companion last measured (Check connections), judged against the reference.

use askama::Template;
use axum::Router;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use oc_kit::ui::{Html, Icon};

use super::integrations::{badge, utc};
use super::{Ctx, code_spans, everyday};
use crate::app::AppState;
use crate::error::Error;
use crate::reference::{self, Judged, State as Measure};

const PAGE: &str = "/integrations/tablet";

pub fn routes() -> Router<AppState> {
    Router::new().route(PAGE, get(page))
}

#[derive(Template)]
#[template(path = "tablet.html")]
struct View {
    blocklist: &'static str,
    blocklist_hosts: &'static str,
    features: Vec<FeatureRow>,
    /// One per tablet with a measurement, newest first.
    measured: Vec<Measured>,
    /// The reference without measurement (shown when no tablet sent one).
    reference: Vec<RowView>,
}

struct FeatureRow {
    f: reference::Feature,
    badge: Html,
    set_in: Html,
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

async fn view(st: &AppState) -> Result<View, Error> {
    let integ = st.settings.current();
    let latest = reference::latest(&st.store).await?;
    Ok(View {
        blocklist: super::blocklist::LIST,
        blocklist_hosts: super::blocklist::HOSTS,
        features: reference::features(&integ)
            .into_iter()
            .map(|f| FeatureRow { badge: state_badge(f.state), set_in: code_spans(f.set_in), f })
            .collect(),
        measured: latest
            .into_iter()
            .map(|(id, model, at, r)| {
                let rows = reference::judge(&st.cfg, st.store.uid(), &st.store.bucket(), Some(&r));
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
        reference: reference::judge(&st.cfg, st.store.uid(), &st.store.bucket(), None)
            .into_iter()
            .map(|j| row_view(j, false))
            .collect(),
    })
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    Ok(everyday(&ctx, "/integrations", "Tablet", Html::render(&view(&st).await?)).into_response())
}
