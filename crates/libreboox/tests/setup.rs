#![allow(clippy::unwrap_used, clippy::expect_used)]

//! USB setup: setup sessions and codes, the step list in both encodings, reports and the setup
//! record, `signed-in`, and the owner's Set up tablet page, through the finished app.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::setup::record;
use libreboox::setup::steps::{self, Action, Expect, Mode, StepList};
use libreboox::store::Store;
use libreboox::tablet_apps::AppKind;
use serde_json::{Value, json};
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const ORIGIN: &str = "https://libreboox.test";
const INSTALL: &str = "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";
const T0: i64 = 1_800_000_000;

struct Harness {
    app: axum::Router,
    store: Store,
    /// `[app] companion_apk`: absent until a test bundles one.
    companion: PathBuf,
    data: PathBuf,
    now: Arc<AtomicI64>,
    cookie: String,
}

fn write_config(dir: &Path) -> PathBuf {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"{ORIGIN}\"\ndata_dir = {:?}\n[app]\ncompanion_apk = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:9\"\n",
        dir.join("data"),
        dir.join("companion.apk")
    );
    std::fs::write(&path, toml).unwrap();
    path
}

async fn harness(dir: &Path) -> Harness {
    let cfg = libreboox::config::load(&write_config(dir)).unwrap();
    let mut st = AppState::open(cfg).await.unwrap();
    let now = Arc::new(AtomicI64::new(T0));
    let clock = now.clone();
    st.store = st.store.clone().with_clock(Arc::new(move || clock.load(Ordering::SeqCst)));
    let store = st.store.clone();
    let password = libreboox::web::ensure_owner(st.store.pool()).await.unwrap().unwrap();
    let app = build(st).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    let mut h = Harness {
        app,
        store,
        companion: dir.join("companion.apk"),
        data: dir.join("data"),
        now,
        cookie: String::new(),
    };
    let pw: String = url::form_urlencoded::byte_serialize(password.as_bytes()).collect();
    let r = Request::post("/auth/sign-in")
        .header(header::HOST, HOST)
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("username=owner&password={pw}&next=/")))
        .unwrap();
    let res = h.send(r).await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    h.cookie = res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned();
    h
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap()
}

