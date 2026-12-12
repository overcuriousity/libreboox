#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The browser runner (Task U5): the fixtures its `node --test` suite reads are the server's own
//! step lists and undo templates, it carries the server's `TABLET_PATTERN`, and the Set up tablet
//! page loads it from this origin under the unchanged CSP.
//! `LIBREBOOX_BLESS=1 cargo test -p libreboox --test setup_runner` rewrites the fixtures.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::setup::record;
use libreboox::setup::steps::{self, Ctx, Mode};
use serde_json::{Value, json};
use tower::ServiceExt;

const HOST: &str = "libreboox.test";
const ORIGIN: &str = "https://libreboox.test";
/// The step lists in the fixtures are rendered for this origin.
const FIXTURE_ORIGIN: &str = "https://libreboox.example.org";
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; font-src 'self'; \
connect-src 'self'; manifest-src 'self'; worker-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Compares `text` with the fixture, or rewrites it under `LIBREBOOX_BLESS`.
fn fixture(name: &str, text: &str) {
    let path = crate_dir().join("tests/js/fixtures").join(name);
    if std::env::var_os("LIBREBOOX_BLESS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        return;
    }
    let have = std::fs::read_to_string(&path).unwrap_or_default();
    assert_eq!(have, text, "regenerate with LIBREBOOX_BLESS=1 cargo test -p libreboox --test setup_runner");
}

#[test]
fn js_fixtures_are_the_served_step_lists() {
    for (name, mode) in
        [("steps-setup.json", Mode::Setup), ("steps-update.json", Mode::Update), ("steps-undo.json", Mode::Undo)]
    {
        let list = steps::list(mode, &Ctx { public_url: FIXTURE_ORIGIN.into() });
        fixture(name, &(serde_json::to_string_pretty(&list).unwrap() + "\n"));
    }
    // Earlier versions also had `steps-setup-plain.json` (Setup without RethinkDNS); there is one
    // Setup list now.
    assert!(!crate_dir().join("tests/js/fixtures/steps-setup-plain.json").exists());
}

/// Entries the JS runner must turn into exactly the server's undo command, or refuse (`null`).
#[test]
fn js_fixture_holds_the_servers_undo_commands() {
    let cases = [
        ("pkg:com.onyx.igetshop", "0"),
        ("pkg:com.onyx.igetshop", "1"),
        ("pkg:com.onyx.appmarket", "2"),
        ("pkg:com.onyx.appmarket", "3"),
        ("pkg:com.onyx.appmarket", "4"),
        ("pkg:com.onyx.appmarket", "absent"),
        ("pkg:com.onyx.appmarket", "5"),
        ("pkg:com.onyx.appmarket", ""),
        ("pkg:com.onyx;reboot", "0"),
        ("pkg:", "0"),
        ("setting:secure:always_on_vpn_app", "absent"),
        ("setting:secure:always_on_vpn_app", "null"),
        ("setting:secure:always_on_vpn_app", "=com.example.vpn"),
        ("setting:global:private_dns_mode", "="),
        ("setting:global:private_dns_mode", "=dns.example:853/x@y+z"),
        ("setting:global:private_dns_mode", "=a b"),
        ("setting:global:private_dns_mode", "=a'b"),
        ("setting:global:private_dns_mode", "opportunistic"),
        ("setting:global:private_dns_mode", "unknown"),
        ("setting:user:private_dns_mode", "absent"),
        ("setting:system:screen_off_timeout", "=60000"),
        ("appop:com.celzero.bravedns:ACTIVATE_VPN", "allow"),
        ("appop:com.celzero.bravedns:ACTIVATE_VPN", "ignore"),
        ("appop:com.celzero.bravedns:ACTIVATE_VPN", "deny"),
        ("appop:com.celzero.bravedns:ACTIVATE_VPN", "default"),
        ("appop:com.celzero.bravedns:ACTIVATE_VPN", "foreground"),
        ("appop:com.celzero.bravedns:ACTIVATE_VPN", "errored"),
        ("appop:com.celzero.bravedns:ACTIVATE_VPN", "unknown"),
        ("appop:com.celzero.bravedns", "allow"),
        ("other:thing", "0"),
    ];
    let mut long = "a".repeat(200);
    let too_long = "a".repeat(201);
    let mut all: Vec<(String, String)> = cases.iter().map(|(k, b)| ((*k).to_owned(), (*b).to_owned())).collect();
    all.push((format!("pkg:{long}"), "0".into()));
    all.push((format!("pkg:{too_long}"), "0".into()));
    long.insert(0, '=');
    all.push(("setting:global:x".into(), long));
    all.push(("setting:global:x".into(), format!("={too_long}")));
    let out: Vec<Value> =
        all.iter().map(|(k, b)| json!({ "key": k, "before": b, "cmd": record::undo_for(k, b) })).collect();
    fixture("undo.json", &(serde_json::to_string_pretty(&out).unwrap() + "\n"));
}

