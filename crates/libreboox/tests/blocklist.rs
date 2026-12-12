#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The block list: `docs/blocklist/libreboox-blocklist.txt` (one host per line) and
//! `docs/blocklist/libreboox-hosts.txt` (hosts-file format) are generated from the **Block list**
//! column of the Hosts table in `docs/endpoints.md`, and served by libreboox to anyone at
//! `/blocklist.txt` and `/blocklist-hosts.txt`.
//! `LIBREBOOX_BLESS=1 cargo test -p libreboox --test blocklist` rewrites both files.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use libreboox::app::{AppState, build};
use tower::ServiceExt;

/// The date in both files' header. Change it whenever the listed hosts change.
const UPDATED: &str = "2026-12-12";
const HOST: &str = "libreboox.test";
const ORIGIN: &str = "https://libreboox.test";

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// One row of the Hosts table: the hosts named in its first cell and its Block list cell.
struct Row {
    names: Vec<String>,
    block: String,
}

/// A host name as DNS blockers and hosts files take it: lowercase labels, at least one dot.
fn is_host(s: &str) -> bool {
    s.contains('.')
        && !s.starts_with('.')
        && !s.ends_with('.')
        && s.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

fn is_ipv4(s: &str) -> bool {
    s.parse::<std::net::Ipv4Addr>().is_ok()
}

/// The code spans of a table cell, with `` `a1`–`a5.x` `` expanded to `a1.x` … `a5.x`.
fn names(cell: &str) -> Vec<String> {
    let spans: Vec<&str> = cell.split('`').skip(1).step_by(2).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < spans.len() {
        let (a, next) = (spans[i], spans.get(i + 1));
        // A range: `index1`–`index5.boox.com` (the en dash between the spans in the cell).
        if let Some(b) = next
            && cell.contains(&format!("`{a}`–`{b}`"))
        {
            let prefix = a.trim_end_matches(|c: char| c.is_ascii_digit());
            let (bname, suffix) = b.split_once('.').unwrap();
            let from: u32 = a[prefix.len()..].parse().unwrap();
            let to: u32 = bname.strip_prefix(prefix).unwrap().parse().unwrap();
            out.extend((from..=to).map(|n| format!("{prefix}{n}.{suffix}")));
            i += 2;
            continue;
        }
        out.push(a.to_owned());
        i += 1;
    }
    out
}

/// The rows of the table under `## Hosts`.
fn rows(md: &str) -> Vec<Row> {
    let section = md.split("\n## Hosts\n").nth(1).unwrap().split("\n## ").next().unwrap();
    let mut lines = section.lines().filter(|l| l.starts_with('|'));
    let head: Vec<&str> = lines.next().unwrap().split('|').map(str::trim).collect();
    assert_eq!(head, ["", "Host", "For", "libreboox", "State", "Block list", ""], "the Hosts table's columns");
    lines
        .skip(1)
        .map(|l| {
            // No cell contains a `|`: the first and last cells are what we need.
            let cells: Vec<&str> = l.split('|').map(str::trim).collect();
            assert_eq!(cells.len(), 7, "{l}");
            let block = cells[5].to_owned();
            assert!(
                block == "yes"
                    || block.starts_with("yes ")
                    || block.starts_with("not yet: ")
                    || block.starts_with("no: "),
                "Block list is yes, not yet: … or no: …: {l}"
            );
            Row { names: names(cells[1]), block }
        })
        .collect()
}

struct Lists {
    domains: String,
    hosts: String,
    count: usize,
}

fn generate(md: &str) -> Lists {
    let rows = rows(md);
    let mut listed: Vec<String> = Vec::new();
    let mut ips: Vec<String> = Vec::new();
    let mut not_yet: Vec<String> = Vec::new();
    for r in &rows {
        let to = if r.block.starts_with("yes") {
            &mut listed
        } else if r.block.starts_with("not yet") {
            &mut not_yet
        } else {
            continue;
        };
        for n in &r.names {
            if is_ipv4(n) {
                ips.push(n.clone());
            } else if is_host(n) && !to.contains(n) {
                to.push(n.clone());
            }
        }
    }
    not_yet.retain(|h| !listed.contains(h));
    let head = |what: &str| {
        format!(
            "# libreboox block list ({what})\n\
# BOOX (Onyx) and third-party hosts a BOOX tablet set up with libreboox does not need.\n\
# Block exactly these names in the firewall or DNS blocker of your choice. Never block your\n\
# libreboox host. Switch the blocking off for the tablet before you return it to stock or\n\
# update its firmware on stock: stock BOOX needs these hosts.\n\
# Updated: {UPDATED}\n\
# Source: docs/endpoints.md, Hosts (generated by crates/libreboox/tests/blocklist.rs)\n\
# Licence: Apache-2.0, like libreboox. libreboox is an independent project, not affiliated with or\n\
# endorsed by Onyx International. BOOX is a trademark of Onyx International.\n\
# Not yet listed (the tablet uses them for its clock and connectivity check until the companion\n\
# points those settings at other hosts, phase 2): {}\n\
# IP addresses (no DNS lookup; a firewall rule blocks them): {}\n\
# {} hosts.\n",
            not_yet.join(", "),
            ips.join(", "),
            listed.len()
        )
    };
    let mut domains = head("one host per line");
    let mut hosts = head("hosts-file format");
    for h in &listed {
        domains.push_str(&format!("{h}\n"));
        hosts.push_str(&format!("0.0.0.0 {h}\n"));
    }
    Lists { domains, hosts, count: listed.len() }
}

fn check(rel: &str, text: &str) {
    let path = repo().join(rel);
    if std::env::var_os("LIBREBOOX_BLESS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        return;
    }
    let have = std::fs::read_to_string(&path).unwrap_or_default();
    assert_eq!(have, text, "{rel} is out of date: LIBREBOOX_BLESS=1 cargo test -p libreboox --test blocklist");
}

fn current() -> Lists {
    generate(&std::fs::read_to_string(repo().join("docs/endpoints.md")).unwrap())
}

#[test]
fn the_committed_lists_are_generated_from_the_hosts_table() {
    let l = current();
    check("docs/blocklist/libreboox-blocklist.txt", &l.domains);
    check("docs/blocklist/libreboox-hosts.txt", &l.hosts);
}

#[test]
fn the_list_holds_what_libreboox_replaces_or_blocks_and_nothing_it_needs() {
    let l = current();
    let listed: Vec<&str> = l.domains.lines().filter(|x| !x.starts_with('#')).collect();
    assert_eq!(listed.len(), l.count);
    for h in [
        "data.boox.com",
        "en-data.boox.com",
        "send2boox.com",
        "cb.boox.com",
        "push.boox.com",
        "en-log.boox.com",
        "onyx-static.oss-cn-shenzhen.aliyuncs.com",
        "index1.boox.com",
        "index5.send2boox.com",
        "cloud.o-in.me",
        "openspeech.bytedance.com",
        "upl.baidu.com",
        "api.fanyi.baidu.com",
    ] {
        assert!(listed.contains(&h), "{h} missing");
    }
    // Never a shared or general-purpose host, nor one the tablet needs until phase 2.
    for h in [
        "aliyuncs.com",
        "oss-cn-shenzhen.aliyuncs.com",
        "boox.com",
        "ntp1.boox.com",
        "en-ntp.boox.com",
        "api.ai.qq.com",
        "api.cognitive.microsofttranslator.com",
        "ptbtime1.ptb.de",
    ] {
        assert!(!listed.contains(&h), "{h} must not be listed");
    }
    assert!(listed.iter().all(|h| is_host(h)), "{listed:?}");
    let mut sorted = listed.clone();
    sorted.dedup();
    assert_eq!(sorted.len(), listed.len(), "no host twice");
    let header: Vec<&str> = l.domains.lines().take_while(|x| x.starts_with('#')).collect();
    assert!(header.iter().any(|x| x.starts_with("# Updated: ")));
    assert!(header.iter().any(|x| x.starts_with("# Source: docs/endpoints.md")));
    assert!(header.iter().any(|x| x.starts_with("# Licence: Apache-2.0")));
    assert!(header.iter().any(|x| x.contains("en-ntp.boox.com")), "the held-back hosts are named");
    assert!(header.iter().any(|x| x.contains("59.41.197.202")), "the IP addresses are named");
    for x in l.hosts.lines().filter(|x| !x.starts_with('#')) {
        let h = x.strip_prefix("0.0.0.0 ").unwrap();
        assert!(listed.contains(&h), "{x}");
    }
    // No product is advertised in the lists.
    assert!(!l.domains.to_ascii_lowercase().contains("rethink"));
}

#[test]
fn ranges_and_spans_are_read_like_the_table_writes_them() {
    assert_eq!(
        names("`index1`–`index3.boox.com`, `a.example.org` (`wss://…/x`)"),
        ["index1.boox.com", "index2.boox.com", "index3.boox.com", "a.example.org", "wss://…/x"]
    );
    assert!(!is_host("wss://…/x") && !is_host("oss-*.aliyuncs.com") && !is_host("en-ntp.boox.com/generate_204"));
    assert!(is_host("en-ntp.boox.com") && is_ipv4("119.23.143.188"));
}

async fn app(dir: &Path) -> axum::Router {
    let path = dir.join("libreboox.toml");
    let toml = format!(
        "public_url = \"{ORIGIN}\"\ndata_dir = {:?}\n[app.gateway]\npublic_url = \"http://127.0.0.1:4984\"\nadmin_url = \"http://127.0.0.1:9\"\n",
        dir.join("data")
    );
    std::fs::write(&path, toml).unwrap();
    let st = AppState::open(libreboox::config::load(&path).unwrap()).await.unwrap();
    build(st).await.unwrap().layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))))
}

#[tokio::test]
async fn libreboox_serves_both_lists_to_anyone_as_plain_text() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path()).await;
    for (uri, file) in [("/blocklist.txt", "libreboox-blocklist.txt"), ("/blocklist-hosts.txt", "libreboox-hosts.txt")]
    {
        // No session, no setup code: the lists reveal nothing about this libreboox.
        let r = Request::get(uri).header(header::HOST, HOST).body(Body::empty()).unwrap();
        let res = app.clone().oneshot(r).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        assert_eq!(res.headers()[header::CONTENT_TYPE], "text/plain; charset=utf-8", "{uri}");
        assert_eq!(res.headers()["x-content-type-options"], "nosniff", "{uri}");
        let body = res.into_body().collect().await.unwrap().to_bytes();
        let want = std::fs::read(repo().join("docs/blocklist").join(file)).unwrap();
        assert_eq!(body.as_ref(), want.as_slice(), "{uri}");
        let head = Request::head(uri).header(header::HOST, HOST).body(Body::empty()).unwrap();
        assert_eq!(app.clone().oneshot(head).await.unwrap().status(), StatusCode::OK, "HEAD {uri}");
    }
}