/// How a request authenticates.
#[derive(Clone, Copy)]
enum Auth<'a> {
    None,
    Cookie,
    Code(&'a str),
    /// A raw `Authorization` value.
    Raw(&'a str),
}

impl Harness {
    async fn send(&self, r: Request<Body>) -> Response {
        self.app.clone().oneshot(r).await.unwrap()
    }

    fn req(&self, method: Method, uri: &str, auth: Auth<'_>) -> axum::http::request::Builder {
        let mut b = Request::builder().method(method.clone()).uri(uri).header(header::HOST, HOST);
        match auth {
            Auth::None => {}
            Auth::Cookie => {
                b = b.header(header::COOKIE, &self.cookie);
                if method != Method::GET {
                    b = b.header(header::ORIGIN, ORIGIN);
                }
            }
            Auth::Code(c) => b = b.header(header::AUTHORIZATION, format!("Setup {c}")),
            Auth::Raw(v) => b = b.header(header::AUTHORIZATION, v),
        }
        b
    }

    async fn get(&self, uri: &str, auth: Auth<'_>) -> Response {
        self.send(self.req(Method::GET, uri, auth).body(Body::empty()).unwrap()).await
    }

    async fn json(&self, method: Method, uri: &str, auth: Auth<'_>, body: Option<Value>) -> (StatusCode, Value) {
        let mut b = self.req(method, uri, auth);
        if body.is_some() {
            b = b.header(header::CONTENT_TYPE, "application/json");
        }
        let res = self.send(b.body(body.map_or_else(Body::empty, |v| Body::from(v.to_string()))).unwrap()).await;
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    /// Presses **Set up tablet**: the setup code shown in the answer.
    async fn new_code(&self) -> String {
        let r = self
            .req(Method::POST, "/setup/session", Auth::Cookie)
            .header("hx-request", "true")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("mode=setup"))
            .unwrap();
        let res = self.send(r).await;
        assert_eq!(res.status(), StatusCode::OK);
        let html = text(res).await;
        let start = html.find("data-oc-copy=\"").expect("a copy button") + "data-oc-copy=\"".len();
        html[start..start + html[start..].find('"').unwrap()].to_owned()
    }

    async fn page(&self, uri: &str) -> String {
        let res = self.get(uri, Auth::Cookie).await;
        assert_eq!(res.status(), StatusCode::OK);
        let html = text(res).await;
        let findings = oc_check::check_html_for(&html, ORIGIN);
        assert!(findings.is_empty(), "{findings:?}");
        html
    }

    async fn steps(&self, mode: &str, auth: Auth<'_>) -> StepList {
        let res = self.get(&format!("/api/v1/setup/steps?mode={mode}&format=json"), auth).await;
        assert_eq!(res.status(), StatusCode::OK);
        serde_json::from_str(&text(res).await).unwrap()
    }

    /// Bundles the debug companion fixture at `companion_apk`, as install.sh would.
    async fn store_companion(&self) {
        std::fs::write(&self.companion, fixture("companion-debug.apk")).unwrap();
    }

    async fn report(&self, code: &str, body: Value) -> (StatusCode, Value) {
        self.json(Method::POST, "/api/v1/setup/report", Auth::Code(code), Some(body)).await
    }
}

async fn text(res: Response) -> String {
    String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

fn ids(l: &StepList) -> Vec<String> {
    l.steps.iter().map(|s| s.id.clone()).collect()
}

const DISABLE: [&str; 2] = ["disable-com.onyx.igetshop", "disable-com.onyx.appmarket"];
const RETHINK: [&str; 5] =
    ["install-rethinkdns", "enable-rethinkdns", "rethinkdns-vpn", "always-on-vpn", "private-dns"];

#[tokio::test]
async fn steps_per_mode_match_the_spec() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    let code = h.new_code().await;

    let setup = h.steps("setup", Auth::Code(&code)).await;
    assert_eq!(setup.version, 1);
    assert_eq!(setup.mode, Mode::Setup);
    let mut want: Vec<&str> =
        vec!["check", "install-companion", "enable-companion", "whoami", "record-guard", "grant", "provision"];
    want.extend(DISABLE);
    want.extend(["save-record", "finish", "reboot"]);
    assert_eq!(ids(&setup), want);
    // Nothing but the companion is installed, and no step sets up a VPN or DNS app (owner decision
    // 2026-12-12: the owner blocks BOOX hosts with a firewall or DNS blocker of their choice).
    let every = steps::all_steps(ORIGIN);
    assert!(
        every.iter().all(|s| !RETHINK.contains(&s.id.as_str())),
        "{:?}",
        every.iter().map(|s| &s.id).collect::<Vec<_>>()
    );
    for s in &every {
        assert!(!s.title.to_ascii_lowercase().contains("rethink"), "{}", s.id);
        for cmd in steps::commands(s) {
            for word in ["bravedns", "vpn", "private_dns"] {
                assert!(!cmd.contains(word), "{}: {cmd}", s.id);
            }
        }
        assert!(!matches!(s.action, Action::Install { app, .. } if app != AppKind::Companion), "{}", s.id);
    }

    let update = h.steps("update", Auth::Cookie).await;
    assert_eq!(
        ids(&update),
        ["check", "install-companion", "enable-companion", "whoami", "record-guard", "grant", "finish", "reboot"]
    );
    // The guard: no command of its own (the runner reads the tablet's copy and libreboox's).
    let guard = setup.steps.iter().find(|s| s.id == "record-guard").unwrap();
    assert!(matches!(guard.action, Action::Guard));
    assert!(steps::commands(guard).is_empty());
    let undo = h.steps("undo", Auth::Cookie).await;
    assert_eq!(ids(&undo), ["whoami", "restore", "save-record", "finish", "reboot"]);

    // `finish` is the last provider call of every mode, followed only by the reboot.
    for l in [&setup, &update, &undo] {
        let n = l.steps.len();
        assert!(matches!(&l.steps[n - 2].action, Action::Provider { method, .. } if method == "finish"));
        assert!(matches!(l.steps[n - 1].action, Action::Reboot { .. }));
        assert!(
            l.steps[..n - 2]
                .iter()
                .all(|s| !matches!(&s.action, Action::Provider { method, .. } if method == "finish"))
        );
    }
    // Only Setup waits for the sign-in after the reboot.
    assert!(matches!(setup.steps.last().unwrap().action, Action::Reboot { wait: true, .. }));
    assert!(matches!(update.steps.last().unwrap().action, Action::Reboot { wait: false, .. }));
    assert!(matches!(undo.steps.last().unwrap().action, Action::Reboot { wait: false, .. }));

    // Every step checks something, except the reboot (the dropped connection is its result),
    // restore (each record entry checks itself) and the record guard (the runner decides).
    for s in setup.steps.iter().chain(&update.steps).chain(&undo.steps) {
        let free = matches!(s.action, Action::Reboot { .. } | Action::Restore | Action::Guard);
        assert_eq!(s.check.expect == Expect::None, free, "{}", s.id);
    }
    // `pm` always names user 0; provision carries libreboox's URL and a placeholder for the code.
    for s in &setup.steps {
        for cmd in steps::commands(s) {
            for part in cmd.split(';') {
                if let Some(rest) = part.trim().strip_prefix("pm ")
                    && !rest.starts_with("list")
                {
                    assert!(rest.contains("--user 0"), "{}: {part}", s.id);
                }
            }
        }
    }
    let provision = setup.steps.iter().find(|s| s.id == "provision").unwrap();
    let Action::Provider { method, extras } = &provision.action else { panic!() };
    assert_eq!(method, "provision");
    let pairs: Vec<(&str, &str, &str)> =
        extras.iter().map(|e| (e.key.as_str(), e.ty.as_str(), e.value.as_str())).collect();
    assert_eq!(pairs, [("url", "s", ORIGIN), ("code", "s", steps::ENROLL_CODE)]);
    // A companion that reads `idle` after `ok=started` lost its run (process died): fail at once.
    let wait = provision.wait.as_ref().unwrap();
    assert_eq!(wait.until, "state=connected");
    assert_eq!(wait.fail, ["state=failed", "state=idle"]);
    let idle = provision.hints.iter().find(|h| h.contains == "state=idle").unwrap();
    assert_eq!(idle.say, "The companion stopped before it connected; run the command again for a fresh code.");
    let install = &setup.steps[1];
    assert!(matches!(install.action, Action::Install { app: AppKind::Companion, .. }));
    let incompatible = install.hints.iter().find(|h| h.contains == "INSTALL_FAILED_UPDATE_INCOMPATIBLE").unwrap();
    assert!(incompatible.say.contains("Undo") && incompatible.say.contains("Return"), "{}", incompatible.say);
    let (u, r) = (incompatible.say.find("Undo").unwrap(), incompatible.say.find("Return").unwrap());
    assert!(u < r, "Undo first, then Return");
}

#[tokio::test]
async fn steps_need_the_companion_apk_except_for_undo() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let code = h.new_code().await;
    let (s, v) = h.json(Method::GET, "/api/v1/setup/steps?mode=setup", Auth::Code(&code), None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(v["error"], libreboox::bundled::MISSING, "{v}");
    // A file that is not the companion is refused with its reason.
    std::fs::write(&h.companion, fixture("unsigned.apk")).unwrap();
    let (s, v) = h.json(Method::GET, "/api/v1/setup/steps?mode=update", Auth::Code(&code), None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(v["error"].as_str().unwrap().contains("not signed"), "{v}");
    assert_eq!(h.steps("undo", Auth::Code(&code)).await.mode, Mode::Undo);
    let (s, _) = h.json(Method::GET, "/api/v1/setup/steps?mode=bogus", Auth::Code(&code), None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn lines_and_json_decode_to_the_same_steps() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    let code = h.new_code().await;
    for mode in ["setup", "update", "undo"] {
        let json = h.steps(mode, Auth::Code(&code)).await;
        let res = h.get(&format!("/api/v1/setup/steps?mode={mode}&format=lines"), Auth::Code(&code)).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.headers()[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/plain"));
        let body = text(res).await;
        assert!(body.starts_with(&format!("libreboox-steps\t1\t{mode}\t{}\n", json.steps.len())), "{body}");
        let lines = steps::decode_lines(&body).unwrap();
        assert_eq!(lines, json, "{mode}");
        // One line per step after the version line; no raw tab inside a field survives.
        assert_eq!(body.lines().count(), json.steps.len() + 1);
    }
}

#[test]
fn lines_escape_tabs_newlines_and_backslashes() {
    let l = steps::list(Mode::Setup, &steps::Ctx { public_url: "https://x.test".into() });
    let mut odd = l.clone();
    odd.steps[0].title = "a\tb\nc\\d\\t".into();
    let enc = steps::encode_lines(&odd);
    assert!(enc.lines().nth(1).unwrap().contains("a\\tb\\nc\\\\d\\\\t"));
    assert_eq!(steps::decode_lines(&enc).unwrap(), odd);
    assert!(steps::decode_lines("libreboox-steps\t2\tsetup\t0\n").is_err());
    assert!(steps::decode_lines(&enc.replace("\\t", "\\q")).is_err());
    // The served lists carry no other character that needs escaping: the only escape is the `\n`
    // between a wait's fail values (field 12), each value free of TAB, LF, CR and `\`.
    let enc = steps::encode_lines(&l);
    for line in enc.lines().skip(1) {
        for (i, f) in line.split('\t').enumerate() {
            let rest = if i == 11 { f.replace("\\n", "") } else { f.to_owned() };
            assert!(!rest.contains('\\'), "{line}");
        }
    }
    assert!(enc.contains("state=failed\\nstate=idle"), "{enc}");
}

#[tokio::test]
async fn bad_expired_or_missing_setup_codes_get_401_on_every_route() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    let code = h.new_code().await;
    assert!(code.len() >= 22, "at least 128 bits: {code}");
    // Hashed at rest: the code itself is nowhere in the database.
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT code_hash FROM setup_session").fetch_all(h.store.pool()).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_ne!(rows[0], code);
    assert!(!std::fs::read(h.data.join("libreboox.sqlite")).unwrap().windows(code.len()).any(|w| w == code.as_bytes()));

    let routes: [(Method, &str, Option<Value>); 7] = [
        (Method::GET, "/api/v1/setup/steps?mode=setup", None),
        (Method::GET, "/api/v1/setup/apk/companion", None),
        (Method::POST, "/api/v1/setup/enroll-code", None),
        (
            Method::POST,
            "/api/v1/setup/report",
            Some(json!({"installationId": INSTALL, "step": "provision", "ok": true})),
        ),
        (Method::GET, &format!("/api/v1/setup/record/{INSTALL}"), None),
        (Method::GET, &format!("/api/v1/setup/signed-in/{INSTALL}"), None),
        (Method::GET, "/api/v1/setup/steps?mode=undo&format=lines", None),
    ];
    let garbage = "A".repeat(43);
    for (m, uri, body) in &routes {
        for auth in [Auth::None, Auth::Code(&garbage), Auth::Code(""), Auth::Raw("Bearer x"), Auth::Raw(&code)] {
            let (s, v) = h.json(m.clone(), uri, auth, body.clone()).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "{m} {uri}");
            assert!(v["error"].is_string(), "{m} {uri}: JSON, not HTML");
        }
        let (s, _) = h.json(m.clone(), uri, Auth::Code(&code), body.clone()).await;
        assert!(s.is_success(), "{m} {uri}: {s}");
    }
    // Still valid at 29:59, refused from 30:00 on, by both the script and a stale page.
    h.now.store(T0 + 30 * 60 - 1, Ordering::SeqCst);
    assert!(h.json(Method::GET, routes[0].1, Auth::Code(&code), None).await.0.is_success());
    h.now.store(T0 + 30 * 60, Ordering::SeqCst);
    for (m, uri, body) in &routes {
        let (s, _) = h.json(m.clone(), uri, Auth::Code(&code), body.clone()).await;
        // signed-in keeps a 10-minute grace (tested with signed-in itself).
        let want = if uri.contains("signed-in") { StatusCode::OK } else { StatusCode::UNAUTHORIZED };
        assert_eq!(s, want, "{m} {uri}");
    }
    h.now.store(T0 + 40 * 60, Ordering::SeqCst);
    for (m, uri, body) in &routes {
        let (s, _) = h.json(m.clone(), uri, Auth::Code(&code), body.clone()).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{m} {uri}");
    }
    // The owner's session still works for the browser route.
    assert!(h.json(Method::GET, routes[0].1, Auth::Cookie, None).await.0.is_success());
    // A setup code bound to an owner who no longer exists is refused.
    h.now.store(T0, Ordering::SeqCst);
    sqlx::query("UPDATE setup_session SET owner_id = 999").execute(h.store.pool()).await.unwrap();
    assert_eq!(h.json(Method::GET, routes[0].1, Auth::Code(&code), None).await.0, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_new_setup_code_invalidates_the_owners_earlier_ones() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    // Another owner's session (here: a user id that does not exist) is not this owner's to delete.
    sqlx::query("INSERT INTO setup_session (code_hash, owner_id, created_at, expires_at) VALUES ('other', 999, ?, ?)")
        .bind(T0)
        .bind(T0 + 1800)
        .execute(h.store.pool())
        .await
        .unwrap();
    let first = h.new_code().await;
    let uri = "/api/v1/setup/steps?mode=setup";
    assert!(h.json(Method::GET, uri, Auth::Code(&first), None).await.0.is_success());
    let second = h.new_code().await;
    assert_ne!(first, second);
    assert_eq!(h.json(Method::GET, uri, Auth::Code(&first), None).await.0, StatusCode::UNAUTHORIZED);
    assert!(h.json(Method::GET, uri, Auth::Code(&second), None).await.0.is_success());
    let owners: Vec<i64> = sqlx::query_scalar("SELECT owner_id FROM setup_session ORDER BY owner_id")
        .fetch_all(h.store.pool())
        .await
        .unwrap();
    assert_eq!(owners.len(), 2, "this owner's newest session and the other owner's: {owners:?}");
    assert_eq!(owners[1], 999);
}

#[tokio::test]
async fn cookie_posts_need_our_origin() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let r = Request::post("/api/v1/setup/enroll-code")
        .header(header::HOST, HOST)
        .header(header::COOKIE, &h.cookie)
        .header(header::ORIGIN, "https://evil.test")
        .body(Body::empty())
        .unwrap();
    assert_eq!(h.send(r).await.status(), StatusCode::FORBIDDEN);
    let (s, v) = h.json(Method::POST, "/api/v1/setup/enroll-code", Auth::Cookie, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn enroll_code_is_fresh_and_single_use() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let code = h.new_code().await;
    let (s, v) = h.json(Method::POST, "/api/v1/setup/enroll-code", Auth::Code(&code), None).await;
    assert_eq!(s, StatusCode::OK);
    let enroll = v["code"].as_str().unwrap().to_owned();
    let (s2, v2) = h.json(Method::POST, "/api/v1/setup/enroll-code", Auth::Code(&code), None).await;
    assert_eq!(s2, StatusCode::OK);
    assert_ne!(v2["code"], v["code"]);
    let body = json!({"code": enroll, "installationId": INSTALL, "nativeDeviceId": "n-1", "model": "Go 10.3"});
    let (s, _) = h.json(Method::POST, "/api/v1/companion/enroll", Auth::None, Some(body.clone())).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = h.json(Method::POST, "/api/v1/companion/enroll", Auth::None, Some(body)).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "single use");
    // A session hands out a bounded number of codes.
    let mut last = StatusCode::OK;
    for _ in 0..20 {
        last = h.json(Method::POST, "/api/v1/setup/enroll-code", Auth::Code(&code), None).await.0;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn apk_route_serves_the_bundled_file() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let code = h.new_code().await;
    let (s, v) = h.json(Method::GET, "/api/v1/setup/apk/companion", Auth::Code(&code), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(v["error"], libreboox::bundled::MISSING);
    for other in ["other", "rethinkdns"] {
        let (s, _) = h.json(Method::GET, &format!("/api/v1/setup/apk/{other}"), Auth::Code(&code), None).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{other}");
    }
    h.store_companion().await;
    let res = h.get("/api/v1/setup/apk/companion", Auth::Code(&code)).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_TYPE], "application/vnd.android.package-archive");
    let apk = fixture("companion-debug.apk");
    let want = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&apk));
    assert_eq!(res.headers()["x-libreboox-sha256"], want.as_str());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body.as_ref(), apk.as_slice());

    // An update replaces the file with a rename while libreboox runs: the next request serves the
    // new file with its own hash.
    let next = fixture("same-key.apk");
    let tmp = h.companion.with_extension("apk.new");
    std::fs::write(&tmp, &next).unwrap();
    std::fs::rename(&tmp, &h.companion).unwrap();
    let res = h.get("/api/v1/setup/apk/companion", Auth::Code(&code)).await;
    assert_eq!(res.status(), StatusCode::OK);
    let want = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&next));
    assert_eq!(res.headers()["x-libreboox-sha256"], want.as_str());
    assert_eq!(res.into_body().collect().await.unwrap().to_bytes().as_ref(), next.as_slice());

    // Another app's APK at companion_apk is not served.
    std::fs::write(&h.companion, fixture("no-manifest.apk")).unwrap();
    let (s, v) = h.json(Method::GET, "/api/v1/setup/apk/companion", Auth::Code(&code), None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert!(v["error"].as_str().unwrap().contains("cannot be used"), "{v}");
}

