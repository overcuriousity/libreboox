#![allow(clippy::unwrap_used, clippy::expect_used)]

//! USB setup: setup sessions and codes, the step list in both encodings, reports and what libreboox
//! keeps per tablet, `signed-in`, and the owner's Set up tablet page, through the finished app.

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
    assert_eq!(setup.version, 2);
    assert_eq!(setup.mode, Mode::Setup);
    let mut want: Vec<&str> = vec!["check", "install-companion", "enable-companion", "whoami", "grant", "provision"];
    want.extend(DISABLE);
    want.extend(["finish", "reboot"]);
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
    assert_eq!(ids(&update), ["check", "install-companion", "enable-companion", "whoami", "grant", "finish", "reboot"]);
    // No Undo any more (owner decision 2026-12-14): the companion's Unenroll is the only way back.
    let (s, _) = h.json(Method::GET, "/api/v1/setup/steps?mode=undo", Auth::Cookie, None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    // `finish` is the last provider call of every mode, followed only by the reboot.
    for l in [&setup, &update] {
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

    // Every step checks something, except the reboot (the dropped connection is its result).
    for s in setup.steps.iter().chain(&update.steps) {
        let free = matches!(s.action, Action::Reboot { .. });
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
    assert_eq!(idle.say, "The companion stopped before it connected. Run setup again.");
    assert_eq!(wait.timeout_secs, 180, "enroll and connect get three minutes");
    // Only a genuinely connected companion is done early; its other refusals fail with a hint.
    assert_eq!(provision.done_if, "reason=connected-already");
    let say = |c: &str| provision.hints.iter().find(|h| h.contains == c).map(|h| h.say.as_str()).unwrap_or_default();
    assert!(say("reason=needs-unenroll").contains("press Unenroll"));
    assert!(say("forgotten=true").starts_with("libreboox no longer knows this tablet."));
    for c in ["reason=powersync-installed", "failed:error_uninstall_powersync"] {
        assert!(say(c).contains("Uninstall it") && !say(c).contains("Return"), "{c}");
    }
    // Other failure keys of the companion's that contain "powersync" get the generic hint.
    assert!(!provision.hints.iter().any(|h| h.contains == "powersync"));
    let at = |c: &str| provision.hints.iter().position(|h| h.contains == c).unwrap();
    assert!(at("forgotten=true") < at("reason=needs-unenroll"), "the more specific hint first");
    let install = &setup.steps[1];
    assert!(matches!(install.action, Action::Install { app: AppKind::Companion, .. }));
    let incompatible = install.hints.iter().find(|h| h.contains == "INSTALL_FAILED_UPDATE_INCOMPATIBLE").unwrap();
    assert!(incompatible.say.contains("Unenroll") && !incompatible.say.contains("Undo"), "{}", incompatible.say);
}

#[test]
fn grant_allows_vpn() {
    // The companion's DNS filter needs no consent tap, but USB setup does not start it (owner:
    // off after setup).
    let g = steps::all_steps(ORIGIN).into_iter().find(|s| s.id == "grant").unwrap();
    let c = "dev.overcuriousity.libreboox.companion";
    let Action::Shell { cmd } = &g.action else { panic!("grant is a shell step") };
    assert!(cmd.contains(&format!("appops set {c} ACTIVATE_VPN allow")), "{cmd}");
    assert!(
        g.check.cmd.contains(&format!("appops get {c} ACTIVATE_VPN | grep -q 'ACTIVATE_VPN: allow'")),
        "{}",
        g.check.cmd
    );
}

#[tokio::test]
async fn steps_need_the_companion_apk() {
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
    let (s, _) = h.json(Method::GET, "/api/v1/setup/steps?mode=bogus", Auth::Code(&code), None).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn lines_and_json_decode_to_the_same_steps() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    let code = h.new_code().await;
    for mode in ["setup", "update"] {
        let json = h.steps(mode, Auth::Code(&code)).await;
        let res = h.get(&format!("/api/v1/setup/steps?mode={mode}&format=lines"), Auth::Code(&code)).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(res.headers()[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/plain"));
        let body = text(res).await;
        assert!(body.starts_with(&format!("libreboox-steps\t2\t{mode}\t{}\n", json.steps.len())), "{body}");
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
    assert!(steps::decode_lines("libreboox-steps\t3\tsetup\t0\n").is_err());
    assert!(steps::decode_lines("libreboox-steps\t1\tsetup\t0\n").is_err(), "version 1 carried the record field");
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

    let routes: [(Method, &str, Option<Value>); 5] = [
        (Method::GET, "/api/v1/setup/steps?mode=setup", None),
        (Method::GET, "/api/v1/setup/apk/companion", None),
        (Method::POST, "/api/v1/setup/enroll-code", None),
        (
            Method::POST,
            "/api/v1/setup/report",
            Some(json!({"installationId": INSTALL, "step": "provision", "ok": true})),
        ),
        (Method::GET, &format!("/api/v1/setup/signed-in/{INSTALL}"), None),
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
async fn several_setup_codes_stay_open_for_tablets_set_up_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    // Another owner's session (here: a user id that does not exist) is never touched.
    sqlx::query("INSERT INTO setup_session (code_hash, owner_id, created_at, expires_at) VALUES ('other', 999, ?, ?)")
        .bind(T0)
        .bind(T0 + 1800)
        .execute(h.store.pool())
        .await
        .unwrap();
    let uri = "/api/v1/setup/steps?mode=setup";
    let first = h.new_code().await;
    let second = h.new_code().await;
    assert_ne!(first, second);
    assert!(h.json(Method::GET, uri, Auth::Code(&first), None).await.0.is_success(), "the first run goes on");
    assert!(h.json(Method::GET, uri, Auth::Code(&second), None).await.0.is_success());
    // Each still counts its own enrollment codes.
    assert_eq!(h.json(Method::POST, "/api/v1/setup/enroll-code", Auth::Code(&first), None).await.0, StatusCode::OK);
    // Only the newest OPEN_MAX stay open.
    for _ in 0..libreboox::setup::session::OPEN_MAX - 1 {
        h.new_code().await;
    }
    assert_eq!(h.json(Method::GET, uri, Auth::Code(&first), None).await.0, StatusCode::UNAUTHORIZED);
    assert!(h.json(Method::GET, uri, Auth::Code(&second), None).await.0.is_success());
    let mine: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM setup_session WHERE owner_id <> 999")
        .fetch_one(h.store.pool())
        .await
        .unwrap();
    assert_eq!(mine, libreboox::setup::session::OPEN_MAX);
    let other: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM setup_session WHERE owner_id = 999")
        .fetch_one(h.store.pool())
        .await
        .unwrap();
    assert_eq!(other, 1);
    // Expired codes go when the next one is made.
    h.now.store(T0 + 31 * 60, Ordering::SeqCst);
    h.new_code().await;
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM setup_session").fetch_one(h.store.pool()).await.unwrap();
    assert_eq!(left, 1);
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

#[tokio::test]
async fn reports_answer_no_content_and_refuse_the_old_steps() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    let code = h.new_code().await;
    let (s, v) =
        h.report(&code, json!({"installationId": INSTALL, "step": "disable-com.onyx.igetshop", "ok": true})).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{v}");
    // Steps of earlier versions (RethinkDNS, the record guard, its copy, Undo's restore) are gone.
    for step in [
        "always-on-vpn",
        "private-dns",
        "rethinkdns-vpn",
        "install-rethinkdns",
        "record-guard",
        "save-record",
        "restore",
    ] {
        let (s, v) = h.report(&code, json!({"installationId": INSTALL, "step": step, "ok": true})).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{step}: {v}");
    }
}

#[tokio::test]
async fn reports_are_validated() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    let code = h.new_code().await;
    let bad = [
        // Unknown step, before values (no record any more), bad installation id, unknown fields.
        json!({"installationId": INSTALL, "step": "nope", "ok": true}),
        json!({"installationId": INSTALL, "step": "disable-com.onyx.igetshop", "before": {"pkg:com.onyx.igetshop": "0"}}),
        json!({"installationId": INSTALL, "step": "restore", "ok": false, "failed": []}),
        json!({"installationId": "serial-123", "step": "grant", "ok": true}),
        json!({"installationId": INSTALL, "step": "grant", "ok": true, "serial": "x"}),
    ];
    for b in bad {
        let (s, v) = h.report(&code, b.clone()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{b}: {v}");
        assert!(v["error"].is_string());
    }
    // Before the companion is installed there is no installation id yet: accepted, nothing stored.
    let (s, _) = h.report(&code, json!({"step": "check", "ok": true})).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM setup_info").fetch_one(h.store.pool()).await.unwrap();
    assert_eq!(n, 0);
}

/// libreboox keeps the companion version and times only: nothing that identifies the hardware.
#[tokio::test]
async fn setup_info_holds_the_companion_version_only() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    let code = h.new_code().await;
    // Provision (done early or not) and grant say nothing about the version; whoami, right after
    // the install, does.
    for step in ["grant", "provision"] {
        h.report(&code, json!({"installationId": INSTALL, "step": step, "ok": true})).await;
    }
    assert_eq!(h.store.setup_info(INSTALL).await.unwrap().unwrap().companion, None);
    h.report(&code, json!({"installationId": INSTALL, "step": "whoami", "ok": false})).await;
    assert_eq!(h.store.setup_info(INSTALL).await.unwrap().unwrap().companion, None);
    h.report(&code, json!({"installationId": INSTALL, "step": "whoami", "ok": true})).await;
    let info = h.store.setup_info(INSTALL).await.unwrap().unwrap();
    assert_eq!(info.companion.as_deref(), Some("0.1.0 (1)"));
    assert_eq!(info.finished_at, None);
    let cols: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_table_info('setup_info')").fetch_all(h.store.pool()).await.unwrap();
    assert_eq!(cols, ["installation_id", "companion", "updated_at", "finished_at"]);
}

/// A BOOX sign-in; its bearer.
async fn native_sign_in(h: &Harness, account: &str, login: &str) -> String {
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
    let res = h.send(r).await;
    assert_eq!(res.status(), StatusCode::OK);
    let v: Value = serde_json::from_str(&text(res).await).unwrap();
    v["data"]["token"].as_str().expect("a bearer").to_owned()
}

/// A request the apps make with their bearer (here `users/me`).
async fn native_request(h: &Harness, bearer: &str) {
    let r = Request::get("/api/1/users/me")
        .header(header::HOST, HOST)
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(h.send(r).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn signed_in_turns_true_once_the_tablet_uses_its_bearer_after_finish() {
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
    // The companion signs in while it connects, before finish; the bearer stays valid for 180 days.
    h.now.store(T0 + 150, Ordering::SeqCst);
    let bearer = native_sign_in(&h, &account, &login).await;
    native_request(&h, &bearer).await;
    assert_eq!(h.json(Method::GET, &uri, Auth::Code(&code), None).await.1, json!({"signedIn": false}), "before finish");
    h.now.store(T0 + 160, Ordering::SeqCst);
    h.report(&code, json!({"installationId": INSTALL, "step": "finish", "ok": true})).await;
    assert_eq!(h.json(Method::GET, &uri, Auth::Cookie, None).await.1, json!({"signedIn": false}));
    let other = format!("/api/v1/setup/signed-in/{}", "7a1c9d20-5e3b-4f8a-8b6c-0d9e8f7a6b5c");
    assert_eq!(h.json(Method::GET, &other, Auth::Code(&code), None).await.1, json!({"signedIn": false}));

    // After the restart the apps use that bearer without signing in again: that counts.
    h.now.store(T0 + 200, Ordering::SeqCst);
    native_request(&h, &bearer).await;
    assert_eq!(h.json(Method::GET, &uri, Auth::Code(&code), None).await.1, json!({"signedIn": true}));
    assert_eq!(h.json(Method::GET, &uri, Auth::Cookie, None).await.1, json!({"signedIn": true}));

    // The setup code keeps working on this read-only route for 10 minutes past its 30.
    h.now.store(T0 + 100 + 30 * 60 + 9 * 60, Ordering::SeqCst);
    assert_eq!(h.json(Method::GET, &uri, Auth::Code(&code), None).await.0, StatusCode::OK);
    let (s, _) = h.json(Method::GET, "/api/v1/setup/steps?mode=update", Auth::Code(&code), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "only signed-in has the grace");
    h.now.store(T0 + 100 + 40 * 60, Ordering::SeqCst);
    assert_eq!(h.json(Method::GET, &uri, Auth::Code(&code), None).await.0, StatusCode::UNAUTHORIZED);
}

#[test]
fn provider_extras_survive_the_device_shell() {
    // The runner's quoting: `:` → `\:`, then `'` → `'\''`, then the whole `key:type:value` in single quotes.
    for (key, value) in [("url", "https://libreboox.example.org:8443"), ("note", "1.0 'beta' (2) a:b \"c\"")] {
        let arg = steps::quote_extra(key, "s", value);
        let out = std::process::Command::new("sh").arg("-c").arg(format!("printf '%s' {arg}")).output().unwrap();
        let got = String::from_utf8(out.stdout).unwrap();
        assert_eq!(got, format!("{key}:s:{}", value.replace(':', "\\:")));
    }
}

/// Update writes the companion version too (its grant runs after the install).
#[tokio::test]
async fn update_notes_the_companion_version() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    let code = h.new_code().await;
    for step in ["check", "install-companion", "enable-companion", "whoami", "grant", "finish"] {
        let (s, _) = h.report(&code, json!({"installationId": INSTALL, "step": step, "ok": true})).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{step}");
    }
    let info = h.store.setup_info(INSTALL).await.unwrap().unwrap();
    assert_eq!(info.companion.as_deref(), Some("0.1.0 (1)"));
    assert_eq!(info.finished_at, Some(T0));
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
    assert!(!page.contains("mode=undo") && !page.contains(">Undo<"), "{page}");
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
    // An old Undo link lands on Setup; the way back is the companion's Unenroll.
    let old = h.page("/setup?mode=undo").await;
    assert!(old.contains("data-mode=\"setup\""), "{old}");
    assert!(old.contains("use Unenroll in the companion"), "{old}");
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
async fn devices_page_shows_the_usb_setup() {
    let dir = tempfile::tempdir().unwrap();
    let h = harness(dir.path()).await;
    h.store_companion().await;
    let enroll = h.store.issue_enrollment_code().await.unwrap();
    let body = json!({"code": enroll, "installationId": INSTALL, "nativeDeviceId": "n-1", "model": "Go 10.3"});
    assert_eq!(h.json(Method::POST, "/api/v1/companion/enroll", Auth::None, Some(body)).await.0, StatusCode::OK);
    let page = h.page("/devices").await;
    assert!(!page.contains("Set up over USB"), "{page}");
    let code = h.new_code().await;
    h.report(&code, json!({"installationId": INSTALL, "step": "whoami", "ok": true})).await;
    h.report(&code, json!({"installationId": INSTALL, "step": "provision", "ok": false})).await;
    // A run that failed is not shown as a setup.
    let page = h.page("/devices").await;
    assert!(!page.contains("Set up over USB"), "{page}");
    assert!(page.contains("Setup not finished (last run 2027-01-15 08:00 UTC)"), "{page}");
    h.now.store(T0 + 60, Ordering::SeqCst);
    h.report(&code, json!({"installationId": INSTALL, "step": "finish", "ok": true})).await;
    let page = h.page("/devices").await;
    assert!(page.contains("Set up over USB 2027-01-15 08:01 UTC, companion 0.1.0 (1)"), "{page}");
    assert!(!page.contains("did not finish") && !page.contains("not finished"), "{page}");
    assert!(!page.contains("mode=undo") && !page.contains("apps disabled"), "{page}");
    // A later run that fails keeps the finished setup and says so.
    h.now.store(T0 + 1500, Ordering::SeqCst);
    let (status, _) = h.report(&code, json!({"installationId": INSTALL, "step": "check", "ok": false})).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let page = h.page("/devices").await;
    assert!(page.contains("Set up over USB 2027-01-15 08:01 UTC, companion 0.1.0 (1); a later run (2027-01-15 08:25 UTC) did not finish"), "{page}");
}
