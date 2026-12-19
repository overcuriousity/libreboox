#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Integrations → AI: the endpoints and their keys, the model lists, the per-feature models, the
//! tablet's model list and prompts, and `ai::upstream`, through the finished app.

mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use libreboox::ai::client::{ChatRequest, Content, Message, Role};
use libreboox::ai::upstream;
use libreboox::app::{AppState, build};
use libreboox::error::Error;
use libreboox::settings::{
    AI_KEY, AiEndpoint, AiSettings, DEFAULT_ENDPOINT, ENGRAM_TOKEN, Feature, FeatureModels, Field, ModelRef, Prompt,
    PromptKind, TabletModel, ai_key_id,
};
use libreboox::web::Health;
use support::fake_ai::{FakeAi, Script};
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const ORIGIN: &str = "https://libreboox.test";
const KEY: &str = "sk-secret-1";
const NOW: i64 = 1_800_000_000;

/// The key id of the migrated endpoint.
fn key_id() -> String {
    ai_key_id(DEFAULT_ENDPOINT)
}

fn mref(model: &str) -> Option<ModelRef> {
    Some(ModelRef::new(DEFAULT_ENDPOINT, model))
}

fn endpoint(url: &str) -> AiEndpoint {
    AiEndpoint { id: DEFAULT_ENDPOINT.into(), name: String::new(), url: url.parse().unwrap() }
}

/// The model `r` names, for comparing.
fn name(r: Option<&ModelRef>) -> Option<&str> {
    r.map(|r| r.model.as_str())
}

/// A dropdown's option value: endpoint id, a line break, the model.
fn opt(id: &str, model: &str) -> String {
    format!("{id}\n{model}")
}

/// The Undo button's address in an answer.
fn restore_uri(html: &str) -> String {
    let s = html.split("hx-post=\"").find(|s| s.starts_with("/integrations/ai/restore/")).expect(html);
    s[..s.find('"').unwrap()].to_owned()
}

struct Harness {
    app: axum::Router,
    st: AppState,
    cookie: String,
    /// The store's clock (Unix seconds).
    now: Arc<AtomicI64>,
}

async fn harness(dir: &std::path::Path, signed_in: bool) -> Harness {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"{ORIGIN}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:9\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let cfg = libreboox::config::load(&path).unwrap();
    let mut st = AppState::open(cfg).await.unwrap();
    let now = Arc::new(AtomicI64::new(NOW));
    let clock = now.clone();
    st.store = st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    let password = libreboox::web::ensure_owner(st.store.pool()).await.unwrap().unwrap();
    let app = build(st.clone()).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    let mut h = Harness { app, st, cookie: String::new(), now };
    if signed_in {
        let form = format!("username=owner&password={}&next=/", enc(&password));
        let r = h
            .req(Method::POST, "/auth/sign-in")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap();
        let res = h.send(r).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        h.cookie = res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned();
    }
    h
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn form(pairs: &[(&str, &str)]) -> String {
    let mut s = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        s.append_pair(k, v);
    }
    s.finish()
}

async fn text(res: Response) -> String {
    String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

impl Harness {
    fn req(&self, method: Method, uri: &str) -> axum::http::request::Builder {
        let mut b = Request::builder().method(method.clone()).uri(uri).header(header::HOST, HOST);
        if !self.cookie.is_empty() {
            b = b.header(header::COOKIE, &self.cookie);
        }
        if method != Method::GET {
            b = b.header(header::ORIGIN, ORIGIN);
        }
        b
    }

    async fn send(&self, r: Request<Body>) -> Response {
        self.app.clone().oneshot(r).await.unwrap()
    }

    async fn post(&self, uri: &str, body: &str) -> Response {
        let r = self
            .req(Method::POST, uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("hx-request", "true")
            .body(Body::from(body.to_owned()))
            .unwrap();
        self.send(r).await
    }

    /// The page, after checking it is a 200 that passes `oc-check`.
    async fn page(&self) -> String {
        let r = self.req(Method::GET, "/integrations/ai").header(header::ACCEPT, "text/html").body(Body::empty());
        let res = self.send(r.unwrap()).await;
        assert_eq!(res.status(), StatusCode::OK);
        let html = text(res).await;
        let findings = oc_check::check_html_for(&html, ORIGIN);
        assert!(findings.is_empty(), "{findings:?}");
        html
    }

    /// A form's answer: a 200 htmx fragment, not cached, that passes `oc-check`.
    async fn fragment(&self, uri: &str, body: &str) -> String {
        let res = self.post(uri, body).await;
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store", "{uri}");
        let html = text(res).await;
        let findings = oc_check::check_html_for(&html, ORIGIN);
        assert!(findings.is_empty(), "{uri}: {findings:?}");
        html
    }

    fn ai(&self) -> AiSettings {
        self.st.settings.current().ai.clone()
    }

    /// Adds an endpoint through the form.
    async fn add(&self, url: &str, key: &str, name: &str) -> String {
        self.fragment("/integrations/ai/endpoints", &form(&[("url", url), ("key", key), ("name", name)])).await
    }

    /// The id of the endpoint at `url`.
    fn id_of(&self, url: &str) -> String {
        let ai = self.ai();
        let e = ai.endpoints.iter().find(|e| e.url.as_str().trim_end_matches('/') == url.trim_end_matches('/'));
        e.unwrap_or_else(|| panic!("no endpoint {url}: {:?}", ai.endpoints)).id.clone()
    }

    /// Saves the feature-model form; features not named are sent empty.
    async fn choose(&self, chosen: &[(&str, &str)]) -> String {
        let pairs: Vec<(&str, &str)> = ["chat", "vision", "translation", "summary", "minutes", "transcription"]
            .into_iter()
            .map(|f| (f, chosen.iter().find(|(n, _)| *n == f).map_or("", |(_, v)| *v)))
            .collect();
        self.fragment("/integrations/ai", &form(&pairs)).await
    }
}

fn refused(r: Result<(), Error>) -> Field {
    match r {
        Err(Error::Invalid { field, .. }) => field,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Every `<input …>` tag of the page.
fn inputs(html: &str) -> Vec<&str> {
    html.split("<input").skip(1).map(|s| &s[..s.find('>').unwrap()]).collect()
}

#[tokio::test]
async fn defaults_are_off() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let ai = h.ai();
    assert_eq!(ai, AiSettings::default());
    assert!(ai.endpoints.is_empty());
    assert_eq!(ai.model_for(Feature::Chat), None);
    assert!(upstream(&h.st, Feature::Chat).await.unwrap().is_none());
    let html = h.page().await;
    assert!(html.contains("No endpoint yet."), "{html}");
    // A model naming no endpoint is refused.
    assert_eq!(refused(h.st.settings.update(&h.st.store, |i| i.ai.models.chat = mref("c")).await), Field::AiModel);
    assert_eq!(h.ai().model_for(Feature::Chat), None);
    assert!(upstream(&h.st, Feature::Chat).await.unwrap().is_none());
}

#[test]
fn model_fallbacks() {
    let ai = AiSettings {
        endpoints: vec![endpoint("http://10.0.0.5:8000/v1")],
        models: FeatureModels { chat: mref("c"), vision: mref("v"), ..FeatureModels::default() },
        ..AiSettings::default()
    };
    assert_eq!(name(ai.model_for(Feature::Chat)), Some("c"));
    assert_eq!(name(ai.model_for(Feature::Vision)), Some("v"));
    assert_eq!(name(ai.model_for(Feature::Translation)), Some("c"));
    assert_eq!(name(ai.model_for(Feature::Summary)), Some("c"));
    assert_eq!(name(ai.model_for(Feature::Minutes)), Some("v"));
    assert_eq!(ai.model_for(Feature::Transcription), None);

    let own = AiSettings {
        models: FeatureModels {
            chat: mref("c"),
            vision: None,
            translation: mref("t"),
            summary: mref("s"),
            minutes: mref("m"),
            transcription: mref("w"),
        },
        ..ai.clone()
    };
    assert_eq!(name(own.model_for(Feature::Translation)), Some("t"));
    assert_eq!(name(own.model_for(Feature::Summary)), Some("s"));
    assert_eq!(name(own.model_for(Feature::Minutes)), Some("m"));
    assert_eq!(name(own.model_for(Feature::Transcription)), Some("w"));
    assert_eq!(own.model_for(Feature::Vision), None, "not set is off");

    // Without its endpoint a choice serves nothing.
    let gone = AiSettings { endpoints: vec![], ..ai };
    assert_eq!(gone.model_for(Feature::Chat), None);
}

#[tokio::test]
async fn endpoint_http_only_on_local_network() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let set = |u: &'static str| {
        let st = h.st.clone();
        async move { st.settings.update(&st.store, |i| i.ai.endpoints = vec![endpoint(u)]).await }
    };
    set("http://10.0.0.5:8000/v1").await.unwrap();
    set("https://ai.example.org/v1").await.unwrap();
    assert_eq!(refused(set("http://ai.example.org/v1").await), Field::AiEndpointHttp);
    assert_eq!(refused(set("ftp://ai.example.org/v1").await), Field::AiEndpoint);
    h.st.settings.update(&h.st.store, |i| i.ai.endpoints.clear()).await.unwrap();

    // Through the form: the refusal is shown at the form and nothing is added.
    let html = h.add("http://ai.example.org/v1", "", "").await;
    assert!(html.contains("Use https"), "{html}");
    let html = h.add("not a url", "", "").await;
    assert!(html.contains("Use an http or https address."), "{html}");
    let html = h.add("ftp://ai.example.org/v1", "", "").await;
    assert!(html.contains("Use an http or https address."), "{html}");
    assert!(h.ai().endpoints.is_empty());
    // Plain http on the own network (the fake listens on 127.0.0.1).
    let html = h.add(&fake.url, "", "").await;
    assert!(html.contains("Added"), "{html}");
    assert_eq!(h.ai().endpoints[0].url.as_str(), fake.url);
}

/// A name that is too long gets its own message, not the address's.
#[tokio::test]
async fn endpoint_name_too_long() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let long = "n".repeat(201);
    let html = h.add("https://ai.example.org/v1", "", &long).await;
    assert!(html.contains("Use a name of at most 200 characters"), "{html}");
    assert!(!html.contains("Use an http or https address."), "{html}");
    assert!(h.ai().endpoints.is_empty());
    let html = h.add("https://ai.example.org/v1", "", "Home\nbox").await;
    assert!(html.contains("Use a name of at most 200 characters"), "{html}");
    let r =
        h.st.settings
            .update(&h.st.store, |i| {
                i.ai.endpoints = vec![AiEndpoint { name: "x".repeat(201), ..endpoint("https://ai.example.org/v1") }]
            })
            .await;
    assert_eq!(refused(r), Field::AiEndpointName);
}

