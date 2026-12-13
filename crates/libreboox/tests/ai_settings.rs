#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Integrations → AI: the endpoint, its key, the per-feature models, the tablet's model list and
//! prompts, "Test connection", and `ai::upstream`, through the finished app.

mod support;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use libreboox::ai::upstream;
use libreboox::app::{AppState, build};
use libreboox::error::Error;
use libreboox::settings::{
    AI_KEY, AiEndpoint, AiSettings, DEFAULT_ENDPOINT, Feature, FeatureModels, Field, ModelRef, Prompt, TabletModel,
    ai_key_id,
};
use libreboox::web::Health;
use support::fake_ai::{FakeAi, Script};
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const ORIGIN: &str = "https://libreboox.test";
const KEY: &str = "sk-secret-1";
const NOW: i64 = 1_800_000_000;

/// The key id of the endpoint the page creates.
fn key_id() -> String {
    ai_key_id(DEFAULT_ENDPOINT)
}

fn mref(model: &str) -> Option<ModelRef> {
    Some(ModelRef::new(DEFAULT_ENDPOINT, model))
}

fn endpoint(url: &str) -> AiEndpoint {
    AiEndpoint { id: DEFAULT_ENDPOINT.into(), name: String::new(), url: url.parse().unwrap() }
}

/// The first endpoint's address.
fn first_url(ai: &AiSettings) -> Option<String> {
    ai.endpoints.first().map(|e| e.url.to_string())
}

/// The model `r` names, for comparing.
fn name(r: Option<&ModelRef>) -> Option<&str> {
    r.map(|r| r.model.as_str())
}

struct Harness {
    app: axum::Router,
    st: AppState,
    cookie: String,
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
    st.store = st.store.clone().with_clock(Arc::new(move || now.load(Ordering::SeqCst)));
    let password = libreboox::web::ensure_owner(st.store.pool()).await.unwrap().unwrap();
    let app = build(st.clone()).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    let mut h = Harness { app, st, cookie: String::new() };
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

    async fn save(&self, endpoint: &str, chat: &str, vision: &str) -> String {
        self.fragment(
            "/integrations/ai",
            &form(&[
                ("endpoint", endpoint),
                ("chat", chat),
                ("vision", vision),
                ("translation", ""),
                ("summary", ""),
                ("minutes", ""),
                ("transcription", ""),
            ]),
        )
        .await
    }
}

fn refused(r: Result<(), Error>) -> Field {
    match r {
        Err(Error::Invalid { field, .. }) => field,
        other => panic!("expected a refusal, got {other:?}"),
    }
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
    assert!(h.st.ai.health().is_none());
    let html = h.page().await;
    assert!(html.contains("Off"), "{html}");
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
    assert_eq!(first_url(&h.ai()).unwrap(), "https://ai.example.org/v1");

    // Through the form: the refusal is shown at the address and nothing changes.
    let html = h.save("http://ai.example.org/v1", "c", "").await;
    assert!(html.contains("Use https"), "{html}");
    let html = h.save("not a url", "c", "").await;
    assert!(html.contains("Use an http or https address."), "{html}");
    assert_eq!(first_url(&h.ai()).unwrap(), "https://ai.example.org/v1");
    assert_eq!(h.ai().models.chat, None);
    let html = h.save("http://10.0.0.5:8000/v1", "c", "").await;
    assert!(html.contains("Saved"), "{html}");
    assert_eq!(first_url(&h.ai()).unwrap(), "http://10.0.0.5:8000/v1");
    assert_eq!(h.ai().models.chat, mref("c"));
}

#[tokio::test]
async fn key_is_stored_never_shown() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let empty = h.page().await;
    assert!(empty.contains("type=\"password\"") && empty.contains("autocomplete=\"new-password\""), "{empty}");
    let mut seen = vec![h.fragment("/integrations/ai/key", &form(&[("key", KEY)])).await];
    assert_eq!(h.st.store.secret(&key_id()).await.unwrap().as_deref(), Some(KEY));
    seen.push(h.page().await);
    assert!(seen[1].contains("Stored"), "{}", seen[1]);
    let rows: Vec<String> =
        sqlx::query_scalar!(r#"SELECT value AS "v!" FROM setting"#).fetch_all(h.st.store.pool()).await.unwrap();
    assert!(rows.iter().all(|r| !r.contains(KEY)), "{rows:?}");
    seen.push(h.save("https://ai.example.org/v1", "c", "").await);
    for html in &seen {
        assert!(!html.contains(KEY) && !html.contains("secret-1"), "{html}");
    }
}

