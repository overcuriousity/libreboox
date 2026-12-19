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
    let (uid, bucket) = (st.store.uid().to_owned(), st.store.bucket());
    let mut entry = flat(&cluster::cluster(&cfg, &uid, &bucket));
    entry.insert("clusterHost.shopBookUrl".into(), "https://push.boox.com".into());
    entry.remove("clusterHost.onyxMaterialHostBaseUrl");
    entry.remove("clusterHost.onyxLogHostBaseUrl");
    let mut settings = BTreeMap::new();
    settings.insert("private_dns_specifier".into(), "dns.example".into());
    settings.insert("private_dns_mode".into(), reference::UNREADABLE.into());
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
    let mut checked = r.clone();
    assert!(checked.sanitize(&[]));
    assert_eq!(checked, r, "a plausible report stays as it is");
    let rows = reference::judge(&cfg, &uid, &bucket, Some(&r), &[]);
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
    // BOOX's time server is accepted (owner, 2026-12-14): reachable or not, for information only.
    assert_eq!(line(&rows, "ntp", "ntp1.boox.com").state, State::Info);
    assert_eq!(
        (line(&rows, "ntp", "ntp2.boox.com").state, line(&rows, "ntp", "ntp2.boox.com").via),
        (State::Info, "not listed")
    );
    assert_eq!(line(&rows, "engines", "microsofttranslator").state, State::Info);
    assert_eq!(line(&rows, "dev", "test.boox.com").state, State::Info, "a failed lookup proves nothing");
    assert_eq!(line(&rows, "dev", "cloud.o-in.me").result, "not measured");
    assert_eq!(line(&rows, "private-dns", "private_dns_specifier").result, "dns.example");
    let unreadable = line(&rows, "private-dns", "private_dns_mode");
    assert_eq!((unreadable.state, unreadable.result.as_str()), (State::Info, "unreadable"));

    // Without a measurement: the expectations, nothing measured.
    let plain = reference::judge(&cfg, &uid, &bucket, None, &[]);
    assert!(plain.iter().flat_map(|r| &r.lines).all(|l| l.result == "—" && l.state == State::Info));
    assert_eq!(line(&plain, "main", "onyxHostBaseUrl").expected, "libreboox");
    assert_eq!(line(&plain, "shop", "shopBookUrl").expected, "libreboox /sink/shop");
    assert_eq!(line(&plain, "oss", "ossNoteBucket").expected, "own bucket");
    assert_eq!(line(&plain, "replication", "messageCouchbase.onyxCouchbaseWSSHost").expected, "libreboox /replicate");
    assert!(plain.iter().all(|r| !r.set_by.is_empty()), "every area says where it is set");
    assert_eq!(rows.iter().find(|r| r.id == "shop").unwrap().state, State::Fail, "a row takes its worst line");

    // An odd value never loses the whole report: hosts the reference did not ask for, addresses that
    // are no IP address, unknown results and settings not asked for are dropped; the rest stays.
    let mut odd = Report {
        server_addresses: vec!["fe80::1%wlan0".into(), "nonsense".into()],
        hosts: vec![
            host("example.com", "none", &[], "skipped"),
            host("data.boox.com", "ok", &["not-an-ip", "fe80::2%wlan0", "203.0.113.5"], "open"),
            host("eur.boox.com", "maybe", &[], "open"),
        ],
        ..r.clone()
    };
    odd.settings.insert("adb_enabled".into(), "1".into());
    odd.settings.insert("private_dns_specifier".into(), "dns\u{1b}[31m.example\n".into());
    let entry = odd.cluster.as_mut().unwrap();
    for i in 0..80 {
        entry.insert(format!("aaa.extra{i:02}"), format!("v{i}"));
    }
    assert!(odd.sanitize(&[]));
    assert_eq!(odd.server_addresses, vec!["fe80::1"], "the zone is cut off");
    assert_eq!(odd.hosts, vec![host("data.boox.com", "ok", &["fe80::2", "203.0.113.5"], "open")]);
    assert_eq!(odd.settings.get("adb_enabled"), None);
    assert_eq!(odd.settings["private_dns_specifier"], "dns [31m.example ");
    let entry = odd.cluster.as_ref().unwrap();
    assert_eq!(entry.len(), 64);
    assert!(entry.contains_key("clusterHost.onyxHostBaseUrl"), "judged fields are kept first");
    let mut long = r.clone();
    long.settings.insert("private_dns_specifier".into(), "é".repeat(2000));
    assert!(long.sanitize(&[]));
    assert!(long.settings["private_dns_specifier"].len() <= 2048);
    let mut other = Report { version: 2, ..r.clone() };
    assert!(!other.sanitize(&[]), "another version is refused");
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
        "settings": {"private_dns_specifier": "dns.example"},
        "hosts": [{"host": "data.boox.com", "dns": "ok", "addresses": ["203.0.113.5"], "tcp": "open"}],
    });
    let (s, v) = call(Method::POST, "/api/v1/companion/probe", Some(tok.clone()), Some(report)).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let main = v["rows"].as_array().unwrap().iter().find(|r| r["id"] == "main").unwrap();
    assert_eq!(main["state"], "info", "the cluster entry covers a reachable data.boox.com: {main}");
    assert_eq!(v["notMeasured"], json!(["59.41.197.202", "119.23.143.188"]));
    // Only data.boox.com is reachable (covered by the cluster entry) and the cluster is unreadable
    // (information): nothing to name.
    assert_eq!((v["verdict"].as_str(), v["problems"].as_u64()), (Some("ok"), Some(0)), "{v}");
    let open = json!({
        "version": 1, "measuredAt": 6, "serverAddresses": ["192.0.2.10"], "cluster": null,
        "hosts": [{"host": "index1.boox.com", "dns": "ok", "addresses": ["47.88.4.191"], "tcp": "open"}],
    });
    let (s, w) = call(Method::POST, "/api/v1/companion/probe", Some(tok.clone()), Some(open)).await;
    assert_eq!(s, StatusCode::OK, "{w}");
    assert_eq!((w["verdict"].as_str(), w["problems"].as_u64()), (Some("problems"), Some(1)), "{w}");
    let l = &main["lines"].as_array().unwrap().iter().find(|l| l["item"] == "data.boox.com").unwrap().clone();
    assert_eq!(l["group"], "not_filtered", "{l}");
    for k in ["state", "item", "via", "expected", "result", "text"] {
        assert!(l.get(k).is_some(), "{k} in {l}");
    }
    // data.boox.com is also handwriting recognition's direct call: accepted, with that reason;
    // other lines carry no reason.
    assert_eq!(l["why"], reference::HANDWRITING_WHY, "{l}");
    let field = main["lines"].as_array().unwrap().iter().find(|l| l["via"] == "cluster entry").unwrap();
    assert!(field.get("why").is_none(), "{field}");
    // Settings other than Private DNS are not asked for any more: a report naming one keeps the rest.
    let old = json!({"version": 1, "settings": {"ntp_server": "pool.ntp.org"}});
    assert_eq!(call(Method::POST, "/api/v1/companion/probe", Some(tok.clone()), Some(old)).await.0, StatusCode::OK);
    assert!(reference::latest(&store).await.unwrap()[0].3.settings.is_empty());
    let other = json!({"version": 2});
    assert_eq!(
        call(Method::POST, "/api/v1/companion/probe", Some(tok.clone()), Some(other)).await.0,
        StatusCode::BAD_REQUEST
    );
    let how = main["how"].as_str().unwrap();
    assert!(how.contains("LIBREBOOX__PUBLIC_URL") && !how.contains('`'), "plain text for the companion: {how}");
    let bad = json!({"version": 1, "settings": {"private_dns_specifier": "dns.example"},
        "hosts": [{"host": "evil.example", "dns": "none", "tcp": "skipped"}]});
    assert_eq!(call(Method::POST, "/api/v1/companion/probe", Some(tok.clone()), Some(bad)).await.0, StatusCode::OK);
    let stored = reference::latest(&store).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].1, "Go 10.3");
    assert_eq!(stored[0].3.settings["private_dns_specifier"], "dns.example");
    assert!(stored[0].3.hosts.is_empty(), "a host not asked for is not kept");
    let big = json!({"version": 1, "settings": {"private_dns_specifier": "x".repeat(1_100_000)}});
    assert_eq!(
        call(Method::POST, "/api/v1/companion/probe", Some(tok.clone()), Some(big)).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );

    // A revoked device's report is no longer shown.
    assert_eq!(call(Method::POST, "/api/v1/companion/revoke", Some(tok), None).await.0, StatusCode::NO_CONTENT);
    assert!(reference::latest(&store).await.unwrap().is_empty());
}

