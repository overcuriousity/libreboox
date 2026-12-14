#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The tablet reference (`libreboox::reference`): its hosts match the block list, the companion's
//! measurement is judged by its rules, and `GET reference` / `POST probe` work for an enrolled
//! companion only.

use std::collections::BTreeMap;
use std::path::Path;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use libreboox::boox::cluster;
use libreboox::reference::{self, Block, HostFacts, Report, State};
use serde_json::{Value, json};
use tower::ServiceExt;

const HOST: &str = "libreboox.test";

fn repo() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn listed_rows_are_exactly_the_block_list() {
    let list = std::fs::read_to_string(repo().join("docs/blocklist/libreboox-blocklist.txt")).unwrap();
    let mut listed: Vec<&str> = list.lines().filter(|l| !l.starts_with('#') && !l.trim().is_empty()).collect();
    let is_ip = |h: &str| h.parse::<std::net::IpAddr>().is_ok();
    let mut ours: Vec<&str> = reference::ROWS
        .iter()
        .filter(|r| r.block == Block::Listed)
        .flat_map(|r| r.hosts.iter().copied())
        .filter(|h| !is_ip(h))
        .collect();
    listed.sort_unstable();
    ours.sort_unstable();
    assert_eq!(ours, listed);
    for r in reference::ROWS.iter().filter(|r| r.block != Block::Listed) {
        for h in r.hosts {
            assert!(!listed.contains(h), "{h} is listed but its row says not");
        }
    }
    // Tablet only: no IP address is measured or listed (a DNS blocker cannot block one).
    assert!(reference::ROWS.iter().flat_map(|r| r.hosts.iter()).all(|h| !is_ip(h)));
    assert!(!list.contains("59.41.197.202"));
}

fn cfg(dir: &Path) -> libreboox::config::Config {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"https://{HOST}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:4985\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    libreboox::config::load(&path).unwrap()
}

/// The tablet's cluster entry as the companion reads it back: `part.key` → value.
fn flat(cluster: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for part in ["clusterHost", "ossConfig", "couchbase", "messageCouchbase"] {
        for (k, v) in cluster[part].as_object().unwrap() {
            out.insert(format!("{part}.{k}"), v.as_str().unwrap().to_owned());
        }
    }
    out
}

fn host(name: &str, dns: &str, addresses: &[&str], tcp: &str) -> HostFacts {
    HostFacts {
        host: name.into(),
        dns: dns.into(),
        addresses: addresses.iter().map(|a| (*a).into()).collect(),
        tcp: tcp.into(),
    }
}

fn line<'a>(rows: &'a [reference::Judged], id: &str, needle: &str) -> &'a reference::Line {
    let row = rows.iter().find(|r| r.id == id).unwrap();
    row.lines.iter().find(|l| l.text.contains(needle)).unwrap_or_else(|| panic!("{needle} in {:?}", row.lines))
}