fn before_of(record: &Value, key: &str) -> Option<String> {
    record["entries"].as_array()?.iter().find(|e| e["key"] == key).map(|e| e["before"].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn reports_record_before_values_once() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    let code = h.new_code().await;
    let step = "disable-com.onyx.igetshop";
    let key = "pkg:com.onyx.igetshop";

    // Before the change: ok absent, the before value recorded.
    let (s, v) = h.report(&code, json!({"installationId": INSTALL, "step": step, "before": {key: "0"}})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(before_of(&v["record"], key).as_deref(), Some("0"));
    let (s, _) = h.report(&code, json!({"installationId": INSTALL, "step": step, "ok": true})).await;
    assert_eq!(s, StatusCode::OK);
    // Cable pulled, setup run again: the probe now sees the app disabled (3); the record keeps 0.
    let (s, v) =
        h.report(&code, json!({"installationId": INSTALL, "step": step, "ok": null, "before": {key: "3"}})).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(before_of(&v["record"], key).as_deref(), Some("0"));
    let entry = v["record"]["entries"].as_array().unwrap().iter().find(|e| e["key"] == key).unwrap().clone();
    // Entries are {key, before} only: no command travels from the tablet's copy to a runner.
    assert_eq!(entry, json!({"key": key, "before": "0"}));

    // The RethinkDNS steps of earlier versions are gone: a report naming one is refused.
    for (step, before) in [
        ("always-on-vpn", json!({"setting:secure:always_on_vpn_app": "absent"})),
        ("private-dns", json!({"setting:global:private_dns_mode": "null"})),
        ("rethinkdns-vpn", json!({"appop:com.celzero.bravedns:ACTIVATE_VPN": "default"})),
        ("install-rethinkdns", json!({})),
    ] {
        let (s, v) = h.report(&code, json!({"installationId": INSTALL, "step": step, "before": before})).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{step}: {v}");
    }
    let (_, v) = h.report(&code, json!({"installationId": INSTALL, "step": step, "ok": true})).await;
    // GET record answers the same record, as JSON and as lines.
    let (s, rec) = h.json(Method::GET, &format!("/api/v1/setup/record/{INSTALL}"), Auth::Code(&code), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(rec, v["record"]);
    let res = h.get(&format!("/api/v1/setup/record/{INSTALL}?format=lines"), Auth::Cookie).await;
    let lines = text(res).await;
    assert!(lines.starts_with(&format!("libreboox-record\t1\t{INSTALL}\t1\n")), "{lines}");
    assert!(lines.contains("\npkg:com.onyx.igetshop\t0\n"), "{lines}");
    let (s, _) =
        h.json(Method::GET, "/api/v1/setup/record/7a1c9d20-5e3b-4f8a-8b6c-0d9e8f7a6b5c", Auth::Code(&code), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn reports_are_validated() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let code = h.new_code().await;
    let bad = [
        // Unknown step, key the step does not record, malformed values, bad installation id.
        json!({"installationId": INSTALL, "step": "nope", "ok": true}),
        json!({"installationId": INSTALL, "step": "grant", "before": {"pkg:com.onyx.igetshop": "0"}}),
        json!({"installationId": INSTALL, "step": "disable-com.onyx.igetshop", "before": {"pkg:com.onyx.igetshop": "?"}}),
        json!({"installationId": INSTALL, "step": "disable-com.onyx.igetshop", "before": {"pkg:com.onyx.igetshop": "0\"b"}}),
        json!({"installationId": INSTALL, "step": "disable-com.onyx.igetshop", "before": {"setting:global:private_dns_mode": "null"}}),
        json!({"installationId": "serial-123", "step": "grant", "ok": true}),
        json!({"step": "grant", "before": {"pkg:com.onyx.igetshop": "0"}}),
        json!({"installationId": INSTALL, "step": "grant", "ok": true, "serial": "x"}),
    ];
    for b in bad {
        let (s, v) = h.report(&code, b.clone()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{b}: {v}");
        assert!(v["error"].is_string());
    }
    // Before the companion is installed there is no installation id yet: accepted, nothing stored.
    let (s, v) = h.report(&code, json!({"step": "check", "ok": true})).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["record"], Value::Null);
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM setup_record").fetch_one(h.store.pool()).await.unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn record_holds_no_hardware_identifier_fields() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    let code = h.new_code().await;
    for step in ["whoami", "grant", "provision"] {
        h.report(&code, json!({"installationId": INSTALL, "step": step, "ok": true})).await;
    }
    let (_, v) = h
        .report(&code, json!({"installationId": INSTALL, "step": "disable-com.onyx.appmarket", "before": {"pkg:com.onyx.appmarket": "0"}}))
        .await;
    let rec = &v["record"];
    assert_eq!(rec["companion"], "0.1.0 (1)", "{rec}");
    let mut keys = Vec::new();
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(o) => o.iter().for_each(|(k, x)| {
                out.push(k.to_ascii_lowercase());
                walk(x, out);
            }),
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    walk(rec, &mut keys);
    for k in &keys {
        for bad in ["serial", "mac", "imei", "android_id", "androidid", "model", "firmware", "native"] {
            assert!(!k.contains(bad), "{k}");
        }
    }
    // The tablet keeps a copy: no `"` or `\` inside any string, so `sh` can read it.
    let s = rec.to_string();
    for e in rec["entries"].as_array().unwrap() {
        assert_eq!(e.as_object().unwrap().len(), 2, "{e}");
        for f in ["key", "before"] {
            let x = e[f].as_str().unwrap();
            assert!(!x.contains('"') && !x.contains('\\') && !x.contains('\''), "{x}");
        }
    }
    assert!(s.len() < 65536);
}

async fn native_sign_in(h: &Harness, account: &str, login: &str) {
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("account", account)
        .append_pair("code", login)
        .finish();
    let r = Request::post("/api/1/users/signin")
        .header(header::HOST, HOST)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("DeviceUniqueId", "AA:BB")
        .body(Body::from(form))
        .unwrap();
    assert_eq!(h.send(r).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn signed_in_turns_true_after_a_sign_in_since_finish() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    // An earlier enrollment and sign-in of the same installation, before this setup.
    let enroll = h.store.issue_enrollment_code().await.unwrap();
    let body = json!({"code": enroll, "installationId": INSTALL, "nativeDeviceId": "n-1", "model": "Go 10.3"});
    let (s, p) = h.json(Method::POST, "/api/v1/companion/enroll", Auth::None, Some(body)).await;
    assert_eq!(s, StatusCode::OK);
    let (account, login) =
        (p["account"]["account"].as_str().unwrap().to_owned(), p["account"]["code"].as_str().unwrap().to_owned());
    native_sign_in(&h, &account, &login).await;

    h.now.store(T0 + 100, Ordering::SeqCst);
    let code = h.new_code().await;
    let uri = format!("/api/v1/setup/signed-in/{INSTALL}");
    // No record, no finish yet: false, whatever the device did before.
    let (s, v) = h.json(Method::GET, &uri, Auth::Code(&code), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v, json!({"signedIn": false}));
    h.report(&code, json!({"installationId": INSTALL, "step": "provision", "ok": true})).await;
    h.now.store(T0 + 150, Ordering::SeqCst);
    native_sign_in(&h, &account, &login).await;
    assert_eq!(h.json(Method::GET, &uri, Auth::Code(&code), None).await.1, json!({"signedIn": false}), "before finish");
    h.now.store(T0 + 160, Ordering::SeqCst);
    h.report(&code, json!({"installationId": INSTALL, "step": "finish", "ok": true})).await;
    assert_eq!(h.json(Method::GET, &uri, Auth::Cookie, None).await.1, json!({"signedIn": false}));
    let other = format!("/api/v1/setup/signed-in/{}", "7a1c9d20-5e3b-4f8a-8b6c-0d9e8f7a6b5c");
    assert_eq!(h.json(Method::GET, &other, Auth::Code(&code), None).await.1, json!({"signedIn": false}));

    h.now.store(T0 + 200, Ordering::SeqCst);
    native_sign_in(&h, &account, &login).await;
    assert_eq!(h.json(Method::GET, &uri, Auth::Code(&code), None).await.1, json!({"signedIn": true}));
    assert_eq!(h.json(Method::GET, &uri, Auth::Cookie, None).await.1, json!({"signedIn": true}));

    // The setup code keeps working on this read-only route for 10 minutes past its 30.
    h.now.store(T0 + 100 + 30 * 60 + 9 * 60, Ordering::SeqCst);
    assert_eq!(h.json(Method::GET, &uri, Auth::Code(&code), None).await.0, StatusCode::OK);
    let (s, _) = h.json(Method::GET, "/api/v1/setup/steps?mode=undo", Auth::Code(&code), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "only signed-in has the grace");
    h.now.store(T0 + 100 + 40 * 60, Ordering::SeqCst);
    assert_eq!(h.json(Method::GET, &uri, Auth::Code(&code), None).await.0, StatusCode::UNAUTHORIZED);
}

#[test]
fn provider_extras_survive_the_device_shell() {
    // The runner's quoting: `:` → `\:`, then `'` → `'\''`, then the whole `key:type:value` in single quotes.
    let record = json!({"version": 1, "installationId": INSTALL, "companion": "1.0 'beta' (2)", "createdAt": 1,
        "updatedAt": 2, "entries": [{"key": "setting:global:private_dns_specifier", "before": "=dns.example:853"}],
        "steps": [{"id": "finish", "ok": true, "at": 3}]})
    .to_string();
    for (key, value) in [("url", "https://libreboox.example.org:8443"), ("record", record.as_str())] {
        let arg = steps::quote_extra(key, "s", value);
        let out = std::process::Command::new("sh").arg("-c").arg(format!("printf '%s' {arg}")).output().unwrap();
        let got = String::from_utf8(out.stdout).unwrap();
        assert_eq!(got, format!("{key}:s:{}", value.replace(':', "\\:")));
    }
}

/// The keys an earlier version's RethinkDNS steps recorded (`rethinkdns-vpn`, `always-on-vpn`,
/// `private-dns`), as a stock tablet had them.
const OLD_RETHINK_ENTRIES: [(&str, &str, &str); 4] = [
    ("rethinkdns-vpn", "appop:com.celzero.bravedns:ACTIVATE_VPN", "default"),
    ("always-on-vpn", "setting:secure:always_on_vpn_app", "absent"),
    ("always-on-vpn", "setting:secure:always_on_vpn_lockdown", "absent"),
    ("private-dns", "setting:global:private_dns_mode", "null"),
];

#[tokio::test]
async fn an_old_record_with_rethinkdns_keys_is_still_undone_in_full() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    let code = h.new_code().await;
    let id = INSTALL;
    // Today's steps: the record's copy goes to the tablet at save-record.
    h.report(&code, json!({"installationId": id, "step": "provision", "ok": true})).await;
    for p in ["com.onyx.igetshop", "com.onyx.appmarket"] {
        let k = format!("pkg:{p}");
        h.report(&code, json!({"installationId": id, "step": format!("disable-{p}"), "before": {k: "0"}})).await;
        h.report(&code, json!({"installationId": id, "step": format!("disable-{p}"), "ok": true})).await;
    }
    let (_, first) = h.json(Method::GET, &format!("/api/v1/setup/record/{id}"), Auth::Code(&code), None).await;
    let stale: record::SetupRecord = serde_json::from_value(first).unwrap();
    // An earlier version's RethinkDNS steps wrote more keys into the stored record (and the run
    // was cut before save-record). libreboox no longer accepts such reports, so they go to the store.
    for (step, key, before) in OLD_RETHINK_ENTRIES {
        let change = record::Change { step, ok: None, before: vec![(key.into(), before.into())], companion: None };
        h.store.apply_report(id, change).await.unwrap().unwrap();
    }
    let (s, server) = h.json(Method::GET, &format!("/api/v1/setup/record/{id}"), Auth::Code(&code), None).await;
    assert_eq!(s, StatusCode::OK);
    let server: record::SetupRecord = serde_json::from_value(server).unwrap();
    assert_eq!(server.entries.len(), 6);
    // Its canonical form is still a valid tablet copy (the runners accept it offline).
    let fresh = record::parse_tablet_copy(&record::canonical(&server), id).unwrap();
    assert!(ere_matches(&record::canonical(&fresh)));
    for tablet in [Some(&stale), Some(&fresh), None] {
        let plan = record::restore_plan(Some(&server), tablet).unwrap();
        assert_eq!(plan.len(), 6, "{plan:?}");
    }
    let plan = record::restore_plan(None, Some(&fresh)).unwrap();
    let undo = |k: &str| {
        let e = plan.iter().find(|e| e.key == k).unwrap();
        record::undo_for(&e.key, &e.before).unwrap()
    };
    assert_eq!(
        undo("appop:com.celzero.bravedns:ACTIVATE_VPN"),
        "appops set com.celzero.bravedns ACTIVATE_VPN default; o=$(appops get com.celzero.bravedns ACTIVATE_VPN); case $o in *'ACTIVATE_VPN: default'*|*'No operations'*) echo LBX_OK;; esac"
    );
    assert!(undo("setting:secure:always_on_vpn_app").starts_with("settings delete secure always_on_vpn_app"));
    assert!(undo("setting:secure:always_on_vpn_lockdown").starts_with("settings delete secure always_on_vpn_lockdown"));
    assert!(undo("setting:global:private_dns_mode").starts_with("settings put global private_dns_mode null"));

    // A restore report may name those keys; a successful one clears them all.
    let failed = json!(["appop:com.celzero.bravedns:ACTIVATE_VPN", "setting:secure:always_on_vpn_app"]);
    let (s, v) = h.report(&code, json!({"installationId": id, "step": "restore", "ok": false, "failed": failed})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["record"]["entries"].as_array().unwrap().len(), 6, "a failed restore keeps them");
    let (_, v) = h.report(&code, json!({"installationId": id, "step": "restore", "ok": true})).await;
    assert_eq!(v["record"]["entries"], json!([]));
}

#[tokio::test]
async fn update_never_creates_a_record() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    let code = h.new_code().await;
    for step in ["check", "install-companion", "enable-companion", "whoami", "grant", "finish"] {
        let (s, v) = h.report(&code, json!({"installationId": INSTALL, "step": step, "ok": true})).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["record"], Value::Null, "{step}");
    }
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM setup_record").fetch_one(h.store.pool()).await.unwrap();
    assert_eq!(n, 0);
    // With a record (set up over USB before), an update's grant writes the companion version.
    h.report(&code, json!({"installationId": INSTALL, "step": "provision", "ok": true})).await;
    sqlx::query("UPDATE setup_record SET record = json_set(record, '$.companion', NULL)")
        .execute(h.store.pool())
        .await
        .unwrap();
    let (_, v) = h.report(&code, json!({"installationId": INSTALL, "step": "grant", "ok": true})).await;
    assert_eq!(v["record"]["companion"], "0.1.0 (1)");
}

#[tokio::test]
async fn setup_page_shows_code_command_and_runner_slot() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let r = h.req(Method::GET, "/setup", Auth::None).header(header::ACCEPT, "text/html").body(Body::empty()).unwrap();
    assert!(h.send(r).await.status().is_redirection(), "sign-in first");
    let page = h.page("/setup").await;
    assert!(page.contains("Set up tablet"));
    assert!(page.contains("id=\"setup-runner\""));
    assert!(page.contains("data-mode=\"setup\""));
    assert!(page.contains("com.onyx.igetshop") && page.contains("com.onyx.appmarket"), "list shown before running");
    assert!(page.contains("This libreboox has no companion bundled"), "no companion bundled yet: {page}");
    assert!(!page.contains("RethinkDNS"), "{page}");
    // The block list moved to Integrations.
    assert!(!page.contains("href=\"/blocklist.txt\""), "{page}");
    // The modes are tabs (links with aria-current), not buttons; one primary: the browser runner's.
    assert!(page.contains("<nav class=\"lb-tabs\" aria-label=\"Mode\">"), "{page}");
    assert!(page.contains("<a href=\"/setup?mode=setup\" aria-current=\"page\">Set up</a>"), "{page}");
    assert!(page.contains("<a href=\"/setup?mode=update\">Update the companion</a>"), "{page}");
    assert!(page.contains("<a href=\"/setup?mode=undo\">Undo</a>"), "{page}");
    assert!(!page.contains("href=\"/setup?mode=update\" class"), "{page}");
    assert_eq!(page.matches("oc-btn--primary").count(), 1, "{page}");
    assert!(page.contains("id=\"runner-go\" class=\"oc-btn oc-btn--primary\">Set up</button>"), "{page}");
    assert!(page.contains("/_libreboox/") && page.contains("setup.css"), "the tab styles: {page}");
    // The browser route leads; everything else is behind a disclosure, the command line last.
    let lead = page.find("Turn on USB debugging on the tablet, plug it in, press Set up.").expect("the lead line");
    let first_details = page.find("<details").unwrap();
    assert!(lead < first_details, "{page}");
    for summary in [
        "Before you plug the tablet in",
        "What setup changes",
        "If the tablet does not connect",
        "Command line (Firefox)",
    ] {
        assert!(page.contains(&format!("<summary>{summary}</summary>")), "{summary}: {page}");
    }
    assert!(page.find("<summary>Command line (Firefox)</summary>").unwrap() < page.find("Create setup code").unwrap());
    assert!(!page.contains(">Set up tablet</button>"), "the code button is not named like the runner's: {page}");
    let undo = h.page("/setup?mode=undo").await;
    assert!(undo.contains("data-mode=\"undo\""));
    assert!(undo.contains("<a href=\"/setup?mode=undo\" aria-current=\"page\">Undo</a>"), "{undo}");
    assert!(undo.contains("<summary>What Undo changes</summary>") && undo.contains("press Undo."), "{undo}");
    assert!(!undo.contains("no companion bundled"), "Undo needs no companion");
    h.store_companion().await;
    let page = h.page("/setup?mode=update").await;
    assert!(!page.contains("no companion bundled"), "{page}");
    assert!(page.contains("version 0.1.0 (1)"), "{page}");

    let code = h.new_code().await;
    let r = h
        .req(Method::POST, "/setup/session", Auth::Cookie)
        .header("hx-request", "true")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("mode=update"))
        .unwrap();
    let frag = text(h.send(r).await).await;
    assert!(frag.contains(&format!("sh libreboox-setup.sh {ORIGIN} ")), "{frag}");
    assert!(frag.contains(" update"), "{frag}");
    assert!(frag.contains("href=\"/setup/libreboox-setup.sh\""), "{frag}");
    assert!(frag.contains("30 minutes"));
    assert!(frag.contains("LIBREBOOX_SETUP_CODE="), "the env-var alternative: {frag}");
    // The env form (code out of the process list) comes first, the argv form second.
    let env_at = frag.find("LIBREBOOX_SETUP_CODE=").unwrap();
    let argv_at = frag.find(&format!(">sh libreboox-setup.sh {ORIGIN} ")).expect("the argv form");
    assert!(env_at < argv_at, "{frag}");
    assert!(!frag.contains(&code), "each press makes a new code");
    // The code is not in the page itself (only in the answer to the press).
    assert!(!h.page("/setup").await.contains(&code));
}

