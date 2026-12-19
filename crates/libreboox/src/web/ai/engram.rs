//! Integrations → AI, engram: the owner's engram, set up from one folded entry at the bottom of
//! the page (owner decision 2026-12-19: until then nothing else on the page mentions it). The
//! address is a setting, the token the secret [`ENGRAM_TOKEN`], never shown. Save and Test ask
//! `GET /api/v1/status`; Remove deletes the token at once and keeps it only for Undo.
//!
//! The first set-up adds two chat suggestions, "Ask my notes" and "Keep to engram" (owner,
//! 2026-12-19); Remove takes every prompt engram answers with it, and Undo puts them back.

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::response::Response;
use oc_kit::ui::{Html, Notice};
use serde::Deserialize;
use url::Url;

use super::{Ctx, Draft, Removed, addr, clean_key, oob, prompts, respond, undo_notice, without_userinfo};
use crate::ai::client::AiError;
use crate::ai::engram::connection;
use crate::app::AppState;
use crate::error::Error;
use crate::settings::{AiSettings, ENGRAM_TOKEN, EngramConn, Prompt, PromptKind};

/// The chat suggestions the first set-up adds; a name already taken is skipped.
fn starters() -> [Prompt; 2] {
    let p = |name: &str, title: &str, kind| Prompt {
        name: name.into(),
        title: title.into(),
        scene: "conversation".into(),
        template: String::new(),
        kind,
    };
    [
        p("ask-my-notes", "Ask my notes", PromptKind::EngramAsk),
        p("keep-to-engram", "Keep to engram", PromptKind::EngramKeep),
    ]
}

#[derive(Template)]
#[template(path = "ai_engram.html")]
struct Section {
    /// engram's address, when set up.
    address: Option<Html>,
    /// The address the Change form starts with.
    draft_url: String,
    status: Option<Html>,
    error: Option<Html>,
    /// Swapped out of band (an Undo's answer).
    oob: bool,
}

/// The section: the folded entry, or the set-up engram with `status` (a Test's or Save's result).
pub(super) fn section(ai: &AiSettings, status: Option<Notice>, error: Option<(String, String)>) -> Html {
    let conn = ai.engram.as_ref();
    let draft_url = match &error {
        Some((url, _)) => url.clone(),
        None => conn.map(|c| c.url.as_str().trim_end_matches('/').to_owned()).unwrap_or_default(),
    };
    Html::render(&Section {
        address: conn.map(|c| addr(c.url.as_str().trim_end_matches('/'))),
        draft_url,
        status: status.map(Html::from),
        error: error.map(|(_, m)| Html::from(Notice::danger(m))),
        oob: false,
    })
}

/// The prompts section, out of band: its placeholders and kinds follow engram.
async fn prompts_part(st: &AppState) -> Result<Html, Error> {
    let ai = st.settings.current().ai.clone();
    Ok(oob("ai-prompts-part", Html::render(&prompts::view(st, &ai, &Draft::default()).await?)))
}

/// The section after a change, and the prompts section with it.
async fn changed(st: &AppState, status: Option<Notice>, notices: Vec<Notice>) -> Result<Response, Error> {
    let ai = st.settings.current().ai.clone();
    Ok(respond(vec![section(&ai, status, None), prompts_part(st).await?], notices))
}

/// What a status call says, in the section.
fn status_notice(r: Result<(), AiError>) -> Notice {
    match r {
        Ok(()) => Notice::success("engram answers."),
        Err(AiError::Auth | AiError::Refused(403)) => Notice::danger("engram refused the token."),
        Err(AiError::Timeout | AiError::Unreachable) => Notice::danger("engram could not be reached."),
        Err(AiError::Redirect) => {
            Notice::danger("engram's address redirects elsewhere; not followed. Check the address.")
        }
        Err(_) => Notice::danger("engram answered with an error."),
    }
}

async fn check(st: &AppState) -> Result<Notice, Error> {
    Ok(match connection(st).await? {
        Some(e) => status_notice(st.ai.client.engram_status(&e).await),
        None => Notice::danger("engram is not set up."),
    })
}

#[derive(Deserialize, Default)]
pub(super) struct EngramForm {
    #[serde(default)]
    url: String,
    #[serde(default)]
    token: String,
}