#[tokio::test]
async fn key_is_stored_never_shown() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let empty = h.page().await;
    assert!(empty.contains("type=\"password\"") && empty.contains("autocomplete=\"new-password\""), "{empty}");
    let mut seen = vec![h.add(&fake.url, KEY, "Home").await];
    let id = h.id_of(&fake.url);
    assert_eq!(h.st.store.secret(&ai_key_id(&id)).await.unwrap().as_deref(), Some(KEY));
    seen.push(h.page().await);
    assert!(seen[1].contains("Key stored"), "{}", seen[1]);
    let rows: Vec<String> =
        sqlx::query_scalar!(r#"SELECT value AS "v!" FROM setting"#).fetch_all(h.st.store.pool()).await.unwrap();
    assert!(rows.iter().all(|r| !r.contains(KEY)), "{rows:?}");
    seen.push(h.choose(&[("chat", &opt(&id, "c"))]).await);
    for html in &seen {
        assert!(!html.contains(KEY) && !html.contains("secret-1"), "{html}");
    }
    assert_eq!(fake.calls()[0].auth.as_deref(), Some("Bearer sk-secret-1"));
}

#[tokio::test]
async fn key_replace_and_remove() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&fake.url, KEY, "").await;
    let id = h.id_of(&fake.url);
    h.choose(&[("chat", &opt(&id, "c"))]).await;
    let uri = format!("/integrations/ai/endpoints/{id}/key");
    h.fragment(&uri, &form(&[("key", "sk-other-2")])).await;
    assert_eq!(h.st.store.secret(&ai_key_id(&id)).await.unwrap().as_deref(), Some("sk-other-2"));
    assert_eq!(fake.calls().last().unwrap().auth.as_deref(), Some("Bearer sk-other-2"), "the list is asked again");
    // An empty field changes nothing: it is refused at the row, and the key stays.
    let html = h.fragment(&uri, &form(&[("key", "")])).await;
    assert!(html.contains("Enter the new key. Remove key takes the key away."), "{html}");
    assert!(html.starts_with(&format!("<li id=\"ai-ep-{id}\"")), "the row only: {html}");
    assert_eq!(h.st.store.secret(&ai_key_id(&id)).await.unwrap().as_deref(), Some("sk-other-2"));
    // Remove key takes it away, with Undo.
    let html = h.fragment(&format!("{uri}/remove"), "").await;
    assert!(html.contains("No key") && html.contains("Undo"), "{html}");
    assert_eq!(h.st.store.secret(&ai_key_id(&id)).await.unwrap(), None);
    let (up, model) = upstream(&h.st, Feature::Chat).await.unwrap().expect("keyless endpoints are allowed");
    assert_eq!(model, "c");
    assert_eq!(up.base.as_str(), format!("{}/", fake.url));
    let restored = h.fragment(&restore_uri(&html), "").await;
    assert!(
        restored.contains(&format!("<li id=\"ai-ep-{id}\" class=\"oc-list__item\" hx-swap-oob=\"true\"")),
        "{restored}"
    );
    assert!(restored.contains("Key stored"), "{restored}");
    assert_eq!(h.st.store.secret(&ai_key_id(&id)).await.unwrap().as_deref(), Some("sk-other-2"));
    assert_eq!(h.post("/integrations/ai/endpoints/nope/key", "key=k").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(h.post("/integrations/ai/endpoints/nope/key/remove", "").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(h.st.store.secret(&ai_key_id("nope")).await.unwrap(), None);
}

#[tokio::test]
async fn prompt_name_and_template_required() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let p = |name: &str, template: &str| Prompt {
        kind: Default::default(),
        name: name.into(),
        title: "T".into(),
        scene: "conversation".into(),
        template: template.into(),
    };
    let add = |pr: Prompt| {
        let st = h.st.clone();
        async move { st.settings.update(&st.store, |i| i.ai.prompts.push(pr)).await }
    };
    assert_eq!(refused(add(p("", "x")).await), Field::AiPrompt);
    assert_eq!(refused(add(p("sum", "")).await), Field::AiPrompt);
    add(p("sum", "Sum up {text}")).await.unwrap();
    assert_eq!(refused(add(p("sum", "again")).await), Field::AiPrompt, "names are unique");

    // The form: refusals are shown; a name that exists is refused, Edit changes it.
    let html = h.fragment("/integrations/ai/prompts", &form(&[("title", "x"), ("template", "")])).await;
    assert!(html.contains("Enter a title and a template."), "{html}");
    let html = h
        .fragment(
            "/integrations/ai/prompts",
            &form(&[("name", "sum"), ("title", "Summary"), ("scene", ""), ("template", "Short: {text}")]),
        )
        .await;
    assert!(html.contains("exists already"), "{html}");
    assert_eq!(h.ai().prompts[0].template, "Sum up {text}", "adding never replaces");
    let html = h
        .fragment("/integrations/ai/prompts/sum", &form(&[("title", "Summary"), ("scene", ""), ("template", "")]))
        .await;
    assert!(html.contains("Enter a template"), "{html}");
    let html = h
        .fragment(
            "/integrations/ai/prompts/sum",
            &form(&[("name", "other"), ("title", "Summary"), ("scene", ""), ("template", "Short: {text}")]),
        )
        .await;
    assert!(html.contains("Saved sum."), "{html}");
    let prompts = h.ai().prompts;
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].template, "Short: {text}");
    assert_eq!(prompts[0].scene, "conversation", "scene defaults to conversation");

    let html = h.fragment("/integrations/ai/prompts/sum/remove", "").await;
    assert!(html.contains("Removed &#39;sum&#39;") && html.contains("Undo"), "{html}");
    assert!(h.ai().prompts.is_empty());
    h.fragment(&restore_uri(&html), "").await;
    assert_eq!(h.ai().prompts, prompts, "Undo brings the prompt back unchanged");

    // Undo after a prompt of the same name was saved again keeps the new one.
    let html = h.fragment("/integrations/ai/prompts/sum/remove", "").await;
    let restore = restore_uri(&html);
    h.fragment(
        "/integrations/ai/prompts",
        &form(&[("name", "sum"), ("title", "New"), ("scene", ""), ("template", "New {text}")]),
    )
    .await;
    assert_eq!(h.post("/integrations/ai/prompts/nope", "template=x").await.status(), StatusCode::NOT_FOUND);
    let html = h.fragment(&restore, "").await;
    assert!(html.contains("Already there."), "{html}");
    assert_eq!(h.ai().prompts.len(), 1);
    assert_eq!(h.ai().prompts[0].template, "New {text}");

    assert_eq!(h.post("/integrations/ai/prompts/nope/remove", "").await.status(), StatusCode::NOT_FOUND);
}