#[tokio::test]
async fn devices_page_shows_the_setup_record_and_undo() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    let enroll = h.store.issue_enrollment_code().await.unwrap();
    let body = json!({"code": enroll, "installationId": INSTALL, "nativeDeviceId": "n-1", "model": "Go 10.3"});
    assert_eq!(h.json(Method::POST, "/api/v1/companion/enroll", Auth::None, Some(body)).await.0, StatusCode::OK);
    let page = h.page("/devices").await;
    assert!(!page.contains("/setup?mode=undo"));
    let code = h.new_code().await;
    h.report(&code, json!({"installationId": INSTALL, "step": "provision", "ok": true})).await;
    for p in ["com.onyx.igetshop", "com.onyx.appmarket"] {
        let k = format!("pkg:{p}");
        h.report(&code, json!({"installationId": INSTALL, "step": format!("disable-{p}"), "before": {k: "0"}})).await;
    }
    let page = h.page("/devices").await;
    assert!(page.contains("companion 0.1.0 (1)"), "{page}");
    assert!(page.contains("2 apps disabled"), "{page}");
    assert!(page.contains("href=\"/setup?mode=undo\""), "{page}");
}

/// Whether `text` matches the tablet-copy pattern as a whole line, by `grep -Ex` (what the script uses).
fn ere_matches(text: &str) -> bool {
    std::process::Command::new("grep")
        .arg("-Ex")
        .arg(record::TABLET_PATTERN)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .and_then(|mut c| {
            use std::io::Write;
            c.stdin.take().unwrap().write_all(text.as_bytes())?;
            c.wait()
        })
        .unwrap()
        .success()
}