#[tokio::test]
async fn measurement_is_judged_against_the_reference() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = cfg(dir.path());
    let st = AppState::open(cfg.clone()).await.unwrap();
    let integ = st.settings.current();
    let (uid, bucket) = (st.store.uid().to_owned(), st.store.bucket());
    let mut entry = flat(&cluster::cluster(&cfg, &uid, &bucket));
    entry.insert("clusterHost.shopBookUrl".into(), "https://push.boox.com".into());
    entry.remove("clusterHost.onyxMaterialHostBaseUrl");
    entry.remove("clusterHost.onyxLogHostBaseUrl");
    let mut settings = BTreeMap::new();
    settings.insert("ntp_server".into(), "ntp://ptbtime1.ptb.de|ntp://ptbtime2.ptb.de|ntp://ptbtime3.ptb.de".into());
    settings.insert("private_dns_specifier".into(), "dns.example".into());
    settings.insert("captive_portal_http_url_config".into(), reference::UNREADABLE.into());
    let r = Report {
        version: 1,
        measured_at: 1,
        server_addresses: vec!["192.0.2.10".into()],
        cluster: Some(entry),
        settings,
        hosts: vec![
            host("data.boox.com", "none", &[], "skipped"),
            host("en-data.boox.com", "ok", &["0.0.0.0"], "skipped"),
            host("eur.boox.com", "ok", &["192.0.2.10"], "open"),
            host("en-lon.boox.com", "ok", &["203.0.113.5"], "open"),
            host("cb.boox.com", "ok", &["203.0.113.6"], "timeout"),
            host("ntp1.boox.com", "none", &[], "skipped"),
            host("ntp2.boox.com", "ok", &["203.0.113.7"], "open"),
            host("api.cognitive.microsofttranslator.com", "ok", &["203.0.113.8"], "open"),
            host("test.boox.com", "error", &[], "skipped"),
        ],
    };
    assert!(r.check());
    let rows = reference::judge(&cfg, &integ, &uid, &bucket, Some(&r));
    assert_eq!(line(&rows, "main", "onyxHostBaseUrl").state, State::Ok);
    assert_eq!(line(&rows, "shop", "shopBookUrl").state, State::Fail, "a field elsewhere breaks it");
    assert_eq!(line(&rows, "log", "onyxLogHostBaseUrl").state, State::Fail, "a missing field too");
    assert_eq!(line(&rows, "templates", "onyxMaterialHostBaseUrl").state, State::Info, "except the material host");
    // The cluster entry covers the main hosts: measured, judged for information only.
    assert_eq!(line(&rows, "main", "data.boox.com").state, State::Info);
    assert_eq!(line(&rows, "main", "eur.boox.com").state, State::Info);
    let reachable = line(&rows, "main", "en-lon.boox.com");
    assert_eq!(reachable.state, State::Info);
    assert_eq!(
        (reachable.via, reachable.expected.as_str(), reachable.result.as_str()),
        ("not listed", "any", "open (203.0.113.5)")
    );
    let wrong = line(&rows, "shop", "shopBookUrl");
    assert_eq!((wrong.via, wrong.result.as_str()), ("cluster entry", "push.boox.com"), "the table shows no scheme");
    assert!(wrong.text.contains("https://push.boox.com"), "the companion gets the full value");
    assert_eq!(line(&rows, "main", "onyxHostBaseUrl").result, "libreboox");
    assert_eq!(line(&rows, "main", "eur.boox.com").result, "DNS → libreboox");
    assert_eq!(line(&rows, "main", "en-data.boox.com").result, "DNS → 0.0.0.0");
    assert_eq!(line(&rows, "replication", "cb.boox.com").state, State::Info);
    // The companion sets the clock and the connectivity check: BOOX's hosts go on the block list.
    assert_eq!(line(&rows, "ntp", "ntp1.boox.com").state, State::Ok);
    assert_eq!(line(&rows, "ntp", "ntp2.boox.com").state, State::Warn);
    assert_eq!(line(&rows, "ntp", "ntp_server").state, State::Ok, "one of libreboox's hosts");
    assert_eq!(line(&rows, "engines", "microsofttranslator").state, State::Info);
    assert_eq!(line(&rows, "dev", "test.boox.com").state, State::Info, "a failed lookup proves nothing");
    assert_eq!(line(&rows, "dev", "cloud.o-in.me").result, "not measured");
    assert_eq!(line(&rows, "private-dns", "private_dns_specifier").result, "dns.example");
    assert_eq!(line(&rows, "private-dns", "private_dns_mode").result, "unset");
    let unreadable = line(&rows, "captive", "captive_portal_http_url_config");
    assert_eq!((unreadable.state, unreadable.result.as_str()), (State::Info, "unreadable"));
    assert_eq!(
        line(&rows, "ntp", "ntp_server").expected,
        "ntp://ptbtime1.ptb.de|ntp://ptbtime2.ptb.de|ntp://ptbtime3.ptb.de"
    );

    // Without a measurement: the expectations, nothing measured.
    let plain = reference::judge(&cfg, &integ, &uid, &bucket, None);
    assert!(plain.iter().flat_map(|r| &r.lines).all(|l| l.result == "—" && l.state == State::Info));
    assert_eq!(line(&plain, "main", "onyxHostBaseUrl").expected, "libreboox");
    assert_eq!(line(&plain, "shop", "shopBookUrl").expected, "libreboox /sink/shop");
    assert_eq!(line(&plain, "oss", "ossNoteBucket").expected, "own bucket");
    assert_eq!(line(&plain, "replication", "messageCouchbase.onyxCouchbaseWSSHost").expected, "libreboox /replicate");
    assert!(plain.iter().all(|r| !r.set_by.is_empty()), "every area says where it is set");
    assert_eq!(rows.iter().find(|r| r.id == "shop").unwrap().state, State::Fail, "a row takes its worst line");

    // Hosts the reference did not ask for, bad addresses and unknown results are refused.
    for bad in [
        Report { hosts: vec![host("example.com", "none", &[], "skipped")], ..r.clone() },
        Report { hosts: vec![host("data.boox.com", "ok", &["not-an-ip"], "open")], ..r.clone() },
        Report { hosts: vec![host("data.boox.com", "maybe", &[], "open")], ..r.clone() },
        Report { version: 2, ..r.clone() },
    ] {
        assert!(!bad.check(), "{bad:?}");
    }
    let mut odd = r.clone();
    odd.settings.insert("adb_enabled".into(), "1".into());
    assert!(!odd.check(), "only the asked settings");
}