/// Two short forms instead of one: a chat suggestion (a title; the name follows from it) and the
/// answer to a tablet action (chosen from a list; the action is the name).
#[tokio::test]
async fn a_prompt_is_added_as_a_chat_suggestion_or_as_an_action_answer() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;

    let page = h.page().await;
    assert!(page.contains("Add a chat suggestion") && page.contains("Answer a tablet action"), "{page}");
    for action in ["example", "deep_read", "summary"] {
        assert!(page.contains(&format!(r#"<option value="{action}""#)), "{action} offered without being seen");
    }
    // The button sits right under the template, before the preview.
    let add = page.split("Add a chat suggestion").nth(1).unwrap();
    let (button, preview) = (add.find("<span>Add prompt</span>").unwrap(), add.find("Sent as").unwrap());
    assert!(button < preview, "the button sits under the template, the preview after it");

    let html =
        h.fragment("/integrations/ai/prompts", &form(&[("title", "Ask my week"), ("template", "Plan {text}")])).await;
    assert!(html.contains("Added ask-my-week."), "{html}");
    h.fragment("/integrations/ai/prompts", &form(&[("title", "Ask my week"), ("template", "Again")])).await;
    let html = h.fragment("/integrations/ai/prompts", &form(&[("title", ""), ("template", "x")])).await;
    assert!(html.contains("Enter a title and a template."), "{html}");

    let html = h
        .fragment("/integrations/ai/prompts", &form(&[("action", "example"), ("template", "Begin with PAPAGEI.")]))
        .await;
    assert!(html.contains("Added example."), "{html}");

    let ai = h.ai();
    let got: Vec<(&str, &str, &str)> =
        ai.prompts.iter().map(|p| (p.name.as_str(), p.title.as_str(), p.scene.as_str())).collect();
    assert_eq!(
        got,
        vec![
            ("ask-my-week", "Ask my week", "conversation"),
            ("ask-my-week-2", "Ask my week", "conversation"),
            ("example", "example", "example"),
        ],
        "a suggestion is listed in the chat; an answer is listed nowhere, only named"
    );
}

/// engram, set up from a folded entry at the bottom of the page: until then the page says nothing
/// else about it; once set up, `{notes}` and the engram prompt kinds appear. Remove has Undo.
#[tokio::test]
async fn engram_is_set_up_tested_and_removed_from_the_ai_page() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let engram = FakeAi::start();
    let url = engram.url.trim_end_matches("/v1").to_owned();

    let page = h.page().await;
    assert!(page.contains("<summary>engram</summary>"), "one folded entry");
    for absent in ["{notes}", "engram_ask", "engram_keep", "Answered by"] {
        assert!(!page.contains(absent), "{absent} shows before engram is set up");
    }

    let html =
        h.fragment("/integrations/ai/engram", &form(&[("url", "http://notes.example.org"), ("token", "et-1")])).await;
    assert!(html.contains("must use https outside the local network"), "{html}");
    let html = h.fragment("/integrations/ai/engram", &form(&[("url", &url), ("token", "")])).await;
    assert!(html.contains("Enter an API token"), "{html}");
    assert!(h.ai().engram.is_none());

    engram.script(Script::Json(serde_json::json!({"held": 3})));
    let html = h.fragment("/integrations/ai/engram", &form(&[("url", &url), ("token", "et-1")])).await;
    assert!(html.contains("engram answers."), "{html}");
    assert!(html.contains("{notes}"), "the placeholder list is swapped too: {html}");
    let calls = engram.calls();
    assert_eq!((calls[0].path.as_str(), calls[0].auth.as_deref()), ("/api/v1/status", Some("Bearer et-1")));
    assert_eq!(h.st.store.secret(ENGRAM_TOKEN).await.unwrap().as_deref(), Some("et-1"));
    let kinds = |h: &Harness| -> Vec<(String, String, PromptKind)> {
        h.ai().prompts.iter().map(|p| (p.name.clone(), p.title.clone(), p.kind)).collect()
    };
    assert_eq!(
        kinds(&h),
        vec![
            ("ask-my-notes".into(), "Ask my notes".into(), PromptKind::EngramAsk),
            ("keep-to-engram".into(), "Keep to engram".into(), PromptKind::EngramKeep),
        ],
        "the first set-up adds two chat suggestions"
    );
    assert!(html.contains("Ask my notes"), "the own list is swapped too: {html}");
    engram.script(Script::Json(serde_json::json!({"held": 3})));
    h.fragment("/integrations/ai/engram", &form(&[("url", &url), ("token", "")])).await;
    assert_eq!(h.ai().prompts.len(), 2, "a change adds nothing");
    let page = h.page().await;
    assert!(!page.contains("et-1"), "the token is never shown");
    assert!(page.contains("Answered by") && page.contains(r#"value="engram_keep""#), "kinds offered");

    engram.script(Script::Status(401));
    let html = h.fragment("/integrations/ai/engram/test", "").await;
    assert!(html.contains("engram refused the token."), "{html}");

    // A keep prompt needs no template.
    let html = h
        .fragment(
            "/integrations/ai/prompts",
            &form(&[("title", "Keep quotes"), ("template", ""), ("kind", "engram_keep")]),
        )
        .await;
    assert!(html.contains("Added keep-quotes."), "{html}");
    assert_eq!(h.ai().prompts[2].kind, PromptKind::EngramKeep);
    // A model prompt still does.
    let html = h.fragment("/integrations/ai/prompts", &form(&[("title", "Plain"), ("template", "")])).await;
    assert!(html.contains("Enter a title and a template."), "{html}");
    // Edit keeps the kind.
    h.fragment(
        "/integrations/ai/prompts/keep-quotes",
        &form(&[("title", "Keep it"), ("scene", "conversation"), ("template", "")]),
    )
    .await;
    assert_eq!((h.ai().prompts[2].title.as_str(), h.ai().prompts[2].kind), ("Keep it", PromptKind::EngramKeep));
    h.fragment("/integrations/ai/prompts", &form(&[("title", "Plain"), ("template", "Say {text}")])).await;
    let before = h.ai().prompts;

    let html = h.fragment("/integrations/ai/engram/remove", "").await;
    assert!(html.contains("Removed engram") && html.contains("Undo"), "{html}");
    assert!(h.ai().engram.is_none());
    assert!(h.st.store.secret(ENGRAM_TOKEN).await.unwrap().is_none(), "the token goes at once");
    assert_eq!(kinds(&h), vec![("plain".into(), "Plain".into(), PromptKind::Model)], "engram's prompts go with it");
    assert!(!html.contains("Ask my notes"), "the own list is swapped: {html}");
    h.fragment(&restore_uri(&html), "").await;
    assert_eq!(h.ai().prompts, before, "Undo brings them back in place");
    assert_eq!(h.ai().engram.as_ref().map(|e| e.url.as_str().trim_end_matches('/').to_owned()), Some(url));
    assert_eq!(h.st.store.secret(ENGRAM_TOKEN).await.unwrap().as_deref(), Some("et-1"));
}

#[tokio::test]
async fn userinfo_query_and_fragment_are_dropped_on_add() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let with = fake.url.replace("http://", "http://ann:pw-Secret-9@");
    let html = h.add(&format!("{with}?key=q-Secret-8#f"), "", "").await;
    assert!(html.contains("Added"), "{html}");
    assert_eq!(h.ai().endpoints[0].url.as_str(), fake.url);
    assert_eq!(fake.calls()[0].path, "/v1/models", "no query either");
    // A refused address is shown again without its user info either.
    let html = h.add("http://ann:pw-Secret-9@ai.example.org/v1", "", "").await;
    assert!(html.contains("Use https"), "{html}");
    for html in [&html, &h.page().await] {
        assert!(!html.contains("pw-Secret-9") && !html.contains("q-Secret-8") && !html.contains("ann"), "{html}");
    }
}

#[tokio::test]
async fn bad_keys_are_refused_inline() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let long = "k".repeat(4097);
    // On Add: refused before anything is saved.
    let html = h.add(&fake.url, "sk-a\nb", "").await;
    assert!(html.contains("at most 4096 characters"), "{html}");
    assert!(h.ai().endpoints.is_empty());
    h.add(&fake.url, KEY, "").await;
    let id = h.id_of(&fake.url);
    let uri = format!("/integrations/ai/endpoints/{id}/key");
    for bad in ["sk-a\nb", "sk-\u{7f}x", long.as_str()] {
        let html = h.fragment(&uri, &form(&[("key", bad)])).await;
        assert!(html.contains("at most 4096 characters"), "{html}");
        assert!(!html.contains(bad), "{html}");
        assert_eq!(h.st.store.secret(&ai_key_id(&id)).await.unwrap().as_deref(), Some(KEY), "the stored key stays");
    }
    h.fragment(&uri, &form(&[("key", &"k".repeat(4096))])).await;
    assert_eq!(h.st.store.secret(&ai_key_id(&id)).await.unwrap().map(|k| k.len()), Some(4096));
}

#[tokio::test]
async fn one_default_tablet_model() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["llama3:8b", "qwen"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let html = h.fragment("/integrations/ai/models", &form(&[("name", "Fast"), ("upstream", "")])).await;
    assert!(html.contains("Enter a name and choose a model."), "{html}");
    assert!(h.ai().tablet_models.is_empty());
    h.add(&fake.url, "", "").await;
    let id = h.id_of(&fake.url);
    h.fragment("/integrations/ai/models", &form(&[("name", "Fast"), ("upstream", &opt(&id, "llama3:8b"))])).await;
    h.fragment("/integrations/ai/models", &form(&[("name", "Smart"), ("upstream", &opt(&id, "qwen"))])).await;
    assert_eq!(h.ai().tablet_models[0].upstream, ModelRef::new(&id, "llama3:8b"));
    let models = h.ai().tablet_models;
    assert_eq!(models.len(), 2);
    assert!(models.iter().all(|m| m.id.len() == 8 && m.id.bytes().all(|b| b.is_ascii_hexdigit())), "{models:?}");
    let (a, b) = (models[0].id.clone(), models[1].id.clone());
    h.fragment(&format!("/integrations/ai/models/{a}/default"), "").await;
    let d = |id: &str| h.ai().tablet_models.iter().find(|m| m.id == id).unwrap().default;
    assert!(d(&a) && !d(&b));
    h.fragment(&format!("/integrations/ai/models/{b}/default"), "").await;
    assert!(!d(&a) && d(&b));

    // A model on an endpoint that does not exist is refused at the form.
    let html =
        h.fragment("/integrations/ai/models", &form(&[("name", "Ghost"), ("upstream", &opt("nope", "x"))])).await;
    assert!(html.contains("Choose a model from the list."), "{html}");
    assert_eq!(h.ai().tablet_models.len(), 2);

    // Two defaults are refused by validation.
    let r =
        h.st.settings
            .update(&h.st.store, |i| i.ai.tablet_models.iter_mut().for_each(|m: &mut TabletModel| m.default = true))
            .await;
    assert_eq!(refused(r), Field::AiModel);

    // Remove, then Undo puts it back where it was.
    let html = h.fragment(&format!("/integrations/ai/models/{a}/remove"), "").await;
    assert!(html.contains("Removed &#39;Fast&#39;") && html.contains("Undo"), "{html}");
    assert_eq!(h.ai().tablet_models.len(), 1);
    let restore = restore_uri(&html);
    h.fragment(&restore, "").await;
    assert_eq!(h.ai().tablet_models.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["Fast", "Smart"]);
    // A second Undo is too late.
    assert!(h.fragment(&restore, "").await.contains("Undo is no longer possible"));

    // Undo after the same model came back in the window changes nothing and says so.
    let html = h.fragment(&format!("/integrations/ai/models/{a}/remove"), "").await;
    let restore = restore_uri(&html);
    let back = h.ai().tablet_models.clone();
    h.st.settings
        .update(&h.st.store, |i| {
            i.ai.tablet_models.push(TabletModel {
                id: a.clone(),
                name: "Fast".into(),
                upstream: ModelRef::new(&id, "x"),
                default: false,
            })
        })
        .await
        .unwrap();
    let html = h.fragment(&restore, "").await;
    assert!(html.contains("Already there."), "{html}");
    assert_eq!(h.ai().tablet_models.len(), back.len() + 1);
    assert_eq!(h.post("/integrations/ai/models/nope/default", "").await.status(), StatusCode::NOT_FOUND);
}

/// Undo of a tablet model whose endpoint was removed meanwhile is a notice on the page.
#[tokio::test]
async fn restore_model_without_its_endpoint() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["big"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&fake.url, "", "").await;
    let id = h.id_of(&fake.url);
    h.fragment("/integrations/ai/models", &form(&[("name", "Big"), ("upstream", &opt(&id, "big"))])).await;
    let t = h.ai().tablet_models[0].id.clone();
    let html = h.fragment(&format!("/integrations/ai/models/{t}/remove"), "").await;
    let restore = restore_uri(&html);
    let html = h.fragment(&format!("/integrations/ai/endpoints/{id}/remove"), "").await;
    assert!(html.contains("Removed"), "{html}");
    let html = h.fragment(&restore, "").await;
    assert!(html.contains("Its endpoint was removed. Add the model again."), "{html}");
    assert!(h.ai().tablet_models.is_empty());
}