fn sample_record() -> record::SetupRecord {
    serde_json::from_value(json!({"version": 1, "installationId": INSTALL, "companion": "0.1.0 (1)",
        "createdAt": T0, "updatedAt": T0 + 5,
        "entries": [{"key": "pkg:com.onyx.igetshop", "before": "0"},
                    {"key": "setting:global:private_dns_specifier", "before": "=dns.example:853"},
                    {"key": "appop:com.celzero.bravedns:ACTIVATE_VPN", "before": "default"}],
        "steps": [{"id": "disable-com.onyx.igetshop", "ok": true, "at": T0 + 1}]}))
    .unwrap()
}

#[test]
fn tablet_copy_is_canonical_and_matches_the_pattern() {
    let r = sample_record();
    let c = record::canonical(&r);
    assert!(
        c.starts_with(&format!("{{\"version\":1,\"installationId\":\"{INSTALL}\",\"companion\":\"0.1.0 (1)\",")),
        "{c}"
    );
    assert!(!c.contains(' ') || c.contains("0.1.0 (1)"));
    assert!(!c.contains('\\'));
    assert!(ere_matches(&c), "{c}");
    assert_eq!(record::parse_tablet_copy(&c, INSTALL).unwrap(), r);
    let empty = record::canonical(
        &serde_json::from_value(json!({"version": 1, "installationId": INSTALL,
        "companion": null, "createdAt": 1, "updatedAt": 1, "entries": [], "steps": []}))
        .unwrap(),
    );
    assert!(ere_matches(&empty), "{empty}");

    let tampered = [
        // A key smuggled into another field.
        c.replace("0.1.0 (1)", "x\\\",\\\"key\\\":\\\"pkg:evil"),
        c.replace("\"companion\":\"0.1.0 (1)\"", "\"companion\":\"pkg:a b{\""),
        // Reordered fields, whitespace.
        c.replacen(
            "\"key\":\"pkg:com.onyx.igetshop\",\"before\":\"0\"",
            "\"before\":\"0\",\"key\":\"pkg:com.onyx.igetshop\"",
            1,
        ),
        c.replace(",\"entries\"", ", \"entries\""),
        // Anything outside the grammar, another version, trailing data.
        c.replace("\"before\":\"0\"", "\"before\":\"0;reboot\""),
        c.replace("\"version\":1", "\"version\":2"),
        format!("{c}x"),
    ];
    for t in &tampered {
        assert!(!ere_matches(t) || record::parse_tablet_copy(t, INSTALL).is_err(), "{t}");
        assert!(record::parse_tablet_copy(t, INSTALL).is_err(), "{t}");
    }
    for t in &tampered[..4] {
        assert!(!ere_matches(t), "the pattern alone refuses it: {t}");
    }
    // A duplicate key passes the pattern; runners refuse it separately.
    let dup = c.replace(
        "{\"key\":\"pkg:com.onyx.igetshop\",\"before\":\"0\"}",
        "{\"key\":\"pkg:com.onyx.igetshop\",\"before\":\"0\"},{\"key\":\"pkg:com.onyx.igetshop\",\"before\":\"1\"}",
    );
    assert!(ere_matches(&dup));
    assert!(record::parse_tablet_copy(&dup, INSTALL).unwrap_err().contains("duplicate"));
    // Another tablet's copy is refused.
    assert!(record::parse_tablet_copy(&c, "7a1c9d20-5e3b-4f8a-8b6c-0d9e8f7a6b5c").is_err());
}

