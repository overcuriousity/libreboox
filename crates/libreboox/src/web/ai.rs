//! Integrations → AI: the owner's OpenAI-compatible endpoints and their API keys, the model per
//! feature and the models the tablet's picker shows (both chosen from the endpoints' model lists),
//! and prompts.
//!
//! An endpoint is added with its address, key and an optional name; libreboox then asks it for its
//! models ([`crate::ai::ModelCatalog`], 5 minutes in memory) and every model is picked from a
//! dropdown with one group per endpoint. A saved choice the endpoint no longer lists stays selected,
//! marked "(not offered now)". Lists are asked for when an endpoint is added or its key changes,
//! when the page opens and a list is stale, and on Refresh; nothing else here calls out.
//!
//! API keys are written to the secret table ([`ai_key_id`]) and never rendered, logged or echoed
//! back.
//!
//! Capture (`ai::capture`) is turned on and off here; while it is on, every owner page shows
//! [`banner`]. Its forms answer out-of-band swaps only: the banner, and the section when asked from
//! the AI page ([`from_ai_page`]), so the same answer serves the banner on any other page.

use std::sync::PoisonError;
use std::time::Instant;

use askama::Template;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue};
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
use crate::ai::capture::{self, Restored, State as CaptureState};
use crate::app::AppState;
use crate::error::Error;
use crate::settings::{
    AI_KEY, AiEndpoint, AiSettings, DEFAULT_ENDPOINT, Feature, FeatureModels, Field, ModelRef, Prompt, PromptKind,
    TabletModel, ai_key_id,
};

const PAGE: &str = "/integrations/ai";
/// Longest API key accepted.
const MAX_KEY: usize = 4096;
const ALREADY: &str = "Already there.";
const TOO_LATE: &str = "Undo is no longer possible. Add it again.";
const BAD_KEY: &str = "Use a key of at most 4096 characters, without line breaks.";
const PICK: &str = "Choose a model from the list.";
const NO_KEY: &str = "Enter the new key. Remove key takes the key away.";
const CHAT_OFF: &str = "The chat model is Off: the tablet's chat answers \"AI is not set up\" whichever model is picked. Choose a chat model under Models per feature first.";
/// How many finished jobs the job list shows (unfinished ones always show).
const JOBS_SHOWN: i64 = 20;
/// Placeholders a prompt template may hold, listed once on the page.
const PLACEHOLDERS: &str = "{author} {book} {text} {lang} {words}";
/// The placeholders once engram is set up.
const PLACEHOLDERS_ENGRAM: &str = "{author} {book} {text} {lang} {words} {notes}";

mod engram;
mod jobs;
mod prompts;

use jobs::{jobs_part, jobs_section};
use prompts::oob;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(PAGE, get(page).post(save_models))
        .route("/integrations/ai/endpoints", post(add_endpoint))
        .route("/integrations/ai/endpoints/{id}/key", post(save_key))
        .route("/integrations/ai/endpoints/{id}/key/remove", post(remove_key))
        .route("/integrations/ai/endpoints/{id}/refresh", post(refresh))
        .route("/integrations/ai/endpoints/{id}/remove", post(remove_endpoint))
        .route("/integrations/ai/models", post(add_model))
        .route("/integrations/ai/models/{id}/remove", post(remove_model))
        .route("/integrations/ai/models/{id}/default", post(make_default))
        .route("/integrations/ai/prompts", post(add_prompt))
        .route("/integrations/ai/prompts/preview", post(preview))
        .route("/integrations/ai/prompts/{name}", post(edit_prompt))
        .route("/integrations/ai/prompts/{name}/remove", post(remove_prompt))
        .route("/integrations/ai/builtin/{id}", post(save_builtin))
        .route("/integrations/ai/builtin/{id}/reset", post(reset_builtin))
        .route("/integrations/ai/restore/{token}", post(restore))
        .route("/integrations/ai/engram", post(engram::save))
        .route("/integrations/ai/engram/test", post(engram::test))
        .route("/integrations/ai/engram/remove", post(engram::remove))
        .route("/integrations/ai/jobs", get(jobs_part))
        .route("/integrations/ai/capture", post(capture_turn))
        .route("/integrations/ai/capture/remove", post(capture_remove))
        .route("/integrations/ai/capture/restore/{token}", post(capture_restore))
        .route("/integrations/ai/capture/banner", get(capture_banner))
}

/// The AI's state as a badge, for the Integrations page: "Off" without an endpoint, "Failing" if
/// any endpoint's last check failed, "Needs a model" while no feature has a model (nothing on the
/// tablet is answered), "Working" if all endpoints worked, else "Not checked".
pub(super) fn state_badge(st: &AppState) -> Html {
    let integ = st.settings.current();
    let ai = &integ.ai;
    if ai.endpoints.is_empty() {
        return badge("none", Icon::Info, "Off");
    }
    let health: Vec<Option<Health>> = ai.endpoints.iter().map(|e| st.ai.catalog.health(&e.id)).collect();
    let features = [
        Feature::Chat,
        Feature::Vision,
        Feature::Translation,
        Feature::Summary,
        Feature::Minutes,
        Feature::Transcription,
    ];
    let any_model = features.into_iter().any(|f| ai.model_for(f).is_some());
    if health.iter().any(|h| matches!(h, Some(Health::Failing { .. }))) {
        badge("danger", Icon::Danger, "Failing")
    } else if !any_model {
        badge("warning", Icon::Warning, "Needs a model")
    } else if health.iter().all(|h| matches!(h, Some(Health::Working { .. }))) {
        badge("success", Icon::Success, "Working")
    } else {
        badge("none", Icon::Info, "Not checked")
    }
}

/// A dropdown's option value: the endpoint id, a line break (written `&#10;`), the model.
fn option_value(r: &ModelRef) -> Html {
    Html::join([addr(&r.endpoint), Html::raw("&#10;"), addr(&r.model)])
}

/// Splits an option value at its first line break. Browsers send the break as CRLF, so a CR
/// ending the id is dropped (ids never hold one). `None` without a break or with an empty part.
fn parse_choice(v: &str) -> Option<ModelRef> {
    let (id, model) = v.split_once('\n')?;
    let id = id.strip_suffix('\r').unwrap_or(id);
    (!id.is_empty() && !model.is_empty()).then(|| ModelRef::new(id, model))
}

/// A select's value: empty is "not set", anything else must be an option value.
fn choice(v: &str) -> Result<Option<ModelRef>, ()> {
    if v.is_empty() { Ok(None) } else { parse_choice(v).map(Some).ok_or(()) }
}

