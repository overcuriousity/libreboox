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
use libreboox::setup::info::SetupInfo;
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

    async fn info(&self) -> Option<SetupInfo> {
        self.store.setup_info(INSTALL).await.unwrap()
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
}

fn out(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

/// The position of the first log line containing `needle` (panics when there is none).
fn at(log: &str, needle: &str) -> usize {
    log.lines().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("no call with {needle:?} in\n{log}"))
}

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
    // Provider extras, quoted exactly like `steps::quote_extra` (a `'` and `:` included).
    for (k, t, v) in [
        ("note", "s", r#"{"a":1,"b":"it's: x y","c":"()"}"#),
        ("url", "s", "https://libreboox.example.org:8443"),
        ("code", "s", "ABCD2345"),
        ("note", "s", "'':''\\:"),
        ("k", "s", ""),
    ] {
        let o = call("quote_extra", &[k, t, v]);
        assert!(o.status.success(), "{}", out(&o));
        assert_eq!(String::from_utf8(o.stdout).unwrap(), steps::quote_extra(k, t, v), "{v}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_runs_every_step_in_order() {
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

    // The shop apps are disabled after provision; nothing is recorded on the tablet any more.
    let provision_at = at(&log, "--method provision");
    assert!(provision_at < at(&log, "pm disable-user --user 0 com.onyx.igetshop"), "{log}");
    assert!(!log.contains("record-put") && !log.contains("record-get"), "{log}");
    let calls = read(&e.tablet.join("calls"));
    let methods: Vec<&str> = calls.lines().map(|l| l.split(' ').next().unwrap()).collect();
    assert_eq!(methods.first(), Some(&"whoami"));
    assert_eq!(methods.last(), Some(&"finish"), "{calls}");
    // The restart is the last command on the tablet (adb only asks whether it is still there).
    assert!(log.lines().rfind(|l| l.starts_with("shell ")).unwrap().ends_with("svc power reboot"), "{log}");
    // Extras reach the provider intact: the URL's `:`.
    let provision = calls.lines().find(|l| l.starts_with("provision ")).unwrap();
    assert!(provision.contains(&format!(" url={}", e.url.replace("http:", "https:"))), "{provision}");
    let enroll = provision.split(' ').find_map(|w| w.strip_prefix("code=")).unwrap();
    assert_eq!(enroll.len(), 8, "{provision}");

    // libreboox keeps the companion version and when setup finished.
    let info = e.info().await.unwrap();
    assert!(info.companion.is_some(), "{info:?}");
    assert_eq!(info.finished_at, Some(T0));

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
    assert_eq!(e.info().await.unwrap().finished_at, None);

    e.replug();
    let o = e.setup().await;
    let text = out(&o);
    assert!(o.status.success(), "{text}");
    // Already connected: provision is done early, no step fails because its change is there.
    assert!(text.contains("Already done"), "{text}");
    assert_eq!(e.info().await.unwrap().finished_at, Some(T0));
    assert_eq!(e.state("pkg/com.onyx.appmarket"), "3");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_is_no_longer_a_mode() {
    let e = env().await;
    let o = e.run(&[&e.url, &e.code, "undo"], &[]).await;
    let text = out(&o);
    assert_eq!(o.status.code(), Some(2), "{text}");
    assert!(text.contains("The mode is setup or update."), "{text}");
    // Without a setup code, `undo` is taken for one and libreboox refuses it.
    let o = e.run(&[&e.url, "undo"], &[]).await;
    assert!(!o.status.success(), "{}", out(&o));
    assert_eq!(e.state("pkg/com.onyx.igetshop"), "0", "the tablet was not changed");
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
    assert!(text.contains("The companion stopped before it connected. Run setup again."), "{text}");
    assert!(text.contains("USB debugging is still on"), "{text}");
    let calls = read(&e.tablet.join("calls"));
    assert_eq!(calls.lines().filter(|l| *l == "status").count(), 1, "{calls}");
    assert!(text.contains("Go[31m103"), "{text}");
    assert!(!text.chars().any(|c| c.is_control() && c != '\n'), "{text:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provision_refusals_say_what_to_do_on_the_tablet() {
    for (reason, say) in [
        (
            "needs-unenroll, phase=broken",
            "Open the libreboox app on the tablet (the companion), press Unenroll, then run setup again.",
        ),
        (
            "needs-unenroll, phase=needs_signin, forgotten=true",
            "libreboox no longer knows this tablet. Open the libreboox app on the tablet",
        ),
        ("powersync-installed, package=dev.aragonite.powersync", "PowerSync is installed on the tablet. Uninstall it"),
    ] {
        let e = env().await;
        write(&e.tablet.join("prov-refuse"), reason);
        let o = e.setup().await;
        let text = out(&o);
        assert!(!o.status.success(), "{text}");
        assert!(text.contains(say), "{reason}: {text}");
        assert!(text.contains("USB debugging is still on"), "{text}");
        assert!(!e.log().contains("svc power reboot"), "{}", e.log());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_check_names_powersync_even_when_it_is_disabled() {
    for pkg in ["dev.aragonite.powersync", "dev.aragonite.powersync.client"] {
        let e = env().await;
        write(&e.tablet.join(format!("pkg/{pkg}")), "3\n");
        let o = e.setup().await;
        let text = out(&o);
        assert!(text.contains("PowerSync is installed (also when disabled): uninstall it"), "{pkg}: {text}");
    }
    let e = env().await;
    write(&e.tablet.join("pkg/dev.aragonite.powersyncfoo"), "1\n");
    assert!(!out(&e.setup().await).contains("PowerSync is installed"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_that_fails_is_not_reported_as_done() {
    let e = env().await;
    write(&e.tablet.join("reboot-fails"), "");
    let o = e.setup().await;
    let text = out(&o);
    assert!(!o.status.success(), "{text}");
    assert!(text.contains("The tablet did not restart") && text.contains("reboot refused"), "{text}");
    assert!(!text.contains("restarts now"), "{text}");
    assert!(text.contains("USB debugging is still on"), "{text}");
}