#[tokio::test]
async fn companion_gets_reference_and_posts_probe() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = cfg(dir.path());
    let st = AppState::open(cfg.clone()).await.unwrap();
    let store = st.store.clone();
    let app = build(st).await.unwrap();
    let call = |method: Method, uri: &str, bearer: Option<String>, body: Option<Value>| {
        let app = app.clone();
        let mut r = Request::builder().method(method).uri(uri).header(header::HOST, HOST);
        if let Some(b) = bearer {
            r = r.header(header::AUTHORIZATION, format!("Bearer {b}"));
        }
        let req = r.body(body.map_or_else(Body::empty, |v| Body::from(v.to_string()))).unwrap();
        async move {
            let res = app.oneshot(req).await.unwrap();
            let s = res.status();
            let b = res.into_body().collect().await.unwrap().to_bytes();
            (s, serde_json::from_slice::<Value>(&b).unwrap_or(Value::Null))
        }
    };
    assert_eq!(call(Method::GET, "/api/v1/companion/reference", None, None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        call(Method::POST, "/api/v1/companion/probe", Some("nope".into()), Some(json!({}))).await.0,
        StatusCode::UNAUTHORIZED
    );
    let code = store.issue_enrollment_code().await.unwrap();
    let body = json!({"code": code, "installationId": "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b", "nativeDeviceId": "s", "model": "Go 10.3"});
    let (_, p) = call(Method::POST, "/api/v1/companion/enroll", None, Some(body)).await;
    let tok = p["companionToken"].as_str().unwrap().to_owned();

    let (s, r) = call(Method::GET, "/api/v1/companion/reference", Some(tok.clone()), None).await;
    assert_eq!(s, StatusCode::OK);
    let hosts: Vec<&str> = r["hosts"].as_array().unwrap().iter().map(|h| h.as_str().unwrap()).collect();
    assert!(hosts.contains(&"data.boox.com") && !hosts.contains(&"59.41.197.202"), "{hosts:?}");
    assert!(r["settings"].as_array().unwrap().contains(&json!("private_dns_specifier")));
    assert_eq!(r["port"], 443);
    assert_eq!(
        call(Method::POST, "/api/v1/companion/reference", Some(tok.clone()), None).await.0,
        StatusCode::METHOD_NOT_ALLOWED
    );

    let report = json!({
        "version": 1, "measuredAt": 5, "serverAddresses": ["192.0.2.10"], "cluster": null,
        "settings": {"ntp_server": "pool.ntp.org"},
        "hosts": [{"host": "data.boox.com", "dns": "ok", "addresses": ["203.0.113.5"], "tcp": "open"}],
    });
    let (s, v) = call(Method::POST, "/api/v1/companion/probe", Some(tok.clone()), Some(report)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let main = v["rows"].as_array().unwrap().iter().find(|r| r["id"] == "main").unwrap();
    assert_eq!(main["state"], "info", "the cluster entry covers a reachable data.boox.com: {main}");
    let ntp = v["rows"].as_array().unwrap().iter().find(|r| r["id"] == "ntp").unwrap();
    assert_eq!(ntp["state"], "warn", "a time server that is not libreboox's: {ntp}");
    assert!(main["how"].as_str().unwrap().contains("LIBREBOOX__PUBLIC_URL"));
    let stored = reference::latest(&store).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].1, "Go 10.3");
    assert_eq!(stored[0].3.settings["ntp_server"], "pool.ntp.org");

    let bad = json!({"version": 1, "hosts": [{"host": "evil.example", "dns": "none", "tcp": "skipped"}]});
    assert_eq!(
        call(Method::POST, "/api/v1/companion/probe", Some(tok.clone()), Some(bad)).await.0,
        StatusCode::BAD_REQUEST
    );
    let big = json!({"version": 1, "settings": {"ntp_server": "x".repeat(70_000)}});
    assert_eq!(
        call(Method::POST, "/api/v1/companion/probe", Some(tok.clone()), Some(big)).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );

    // A revoked device's report is no longer shown.
    assert_eq!(call(Method::POST, "/api/v1/companion/revoke", Some(tok), None).await.0, StatusCode::NO_CONTENT);
    assert!(reference::latest(&store).await.unwrap().is_empty());
}