/// The endpoint's model list as the page knows it now (no call).
fn listed(st: &AppState, e: &AiEndpoint) -> Vec<String> {
    st.ai.catalog.cached(e).and_then(Result::ok).unwrap_or_default()
}

struct Opt {
    value: Html,
    text: Html,
    selected: bool,
}

struct Group {
    label: Html,
    options: Vec<Opt>,
}

/// A model dropdown (a native select, CMP-21): an empty first option, then one group per endpoint.
#[derive(Template)]
#[template(path = "ai_select.html")]
struct ModelSelect {
    name: &'static str,
    label: &'static str,
    /// The empty option's text ("Off", "Same as Chat", "Choose a model").
    empty: &'static str,
    groups: Vec<Group>,
    /// Nothing chosen: the empty option is selected.
    none: bool,
    /// A choice is needed (the empty option only prompts).
    required: bool,
}

/// A model as an option or a table shows it: "(not offered now)" when its endpoint does not
/// list it, and with more than one endpoint the endpoint's label (` · Home`), because the
/// desktop menu shows no group headings and the closed control only the chosen option.
fn model_text(ai: &AiSettings, e: &AiEndpoint, model: &str, offered: bool) -> Html {
    let mut t = model.to_owned();
    if !offered {
        t.push_str(" (not offered now)");
    }
    if ai.endpoints.len() > 1 {
        t.push_str(" · ");
        t.push_str(&e.label());
    }
    addr(&t)
}

