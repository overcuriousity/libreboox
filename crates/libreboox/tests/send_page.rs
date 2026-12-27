#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Integrations → Send to tablet: files for BooxDrop. Each becomes an object in the OSS store and a
//! message document that the tablet syncs; BooxDrop's search and delete go to `push/message`.

#[path = "../src/gateway/fake.rs"]
mod fake;
mod support;

use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use fake::FakeGateway;
use http_body_util::BodyExt;
use md5::{Digest, Md5};
use serde_json::{Value, json};
use support::owner::{HOST, NOW, Owner, text, unescape};

const PAGE: &str = "/integrations/send";
const UPLOAD: &str = "/integrations/send/upload";

/// One request as the tablet sends it.
async fn tablet(
    o: &Owner,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    body: &str,
    ct: &str,
) -> (StatusCode, Value) {
    let mut r = Request::builder().method(method).uri(uri).header(header::HOST, HOST).header("DeviceUniqueId", "AA:BB");
    r = r.header(header::CONTENT_TYPE, ct);
    if let Some(t) = bearer {
        r = r.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let res = o.send(r.body(Body::from(body.to_owned())).unwrap()).await;
    let s = res.status();
    (s, serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap_or(Value::Null))
}

/// Enrols and signs in a tablet; its bearer.
async fn sign_in(o: &Owner) -> String {
    let code = o.st.store.issue_enrollment_code().await.unwrap();
    let body = json!({"code": code, "installationId": "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b", "nativeDeviceId": "s", "model": "Go 10.3"});
    let (_, p) = tablet(o, Method::POST, "/api/v1/companion/enroll", None, &body.to_string(), "application/json").await;
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("account", p["account"]["account"].as_str().unwrap())
        .append_pair("code", p["account"]["code"].as_str().unwrap())
        .finish();
    let (s, b) = tablet(o, Method::POST, "/api/1/users/signin", None, &form, "application/x-www-form-urlencoded").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    b["data"]["token"].as_str().unwrap().to_owned()
}

async fn search(o: &Owner, bearer: &str, filter: Value) -> Value {
    let q: String = url::form_urlencoded::byte_serialize(filter.to_string().as_bytes()).collect();
    let (s, b) = tablet(o, Method::GET, &format!("/api/1/push/message?where={q}"), Some(bearer), "", "").await;
    assert_eq!(s, StatusCode::OK, "{b}");
    b
}

async fn upload(o: &Owner, files: &[(&str, &[u8])]) -> String {
    let res = o.upload(UPLOAD, files).await;
    assert_eq!(res.status(), StatusCode::OK);
    unescape(&text(res).await)
}

async fn keys(o: &Owner) -> Vec<String> {
    sqlx::query_scalar("SELECT key FROM blob ORDER BY key").fetch_all(o.st.store.pool()).await.unwrap()
}

/// The ids of the files listed on the page.
fn ids(html: &str) -> Vec<String> {
    html.split("hx-post=\"/integrations/send/")
        .skip(1)
        .filter_map(|s| s.split('"').next()?.strip_suffix("/remove").map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn a_sent_file_reaches_the_tablet_as_a_message() {
    let d = tempfile::tempdir().unwrap();
    let gw = FakeGateway::start("neocloud").await;
    let o = Owner::with_gateway(d.path(), &gw.url).await;
    assert!(o.page("/integrations").await.contains(PAGE));
    assert!(o.page(PAGE).await.contains("Nothing sent yet"));
    let html = upload(&o, &[("Übung 1.pdf", b"%PDF-x")]).await;
    assert!(html.contains("Sent 1 file."), "{html}");
    let page = o.page(PAGE).await;
    assert!(unescape(&page).contains("Übung 1.pdf"));
    let id = ids(&page).pop().unwrap();

    let doc = gw.doc(&id).unwrap();
    let uid = o.st.store.uid().to_owned();
    let ms = NOW * 1000;
    for (k, v) in [
        ("user", json!(uid)),
        ("dbId", json!(format!("{uid}-MESSAGE"))),
        ("uniqueId", json!(id)),
        ("msgType", json!(2)),
        ("contentType", json!("digital_content")),
        ("name", json!("Übung 1.pdf")),
        ("size", json!(6)),
        ("msgStatus", json!(0)),
        ("createdAt", json!(ms)),
        ("updatedAt", json!(ms)),
    ] {
        assert_eq!(doc[k], v, "{k}");
    }
    assert!(doc["clusterLang"].is_string());
    let product: Value = serde_json::from_str(doc["content"].as_str().unwrap()).unwrap();
    let key = format!("{uid}/push/{id}/Übung 1.pdf");
    assert_eq!(keys(&o).await, [key.as_str()]);
    assert_eq!((&product["_id"], &product["guid"], &product["name"]), (&json!(id), &json!(id), &json!("Übung 1.pdf")));
    let link = &product["storage"]["oss"]["pdf"];
    assert_eq!((&link["key"], &link["displayName"], &link["size"]), (&json!(key), &json!("Übung 1.pdf"), &json!(6)));
    assert_eq!(link["md5"], hex::encode(Md5::digest(b"%PDF-x")));
    assert!(link["url"].as_str().unwrap().starts_with("https://libreboox.test/"), "BooxDrop skips an empty one");
    // BooxDrop fetches a new message by itself for a day, but signs the address only of one that is
    // over an hour old: the product is dated back so that it does.
    let at = httpdate_ms(product["updatedAt"].as_str().unwrap());
    assert!((ms - 24 * 3_600_000 + 1..=ms - 3_600_000).contains(&at), "{at}");
}

/// Unix milliseconds of `2026-12-27T16:00:00.000Z`.
fn httpdate_ms(s: &str) -> i64 {
    let t = time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).unwrap();
    t.unix_timestamp() * 1000
}

#[tokio::test]
async fn the_tablet_searches_and_deletes_sent_files() {
    let d = tempfile::tempdir().unwrap();
    let gw = FakeGateway::start("neocloud").await;
    let o = Owner::with_gateway(d.path(), &gw.url).await;
    let bearer = sign_in(&o).await;
    for name in ["alpha.epub", "Beta.pdf", "noext"] {
        upload(&o, &[(name, name.as_bytes())]).await;
        o.now.fetch_add(60, Ordering::SeqCst);
    }
    let names = |b: &Value| -> Vec<String> {
        b["list"].as_array().unwrap().iter().map(|r| r["data"]["args"]["name"].as_str().unwrap().to_owned()).collect()
    };
    let all = search(&o, &bearer, json!({"limit": 10, "offset": 0, "sourceType": 0})).await;
    assert_eq!((&all["count"], names(&all)), (&json!(3), vec!["noext".into(), "Beta.pdf".into(), "alpha.epub".into()]));
    let hit = search(&o, &bearer, json!({"title": "BETA", "limit": 10, "offset": 0})).await;
    assert_eq!((&hit["count"], names(&hit)), (&json!(1), vec!["Beta.pdf".into()]));
    let paged = search(&o, &bearer, json!({"limit": 1, "offset": 2})).await;
    assert_eq!((&paged["count"], names(&paged)), (&json!(3), vec!["alpha.epub".into()]));
    let beta = hit["list"][0]["guid"].as_str().unwrap().to_owned();
    assert_eq!(hit["list"][0]["data"]["args"]["guid"], json!(beta));
    assert!(hit["list"][0]["createdAt"].is_string());

    let del = |ids: Value, bearer: Option<String>| {
        let o = &o;
        async move {
            let body = json!({"ids": ids}).to_string();
            tablet(o, Method::POST, "/api/1/push/message/batchDelete", bearer.as_deref(), &body, "application/json")
                .await
                .0
        }
    };
    assert_eq!(del(json!([beta]), None).await, StatusCode::UNAUTHORIZED);
    assert_eq!(tablet(&o, Method::GET, "/api/1/push/message", None, "", "").await.0, StatusCode::UNAUTHORIZED);
    // Only ids of sent files name anything: a path or another object is left alone.
    let uid = o.st.store.uid().to_owned();
    assert_eq!(del(json!(["", "..", "../note", uid]), Some(bearer.clone())).await, StatusCode::OK);
    assert_eq!(keys(&o).await.len(), 3);
    assert_eq!(del(json!([beta]), Some(bearer.clone())).await, StatusCode::OK);
    assert_eq!(keys(&o).await.len(), 2);
    let gone = gw.doc(&beta).unwrap();
    assert_eq!((&gone["_deleted"], &gone["user"]), (&json!(true), &json!(uid)));
    assert_eq!(del(json!([beta]), Some(bearer)).await, StatusCode::OK, "again is fine");
}

#[tokio::test]
async fn the_owner_removes_a_sent_file() {
    let d = tempfile::tempdir().unwrap();
    let gw = FakeGateway::start("neocloud").await;
    let o = Owner::with_gateway(d.path(), &gw.url).await;
    upload(&o, &[("a.pdf", b"a"), ("b.apk", b"b")]).await;
    let first = ids(&o.page(PAGE).await).remove(0);
    let html = o.fragment(&format!("{PAGE}/{first}/remove"), "").await;
    assert!(html.contains("Removed"), "{html}");
    assert_eq!(ids(&html).len(), 1);
    assert_eq!(gw.doc(&first).unwrap()["_deleted"], json!(true));
    let res = o.post(&format!("{PAGE}/{first}/remove"), "").await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // Undo sends it again, as a new message: the tablet has already dropped the old one.
    let undo = format!("{PAGE}/restore/{first}");
    assert!(html.contains(&undo), "{html}");
    let html = o.fragment(&undo, "").await;
    let back = ids(&html);
    assert_eq!(back.len(), 2);
    assert!(!back.contains(&first));
    let doc = back.iter().filter_map(|id| gw.doc(id)).find(|d| d["name"] == "a.pdf").unwrap();
    assert!(doc["content"].as_str().unwrap().contains(doc["uniqueId"].as_str().unwrap()));
    assert_eq!(o.post(&undo, "").await.status(), StatusCode::NOT_FOUND);

    // Without Undo the file itself goes with the next sweep.
    let again = back.iter().find(|id| gw.doc(id).is_some_and(|d| d["name"] == "a.pdf")).unwrap();
    o.fragment(&format!("{PAGE}/{again}/remove"), "").await;
    libreboox::boox::push::sweep(&o.st).await.unwrap();
    assert_eq!(keys(&o).await.len(), 2, "Undo is still on the page");
    o.now.fetch_add(3600, Ordering::SeqCst);
    libreboox::boox::push::sweep(&o.st).await.unwrap();
    assert_eq!(keys(&o).await.len(), 1);
    assert_eq!(o.post(&format!("{PAGE}/restore/{again}"), "").await.status(), StatusCode::NOT_FOUND);

    // While Sync Gateway is away the tablet would keep the message, so the file stays too.
    gw.set_fail(true);
    let last = ids(&o.page(PAGE).await).remove(0);
    let html = o.fragment(&format!("{PAGE}/{last}/remove"), "").await;
    assert!(html.contains("could not be removed"), "{html}");
    assert_eq!(keys(&o).await.len(), 1);
}

#[tokio::test]
async fn a_file_that_cannot_be_announced_is_not_kept() {
    let d = tempfile::tempdir().unwrap();
    let gw = FakeGateway::start("neocloud").await;
    let o = Owner::with_gateway(d.path(), &gw.url).await;
    let html = upload(&o, &[(".hidden", b"x"), ("ok.txt", b"y")]).await;
    assert!(html.contains(".hidden: The file name cannot be used."), "{html}");
    assert!(html.contains("Sent 1 file."), "{html}");
    gw.set_fail(true);
    let html = upload(&o, &[("late.txt", b"z")]).await;
    assert!(html.contains("late.txt: Sync Gateway"), "{html}");
    assert_eq!(keys(&o).await.len(), 1);
}
