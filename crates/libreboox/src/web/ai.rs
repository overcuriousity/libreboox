//! Integrations → AI: the owner's OpenAI-compatible endpoint, its API key, the model per feature,
//! the models the tablet's picker shows, and prompts.
//!
//! This page edits the first of the endpoints only (one created here gets [`DEFAULT_ENDPOINT`]).
//! The API key is written to the secret table ([`ai_key_id`]) and never rendered, logged or echoed
//! back. "Test connection" is the only call this page makes, and only with an endpoint saved.
//!
//! Capture (`ai::capture`) is turned on and off here; while it is on, every owner page shows
//! [`banner`]. Its forms answer out-of-band swaps only (the section and the banner), so the same
//! answer serves the AI page and the banner on any other page.

use std::sync::PoisonError;
use std::time::Instant;

use askama::Template;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use oc_kit::OcError;
use oc_kit::ui::{Button, Html, HxAttrs, Icon, Notice};
use rand::RngExt;
use serde::Deserialize;
use url::Url;

use super::integrations::{Accounts, Health, addr, badge, done, utc, without_userinfo};
use super::status::size;
use super::{Ctx, everyday};
use crate::ai::Removed;
use crate::ai::capture::{self, State as CaptureState};
use crate::app::AppState;
use crate::error::Error;
use crate::settings::{
    AiEndpoint, AiSettings, DEFAULT_ENDPOINT, FeatureModels, Field, ModelRef, Prompt, TabletModel, ai_key_id,
};

const PAGE: &str = "/integrations/ai";
/// Longest API key accepted.
const MAX_KEY: usize = 4096;
const ALREADY: &str = "Already there.";
const TOO_LATE: &str = "Undo is no longer possible. Add it again.";
/// Placeholders a prompt template may hold, listed once on the page.
const PLACEHOLDERS: &str = "{author} {book} {text} {lang} {words}";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(PAGE, get(page).post(save))
        .route("/integrations/ai/key", post(save_key))
        .route("/integrations/ai/test", post(test))
        .route("/integrations/ai/models", post(add_model))
        .route("/integrations/ai/models/{id}/remove", post(remove_model))
        .route("/integrations/ai/models/{id}/default", post(make_default))
        .route("/integrations/ai/prompts", post(save_prompt))
        .route("/integrations/ai/prompts/{name}/remove", post(remove_prompt))
        .route("/integrations/ai/restore/{token}", post(restore))
        .route("/integrations/ai/capture", post(capture_turn))
        .route("/integrations/ai/capture/delete", post(capture_delete))
        .route("/integrations/ai/capture/restore/{token}", post(capture_restore))
}

/// The endpoint this page edits: the first one; the id a new one gets when there is none.
fn page_endpoint(ai: &AiSettings) -> (String, Option<&AiEndpoint>) {
    match ai.endpoints.first() {
        Some(e) => (e.id.clone(), Some(e)),
        None => (DEFAULT_ENDPOINT.to_owned(), None),
    }
}

/// The endpoint's state in one word, for the Integrations page.
pub(super) fn state_word(st: &AppState) -> &'static str {
    if st.settings.current().ai.endpoints.is_empty() {
        return "Off";
    }
    match st.ai.health() {
        None => "Not tested",
        Some(Health::Working { .. }) => "Working",
        Some(Health::Failing { .. }) => "Failing",
    }
}

/// One of the six per-feature model inputs.
struct ModelField {
    name: &'static str,
    label: &'static str,
    value: String,
    /// What an empty field means.
    empty: &'static str,
}

struct ModelRow {
    id: String,
    name: String,
    upstream: String,
    default: bool,
}

/// What the forms hold when they are rendered again after a refusal (never the key).
#[derive(Default)]
struct Draft {
    endpoint: Option<EndpointForm>,
    model: Option<ModelForm>,
    prompt: Option<PromptForm>,
    /// Form name → message.
    errors: Vec<(&'static str, String)>,
}

impl Draft {
    fn error(name: &'static str, msg: impl Into<String>) -> Self {
        Self { errors: vec![(name, msg.into())], ..Self::default() }
    }