/// The dropdown `name` with `chosen` selected. A choice its endpoint does not list (now) is added
/// to that endpoint's group as "<model> (not offered now)".
fn model_select(
    st: &AppState,
    ai: &AiSettings,
    (name, label, empty): (&'static str, &'static str, &'static str),
    chosen: Option<&ModelRef>,
) -> ModelSelect {
    let groups = ai
        .endpoints
        .iter()
        .map(|e| {
            let models = listed(st, e);
            let mut options: Vec<Opt> = models
                .iter()
                .map(|m| {
                    let r = ModelRef::new(&e.id, m);
                    Opt { value: option_value(&r), text: model_text(ai, e, m, true), selected: chosen == Some(&r) }
                })
                .collect();
            if let Some(c) = chosen.filter(|c| c.endpoint == e.id && !models.contains(&c.model)) {
                options.push(Opt { value: option_value(c), text: model_text(ai, e, &c.model, false), selected: true });
            }
            Group { label: addr(&e.label()), options }
        })
        .collect();
    ModelSelect { name, label, empty, groups, none: chosen.is_none(), required: false }
}

/// One endpoint's row (`#ai-ep-<id>`): its state, key form and actions.
#[derive(Template)]
#[template(path = "ai_endpoint.html")]
struct EndpointRow {
    /// Rendered as an out-of-band swap.
    oob: bool,
    id: String,
    label: Html,
    url: Html,
    /// Health badge, model count or reason, time.
    state: Html,
    key_stored: bool,
    /// Why the key form was refused.
    key_err: Option<Html>,
    /// Why Remove was refused.
    remove_err: Option<Html>,
}

struct ModelRow {
    id: String,
    name: String,
    /// The model as [`model_text`] shows it.
    upstream: Html,
    default: bool,
}

/// The tablet models' list (`#ai-models-list`).
#[derive(Template)]
#[template(path = "ai_models_list.html")]
struct ModelsList {
    /// Rendered as an out-of-band swap.
    oob: bool,
    models: Vec<ModelRow>,
}

/// What the forms hold when they are rendered again after a refusal (never a key), and the
/// refusals by form.
#[derive(Default)]
struct Draft {
    add: Option<AddForm>,
    model: Option<ModelForm>,
    prompt: Option<PromptForm>,
    /// An own prompt's refused Edit: its name and the form.
    edit: Option<(String, PromptForm)>,
    /// A built-in prompt's refused Change: its id and the text.
    builtin: Option<(String, String)>,
    /// Form name → message.
    errors: Vec<(String, String)>,
}

impl Draft {
    fn error(name: impl Into<String>, msg: impl Into<String>) -> Self {
        Self { errors: vec![(name.into(), msg.into())], ..Self::default() }
    }

    fn notice(&self, name: &str) -> Option<Html> {
        self.errors.iter().find(|(n, _)| n == name).map(|(_, m)| Html::from(Notice::danger(m.clone())))
    }

    /// Shows a refused setting at its form; other errors pass through.
    fn refused(mut self, form: impl Into<String>, e: Error) -> Result<Self, Error> {
        match e {
            Error::Invalid { field, msg } => {
                let msg = match field {
                    Field::AiEndpoint => "Use an http or https address.".into(),
                    Field::AiEndpointHttp => {
                        "Use https. Plain http is accepted only for an address on your own network.".into()
                    }
                    Field::AiEndpointName => "Use a name of at most 200 characters, without line breaks.".into(),
                    // Ids are random: a clash or bad id is not the owner's to fix, a retry is.
                    Field::AiEndpointId => "The endpoint could not be added. Try again.".into(),
                    _ => msg,
                };
                self.errors.push((form.into(), msg));
                Ok(self)
            }
            e => Err(e),
        }
    }
}

/// The page. Its blocks are the parts the forms answer with: `endpoints` (`#ai-endpoints`),
/// `features` (`#ai-features`) and `models` (`#ai-models`); an endpoint's row, the tablet models'
/// list and the prompts' rows and lists are templates of their own.
#[derive(Template)]
#[template(path = "ai.html", blocks = ["endpoints", "features", "models"])]
struct View {
    endpoints: Vec<Html>,
    add: AddForm,
    add_url: Html,
    main: Vec<Html>,
    more: Vec<Html>,
    /// The "Other features" disclosure starts open (a value is set or refused).
    more_open: bool,
    models_list: Html,
    /// A chat model is chosen: tablet models answer only then.
    chat_on: bool,
    /// The warning shown while it is not.
    chat_off: Html,
    model: ModelForm,
    upstream: Html,
    prompts: Html,
    jobs: Html,
    errors: Vec<(String, String)>,
    capture: Html,
    engram: Html,
}

impl View {
    fn err(&self, name: &str) -> Option<Html> {
        self.errors.iter().find(|(n, _)| n == name).map(|(_, m)| Html::from(Notice::danger(m.clone())))
    }

    fn has_err(&self, name: &str) -> bool {
        self.errors.iter().any(|(n, _)| n == name)
    }

    fn endpoints_part(&self) -> Html {
        Html::render(&self.as_endpoints())
    }

    fn features_part(&self) -> Html {
        Html::render(&self.as_features())
    }

    fn models_part(&self) -> Html {
        Html::render(&self.as_models())
    }

    /// The parts an endpoint's model list feeds, as out-of-band swaps: the feature dropdowns and
    /// the tablet models (their dropdown and "(not offered now)" marks).
    fn lists_parts(&self) -> Html {
        Html::join([oob("ai-features", self.features_part()), oob("ai-models", self.models_part())])
    }
}

/// An endpoint's state: "Not checked", or "Working" with its model count, or "Failing" with the
/// reason; then the time of the check.
fn endpoint_state(st: &AppState, e: &AiEndpoint) -> Html {
    let (status, detail) = match st.ai.catalog.health(&e.id) {
        None => (badge("none", Icon::Info, "Not checked"), None),
        Some(Health::Working { at }) => {
            let n = listed(st, e).len();
            let models = if n == 1 { "1 model".to_owned() } else { format!("{n} models") };
            (badge("success", Icon::Success, "Working"), Some(format!("{models}, {}", utc(at))))
        }
        Some(Health::Failing { at, why }) => {
            (badge("danger", Icon::Danger, "Failing"), Some(format!("{why} {}", utc(at))))
        }
    };
    let mut parts = vec![status];
    if let Some(d) = detail {
        parts.push(Html::raw(" <span class=\"oc-secondary\">"));
        parts.push(addr(&d));
        parts.push(Html::raw("</span>"));
    }
    Html::join(parts)
}

/// Endpoint `e`'s row, with `d`'s refusals for it.
async fn endpoint_row(st: &AppState, e: &AiEndpoint, d: &Draft, oob: bool) -> Result<Html, Error> {
    Ok(Html::render(&EndpointRow {
        oob,
        id: e.id.clone(),
        label: addr(&e.label()),
        url: addr(e.url.as_str()),
        state: endpoint_state(st, e),
        key_stored: st.store.secret(&ai_key_id(&e.id)).await?.is_some(),
        key_err: d.notice(&format!("key-{}", e.id)),
        remove_err: d.notice(&format!("remove-{}", e.id)),
    }))
}

fn models_list(st: &AppState, ai: &AiSettings, oob: bool) -> Html {
    let models = ai
        .tablet_models
        .iter()
        .map(|t| {
            let e = ai.endpoint(&t.upstream.endpoint);
            let offered = e.is_some_and(|e| listed(st, e).contains(&t.upstream.model));
            ModelRow {
                id: t.id.clone(),
                name: t.name.clone(),
                upstream: match e {
                    Some(e) => model_text(ai, e, &t.upstream.model, offered),
                    None => addr(&t.upstream.model),
                },
                default: t.default,
            }
        })
        .collect();
    Html::render(&ModelsList { oob, models })
}

async fn view(st: &AppState, d: Draft) -> Result<View, Error> {
    let integ = st.settings.current();
    let ai = &integ.ai;
    let prompts_html = Html::render(&prompts::view(st, ai, &d).await?);
    let mut endpoints = Vec::with_capacity(ai.endpoints.len());
    for e in &ai.endpoints {
        endpoints.push(endpoint_row(st, e, &d, false).await?);
    }
    let m = &ai.models;
    let sel = |spec, r: &Option<ModelRef>| model_select(st, ai, spec, r.as_ref());
    let main = [sel(("chat", "Chat model", "Off"), &m.chat), sel(("vision", "Images model", "Off"), &m.vision)];
    let more = [
        sel(("translation", "Translation model", "Same as Chat"), &m.translation),
        sel(("summary", "Book summary model", "Same as Chat"), &m.summary),
        sel(("minutes", "Meeting minutes model", "Same as Images"), &m.minutes),
        sel(("transcription", "Transcription model", "Off"), &m.transcription),
    ];
    let more_open = more.iter().any(|s| !s.none) || d.errors.iter().any(|(n, _)| n == "models");
    let (main, more) = (main.iter().map(Html::render).collect(), more.iter().map(Html::render).collect());
    let model = d.model.unwrap_or_default();
    let spec = ("upstream", "Endpoint model", "Choose a model");
    let upstream = ModelSelect { required: true, ..model_select(st, ai, spec, parse_choice(&model.upstream).as_ref()) };
    let upstream = Html::render(&upstream);
    let add = d.add.unwrap_or_default();
    Ok(View {
        endpoints,
        add_url: addr(&add.url),
        add,
        main,
        more,
        more_open,
        models_list: models_list(st, ai, false),
        chat_on: chat_on(ai),
        chat_off: Html::from(Notice::warning(CHAT_OFF)),
        model,
        upstream,
        prompts: prompts_html,
        jobs: jobs_section(st).await?,
        errors: d.errors,
        capture: capture_section(st, false),
        engram: engram::section(ai, None, None),
    })
}

/// The chat model is chosen (and its endpoint exists): the tablet's chat, and so its models, answer.
fn chat_on(ai: &AiSettings) -> bool {
    ai.model_for(Feature::Chat).is_some()
}

/// `parts`, then the notices out of band.
fn respond(parts: Vec<Html>, notices: Vec<Notice>) -> Response {
    let mut parts = parts;
    parts.extend(notices.into_iter().map(Notice::oob));
    Html::join(parts).into_response()
}

/// [`respond`] into the children of `#id` instead of the request's target: a removed row's answer
/// when the list it was in becomes empty (an out-of-band swap of that list would take the row's
/// place away before htmx swaps the row).
fn respond_into(id: &str, parts: Vec<Html>, notices: Vec<Notice>) -> Response {
    let mut res = respond(parts, notices);
    let h = res.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&format!("#{id}")) {
        h.insert("hx-retarget", v);
        h.insert("hx-reswap", HeaderValue::from_static("innerHTML"));
    }
    res
}

fn not_found() -> Error {
    Error::Kit(OcError::NotFound)
}

fn new_id() -> String {
    let mut b = [0u8; 4];
    rand::rng().fill(&mut b);
    hex::encode(b)
}

fn endpoint(st: &AppState, id: &str) -> Result<AiEndpoint, Error> {
    st.settings.current().ai.endpoint(id).cloned().ok_or_else(not_found)
}

/// A key as the forms take it: trimmed; `None` when too long or holding control characters.
fn clean_key(key: &str) -> Option<&str> {
    let key = key.trim();
    (key.len() <= MAX_KEY && !key.chars().any(char::is_control)).then_some(key)
}