#[test]
fn js_runner_carries_the_tablet_pattern() {
    let js = std::fs::read_to_string(crate_dir().join("assets/setup-runner.mjs")).unwrap();
    let carried = format!("export const TABLET_PATTERN = String.raw`{}`;", record::TABLET_PATTERN);
    assert!(js.contains(&carried), "setup-runner.mjs must carry exactly:\n{carried}");
}

async fn app(dir: &Path) -> (axum::Router, String) {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"{ORIGIN}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:9\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let st = AppState::open(libreboox::config::load(&path).unwrap()).await.unwrap();
    let password = libreboox::web::ensure_owner(st.store.pool()).await.unwrap().unwrap();
    let app = build(st).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    let pw: String = url::form_urlencoded::byte_serialize(password.as_bytes()).collect();
    let r = Request::post("/auth/sign-in")
        .header(header::HOST, HOST)
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("username=owner&password={pw}&next=/")))
        .unwrap();
    let res = app.clone().oneshot(r).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let cookie = res.headers()[header::SET_COOKIE].to_str().unwrap().split(';').next().unwrap().to_owned();
    (app, cookie)
}

async fn get(app: &axum::Router, uri: &str, cookie: &str) -> (StatusCode, axum::http::HeaderMap, String) {
    let r = Request::get(uri).header(header::HOST, HOST).header(header::COOKIE, cookie).body(Body::empty()).unwrap();
    let res = app.clone().oneshot(r).await.unwrap();
    let (status, headers) = (res.status(), res.headers().clone());
    let body = res.into_body().collect().await.unwrap().to_bytes();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

/// The `src` of the module script that loads `setup.js`.
fn runner_src(html: &str) -> &str {
    let tag = "<script type=\"module\" src=\"";
    html.match_indices(tag)
        .map(|(i, _)| {
            let start = i + tag.len();
            &html[start..start + html[start..].find('"').unwrap()]
        })
        .find(|src| src.ends_with("/setup.js"))
        .unwrap_or_else(|| panic!("no setup.js module script in {html}"))
}

#[tokio::test]
async fn setup_page_loads_the_runner_from_this_origin() {
    let dir = tempfile::tempdir().unwrap();
    let (app, cookie) = app(dir.path()).await;
    for mode in ["setup", "update", "undo"] {
        let (status, headers, page) = get(&app, &format!("/setup?mode={mode}"), &cookie).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_SECURITY_POLICY], CSP, "oc-kit's CSP, nothing added (no WebAssembly)");
        let findings = oc_check::check_html_for(&page, ORIGIN);
        assert!(findings.is_empty(), "{findings:?}");
        assert!(page.contains(&format!("data-mode=\"{mode}\"")));
        let src = runner_src(&page);
        assert!(src.starts_with("/_libreboox/"), "{src}");
        // The runner's states and the command-line route are in the page; the module shows one.
        for id in ["runner-start", "runner-nousb", "runner-asking", "runner-running", "runner-done", "runner-failed"] {
            assert!(page.contains(&format!("id=\"{id}\"")), "{id}");
        }
        assert!(page.contains("Allow USB debugging?"), "the page says the tablet asks once per browser");
        assert!(page.contains("adb kill-server"));
    }
    let (_, _, page) = get(&app, "/setup", &cookie).await;
    let src = runner_src(&page).to_owned();
    let base = src.trim_end_matches("setup.js");
    for (file, needle) in [
        ("setup.js", "./setup-runner.mjs"),
        ("setup-runner.mjs", "export async function runSteps"),
        ("vendor/adb/adb.mjs", "AdbDaemonWebUsbDeviceManager"),
        ("vendor/adb/VENDORED.md", "esbuild"),
    ] {
        let (status, headers, body) = get(&app, &format!("{base}{file}"), &cookie).await;
        assert_eq!(status, StatusCode::OK, "{file}");
        if !file.ends_with(".md") {
            assert_eq!(headers[header::CONTENT_TYPE], "text/javascript; charset=utf-8", "{file}");
        }
        assert!(body.contains(needle), "{file} has {needle}");
    }
}