/// No setting of the tablet's is libreboox's to set: the request asks only for Private DNS, and
/// names no hosts the companion would hold back from the block list.
#[test]
fn request_asks_only_for_private_dns() {
    let r = reference::request(&[]);
    assert_eq!(r["settings"], json!(["private_dns_mode", "private_dns_specifier"]));
    assert!(r.get("settingHosts").is_none(), "{r}");
}

/// A group (a) host reachable on the tablet is no finding: the cluster entry sends the apps to
/// libreboox, so the row is judged by its fields.
#[tokio::test]
async fn cluster_host_reachable_is_info() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = cfg(dir.path());
    let st = AppState::open(cfg.clone()).await.unwrap();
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
    let rows = reference::judge(&cfg, &uid, &bucket, Some(&r), &[]);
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

/// BOOX's time server and connectivity check are accepted (owner, 2026-12-14): the launcher writes
/// both back on every start. Their hosts stay off the block list and nothing is measured for them
/// but reachability; the launcher's own check addresses beyond them stay listed.
#[test]
fn time_server_and_connectivity_check_are_accepted() {
    for id in ["ntp", "captive"] {
        let r = reference::ROWS.iter().find(|r| r.id == id).unwrap();
        assert_eq!(r.block, Block::No, "{id}");
        assert!(r.how.contains("Accepted"), "{id}: {}", r.how);
    }
    let listed = |h: &str| reference::ROWS.iter().any(|r| r.block == Block::Listed && r.hosts.contains(&h));
    for h in ["ntp1.boox.com", "ntp2.boox.com", "en-ntp.boox.com", "en-rom.boox.com", "boox.com"] {
        assert!(!listed(h), "{h} is accepted");
        assert!(reference::ROWS.iter().any(|r| r.hosts.contains(&h)), "{h} is still measured");
    }
    for h in ["eu-ntp.boox.com", "ntp.send2boox.com"] {
        assert!(listed(h), "{h}: the launcher's own check");
    }
}