#[tokio::test]
async fn add_endpoint_enumerates_models() {
    let one = FakeAi::start();
    one.serve_models(Script::Models(vec!["c", "v"]));
    let two = FakeAi::start();
    two.serve_models(Script::Models(vec!["big"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let html = h.add(&one.url, "sk-one", "One").await;
    assert!(html.contains("2 models"), "{html}");
    let html = h.add(&two.url, "sk-two", "").await;
    assert!(html.contains("1 model"), "{html}");
    assert_eq!(one.calls()[0].path, "/v1/models");
    assert_eq!(one.calls()[0].auth.as_deref(), Some("Bearer sk-one"));
    assert_eq!(two.calls()[0].auth.as_deref(), Some("Bearer sk-two"));
    let ai = h.ai();
    assert_eq!(ai.endpoints.len(), 2);
    assert_eq!(ai.endpoints[0].name, "One");
    assert!(ai.endpoints.iter().all(|e| e.id.len() == 8), "{:?}", ai.endpoints);
    assert_ne!(ai.endpoints[0].id, ai.endpoints[1].id);
    let page = h.page().await;
    // An endpoint without a name is shown by its host.
    let host = two.url.trim_start_matches("http://").split('/').next().unwrap().replace(':', "&#58;");
    assert!(page.contains("<optgroup label=\"One\">"), "{page}");
    assert!(page.contains(&format!("<optgroup label=\"{host}\">")), "{page}");
    // With two endpoints each option names its endpoint too.
    for m in ["c · One", "v · One", &format!("big · {host}")] {
        assert!(page.contains(&format!(">{m}</option>")), "{m}: {page}");
    }
}

/// The desktop menu shows no group headings: with more than one endpoint every model, offered or
/// not, in the selects and in the tablet model table, carries its endpoint's label; with one it
/// does not.
#[tokio::test]
async fn option_text_names_endpoint_only_with_two() {
    let home = FakeAi::start();
    home.serve_models(Script::Models(vec!["gpt-4o"]));
    let work = FakeAi::start();
    work.serve_models(Script::Models(vec!["gpt-4o"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&home.url, "", "Home").await;
    let id = h.id_of(&home.url);
    h.choose(&[("chat", &opt(&id, "old"))]).await;
    h.fragment("/integrations/ai/models", &form(&[("name", "Fast"), ("upstream", &opt(&id, "gpt-4o"))])).await;
    let page = h.page().await;
    assert!(page.contains(">gpt-4o</option>") && page.contains(" selected>old (not offered now)</option>"), "{page}");
    assert!(page.contains("<span class=\"oc-mono\">gpt-4o</span>"), "{page}");
    assert!(!page.contains("· Home"), "{page}");

    h.add(&work.url, "", "Work").await;
    let page = h.page().await;
    for t in ["gpt-4o · Home", "gpt-4o · Work"] {
        assert!(page.contains(&format!(">{t}</option>")), "{t}: {page}");
    }
    assert!(page.contains(" selected>old (not offered now) · Home</option>"), "{page}");
    assert!(page.contains("<span class=\"oc-mono\">gpt-4o · Home</span>"), "the tablet model list: {page}");
}

/// Decodes the character references the page writes in attribute values.
fn unescape(s: &str) -> String {
    s.replace("&#10;", "\n")
        .replace("&#58;", ":")
        .replace("&#39;", "'")
        .replace("&#34;", "\"")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// An option `value` taken from the rendered page, posted back as the browser would, is saved.
#[tokio::test]
async fn rendered_option_value_round_trips() {
    let home = FakeAi::start();
    home.serve_models(Script::Models(vec!["c"]));
    let work = FakeAi::start();
    work.serve_models(Script::Models(vec!["llama3:8b"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&home.url, "", "Home").await;
    h.add(&work.url, "", "Work").await;
    let page = h.page().await;
    let chat = page.split("name=\"chat\"").nth(1).unwrap();
    let chat = &chat[..chat.find("</select>").unwrap()];
    let option = chat
        .split("<option value=\"")
        .find(|o| o.contains(">llama3&#58;8b · Work</option>") || o.contains(">llama3:8b · Work</option>"));
    let option = option.unwrap_or_else(|| panic!("{chat}"));
    let value = unescape(&option[..option.find('"').unwrap()]);
    // Browsers send the line break as CRLF.
    let html = h.choose(&[("chat", &value.replace('\n', "\r\n"))]).await;
    assert!(html.contains("Saved"), "{html}");
    assert_eq!(h.ai().models.chat, Some(ModelRef::new(h.id_of(&work.url), "llama3:8b")));
}

#[tokio::test]
async fn feature_model_select_roundtrip() {
    let one = FakeAi::start();
    one.serve_models(Script::Models(vec!["c", "v"]));
    let two = FakeAi::start();
    two.serve_models(Script::Models(vec!["w"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&one.url, "", "One").await;
    h.add(&two.url, "", "Two").await;
    let (a, b) = (h.id_of(&one.url), h.id_of(&two.url));
    // Browsers send a line break in a form value as CRLF.
    let html =
        h.choose(&[("chat", &opt(&a, "c")), ("vision", &format!("{a}\r\nv")), ("transcription", &opt(&b, "w"))]).await;
    assert!(html.contains("Saved"), "{html}");
    let m = h.ai().models;
    assert_eq!(m.chat, Some(ModelRef::new(&a, "c")));
    assert_eq!(m.vision, Some(ModelRef::new(&a, "v")));
    assert_eq!(m.transcription, Some(ModelRef::new(&b, "w")));
    assert_eq!((m.translation, m.summary, m.minutes), (None, None, None));
    assert_eq!(upstream(&h.st, Feature::Translation).await.unwrap().unwrap().1, "c", "falls back to Chat");
    let page = h.page().await;
    for (sel, model) in [("chat", "c · One"), ("vision", "v · One"), ("transcription", "w · Two")] {
        let s = page.split(&format!("name=\"{sel}\"")).nth(1).unwrap();
        let s = &s[..s.find("</select>").unwrap()];
        assert!(s.contains(&format!(" selected>{model}</option>")), "{sel}: {s}");
    }
    assert!(page.contains(">Same as Chat</option>") && page.contains(">Same as Images</option>"), "{page}");
    // Choosing nothing turns a feature off.
    h.choose(&[("chat", &opt(&a, "c"))]).await;
    assert_eq!(h.ai().models.vision, None);
    // A value without a line break, or naming no endpoint, is refused and changes nothing.
    let html = h.choose(&[("chat", "c")]).await;
    assert!(html.contains("Choose a model from the list."), "{html}");
    let html = h.choose(&[("chat", &opt("nope", "c"))]).await;
    assert!(html.contains("Choose a model from the list."), "{html}");
    assert_eq!(h.ai().models.chat, Some(ModelRef::new(&a, "c")));
}

#[tokio::test]
async fn unreported_model_stays_selected() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&fake.url, "", "").await;
    let id = h.id_of(&fake.url);
    h.choose(&[("chat", &opt(&id, "gone"))]).await;
    h.fragment("/integrations/ai/models", &form(&[("name", "Old"), ("upstream", &opt(&id, "old"))])).await;
    let page = h.page().await;
    assert!(page.contains(" selected>gone (not offered now)</option>"), "{page}");
    assert!(page.contains(">c</option>"), "{page}");
    assert!(page.contains("old (not offered now)"), "the tablet model's row says so too: {page}");
}

#[tokio::test]
async fn models_error_shown_but_saved() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Status(401));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let logs = support::logs::capture();
    let html = h.add(&fake.url, KEY, "Home").await;
    assert!(html.contains("Added"), "{html}");
    assert!(html.contains("The AI endpoint refused the API key."), "{html}");
    assert!(!html.contains(KEY), "{html}");
    assert!(!logs.text().contains(KEY), "{}", logs.text());
    let id = h.id_of(&fake.url);
    assert_eq!(h.st.store.secret(&ai_key_id(&id)).await.unwrap().as_deref(), Some(KEY));
    assert!(matches!(h.st.ai.catalog.health(&id), Some(Health::Failing { .. })));
    let page = h.page().await;
    assert!(page.contains("Failing") && page.contains("refused the API key") && !page.contains(KEY), "{page}");

    // Refresh asks again; the endpoint now answers.
    fake.serve_models(Script::Models(vec!["c"]));
    let html = h.fragment(&format!("/integrations/ai/endpoints/{id}/refresh"), "").await;
    assert!(html.contains("Working") && html.contains("1 model"), "{html}");
    assert_eq!(h.st.ai.catalog.health(&id), Some(Health::Working { at: NOW }));
    assert_eq!(h.post("/integrations/ai/endpoints/nope/refresh", "").await.status(), StatusCode::NOT_FOUND);
}

/// The list is asked for when the page opens and it is older than 5 minutes, and on Refresh.
#[tokio::test]
async fn model_list_cached_five_minutes() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&fake.url, "", "").await;
    assert_eq!(fake.model_calls(), 1);
    h.page().await;
    h.now.store(NOW + 299, Ordering::SeqCst);
    h.page().await;
    assert_eq!(fake.model_calls(), 1);
    h.now.store(NOW + 300, Ordering::SeqCst);
    h.page().await;
    assert_eq!(fake.model_calls(), 2);
    let id = h.id_of(&fake.url);
    h.fragment(&format!("/integrations/ai/endpoints/{id}/refresh"), "").await;
    assert_eq!(fake.model_calls(), 3);
}

#[tokio::test]
async fn remove_endpoint_in_use_refused() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&fake.url, KEY, "").await;
    let id = h.id_of(&fake.url);
    h.choose(&[("chat", &opt(&id, "c"))]).await;
    h.fragment("/integrations/ai/models", &form(&[("name", "Big"), ("upstream", &opt(&id, "c"))])).await;
    let html = h.fragment(&format!("/integrations/ai/endpoints/{id}/remove"), "").await;
    assert!(
        html.contains("This endpoint is used by: Chat, tablet model &#39;Big&#39;. Choose other models first."),
        "{html}"
    );
    assert!(!html.contains("Undo"), "{html}");
    assert_eq!(h.ai().endpoints.len(), 1);
    assert_eq!(h.st.store.secret(&ai_key_id(&id)).await.unwrap().as_deref(), Some(KEY));
    assert_eq!(h.post("/integrations/ai/endpoints/nope/remove", "").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn remove_endpoint_undo() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let first = FakeAi::start();
    first.serve_models(Script::Models(vec!["x"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&first.url, "", "First").await;
    h.add(&fake.url, KEY, "Home").await;
    let before = h.ai().endpoints;
    let id = h.id_of(&fake.url);
    let html = h.fragment(&format!("/integrations/ai/endpoints/{id}/remove"), "").await;
    assert!(html.contains("Removed &#39;Home&#39;") && html.contains("Undo"), "{html}");
    assert_eq!(h.ai().endpoints.len(), 1);
    assert_eq!(h.st.store.secret(&ai_key_id(&id)).await.unwrap(), None, "the key goes with it");
    let restore = restore_uri(&html);
    let html = h.fragment(&restore, "").await;
    assert!(!html.contains("Undo is no longer possible"), "{html}");
    assert_eq!(h.ai().endpoints, before, "back where it was, same id");
    assert_eq!(h.st.store.secret(&ai_key_id(&id)).await.unwrap().as_deref(), Some(KEY), "and its key");
    assert!(h.fragment(&restore, "").await.contains("Undo is no longer possible"));
    // Removing the last endpoint answers the whole Endpoints part, which then says what to do.
    h.fragment(&format!("/integrations/ai/endpoints/{id}/remove"), "").await;
    let res = h.post(&format!("/integrations/ai/endpoints/{}/remove", h.id_of(&first.url)), "").await;
    assert_eq!(res.headers()["hx-retarget"], "#ai-endpoints");
    let html = text(res).await;
    assert!(html.contains("No endpoint yet. Add one below.") && html.contains("Add an endpoint first."), "{html}");
}

#[tokio::test]
async fn chat_uses_selected_endpoint() {
    let one = FakeAi::start();
    one.serve_models(Script::Models(vec!["c"]));
    let two = FakeAi::start();
    two.serve_models(Script::Models(vec!["big"]));
    two.script(Script::Json(serde_json::json!({
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
    })));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&one.url, "sk-one", "One").await;
    h.add(&two.url, "sk-two", "Two").await;
    h.choose(&[("chat", &opt(&h.id_of(&two.url), "big")), ("vision", &opt(&h.id_of(&one.url), "c"))]).await;
    let (up, model) = upstream(&h.st, Feature::Chat).await.unwrap().unwrap();
    assert_eq!(model, "big");
    let req = ChatRequest {
        model,
        messages: vec![Message { role: Role::User, content: Content::Text("q".into()) }],
        max_tokens: None,
    };
    h.st.ai.client.chat(&up, &req).await.unwrap();
    let chat: Vec<_> = two.calls().into_iter().filter(|c| c.path == "/v1/chat/completions").collect();
    assert_eq!(chat.len(), 1);
    assert_eq!(chat[0].auth.as_deref(), Some("Bearer sk-two"));
    assert_eq!(chat[0].body["model"], "big");
    assert!(one.calls().iter().all(|c| c.path.ends_with("/models")), "{:?}", one.calls());
}

#[tokio::test]
async fn page_has_no_free_text_model_field() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&fake.url, "", "").await;
    let page = h.page().await;
    for n in ["chat", "vision", "translation", "summary", "minutes", "transcription", "upstream"] {
        assert!(!inputs(&page).iter().any(|t| t.contains(&format!("name=\"{n}\""))), "{n} is an input: {page}");
        assert!(page.contains(&format!("<select class=\"oc-input\" id=\"sel-{n}\" name=\"{n}\"")), "{n}: {page}");
    }
}

#[tokio::test]
async fn nothing_calls_out_unconfigured() {
    let fake = FakeAi::start();
    fake.script(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.page().await;
    assert_eq!(h.post("/integrations/ai/endpoints/x/refresh", "").await.status(), StatusCode::NOT_FOUND);
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn edit_applies_without_restart() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c", "c2"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&fake.url, "", "").await;
    let id = h.id_of(&fake.url);
    h.choose(&[("chat", &opt(&id, "c"))]).await;
    assert_eq!(upstream(&h.st, Feature::Chat).await.unwrap().unwrap().1, "c");
    h.choose(&[("chat", &opt(&id, "c2"))]).await;
    assert_eq!(upstream(&h.st, Feature::Chat).await.unwrap().unwrap().1, "c2");
    assert_eq!(upstream(&h.st, Feature::Translation).await.unwrap().unwrap().1, "c2");
    assert!(upstream(&h.st, Feature::Vision).await.unwrap().is_none());
}

#[tokio::test]
async fn ai_page_passes_oc_check() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c", "llama3:8b"]));
    let dir = tempfile::tempdir().unwrap();
    let mut h = harness(dir.path(), true).await;
    h.add(&fake.url, "", "").await;
    let id = h.id_of(&fake.url);
    h.choose(&[("chat", &opt(&id, "c"))]).await;
    h.fragment("/integrations/ai/models", &form(&[("name", "Fast"), ("upstream", &opt(&id, "llama3:8b"))])).await;
    h.fragment(
        "/integrations/ai/prompts",
        &form(&[("name", "sum"), ("title", "Summary"), ("scene", "conversation"), ("template", "{book}: {text}")]),
    )
    .await;
    let html = h.page().await;
    assert!(html.contains("oc-app--everyday"), "{html}");
    assert!(html.contains("href=\"/integrations\" aria-current=\"page\""), "under the Integrations tab");
    assert_eq!(html.matches("{author} {book} {text} {lang} {words}").count(), 1, "placeholders listed once: {html}");
    // Owner-entered addresses are data, not links.
    assert!(html.contains("127.0.0.1") && !html.contains("http://127.0.0.1"), "{html}");
    let integ = text(h.send(h.req(Method::GET, "/integrations").body(Body::empty()).unwrap()).await).await;
    assert!(integ.contains("href=\"/integrations/ai\""), "linked from Integrations");

    h.cookie.clear();
    let res = h
        .send(h.req(Method::GET, "/integrations/ai").header(header::ACCEPT, "text/html").body(Body::empty()).unwrap())
        .await;
    assert!(res.status().is_redirection(), "{}", res.status());
    assert!(res.headers()[header::LOCATION].to_str().unwrap().starts_with("/auth/sign-in"));
    let before = h.ai();
    for uri in [
        "/integrations/ai",
        "/integrations/ai/endpoints",
        format!("/integrations/ai/endpoints/{id}/key").as_str(),
        format!("/integrations/ai/endpoints/{id}/key/remove").as_str(),
        format!("/integrations/ai/endpoints/{id}/refresh").as_str(),
        format!("/integrations/ai/endpoints/{id}/remove").as_str(),
        "/integrations/ai/models",
        "/integrations/ai/models/x/remove",
        "/integrations/ai/models/x/default",
        "/integrations/ai/prompts",
        "/integrations/ai/prompts/x/remove",
        "/integrations/ai/prompts/x",
        "/integrations/ai/prompts/preview",
        "/integrations/ai/builtin/reading",
        "/integrations/ai/builtin/reading/reset",
        "/integrations/ai/restore/x",
    ] {
        let res = h.post(uri, "url=https%3A%2F%2Fevil.example%2Fv1&key=k&name=n&upstream=u&template=t").await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{uri}");
    }
    assert_eq!(h.ai(), before);
    assert!(h.st.store.secret(&ai_key_id(&id)).await.unwrap().is_none());
}

/// Each form answers its own part of the page, never the whole page: unsaved edits elsewhere stay.
#[tokio::test]
async fn every_action_answers_only_its_own_part() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c", "d"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let page = h.page().await;
    assert!(!page.contains("hx-target=\"#ai-settings\""), "{page}");
    let added = h.add(&fake.url, "", "").await;
    let id = h.id_of(&fake.url);
    // Adding an endpoint answers the Endpoints part and the dropdowns its models feed.
    assert!(added.contains("id=\"ai-endpoints-head\"") && added.contains("innerHTML:#ai-features"), "{added}");
    assert!(!added.contains("ai-prompt-add") && !added.contains("id=\"ai-settings\""), "{added}");
    let only = |html: &str, wanted: &str, not: &[&str]| {
        assert!(html.contains(wanted), "{wanted}: {html}");
        assert!(!html.contains("id=\"ai-settings\""), "{html}");
        for n in not {
            assert!(!html.contains(n), "{n} in {html}");
        }
    };
    let ep = format!("id=\"ai-ep-{id}\"");
    let features = h.choose(&[("chat", &opt(&id, "c"))]).await;
    only(&features, "id=\"ai-features-head\"", &[&ep, "ai-own-list", "ai-prompt-add"]);
    // The model list did not change: Refresh answers the row only.
    let refreshed = h.fragment(&format!("/integrations/ai/endpoints/{id}/refresh"), "").await;
    only(&refreshed, &ep, &["ai-features", "ai-models", "ai-prompt"]);
    let model = h.fragment("/integrations/ai/models", &form(&[("name", "Fast"), ("upstream", &opt(&id, "d"))])).await;
    only(&model, "id=\"ai-models-list\"", &[&ep, "ai-features-head", "ai-prompt-add"]);
    let tid = h.ai().tablet_models[0].id.clone();
    let def = h.fragment(&format!("/integrations/ai/models/{tid}/remove"), "").await;
    only(&def, "id=\"ai-models-list\"", &["ai-model-name", &ep, "ai-features-head"]);
    let added = h
        .fragment("/integrations/ai/prompts", &form(&[("name", "sum"), ("scene", "conversation"), ("template", "x")]))
        .await;
    only(&added, "innerHTML:#ai-own-list", &[&ep, "ai-features-head", "ai-b-reading"]);
    let edited = h.fragment("/integrations/ai/prompts/sum", &form(&[("template", "y")])).await;
    assert!(edited.starts_with("<li class=\"oc-list__item\">"), "the row first: {edited}");
    only(&edited, "innerHTML:#ai-seen-table", &["ai-prompt-add", "innerHTML:#ai-own-list", &ep]);
    let builtin = h.fragment("/integrations/ai/builtin/reading", &form(&[("template", "Be brief.")])).await;
    assert!(builtin.starts_with("<li id=\"ai-b-reading\""), "{builtin}");
    only(&builtin, "Saved Reading.", &["ai-prompt-add", "ai-b-asking", &ep]);
    // The last own prompt went: the answer goes into the list, which says so; the Undo puts it
    // back out of band.
    let res = h.post("/integrations/ai/prompts/sum/remove", "").await;
    assert_eq!(
        (&res.headers()["hx-retarget"], &res.headers()["hx-reswap"]),
        (&"#ai-own-list".parse().unwrap(), &"innerHTML".parse().unwrap())
    );
    let removed = text(res).await;
    only(&removed, "None yet. Every request uses a built-in prompt.", &["ai-prompt-add", &ep]);
    let back = h.fragment(&restore_uri(&removed), "").await;
    only(&back, "innerHTML:#ai-own-list", &["ai-prompt-add", &ep]);
    assert!(back.contains("sum"), "{back}");
}

/// The tablet's chat answers only while a chat model is set; until then the tablet models say so
/// and cannot be added.
#[tokio::test]
async fn tablet_models_wait_for_a_chat_model() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&fake.url, "", "").await;
    let id = h.id_of(&fake.url);
    let page = h.page().await;
    assert!(page.contains("The chat model is Off"), "{page}");
    assert!(page.contains("<fieldset class=\"lb-plain\" disabled>"), "{page}");
    // Choosing a chat model brings the tablet models along: the warning goes, the form opens.
    let on = h.choose(&[("chat", &opt(&id, "c"))]).await;
    assert!(on.contains("innerHTML:#ai-models") && !on.contains("The chat model is Off"), "{on}");
    assert!(on.contains("<fieldset class=\"lb-plain\">"), "{on}");
    // Saving again without a change leaves them alone.
    let same = h.choose(&[("chat", &opt(&id, "c"))]).await;
    assert!(!same.contains("ai-models"), "{same}");
    let off = h.choose(&[]).await;
    assert!(off.contains("The chat model is Off"), "{off}");
}