/// Saves the address and, when given, the token; then asks engram.
pub(super) async fn save(State(st): State<AppState>, _ctx: Ctx, Form(f): Form<EngramForm>) -> Result<Response, Error> {
    let raw = without_userinfo(&f.url);
    let refused = |msg: &str| {
        let st = st.clone();
        let (raw, msg) = (raw.clone(), msg.to_owned());
        async move {
            let ai = st.settings.current().ai.clone();
            Ok::<_, Error>(respond(vec![section(&ai, None, Some((raw, msg)))], vec![]))
        }
    };
    let Ok(url) = Url::parse(&raw) else {
        return refused("Enter engram's address, such as https://notes.example.org.").await;
    };
    let Some(token) = clean_key(&f.token) else {
        return refused("The token is too long or holds control characters.").await;
    };
    if token.is_empty() && st.store.secret(ENGRAM_TOKEN).await?.is_none() {
        return refused("Enter an API token, made in engram's Settings.").await;
    }
    let added = |i: &mut crate::settings::Integrations| {
        if i.ai.engram.is_none() {
            for p in starters() {
                if !i.ai.prompts.iter().any(|o| o.name == p.name) {
                    i.ai.prompts.push(p);
                }
            }
        }
        i.ai.engram = Some(EngramConn { url });
    };
    match st.settings.update(&st.store, added).await {
        Ok(()) => {}
        Err(Error::Invalid { msg, .. }) => return refused(&msg).await,
        Err(e) => return Err(e),
    }
    if !token.is_empty() {
        st.store.set_secret(ENGRAM_TOKEN, token).await?;
    }
    let status = check(&st).await?;
    changed(&st, Some(status), vec![]).await
}

/// Asks engram whether it answers and takes the token.
pub(super) async fn test(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    let status = check(&st).await?;
    let ai = st.settings.current().ai.clone();
    Ok(respond(vec![section(&ai, Some(status), None)], vec![]))
}

/// Removes engram, with Undo; the token is deleted at once and kept only for the Undo.
pub(super) async fn remove(State(st): State<AppState>, _ctx: Ctx) -> Result<Response, Error> {
    let Some(conn) = st.settings.current().ai.engram.clone() else {
        return changed(&st, None, vec![]).await;
    };
    let token = st.store.secret(ENGRAM_TOKEN).await?;
    let mut gone = Vec::new();
    st.settings
        .update(&st.store, |i| {
            i.ai.engram = None;
            gone = i.ai.prompts.iter().cloned().enumerate().filter(|(_, p)| p.kind != PromptKind::Model).collect();
            i.ai.prompts.retain(|p| p.kind == PromptKind::Model);
        })
        .await?;
    st.store.delete_secret(ENGRAM_TOKEN).await?;
    let text = match gone.len() {
        0 => "Removed engram".to_owned(),
        1 => "Removed engram and its prompt".to_owned(),
        n => format!("Removed engram and its {n} prompts"),
    };
    let notice = undo_notice(&st, text, Removed::Engram(conn, token, gone));
    changed(&st, None, vec![notice]).await
}

/// Undo of [`remove`]: engram as it was, unless it was set up again meanwhile.
pub(super) async fn restore(
    st: &AppState,
    conn: EngramConn,
    token: Option<String>,
    prompts: Vec<(usize, Prompt)>,
) -> Result<Response, Error> {
    if st.settings.current().ai.engram.is_some() {
        return Ok(respond(vec![], vec![Notice::info(super::ALREADY)]));
    }
    st.settings
        .update(&st.store, |i| {
            i.ai.engram = Some(conn);
            // In their old order, each at its old place; a name saved again meanwhile keeps the new one.
            for (at, p) in prompts {
                if !i.ai.prompts.iter().any(|o| o.name == p.name) {
                    let at = at.min(i.ai.prompts.len());
                    i.ai.prompts.insert(at, p);
                }
            }
        })
        .await?;
    if let Some(t) = token {
        st.store.set_secret(ENGRAM_TOKEN, &t).await?;
    }
    let ai = st.settings.current().ai.clone();
    let conn = ai.engram.as_ref();
    let again = Html::render(&Section {
        address: conn.map(|c| addr(c.url.as_str().trim_end_matches('/'))),
        draft_url: conn.map(|c| c.url.as_str().trim_end_matches('/').to_owned()).unwrap_or_default(),
        status: None,
        error: None,
        oob: true,
    });
    Ok(respond(vec![again, prompts_part(st).await?], vec![]))
}