#[tokio::test]
async fn key_replace_and_remove() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.save("https://ai.example.org/v1", "c", "").await;
    h.fragment("/integrations/ai/key", &form(&[("key", KEY)])).await;
    h.fragment("/integrations/ai/key", &form(&[("key", "sk-other-2")])).await;
    assert_eq!(h.st.store.secret(&key_id()).await.unwrap().as_deref(), Some("sk-other-2"));
    let html = h.fragment("/integrations/ai/key", &form(&[("key", "")])).await;
    assert!(!html.contains("Stored"), "{html}");
    assert_eq!(h.st.store.secret(&key_id()).await.unwrap(), None);
    let (up, model) = upstream(&h.st, Feature::Chat).await.unwrap().expect("keyless endpoints are allowed");
    assert_eq!(model, "c");
    assert_eq!(up.base.as_str(), "https://ai.example.org/v1/");
}

#[tokio::test]
async fn prompt_name_and_template_required() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let p = |name: &str, template: &str| Prompt {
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

    // The form: refusals are shown, a second save of a name replaces it.
    let html = h
        .fragment("/integrations/ai/prompts", &form(&[("name", ""), ("title", "x"), ("scene", ""), ("template", "y")]))
        .await;
    assert!(html.contains("Enter a name"), "{html}");
    let html = h
        .fragment(
            "/integrations/ai/prompts",
            &form(&[("name", "sum"), ("title", "Summary"), ("scene", ""), ("template", "Short: {text}")]),
        )
        .await;
    assert!(html.contains("Summary"), "{html}");
    let prompts = h.ai().prompts;
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].template, "Short: {text}");
    assert_eq!(prompts[0].scene, "conversation", "scene defaults to conversation");

    let html = h.fragment("/integrations/ai/prompts/sum/remove", "").await;
    assert!(html.contains("Removed &#39;sum&#39;") && html.contains("Undo"), "{html}");
    assert!(h.ai().prompts.is_empty());
    let restore = html.split("hx-post=\"").find(|s| s.starts_with("/integrations/ai/restore/")).unwrap();
    let restore = &restore[..restore.find('"').unwrap()];
    h.fragment(restore, "").await;
    assert_eq!(h.ai().prompts, prompts, "Undo brings the prompt back unchanged");

    // Undo after a prompt of the same name was saved again keeps the new one.
    let html = h.fragment("/integrations/ai/prompts/sum/remove", "").await;
    let restore = html.split("hx-post=\"").find(|s| s.starts_with("/integrations/ai/restore/")).unwrap();
    let restore = &restore[..restore.find('"').unwrap()];
    h.fragment(
        "/integrations/ai/prompts",
        &form(&[("name", "sum"), ("title", "New"), ("scene", ""), ("template", "New {text}")]),
    )
    .await;
    let html = h.fragment(restore, "").await;
    assert!(html.contains("Already there."), "{html}");
    assert_eq!(h.ai().prompts.len(), 1);
    assert_eq!(h.ai().prompts[0].template, "New {text}");

    assert_eq!(h.post("/integrations/ai/prompts/nope/remove", "").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn userinfo_query_and_fragment_are_dropped_on_save() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let html = h.save("https://ann:pw-Secret-9@ai.example.org/v1?key=q-Secret-8#f", "c", "").await;
    assert!(html.contains("Saved"), "{html}");
    assert_eq!(first_url(&h.ai()).unwrap(), "https://ai.example.org/v1");
    // A refused address is shown again without its user info either.
    let html = h.save("http://ann:pw-Secret-9@ai.example.org/v1", "c", "").await;
    assert!(html.contains("Use https"), "{html}");
    for html in [&html, &h.page().await] {
        assert!(!html.contains("pw-Secret-9") && !html.contains("q-Secret-8") && !html.contains("ann"), "{html}");
    }
}

#[tokio::test]
async fn bad_keys_are_refused_inline() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.fragment("/integrations/ai/key", &form(&[("key", KEY)])).await;
    let long = "k".repeat(4097);
    for bad in ["sk-a\nb", "sk-\u{7f}x", long.as_str()] {
        let html = h.fragment("/integrations/ai/key", &form(&[("key", bad)])).await;
        assert!(html.contains("at most 4096 characters"), "{html}");
        assert!(!html.contains(bad), "{html}");
        assert_eq!(h.st.store.secret(&key_id()).await.unwrap().as_deref(), Some(KEY), "the stored key stays");
    }
    h.fragment("/integrations/ai/key", &form(&[("key", &"k".repeat(4096))])).await;
    assert_eq!(h.st.store.secret(&key_id()).await.unwrap().map(|k| k.len()), Some(4096));
}