/// The Integrations overview says what is missing instead of "Working" while no feature has a model.
#[tokio::test]
async fn overview_asks_for_a_model() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let overview = || async {
        let r = h.req(Method::GET, "/integrations").header(header::ACCEPT, "text/html").body(Body::empty()).unwrap();
        text(h.send(r).await).await
    };
    h.add(&fake.url, "", "").await;
    let id = h.id_of(&fake.url);
    assert!(overview().await.contains("Needs a model"));
    h.choose(&[("vision", &opt(&id, "c"))]).await;
    let html = overview().await;
    assert!(html.contains("Working") && !html.contains("Needs a model"), "{html}");
}

/// Adding an endpoint and changing a key wait on the endpoint: the form disables its buttons and
/// says what it waits for.
#[tokio::test]
async fn forms_that_wait_on_the_endpoint_say_so() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&fake.url, KEY, "").await;
    let page = h.page().await;
    for action in ["/integrations/ai/endpoints\"", "/key\""] {
        let form = page.split("<form").find(|f| f.contains(action)).unwrap_or_else(|| panic!("{action}: {page}"));
        let tag = &form[..form.find('>').unwrap()];
        assert!(
            tag.contains("hx-disabled-elt=\"find button\"") && tag.contains("hx-indicator=\"find .lb-busy\""),
            "{tag}"
        );
        assert!(form.contains("<span class=\"lb-busy oc-secondary\" role=\"status\">Checking the endpoint…</span>"));
    }
}

