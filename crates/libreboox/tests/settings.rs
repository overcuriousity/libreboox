#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The settings store: defaults, live updates, atomic snapshots, and the retired config keys.

use std::path::Path;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::settings::Settings;
use serde_json::Value;
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const GATEWAY: &str = "[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:4985\"\n";

fn write_config(dir: &Path, extra_app: &str) -> std::path::PathBuf {
    let path = dir.join("libreboox.toml");
    let toml =
        format!("public_url = \"https://{HOST}\"\ndata_dir = {:?}\n[app]\n{extra_app}\n{GATEWAY}", dir.join("data"));
    std::fs::write(&path, toml).unwrap();
    path
}

async fn state(dir: &Path) -> AppState {
    AppState::open(libreboox::config::load(&write_config(dir, "")).unwrap()).await.unwrap()
}

#[tokio::test]
async fn defaults_without_rows() {
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    let cur = st.settings.current();
    assert_eq!(cur.ntp_override, None);
    assert_eq!(cur.captive_portal_url, None);
    assert!(cur.nextcloud.is_empty());
    let s = libreboox::boox::cluster::settings(&st.cfg, &cur);
    assert_eq!(s["ntp"], serde_json::json!(["ptbtime1.ptb.de", "ptbtime2.ptb.de", "ptbtime3.ptb.de"]));
    assert_eq!(s["captivePortal"], "https://libreboox.test/generate_204");
}