/// Opening the page asks every endpoint whose list is stale, all at once.
async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    prune(&st);
    capture::sweep(&st).await;
    let now = (st.store.clock)();
    let integ = st.settings.current();
    let stale = integ.ai.endpoints.iter().filter(|e| st.ai.catalog.stale(e, now));
    futures_util::future::join_all(stale.map(|e| st.ai.catalog.models(&st, &e.id, true))).await;
    let body = Html::render(&view(&st, Draft::default()).await?);
    Ok(everyday(&ctx, "/integrations", "AI", body).into_response())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AddForm {
    url: String,
    key: String,
    name: String,
}

/// Adds an endpoint and asks it for its models. It is kept when that fails (the reason is shown
/// on it): the owner may add an endpoint that is not up yet. Answers the Endpoints part; once
/// added, the dropdowns too (they gain its group).
async fn add_endpoint(State(st): State<AppState>, _ctx: Ctx, Form(mut f): Form<AddForm>) -> Result<Response, Error> {
    // User info in the address would be a visible copy of credentials.
    f.url = without_userinfo(&f.url);
    let key = clean_key(&f.key).map(str::to_owned);
    f.key = String::new();
    let sr = &st;
    let refused = move |d: Draft| async move { Ok(respond(vec![view(sr, d).await?.endpoints_part()], vec![])) };
    let Some(key) = key else {
        return refused(Draft { add: Some(f), ..Draft::error("add", BAD_KEY) }).await;
    };
    let url = match Url::parse(&f.url) {
        Ok(mut u) => {
            u.set_query(None);
            u.set_fragment(None);
            u
        }
        Err(_) => {
            let e = Error::Invalid { field: Field::AiEndpoint, msg: String::new() };
            return refused(Draft { add: Some(f), ..Draft::default() }.refused("add", e)?).await;
        }
    };
    let e = AiEndpoint { id: new_id(), name: f.name.trim().to_owned(), url };
    let added = e.label();
    let id = e.id.clone();
    if let Err(err) = st.settings.update(&st.store, |i| i.ai.endpoints.push(e)).await {
        return refused(Draft { add: Some(f), ..Draft::default() }.refused("add", err)?).await;
    }
    if !key.is_empty() {
        st.store.set_secret(&ai_key_id(&id), &key).await?;
    }
    // The outcome is kept in the catalog and shown on the endpoint.
    let _ = st.ai.catalog.models(&st, &id, true).await;
    let v = view(&st, Draft::default()).await?;
    Ok(respond(vec![v.endpoints_part(), v.lists_parts()], vec![done(format!("Added '{added}'"))]))
}

/// Endpoint `e`'s row after a change to it, and the dropdowns out of band when its model list is
/// no longer `before`.
async fn row_answer(st: &AppState, e: &AiEndpoint, before: &[String], notices: Vec<Notice>) -> Result<Response, Error> {
    let mut parts = vec![endpoint_row(st, e, &Draft::default(), false).await?];
    if listed(st, e) != before {
        parts.push(view(st, Draft::default()).await?.lists_parts());
    }
    Ok(respond(parts, notices))
}

#[derive(Deserialize)]
struct KeyForm {
    #[serde(default)]
    key: String,
}

/// Replaces the endpoint's key and asks for its models again. An empty field changes nothing:
/// **Remove key** takes a key away.
async fn save_key(
    State(st): State<AppState>,
    _ctx: Ctx,
    Path(id): Path<String>,
    Form(f): Form<KeyForm>,
) -> Result<Response, Error> {
    let e = endpoint(&st, &id)?;
    let refused = |msg: &str| Draft::error(format!("key-{}", e.id), msg);
    let key = match clean_key(&f.key) {
        None => return Ok(respond(vec![endpoint_row(&st, &e, &refused(BAD_KEY), false).await?], vec![])),
        Some("") => return Ok(respond(vec![endpoint_row(&st, &e, &refused(NO_KEY), false).await?], vec![])),
        Some(k) => k,
    };
    let before = listed(&st, &e);
    st.store.set_secret(&ai_key_id(&e.id), key).await?;
    forget_legacy_key(&st, &e.id).await?;
    let _ = st.ai.catalog.models(&st, &e.id, true).await;
    row_answer(&st, &e, &before, vec![done("Key saved.".into())]).await
}

/// Removes the endpoint's key (keyless endpoints are allowed), with Undo, and asks for its models
/// again.
async fn remove_key(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let e = endpoint(&st, &id)?;
    let key_id = ai_key_id(&e.id);
    let before = listed(&st, &e);
    let old = st.store.secret(&key_id).await?;
    st.store.delete_secret(&key_id).await?;
    forget_legacy_key(&st, &e.id).await?;
    let _ = st.ai.catalog.models(&st, &e.id, true).await;
    let notices = match old {
        Some(k) => vec![undo_notice(&st, format!("Removed the key of '{}'", e.label()), Removed::Key(e.id.clone(), k))],
        None => vec![],
    };
    row_answer(&st, &e, &before, notices).await
}

/// The `default` endpoint's key was replaced or removed, or the endpoint itself: 2026.12.6's key row
/// (which its key was copied from) goes too, so no old copy of a key the owner took away is kept.
/// Undo restores the endpoint's own key only.
async fn forget_legacy_key(st: &AppState, endpoint: &str) -> Result<(), Error> {
    if endpoint == DEFAULT_ENDPOINT {
        st.store.delete_secret(AI_KEY).await?;
    }
    Ok(())
}

/// Asks the endpoint for its models now; the outcome shows on the endpoint and in the dropdowns.
async fn refresh(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let e = endpoint(&st, &id)?;
    let before = listed(&st, &e);
    let _ = st.ai.catalog.models(&st, &e.id, true).await;
    row_answer(&st, &e, &before, vec![]).await
}

/// Removes an endpoint nothing uses; its key is deleted and kept in memory for Undo. Answers an
/// empty row (the row goes) and the dropdowns, which lose its group; the Endpoints part when it
/// was the last.
async fn remove_endpoint(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let integ = st.settings.current();
    let index = integ.ai.endpoints.iter().position(|e| e.id == id).ok_or_else(not_found)?;
    let e = integ.ai.endpoints[index].clone();
    let uses = integ.ai.uses(&id);
    let form = format!("remove-{id}");
    if !uses.is_empty() {
        let msg = format!("This endpoint is used by: {}. Choose other models first.", uses.join(", "));
        return Ok(respond(vec![endpoint_row(&st, &e, &Draft::error(form, msg), false).await?], vec![]));
    }
    if let Err(err) = st.settings.update(&st.store, |i| i.ai.endpoints.retain(|o| o.id != id)).await {
        let d = Draft::default().refused(form, err)?;
        return Ok(respond(vec![endpoint_row(&st, &e, &d, false).await?], vec![]));
    }
    let key_id = ai_key_id(&id);
    let key = st.store.secret(&key_id).await?;
    st.store.delete_secret(&key_id).await?;
    forget_legacy_key(&st, &id).await?;
    let notice = undo_notice(&st, format!("Removed '{}'", e.label()), Removed::Endpoint(e, index, key));
    let v = view(&st, Draft::default()).await?;
    if st.settings.current().ai.endpoints.is_empty() {
        return Ok(respond_into("ai-endpoints", vec![v.endpoints_part(), v.lists_parts()], vec![notice]));
    }
    Ok(respond(vec![v.lists_parts()], vec![notice]))
}