/// The job list: what runs, what waits and behind which job, what failed and why.
#[tokio::test]
async fn job_list_shows_the_one_lane() {
    use libreboox::ai::jobs::JobKind;
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let page = h.page().await;
    assert!(page.contains("No jobs. The tablet starts them."), "{page}");
    assert!(page.contains("hx-get=\"/integrations/ai/jobs\" hx-trigger=\"every 30s\""), "{page}");
    let store = &h.st.store;
    let set = |id: String, sql: &'static str| async move {
        sqlx::query(sql).bind(&id).execute(store.pool()).await.unwrap();
    };
    let failed = store.ai_job_create(JobKind::Asr, &serde_json::json!({})).await.unwrap();
    set(
        failed,
        "UPDATE ai_job SET status = 'failed', error = 'The AI endpoint is rate-limiting; try again later.', \
         error_kind = 'upstream', started_at = 1800000000, finished_at = 1800000060 WHERE id = ?",
    )
    .await;
    h.now.store(NOW + 120, Ordering::SeqCst);
    let running = store.ai_job_create(JobKind::BookParse, &serde_json::json!({"name": "Emma"})).await.unwrap();
    set(running, "UPDATE ai_job SET status = 'running', started_at = 1800000120 WHERE id = ?").await;
    h.now.store(NOW + 180, Ordering::SeqCst);
    store.ai_job_create(JobKind::Minutes, &serde_json::json!({})).await.unwrap();
    h.now.store(NOW + 240, Ordering::SeqCst);
    store.ai_job_create(JobKind::Minutes, &serde_json::json!({})).await.unwrap();

    let r = h.req(Method::GET, "/integrations/ai/jobs").header("hx-request", "true").body(Body::empty()).unwrap();
    let html = text(h.send(r).await).await;
    assert!(oc_check::check_html_for(&html, ORIGIN).is_empty(), "{html}");
    assert!(html.contains("hx-trigger=\"every 3s\""), "polls while a job waits: {html}");
    assert!(html.contains("Book summary &#39;Emma&#39;") && html.contains("Running"), "{html}");
    assert!(html.contains("Waiting behind Book summary &#39;Emma&#39;, started 2027-01-15 08&#58;02 UTC."), "{html}");
    assert!(
        html.contains("Waiting behind Book summary &#39;Emma&#39;, started 2027-01-15 08&#58;02 UTC and 1 more."),
        "{html}"
    );
    assert!(html.contains("Failed") && html.contains("The AI endpoint is rate-limiting; try again later."), "{html}");
    assert!(html.contains("2027-01-15 08:01 UTC"), "finished: {html}");
}