#[tokio::test]
async fn update_is_visible_without_restart() {
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    let store = st.store.clone();
    let settings = st.settings.clone();
    let app = build(st.clone()).await.unwrap();
    let token = {
        let code = store.issue_enrollment_code().await.unwrap();
        let body = serde_json::json!({"code": code, "installationId": "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b", "nativeDeviceId": "s", "model": "Go 10.3"});
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/companion/enroll")
            .header(header::HOST, HOST)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v: Value = serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        v["companionToken"].as_str().unwrap().to_owned()
    };
    let ask = || async {
        let req = Request::get("/api/v1/companion/endpoints")
            .header(header::HOST, HOST)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v: Value = serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        v["settings"].clone()
    };
    assert_eq!(ask().await["ntp"][0], "ptbtime1.ptb.de");
    settings.update(&store, |i| i.ntp_override = Some("ntp.example.org".into())).await.unwrap();
    assert_eq!(ask().await["ntp"], serde_json::json!(["ntp.example.org"]));
    // It survives a restart: a fresh handle reads the rows.
    let again = Settings::load(&store).await.unwrap();
    assert_eq!(again.current().ntp_override.as_deref(), Some("ntp.example.org"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_is_never_mixed() {
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    let old = st.settings.current();
    let writer = {
        let (settings, store) = (st.settings.clone(), st.store.clone());
        tokio::spawn(async move {
            settings
                .update(&store, |i| {
                    i.ntp_override = Some("ntp.example.org".into());
                    i.library.poll_minutes = 45;
                    i.captive_portal_url = Some("https://c.example/x".parse().unwrap());
                })
                .await
                .unwrap();
        })
    };
    let mut seen_new = false;
    for _ in 0..200 {
        let cur = st.settings.current();
        let is_old = *cur == *old;
        let is_new = cur.ntp_override.as_deref() == Some("ntp.example.org")
            && cur.library.poll_minutes == 45
            && cur.captive_portal_url.as_ref().map(url::Url::as_str) == Some("https://c.example/x");
        assert!(is_old || is_new, "mixed snapshot: {cur:?}");
        seen_new |= is_new;
        tokio::task::yield_now().await;
    }
    writer.await.unwrap();
    for _ in 0..1000 {
        if *st.settings.current() != *old {
            seen_new = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(seen_new, "the new value was never observed");
}

#[tokio::test]
async fn failed_update_leaves_the_snapshot() {
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    st.settings.update(&st.store, |i| i.ntp_override = Some("a.example".into())).await.unwrap();
    st.store.pool().close().await;
    let r = st.settings.update(&st.store, |i| i.ntp_override = Some("b.example".into())).await;
    assert!(r.is_err());
    assert_eq!(st.settings.current().ntp_override.as_deref(), Some("a.example"));
}

#[test]
fn old_config_keys_are_refused_with_a_pointer() {
    for key in
        ["templates_dir = \"/srv/t\"", "ntp_hosts = [\"a.example\"]", "captive_portal_url = \"https://a.example/\""]
    {
        let d = tempfile::tempdir().unwrap();
        let path = write_config(d.path(), key);
        let err = libreboox::config::load_for_check(&path).unwrap_err().to_string();
        assert!(err.contains("Integrations"), "{key}: {err}");
        assert!(err.contains(key.split(' ').next().unwrap()), "{key}: {err}");
    }
}

type Edit = Box<dyn Fn(&mut libreboox::settings::Integrations)>;

#[tokio::test]
async fn invalid_values_are_refused_and_change_nothing() {
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    let nc = |id: &str, url: &str| libreboox::settings::NextcloudAccount {
        id: id.into(),
        label: id.into(),
        url: url.parse().unwrap(),
        user: "u".into(),
    };
    let cases: Vec<Edit> = vec![
        Box::new(|i| i.ntp_override = Some(String::new())),
        Box::new(|i| i.ntp_override = Some("a/b".into())),
        Box::new(|i| i.ntp_override = Some("a b".into())),
        Box::new(|i| i.captive_portal_url = Some("ftp://x.example/".parse().unwrap())),
        Box::new(move |i| i.nextcloud.push(nc("a", "file:///etc"))),
    ];
    for (n, f) in cases.into_iter().enumerate() {
        assert!(st.settings.update(&st.store, f).await.is_err(), "case {n} was accepted");
    }
    assert_eq!(*st.settings.current(), libreboox::settings::Integrations::default());
    // Only the load's record that the 2026.12.6 AI key was looked for.
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM setting WHERE key <> 'ai_legacy_key_checked'")
        .fetch_one(st.store.pool())
        .await
        .unwrap();
    assert_eq!(rows, 0);
    // A valid account is accepted.
    st.settings.update(&st.store, |i| i.nextcloud.push(nc("a", "https://cloud.example/"))).await.unwrap();
}

/// The companion writes the check address into Android's https probe too, and refuses http: so
/// does libreboox, before anything is stored.
#[tokio::test]
async fn http_check_address_refused() {
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    let e = st
        .settings
        .update(&st.store, |i| i.captive_portal_url = Some("http://portal.example/ok".parse().unwrap()))
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("The connectivity check address must be https; got http://portal.example/ok."),
        "{e}"
    );
    assert_eq!(st.settings.current().captive_portal_url, None);
    st.settings
        .update(&st.store, |i| i.captive_portal_url = Some("https://portal.example/ok".parse().unwrap()))
        .await
        .unwrap();
}

/// An http check address saved by an older release is not handed out: the companion refuses it,
/// which would fail every setup and refresh. libreboox's own address is used until the owner saves
/// another, and saving other fields works.
#[tokio::test]
async fn a_stored_http_check_address_falls_back_to_libreboox() {
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    st.settings.update(&st.store, |i| i.ntp_override = Some("ntp.example.org".into())).await.unwrap();
    sqlx::query(
        "INSERT INTO setting (key, value, updated_at) VALUES ('captive_portal_url', '\"http://portal.example/ok\"', 1)",
    )
    .execute(st.store.pool())
    .await
    .unwrap();
    drop(st);
    let st = state(d.path()).await;
    let cur = st.settings.current();
    assert_eq!(cur.captive_portal_url, None);
    assert_eq!(
        libreboox::boox::cluster::settings(&st.cfg, &cur)["captivePortal"],
        "https://libreboox.test/generate_204"
    );
    st.settings.update(&st.store, |i| i.ntp_override = Some("ntp2.example.org".into())).await.unwrap();
}

#[tokio::test]
async fn an_unreadable_row_falls_back_and_stays_until_saved() {
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    st.settings.update(&st.store, |i| i.ntp_override = Some("ntp.example.org".into())).await.unwrap();
    sqlx::query("INSERT OR REPLACE INTO setting (key, value, updated_at) VALUES ('library', '{\"dirs\":5}', 0)")
        .execute(st.store.pool())
        .await
        .unwrap();
    let again = Settings::load(&st.store).await.unwrap();
    let cur = again.current();
    assert_eq!(cur.library, libreboox::settings::LibrarySettings::default());
    assert_eq!(cur.ntp_override.as_deref(), Some("ntp.example.org"));
    // Saving another key leaves the bad row alone; saving that key replaces it.
    again.update(&st.store, |i| i.captive_portal_url = Some("https://c.example/".parse().unwrap())).await.unwrap();
    let raw = |k: &'static str| {
        let pool = st.store.pool().clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT value FROM setting WHERE key = ?")
                .bind(k)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(raw("library").await, "{\"dirs\":5}");
    again.update(&st.store, |i| i.library.poll_minutes = 45).await.unwrap();
    assert_ne!(raw("library").await, "{\"dirs\":5}");
}

/// The NTP override is a host name or IP literal, with an optional port in 1..=65535.
#[tokio::test]
async fn ntp_override_is_a_host_with_an_optional_port() {
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    for bad in ["a;b", ":::", "x:99999", "x:0", "x:", "-a.example", "a..example", "[2001:db8::1", "host_name"] {
        let r = st.settings.update(&st.store, |i| i.ntp_override = Some(bad.into())).await;
        assert!(r.is_err(), "{bad:?} was accepted");
    }
    for good in [
        "ntp.example.org",
        "ntp.example.org:123",
        "192.0.2.1",
        "192.0.2.1:123",
        "2001:db8::1",
        "[2001:db8::1]:123",
        "localhost",
    ] {
        let r = st.settings.update(&st.store, |i| i.ntp_override = Some(good.into())).await;
        assert!(r.is_ok(), "{good:?} was refused: {r:?}");
    }
}

/// Basic auth with the app password crosses the network in clear over http: only addresses on the
/// owner's own network may use it.
#[tokio::test]
async fn nextcloud_over_http_only_on_the_local_network() {
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    let nc = |url: &str| libreboox::settings::NextcloudAccount {
        id: "a".into(),
        label: "a".into(),
        url: url.parse().unwrap(),
        user: "u".into(),
    };
    for bad in ["http://cloud.example/", "http://203.0.113.5/", "http://[2001:db8::1]/", "http://8.8.8.8:8080/"] {
        let a = nc(bad);
        let r = st.settings.update(&st.store, move |i| i.nextcloud = vec![a]).await;
        assert!(r.is_err(), "{bad} was accepted");
    }
    for good in [
        "https://cloud.example/",
        "http://127.0.0.1:8080/",
        "http://localhost/",
        "http://192.168.1.5/",
        "http://10.0.0.2/",
        "http://172.16.4.4/",
        "http://[::1]/",
        "http://[fd00::5]/",
        "http://nextcloud.lan/",
        "http://nas.local/",
        "http://cloud.home.arpa/",
        "http://nas/",
    ] {
        let a = nc(good);
        let r = st.settings.update(&st.store, move |i| i.nextcloud = vec![a]).await;
        assert!(r.is_ok(), "{good} was refused: {r:?}");
    }
}

/// An unreadable `nextcloud` row falls back to no accounts; the start must not take that as "every
/// account was removed" and delete their app passwords.
#[tokio::test]
async fn an_unreadable_nextcloud_row_keeps_the_app_passwords() {
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    let a = libreboox::settings::NextcloudAccount {
        id: "a1".into(),
        label: "Home".into(),
        url: "https://cloud.example/".parse().unwrap(),
        user: "u".into(),
    };
    st.settings.update(&st.store, move |i| i.nextcloud = vec![a]).await.unwrap();
    st.store.set_secret(&libreboox::webdav::secret_id("a1"), "pw").await.unwrap();
    sqlx::query("UPDATE setting SET value = '[{\"id\":1}]' WHERE key = 'nextcloud'")
        .execute(st.store.pool())
        .await
        .unwrap();
    drop(st);
    let st = state(d.path()).await;
    assert!(st.settings.current().nextcloud.is_empty());
    assert!(st.settings.unreadable().contains(&"nextcloud"));
    assert_eq!(st.store.secret(&libreboox::webdav::secret_id("a1")).await.unwrap().as_deref(), Some("pw"));
}

/// Installed servers (2026.12.5 and earlier) keep these stored names although the pages say WebDAV:
/// the `nextcloud` setting key and the `nextcloud:<id>` secret id.
#[test]
fn stored_names_keep_their_legacy_spelling() {
    assert_eq!(libreboox::settings::K_NEXTCLOUD, "nextcloud");
    assert_eq!(libreboox::webdav::secret_id("a1"), "nextcloud:a1");
}

fn account(id: &str) -> libreboox::settings::NextcloudAccount {
    libreboox::settings::NextcloudAccount {
        id: id.into(),
        label: id.into(),
        url: "https://dav.example/".parse().unwrap(),
        user: "u".into(),
    }
}

fn dir(id: &str, account: &str, path: &str) -> libreboox::settings::LibraryDir {
    libreboox::settings::LibraryDir { id: id.into(), account: account.into(), path: path.into(), subfolders: false }
}

#[tokio::test]
async fn library_settings_default_and_old_json() {
    use libreboox::settings::{LibraryDir, LibrarySettings};
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    // Old stored settings have no `library` row at all.
    let lib = &st.settings.current().library;
    assert!(lib.dirs.is_empty());
    assert_eq!(lib.poll_minutes, 30);
    // A directory stored before `subfolders` existed reads as off; missing fields take defaults.
    let old: LibraryDir = serde_json::from_str(r#"{"id":"a","account":"x","path":"b"}"#).unwrap();
    assert!(!old.subfolders);
    let empty: LibrarySettings = serde_json::from_str("{}").unwrap();
    assert_eq!((empty.dirs.len(), empty.poll_minutes), (0, 30));
}

#[tokio::test]
async fn library_dir_validation() {
    use libreboox::error::Error;
    use libreboox::settings::Field;
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    st.settings.update(&st.store, |i| i.nextcloud.push(account("acc"))).await.unwrap();
    let field = |r: Result<(), Error>| match r {
        Err(Error::Invalid { field, .. }) => field,
        other => panic!("expected a refusal, got {other:?}"),
    };
    let upd = |f: Box<dyn FnOnce(&mut libreboox::settings::Integrations) + Send>| {
        let st = st.clone();
        async move { st.settings.update(&st.store, f).await }
    };
    assert_eq!(field(upd(Box::new(|i| i.library.dirs.push(dir("1", "nope", "")))).await), Field::LibraryDir);
    assert_eq!(field(upd(Box::new(|i| i.library.dirs.push(dir("1", "acc", "a/../b")))).await), Field::LibraryDir);
    assert_eq!(field(upd(Box::new(|i| i.library.dirs.push(dir("1", "acc", "a/./b")))).await), Field::LibraryDir);
    assert_eq!(field(upd(Box::new(|i| i.library.dirs.push(dir("1", "acc", ".")))).await), Field::LibraryDir);
    assert_eq!(field(upd(Box::new(|i| i.library.dirs.push(dir("1", "acc", "a\nb")))).await), Field::LibraryDir);
    assert_eq!(
        field(
            upd(Box::new(|i| {
                i.library.dirs.push(dir("1", "acc", "books"));
                i.library.dirs.push(dir("2", "acc", "books"));
            }))
            .await
        ),
        Field::LibraryDir
    );
    assert_eq!(field(upd(Box::new(|i| i.library.dirs.push(dir("", "acc", "a")))).await), Field::LibraryDir, "empty id");
    assert_eq!(
        field(
            upd(Box::new(|i| {
                i.library.dirs.push(dir("1", "acc", "a"));
                i.library.dirs.push(dir("1", "acc", "b"));
            }))
            .await
        ),
        Field::LibraryDir,
        "repeated id"
    );
    for n in [4, 1441] {
        assert_eq!(field(upd(Box::new(move |i| i.library.poll_minutes = n)).await), Field::LibraryInterval);
    }
    // Valid values are accepted and survive a restart; the refusals changed nothing.
    assert!(st.settings.current().library.dirs.is_empty());
    upd(Box::new(|i| {
        i.library.dirs.push(dir("1", "acc", ""));
        i.library.poll_minutes = 5;
    }))
    .await
    .unwrap();
    let again = Settings::load(&st.store).await.unwrap();
    assert_eq!(again.current().library.dirs.len(), 1);
    assert_eq!(again.current().library.poll_minutes, 5);
}

#[test]
fn library_paths_are_normalised() {
    use libreboox::settings::normalize_dir_path;
    for p in ["books", "/books/", "books//", " //books/ "] {
        assert_eq!(normalize_dir_path(p), "books", "{p:?}");
    }
    assert_eq!(normalize_dir_path("a//b///c/"), "a/b/c");
    assert_eq!(normalize_dir_path("/"), "");
    assert_eq!(normalize_dir_path(""), "");
}

/// Folders stored by 2026.12.7 and 2026.12.8 may carry `mode` (`read_only` or `write_back`).
/// Write-back is gone: they load as plain read-only folders and are saved without `mode`.
#[test]
fn old_write_back_folder_loads_read_only() {
    use libreboox::settings::LibrarySettings;
    let old: LibrarySettings = serde_json::from_str(
        r#"{"dirs":[{"id":"d1","account":"a","path":"Books","subfolders":false,"mode":"write_back"},{"id":"d2","account":"a","path":"Other","subfolders":true,"mode":"read_only"}],"poll_minutes":30}"#,
    )
    .unwrap();
    assert_eq!(old.dirs.len(), 2);
    assert_eq!((old.dirs[0].id.as_str(), old.dirs[0].path.as_str(), old.dirs[0].subfolders), ("d1", "Books", false));
    assert!(old.dirs[1].subfolders);
    let json = serde_json::to_value(&old).unwrap();
    assert!(json["dirs"][0].get("mode").is_none(), "{json}");
    assert_eq!(serde_json::from_value::<LibrarySettings>(json).unwrap(), old);
}

#[test]
fn dir_of_deepest_wins() {
    use libreboox::settings::{LibrarySettings, dir_of};
    let d = |id: &str, account: &str, path: &str, subfolders: bool| libreboox::settings::LibraryDir {
        subfolders,
        ..dir(id, account, path)
    };
    let lib = LibrarySettings {
        dirs: vec![
            d("root", "a", "", true),
            d("books", "a", "Books", true),
            d("deep", "a", "Books/Shared/Club", false),
            d("flat", "b", "Flat", false),
        ],
        poll_minutes: 30,
    };
    let id = |account: &str, path: &str| dir_of(&lib, account, path).map(|d| d.id.as_str());
    assert_eq!(id("a", "x.pdf"), Some("root"));
    assert_eq!(id("a", "Other/x.pdf"), Some("root"), "the root folder includes subfolders");
    assert_eq!(id("a", "Books/x.pdf"), Some("books"));
    assert_eq!(id("a", "/Books//Shared/x.pdf"), Some("books"), "paths are normalised");
    assert_eq!(id("a", "Books/Shared/Club/x.pdf"), Some("deep"), "the deepest wins");
    assert_eq!(id("a", "Books/Shared/Club/Old/x.pdf"), Some("books"), "deep has no subfolders");
    assert_eq!(id("a", "Bookshelf/x.pdf"), Some("root"), "a prefix is not a parent");
    assert_eq!(id("b", "Flat/x.pdf"), Some("flat"));
    assert_eq!(id("b", "Flat/Sub/x.pdf"), None, "not a direct child");
    assert_eq!(id("b", "x.pdf"), None);
    assert_eq!(id("c", "x.pdf"), None, "another account");
}

/// The same WebDAV account (address and user) or AI endpoint (address) cannot be added twice, and
/// no two endpoints are shown under one name. Duplicates an older release stored do not block other
/// saves.
#[tokio::test]
async fn duplicates_are_refused_but_stored_ones_do_not_block() {
    use libreboox::error::Error;
    use libreboox::settings::{AiEndpoint, Field, NextcloudAccount};
    let d = tempfile::tempdir().unwrap();
    let st = state(d.path()).await;
    let field = |r: Result<(), Error>| match r {
        Err(Error::Invalid { field, .. }) => field,
        other => panic!("expected a refusal, got {other:?}"),
    };
    let nc = |id: &str, url: &str, user: &str| NextcloudAccount {
        id: id.into(),
        label: id.into(),
        url: url.parse().unwrap(),
        user: user.into(),
    };
    let ep =
        |id: &str, name: &str, url: &str| AiEndpoint { id: id.into(), name: name.into(), url: url.parse().unwrap() };
    let a = nc("a", "https://dav.example/remote.php/dav/files/ann/", "ann");
    st.settings.update(&st.store, move |i| i.nextcloud.push(a)).await.unwrap();
    // Same address (with or without the closing slash) and user: refused. Another user: fine.
    for url in ["https://dav.example/remote.php/dav/files/ann/", "https://DAV.example/remote.php/dav/files/ann"] {
        let b = nc("b", url, "ann");
        assert_eq!(field(st.settings.update(&st.store, move |i| i.nextcloud.push(b)).await), Field::NextcloudDuplicate);
    }
    let b = nc("b", "https://dav.example/remote.php/dav/files/ann/", "ann");
    match st.settings.update(&st.store, move |i| i.nextcloud.push(b)).await {
        Err(Error::Invalid { msg, .. }) => assert_eq!(msg, "This WebDAV account is added already."),
        other => panic!("expected a refusal, got {other:?}"),
    }
    let b = nc("b", "https://dav.example/remote.php/dav/files/ann/", "bob");
    st.settings.update(&st.store, move |i| i.nextcloud.push(b)).await.unwrap();

    let e1 = ep("e1", "Home", "https://ai.example/v1");
    st.settings.update(&st.store, move |i| i.ai.endpoints.push(e1)).await.unwrap();
    let dup = ep("e2", "Other", "https://ai.example/v1/");
    assert_eq!(
        field(st.settings.update(&st.store, move |i| i.ai.endpoints.push(dup)).await),
        Field::AiEndpointDuplicate
    );
    let same_name = ep("e2", "Home", "https://two.example/v1");
    assert_eq!(
        field(st.settings.update(&st.store, move |i| i.ai.endpoints.push(same_name)).await),
        Field::AiEndpointNameTaken
    );
    // Without a name an endpoint is shown as its host: the same host needs a name.
    let e3 = ep("e3", "", "https://three.example/v1");
    st.settings.update(&st.store, move |i| i.ai.endpoints.push(e3)).await.unwrap();
    let same_host = ep("e4", "", "https://three.example/other/v1");
    assert_eq!(
        field(st.settings.update(&st.store, move |i| i.ai.endpoints.push(same_host)).await),
        Field::AiEndpointNameTaken
    );
    let named = ep("e4", "Three, other", "https://three.example/other/v1");
    st.settings.update(&st.store, move |i| i.ai.endpoints.push(named)).await.unwrap();

    // Duplicates stored before this check existed stay, and other settings still save.
    let twin =
        serde_json::to_string(&vec![nc("x", "https://dav.example/", "ann"), nc("y", "https://dav.example/", "ann")])
            .unwrap();
    sqlx::query("UPDATE setting SET value = ? WHERE key = 'nextcloud'")
        .bind(twin)
        .execute(st.store.pool())
        .await
        .unwrap();
    let again = Settings::load(&st.store).await.unwrap();
    assert_eq!(again.current().nextcloud.len(), 2);
    again.update(&st.store, |i| i.ntp_override = Some("ntp.example.org".into())).await.unwrap();
}