/// The six feature dropdowns; each value is empty or `<endpoint id>\n<model>`.
#[derive(Deserialize, Default)]
#[serde(default)]
struct ModelsForm {
    chat: String,
    vision: String,
    translation: String,
    summary: String,
    minutes: String,
    transcription: String,
}

impl ModelsForm {
    fn models(&self) -> Result<FeatureModels, ()> {
        Ok(FeatureModels {
            chat: choice(&self.chat)?,
            vision: choice(&self.vision)?,
            translation: choice(&self.translation)?,
            summary: choice(&self.summary)?,
            minutes: choice(&self.minutes)?,
            transcription: choice(&self.transcription)?,
        })
    }
}

/// Saves the feature models; answers that part, and the tablet models too when the chat model was
/// turned on or off (they answer only with one).
async fn save_models(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<ModelsForm>) -> Result<Response, Error> {
    let sr = &st;
    let refused = move |d: Draft| async move { Ok(respond(vec![view(sr, d).await?.features_part()], vec![])) };
    let Ok(models) = f.models() else {
        return refused(Draft::error("models", PICK)).await;
    };
    let was_on = chat_on(&st.settings.current().ai);
    if let Err(e) = st.settings.update(&st.store, |i| i.ai.models = models).await {
        let d = match e {
            // A choice naming an endpoint that is gone (removed in another tab, or a forged value).
            Error::Invalid { field: Field::AiModel | Field::AiEndpointInUse, .. } => Draft::error("models", PICK),
            e => Draft::default().refused("models", e)?,
        };
        return refused(d).await;
    }
    crate::ai::cloud_config::publish_soon(&st);
    let v = view(&st, Draft::default()).await?;
    let mut parts = vec![v.features_part()];
    if chat_on(&st.settings.current().ai) != was_on {
        parts.push(oob("ai-models", v.models_part()));
    }
    Ok(respond(parts, vec![done("Saved.".into())]))
}

#[derive(Deserialize, Default)]
struct ModelForm {
    #[serde(default)]
    name: String,
    /// `<endpoint id>\n<model>`.
    #[serde(default)]
    upstream: String,
}

/// Adds a tablet model; answers the Models on the tablet part.
async fn add_model(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<ModelForm>) -> Result<Response, Error> {
    let sr = &st;
    let refused = move |d: Draft| async move { Ok(respond(vec![view(sr, d).await?.models_part()], vec![])) };
    let name = f.name.trim().to_owned();
    let upstream = parse_choice(&f.upstream);
    let Some(upstream) = upstream.filter(|_| !name.is_empty()) else {
        return refused(Draft { model: Some(f), ..Draft::error("model", "Enter a name and choose a model.") }).await;
    };
    if st.settings.current().ai.endpoint(&upstream.endpoint).is_none() {
        return refused(Draft { model: Some(f), ..Draft::error("model", PICK) }).await;
    }
    let added = name.clone();
    let result = st
        .settings
        .update(&st.store, |i| {
            let default = !i.ai.tablet_models.iter().any(|t| t.default);
            i.ai.tablet_models.push(TabletModel { id: new_id(), name, upstream, default });
        })
        .await;
    if let Err(e) = result {
        return refused(Draft { model: Some(f), ..Draft::default() }.refused("model", e)?).await;
    }
    let v = view(&st, Draft::default()).await?;
    Ok(respond(vec![v.models_part()], vec![done(format!("Added '{added}'"))]))
}

/// Makes a tablet model the default; answers the tablet models' list.
async fn make_default(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    if !st.settings.current().ai.tablet_models.iter().any(|t| t.id == id) {
        return Err(not_found());
    }
    st.settings.update(&st.store, |i| i.ai.tablet_models.iter_mut().for_each(|t| t.default = t.id == id)).await?;
    Ok(respond(vec![models_list(&st, &st.settings.current().ai, false)], vec![]))
}

/// Drops removals whose Undo window has ended (a removed endpoint's key with them).
fn prune(st: &AppState) {
    st.ai.removed.lock().unwrap_or_else(PoisonError::into_inner).retain(|_, (at, _)| at.elapsed() < Accounts::UNDO);
}

/// Keeps `r` for Undo; the notice `text · Undo`. Undo answers out-of-band swaps only.
fn undo_notice(st: &AppState, text: String, r: Removed) -> Notice {
    prune(st);
    let token = format!("{}{}", new_id(), new_id());
    st.ai.removed.lock().unwrap_or_else(PoisonError::into_inner).insert(token.clone(), (Instant::now(), r));
    let undo = Button::default("Undo").attrs(HxAttrs::post(format!("/integrations/ai/restore/{token}")).swap("none"));
    Notice::success(text).action(undo).autohide(oc_kit::trash::UNDO_MS)
}

/// Removes a tablet model, with Undo; answers the tablet models' list.
async fn remove_model(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let integ = st.settings.current();
    let index = integ.ai.tablet_models.iter().position(|t| t.id == id).ok_or_else(not_found)?;
    let model = integ.ai.tablet_models[index].clone();
    st.settings.update(&st.store, |i| i.ai.tablet_models.retain(|t| t.id != id)).await?;
    let notice = undo_notice(&st, format!("Removed '{}'", model.name), Removed::Model(model, index));
    Ok(respond(vec![models_list(&st, &st.settings.current().ai, false)], vec![notice]))
}

#[derive(Deserialize, Default, Clone)]
struct PromptForm {
    #[serde(default)]
    name: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    scene: String,
    #[serde(default)]
    template: String,
    /// The Answer a tablet action form: the action answered, which becomes the name and scene.
    #[serde(default)]
    action: String,
    /// What answers the prompt; offered only while engram is set up.
    #[serde(default)]
    kind: PromptKind,
}