    /// Shows a refused setting at its form; other errors pass through.
    fn refused(mut self, form: &'static str, e: Error) -> Result<Self, Error> {
        match e {
            Error::Invalid { field, msg } => {
                let msg = match field {
                    Field::AiEndpoint => "Use an http or https address.".into(),
                    Field::AiEndpointHttp => {
                        "Use https. Plain http is accepted only for an address on your own network.".into()
                    }
                    _ => msg,
                };
                self.errors.push((form, msg));
                Ok(self)
            }
            e => Err(e),
        }
    }
}

#[derive(Template)]
#[template(path = "ai.html")]
struct View {
    /// The endpoint's state; "Test connection" replaces it.
    state: Html,
    endpoint: Html,
    main: Vec<ModelField>,
    more: Vec<ModelField>,
    /// The "Other features" disclosure starts open (a value is set or refused).
    more_open: bool,
    key_stored: bool,
    models: Vec<ModelRow>,
    model: ModelForm,
    prompts: Vec<Prompt>,
    prompt: PromptForm,
    placeholders: &'static str,
    errors: Vec<(&'static str, String)>,
    capture: Html,
}

impl View {
    fn err(&self, name: &str) -> Option<Html> {
        self.errors.iter().find(|(n, _)| *n == name).map(|(_, m)| Html::from(Notice::danger(m.clone())))
    }