#[test]
fn restore_plan_validates_everything_first_and_orders_entries() {
    let server = sample_record();
    let mut tablet = server.clone();
    tablet.entries.retain(|e| e.key != "pkg:com.onyx.igetshop");
    tablet.entries.push(record::Entry { key: "pkg:com.zzz".into(), before: "1".into() });
    tablet.entries.push(record::Entry { key: "pkg:com.aaa".into(), before: "0".into() });
    tablet.entries[0].before = "null".into();
    let plan = record::restore_plan(Some(&server), Some(&tablet)).unwrap();
    let keys: Vec<(&str, &str)> = plan.iter().map(|e| (e.key.as_str(), e.before.as_str())).collect();
    assert_eq!(
        keys,
        [
            ("pkg:com.onyx.igetshop", "0"),
            ("setting:global:private_dns_specifier", "null"),
            ("appop:com.celzero.bravedns:ACTIVATE_VPN", "default"),
            ("pkg:com.aaa", "0"),
            ("pkg:com.zzz", "1"),
        ]
    );
    let mut bad = tablet.clone();
    bad.entries.push(record::Entry { key: "pkg:x".into(), before: "9".into() });
    assert_eq!(record::restore_plan(Some(&server), Some(&bad)).unwrap_err(), record::Refused::Bad("pkg:x".into()));
    assert_eq!(record::restore_plan(None, None).unwrap_err(), record::Refused::Nothing);
    assert_eq!(record::restore_plan(None, Some(&tablet)).unwrap().len(), 4, "offline: the tablet's copy alone");
}