#[tokio::test]
async fn one_default_tablet_model() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    let html = h.fragment("/integrations/ai/models", &form(&[("name", "Fast"), ("upstream", "llama3:8b")])).await;
    assert!(html.contains("Save an endpoint first."), "a tablet model needs an endpoint: {html}");
    assert!(h.ai().tablet_models.is_empty());
    h.save("https://ai.example.org/v1", "", "").await;
    h.fragment("/integrations/ai/models", &form(&[("name", "Fast"), ("upstream", "llama3:8b")])).await;
    h.fragment("/integrations/ai/models", &form(&[("name", "Smart"), ("upstream", "qwen")])).await;
    assert_eq!(h.ai().tablet_models[0].upstream, ModelRef::new(DEFAULT_ENDPOINT, "llama3:8b"));
    let models = h.ai().tablet_models;
    assert_eq!(models.len(), 2);
    assert!(models.iter().all(|m| m.id.len() == 8 && m.id.bytes().all(|b| b.is_ascii_hexdigit())), "{models:?}");
    let (a, b) = (models[0].id.clone(), models[1].id.clone());
    h.fragment(&format!("/integrations/ai/models/{a}/default"), "").await;
    let d = |id: &str| h.ai().tablet_models.iter().find(|m| m.id == id).unwrap().default;
    assert!(d(&a) && !d(&b));
    h.fragment(&format!("/integrations/ai/models/{b}/default"), "").await;
    assert!(!d(&a) && d(&b));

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
    let restore = html.split("hx-post=\"").find(|s| s.starts_with("/integrations/ai/restore/")).unwrap();
    let restore = &restore[..restore.find('"').unwrap()];
    h.fragment(restore, "").await;
    assert_eq!(h.ai().tablet_models.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["Fast", "Smart"]);
    // A second Undo is too late.
    assert!(h.fragment(restore, "").await.contains("Undo is no longer possible"));

    // Undo after the same model came back in the window changes nothing and says so.
    let html = h.fragment(&format!("/integrations/ai/models/{a}/remove"), "").await;
    let restore = html.split("hx-post=\"").find(|s| s.starts_with("/integrations/ai/restore/")).unwrap();
    let restore = &restore[..restore.find('"').unwrap()];
    let back = h.ai().tablet_models.clone();
    h.st.settings
        .update(&h.st.store, |i| {
            i.ai.tablet_models.push(TabletModel {
                id: a.clone(),
                name: "Fast".into(),
                upstream: ModelRef::new(DEFAULT_ENDPOINT, "x"),
                default: false,
            })
        })
        .await
        .unwrap();
    let html = h.fragment(restore, "").await;
    assert!(html.contains("Already there."), "{html}");
    assert_eq!(h.ai().tablet_models.len(), back.len() + 1);
    assert_eq!(h.post("/integrations/ai/models/nope/default", "").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_connection_reports_models() {
    let fake = FakeAi::start();
    fake.script(Script::Models(vec!["c", "v"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.save(&fake.url, "c", "x").await;
    h.fragment("/integrations/ai/key", &form(&[("key", KEY)])).await;
    let html = h.fragment("/integrations/ai/test", "").await;
    assert!(html.contains("Working"), "{html}");
    assert!(html.contains("Not offered by the endpoint: x."), "x is missing, c is offered: {html}");
    assert!(!html.contains("<form") && !html.contains("ai-settings"), "only the state is swapped: {html}");
    assert_eq!(h.st.ai.health(), Some(Health::Working { at: NOW }));
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, "/v1/models");
    assert_eq!(calls[0].auth.as_deref(), Some("Bearer sk-secret-1"));
    // The state survives a reload.
    assert!(h.page().await.contains("Working"));
}

#[tokio::test]
async fn test_connection_failure_shows_reason_without_key() {
    let fake = FakeAi::start();
    fake.script(Script::Status(401));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.save(&fake.url, "c", "").await;
    h.fragment("/integrations/ai/key", &form(&[("key", KEY)])).await;
    let logs = support::logs::capture();
    let html = h.fragment("/integrations/ai/test", "").await;
    assert!(html.contains("Failing"), "{html}");
    assert!(html.contains("The AI endpoint refused the API key."), "{html}");
    assert!(!html.contains(KEY), "{html}");
    assert!(!logs.text().contains(KEY), "{}", logs.text());
    assert!(matches!(h.st.ai.health(), Some(Health::Failing { .. })));
    let page = h.page().await;
    assert!(page.contains("Failing") && page.contains("refused the API key") && !page.contains(KEY), "{page}");
}

#[tokio::test]
async fn nothing_calls_out_unconfigured() {
    let fake = FakeAi::start();
    fake.script(Script::Models(vec!["c"]));
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.fragment("/integrations/ai/key", &form(&[("key", KEY)])).await;
    let html = h.fragment("/integrations/ai/test", "").await;
    assert!(html.contains("Not set up"), "{html}");
    h.page().await;
    assert!(fake.calls().is_empty());
    assert!(h.st.ai.health().is_none());
}

#[tokio::test]
async fn edit_applies_without_restart() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path(), true).await;
    h.save("https://ai.example.org/v1", "c", "").await;
    assert_eq!(upstream(&h.st, Feature::Chat).await.unwrap().unwrap().1, "c");
    h.save("https://ai.example.org/v1", "c2", "").await;
    assert_eq!(upstream(&h.st, Feature::Chat).await.unwrap().unwrap().1, "c2");
    assert_eq!(upstream(&h.st, Feature::Translation).await.unwrap().unwrap().1, "c2");
    assert!(upstream(&h.st, Feature::Vision).await.unwrap().is_none());
}

#[tokio::test]
async fn ai_page_passes_oc_check() {
    let dir = tempfile::tempdir().unwrap();
    let mut h = harness(dir.path(), true).await;
    h.save("https://ai.example.org/v1", "c", "").await;
    h.fragment("/integrations/ai/models", &form(&[("name", "Fast"), ("upstream", "llama3:8b")])).await;
    h.fragment(
        "/integrations/ai/prompts",
        &form(&[("name", "sum"), ("title", "Summary"), ("scene", "conversation"), ("template", "{book}: {text}")]),
    )
    .await;
    let html = h.page().await;
    assert!(html.contains("oc-app--everyday"), "{html}");
    assert!(html.contains("href=\"/integrations\" aria-current=\"page\""), "under the Integrations tab");
    for s in ["{author}", "{book}", "{text}", "{lang}", "{words}"] {
        assert_eq!(html.matches(s).count(), 1, "{s} listed once: {html}");
    }
    // Owner-entered addresses are data, not links.
    assert!(html.contains("ai.example.org") && !html.contains("https://ai.example.org"), "{html}");
    let integ = text(h.send(h.req(Method::GET, "/integrations").body(Body::empty()).unwrap()).await).await;
    assert!(integ.contains("href=\"/integrations/ai\""), "linked from Integrations");

    h.cookie.clear();
    let res = h
        .send(h.req(Method::GET, "/integrations/ai").header(header::ACCEPT, "text/html").body(Body::empty()).unwrap())
        .await;
    assert!(res.status().is_redirection(), "{}", res.status());
    assert!(res.headers()[header::LOCATION].to_str().unwrap().starts_with("/auth/sign-in"));
    for uri in [
        "/integrations/ai",
        "/integrations/ai/key",
        "/integrations/ai/test",
        "/integrations/ai/models",
        "/integrations/ai/models/x/remove",
        "/integrations/ai/models/x/default",
        "/integrations/ai/prompts",
        "/integrations/ai/prompts/x/remove",
        "/integrations/ai/restore/x",
    ] {
        let res = h.post(uri, "endpoint=https%3A%2F%2Fevil.example%2Fv1&key=k&name=n&upstream=u&template=t").await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{uri}");
    }
    assert!(h.st.store.secret(&key_id()).await.unwrap().is_none());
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
    assert_eq!(refused(add(mk(DEFAULT_ENDPOINT, "https://x.example/v1")).await), Field::AiEndpoint);
    assert_eq!(refused(add(mk("", "https://x.example/v1")).await), Field::AiEndpoint);
    assert_eq!(refused(add(mk("a\nb", "https://x.example/v1")).await), Field::AiEndpoint);
    assert_eq!(refused(add(mk("e3", "http://x.example/v1")).await), Field::AiEndpointHttp);
    add(mk("e3", "http://192.168.1.2:8080/v1")).await.unwrap();
    // A model naming an endpoint that never existed is a bad model, not an endpoint in use.
    let r = h.st.settings.update(&h.st.store, |i| i.ai.models.vision = Some(ModelRef::new("nope", "v"))).await;
    assert_eq!(refused(r), Field::AiModel);
}