/// The hosts the companion keeps off the block list it shows until the tablet uses libreboox's
/// time server and connectivity check: those of every row that is set through an Android setting.
#[test]
fn request_names_setting_hosts() {
    let r = reference::request();
    let hosts: Vec<&str> = r["settingHosts"].as_array().unwrap().iter().map(|h| h.as_str().unwrap()).collect();
    assert_eq!(
        hosts,
        ["ntp1.boox.com", "ntp2.boox.com", "en-ntp.boox.com", "eu-ntp.boox.com", "en-rom.boox.com", "boox.com"]
    );
}

/// A group (a) host reachable on the tablet is no finding: the cluster entry sends the apps to
/// libreboox, so the row is judged by its fields.
#[tokio::test]
async fn cluster_host_reachable_is_info() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = cfg(dir.path());
    let st = AppState::open(cfg.clone()).await.unwrap();
    let integ = st.settings.current();
    let (uid, bucket) = (st.store.uid().to_owned(), st.store.bucket());
    let r = Report {
        version: 1,
        measured_at: 1,
        server_addresses: vec!["192.0.2.10".into()],
        cluster: Some(flat(&cluster::cluster(&cfg, &uid, &bucket))),
        settings: BTreeMap::new(),
        hosts: vec![
            host("data.boox.com", "ok", &["203.0.113.5"], "open"),
            host("send2boox.com", "ok", &["203.0.113.6"], "open"),
            host("push.boox.com", "ok", &["203.0.113.7"], "open"),
            host("en-log.boox.com", "ok", &["203.0.113.8"], "open"),
        ],
    };
    let rows = reference::judge(&cfg, &integ, &uid, &bucket, Some(&r));
    for (row, h) in
        [("main", "data.boox.com"), ("content", "send2boox.com"), ("shop", "push.boox.com"), ("log", "en-log.boox.com")]
    {
        let l = line(&rows, row, h);
        assert_eq!((l.state, l.via), (State::Info, "not listed"), "{h}");
        assert_eq!(rows.iter().find(|x| x.id == row).unwrap().state, State::Ok, "{row}: its cluster fields are right");
    }
    for id in ["main", "content", "replication", "shop", "log"] {
        assert_eq!(reference::ROWS.iter().find(|r| r.id == id).unwrap().block, Block::No, "{id}");
    }
}

