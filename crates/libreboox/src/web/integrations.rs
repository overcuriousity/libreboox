//! Integrations: WebDAV accounts, the template source, the values the tablet is given, and a
//! link to the AI settings (`web::ai`). Accounts are added in one place, the Library picker's form
//! (`library::picker_account`); the WebDAV section lists them and opens that form.
//!
//! App passwords are written to the secret table and never rendered, logged or echoed back.
//! Account state (working, failing) lives in memory only, so it reads "Not tested" after a restart.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use askama::Template;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use oc_kit::OcError;
use oc_kit::ui::{Button, Html, HxAttrs, Icon, IconSize, Notice, Select};
use rand::RngExt;
use serde::Deserialize;
use url::Url;

use super::{Ctx, everyday, when};
use crate::app::AppState;
use crate::boox::cluster::DEFAULT_NTP;
use crate::error::Error;
use crate::settings::{Field, NextcloudAccount, TemplateSource};
use crate::webdav::{Webdav, secret_id};

mod library;

pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(library::routes())
        .route("/integrations", get(page))
        .route("/integrations/webdav/password", post(replace_password))
        .route("/integrations/webdav/{id}/test", post(test))
        .route("/integrations/webdav/{id}/remove", post(remove))
        .route("/integrations/webdav/{id}/restore", post(restore))
        .route("/integrations/templates", post(save_templates))
        .route("/integrations/templates/test", post(test_templates))
        .route("/integrations/tablet", post(save_tablet))
}

/// The last result of a check against one account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Health {
    Working {
        at: i64,
    },
    /// `why` is a `WebdavError` message (or the missing-password sentence): never a secret.
    Failing {
        at: i64,
        why: String,
    },
}

struct Removed {
    account: NextcloudAccount,
    index: usize,
    /// Tells this removal's expiry apart from an earlier one of the same account.
    seq: u64,
}

struct Inner {
    undo: Duration,
    health: Mutex<HashMap<String, Health>>,
    removed: tokio::sync::Mutex<(u64, HashMap<String, Removed>)>,
}

/// Account state and removals still inside their Undo window. Cheap to clone.
#[derive(Clone)]
pub struct Accounts(Arc<Inner>);

impl Default for Accounts {
    fn default() -> Self {
        Self::new(Self::UNDO)
    }
}

impl Accounts {
    /// How long a removed account can be restored; its app password is deleted afterwards.
    pub const UNDO: Duration = Duration::from_secs(10);

    pub fn new(undo: Duration) -> Self {
        Self(Arc::new(Inner {
            undo,
            health: Mutex::new(HashMap::new()),
            removed: tokio::sync::Mutex::new((0, HashMap::new())),
        }))
    }

    pub fn health(&self, id: &str) -> Option<Health> {
        self.0.health.lock().unwrap_or_else(PoisonError::into_inner).get(id).cloned()
    }

    /// Records a check's outcome at `at` (Unix seconds).
    pub fn record(&self, id: &str, at: i64, outcome: Result<(), String>) {
        let h = match outcome {
            Ok(()) => Health::Working { at },
            Err(why) => Health::Failing { at, why },
        };
        self.0.health.lock().unwrap_or_else(PoisonError::into_inner).insert(id.to_owned(), h);
    }

    fn forget(&self, id: &str) {
        self.0.health.lock().unwrap_or_else(PoisonError::into_inner).remove(id);
    }
}

pub(crate) const NO_PASSWORD: &str = "No password is stored. Replace it.";
const USED_FOR_TEMPLATES: &str = "Used for templates. Change the template source first.";
const USED_FOR_LIBRARY: &str = "This account is used by a library folder. Remove the folder first.";
const TOO_LATE: &str = "Undo is no longer possible. Add the account again.";