/// Makes the database look as 2026.12.6 left it: `AppState::open` has loaded the settings already,
/// which records that the old key was looked for.
async fn as_2026_12_6(st: &AppState) {
    sqlx::query("DELETE FROM setting WHERE key = 'ai_legacy_key_checked'").execute(st.store.pool()).await.unwrap();
}

/// 2026.12.6 stored one `endpoint`, model names as strings and the key as `ai:api-key`.
#[tokio::test]
async fn ai_v1_settings_migrate() {
    let fake = FakeAi::start();
    fake.script(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), false).await;
    as_2026_12_6(&h.st).await;
    let old = serde_json::json!({
        "endpoint": fake.url,
        "models": {"chat": "c", "vision": "v", "translation": "", "summary": "s", "minutes": "", "transcription": ""},
        "tablet_models": [{"id": "0a1b2c3d", "name": "Big", "upstream": "big-model", "default": true}],
        "prompts": [{"name": "sum", "title": "Summary", "scene": "conversation", "template": "{text}"}],
        "capture_until": null,
    })
    .to_string();
    sqlx::query("INSERT INTO setting (key, value, updated_at) VALUES ('ai', ?, 1)")
        .bind(&old)
        .execute(h.st.store.pool())
        .await
        .unwrap();
    h.st.store.set_secret(AI_KEY, KEY).await.unwrap();

    let mut st = h.st.clone();
    st.settings = libreboox::settings::Settings::load(&st.store).await.unwrap();
    assert!(st.settings.unreadable().is_empty());
    let ai = st.settings.current().ai.clone();
    assert_eq!(ai.endpoints.len(), 1);
    assert_eq!((ai.endpoints[0].id.as_str(), ai.endpoints[0].name.as_str()), (DEFAULT_ENDPOINT, ""));
    assert_eq!(ai.endpoints[0].url.as_str(), fake.url.as_str());
    assert_eq!(ai.models.chat, mref("c"));
    assert_eq!(ai.models.vision, mref("v"));
    assert_eq!(ai.models.summary, mref("s"));
    assert_eq!((ai.models.translation.clone(), ai.models.minutes.clone()), (None, None), "empty is not set");
    assert_eq!(ai.tablet_models[0].upstream, ModelRef::new(DEFAULT_ENDPOINT, "big-model"));
    assert_eq!(ai.prompts.len(), 1);
    assert_eq!(st.store.secret(&key_id()).await.unwrap().as_deref(), Some(KEY));
    assert_eq!(st.store.secret(AI_KEY).await.unwrap().as_deref(), Some(KEY), "the old row stays");

    // The same endpoint, key and model as before.
    let (up, model) = upstream(&st, Feature::Chat).await.unwrap().unwrap();
    assert_eq!(model, "c");
    assert_eq!(up.base.as_str(), format!("{}/", fake.url.trim_end_matches('/')));
    st.ai.client.models(&up).await.unwrap();
    assert_eq!(fake.calls()[0].auth.as_deref(), Some("Bearer sk-secret-1"));
    assert_eq!(upstream(&st, Feature::Translation).await.unwrap().unwrap().1, "c");
    assert_eq!(upstream(&st, Feature::Minutes).await.unwrap().unwrap().1, "v");

    // V2 is written back once; a key replaced later is not copied over again.
    let row: String =
        sqlx::query_scalar("SELECT value FROM setting WHERE key = 'ai'").fetch_one(st.store.pool()).await.unwrap();
    assert!(row.contains("\"endpoints\""), "{row}");
    st.store.set_secret(&key_id(), "sk-new").await.unwrap();
    let again = libreboox::settings::Settings::load(&st.store).await.unwrap();
    assert_eq!(again.current().ai, ai);
    assert_eq!(st.store.secret(&key_id()).await.unwrap().as_deref(), Some("sk-new"));
}

/// A 2026.12.6 row without an endpoint: its model names served nothing and are dropped.
#[tokio::test]
async fn ai_v1_without_endpoint_migrates_to_none() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), false).await;
    as_2026_12_6(&h.st).await;
    let old = r#"{"endpoint":null,"models":{"chat":"c"},"tablet_models":[],"prompts":[],"capture_until":5}"#;
    sqlx::query("INSERT INTO setting (key, value, updated_at) VALUES ('ai', ?, 1)")
        .bind(old)
        .execute(h.st.store.pool())
        .await
        .unwrap();
    h.st.store.set_secret(AI_KEY, KEY).await.unwrap();
    let s = libreboox::settings::Settings::load(&h.st.store).await.unwrap();
    let ai = s.current().ai.clone();
    assert!(ai.endpoints.is_empty() && ai.models == FeatureModels::default());
    assert_eq!(ai.capture_until, Some(5));
    // 2026.12.6 kept the key without an address too: it is copied, for the endpoint saved later.
    assert_eq!(h.st.store.secret(&key_id()).await.unwrap().as_deref(), Some(KEY));
}

/// A key saved in 2026.12.6 before any AI setting was saved: no `ai` row, the key is still copied
/// (once; an existing copy is never overwritten).
#[tokio::test]
async fn legacy_key_without_ai_row_is_copied() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), false).await;
    as_2026_12_6(&h.st).await;
    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM setting WHERE key = 'ai'").fetch_one(h.st.store.pool()).await.unwrap();
    assert_eq!(rows, 0);
    h.st.store.set_secret(AI_KEY, KEY).await.unwrap();
    libreboox::settings::Settings::load(&h.st.store).await.unwrap();
    assert_eq!(h.st.store.secret(&key_id()).await.unwrap().as_deref(), Some(KEY));
    h.st.store.set_secret(&key_id(), "sk-new").await.unwrap();
    libreboox::settings::Settings::load(&h.st.store).await.unwrap();
    assert_eq!(h.st.store.secret(&key_id()).await.unwrap().as_deref(), Some("sk-new"));
    assert_eq!(h.st.store.secret(AI_KEY).await.unwrap().as_deref(), Some(KEY), "the old row stays");
}

/// The copy runs once per install: a key the owner removed later does not come back.
#[tokio::test]
async fn removed_key_stays_removed() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), false).await;
    as_2026_12_6(&h.st).await;
    h.st.store.set_secret(AI_KEY, KEY).await.unwrap();
    libreboox::settings::Settings::load(&h.st.store).await.unwrap();
    assert_eq!(h.st.store.secret(&key_id()).await.unwrap().as_deref(), Some(KEY));
    h.st.store.delete_secret(&key_id()).await.unwrap();
    libreboox::settings::Settings::load(&h.st.store).await.unwrap();
    assert_eq!(h.st.store.secret(&key_id()).await.unwrap(), None);
    assert_eq!(h.st.store.secret(AI_KEY).await.unwrap().as_deref(), Some(KEY), "the old row stays");
}