/// A chat suggestion's name, from its title: lower-case letters and digits, `-` between words,
/// and `-2`, `-3`, … when it is taken.
fn name_from_title(title: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut base = String::new();
    for c in title.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            base.push(c);
        } else if !base.is_empty() && !base.ends_with('-') {
            base.push('-');
        }
    }
    base.truncate(48);
    let base = match base.trim_end_matches('-') {
        "" => "prompt".to_owned(),
        b => b.to_owned(),
    };
    (1..).map(|n| if n == 1 { base.clone() } else { format!("{base}-{n}") }).find(|c| !taken(c)).unwrap_or(base)
}

/// A prompt from the form: `name` given, title defaults to the name, scene to `conversation`.
/// `None` without a template.
fn prompt_from(name: &str, f: &PromptForm) -> Option<Prompt> {
    if name.is_empty() || (f.kind == PromptKind::Model && f.template.trim().is_empty()) {
        return None;
    }
    Some(Prompt {
        title: match f.title.trim() {
            "" => name.to_owned(),
            t => t.to_owned(),
        },
        scene: match f.scene.trim() {
            "" => "conversation".into(),
            s => s.to_owned(),
        },
        template: f.template.clone(),
        name: name.to_owned(),
        kind: f.kind,
    })
}

/// The prompts section rendered for its parts.
async fn prompts_view(st: &AppState, d: &Draft) -> Result<prompts::PromptsView, Error> {
    prompts::view(st, &st.settings.current().ai, d).await
}

/// Adds a prompt. A name that exists is refused: an existing prompt is changed with its Edit.
/// Answers the Add a prompt form; once added, the list of own prompts and what depends on it.
async fn add_prompt(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<PromptForm>) -> Result<Response, Error> {
    let sr = &st;
    let refused = move |d: Draft| async move { Ok(respond(vec![prompts_view(sr, &d).await?.add_form()], vec![])) };
    let action = f.action.trim().to_owned();
    // Two forms post here: an action's answer is named after the action and listed nowhere (its
    // scene is its name); a chat suggestion is named after its title and listed in the chat.
    let (name, f) = if !action.is_empty() {
        (action.clone(), PromptForm { name: action.clone(), scene: action, ..f })
    } else if f.name.trim().is_empty() {
        if f.title.trim().is_empty() || (f.kind == PromptKind::Model && f.template.trim().is_empty()) {
            return refused(Draft { prompt: Some(f), ..Draft::error("prompt", "Enter a title and a template.") }).await;
        }
        let ai = st.settings.current().ai.clone();
        let name = name_from_title(&f.title, |n| ai.prompts.iter().any(|o| o.name == n));
        (name.clone(), PromptForm { name, scene: "conversation".into(), ..f })
    } else {
        (f.name.trim().to_owned(), f)
    };
    let Some(p) = prompt_from(&name, &f) else {
        return refused(Draft { prompt: Some(f), ..Draft::error("prompt", "Enter a template.") }).await;
    };
    if st.settings.current().ai.prompts.iter().any(|o| o.name == name) {
        let msg = format!("A prompt named {name} exists already. Change it with its Edit.");
        return refused(Draft { prompt: Some(f), ..Draft::error("prompt", msg) }).await;
    }
    let result = st.settings.update(&st.store, |i| i.ai.prompts.push(p)).await;
    if let Err(e) = result {
        return refused(Draft { prompt: Some(f), ..Draft::default() }.refused("prompt", e)?).await;
    }
    let v = prompts_view(&st, &Draft::default()).await?;
    Ok(respond(vec![v.add_form(), v.own_parts()], vec![done(format!("Added {name}."))]))
}

/// Changes an own prompt's title, scene and template in place; its name stays. Answers its row,
/// and once saved what depends on it.
async fn edit_prompt(
    State(st): State<AppState>,
    _ctx: Ctx,
    Path(name): Path<String>,
    Form(mut f): Form<PromptForm>,
) -> Result<Response, Error> {
    let Some(stored) = st.settings.current().ai.prompts.iter().find(|o| o.name == name).cloned() else {
        return Err(not_found());
    };
    // The kind is chosen when a prompt is added.
    f.kind = stored.kind;
    let form = format!("prompt-{name}");
    let Some(p) = prompt_from(&name, &f) else {
        let d = Draft { edit: Some((name, f)), ..Draft::error(form, "Enter a template.") };
        return Ok(respond(vec![prompts::own_row(&stored, &d)], vec![]));
    };
    let saved = p.clone();
    let result = st
        .settings
        .update(&st.store, |i| {
            if let Some(o) = i.ai.prompts.iter_mut().find(|o| o.name == p.name) {
                *o = p;
            }
        })
        .await;
    if let Err(e) = result {
        let d = Draft { edit: Some((name, f)), ..Draft::default() }.refused(form, e)?;
        return Ok(respond(vec![prompts::own_row(&stored, &d)], vec![]));
    }
    let v = prompts_view(&st, &Draft::default()).await?;
    let row = prompts::own_row(&saved, &Draft::default());
    Ok(respond(vec![row, v.dependent_parts()], vec![done(format!("Saved {name}."))]))
}

#[derive(Deserialize, Default)]
struct TemplateForm {
    #[serde(default)]
    template: String,
}

fn builtin_entry(id: &str) -> Result<&'static crate::ai::prompt::Builtin, Error> {
    crate::ai::prompt::EDITABLE.iter().find(|b| b.id == id).ok_or_else(not_found)
}

/// Saves the owner's text for a built-in prompt. The built-in text itself is saved as no change.
/// Answers its row, and once saved what depends on it.
async fn save_builtin(
    State(st): State<AppState>,
    _ctx: Ctx,
    Path(id): Path<String>,
    Form(f): Form<TemplateForm>,
) -> Result<Response, Error> {
    let b = builtin_entry(&id)?;
    let form = format!("builtin-{id}");
    let row = |d: &Draft| prompts::builtin_row(&st.settings.current().ai, b, d, false);
    if f.template.trim().is_empty() {
        let d = Draft { builtin: Some((id, f.template)), ..Draft::error(form, "Enter a template.") };
        return Ok(respond(vec![row(&d)], vec![]));
    }
    let same = f.template.trim() == b.text;
    let text = f.template.clone();
    let result = st
        .settings
        .update(&st.store, |i| {
            if same {
                i.ai.builtin.remove(b.id);
            } else {
                i.ai.builtin.insert(b.id.to_owned(), text);
            }
        })
        .await;
    if let Err(e) = result {
        let d = Draft { builtin: Some((id, f.template)), ..Draft::default() }.refused(form, e)?;
        return Ok(respond(vec![row(&d)], vec![]));
    }
    let msg = if same { format!("{} uses the built-in text.", b.label) } else { format!("Saved {}.", b.label) };
    let v = prompts_view(&st, &Draft::default()).await?;
    Ok(respond(vec![row(&Draft::default()), v.dependent_parts()], vec![done(msg)]))
}

