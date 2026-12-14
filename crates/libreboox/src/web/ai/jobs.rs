//! The Jobs section of Integrations → AI: the background jobs (meeting minutes, book summary,
//! transcription), which run one at a time (`ai::jobs`): what runs, what waits and behind which job,
//! what finished or failed and why. The section asks for itself every 3 seconds while a job waits
//! or runs, else every 30 seconds (a job the tablet starts then shows up).

use askama::Template;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use oc_kit::ui::{Html, Icon};

use super::{Ctx, JOBS_SHOWN};
use crate::ai::jobs::{Job, JobKind, JobStatus};
use crate::app::AppState;
use crate::error::Error;
use crate::web::integrations::{addr, badge, utc};

struct JobRow {
    what: Html,
    state: Html,
    asked: String,
    started: String,
    finished: String,
    note: Html,
}

#[derive(Template)]
#[template(path = "ai_jobs.html")]
struct JobsView {
    /// A job waits or runs: the section asks again soon.
    active: bool,
    jobs: Vec<JobRow>,
}

fn kind_label(k: JobKind) -> &'static str {
    match k {
        JobKind::Minutes => "Meeting minutes",
        JobKind::BookParse => "Book summary",
        JobKind::Asr => "Transcription",
    }
}

/// The job as a row's first cell and as the job another waits behind: its kind, and a book
/// summary's book.
fn label(j: &Job) -> String {
    match j.input["name"].as_str().filter(|n| j.kind == JobKind::BookParse && !n.is_empty()) {
        Some(name) => format!("{} '{name}'", kind_label(j.kind)),
        None => kind_label(j.kind).to_owned(),
    }
}

fn time(t: Option<i64>) -> String {
    t.map_or_else(|| "–".to_owned(), utc)
}

/// Why a waiting job waits: the running job, and how many asked before it. Jobs take the one job
/// permit in the order they were asked for.
fn waiting_note(j: &Job, all: &[Job]) -> String {
    let ahead =
        all.iter().filter(|o| o.status == JobStatus::Waiting && (o.created_at, &o.id) < (j.created_at, &j.id)).count();
    let more = match ahead {
        0 => String::new(),
        1 => " and 1 more".to_owned(),
        n => format!(" and {n} more"),
    };
    match all.iter().find(|o| o.status == JobStatus::Running) {
        Some(r) => format!("Waiting behind {}, started {}{more}.", label(r), time(r.started_at)),
        None if ahead == 1 => "Waiting behind 1 job asked before it.".to_owned(),
        None if ahead > 1 => format!("Waiting behind {ahead} jobs asked before it."),
        None => "Starting.".to_owned(),
    }
}

fn row(j: &Job, all: &[Job]) -> JobRow {
    let (state, note) = match j.status {
        JobStatus::Waiting => (badge("none", Icon::Info, "Waiting"), waiting_note(j, all)),
        JobStatus::Running => (badge("none", Icon::Info, "Running"), String::new()),
        JobStatus::Done => (badge("success", Icon::Success, "Done"), String::new()),
        JobStatus::Failed => (badge("danger", Icon::Danger, "Failed"), j.error.clone().unwrap_or_default()),
    };
    JobRow {
        what: addr(&label(j)),
        state,
        asked: utc(j.created_at),
        started: time(j.started_at),
        finished: time(j.finished_at),
        note: addr(&note),
    }
}

/// The section.
pub(super) async fn jobs_section(st: &AppState) -> Result<Html, Error> {
    let all = st.store.ai_jobs_recent(JOBS_SHOWN).await?;
    let active = all.iter().any(|j| matches!(j.status, JobStatus::Waiting | JobStatus::Running));
    let jobs = all.iter().map(|j| row(j, &all)).collect();
    Ok(Html::render(&JobsView { active, jobs }))
}

/// The section again (its own poll).
pub(super) async fn jobs_part(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    Ok(jobs_section(&st).await?.into_response())
}