#[tokio::test]
async fn ai_endpoint_in_use_refused() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let other = AiEndpoint { id: "e2".into(), name: "Other".into(), url: "https://two.example/v1".parse().unwrap() };
    h.st.settings
        .update(&h.st.store, |i| {
            i.ai.endpoints = vec![endpoint("https://ai.example.org/v1"), other.clone()];
            i.ai.models.chat = mref("c");
            i.ai.models.minutes = Some(ModelRef::new("e2", "m"));
            i.ai.tablet_models.push(TabletModel {
                id: "0a1b2c3d".into(),
                name: "Big".into(),
                upstream: ModelRef::new("e2", "big"),
                default: true,
            });
        })
        .await
        .unwrap();
    // Removing a used endpoint is refused and names every use.
    let r = h.st.settings.update(&h.st.store, |i| i.ai.endpoints.retain(|e| e.id != "e2")).await;
    match r {
        Err(Error::Invalid { field: Field::AiEndpointInUse, msg }) => {
            assert_eq!(
                msg,
                "This endpoint is used by: Meeting minutes, tablet model 'Big'. Choose other models first."
            );
        }
        other => panic!("expected AiEndpointInUse, got {other:?}"),
    }
    assert_eq!(h.ai().endpoints.len(), 2, "nothing changed");
    // Once nothing uses it, it goes.
    h.st.settings
        .update(&h.st.store, |i| {
            i.ai.models.minutes = None;
            i.ai.tablet_models[0].upstream = ModelRef::new(DEFAULT_ENDPOINT, "big");
            i.ai.endpoints.retain(|e| e.id != "e2");
        })
        .await
        .unwrap();
    assert_eq!(h.ai().uses(DEFAULT_ENDPOINT), ["Chat", "tablet model 'Big'"]);

    // Ids are unique and plain; addresses follow the http rule.
    let add = |e: AiEndpoint| {
        let st = h.st.clone();
        async move { st.settings.update(&st.store, |i| i.ai.endpoints.push(e)).await }
    };
    let mk = |id: &str, url: &str| AiEndpoint { id: id.into(), name: String::new(), url: url.parse().unwrap() };
    assert_eq!(refused(add(mk(DEFAULT_ENDPOINT, "https://x.example/v1")).await), Field::AiEndpointId);
    assert_eq!(refused(add(mk("", "https://x.example/v1")).await), Field::AiEndpointId);
    assert_eq!(refused(add(mk("a\nb", "https://x.example/v1")).await), Field::AiEndpointId);
    assert_eq!(refused(add(mk("e3", "http://x.example/v1")).await), Field::AiEndpointHttp);
    add(mk("e3", "http://192.168.1.2:8080/v1")).await.unwrap();
    // A model naming an endpoint that never existed is a bad model, not an endpoint in use.
    let r = h.st.settings.update(&h.st.store, |i| i.ai.models.vision = Some(ModelRef::new("nope", "v"))).await;
    assert_eq!(refused(r), Field::AiModel);
}

/// The 2026.12.6 key row goes when the `default` endpoint's key is replaced or removed, or the
/// endpoint itself is removed: an old release never finds a key the owner took away.
#[tokio::test]
async fn legacy_key_deleted_with_default_key() {
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.st.settings.update(&h.st.store, |i| i.ai.endpoints.push(endpoint(&fake.url))).await.unwrap();
    let uri = format!("/integrations/ai/endpoints/{DEFAULT_ENDPOINT}/key");
    for (path, body, kept) in [("", "key=sk-other-2", Some("sk-other-2")), ("/remove", "", None)] {
        h.st.store.set_secret(AI_KEY, KEY).await.unwrap();
        h.st.store.set_secret(&key_id(), KEY).await.unwrap();
        h.fragment(&format!("{uri}{path}"), body).await;
        assert_eq!(h.st.store.secret(&key_id()).await.unwrap().as_deref(), kept);
        assert_eq!(h.st.store.secret(AI_KEY).await.unwrap(), None, "key {body:?}");
    }
    h.st.store.set_secret(AI_KEY, KEY).await.unwrap();
    h.st.store.set_secret(&key_id(), KEY).await.unwrap();
    let html = h.fragment(&format!("/integrations/ai/endpoints/{DEFAULT_ENDPOINT}/remove"), "").await;
    assert_eq!(h.st.store.secret(AI_KEY).await.unwrap(), None, "removed with the endpoint");
    // Undo brings back the endpoint and its key, not the old row.
    h.fragment(&restore_uri(&html), "").await;
    assert_eq!(h.st.store.secret(&key_id()).await.unwrap().as_deref(), Some(KEY));
    assert_eq!(h.st.store.secret(AI_KEY).await.unwrap(), None);

    // Another endpoint's key leaves the old row alone.
    let second = FakeAi::start();
    second.serve_models(Script::Models(vec!["x"]));
    h.add(&second.url, KEY, "Other").await;
    let other = h.ai().endpoints.iter().find(|e| e.id != DEFAULT_ENDPOINT).unwrap().id.clone();
    h.st.store.set_secret(AI_KEY, KEY).await.unwrap();
    h.fragment(&format!("/integrations/ai/endpoints/{other}/key/remove"), "").await;
    assert_eq!(h.st.store.secret(AI_KEY).await.unwrap().as_deref(), Some(KEY));
}

/// Before any endpoint exists the model sections say what to do first, instead of offering
/// dropdowns with nothing to choose.
#[tokio::test]
async fn models_wait_for_an_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let html = h.page().await;
    assert_eq!(html.matches("Add an endpoint first.").count(), 2, "{html}");
    for n in ["chat", "vision", "upstream"] {
        assert!(!html.contains(&format!("id=\"sel-{n}\"")), "{n}: {html}");
    }
    let fake = FakeAi::start();
    fake.serve_models(Script::Models(vec!["c"]));
    let html = h.add(&fake.url, "", "").await;
    assert!(!html.contains("Add an endpoint first."), "{html}");
    assert!(html.contains("id=\"sel-chat\"") && html.contains("id=\"sel-upstream\""), "{html}");
}

/// The same address cannot be added twice, and no two endpoints share a name, so every model in a
/// dropdown names one endpoint.
#[tokio::test]
async fn duplicate_endpoints_are_refused() {
    let one = FakeAi::start();
    one.serve_models(Script::Models(vec!["gpt-4o"]));
    let two = FakeAi::start();
    two.serve_models(Script::Models(vec!["gpt-4o"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.add(&one.url, "", "Home").await;
    let html = h.add(&format!("{}/", one.url.trim_end_matches('/')), "", "Other").await;
    assert!(html.contains("This endpoint is added already."), "{html}");
    let html = h.add(&two.url, "", "Home").await;
    assert!(html.contains("Another endpoint is called &#39;Home&#39;. Enter another name."), "{html}");
    // The form keeps what was typed.
    assert!(html.contains("value=\"Home\""), "{html}");
    assert_eq!(h.ai().endpoints.len(), 1);
    h.add(&two.url, "", "Work").await;
    assert_eq!(h.ai().endpoints.len(), 2);
}

#[tokio::test]
async fn builtin_prompts_shown_changed_reset_and_previewed() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let html = h.page().await;
    // Every built-in prompt is on the page with its text, and the fixed ones too.
    for b in libreboox::ai::prompt::EDITABLE {
        assert!(html.contains(b.label) && html.contains(&b.used_for.replace('\'', "&#39;")), "{}: {html}", b.id);
    }
    assert!(html.contains("Translate the user&#39;s text"), "fixed prompts shown: {html}");
    assert!(html.contains("Answer in de."), "previews show the language sentence: {html}");

    let html = h.fragment("/integrations/ai/builtin/asking", &form(&[("template", "Be brief. {lang}")])).await;
    assert!(html.contains("Saved Asking.") && html.contains("Changed"), "{html}");
    assert_eq!(h.ai().builtin.get("asking").map(String::as_str), Some("Be brief. {lang}"));
    // The built-in text saved back is no change.
    let builtin = libreboox::ai::prompt::builtin("writing");
    h.fragment("/integrations/ai/builtin/writing", &form(&[("template", builtin)])).await;
    assert!(!h.ai().builtin.contains_key("writing"));
    let html = h.fragment("/integrations/ai/builtin/writing", &form(&[("template", " ")])).await;
    assert!(html.contains("Enter a template"), "{html}");
    assert_eq!(h.post("/integrations/ai/builtin/nope", "template=x").await.status(), StatusCode::NOT_FOUND);

    let html = h.fragment("/integrations/ai/builtin/asking/reset", "").await;
    assert!(html.contains("Undo"), "{html}");
    assert!(h.ai().builtin.is_empty());
    h.fragment(&restore_uri(&html), "").await;
    assert_eq!(h.ai().builtin.get("asking").map(String::as_str), Some("Be brief. {lang}"), "Undo puts it back");

    let html = h.fragment("/integrations/ai/prompts/preview", &form(&[("template", "On {book} by {author}.")])).await;
    assert!(html.contains("On Pride and Prejudice by Jane Austen.\n\nAnswer in de."), "{html}");
}