/// The input a refused value belongs to, and what the owner should do.
fn field_message(field: Field) -> (&'static str, &'static str) {
    match field {
        Field::Ntp => ("ntp", "Enter a host name or address, optionally with a port, like ntp.example.org."),
        Field::CaptivePortal => ("captive", "Use an http or https address."),
        Field::NextcloudUrl => ("url", "Use an http or https address."),
        Field::NextcloudHttp => ("url", "Use https. Plain http is accepted only for an address on your own network."),
        Field::NextcloudDuplicate => ("url", "This WebDAV account is added already."),
        Field::TemplatePath => ("path", "Enter an absolute path, like /srv/templates."),
        Field::TemplateAccount => ("account", "Choose a WebDAV account."),
        // Refused on the AI page only (`web::ai`).
        Field::AiEndpoint
        | Field::AiEndpointId
        | Field::AiEndpointName
        | Field::AiEndpointHttp
        | Field::AiEndpointDuplicate
        | Field::AiEndpointNameTaken
        | Field::AiEndpointInUse
        | Field::AiModel
        | Field::AiPrompt => ("ai", "Check the AI settings."),
        Field::LibraryDir => {
            ("library-dir", "Choose a WebDAV account and a folder that is not listed yet. Use no \".\" or \"..\" part.")
        }
        Field::LibraryInterval => ("library-interval", "Enter 5 to 1440 minutes."),
    }
}

/// Escaped text for an element or attribute. The colon is an entity too: owner-entered addresses
/// are shown as data, never as links, and `oc-check` reads a literal `https://` as a link.
pub(super) fn addr(s: &str) -> Html {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&#38;"),
            '<' => o.push_str("&#60;"),
            '>' => o.push_str("&#62;"),
            '"' => o.push_str("&#34;"),
            '\'' => o.push_str("&#39;"),
            ':' => o.push_str("&#58;"),
            c => o.push(c),
        }
    }
    Html::raw(o)
}

pub(super) fn badge(kind: &str, icon: Icon, word: &str) -> Html {
    Html::raw(format!(
        "<span class=\"oc-status oc-status--{kind}\">{}<span>{word}</span></span>",
        icon.sized(IconSize::Row)
    ))
}

pub(super) fn utc(at: i64) -> String {
    format!("{} UTC", when(Some(at)))
}

struct Row {
    id: String,
    label: String,
    url: Html,
    user: String,
    status: Html,
    detail: Option<String>,
    /// Why the new password was refused.
    password_error: Option<Html>,
}

/// What the forms hold when they are rendered again after a refusal (never a password).
#[derive(Default)]
struct Draft {
    templates: Option<TemplatesForm>,
    tablet: Option<TabletForm>,
    library: library::LibraryDraft,
    /// The account whose new password was refused.
    password_refused: Option<String>,
    /// Input name → message.
    errors: Vec<(&'static str, String)>,
}

/// The account form's values, shown again after a refusal (never the password).
#[derive(Default)]
struct AddDraft {
    label: String,
    url: String,
    user: String,
}

impl Draft {
    fn error(name: &'static str, msg: impl Into<String>) -> Self {
        Self { errors: vec![(name, msg.into())], ..Self::default() }
    }

