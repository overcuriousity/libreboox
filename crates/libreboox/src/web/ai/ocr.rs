//! Page OCR on Integrations, AI (`#ai-ocr`): the languages the tablet's pages are read in, out of
//! those Tesseract has on this server.

use askama::Template;
use axum::extract::{RawForm, State};
use axum::response::Response;
use oc_kit::ui::{Html, Icon, Notice};

use super::super::Ctx;
use super::super::integrations::{badge, done};
use super::respond;
use crate::ai::ocr::OcrError;
use crate::app::AppState;
use crate::error::Error;
use crate::settings::Field;

struct Choice {
    name: String,
    checked: bool,
    /// Chosen, but Tesseract no longer has it: every page fails until it is unticked.
    gone: bool,
}

#[derive(Template)]
#[template(path = "ai_ocr.html")]
struct OcrView {
    state: Html,
    choices: Vec<Choice>,
    /// Why there is nothing to choose, or what stops the chosen languages.
    problem: Option<Html>,
    err: Option<Html>,
}

/// The section; `err` is a refused save.
pub(super) async fn section(st: &AppState, err: Option<String>) -> Html {
    let chosen = st.settings.current().ai.ocr.clone();
    let installed = crate::ai::ocr::languages(&st.ai.ocr()).await;
    let problem = match &installed {
        Err(OcrError::Missing) => Some("Tesseract is not installed on this server."),
        Err(_) => Some("Tesseract does not start on this server."),
        Ok(l) if l.is_empty() => Some("Tesseract has no languages on this server."),
        Ok(l) if chosen.iter().any(|c| !l.contains(c)) => {
            Some("A chosen language is no longer installed. Untick it or install it again.")
        }
        Ok(_) => None,
    };
    let state = match (chosen.is_empty(), problem.is_some()) {
        (true, _) => badge("none", Icon::Info, "Off"),
        (false, true) => badge("danger", Icon::Danger, "Failing"),
        (false, false) => badge("success", Icon::Success, "On"),
    };
    let installed = installed.unwrap_or_default();
    let mut choices: Vec<Choice> =
        installed.iter().map(|l| Choice { name: l.clone(), checked: chosen.contains(l), gone: false }).collect();
    let gone = chosen.iter().filter(|c| !installed.contains(c));
    choices.extend(gone.map(|l| Choice { name: l.clone(), checked: true, gone: true }));
    let problem = problem.map(|p| Html::from(Notice::warning(p)));
    Html::render(&OcrView { state, choices, problem, err: err.map(|e| Html::from(Notice::danger(e))) })
}

/// Saves the ticked languages (`lang`, repeated); none turns OCR off. Answers the section.
pub(super) async fn save(State(st): State<AppState>, _ctx: Ctx, RawForm(form): RawForm) -> Result<Response, Error> {
    let mut langs: Vec<String> = Vec::new();
    for (k, v) in url::form_urlencoded::parse(&form) {
        if k == "lang" && !langs.iter().any(|l| *l == v) {
            langs.push(v.into_owned());
        }
    }
    match st.settings.update(&st.store, |i| i.ai.ocr = langs).await {
        Ok(()) => {
            crate::ai::cloud_config::publish_soon(&st);
            Ok(respond(vec![section(&st, None).await], vec![done("Saved.".into())]))
        }
        Err(Error::Invalid { field: Field::OcrLanguage, msg }) => {
            Ok(respond(vec![section(&st, Some(msg)).await], vec![]))
        }
        Err(e) => Err(e),
    }
}
