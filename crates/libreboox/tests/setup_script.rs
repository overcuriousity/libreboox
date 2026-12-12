#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The command-line runner `assets/libreboox-setup.sh` against the real libreboox (served on a
//! loopback port) and a fake `adb` (`tests/fixtures/fake-adb.sh`) that emulates the tablet: its
//! tools run the step list's real device commands in a local `sh`. Needs `sh`, `awk`, `curl` and
//! `base64` on the machine running the tests (`scripts/test-setup-sh.sh` also runs shellcheck).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::setup::record::{self, Entry, SetupRecord};
use libreboox::setup::steps::{self, Mode};
use libreboox::store::Store;
use tower::ServiceExt;

const INSTALL: &str = "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";
const T0: i64 = 1_800_000_000;
const COMPANION: &str = "dev.overcuriousity.libreboox.companion";

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/libreboox-setup.sh")
}

/// The shell that runs the script: `sh`, or `LIBREBOOX_TEST_SH` (e.g. a wrapper running busybox in
/// a container, to check another sh and awk).
fn shell() -> String {
    std::env::var("LIBREBOOX_TEST_SH").unwrap_or_else(|_| "sh".into())
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

struct Env {
    _dir: tempfile::TempDir,
    tablet: PathBuf,
    bin: PathBuf,
    url: String,
    code: String,
    store: Store,
    app: axum::Router,
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn executable(path: &Path, text: &str) {
    write(path, text);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// A stock tablet: the shop and app store enabled by default, Private DNS a NULL row, no VPN rows.
fn stock_tablet(t: &Path) {
    for d in ["pkg", "tmp", "set/global", "set/secure"] {
        std::fs::create_dir_all(t.join(d)).unwrap();
    }
    write(&t.join("pkg/com.onyx.igetshop"), "0\n");
    write(&t.join("pkg/com.onyx.appmarket"), "0\n");
    write(&t.join("pkg/com.onyx.calculator"), "3\n");
    write(&t.join("set/global/private_dns_mode"), "NULL\n");
    write(&t.join("id"), INSTALL);
    write(&t.join("log"), "");
}

async fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let cfg_path = dir.path().join("libreboox.toml");
    write(
        &cfg_path,
        &format!(
            "public_url = \"https://localhost:{port}\"\ndata_dir = {:?}\n[app]\ncompanion_apk = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:9\"\n",
            dir.path().join("data"),
            dir.path().join("companion.apk")
        ),
    );
    let cfg = libreboox::config::load(&cfg_path).unwrap();
    let mut st = AppState::open(cfg).await.unwrap();
    st.store = st.store.clone().with_clock(Arc::new(|| T0));
    let store = st.store.clone();
    libreboox::web::ensure_owner(store.pool()).await.unwrap().unwrap();
    let owner: i64 = sqlx::query_scalar("SELECT id FROM oc_users").fetch_one(store.pool()).await.unwrap();
    let code = store.create_setup_session(owner).await.unwrap();
    let router = build(st).await.unwrap();
    let app = router.clone().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))));
    tokio::spawn(async move {
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
    });

    // The bundled companion, where install.sh would put it.
    std::fs::copy(fixtures().join("companion-debug.apk"), dir.path().join("companion.apk")).unwrap();

    let tablet = dir.path().join("tablet");
    stock_tablet(&tablet);
    let bin = dir.path().join("bin");
    let adb = fixtures().join("fake-adb.sh");
    // adb (and curl below) also log whether LIBREBOOX_SETUP_CODE reached them through the environment.
    executable(
        &bin.join("adb"),
        &format!(
            "#!/bin/sh\nprintf 'env:%s\\n' \"${{LIBREBOOX_SETUP_CODE:-}}\" >>\"$FAKE_TABLET/env-log\"\nexec sh '{}' \"$@\"\n",
            adb.display()
        ),
    );
    // The script's own waits (1 s, 5 s) pass at once.
    executable(&bin.join("sleep"), "#!/bin/sh\nexit 0\n");
    // curl, logged: the setup code must never be one of its arguments.
    let path = std::env::var("PATH").unwrap();
    executable(
        &bin.join("curl"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >>\"$FAKE_TABLET/curl-log\"\nprintf 'env:%s\\n' \"${{LIBREBOOX_SETUP_CODE:-}}\" >>\"$FAKE_TABLET/env-log\"\nPATH='{path}' exec curl \"$@\"\n"
        ),
    );
    Env { _dir: dir, tablet, bin, url: format!("http://localhost:{port}"), code, store, app }
}