/// The BOOX launcher's own hard-coded check goes on the block list; Google's are left alone (owner, 2026-12-14).
#[test]
fn hard_coded_checks_and_speech_sdk_hosts_are_listed() {
    let listed = |h: &str| reference::ROWS.iter().any(|r| r.block == Block::Listed && r.hosts.contains(&h));
    for h in [
        "eu-ntp.boox.com",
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

#[test]
fn request_includes_custom_hosts() {
    let r = reference::request(&["*.x.org".to_owned(), "y.example".to_owned()]);
    let hosts = r["hosts"].as_array().unwrap();
    assert!(hosts.contains(&json!("x.org")) && hosts.contains(&json!("y.example")), "{r}");
    assert!(!hosts.contains(&json!("*.x.org")), "{r}");
}

#[test]
fn sanitize_keeps_custom_hosts_and_drops_unasked() {
    let custom = ["*.x.org".to_owned()];
    let mut r = Report {
        version: 1,
        hosts: vec![host("x.org", "none", &[], "skipped"), host("other.example", "none", &[], "skipped")],
        ..Report::default()
    };
    assert!(r.sanitize(&custom));
    let names: Vec<&str> = r.hosts.iter().map(|h| h.host.as_str()).collect();
    assert_eq!(names, ["x.org"]);
}

#[test]
fn sanitize_keeps_every_asked_host_up_to_the_custom_limit() {
    let custom: Vec<String> = (0..libreboox::settings::MAX_FILTER_ENTRIES).map(|i| format!("h{i}.example")).collect();
    let asked = reference::request(&custom);
    let hosts: Vec<HostFacts> =
        asked["hosts"].as_array().unwrap().iter().map(|h| host(h.as_str().unwrap(), "none", &[], "skipped")).collect();
    let mut r = Report { version: 1, hosts: hosts.clone(), ..Report::default() };
    assert!(r.sanitize(&custom));
    assert_eq!(r.hosts.len(), hosts.len());
    assert!(r.hosts.len() > 500);
}

fn judged(hosts: Vec<HostFacts>, settings: &[(&str, &str)], custom: &[&str]) -> Vec<reference::Judged> {
    let dir = tempfile::tempdir().unwrap();
    let cfg = cfg(dir.path());
    let cluster = flat(&cluster::cluster(&cfg, "u", "b"));
    let r = Report {
        version: 1,
        server_addresses: vec!["192.0.2.10".into()],
        cluster: Some(cluster),
        settings: settings.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect(),
        hosts,
        ..Report::default()
    };
    let custom: Vec<String> = custom.iter().map(|c| (*c).to_owned()).collect();
    reference::judge(&cfg, "u", "b", Some(&r), &custom)
}

use reference::Group;

#[test]
fn listed_blocked_is_group_blocked() {
    let rows = judged(vec![host("index1.boox.com", "ok", &["0.0.0.0"], "skipped")], &[], &[]);
    let l = line(&rows, "discovery", "index1.boox.com");
    assert_eq!((l.state, l.group), (State::Ok, Group::Blocked));
    let rows = judged(vec![host("index1.boox.com", "ok", &["192.0.2.10"], "skipped")], &[], &[]);
    assert_eq!(line(&rows, "discovery", "index1.boox.com").group, Group::Libreboox);
    assert_eq!(serde_json::to_value(Group::NotFiltered).unwrap(), json!("not_filtered"));
}

#[test]
fn listed_open_is_problem() {
    let rows = judged(vec![host("index1.boox.com", "ok", &["47.88.4.191"], "open")], &[], &[]);
    let l = line(&rows, "discovery", "index1.boox.com");
    assert_eq!((l.state, l.group), (State::Warn, Group::Problem));
    assert!(reference::problems(&rows) >= 1);
}

#[test]
fn custom_blocked_and_open() {
    let rows = judged(vec![host("ads.example.com", "ok", &["0.0.0.0"], "skipped")], &[], &["ads.example.com"]);
    let l = line(&rows, "custom", "ads.example.com");
    assert_eq!((l.group, l.via, l.expected.as_str()), (Group::Custom, "your entry", "blocked"));
    assert_eq!(rows.iter().find(|r| r.id == "custom").unwrap().label, "Your entries");
    let rows = judged(vec![host("ads.example.com", "ok", &["203.0.113.9"], "open")], &[], &["*.ads.example.com"]);
    let l = line(&rows, "custom", "ads.example.com");
    assert_eq!((l.state, l.group), (State::Warn, Group::Problem));
    assert_eq!(l.item, "*.ads.example.com");
    // An entry answered with libreboox's address is still the owner's entry, never "Sent to libreboox".
    let rows = judged(vec![host("ads.example.com", "ok", &["192.0.2.10"], "skipped")], &[], &["ads.example.com"]);
    assert_eq!(line(&rows, "custom", "ads.example.com").group, Group::Custom);
}

/// Every accepted host says why (owner, 2026-12-19), in a few plain words: no config keys, no
/// environment variables. Every host line in the "Not filtered" group carries a reason; the hosts
/// the cluster entry replaces are "Sent to libreboox" and need none.
#[test]
fn every_accepted_row_says_why() {
    let all: Vec<HostFacts> =
        reference::ROWS.iter().flat_map(|r| r.hosts).map(|h| host(h, "ok", &["203.0.113.5"], "open")).collect();
    let rows = judged(all, &[], &[]);
    let mut accepted = 0;
    for l in rows.iter().flat_map(|r| &r.lines).filter(|l| l.group == Group::NotFiltered) {
        accepted += 1;
        assert!(!l.why.trim().is_empty(), "{}: no why", l.item);
    }
    assert!(accepted >= 10, "{accepted}");
    for r in reference::ROWS {
        if r.block == Block::Listed || !r.fields.is_empty() {
            assert!(r.why.is_empty(), "{}: needs no why", r.id);
        }
        for bad in ['`', '_'] {
            assert!(!r.why.contains(bad), "{}: plain words only: {}", r.id, r.why);
        }
        assert!(!r.why.contains("LIBREBOOX"), "{}: {}", r.id, r.why);
        assert!(r.why.split_whitespace().count() <= 14, "{}: short: {}", r.id, r.why);
    }
    assert!(!reference::HANDWRITING_WHY.trim().is_empty());
    let mut seen = std::collections::HashSet::from([reference::HANDWRITING_WHY]);
    for r in reference::ROWS.iter().filter(|r| !r.why.is_empty()) {
        assert!(seen.insert(r.why), "{}: each why is the row's own", r.id);
    }
}

/// The hosts the cluster entry replaces are "Sent to libreboox", without a reason; the two the
/// notes app also calls directly for handwriting recognition stay accepted, with that reason.
#[test]
fn cluster_host_open_is_sent_to_libreboox_except_handwriting() {
    let open = |h| host(h, "ok", &["203.0.113.5"], "open");
    let rows = judged(
        vec![open("data.boox.com"), open("en-data.boox.com"), open("eur.boox.com"), open("push.boox.com")],
        &[],
        &[],
    );
    for h in reference::HANDWRITING {
        let l = line(&rows, "main", h);
        assert_eq!((l.group, l.why), (Group::NotFiltered, reference::HANDWRITING_WHY), "{h}");
    }
    for (row, h) in [("main", "eur.boox.com"), ("shop", "push.boox.com")] {
        let l = line(&rows, row, h);
        assert_eq!((l.state, l.group, l.why), (State::Info, Group::Libreboox, ""), "{h}");
    }
    assert!(line(&rows, "main", "onyxHostBaseUrl").why.is_empty());
    assert_eq!(line(&rows, "main", "onyxHostBaseUrl").group, Group::Libreboox);
    // An accepted row's host keeps its own reason.
    let rows = judged(vec![open("ntp1.boox.com")], &[], &[]);
    let ntp = reference::ROWS.iter().find(|r| r.id == "ntp").unwrap();
    assert_eq!(line(&rows, "ntp", "ntp1.boox.com").why, ntp.why);
}

#[test]
fn verdict_ok_when_no_problem() {
    let rows = judged(vec![host("index1.boox.com", "ok", &["0.0.0.0"], "skipped")], &[], &[]);
    assert_eq!(reference::problems(&rows), 0);
}

#[test]
fn strict_private_dns_is_problem() {
    let rows = judged(vec![], &[("private_dns_mode", "hostname")], &[]);
    let l = line(&rows, "private-dns", "private_dns_mode");
    assert_eq!((l.state, l.group), (State::Warn, Group::Problem));
    let rows = judged(vec![], &[("private_dns_mode", "opportunistic")], &[]);
    assert_eq!(line(&rows, "private-dns", "private_dns_mode").group, Group::Info);
}

#[test]
fn web_table_fields_unchanged() {
    let rows = judged(vec![], &[], &[]);
    let v = serde_json::to_value(&rows[0].lines[0]).unwrap();
    for k in ["state", "item", "via", "expected", "result", "text"] {
        assert!(v.get(k).is_some(), "{k}");
    }
}
