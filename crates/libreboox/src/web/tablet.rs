//! Integrations → Tablet: the link to Tablet apps, the block list, and the reference (`crate::reference`): every host and
//! setting with how it is handled, the features behind the cluster entry, and what each tablet's
//! companion last measured (Check connections), judged against the reference.

use askama::Template;
use axum::Form;
use axum::Router;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use oc_kit::ui::{Html, Icon, Notice};
use serde::Deserialize;

use super::integrations::{badge, utc};
use super::{Ctx, code_spans, everyday};
use crate::app::AppState;
use crate::error::Error;
use crate::reference::{self, Judged, State as Measure};
use crate::settings::{Field, MAX_FILTER_ENTRIES, normalize_entry};

const PAGE: &str = "/integrations/tablet";

pub fn routes() -> Router<AppState> {
    Router::new().route(PAGE, get(page)).route("/integrations/tablet/blocked", post(save_blocked))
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
    /// The owner's filter entries, one per line (or the text just refused).
    entries: String,
    /// The outcome of the last save.
    notice: Option<Html>,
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

async fn view(st: &AppState, entries: Option<String>, notice: Option<Notice>) -> Result<View, Error> {
    let integ = st.settings.current();
    let latest = reference::latest(&st.store).await?;
    Ok(View {
        entries: entries.unwrap_or_else(|| integ.filter.custom.join("\n")),
        notice: notice.map(Html::from),
        blocklist: super::blocklist::LIST,
        blocklist_hosts: super::blocklist::HOSTS,
        features: reference::features(&integ)
            .into_iter()
            .map(|f| FeatureRow { badge: state_badge(f.state), set_in: code_spans(f.set_in), f })
            .collect(),
        measured: latest
            .into_iter()
            .map(|(id, model, at, r)| {
                let rows =
                    reference::judge(&st.cfg, st.store.uid(), &st.store.bucket(), Some(&r), &integ.filter.custom);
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
        reference: reference::judge(&st.cfg, st.store.uid(), &st.store.bucket(), None, &integ.filter.custom)
            .into_iter()
            .map(|j| row_view(j, false))
            .collect(),
    })
}

#[derive(Deserialize)]
struct SavedQuery {
    saved: Option<String>,
}

async fn page(State(st): State<AppState>, ctx: Ctx, Query(q): Query<SavedQuery>) -> Result<Response, Error> {
    let notice = q.saved.map(|_| Notice::success("Saved."));
    Ok(everyday(&ctx, "/integrations", "Tablet", Html::render(&view(&st, None, notice).await?)).into_response())
}

#[derive(Deserialize)]
struct BlockedForm {
    #[serde(default)]
    entries: String,
}

/// `entry` blocks `host`: it is the name itself or a parent of it (a leading `*.` counts for nothing).
fn covers(entry: &str, host: &str) -> bool {
    let e = entry.strip_prefix("*.").unwrap_or(entry);
    host == e || host.ends_with(&format!(".{e}"))
}

/// The entries of the text: one per line, `#` lines and blanks skipped, each normalized, repeats
/// dropped (the first stays). `Err` is the first line that is not a host name.
fn parse_entries(text: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let e = normalize_entry(line).ok_or_else(|| format!("{line:?} is not a host name."))?;
        if !out.contains(&e) {
            out.push(e);
        }
    }
    Ok(out)
}

async fn save_blocked(State(st): State<AppState>, ctx: Ctx, Form(f): Form<BlockedForm>) -> Result<Response, Error> {
    let refuse = |msg: String| async {
        let page = view(&st, Some(f.entries.clone()), Some(Notice::danger(msg))).await?;
        Ok::<_, Error>(everyday(&ctx, "/integrations", "Tablet", Html::render(&page)).into_response())
    };
    let entries = match parse_entries(&f.entries) {
        Ok(e) if e.len() > MAX_FILTER_ENTRIES => {
            return refuse(format!("Use at most {MAX_FILTER_ENTRIES} entries.")).await;
        }
        Ok(e) => e,
        Err(msg) => return refuse(msg).await,
    };
    let host = st.cfg.public_url.host_str().unwrap_or_default().to_ascii_lowercase();
    if let Some(e) = entries.iter().find(|e| covers(e, &host)) {
        return refuse(format!("{e:?} would block this server ({host}). Remove it.")).await;
    }
    match st.settings.update(&st.store, |i| i.filter.custom = entries).await {
        Ok(()) => Ok(Redirect::to(&format!("{PAGE}?saved=1")).into_response()),
        Err(Error::Invalid { field: Field::FilterEntry, msg }) => refuse(msg).await,
        Err(e) => Err(e),
    }
}