#[tokio::test]
async fn record_answers_are_canonical_text() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    let code = h.new_code().await;
    let body = json!({"installationId": INSTALL, "step": "disable-com.onyx.igetshop", "before": {"pkg:com.onyx.igetshop": "0"}});
    let r = h
        .req(Method::POST, "/api/v1/setup/report", Auth::Code(&code))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let answer = text(h.send(r).await).await;
    let rec = answer.strip_prefix("{\"record\":").and_then(|s| s.strip_suffix('}')).unwrap();
    assert!(ere_matches(rec), "{rec}");
    assert_eq!(rec, record::canonical(&record::parse_tablet_copy(rec, INSTALL).unwrap()));
    let got = text(h.get(&format!("/api/v1/setup/record/{INSTALL}"), Auth::Code(&code)).await).await;
    assert_eq!(got, rec);
    // A restore report may list the keys whose undo failed.
    let (s, _) = h
        .report(
            &code,
            json!({"installationId": INSTALL, "step": "restore", "ok": false, "failed": ["pkg:com.onyx.igetshop"]}),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) =
        h.report(&code, json!({"installationId": INSTALL, "step": "restore", "ok": false, "failed": ["a b"]})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (_, v) = h.report(&code, json!({"step": "check", "ok": true})).await;
    assert_eq!(v, json!({"record": null}));
}