    fn has_err(&self, name: &str) -> bool {
        self.errors.iter().any(|(n, _)| *n == name)
    }
}

async fn view(st: &AppState, d: Draft) -> Result<View, Error> {
    let integ = st.settings.current();
    let ai = &integ.ai;
    let (id, endpoint) = page_endpoint(ai);
    let form = d
        .endpoint
        .unwrap_or_else(|| EndpointForm::new(endpoint.map(|e| e.url.to_string()).unwrap_or_default(), &ai.models));
    let m = &form;
    let field = |name, label, value: &String, empty| ModelField { name, label, value: value.clone(), empty };
    let main = vec![field("chat", "Chat", &m.chat, "Off"), field("vision", "Images", &m.vision, "Off")];
    let more = vec![
        field("translation", "Translation", &m.translation, "Same as chat"),
        field("summary", "Book summary", &m.summary, "Same as chat"),
        field("minutes", "Meeting minutes", &m.minutes, "Same as images"),
        field("transcription", "Transcription", &m.transcription, "Off"),
    ];
    let more_open = more.iter().any(|f| !f.value.is_empty());
    Ok(View {
        state: state(st, None),
        endpoint: addr(&form.endpoint),
        main,
        more,
        more_open,
        key_stored: st.store.secret(&ai_key_id(&id)).await?.is_some(),
        models: ai
            .tablet_models
            .iter()
            .map(|t| ModelRow {
                id: t.id.clone(),
                name: t.name.clone(),
                upstream: t.upstream.model.clone(),
                default: t.default,
            })
            .collect(),
        model: d.model.unwrap_or_default(),
        prompts: ai.prompts.clone(),
        prompt: d.prompt.unwrap_or_else(|| PromptForm { scene: "conversation".into(), ..PromptForm::default() }),
        placeholders: PLACEHOLDERS,
        errors: d.errors,
        capture: capture_section(st, false),
    })
}

/// The endpoint's state (word, time, reason) and an optional notice under it: the content of
/// `#ai-state`, which "Test connection" replaces alone so typed input stays.
fn state(st: &AppState, notice: Option<Notice>) -> Html {
    let ai = &st.settings.current().ai;
    let (status, detail) = match (ai.endpoints.first(), st.ai.health()) {
        (None, _) => (badge("none", Icon::Info, "Off"), None),
        (Some(_), None) => (badge("none", Icon::Info, "Not tested"), None),
        (Some(_), Some(Health::Working { at })) => (badge("success", Icon::Success, "Working"), Some(utc(at))),
        (Some(_), Some(Health::Failing { at, why })) => {
            (badge("danger", Icon::Danger, "Failing"), Some(format!("{why} {}", utc(at))))
        }
    };
    let mut parts = vec![Html::raw("<p>"), status];
    if let Some(d) = detail {
        parts.push(Html::raw(" <span class=\"oc-secondary\">"));
        parts.push(addr(&d));
        parts.push(Html::raw("</span>"));
    }
    parts.push(Html::raw("</p>"));
    parts.extend(notice.map(Html::from));
    Html::join(parts)
}

/// The whole section, plus any out-of-band notices.
async fn answer(st: &AppState, d: Draft, notices: Vec<Notice>) -> Result<Response, Error> {
    let mut parts = vec![Html::render(&view(st, d).await?)];
    parts.extend(notices.into_iter().map(Notice::oob));
    Ok(Html::join(parts).into_response())
}

fn not_found() -> Error {
    Error::Kit(OcError::NotFound)
}

fn new_id() -> String {
    let mut b = [0u8; 4];
    rand::rng().fill(&mut b);
    hex::encode(b)
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    let body = Html::render(&view(&st, Draft::default()).await?);
    Ok(everyday(&ctx, "/integrations", "AI", body).into_response())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EndpointForm {
    endpoint: String,
    chat: String,
    vision: String,
    translation: String,
    summary: String,
    minutes: String,
    transcription: String,
}

impl EndpointForm {
    fn new(endpoint: String, m: &FeatureModels) -> Self {
        let n = |r: &Option<ModelRef>| r.as_ref().map(|r| r.model.clone()).unwrap_or_default();
        Self {
            endpoint,
            chat: n(&m.chat),
            vision: n(&m.vision),
            translation: n(&m.translation),
            summary: n(&m.summary),
            minutes: n(&m.minutes),
            transcription: n(&m.transcription),
        }
    }

    /// The six models on endpoint `id`, trimmed; an empty name is not set.
    fn models(&self, id: &str) -> FeatureModels {
        let t = |s: &String| match s.trim() {
            "" => None,
            m => Some(ModelRef::new(id, m)),
        };
        FeatureModels {
            chat: t(&self.chat),
            vision: t(&self.vision),
            translation: t(&self.translation),
            summary: t(&self.summary),
            minutes: t(&self.minutes),
            transcription: t(&self.transcription),
        }
    }
}

async fn save(State(st): State<AppState>, _ctx: Ctx, Form(mut f): Form<EndpointForm>) -> Result<Response, Error> {
    // User info in the address would be a visible copy of credentials.
    f.endpoint = match f.endpoint.trim() {
        "" => String::new(),
        s => without_userinfo(s),
    };
    let endpoint = match f.endpoint.as_str() {
        "" => None,
        s => match Url::parse(s) {
            Ok(mut u) => {
                u.set_query(None);
                u.set_fragment(None);
                Some(u)
            }
            Err(_) => {
                let d = Draft { endpoint: Some(f), ..Draft::default() };
                let e = Error::Invalid { field: Field::AiEndpoint, msg: String::new() };
                return answer(&st, d.refused("endpoint", e)?, vec![]).await;
            }
        },
    };
    let current = st.settings.current();
    let (id, before) = page_endpoint(&current.ai);
    let models = f.models(&id);
    let changed = before.map(|e| &e.url) != endpoint.as_ref();
    let result = st
        .settings
        .update(&st.store, |i| {
            match (endpoint, i.ai.endpoints.first_mut()) {
                (Some(url), Some(e)) => e.url = url,
                (Some(url), None) => i.ai.endpoints.push(AiEndpoint { id, name: String::new(), url }),
                (None, Some(_)) => {
                    i.ai.endpoints.remove(0);
                }
                (None, None) => {}
            }
            i.ai.models = models;
        })
        .await;
    if let Err(e) = result {
        let d = Draft { endpoint: Some(f), ..Draft::default() }.refused("endpoint", e)?;
        return answer(&st, d, vec![]).await;
    }
    if changed {
        st.ai.forget_health();
    }
    crate::ai::cloud_config::publish_soon(&st);
    answer(&st, Draft::default(), vec![done("Saved.".into())]).await
}

#[derive(Deserialize)]
struct KeyForm {
    #[serde(default)]
    key: String,
}

/// Replaces the key; an empty one removes it (keyless endpoints are allowed).
async fn save_key(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<KeyForm>) -> Result<Response, Error> {
    let key = f.key.trim();
    if key.len() > MAX_KEY || key.chars().any(char::is_control) {
        let d = Draft::error("key", "Use a key of at most 4096 characters, without line breaks.");
        return answer(&st, d, vec![]).await;
    }
    let id = ai_key_id(&page_endpoint(&st.settings.current().ai).0);
    let text = if key.is_empty() {
        st.store.delete_secret(&id).await?;
        "Key removed."
    } else {
        st.store.set_secret(&id, key).await?;
        "Key saved."
    };
    st.ai.forget_health();
    answer(&st, Draft::default(), vec![done(text.into())]).await
}

/// Lists the endpoint's models with the saved address and key and records the outcome; answers
/// only the state, so whatever the owner typed in the forms stays.
async fn test(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    let integ = st.settings.current();
    let Some(endpoint) = integ.ai.endpoints.first() else {
        return Ok(state(&st, Some(Notice::info("Not set up. Save an endpoint first."))).into_response());
    };
    let up = crate::ai::client::Upstream::new(endpoint.url.clone(), st.store.secret(&ai_key_id(&endpoint.id)).await?);
    let listed = st.ai.client.models(&up).await;
    let now = (st.store.clock)();
    let notice = match listed {
        Ok(ids) => {
            st.ai.record_health(now, Ok(()));
            match ids {
                Some(ids) => {
                    let mut missing: Vec<&str> = integ
                        .ai
                        .models
                        .labelled()
                        .into_iter()
                        .filter_map(|(_, r)| r.filter(|r| r.endpoint == endpoint.id))
                        .filter(|r| !ids.contains(&r.model))
                        .map(|r| r.model.as_str())
                        .collect();
                    missing.dedup();
                    (!missing.is_empty())
                        .then(|| Notice::warning(format!("Not offered by the endpoint: {}.", missing.join(", "))))
                }
                None => Some(Notice::info("The endpoint lists no models.")),
            }
        }
        Err(e) => {
            st.ai.record_health(now, Err(e.to_string()));
            None
        }
    };
    Ok(state(&st, notice).into_response())
}

#[derive(Deserialize, Default)]
struct ModelForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    upstream: String,
}

async fn add_model(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<ModelForm>) -> Result<Response, Error> {
    let (name, upstream) = (f.name.trim().to_owned(), f.upstream.trim().to_owned());
    if name.is_empty() || upstream.is_empty() {
        let d = Draft { model: Some(f), ..Draft::error("model", "Enter a name and the endpoint's model.") };
        return answer(&st, d, vec![]).await;
    }
    let Some(endpoint) = st.settings.current().ai.endpoints.first().map(|e| e.id.clone()) else {
        let d = Draft { model: Some(f), ..Draft::error("model", "Save an endpoint first.") };
        return answer(&st, d, vec![]).await;
    };
    let added = name.clone();
    let upstream = ModelRef::new(endpoint, upstream);
    let result = st
        .settings
        .update(&st.store, |i| {
            let default = !i.ai.tablet_models.iter().any(|t| t.default);
            i.ai.tablet_models.push(TabletModel { id: new_id(), name, upstream, default });
        })
        .await;
    if let Err(e) = result {
        let d = Draft { model: Some(f), ..Draft::default() }.refused("model", e)?;
        return answer(&st, d, vec![]).await;
    }
    answer(&st, Draft::default(), vec![done(format!("Added '{added}'"))]).await
}

async fn make_default(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    if !st.settings.current().ai.tablet_models.iter().any(|t| t.id == id) {
        return Err(not_found());
    }
    st.settings.update(&st.store, |i| i.ai.tablet_models.iter_mut().for_each(|t| t.default = t.id == id)).await?;
    answer(&st, Draft::default(), vec![]).await
}

/// Keeps `r` for Undo and answers the section with the Undo notice.
async fn removed(st: &AppState, label: &str, r: Removed) -> Result<Response, Error> {
    let token = format!("{}{}", new_id(), new_id());
    {
        let mut g = st.ai.removed.lock().unwrap_or_else(PoisonError::into_inner);
        g.retain(|_, (at, _)| at.elapsed() < Accounts::UNDO);
        g.insert(token.clone(), (Instant::now(), r));
    }
    let undo = Button::default("Undo")
        .attrs(HxAttrs::post(format!("/integrations/ai/restore/{token}")).target("#ai-settings").swap("outerHTML"));
    let notice = Notice::success(format!("Removed '{label}'")).action(undo).autohide(oc_kit::trash::UNDO_MS);
    answer(st, Draft::default(), vec![notice]).await
}

async fn remove_model(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let integ = st.settings.current();
    let index = integ.ai.tablet_models.iter().position(|t| t.id == id).ok_or_else(not_found)?;
    let model = integ.ai.tablet_models[index].clone();
    st.settings.update(&st.store, |i| i.ai.tablet_models.retain(|t| t.id != id)).await?;
    let label = model.name.clone();
    removed(&st, &label, Removed::Model(model, index)).await
}

#[derive(Deserialize, Default)]
struct PromptForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    scene: String,
    #[serde(default)]
    template: String,
}

/// Adds a prompt, or replaces the one with the same name in place.
async fn save_prompt(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<PromptForm>) -> Result<Response, Error> {
    let name = f.name.trim().to_owned();
    if name.is_empty() || f.template.trim().is_empty() {
        let d = Draft { prompt: Some(f), ..Draft::error("prompt", "Enter a name and a template.") };
        return answer(&st, d, vec![]).await;
    }
    let p = Prompt {
        title: match f.title.trim() {
            "" => name.clone(),
            t => t.to_owned(),
        },
        scene: match f.scene.trim() {
            "" => "conversation".into(),
            s => s.to_owned(),
        },
        template: f.template.clone(),
        name,
    };
    let result = st
        .settings
        .update(&st.store, |i| match i.ai.prompts.iter_mut().find(|o| o.name == p.name) {
            Some(o) => *o = p,
            None => i.ai.prompts.push(p),
        })
        .await;
    if let Err(e) = result {
        let d = Draft { prompt: Some(f), ..Draft::default() }.refused("prompt", e)?;
        return answer(&st, d, vec![]).await;
    }
    answer(&st, Draft::default(), vec![done("Saved.".into())]).await
}

async fn remove_prompt(State(st): State<AppState>, _ctx: Ctx, Path(name): Path<String>) -> Result<Response, Error> {
    let integ = st.settings.current();
    let index = integ.ai.prompts.iter().position(|p| p.name == name).ok_or_else(not_found)?;
    let prompt = integ.ai.prompts[index].clone();
    st.settings.update(&st.store, |i| i.ai.prompts.retain(|p| p.name != name)).await?;
    removed(&st, &name, Removed::Prompt(prompt, index)).await
}

/// Puts a removed model or prompt back where it was; when one with its id or name was added in the
/// meantime, nothing changes and the answer says so.
async fn restore(State(st): State<AppState>, _ctx: Ctx, Path(token): Path<String>) -> Result<Response, Error> {
    let r = {
        let mut g = st.ai.removed.lock().unwrap_or_else(PoisonError::into_inner);
        g.remove(&token).filter(|(at, _)| at.elapsed() < Accounts::UNDO).map(|(_, r)| r)
    };
    let Some(r) = r else {
        return answer(&st, Draft::default(), vec![Notice::danger(TOO_LATE)]).await;
    };
    let mut there = false;
    st.settings
        .update(&st.store, |i| match r {
            Removed::Model(mut t, at) => {
                there = i.ai.tablet_models.iter().any(|o| o.id == t.id);
                if !there {
                    t.default = t.default && !i.ai.tablet_models.iter().any(|o| o.default);
                    let at = at.min(i.ai.tablet_models.len());
                    i.ai.tablet_models.insert(at, t);
                }
            }
            Removed::Prompt(p, at) => {
                there = i.ai.prompts.iter().any(|o| o.name == p.name);
                if !there {
                    let at = at.min(i.ai.prompts.len());
                    i.ai.prompts.insert(at, p);
                }
            }
        })
        .await?;
    let notices = if there { vec![Notice::info(ALREADY)] } else { vec![] };
    answer(&st, Draft::default(), notices).await
}

#[derive(Template)]
#[template(path = "ai_capture.html")]
struct CaptureView {
    /// Rendered as an out-of-band swap.
    oob: bool,
    state: Html,
    on: bool,
    files: String,
    has_files: bool,
}

/// The Capture section of the AI page.
fn capture_section(st: &AppState, oob: bool) -> Html {
    let now = (st.store.clock)();
    let (state, on) = match st.ai.capture.state(now) {
        CaptureState::Off { failed: false } => (badge("none", Icon::Info, "Off"), false),
        CaptureState::Off { failed: true } => (
            Html::join([
                badge("danger", Icon::Danger, "Off"),
                Html::raw(" <span class=\"oc-secondary\">Stopped: a file could not be written.</span>"),
            ]),
            false,
        ),
        CaptureState::On { until } => (
            Html::join([
                badge("success", Icon::Success, "On"),
                Html::raw(" <span class=\"oc-secondary\">until "),
                addr(&utc(until)),
                Html::raw("</span>"),
            ]),
            true,
        ),
        CaptureState::Full { until } => (
            Html::join([
                badge("warning", Icon::Warning, "Full"),
                Html::raw(" <span class=\"oc-secondary\">Nothing more is written. Delete the files to go on. Ends "),
                addr(&utc(until)),
                Html::raw("</span>"),
            ]),
            true,
        ),
    };
    let (n, bytes) = st.ai.capture.files();
    let files = match n {
        0 => "No files.".to_owned(),
        1 => format!("1 file, {}.", size(i64::try_from(bytes).unwrap_or(i64::MAX))),
        n => format!("{n} files, {}.", size(i64::try_from(bytes).unwrap_or(i64::MAX))),
    };
    let state = Html::join([Html::raw("<p>"), state, Html::raw("</p>")]);
    Html::render(&CaptureView { oob, state, on, files, has_files: n > 0 })
}

/// The banner every owner page shows while capture is on (an empty holder otherwise, so a swap can
/// fill or empty it).
pub(super) fn banner(until: Option<i64>, oob: bool) -> Html {
    let swap = if oob { " hx-swap-oob=\"true\"" } else { "" };
    let notice = until.map(|u| {
        let t = time::OffsetDateTime::from_unix_timestamp(u).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
        let off = Button::default("Turn off")
            .attrs(HxAttrs::post("/integrations/ai/capture").vals(r#"{"capture":"off"}"#).swap("none"));
        Html::from(
            Notice::warning(format!("AI capture is on until {:02}:{:02} UTC.", t.hour(), t.minute())).action(off),
        )
    });
    Html::join([
        Html::raw(format!("<div id=\"ai-capture-alert\"{swap}>")),
        notice.unwrap_or_default(),
        Html::raw("</div>"),
    ])
}

/// The section and the banner as out-of-band swaps, plus notices.
fn capture_answer(st: &AppState, notices: Vec<Notice>) -> Response {
    let until = st.ai.capture.until((st.store.clock)());
    let mut parts = vec![capture_section(st, true), banner(until, true)];
    parts.extend(notices.into_iter().map(Notice::oob));
    Html::join(parts).into_response()
}

#[derive(Deserialize)]
struct CaptureForm {
    capture: String,
}

/// `on`: capture until 24 hours from now; `off`: stop now.
async fn capture_turn(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<CaptureForm>) -> Result<Response, Error> {
    match f.capture.as_str() {
        "on" => {
            let until = (st.store.clock)() + capture::DURATION;
            st.ai.capture.turned_on().await;
            st.settings.update(&st.store, |i| i.ai.capture_until = Some(until)).await?;
        }
        "off" => {
            st.settings.update(&st.store, |i| i.ai.capture_until = None).await?;
            st.ai.capture.turned_off().await;
        }
        _ => return Err(Error::Kit(OcError::BadRequest("Send capture=on or capture=off.".into()))),
    }
    Ok(capture_answer(&st, vec![]))
}

async fn capture_delete(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    let notice = match st.ai.capture.delete().await {
        Ok(Some(token)) => {
            let undo = Button::default("Undo")
                .attrs(HxAttrs::post(format!("/integrations/ai/capture/restore/{token}")).swap("none"));
            Notice::success("Deleted the capture files").action(undo).autohide(oc_kit::trash::UNDO_MS)
        }
        Ok(None) => Notice::info("No files."),
        Err(e) => {
            tracing::warn!(kind = %e.kind(), "Could not delete the AI capture files");
            Notice::danger("The files could not be deleted. See the log.")
        }
    };
    Ok(capture_answer(&st, vec![notice]))
}

async fn capture_restore(State(st): State<AppState>, _ctx: Ctx, Path(token): Path<String>) -> Result<Response, Error> {
    let notices = match st.ai.capture.restore(&token).await {
        Ok(true) => vec![],
        Ok(false) => vec![Notice::danger("Undo is no longer possible. The files are deleted.")],
        Err(e) => {
            tracing::warn!(kind = %e.kind(), "Could not restore the AI capture files");
            vec![Notice::danger("The files could not be restored. See the log.")]
        }
    };
    Ok(capture_answer(&st, notices))
}