    fn refused(mut self, e: Error) -> Result<Self, Error> {
        match e {
            Error::Invalid { field, .. } => {
                let (name, msg) = field_message(field);
                self.errors.push((name, msg.into()));
                Ok(self)
            }
            e => Err(e),
        }
    }
}

#[derive(Template)]
#[template(path = "integrations.html")]
struct View {
    accounts: Vec<Row>,
    source: Select,
    template_account: Option<Select>,
    path: String,
    dir: String,
    captive: Html,
    captive_default: Html,
    ntp: String,
    ntp_default: String,
    blocklist: &'static str,
    blocklist_hosts: &'static str,
    /// The AI endpoint's state in one word.
    ai: &'static str,
    lib: library::LibraryView,
    errors: Vec<(&'static str, String)>,
}

impl View {
    fn err(&self, name: &str) -> Option<Html> {
        self.errors.iter().find(|(n, _)| *n == name).map(|(_, m)| Html::from(Notice::danger(m.clone())))
    }
}

fn select(name: &str, label: &str, options: Vec<(String, String)>, selected: &str) -> Select {
    Select { name: name.into(), label: label.into(), options, selected: selected.into(), attrs: HxAttrs::new() }
}

async fn view(st: &AppState, d: Draft) -> Result<View, Error> {
    let integ = st.settings.current();
    let password_error = |id: &str| {
        (d.password_refused.as_deref() == Some(id)).then(|| Html::from(Notice::danger("Enter the password.")))
    };
    let accounts = integ
        .nextcloud
        .iter()
        .map(|a| {
            let (status, detail) = match st.accounts.health(&a.id) {
                None => (badge("none", Icon::Info, "Not tested"), None),
                Some(Health::Working { at }) => (badge("success", Icon::Success, "Working"), Some(utc(at))),
                Some(Health::Failing { at, why }) => {
                    (badge("danger", Icon::Danger, "Failing"), Some(format!("{why} {}", utc(at))))
                }
            };
            Row {
                id: a.id.clone(),
                label: a.label.clone(),
                url: addr(a.url.as_str()),
                user: a.user.clone(),
                status,
                detail,
                password_error: password_error(&a.id),
            }
        })
        .collect::<Vec<_>>();
    let options: Vec<(String, String)> = integ.nextcloud.iter().map(|a| (a.id.clone(), a.label.clone())).collect();
    let tpl = d.templates.unwrap_or_else(|| TemplatesForm::from(&integ.templates));
    let tablet = d.tablet.unwrap_or_else(|| TabletForm {
        captive: integ.captive_portal_url.as_ref().map(|u| u.to_string()).unwrap_or_default(),
        ntp: integ.ntp_override.clone().unwrap_or_default(),
    });
    let sources = [("none", "None"), ("local", "Folder on this server"), ("webdav", "WebDAV folder")]
        .map(|(v, t)| (v.to_owned(), t.to_owned()))
        .to_vec();
    let library = library::view(st, d.library, &d.errors).await?;
    Ok(View {
        lib: library,
        template_account: (!options.is_empty())
            .then(|| select("account", "WebDAV account", options, tpl.account.as_deref().unwrap_or(""))),
        source: select("source", "Source", sources, &tpl.source),
        path: tpl.path.unwrap_or_default(),
        dir: tpl.dir.unwrap_or_default(),
        accounts,
        captive: addr(&tablet.captive),
        captive_default: addr(&format!("{}/generate_204", st.cfg.base())),
        ntp: tablet.ntp,
        ntp_default: DEFAULT_NTP.join(", "),
        blocklist: super::blocklist::LIST,
        blocklist_hosts: super::blocklist::HOSTS,
        ai: super::ai::state_word(st),
        errors: d.errors,
    })
}

/// The whole section, plus any out-of-band notices.
async fn answer(st: &AppState, d: Draft, notices: Vec<Notice>) -> Result<Response, Error> {
    let mut parts = vec![Html::render(&view(st, d).await?)];
    parts.extend(notices.into_iter().map(Notice::oob));
    Ok(Html::join(parts).into_response())
}

pub(super) fn done(text: String) -> Notice {
    Notice::success(text).autohide(oc_kit::trash::UNDO_MS)
}

fn not_found() -> Error {
    Error::Kit(OcError::NotFound)
}

fn account(st: &AppState, id: &str) -> Result<NextcloudAccount, Error> {
    st.settings.current().nextcloud.iter().find(|a| a.id == id).cloned().ok_or_else(not_found)
}

/// A client with the stored app password, or the sentence saying why there is none.
async fn client(st: &AppState, a: &NextcloudAccount) -> Result<Result<Webdav, String>, Error> {
    let Some(pw) = st.store.secret(&secret_id(&a.id)).await? else {
        return Ok(Err(NO_PASSWORD.into()));
    };
    Ok(Webdav::new(a, &pw).map_err(|e| e.to_string()))
}

async fn page(State(st): State<AppState>, ctx: Ctx) -> Result<Response, Error> {
    let body = Html::render(&view(&st, Draft::default()).await?);
    Ok(everyday(&ctx, "/integrations", "Integrations", body).into_response())
}

#[derive(Deserialize)]
struct AddForm {
    label: String,
    url: String,
    user: String,
    password: String,
}

fn new_id() -> String {
    let mut b = [0u8; 8];
    rand::rng().fill(&mut b);
    hex::encode(b)
}

/// The address as the form shows it again after a refusal: user info (a second copy of the
/// credentials) removed, whether or not the address parses.
pub(super) fn without_userinfo(s: &str) -> String {
    let s = s.trim();
    if let Ok(mut u) = Url::parse(s)
        && u.has_host()
    {
        let _ = u.set_username("");
        let _ = u.set_password(None);
        return u.to_string();
    }
    let (scheme, rest) = s.split_once("://").map_or(("", s), |(a, b)| (a, b));
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if scheme.is_empty() { format!("{host}{path}") } else { format!("{scheme}://{host}{path}") }
}

/// A refused account form: what it is shown with again (never the password) and why.
struct Refused {
    add: AddDraft,
    /// Input name → message.
    errors: Vec<(&'static str, String)>,
}

/// Validates the form, stores the app password and the account. A refusal comes back as the draft
/// the form is shown with again (never the password).
async fn create_account(st: &AppState, f: AddForm) -> Result<Result<NextcloudAccount, Refused>, Error> {
    let (label, user) = (f.label.trim().to_owned(), f.user.trim().to_owned());
    let mut d = Refused {
        add: AddDraft { label: label.clone(), url: without_userinfo(&f.url), user: user.clone() },
        errors: vec![],
    };
    if label.is_empty() {
        d.errors.push(("label", "Enter a label.".into()));
    }
    if user.is_empty() {
        d.errors.push(("user", "Enter the user name.".into()));
    }
    if f.password.is_empty() {
        d.errors.push(("password", "Enter the password.".into()));
    }
    let url = Url::parse(f.url.trim()).ok();
    if url.is_none() {
        let (name, msg) = field_message(Field::NextcloudUrl);
        d.errors.push((name, msg.into()));
    }
    let Some(mut url) = url.filter(|_| d.errors.is_empty()) else {
        return Ok(Err(d));
    };
    // User info in the address would be a second, visible copy of the credentials.
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let account = NextcloudAccount { id: new_id(), label, url, user };
    let secret = secret_id(&account.id);
    st.store.set_secret(&secret, &f.password).await?;
    let pushed = account.clone();
    if let Err(e) = st.settings.update(&st.store, move |i| i.nextcloud.push(pushed)).await {
        st.store.delete_secret(&secret).await?;
        let Error::Invalid { field, .. } = e else {
            return Err(e);
        };
        let (name, msg) = field_message(field);
        d.errors.push((name, msg.into()));
        return Ok(Err(d));
    }
    Ok(Ok(account))
}

#[derive(Deserialize)]
struct PasswordForm {
    id: String,
    password: String,
}

async fn replace_password(
    State(st): State<AppState>,
    _ctx: Ctx,
    Form(f): Form<PasswordForm>,
) -> Result<Response, Error> {
    let a = account(&st, &f.id)?;
    if f.password.is_empty() {
        return answer(&st, Draft { password_refused: Some(a.id), ..Draft::default() }, vec![]).await;
    }
    st.store.set_secret(&secret_id(&a.id), &f.password).await?;
    st.accounts.forget(&a.id);
    // Copies waiting after a failed or refused write are tried with the new password at the next
    // minute.
    st.store.retry_writes_now(Some(&a.id)).await?;
    answer(&st, Draft::default(), vec![done(format!("Replaced the password of '{}'", a.label))]).await
}

async fn test(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let a = account(&st, &id)?;
    let outcome = match client(&st, &a).await? {
        Ok(dav) => dav.check().await.map_err(|e| e.to_string()),
        Err(why) => Err(why),
    };
    st.accounts.record(&id, (st.store.clock)(), outcome);
    answer(&st, Draft::default(), vec![]).await
}

async fn remove(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let integ = st.settings.current();
    let index = integ.nextcloud.iter().position(|a| a.id == id).ok_or_else(not_found)?;
    let a = integ.nextcloud[index].clone();
    let used = |t: &TemplateSource| matches!(t, TemplateSource::Nextcloud { account, .. } if *account == id);
    if used(&integ.templates) {
        return answer(&st, Draft::error("remove", USED_FOR_TEMPLATES), vec![]).await;
    }
    let mut removed = st.accounts.0.removed.lock().await;
    match st.settings.update(&st.store, |i| i.nextcloud.retain(|x| x.id != id)).await {
        Ok(()) => {}
        // The template source was pointed at it in the meantime.
        Err(Error::Invalid { field: Field::TemplateAccount, .. }) => {
            return answer(&st, Draft::error("remove", USED_FOR_TEMPLATES), vec![]).await;
        }
        // A library folder uses it.
        Err(Error::Invalid { field: Field::LibraryDir, .. }) => {
            return answer(&st, Draft::error("remove", USED_FOR_LIBRARY), vec![]).await;
        }
        Err(e) => return Err(e),
    }
    removed.0 += 1;
    let seq = removed.0;
    removed.1.insert(id.clone(), Removed { account: a.clone(), index, seq });
    drop(removed);
    st.accounts.forget(&id);
    let (accounts, store, key) = (st.accounts.clone(), st.store.clone(), id.clone());
    tokio::spawn(async move {
        tokio::time::sleep(accounts.0.undo).await;
        let mut removed = accounts.0.removed.lock().await;
        if removed.1.get(&key).is_some_and(|r| r.seq == seq) {
            removed.1.remove(&key);
            if let Err(e) = store.delete_secret(&secret_id(&key)).await {
                tracing::warn!("Could not delete a removed account's app password: {e}");
            }
        }
    });
    let undo = Button::default("Undo")
        .attrs(HxAttrs::post(format!("/integrations/webdav/{id}/restore")).target("#integrations").swap("outerHTML"));
    let notice = Notice::success(format!("Removed '{}'", a.label)).action(undo).autohide(oc_kit::trash::UNDO_MS);
    answer(&st, Draft::default(), vec![notice]).await
}

async fn restore(State(st): State<AppState>, _ctx: Ctx, Path(id): Path<String>) -> Result<Response, Error> {
    let mut removed = st.accounts.0.removed.lock().await;
    let Some(r) = removed.1.remove(&id) else {
        drop(removed);
        if st.settings.current().nextcloud.iter().any(|a| a.id == id) {
            return answer(&st, Draft::default(), vec![]).await;
        }
        return answer(&st, Draft::default(), vec![Notice::danger(TOO_LATE)]).await;
    };
    let back = r.account.clone();
    let at = r.index;
    let result = st
        .settings
        .update(&st.store, move |i| {
            if !i.nextcloud.iter().any(|a| a.id == back.id) {
                let at = at.min(i.nextcloud.len());
                i.nextcloud.insert(at, back);
            }
        })
        .await;
    if let Err(e) = result {
        removed.1.insert(id, r);
        return Err(e);
    }
    answer(&st, Draft::default(), vec![]).await
}

#[derive(Deserialize, Default)]
struct TemplatesForm {
    source: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    dir: Option<String>,
}

impl From<&TemplateSource> for TemplatesForm {
    fn from(t: &TemplateSource) -> Self {
        match t {
            TemplateSource::None => Self { source: "none".into(), ..Self::default() },
            TemplateSource::Local(p) => {
                Self { source: "local".into(), path: Some(p.display().to_string()), ..Self::default() }
            }
            TemplateSource::Nextcloud { account, dir } => Self {
                source: "webdav".into(),
                account: Some(account.clone()),
                dir: Some(dir.clone()),
                ..Self::default()
            },
        }
    }
}

impl TemplatesForm {
    /// The source the form names, or the input and message to show.
    fn source(&self) -> Result<TemplateSource, (&'static str, &'static str)> {
        let text = |o: &Option<String>| o.as_deref().unwrap_or("").trim().to_owned();
        match self.source.as_str() {
            "none" => Ok(TemplateSource::None),
            "local" => match text(&self.path) {
                p if p.is_empty() => Err(field_message(Field::TemplatePath)),
                p => Ok(TemplateSource::Local(PathBuf::from(p))),
            },
            "webdav" => match text(&self.account) {
                a if a.is_empty() => Err(field_message(Field::TemplateAccount)),
                account => Ok(TemplateSource::Nextcloud { account, dir: text(&self.dir) }),
            },
            _ => Err(("source", "Choose a source.")),
        }
    }
}

async fn save_templates(
    State(st): State<AppState>,
    _ctx: Ctx,
    Form(f): Form<TemplatesForm>,
) -> Result<Response, Error> {
    let source = match f.source() {
        Ok(s) => s,
        Err((name, msg)) => {
            let d = Draft { templates: Some(f), errors: vec![(name, msg.into())], ..Draft::default() };
            return answer(&st, d, vec![]).await;
        }
    };
    if let Err(e) = st.settings.update(&st.store, |i| i.templates = source).await {
        let d = Draft { templates: Some(f), ..Draft::default() }.refused(e)?;
        return answer(&st, d, vec![]).await;
    }
    answer(&st, Draft::default(), vec![done("Saved.".into())]).await
}

fn found(n: usize) -> Notice {
    match n {
        0 => Notice::warning("No PDF or PNG files found."),
        1 => Notice::success("1 template found."),
        n => Notice::success(format!("{n} templates found.")),
    }
}

/// Tries the source in the form without saving it; answers one notice.
async fn test_templates(
    State(st): State<AppState>,
    _ctx: Ctx,
    Form(f): Form<TemplatesForm>,
) -> Result<Response, Error> {
    let notice = match f.source() {
        Err((_, msg)) => Notice::danger(msg),
        Ok(TemplateSource::None) => Notice::info("No source chosen."),
        Ok(TemplateSource::Local(p)) if !p.is_absolute() => Notice::danger(field_message(Field::TemplatePath).1),
        Ok(TemplateSource::Local(p)) => {
            if tokio::fs::metadata(&p).await.is_ok_and(|m| m.is_dir()) {
                found(crate::boox::template_source::list_local(&p).await.len())
            } else {
                Notice::danger("The folder cannot be read.")
            }
        }
        Ok(TemplateSource::Nextcloud { account: id, dir }) => {
            let a = account(&st, &id)?;
            let listed = match client(&st, &a).await? {
                Ok(dav) => dav.list(&dir).await.map_err(|e| e.to_string()),
                Err(why) => Err(why),
            };
            let now = (st.store.clock)();
            match listed {
                Ok(files) => {
                    st.accounts.record(&id, now, Ok(()));
                    found(files.iter().filter(|f| crate::boox::template_source::format(&f.name).is_some()).count())
                }
                Err(why) => {
                    st.accounts.record(&id, now, Err(why.clone()));
                    Notice::danger(why)
                }
            }
        }
    };
    Ok(Html::from(notice).into_response())
}

#[derive(Deserialize, Default)]
struct TabletForm {
    #[serde(default)]
    captive: String,
    #[serde(default)]
    ntp: String,
}

async fn save_tablet(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<TabletForm>) -> Result<Response, Error> {
    let captive = match f.captive.trim() {
        "" => None,
        s => match Url::parse(s) {
            Ok(u) => Some(u),
            Err(_) => {
                let (name, msg) = field_message(Field::CaptivePortal);
                let d = Draft { tablet: Some(f), errors: vec![(name, msg.into())], ..Draft::default() };
                return answer(&st, d, vec![]).await;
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
    if let Err(e) = result {
        let d = Draft { tablet: Some(f), ..Draft::default() }.refused(e)?;
        return answer(&st, d, vec![]).await;
    }
    answer(&st, Draft::default(), vec![done("Saved.".into())]).await
}