/// What the companion writes (companion `TabletSettings.desired`, tablet finding 2026-12-14): BOOX's
/// own connectivity-check setting, a JSON object with libreboox's address in the http, https and
/// fallback lists; and the time servers as a `|`-separated list of `ntp://` addresses. Text equal to
/// the companion's: the check compares it as written.
#[tokio::test]
async fn captive_expected_for_every_key() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = cfg(dir.path());
    let st = AppState::open(cfg.clone()).await.unwrap();
    let integ = st.settings.current();
    let (uid, bucket) = (st.store.uid().to_owned(), st.store.bucket());
    let want = cluster::settings(&cfg, &integ)["captivePortal"].as_str().unwrap().to_owned();
    let json = format!(
        "{{\"captivePortalHttpUrls\":[\"{want}\"],\"captivePortalHttpsUrls\":[\"{want}\"],\"defaultCaptivePortalFallbackUrls\":[\"{want}\"]}}"
    );
    let ntp = "ntp://ptbtime1.ptb.de|ntp://ptbtime2.ptb.de|ntp://ptbtime3.ptb.de";
    let row = reference::ROWS.iter().find(|r| r.id == "captive").unwrap();
    assert_eq!(row.settings, ["captive_portal_http_url_config"]);
    for id in ["ntp", "captive"] {
        let r = reference::ROWS.iter().find(|r| r.id == id).unwrap();
        assert_eq!(r.block, Block::Listed, "{id}");
        assert!(r.how.contains("set by the companion"), "{id}: {}", r.how);
    }
    let mut settings = BTreeMap::new();
    settings.insert("captive_portal_http_url_config".to_owned(), json.clone());
    settings.insert("ntp_server".to_owned(), ntp.to_owned());
    let r = Report { version: 1, measured_at: 1, settings, ..Report::default() };
    assert!(r.check());
    let rows = reference::judge(&cfg, &integ, &uid, &bucket, Some(&r));
    assert_eq!(line(&rows, "captive", "captive_portal_http_url_config").state, State::Ok);
    assert_eq!(line(&rows, "ntp", "ntp_server").state, State::Ok);
    // BOOX's stock value, and a single stock time server, are findings.
    let mut stock = r.clone();
    stock.settings.insert(
        "captive_portal_http_url_config".into(),
        r#"{"captivePortalHttpUrls":["http://en-ntp.boox.com/generate_204"]}"#.into(),
    );
    stock.settings.insert("ntp_server".into(), "ntp1.boox.com".into());
    let rows = reference::judge(&cfg, &integ, &uid, &bucket, Some(&stock));
    assert_eq!(line(&rows, "captive", "captive_portal_http_url_config").state, State::Warn);
    assert_eq!(line(&rows, "ntp", "ntp_server").state, State::Warn);
    // An owner's time server with a port is written as an ntp:// address.
    let mut port = (*integ).clone();
    port.ntp_override = Some("ntp.example.org:1234".into());
    let mut own = r.clone();
    own.settings.insert("ntp_server".into(), "ntp://ntp.example.org:1234".into());
    let rows = reference::judge(&cfg, &port, &uid, &bucket, Some(&own));
    assert_eq!(line(&rows, "ntp", "ntp_server").state, State::Ok);
}

/// The connectivity check's stock defaults (used when BOOX's setting is missing) and the BOOX
/// launcher's own hard-coded check go on the block list; Google's are left alone (owner, 2026-12-14).
#[test]
fn hard_coded_checks_and_speech_sdk_hosts_are_listed() {
    let listed = |h: &str| reference::ROWS.iter().any(|r| r.block == Block::Listed && r.hosts.contains(&h));
    for h in [
        "en-rom.boox.com",
        "boox.com",
        "ntp.send2boox.com",
        "connectivitycheck.platform.hicloud.com",
        "connect.rom.miui.com",
        "vop.baidu.com",
        "vse.baidu.com",
        "yuyin.baidu.com",
        "audiotest.baidu.com",
        "httpsdns.baidu.com",
        "httpdns.baidubce.com",
        "snssdk.com",
        "ic.snssdk.com",
        "effect.snssdk.com",
        "api.huoshan.com",
        "api.hypstar.com",
        "httpdns.volcengineapi.com",
        "openspeech.byteoversea.com",
    ] {
        assert!(listed(h), "{h}");
    }
    for h in ["clients1.google.com", "clients3.google.com", "connectivitycheck.gstatic.com", "www.google.com"] {
        assert!(!listed(h), "{h}");
    }
}