impl Env {
    /// Runs the script with `args` (and environment `vars`) in a blocking thread.
    async fn run(&self, args: &[&str], vars: &[(&str, &str)]) -> Output {
        let mut c = Command::new(shell());
        c.arg(script()).args(args);
        c.env("PATH", format!("{}:{}", self.bin.display(), std::env::var("PATH").unwrap()));
        c.env("FAKE_TABLET", &self.tablet);
        c.env_remove("LIBREBOOX_SETUP_CODE").env_remove("ANDROID_SERIAL");
        for (k, v) in vars {
            c.env(k, v);
        }
        tokio::task::spawn_blocking(move || c.output().unwrap()).await.unwrap()
    }

    async fn setup(&self) -> Output {
        self.run(&[&self.url, &self.code, "setup"], &[]).await
    }

    async fn record(&self) -> Option<SetupRecord> {
        self.store.setup_record(INSTALL).await.unwrap()
    }

    fn state(&self, rel: &str) -> String {
        read(&self.tablet.join(rel)).trim_end().to_owned()
    }

    fn log(&self) -> String {
        read(&self.tablet.join("log"))
    }

    /// Plugs the cable back in and forgets the calls so far (the owner re-enables USB debugging).
    fn replug(&self) {
        let _ = std::fs::remove_file(self.tablet.join("unplugged"));
        write(&self.tablet.join("log"), "");
        let _ = std::fs::remove_file(self.tablet.join("calls"));
        let _ = std::fs::remove_file(self.tablet.join("curl-log"));
    }

    fn tablet_copy(&self) -> String {
        read(&self.tablet_copy_path())
    }

    fn tablet_copy_path(&self) -> PathBuf {
        self.tablet.join("record")
    }
}

fn out(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

/// The position of the first log line containing `needle` (panics when there is none).
fn at(log: &str, needle: &str) -> usize {
    log.lines().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("no call with {needle:?} in\n{log}"))
}

fn entries(r: &SetupRecord) -> Vec<(String, String)> {
    r.entries.iter().map(|e| (e.key.clone(), e.before.clone())).collect()
}

fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
    v.iter().map(|(a, b)| ((*a).to_owned(), (*b).to_owned())).collect()
}

/// What setup records on a stock tablet: the two apps it disables, nothing else.
const STOCK_ENTRIES: [(&str, &str); 2] = [("pkg:com.onyx.igetshop", "0"), ("pkg:com.onyx.appmarket", "0")];

/// Runs a function of the script (sourced with `LIBREBOOX_SETUP_LIB=1`, so `main` does not run).
fn call(func: &str, args: &[&str]) -> Output {
    Command::new(shell())
        .arg("-c")
        .arg(format!(". '{}'; {func} \"$@\"", script().display()))
        .arg("sh")
        .args(args)
        .env("LIBREBOOX_SETUP_LIB", "1")
        .output()
        .unwrap()
}

#[tokio::test]
async fn the_script_is_served_to_anyone_as_a_download() {
    let e = env().await;
    let r = Request::get("/setup/libreboox-setup.sh")
        .header(header::HOST, e.url.trim_start_matches("http://"))
        .body(Body::empty())
        .unwrap();
    let res = e.app.clone().oneshot(r).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_TYPE], "text/x-shellscript; charset=utf-8");
    assert_eq!(res.headers()[header::CONTENT_DISPOSITION], "attachment; filename=\"libreboox-setup.sh\"");
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body, read(&script()).as_bytes());
    assert!(body.starts_with(b"#!/bin/sh\n"));
}