/// Drops the owner's text for a built-in prompt, with Undo; answers its row.
async fn reset_builtin(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let b = builtin_entry(&id)?;
    let row = |st: &AppState| prompts::builtin_row(&st.settings.current().ai, b, &Draft::default(), false);
    let Some(text) = st.settings.current().ai.builtin.get(b.id).cloned() else {
        return Ok(respond(vec![row(&st)], vec![]));
    };
    st.settings.update(&st.store, |i| _ = i.ai.builtin.remove(b.id)).await?;
    let notice =
        undo_notice(&st, format!("{} uses the built-in text again", b.label), Removed::Builtin(b.id.to_owned(), text));
    let v = prompts_view(&st, &Draft::default()).await?;
    Ok(respond(vec![row(&st), v.dependent_parts()], vec![notice]))
}

/// The preview of a template being typed (see `prompts`).
async fn preview(_ctx: Ctx, Form(f): Form<TemplateForm>) -> Result<Response, Error> {
    Ok(Html::render(&prompts::PreviewView { text: prompts::preview(&f.template) }).into_response())
}

/// Removes an own prompt, with Undo. Answers an empty row (the row goes) and what depends on it;
/// the list when it was the last.
async fn remove_prompt(State(st): State<AppState>, _ctx: Ctx, Path(name): Path<String>) -> Result<Response, Error> {
    let integ = st.settings.current();
    let index = integ.ai.prompts.iter().position(|p| p.name == name).ok_or_else(not_found)?;
    let prompt = integ.ai.prompts[index].clone();
    st.settings.update(&st.store, |i| i.ai.prompts.retain(|p| p.name != name)).await?;
    let notice = undo_notice(&st, format!("Removed '{name}'"), Removed::Prompt(prompt, index));
    let v = prompts_view(&st, &Draft::default()).await?;
    if st.settings.current().ai.prompts.is_empty() {
        let list = Html::render(&v.as_own_list());
        return Ok(respond_into("ai-own-list", vec![list, v.dependent_parts()], vec![notice]));
    }
    Ok(respond(vec![v.dependent_parts()], vec![notice]))
}

/// Puts a removed endpoint (with its key), key, tablet model or prompt back where it was, or a
/// reset built-in prompt's text. When one with its id or name was added in the meantime, nothing
/// changes and the answer says so; a tablet model whose endpoint is gone is not put back, and the
/// answer says that. Answers out-of-band swaps of the parts it changed.
async fn restore(State(st): State<AppState>, _ctx: Ctx, Path(token): Path<String>) -> Result<Response, Error> {
    let r = {
        let mut g = st.ai.removed.lock().unwrap_or_else(PoisonError::into_inner);
        g.retain(|_, (at, _)| at.elapsed() < Accounts::UNDO);
        g.remove(&token).map(|(_, r)| r)
    };
    let Some(r) = r else {
        return Ok(respond(vec![], vec![Notice::danger(TOO_LATE)]));
    };
    if let Removed::Model(t, _) = &r
        && st.settings.current().ai.endpoint(&t.upstream.endpoint).is_none()
    {
        return Ok(respond(vec![], vec![Notice::warning("Its endpoint was removed. Add the model again.")]));
    }
    if let Removed::Engram(conn, token, prompts) = r {
        return engram::restore(&st, conn, token, prompts).await;
    }
    if let Removed::Key(id, key) = r {
        let Some(e) = st.settings.current().ai.endpoint(&id).cloned() else {
            return Ok(respond(vec![], vec![Notice::warning("Its endpoint was removed.")]));
        };
        let key_id = ai_key_id(&id);
        if st.store.secret(&key_id).await?.is_some() {
            return Ok(respond(vec![], vec![Notice::info(ALREADY)]));
        }
        st.store.set_secret(&key_id, &key).await?;
        let _ = st.ai.catalog.models(&st, &id, true).await;
        let v = view(&st, Draft::default()).await?;
        return Ok(respond(vec![endpoint_row(&st, &e, &Draft::default(), true).await?, v.lists_parts()], vec![]));
    }
    let what = match &r {
        Removed::Endpoint(..) => Part::Endpoints,
        Removed::Model(..) => Part::Models,
        Removed::Builtin(id, _) => Part::Builtin(id.clone()),
        Removed::Prompt(..) | Removed::Key(..) | Removed::Engram(..) => Part::Prompts,
    };
    let mut there = false;
    let mut key = None;
    let result = st
        .settings
        .update(&st.store, |i| match r {
            Removed::Endpoint(e, at, k) => {
                there = i.ai.endpoints.iter().any(|o| o.id == e.id);
                if !there {
                    key = k.map(|k| (ai_key_id(&e.id), k));
                    let at = at.min(i.ai.endpoints.len());
                    i.ai.endpoints.insert(at, e);
                }
            }
            Removed::Model(mut t, at) => {
                there = i.ai.tablet_models.iter().any(|o| o.id == t.id);
                if !there {
                    t.default = t.default && !i.ai.tablet_models.iter().any(|o| o.default);
                    let at = at.min(i.ai.tablet_models.len());
                    i.ai.tablet_models.insert(at, t);
                }
            }
            Removed::Builtin(id, text) => {
                there = i.ai.builtin.contains_key(&id);
                if !there {
                    i.ai.builtin.insert(id, text);
                }
            }
            Removed::Prompt(p, at) => {
                there = i.ai.prompts.iter().any(|o| o.name == p.name);
                if !there {
                    let at = at.min(i.ai.prompts.len());
                    i.ai.prompts.insert(at, p);
                }
            }
            Removed::Key(..) | Removed::Engram(..) => there = true,
        })
        .await;
    match result {
        Ok(()) => {}
        Err(Error::Invalid { msg, .. }) => return Ok(respond(vec![], vec![Notice::danger(msg)])),
        Err(e) => return Err(e),
    }
    if let Some((id, k)) = key {
        st.store.set_secret(&id, &k).await?;
    }
    if there {
        return Ok(respond(vec![], vec![Notice::info(ALREADY)]));
    }
    let ai = st.settings.current().ai.clone();
    let parts = match what {
        Part::Endpoints => {
            let v = view(&st, Draft::default()).await?;
            vec![oob("ai-endpoints", v.endpoints_part()), v.lists_parts()]
        }
        Part::Models => vec![models_list(&st, &ai, true)],
        Part::Builtin(id) => {
            let b = builtin_entry(&id)?;
            let v = prompts_view(&st, &Draft::default()).await?;
            vec![prompts::builtin_row(&ai, b, &Draft::default(), true), v.dependent_parts()]
        }
        Part::Prompts => vec![prompts_view(&st, &Draft::default()).await?.own_parts()],
    };
    Ok(respond(parts, vec![]))
}

