#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Integrations → Sharing: the bitvault that NeoReader's QR codes point to.

mod support;

use axum::Json;
use axum::http::StatusCode;
use axum::routing::get;
use libreboox::settings::BITVAULT_PASSWORD;
use serde_json::{Value, json};
use support::owner::{Owner, unescape};

const PAGE: &str = "/integrations/sharing";

/// A bitvault whose `/api/v1/config` answers `config`.
async fn bitvault(config: Value) -> String {
    let app = axum::Router::new().route("/api/v1/config", get(move || async move { Json(config) }));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    url
}

fn config(required: bool) -> Value {
    json!({"privacy_levels": ["public", "unlisted"], "expiry_choices": ["1hour", "24hour"], "uploader_password_required": required})
}

fn form(url: &str, password: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("url", url)
        .append_pair("password", password)
        .finish()
}

async fn password(o: &Owner) -> Option<String> {
    o.st.store.secret(BITVAULT_PASSWORD).await.unwrap()
}

#[tokio::test]
async fn a_bitvault_is_set_kept_and_removed() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    assert!(o.page("/integrations").await.contains("libreboox links"));
    assert!(o.page(PAGE).await.contains("libreboox"));
    let url = bitvault(config(true)).await;

    let html = unescape(&o.fragment(PAGE, &form(&url, "")).await);
    assert!(html.contains("asks for an uploader password"), "{html}");
    assert!(html.contains("bitvault address (optional)"), "{html}");
    let html = unescape(&o.fragment(PAGE, &form(&url, "geheim")).await);
    assert!(html.contains("Saved. bitvault answered at"), "{html}");
    assert!(!html.contains("geheim"), "the password is never shown");
    assert_eq!(o.st.settings.current().share.bitvault.as_ref().unwrap().as_str(), url);
    let page = o.page(PAGE).await;
    assert!(page.contains(&url.replace(':', "&#58;")) || page.contains(&url), "{page}");
    assert!(o.page("/integrations").await.contains("bitvault"));

    // Saved again without a password: the stored one stays, but never goes to another address.
    o.fragment(PAGE, &form(&url, "")).await;
    assert_eq!(password(&o).await.as_deref(), Some("geheim"));
    let other = bitvault(config(false)).await;
    o.fragment(PAGE, &form(&other, "")).await;
    assert_eq!(password(&o).await, None);

    o.fragment(PAGE, &form(&other, "neu")).await;
    o.fragment(PAGE, &form("", "")).await;
    assert!(o.st.settings.current().share.bitvault.is_none());
    assert_eq!(password(&o).await, None);
}

#[tokio::test]
async fn a_bitvault_that_cannot_take_the_files_is_named() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    for (cfg, why) in [
        (json!({"privacy_levels": ["public"], "expiry_choices": ["24hour"]}), "unlisted"),
        (json!({"privacy_levels": ["unlisted"], "expiry_choices": ["1hour"]}), "24 hours"),
        (json!({}), "unlisted"),
    ] {
        let html = unescape(&o.fragment(PAGE, &form(&bitvault(cfg).await, "")).await);
        assert!(html.contains(why), "{why}: {html}");
    }
    let html = unescape(&o.fragment(PAGE, &form("http://127.0.0.1:9/", "")).await);
    assert!(html.contains("127.0.0.1:9 refuses the connection"), "{html}");
    assert!(o.st.settings.current().share.bitvault.is_some(), "saved all the same");
}

/// Answers every request with `answer`; its `host:port`.
async fn answers(answer: impl axum::response::IntoResponse + Clone + Send + Sync + 'static) -> String {
    let app = axum::Router::new().fallback(move || async move { answer });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = l.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    host
}

async fn stored(o: &Owner) -> String {
    o.st.settings.current().share.bitvault.as_ref().unwrap().to_string()
}

#[tokio::test]
async fn the_address_is_corrected() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    let url = bitvault(config(false)).await;
    let host = url.trim_start_matches("http://").trim_end_matches('/').to_owned();
    // No scheme (https is tried first), a page of it, its API, spaces around it.
    for typed in
        [host.clone(), format!("  {host}/ "), format!("{url}opinion-tape-observe?x=1#y"), format!("{url}api/v1/")]
    {
        let html = unescape(&o.fragment(PAGE, &form(&typed, "")).await);
        assert!(html.contains("bitvault answered at"), "{typed}: {html}");
        assert_eq!(stored(&o).await, url, "{typed}");
        o.fragment(PAGE, &form("", "")).await;
    }
    // A redirect on the same host is followed (http to https, as a rule), and the password stays.
    let from = answers(axum::response::Redirect::permanent(&format!("{url}api/v1/config"))).await;
    o.fragment(PAGE, &form(&from, "geheim")).await;
    assert_eq!(stored(&o).await, url);
    assert_eq!(password(&o).await.as_deref(), Some("geheim"));
    // One to another host is not: the password was not entered for that.
    let away = answers(axum::response::Redirect::permanent("https://other.example/api/v1/config")).await;
    let html = unescape(&o.fragment(PAGE, &form(&away, "geheim")).await);
    assert!(html.contains("other.example"), "{html}");
    assert!(stored(&o).await.contains(&away));
}

#[tokio::test]
async fn the_message_says_what_went_wrong() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    let page = answers("<html>hello</html>").await;
    let down = answers(StatusCode::BAD_GATEWAY).await;
    let missing = answers(StatusCode::NOT_FOUND).await;
    for (typed, why) in [
        (format!("http://{page}"), "not a bitvault"),
        (format!("http://{down}"), "HTTP 502"),
        (format!("http://{missing}"), "HTTP 404"),
        (format!("https://{page}"), "does not speak https"),
        ("https://nothing.invalid".into(), "finds no server named nothing.invalid"),
    ] {
        let html = unescape(&o.fragment(PAGE, &form(&typed, "")).await);
        assert!(html.contains(why), "{typed}: {html}");
    }
}

#[tokio::test]
async fn an_address_bitvault_cannot_have_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let o = Owner::new(d.path(), true).await;
    for (url, why) in [
        ("ftp://paste.example/", "http or https"),
        ("not an address", "not an address"),
        ("https://", "not an address"),
    ] {
        let html = unescape(&o.fragment(PAGE, &form(url, "geheim")).await);
        assert!(html.contains(why), "{url}: {html}");
        assert!(html.contains(url), "the address stays in the form");
        assert!(o.st.settings.current().share.bitvault.is_none());
        assert_eq!(password(&o).await, None);
    }
    let r = Owner::new(tempfile::tempdir().unwrap().path(), false).await.post(PAGE, &form("", "")).await;
    assert_ne!(r.status(), StatusCode::OK);
}