#[test]
fn the_scripts_copies_of_the_contract_match_the_server() {
    // The Undo step list the script falls back to when libreboox cannot be reached.
    let o = call("undo_lines", &[]);
    assert!(o.status.success(), "{}", out(&o));
    let ctx = steps::Ctx { public_url: "https://libreboox.example.org".into() };
    assert_eq!(String::from_utf8(o.stdout).unwrap(), steps::encode_lines(&steps::list(Mode::Undo, &ctx)));

    let o = call("printf '%s' \"$PATTERN\"; :", &[]);
    assert_eq!(String::from_utf8(o.stdout).unwrap(), record::TABLET_PATTERN);

    // Provider extras, quoted exactly like `steps::quote_extra` (a `'` and `:` included).
    for (k, t, v) in [
        ("record", "s", r#"{"a":1,"b":"it's: x y","c":"()"}"#),
        ("url", "s", "https://libreboox.example.org:8443"),
        ("code", "s", "ABCD2345"),
        ("record", "s", "'':''\\:"),
        ("k", "s", ""),
    ] {
        let o = call("quote_extra", &[k, t, v]);
        assert!(o.status.success(), "{}", out(&o));
        assert_eq!(String::from_utf8(o.stdout).unwrap(), steps::quote_extra(k, t, v), "{v}");
    }

    // The undo templates, and which entries they refuse.
    let long = "a".repeat(200);
    let too_long = "a".repeat(201);
    let keys = [
        "pkg:com.onyx.igetshop".to_owned(),
        format!("pkg:{long}"),
        format!("pkg:{too_long}"),
        "pkg:".into(),
        "pkg:a:b".into(),
        "pkg:a b".into(),
        "pkg:a;b".into(),
        "setting:global:private_dns_mode".into(),
        "setting:system:x".into(),
        "setting:other:x".into(),
        "setting:global:a:b".into(),
        "setting:global".into(),
        "appop:com.celzero.bravedns:ACTIVATE_VPN".into(),
        "appop:p".into(),
        "appop:p:o:x".into(),
        "other:x".into(),
        "pkg:é".into(),
    ];
    let befores = [
        "0".to_owned(),
        "1".into(),
        "2".into(),
        "3".into(),
        "4".into(),
        "5".into(),
        "absent".into(),
        "null".into(),
        "=".into(),
        "=opportunistic".into(),
        "=a@b+c/d:e-f_g.h".into(),
        format!("={long}"),
        format!("={too_long}"),
        "=a b".into(),
        "=a'b".into(),
        "=$(x)".into(),
        "allow".into(),
        "ignore".into(),
        "deny".into(),
        "default".into(),
        "foreground".into(),
        "errored".into(),
        "".into(),
        "Allow".into(),
    ];
    for k in &keys {
        for b in &befores {
            let o = call("undo_cmd", &[k, b]);
            let got = o.status.success().then(|| String::from_utf8(o.stdout).unwrap());
            assert_eq!(got, record::undo_for(k, b), "{k} = {b}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_runs_every_step_in_order_and_records_before_acting() {
    let e = env().await;
    write(&e.tablet.join("crlf"), "");
    let o = e.setup().await;
    let text = out(&o);
    assert!(o.status.success(), "{text}");

    // Every step, in order, numbered.
    let ctx = steps::Ctx { public_url: e.url.replace("http:", "https:") };
    let list = steps::list(Mode::Setup, &ctx);
    let n = list.steps.len();
    let mut pos = 0;
    for (i, s) in list.steps.iter().enumerate() {
        let line = format!("[{}/{n}] {}", i + 1, s.title);
        let p = text[pos..].find(&line).unwrap_or_else(|| panic!("{line:?} missing or out of order in\n{text}"));
        pos += p + line.len();
    }
    // LBX_INFO lines are shown, without the prefix (and without the CR the fake adds).
    assert!(text.contains("Android 15, Go103_2, firmware 2026-12-05"), "{text}");
    assert!(!text.contains("LBX_INFO") && !text.contains('\r'), "{text}");

    // The setup code went to libreboox in a header file only: never to adb, never in curl's arguments.
    let log = e.log();
    assert!(!log.contains(&e.code), "{log}");
    assert!(!read(&e.tablet.join("curl-log")).contains(&e.code));
    assert!(read(&e.tablet.join("curl-log")).contains("-H @"));

    // Record before acting: each probe, then the record on the tablet, then the change.
    for (key, change) in [
        ("com.onyx.igetshop", "pm disable-user --user 0 com.onyx.igetshop"),
        ("com.onyx.appmarket", "pm disable-user --user 0 com.onyx.appmarket"),
    ] {
        let probe = at(
            &log,
            &format!(
                "dumpsys package {key} | grep 'User 0:.*installed=true'); v=${{v##*enabled=}}; v=${{v%% *}}; case $v in [0-4])"
            ),
        );
        let put = log.lines().enumerate().position(|(i, l)| i > probe && l.contains("--method record-put")).unwrap();
        assert!(probe < put && put < at(&log, change), "{key}\n{log}");
    }
    let calls = read(&e.tablet.join("calls"));
    let methods: Vec<&str> = calls.lines().map(|l| l.split(' ').next().unwrap()).collect();
    assert_eq!(methods.first(), Some(&"whoami"));
    assert_eq!(methods.last(), Some(&"finish"), "{calls}");
    assert!(log.lines().last().unwrap().ends_with("svc power reboot"), "{log}");
    // Extras reach the provider intact: the URL's `:` and the record's `:`, spaces and parentheses.
    let provision = calls.lines().find(|l| l.starts_with("provision ")).unwrap();
    assert!(provision.contains(&format!(" url={}", e.url.replace("http:", "https:"))), "{provision}");
    let enroll = provision.split(' ').find_map(|w| w.strip_prefix("code=")).unwrap();
    assert_eq!(enroll.len(), 8, "{provision}");

    let r = e.record().await.unwrap();
    assert_eq!(entries(&r), pairs(&STOCK_ENTRIES));
    // The record starts with provision's ok report (whoami and grant have nothing to record yet).
    for id in list.steps.iter().map(|s| s.id.as_str()).skip_while(|id| *id != "provision") {
        assert!(r.steps.iter().any(|s| s.id == id && s.ok), "{id} not reported ok: {r:?}");
    }
    assert!(r.companion.is_some());
    // The tablet keeps the same record (save-record, before finish and reboot).
    let copy = e.tablet_copy();
    let saved = record::parse_tablet_copy(&copy, INSTALL).unwrap();
    assert_eq!(saved.entries, r.entries);

    // What setup changed on the tablet.
    assert_eq!(e.state("pkg/com.onyx.igetshop"), "3");
    assert_eq!(e.state("pkg/com.onyx.appmarket"), "3");
    assert_eq!(e.state(&format!("pkg/{COMPANION}")), "1");
    assert!(!e.tablet.join("pkg/com.celzero.bravedns").exists());
    assert!(!e.tablet.join("set/secure/always_on_vpn_app").exists());
    assert_eq!(e.state("set/global/private_dns_mode"), "NULL");
    // The companion switches adb off after the reboot (the fake "unplugs").
    assert!(e.tablet.join("unplugged").exists());
    assert!(text.contains("USB debugging"), "{text}");
    // The reboot is reported right after the restart, before the sign-in polls.
    let curl = read(&e.tablet.join("curl-log"));
    let last_report =
        curl.lines().collect::<Vec<_>>().iter().rposition(|l| l.contains("/api/v1/setup/report")).unwrap();
    let first_poll = curl.lines().position(|l| l.contains("/api/v1/setup/signed-in/")).unwrap();
    assert!(last_report < first_poll, "{curl}");
    assert!(r.steps.iter().any(|s| s.id == "reboot" && s.ok));
    // Nobody signs in here: the script says what to check after its 5 minutes.
    assert!(text.contains("did not sign in"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_cut_at_step_5_completes_when_run_again() {
    let e = env().await;
    write(&e.tablet.join("pull-after"), "pm disable-user --user 0 com.onyx.igetshop");
    let o = e.setup().await;
    let text = out(&o);
    assert!(!o.status.success(), "{text}");
    assert!(text.contains("Plug the tablet in again"), "{text}");
    assert!(text.contains("USB debugging is still on"), "{text}");
    assert_eq!(e.state("pkg/com.onyx.igetshop"), "3", "the change happened before the cable came out");
    let r = e.record().await.unwrap();
    assert_eq!(entries(&r), pairs(&[("pkg:com.onyx.igetshop", "0")]));
    assert!(e.tablet_copy().contains(r#"{"key":"pkg:com.onyx.igetshop","before":"0"}"#));

    e.replug();
    let o = e.setup().await;
    let text = out(&o);
    assert!(o.status.success(), "{text}");
    // Already connected: provision is done early, no step fails because its change is there.
    assert!(text.contains("Already done"), "{text}");
    let r = e.record().await.unwrap();
    assert_eq!(entries(&r), pairs(&[("pkg:com.onyx.igetshop", "0"), ("pkg:com.onyx.appmarket", "0")]));
    let saved = record::parse_tablet_copy(&e.tablet_copy(), INSTALL).unwrap();
    assert_eq!(saved.entries, r.entries);
    assert_eq!(e.state("pkg/com.onyx.appmarket"), "3");
}

/// A tablet copy that differs from libreboox's: igetshop recorded as `1`, plus two keys only the
/// tablet has.
fn diverging_copy(r: &SetupRecord) -> String {
    let mut t = r.clone();
    t.entries[0].before = "1".into();
    t.entries.push(Entry { key: "setting:global:a_extra".into(), before: "absent".into() });
    t.entries.push(Entry { key: "pkg:com.onyx.calculator".into(), before: "0".into() });
    record::canonical(&t)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_restores_both_copies_merged_in_the_contracts_order() {
    let e = env().await;
    assert!(e.setup().await.status.success());
    let r = e.record().await.unwrap();
    write(&e.tablet.join("record"), &diverging_copy(&r));
    write(&e.tablet.join("set/global/a_extra"), "=1\n");
    e.replug();
    write(&e.tablet.join("crlf"), "");

    let o = e.run(&[&e.url, "undo"], &[("LIBREBOOX_SETUP_CODE", &e.code)]).await;
    let text = out(&o);
    assert!(o.status.success(), "{text}");
    let log = e.log();
    assert!(!log.contains(&e.code));
    // The script drops LIBREBOOX_SETUP_CODE from its environment at once: no child sees it.
    let env_log = read(&e.tablet.join("env-log"));
    assert!(!env_log.is_empty() && !env_log.contains(&e.code), "{env_log}");
    // libreboox's entries in record order (the tablet's value wins), then tablet-only keys sorted.
    let order = [
        "pm enable --user 0 com.onyx.igetshop",
        "pm default-state --user 0 com.onyx.appmarket",
        "pm default-state --user 0 com.onyx.calculator",
        "settings delete global a_extra",
    ];
    let pos: Vec<usize> = order.iter().map(|c| at(&log, c)).collect();
    assert!(pos.windows(2).all(|w| w[0] < w[1]), "{pos:?}\n{log}");
    assert!(!log.contains("default-state --user 0 com.onyx.igetshop"));

    assert_eq!(e.state("pkg/com.onyx.igetshop"), "1");
    assert_eq!(e.state("pkg/com.onyx.appmarket"), "0");
    assert_eq!(e.state("pkg/com.onyx.calculator"), "0");
    assert!(!e.tablet.join("op/com.celzero.bravedns/ACTIVATE_VPN").exists());
    assert!(!e.tablet.join("set/secure/always_on_vpn_app").exists());
    assert!(!e.tablet.join("set/global/a_extra").exists());
    assert_eq!(e.state("set/global/private_dns_mode"), "NULL");
    // libreboox cleared its entries; the tablet keeps that cleared record; finish, then reboot.
    let r = e.record().await.unwrap();
    assert!(r.entries.is_empty(), "{r:?}");
    assert!(r.steps.iter().any(|s| s.id == "restore" && s.ok));
    let saved = record::parse_tablet_copy(&e.tablet_copy(), INSTALL).unwrap();
    assert!(saved.entries.is_empty() && saved.steps.iter().any(|s| s.id == "restore" && s.ok), "{saved:?}");
    let calls = read(&e.tablet.join("calls"));
    assert_eq!(calls.lines().last().unwrap(), "finish", "{calls}");
    assert!(log.lines().last().unwrap().ends_with("svc power reboot"));
}

/// Keys an earlier version's RethinkDNS steps recorded on a stock tablet, and what those steps
/// left on the tablet (file under the fake tablet, content).
const OLD_RETHINK: [(&str, &str, &str, &str); 4] = [
    ("rethinkdns-vpn", "appop:com.celzero.bravedns:ACTIVATE_VPN", "default", "op/com.celzero.bravedns/ACTIVATE_VPN"),
    ("always-on-vpn", "setting:secure:always_on_vpn_app", "absent", "set/secure/always_on_vpn_app"),
    ("always-on-vpn", "setting:secure:always_on_vpn_lockdown", "absent", "set/secure/always_on_vpn_lockdown"),
    ("private-dns", "setting:global:private_dns_mode", "null", "set/global/private_dns_mode"),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_restores_the_rethinkdns_keys_of_an_old_record_online_and_offline() {
    for offline in [false, true] {
        let e = env().await;
        assert!(e.setup().await.status.success());
        // What an earlier version's RethinkDNS steps added to both copies and changed on the tablet.
        for (step, key, before, _) in OLD_RETHINK {
            let change = record::Change { step, ok: None, before: vec![(key.into(), before.into())], companion: None };
            e.store.apply_report(INSTALL, change).await.unwrap().unwrap();
        }
        write(&e.tablet_copy_path(), &record::canonical(&e.record().await.unwrap()));
        write(&e.tablet.join("pkg/com.celzero.bravedns"), "1\n");
        write(&e.tablet.join("op/com.celzero.bravedns/ACTIVATE_VPN"), "allow\n");
        write(&e.tablet.join("set/secure/always_on_vpn_app"), "=com.celzero.bravedns\n");
        write(&e.tablet.join("set/secure/always_on_vpn_lockdown"), "=0\n");
        write(&e.tablet.join("set/global/private_dns_mode"), "=opportunistic\n");
        e.replug();

        let o =
            if offline { e.run(&[&e.url, "undo"], &[]).await } else { e.run(&[&e.url, &e.code, "undo"], &[]).await };
        let text = out(&o);
        assert!(o.status.success(), "offline={offline}: {text}");
        assert_eq!(e.state("pkg/com.onyx.igetshop"), "0");
        assert_eq!(e.state("pkg/com.onyx.appmarket"), "0");
        for (_, key, _, file) in OLD_RETHINK.iter().take(3) {
            assert!(!e.tablet.join(file).exists(), "offline={offline}: {key}\n{}", e.log());
        }
        assert_eq!(e.state("set/global/private_dns_mode"), "NULL", "offline={offline}");
        // RethinkDNS itself stays installed: setup never recorded its install, so Undo leaves it.
        assert_eq!(e.state("pkg/com.celzero.bravedns"), "1");
        let left = e.record().await.unwrap().entries.len();
        assert_eq!(left, if offline { 6 } else { 0 }, "offline={offline}");
        assert!(record::parse_tablet_copy(&e.tablet_copy(), INSTALL).unwrap().entries.len() == left);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tampered_tablet_copy_is_ignored() {
    let e = env().await;
    assert!(e.setup().await.status.success());
    let r = e.record().await.unwrap();
    let good = diverging_copy(&r);
    let other = good.replace(INSTALL, "7a1c9d20-5e3b-4f8a-8b6c-0d9e8f7a6b5c");
    let dup = good.replace(
        r#"{"key":"pkg:com.onyx.calculator","before":"0"}"#,
        r#"{"key":"pkg:com.onyx.igetshop","before":"0"}"#,
    );
    let spaced = good.replacen(',', ", ", 1);
    let smuggled = good.replace(r#""companion":"#, r#""companion":"x;reboot","c":"#);
    let trailing = format!("{good}\n{good}");
    // The controller's earlier test copy on the real tablet.
    let old = r#"{"v":1,"disabled":["com.onyx.igetshop"]}"#.to_owned();
    for (i, copy) in [other, dup, spaced, smuggled, trailing, old].iter().enumerate() {
        write(&e.tablet.join("record"), copy);
        e.replug();
        let o = e.run(&[&e.url, &e.code, "undo"], &[]).await;
        let text = out(&o);
        assert!(o.status.success(), "{i}: {text}");
        assert!(text.contains("ignored") && text.contains("using libreboox's"), "{i}: {text}");
        // The tablet-only calculator key never ran: only libreboox's copy was used.
        assert!(!e.log().contains("com.onyx.calculator") && !e.log().contains("a_extra"), "{i}: {}", e.log());
        assert_eq!(e.state("pkg/com.onyx.calculator"), "3");
    }
    // The first undo restored from libreboox's copy alone.
    assert_eq!(e.state("pkg/com.onyx.igetshop"), "0");
    assert_eq!(e.state("pkg/com.onyx.appmarket"), "0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_without_libreboox_restores_from_the_tablets_copy() {
    let e = env().await;
    assert!(e.setup().await.status.success());
    e.replug();
    // A port nobody listens on.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let o = e.run(&[&format!("http://127.0.0.1:{closed}"), &e.code, "undo"], &[]).await;
    let text = out(&o);
    assert!(o.status.success(), "{text}");
    assert!(text.contains("not updated"), "{text}");
    // Once libreboox is unreachable, nothing more is sent to it; nobody says it holds a copy.
    assert_eq!(read(&e.tablet.join("curl-log")).lines().count(), 1, "{}", read(&e.tablet.join("curl-log")));
    assert!(!text.contains("using libreboox's"), "{text}");
    assert_eq!(e.state("pkg/com.onyx.igetshop"), "0");
    assert_eq!(e.state("pkg/com.onyx.appmarket"), "0");
    assert!(!e.tablet.join("set/secure/always_on_vpn_app").exists());
    assert_eq!(e.state("set/global/private_dns_mode"), "NULL");
    assert!(!e.tablet.join("op/com.celzero.bravedns/ACTIVATE_VPN").exists());
    // libreboox still holds the entries: it was not told.
    assert_eq!(e.record().await.unwrap().entries.len(), STOCK_ENTRIES.len());
    let calls = read(&e.tablet.join("calls"));
    assert_eq!(calls.lines().last().unwrap(), "finish", "{calls}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_without_a_setup_code_uses_only_the_tablets_copy_and_asks_libreboox_nothing() {
    let e = env().await;
    assert!(e.setup().await.status.success());
    e.replug();
    let o = e.run(&[&e.url, "undo"], &[]).await;
    let text = out(&o);
    assert!(o.status.success(), "{text}");
    // Said in one line; not one request to libreboox.
    assert_eq!(text.matches("No setup code").count(), 1, "{text}");
    assert!(text.contains("tablet's copy"), "{text}");
    assert_eq!(read(&e.tablet.join("curl-log")), "", "no request to libreboox");
    assert!(!text.contains("cannot be reached") && !text.contains("could not be told"), "{text}");
    assert_eq!(e.state("pkg/com.onyx.igetshop"), "0");
    assert_eq!(e.state("pkg/com.onyx.appmarket"), "0");
    assert!(!e.tablet.join("set/secure/always_on_vpn_app").exists());
    assert_eq!(e.state("set/global/private_dns_mode"), "NULL");
    // libreboox still holds the entries: it was not asked.
    assert_eq!(e.record().await.unwrap().entries.len(), STOCK_ENTRIES.len());
    assert!(text.contains("not updated") || text.contains("not contacted"), "{text}");
    let calls = read(&e.tablet.join("calls"));
    assert_eq!(calls.lines().last().unwrap(), "finish", "{calls}");

    // Setup and Update still need a code; with a code, Undo asks libreboox as before.
    for mode in ["setup", "update"] {
        let o = e.run(&[&e.url, mode], &[]).await;
        assert_eq!(o.status.code(), Some(2), "{}", out(&o));
        assert!(out(&o).contains("No setup code"), "{}", out(&o));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_stops_before_any_change_when_libreboox_lacks_the_tablets_record() {
    let e = env().await;
    assert!(e.setup().await.status.success());
    let copy = e.tablet_copy();
    assert!(copy.contains(r#""entries":[{"#), "{copy}");
    // libreboox lost its record (a restored backup, a new server); the tablet still has its copy.
    sqlx::query("DELETE FROM setup_record").execute(e.store.pool()).await.unwrap();
    for mode in ["setup", "update"] {
        e.replug();
        write(&e.tablet.join("pkg/com.onyx.igetshop"), "0\n");
        let o = e.run(&[&e.url, &e.code, mode], &[]).await;
        let text = out(&o);
        assert!(!o.status.success(), "{mode}: {text}");
        assert!(
            text.contains(
                "This tablet holds a setup record libreboox doesn't have. Run Undo first, then set up again."
            ),
            "{mode}: {text}"
        );
        assert!(text.contains("USB debugging is still on"), "{mode}: {text}");
        // Nothing after the guard ran: no grant, no record-put, no disable; the copy is untouched.
        let log = e.log();
        assert!(!log.contains("pm grant") && !log.contains("record-put") && !log.contains("disable-user"), "{log}");
        assert_eq!(e.tablet_copy(), copy, "{mode}");
        assert_eq!(e.state("pkg/com.onyx.igetshop"), "0");
        assert!(e.record().await.is_none(), "{mode}: the failed guard's report starts no record");
    }

    // A copy without entries (after an Undo) or no copy at all does not stop setup.
    let mut cleared = record::parse_tablet_copy(&copy, INSTALL).unwrap();
    cleared.entries.clear();
    write(&e.tablet.join("record"), &record::canonical(&cleared));
    e.replug();
    let o = e.setup().await;
    assert!(o.status.success(), "{}", out(&o));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_with_no_record_anywhere_changes_nothing() {
    let e = env().await;
    write(&e.tablet.join(format!("pkg/{COMPANION}")), "1\n");
    let o = e.run(&[&e.url, &e.code, "undo"], &[]).await;
    let text = out(&o);
    assert!(!o.status.success(), "{text}");
    assert!(text.contains("nothing to undo"), "{text}");
    assert!(text.contains("USB debugging is still on"), "{text}");
    let log = e.log();
    assert!(!log.contains("settings ") && !log.contains("pm ") && !log.contains("appops "), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_entry_outside_the_grammar_runs_no_undo() {
    let e = env().await;
    assert!(e.setup().await.status.success());
    let r = e.record().await.unwrap();
    let mut t = r.clone();
    t.entries.push(Entry { key: "pkg:com.onyx.calculator".into(), before: "7".into() });
    let copy = record::canonical(&t);
    assert!(record::parse_tablet_copy(&copy, INSTALL).is_err(), "the server would not accept it either");
    write(&e.tablet.join("record"), &copy);
    e.replug();
    let o = e.run(&[&e.url, &e.code, "undo"], &[]).await;
    let text = out(&o);
    assert!(!o.status.success(), "{text}");
    assert!(text.contains("pkg:com.onyx.calculator"), "{text}");
    let log = e.log();
    assert!(!log.contains("pm ") && !log.contains("settings ") && !log.contains("appops "), "{log}");
    assert_eq!(e.state("pkg/com.onyx.igetshop"), "3");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_undo_does_not_stop_the_others() {
    let e = env().await;
    assert!(e.setup().await.status.success());
    write(&e.tablet.join("stuck/com.onyx.igetshop"), "");
    e.replug();
    let o = e.run(&[&e.url, &e.code, "undo"], &[]).await;
    let text = out(&o);
    assert!(!o.status.success(), "{text}");
    assert!(text.contains("pkg:com.onyx.igetshop"), "{text}");
    assert!(text.contains("USB debugging is still on"), "{text}");
    assert_eq!(e.state("pkg/com.onyx.igetshop"), "3");
    assert_eq!(e.state("pkg/com.onyx.appmarket"), "0");
    // Entries stay on libreboox until a restore says ok; finish never ran.
    let r = e.record().await.unwrap();
    assert_eq!(r.entries.len(), 2);
    assert!(r.steps.iter().any(|s| s.id == "restore" && !s.ok));
    assert!(!read(&e.tablet.join("calls")).contains("finish"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_adb_the_script_names_googles_platform_tools() {
    let e = env().await;
    let empty = e.tablet.join("empty-bin");
    std::fs::create_dir_all(&empty).unwrap();
    let mut c = Command::new("/bin/sh");
    c.arg(script()).args([&e.url, &e.code]).env("PATH", &empty);
    let o = c.output().unwrap();
    let text = out(&o);
    assert!(!o.status.success(), "{text}");
    assert!(text.contains("Platform-Tools"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_setup_code_stops_before_the_tablet_is_touched() {
    let e = env().await;
    let o = e.run(&[&e.url, "wrongcode_wrongcode_wrongcode_wrongcode_xx", "setup"], &[]).await;
    let text = out(&o);
    assert!(!o.status.success(), "{text}");
    assert!(text.contains("setup code"), "{text}");
    assert!(e.log().is_empty(), "{}", e.log());
    // No arguments, or a code with other characters: usage, nothing run.
    let o = e.run(&[], &[]).await;
    assert_eq!(o.status.code(), Some(2), "{}", out(&o));
    let o = e.run(&[&e.url, "a b", "setup"], &[]).await;
    assert_eq!(o.status.code(), Some(2), "{}", out(&o));
    let o = e.run(&["http://libreboox.example.org", &e.code], &[]).await;
    assert_eq!(o.status.code(), Some(2), "{}", out(&o));
    assert!(e.log().is_empty(), "{}", e.log());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apk_that_does_not_match_its_hash_is_not_installed() {
    let e = env().await;
    // A SHA-256 tool that disagrees with the header stands in for bytes altered on the way.
    executable(&e.bin.join("sha256sum"), &format!("#!/bin/sh\nprintf '%s  %s\\n' {} \"$1\"\n", "0".repeat(64)));
    let o = e.setup().await;
    let text = out(&o);
    assert!(!o.status.success(), "{text}");
    assert!(text.contains("SHA-256"), "{text}");
    assert!(!e.log().contains("libreboox-companion.apk"), "{}", e.log());
    assert!(!e.tablet.join("pkg/dev.overcuriousity.libreboox.companion").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_companion_that_reads_idle_after_starting_fails_at_once() {
    let e = env().await;
    write(&e.tablet.join("prov-idle"), "");
    // Tablet text with control characters (an escape sequence) is shown without them.
    write(&e.tablet.join("model"), "Go\u{1b}[31m103\u{7}");
    let o = e.setup().await;
    let text = out(&o);
    assert!(!o.status.success(), "{text}");
    assert!(
        text.contains("The companion stopped before it connected; run the command again for a fresh code."),
        "{text}"
    );
    assert!(text.contains("USB debugging is still on"), "{text}");
    let calls = read(&e.tablet.join("calls"));
    assert_eq!(calls.lines().filter(|l| *l == "status").count(), 1, "{calls}");
    assert!(text.contains("Go[31m103"), "{text}");
    assert!(!text.chars().any(|c| c.is_control() && c != '\n'), "{text:?}");
}