/// What an Undo puts back, for its answer.
enum Part {
    Endpoints,
    Models,
    Builtin(String),
    Prompts,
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
                Html::raw(
                    " <span class=\"oc-secondary\">64 MiB reached: nothing more is written. Remove the files to go on. Ends ",
                ),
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
/// fill or empty it). While on, it asks for itself again every minute, so it changes when capture
/// fills up and goes when it ends, without a reload.
pub(super) fn banner(state: CaptureState, oob: bool) -> Html {
    let swap = if oob { " hx-swap-oob=\"true\"" } else { "" };
    let (until, full) = match state {
        CaptureState::On { until } => (until, false),
        CaptureState::Full { until } => (until, true),
        CaptureState::Off { .. } => {
            return Html::raw(format!("<div id=\"ai-capture-alert\"{swap}></div>"));
        }
    };
    let off = Button::default("Turn off")
        .attrs(HxAttrs::post("/integrations/ai/capture").vals(r#"{"capture":"off"}"#).swap("none"));
    let text = if full {
        format!(
            "AI capture is on until {}, but full: nothing more is written. Its files are deleted when it ends.",
            utc(until)
        )
    } else {
        format!("AI capture is on until {}. Its files are deleted when it ends.", utc(until))
    };
    Html::join([
        Html::raw(format!(
            "<div id=\"ai-capture-alert\"{swap} hx-get=\"/integrations/ai/capture/banner\" hx-trigger=\"every 60s\" hx-swap=\"outerHTML\">"
        )),
        Html::from(Notice::warning(text).action(off)),
        Html::raw("</div>"),
    ])
}

/// The banner again (its own poll): capture's state now. Deletes the files first if capture ended.
async fn capture_banner(State(st): State<AppState>, _ctx: Ctx) -> Response {
    capture::sweep(&st).await;
    banner(st.ai.capture.state((st.store.clock)()), false).into_response()
}

/// Whether the request came from the AI page (htmx's `HX-Current-URL`), the only page with the
/// Capture section.
fn from_ai_page(h: &HeaderMap) -> bool {
    h.get("hx-current-url")
        .and_then(|v| v.to_str().ok())
        .and_then(|u| Url::parse(u).ok())
        .is_some_and(|u| u.path() == PAGE)
}

/// The banner as an out-of-band swap, and the section too when asked from the AI page (no other
/// page has it), plus notices.
fn capture_answer(st: &AppState, h: &HeaderMap, notices: Vec<Notice>) -> Response {
    let state = st.ai.capture.state((st.store.clock)());
    let mut parts = vec![banner(state, true)];
    if from_ai_page(h) {
        parts.push(capture_section(st, true));
    }
    parts.extend(notices.into_iter().map(Notice::oob));
    Html::join(parts).into_response()
}

#[derive(Deserialize)]
struct CaptureForm {
    capture: String,
}

/// `on`: capture until 24 hours from now; `off`: stop now and delete the files, with Undo (which
/// puts them back and turns capture on until it would have ended).
async fn capture_turn(
    State(st): State<AppState>,
    _ctx: Ctx,
    headers: HeaderMap,
    Form(f): Form<CaptureForm>,
) -> Result<Response, Error> {
    let mut notices = vec![];
    match f.capture.as_str() {
        "on" => {
            let until = (st.store.clock)() + capture::DURATION;
            st.ai.capture.turned_on().await;
            st.settings.update(&st.store, |i| i.ai.capture_until = Some(until)).await?;
        }
        "off" => {
            let until = st.ai.capture.until((st.store.clock)());
            st.settings.update(&st.store, |i| i.ai.capture_until = None).await?;
            st.ai.capture.turned_off().await;
            notices.push(match st.ai.capture.delete(until).await {
                Ok(Some(token)) => {
                    let undo = Button::default("Undo")
                        .attrs(HxAttrs::post(format!("/integrations/ai/capture/restore/{token}")).swap("none"));
                    Notice::success("Capture off, its files removed").action(undo).autohide(oc_kit::trash::UNDO_MS)
                }
                Ok(None) => Notice::success("Capture off"),
                Err(e) => {
                    tracing::warn!(kind = %e.kind(), "Could not delete the AI capture files");
                    Notice::danger("Capture is off, but its files could not be removed. See the log.")
                }
            });
        }
        _ => return Err(Error::Kit(OcError::BadRequest("Send capture=on or capture=off.".into()))),
    }
    Ok(capture_answer(&st, &headers, notices))
}

async fn capture_remove(State(st): State<AppState>, _ctx: Ctx, headers: HeaderMap) -> Result<Response, Error> {
    let notice = match st.ai.capture.delete(None).await {
        Ok(Some(token)) => {
            let undo = Button::default("Undo")
                .attrs(HxAttrs::post(format!("/integrations/ai/capture/restore/{token}")).swap("none"));
            Notice::success("Removed the capture files").action(undo).autohide(oc_kit::trash::UNDO_MS)
        }
        Ok(None) => Notice::info("No files."),
        Err(e) => {
            tracing::warn!(kind = %e.kind(), "Could not delete the AI capture files");
            Notice::danger("The files could not be removed. See the log.")
        }
    };
    Ok(capture_answer(&st, &headers, vec![notice]))
}

async fn capture_restore(
    State(st): State<AppState>,
    _ctx: Ctx,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Result<Response, Error> {
    let now = (st.store.clock)();
    let notices = match st.ai.capture.restore(&token, now).await {
        Ok(Restored::Files) => vec![],
        Ok(Restored::On { until }) => {
            st.settings.update(&st.store, |i| i.ai.capture_until = Some(until)).await?;
            vec![]
        }
        Ok(Restored::TooLate) => vec![Notice::danger("Undo is no longer possible. The files are deleted.")],
        Err(e) => {
            tracing::warn!(kind = %e.kind(), "Could not restore the AI capture files");
            vec![Notice::danger("The files could not be restored. See the log.")]
        }
    };
    Ok(capture_answer(&st, &headers, notices))
}
