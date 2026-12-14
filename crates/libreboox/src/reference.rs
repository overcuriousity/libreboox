//! The tablet reference: every host the tablet's apps may call and every setting that routes them,
//! with how libreboox (or the owner's blocker) handles each, and the judgement of what the companion
//! measured on the tablet (`POST /api/v1/companion/probe`).
//!
//! The companion measures, libreboox judges, so the rules live here only:
//! - the cluster entry the tablet really uses (read back by the companion) against
//!   [`crate::boox::cluster::cluster`];
//! - Android settings (`ntp_server`, captive portal, Private DNS) against libreboox's values;
//! - each host: a DNS lookup and a TCP connect to port 443 without sending anything
//!   ([`HostFacts`]); a host is blocked when it does not resolve, resolves to an unroutable
//!   address, or does not accept the connection.
//!
//! [`ROWS`] repeats the Hosts table of `docs/endpoints.md`; a test keeps the block list hosts
//! equal to the rows marked [`Block::Listed`]. The hosts the cluster entry sends to libreboox are
//! not listed: their rows are judged by the cluster entry, and a reachable host there is no finding.

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;
use crate::settings::Integrations;

/// Whether the row's hosts are on libreboox's block list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Block {
    /// On the list: the owner's blocker on the tablet should stop them.
    Listed,
    /// Not on the list: covered by the cluster entry, shared, general-purpose or the owner's choice.
    No,
}

/// One area of the reference.
#[derive(Debug)]
pub struct Row {
    pub id: &'static str,
    pub label: &'static str,
    /// Hosts to measure (exact names or IP addresses).
    pub hosts: &'static [&'static str],
    /// Cluster entry fields that send this area to libreboox (`part.key`).
    pub fields: &'static [&'static str],
    /// Android `Settings.Global` keys that route it.
    pub settings: &'static [&'static str],
    pub block: Block,
    /// Where it is set, in keywords (the table's "Set by").
    pub set_by: &'static str,
    /// How it is handled and what sets it: config keys, environment variables, web settings.
    pub how: &'static str,
}

/// The reference, in the order the pages show it.
pub const ROWS: &[Row] = &[
    Row {
        id: "main",
        label: "Main API (account, sync control, AI, library, telemetry)",
        hosts: &["data.boox.com", "en-data.boox.com", "eur.boox.com", "en-lon.boox.com"],
        fields: &["clusterHost.onyxHostBaseUrl"],
        settings: &[],
        block: Block::No,
        set_by: "public_url · LIBREBOOX__PUBLIC_URL",
        how: "Cluster entry onyxHostBaseUrl = libreboox's base URL, from config `public_url` (env `LIBREBOOX__PUBLIC_URL`); libreboox answers by path (AI: Integrations → AI). The Onyx hosts are not on the block list: the cluster entry covers them.",
    },
    Row {
        id: "content",
        label: "Content host, Send2Boox",
        hosts: &["en-client.boox.com", "eu-client.boox.com", "client.send2boox.com", "send2boox.com"],
        fields: &["clusterHost.onyxContentHostBaseUrl", "clusterHost.onyxSend2BooxHostBaseUrl"],
        settings: &[],
        block: Block::No,
        set_by: "public_url · LIBREBOOX__PUBLIC_URL",
        how: "Cluster entry onyxContentHostBaseUrl and onyxSend2BooxHostBaseUrl = the base URL (`public_url`). The Onyx hosts are not on the block list: the cluster entry covers them.",
    },
    Row {
        id: "templates",
        label: "Template Hub",
        hosts: &[],
        fields: &["clusterHost.onyxMaterialHostBaseUrl"],
        settings: &[],
        block: Block::No,
        set_by: "public_url · Integrations → Templates",
        how: "Cluster entry onyxMaterialHostBaseUrl = `public_url` + /templates/hub; templates: Integrations → Templates. Older firmware has no such field.",
    },
    Row {
        id: "replication",
        label: "Sync (notes, reader data, messages)",
        hosts: &["cb.boox.com", "eurcb.boox.com", "cb.send2boox.com"],
        fields: &[
            "clusterHost.onyxCouchbaseWSSHost",
            "clusterHost.onyxMessageReplicator",
            "couchbase.onyxCouchbaseWSSHost",
            "messageCouchbase.onyxCouchbaseWSSHost",
        ],
        settings: &[],
        block: Block::No,
        set_by: "public_url · [app.gateway] public_url, admin_url · LIBREBOOX__APP__GATEWAY__*",
        how: "Cluster entry replication fields = wss://<`public_url` host>/replicate, tunnelled to Sync Gateway: config `[app.gateway] public_url` and `admin_url` (env `LIBREBOOX__APP__GATEWAY__PUBLIC_URL`, `LIBREBOOX__APP__GATEWAY__ADMIN_URL`). The Onyx hosts are not on the block list: the cluster entry covers them.",
    },
    Row {
        id: "oss",
        label: "Note blobs and files (OSS)",
        hosts: &[],
        fields: &[
            "ossConfig.ossNoteEndPoint",
            "ossConfig.ossDeprecatedEndPoint",
            "ossConfig.ossAIEndPoint",
            "ossConfig.ossLogEndpoint",
            "ossConfig.ossTestEndpoint",
            "ossConfig.ossNoteBucket",
            "ossConfig.ossDeprecatedBucket",
            "ossConfig.ossAIBucket",
            "ossConfig.ossLogBucket",
            "ossConfig.ossTestBucket",
        ],
        settings: &[],
        block: Block::No,
        set_by: "public_url · data_dir",
        how: "Cluster entry ossConfig: every endpoint = the base URL (`public_url`), every bucket = libreboox's own; files under config `data_dir`/blobs. aliyuncs.com is shared by every Aliyun customer: never block it whole.",
    },
    Row {
        id: "shop",
        label: "Shop",
        hosts: &["push.boox.com"],
        fields: &["clusterHost.shopBookUrl"],
        settings: &[],
        block: Block::No,
        set_by: "public_url",
        how: "Cluster entry shopBookUrl = `public_url` + /sink/shop (404, refused). push.boox.com is not on the block list: the cluster entry covers it.",
    },
    Row {
        id: "log",
        label: "Log and report upload",
        hosts: &["log.boox.com", "en-log.boox.com"],
        fields: &["clusterHost.onyxLogHostBaseUrl"],
        settings: &[],
        block: Block::No,
        set_by: "public_url",
        how: "Cluster entry onyxLogHostBaseUrl = `public_url` + /sink/log (discarded unread). The Onyx hosts are not on the block list: the cluster entry covers them.",
    },
    Row {
        id: "cloud-data",
        label: "Cloud-storage provider list",
        hosts: &[],
        fields: &["clusterHost.onyxCloudDataHostBaseUrl"],
        settings: &[],
        block: Block::No,
        set_by: "public_url",
        how: "Cluster entry onyxCloudDataHostBaseUrl = `public_url` + /sink/data (an empty provider list, everything else refused).",
    },
    Row {
        id: "static",
        label: "Static files (cloud fonts)",
        hosts: &["onyx-static.oss-cn-shenzhen.aliyuncs.com"],
        fields: &[],
        settings: &[],
        block: Block::Listed,
        set_by: "block list",
        how: "Not in the cluster entry: built into the apps. Your blocker (this exact host only).",
    },
    Row {
        id: "discovery",
        label: "Server discovery",
        hosts: &[
            "index1.boox.com",
            "index2.boox.com",
            "index3.boox.com",
            "index4.boox.com",
            "index5.boox.com",
            "index1.send2boox.com",
            "index2.send2boox.com",
            "index3.send2boox.com",
            "index4.send2boox.com",
            "index5.send2boox.com",
        ],
        fields: &[],
        settings: &[],
        block: Block::Listed,
        set_by: "block list",
        how: "Built into the apps, not in the cluster entry. Your blocker.",
    },
    Row {
        id: "ntp",
        label: "Time server",
        hosts: &["ntp1.boox.com", "ntp2.boox.com", "en-ntp.boox.com", "eu-ntp.boox.com"],
        fields: &[],
        settings: &["ntp_server"],
        block: Block::Listed,
        set_by: "Integrations → Tablet → Time server · companion · block list",
        how: "Android setting ntp_server, set by the companion to libreboox's Integrations → Tablet, Time server (empty: ptbtime1–3.ptb.de) and restored on Unenroll. The BOOX time servers: your blocker.",
    },
    Row {
        id: "captive",
        label: "Connectivity check",
        // BOOX's NetworkStack defaults, used only when its setting is missing (boox.com: Chinese locale).
        hosts: &["en-rom.boox.com", "boox.com"],
        fields: &[],
        // BOOX's NetworkStack reads only this JSON setting, not Android's captive_portal_*_url
        // (tablet finding 2026-12-14, firmware 4.2 and 4.3.1).
        settings: &["captive_portal_http_url_config"],
        block: Block::Listed,
        set_by: "Integrations → Tablet → Connectivity check · companion",
        how: "BOOX's connectivity-check setting (stock: en-ntp.boox.com and Google), set by the companion to libreboox's Integrations → Tablet, Connectivity check (empty: `public_url` + /generate_204, served by libreboox) for the http, https and fallback probes, and restored on Unenroll. The BOOX hosts are on the block list with the time servers.",
    },
    Row {
        id: "launcher-check",
        label: "BOOX launcher's own connectivity check",
        // Also en-ntp.boox.com and eu-ntp.boox.com (time server row) and Google's clients1/clients3
        // (not listed: Google is out of scope, owner 2026-12-14).
        hosts: &["ntp.send2boox.com", "connectivitycheck.platform.hicloud.com", "connect.rom.miui.com"],
        fields: &[],
        settings: &[],
        block: Block::Listed,
        set_by: "block list",
        how: "Built into the BOOX launcher (CheckCaptivePortalRequest), not configurable: BOOX's, Huawei's and Xiaomi's check addresses. Your blocker.",
    },
    Row {
        id: "dev",
        label: "Onyx development, test and factory servers",
        hosts: &["test.boox.com", "dev.send2boox.com", "cb-dev.send2boox.com", "oa.o-in.me", "cloud.o-in.me"],
        fields: &[],
        settings: &[],
        block: Block::Listed,
        set_by: "block list",
        how: "Not used by release builds as far as known. Your blocker. (Two IP addresses, 59.41.197.202 and 119.23.143.188, are built in too; a DNS blocker cannot block them.)",
    },
    Row {
        id: "bytedance",
        label: "ByteDance speech SDK (live dictation, text to speech)",
        // snssdk.com: the SDK builds <name>.snssdk.com hosts; a blocker that takes a domain stops all.
        hosts: &[
            "openspeech.bytedance.com",
            "openspeech.byteoversea.com",
            "snssdk.com",
            "ic.snssdk.com",
            "effect.snssdk.com",
            "api.huoshan.com",
            "api.hypstar.com",
            "httpdns.volcengineapi.com",
        ],
        fields: &[],
        settings: &[],
        block: Block::Listed,
        set_by: "block list",
        how: "Called directly by the apps, never reaches libreboox. Your blocker.",
    },
    Row {
        id: "baidu-asr",
        label: "Baidu speech recognition SDK and its statistics",
        hosts: &[
            "vop.baidu.com",
            "vse.baidu.com",
            "yuyin.baidu.com",
            "audiotest.baidu.com",
            "httpsdns.baidu.com",
            "httpdns.baidubce.com",
        ],
        fields: &[],
        settings: &[],
        block: Block::Listed,
        set_by: "block list",
        how: "Built into the sync app's speech recognition (com.baidu.speech), with its usage statistics (yuyin.baidu.com) and HTTP-DNS. Never reaches libreboox. Your blocker.",
    },
    Row {
        id: "baidu-tts",
        label: "Baidu text to speech",
        hosts: &["tsn.baidu.com", "tts.baidu.com", "upl.baidu.com"],
        fields: &[],
        settings: &[],
        block: Block::Listed,
        set_by: "block list",
        how: "Called directly by the apps, never reaches libreboox. Your blocker.",
    },
    Row {
        id: "baidu-ocr",
        label: "Baidu OCR and translation",
        hosts: &["aip.baidubce.com", "api.fanyi.baidu.com"],
        fields: &[],
        settings: &[],
        block: Block::Listed,
        set_by: "block list",
        how: "Called directly by the apps, never reaches libreboox. Your blocker.",
    },
    Row {
        id: "engines",
        label: "Google, Microsoft (Bing) and Tencent OCR and translation",
        hosts: &[
            "vision.googleapis.com",
            "translation.googleapis.com",
            "api.cognitive.microsofttranslator.com",
            "api.ai.qq.com",
        ],
        fields: &[],
        settings: &[],
        block: Block::No,
        set_by: "your blocker (optional)",
        how: "Called directly, only when chosen in an app (for example Bing in the reader's translation). Never reaches libreboox; not on the block list (general-purpose hosts). Add them to your blocker yourself if wanted.",
    },
    Row {
        id: "wechat",
        label: "WeChat login, share, transfer",
        hosts: &["open.weixin.qq.com"],
        fields: &[],
        settings: &[],
        block: Block::No,
        set_by: "your blocker (optional)",
        how: "Only on user action; never reaches libreboox. Not on the block list.",
    },
];

/// Android settings the companion reads besides the rows' (Private DNS shows a system blocker).
pub const EXTRA_SETTINGS: [&str; 2] = ["private_dns_mode", "private_dns_specifier"];

/// What the companion is asked to measure (`GET /api/v1/companion/reference`).
pub fn request() -> Value {
    let mut hosts: Vec<&str> = ROWS.iter().flat_map(|r| r.hosts.iter().copied()).collect();
    hosts.dedup();
    let mut settings: Vec<&str> = ROWS.iter().flat_map(|r| r.settings.iter().copied()).collect();
    settings.extend(EXTRA_SETTINGS);
    // Blocking these is safe only once the tablet uses libreboox's values for those settings: the
    // companion hides them from the list it shows until then.
    let mut setting_hosts: Vec<&str> = Vec::new();
    for h in ROWS.iter().filter(|r| !r.settings.is_empty()).flat_map(|r| r.hosts.iter().copied()) {
        if !setting_hosts.contains(&h) {
            setting_hosts.push(h);
        }
    }
    serde_json::json!({"version": 1, "hosts": hosts, "settings": settings, "settingHosts": setting_hosts, "port": 443})
}

/// A setting's value when Android refused to let the companion read it.
pub const UNREADABLE: &str = "?unreadable";

/// Longest text the report keeps per value.
const MAX_TEXT: usize = 2048;

/// One host as measured. `dns`: `ok` (with `addresses`), `none` (no such name or no address),
/// `error` (the lookup failed), `skipped` (an IP address). `tcp`: `open`, `refused`, `timeout`,
/// `unreachable`, `skipped` (nothing to connect to).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct HostFacts {
    pub host: String,
    pub dns: String,
    pub addresses: Vec<String>,
    pub tcp: String,
}

/// What the companion sends.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub struct Report {
    pub version: u32,
    /// Unix milliseconds on the tablet.
    pub measured_at: i64,
    /// libreboox's addresses as the tablet resolves them.
    pub server_addresses: Vec<String>,
    /// The cluster entry the tablet uses: `part.key` → value; `None` when it could not be read.
    pub cluster: Option<BTreeMap<String, String>>,
    /// `Settings.Global` key → value (absent: not set).
    pub settings: BTreeMap<String, String>,
    pub hosts: Vec<HostFacts>,
}

impl Report {
    /// Bounded and plausible: at most 200 hosts, 16 addresses each, short texts; the hosts must be
    /// ones the reference asked for.
    pub fn check(&self) -> bool {
        let short = |s: &str| s.len() <= MAX_TEXT && !s.chars().any(char::is_control);
        let asked: Vec<&str> = ROWS.iter().flat_map(|r| r.hosts.iter().copied()).collect();
        let settings: Vec<&str> = ROWS.iter().flat_map(|r| r.settings.iter().copied()).chain(EXTRA_SETTINGS).collect();
        self.version == 1
            && self.hosts.len() <= 200
            && self.server_addresses.len() <= 16
            && self.server_addresses.iter().all(|a| a.parse::<IpAddr>().is_ok())
            && self.hosts.iter().all(|h| {
                asked.contains(&h.host.as_str())
                    && h.addresses.len() <= 16
                    && h.addresses.iter().all(|a| a.parse::<IpAddr>().is_ok())
                    && ["ok", "none", "error", "skipped"].contains(&h.dns.as_str())
                    && ["open", "refused", "timeout", "unreachable", "skipped"].contains(&h.tcp.as_str())
            })
            && self.settings.iter().all(|(k, v)| settings.contains(&k.as_str()) && short(v))
            && self.cluster.as_ref().is_none_or(|c| c.len() <= 64 && c.iter().all(|(k, v)| short(k) && short(v)))
    }
}

/// How a measured thing stands against what the row expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// As expected.
    Ok,
    /// Works, but not as libreboox expects (a listed host reachable, a setting not written).
    Warn,
    /// Breaks the connection to libreboox (a cluster field elsewhere).
    Fail,
    /// No expectation: shown for information.
    Info,
}

/// One measured item under a row, in keywords for the table and as a sentence for the companion.
#[derive(Debug, Clone, Serialize)]
pub struct Line {
    pub state: State,
    /// The host, cluster entry field or setting.
    pub item: String,
    /// What routes it: `cluster entry`, `block list`, `not listed`, `Android setting`.
    pub via: &'static str,
    /// What libreboox expects, in a word or two.
    pub expected: String,
    /// What was measured, in a word or two (`—` without a measurement).
    pub result: String,
    /// The same as a sentence.
    pub text: String,
}

impl Line {
    fn new(state: State, item: &str, via: &'static str, expected: &str, result: String) -> Self {
        let text = format!("{item}: {result} (expected: {expected})");
        Line { state, item: item.to_owned(), via, expected: bare(expected), result: bare(&result), text }
    }
}

/// A value for the table without `http://` or `https://`: the item already says which one, and
/// a page lists no outside address. `text` keeps the full value.
fn bare(v: &str) -> String {
    v.replace("https://", "").replace("http://", "")
}

/// A row with its measured lines.
#[derive(Debug, Clone, Serialize)]
pub struct Judged {
    pub id: &'static str,
    pub label: &'static str,
    pub how: &'static str,
    /// Where it is set, in keywords.
    pub set_by: &'static str,
    pub block: &'static str,
    /// The worst line's state (`Info` without lines).
    pub state: State,
    pub lines: Vec<Line>,
}

fn block_text(b: Block) -> &'static str {
    match b {
        Block::Listed => "On the block list",
        Block::No => "Not on the block list",
    }
}

fn via(b: Block) -> &'static str {
    match b {
        Block::Listed => "block list",
        Block::No => "not listed",
    }
}

fn host_expected(b: Block) -> &'static str {
    match b {
        Block::Listed => "blocked",
        Block::No => "any",
    }
}

fn worst(lines: &[Line]) -> State {
    let rank = |s: State| match s {
        State::Fail => 3,
        State::Warn => 2,
        State::Ok => 1,
        State::Info => 0,
    };
    lines.iter().map(|l| l.state).max_by_key(|s| rank(*s)).unwrap_or(State::Info)
}

/// An address no blocker-free lookup returns for a public host.
fn sinkhole(a: &IpAddr) -> bool {
    a.is_unspecified() || a.is_loopback()
}

/// What one host's facts mean: blocked, at libreboox, or reachable.
fn host_line(f: &HostFacts, block: Block, server: &[IpAddr]) -> Line {
    let addrs: Vec<IpAddr> = f.addresses.iter().filter_map(|a| a.parse().ok()).collect();
    let first = f.addresses.first().cloned().unwrap_or_default();
    let (blocked, at_libreboox, result) = match (f.dns.as_str(), f.tcp.as_str()) {
        ("none", _) => (true, false, "no DNS answer".to_owned()),
        ("ok", _) if !addrs.is_empty() && addrs.iter().all(sinkhole) => (true, false, format!("DNS → {first}")),
        ("ok", _) if !addrs.is_empty() && addrs.iter().all(|a| server.contains(a)) => {
            (true, true, "DNS → libreboox".to_owned())
        }
        ("error", _) => (false, false, "lookup failed".to_owned()),
        (_, "open") => (false, false, if first.is_empty() { "open".to_owned() } else { format!("open ({first})") }),
        (_, "refused") => (true, false, "refused".to_owned()),
        (_, "timeout") => (true, false, "timeout".to_owned()),
        (_, "unreachable") => (true, false, "unreachable".to_owned()),
        _ => (false, false, "not measured".to_owned()),
    };
    let unknown = f.dns == "error" || (f.dns != "none" && f.tcp == "skipped" && !blocked);
    let state = match block {
        _ if unknown => State::Info,
        Block::Listed if blocked || at_libreboox => State::Ok,
        Block::Listed => State::Warn,
        // Covered by the cluster entry, or not libreboox's business: shown for information.
        Block::No => State::Info,
    };
    Line::new(state, &f.host, via(block), host_expected(block), result)
}

/// The value a cluster field should hold (`part.key` of [`crate::boox::cluster::cluster`]).
fn expected_field(cluster: &Value, field: &str) -> Option<String> {
    let (part, key) = field.split_once('.')?;
    cluster.get(part)?.get(key)?.as_str().map(str::to_owned)
}

/// A field as the table names it: the key, with its part for the two sync parts whose key repeats
/// `clusterHost`'s.
fn field_name(field: &str) -> &str {
    match field.split_once('.') {
        Some(("couchbase" | "messageCouchbase", _)) => field,
        Some((_, k)) => k,
        None => field,
    }
}

/// libreboox's value for a field in a few words: `libreboox` plus any path, or `own bucket`.
fn short_expected(cfg: &Config, want: &str) -> String {
    for base in [cfg.base(), cfg.wss_base()] {
        if let Some(rest) = want.strip_prefix(&base) {
            return if rest.is_empty() { "libreboox".to_owned() } else { format!("libreboox {rest}") };
        }
    }
    if want.contains("://") { want.to_owned() } else { "own bucket".to_owned() }
}

fn field_line(cfg: &Config, field: &str, want: Option<&str>, got: Option<&str>) -> Line {
    let name = field_name(field);
    let expected = want.map_or_else(|| "—".to_owned(), |w| short_expected(cfg, w));
    let (state, result) = match (want, got) {
        (Some(w), Some(g)) if w == g => (State::Ok, "libreboox".to_owned()),
        (Some(_), Some(g)) => (State::Fail, g.to_owned()),
        (_, None) if field == "clusterHost.onyxMaterialHostBaseUrl" => {
            (State::Info, "absent (older firmware)".to_owned())
        }
        (_, None) => (State::Fail, "missing".to_owned()),
        (None, Some(g)) => (State::Info, g.to_owned()),
    };
    Line::new(state, name, "cluster entry", &expected, result)
}

/// libreboox's value for an Android setting, when it has one.
/// The text the companion writes (companion `TabletSettings.desired`; keep the two equal).
fn expected_setting(cfg: &Config, integ: &Integrations, key: &str) -> Option<Vec<String>> {
    let s = crate::boox::cluster::settings(cfg, integ);
    match key {
        // Android 15 takes a |-separated list of ntp:// addresses (a bare host:port is invalid).
        "ntp_server" => {
            let hosts: Vec<String> =
                s["ntp"].as_array()?.iter().filter_map(|v| v.as_str().map(|h| format!("ntp://{h}"))).collect();
            Some(vec![hosts.join("|")])
        }
        // BOOX's JSON, libreboox's address in every probe list; written without escaping `/`.
        "captive_portal_http_url_config" => {
            let list = format!("[{}]", serde_json::to_string(s["captivePortal"].as_str()?).ok()?);
            Some(vec![format!(
                "{{\"captivePortalHttpUrls\":{list},\"captivePortalHttpsUrls\":{list},\"defaultCaptivePortalFallbackUrls\":{list}}}"
            )])
        }
        _ => None,
    }
}

/// A setting's value for the table: an empty one as `empty`.
fn shown(v: &str) -> String {
    if v.is_empty() { "empty".to_owned() } else { v.to_owned() }
}

fn setting_line(cfg: &Config, integ: &Integrations, key: &str, got: Option<&String>) -> Line {
    let want = expected_setting(cfg, integ, key);
    let expected =
        want.as_ref().map_or_else(|| "—".to_owned(), |w| w.iter().map(|v| shown(v)).collect::<Vec<_>>().join(", "));
    let (state, result) = match got {
        Some(g) if g == UNREADABLE => (State::Info, "unreadable".to_owned()),
        Some(g) if want.as_ref().is_some_and(|w| w.contains(g)) => (State::Ok, shown(g)),
        _ if want.is_some() => (State::Warn, got.map_or_else(|| "unset".to_owned(), |g| shown(g))),
        _ => (State::Info, got.map_or_else(|| "unset".to_owned(), |g| shown(g))),
    };
    Line::new(state, key, "Android setting", &expected, result)
}

/// A line before any measurement: what is expected, nothing measured.
fn unmeasured(item: &str, via: &'static str, expected: &str) -> Line {
    Line::new(State::Info, item, via, expected, "—".to_owned())
}

/// Judges a report against the reference, row by row, then a last row with the Private DNS
/// settings (a blocker built into Android). Without a report: the expectations only.
pub fn judge(cfg: &Config, integ: &Integrations, uid: &str, bucket: &str, r: Option<&Report>) -> Vec<Judged> {
    let cluster = crate::boox::cluster::cluster(cfg, uid, bucket);
    let server: Vec<IpAddr> =
        r.map(|r| r.server_addresses.iter().filter_map(|a| a.parse().ok()).collect()).unwrap_or_default();
    let mut out: Vec<Judged> = ROWS
        .iter()
        .map(|row| {
            let mut lines = Vec::new();
            for field in row.fields {
                let want = expected_field(&cluster, field);
                let short = want.as_deref().map_or_else(|| "—".to_owned(), |w| short_expected(cfg, w));
                lines.push(match r.map(|r| &r.cluster) {
                    None => unmeasured(field_name(field), "cluster entry", &short),
                    Some(Some(c)) => field_line(cfg, field, want.as_deref(), c.get(*field).map(String::as_str)),
                    Some(None) => {
                        Line::new(State::Info, field_name(field), "cluster entry", &short, "unreadable".to_owned())
                    }
                });
            }
            for key in row.settings {
                lines.push(match r {
                    None => {
                        let want = expected_setting(cfg, integ, key).map_or_else(
                            || "—".to_owned(),
                            |w| w.iter().map(|v| shown(v)).collect::<Vec<_>>().join(", "),
                        );
                        unmeasured(key, "Android setting", &want)
                    }
                    Some(r) => setting_line(cfg, integ, key, r.settings.get(*key)),
                });
            }
            for host in row.hosts {
                lines.push(match r.map(|r| r.hosts.iter().find(|h| h.host == *host)) {
                    None => unmeasured(host, via(row.block), host_expected(row.block)),
                    Some(Some(f)) => host_line(f, row.block, &server),
                    Some(None) => Line::new(
                        State::Info,
                        host,
                        via(row.block),
                        host_expected(row.block),
                        "not measured".to_owned(),
                    ),
                });
            }
            Judged {
                id: row.id,
                label: row.label,
                how: row.how,
                set_by: row.set_by,
                block: block_text(row.block),
                state: worst(&lines),
                lines,
            }
        })
        .collect();
    let lines: Vec<Line> = EXTRA_SETTINGS
        .iter()
        .map(|k| match r {
            None => unmeasured(k, "Android setting", "—"),
            Some(r) => setting_line(cfg, integ, k, r.settings.get(*k)),
        })
        .collect();
    out.push(Judged {
        id: "private-dns",
        label: "Android Private DNS",
        how: "Set on the tablet: Settings, Network, Private DNS. A DNS blocker with the block list here blocks the listed hosts for every app.",
        set_by: "tablet: Settings → Network → Private DNS",
        block: "",
        state: State::Info,
        lines,
    });
    out
}

/// Stores a device's latest report (replacing the one before).
pub async fn save(store: &crate::store::Store, device: &str, r: &Report) -> Result<(), crate::error::Error> {
    // Plain strings and maps: serialising cannot fail.
    let body = serde_json::to_string(r).unwrap_or_default();
    sqlx::query(
        "INSERT INTO tablet_probe (device_id, at, report) VALUES (?, ?, ?) \
         ON CONFLICT(device_id) DO UPDATE SET at = excluded.at, report = excluded.report",
    )
    .bind(device)
    .bind(store.now())
    .bind(body)
    .execute(store.pool())
    .await
    .map_err(oc_kit::OcError::from)?;
    Ok(())
}

/// Every stored report of a device that is not revoked: device id, model, time received, report.
/// A row that no longer parses is skipped.
pub async fn latest(store: &crate::store::Store) -> Result<Vec<(String, String, i64, Report)>, crate::error::Error> {
    let rows: Vec<(String, Option<String>, i64, String)> = sqlx::query_as(
        "SELECT p.device_id, d.model, p.at, p.report FROM tablet_probe p JOIN device d ON d.id = p.device_id \
         WHERE d.revoked = 0 ORDER BY p.at DESC",
    )
    .fetch_all(store.pool())
    .await
    .map_err(oc_kit::OcError::from)?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, model, at, body)| {
            serde_json::from_str(&body).ok().map(|r| (id, model.unwrap_or_default(), at, r))
        })
        .collect())
}

/// A feature libreboox serves (or refuses) once the cluster entry sends the tablet there.
#[derive(Debug, Clone, Serialize)]
pub struct Feature {
    pub label: &'static str,
    pub routes: &'static str,
    /// The cluster entry field that brings the tablet to libreboox.
    pub via: &'static str,
    /// libreboox's state now.
    pub state: State,
    pub state_text: String,
    /// Where it is set: web settings, config keys, environment variables.
    pub set_in: &'static str,
}

/// The features behind the cluster entry and their state from the settings now.
pub fn features(integ: &Integrations) -> Vec<Feature> {
    use crate::settings::Feature as F;
    let ai = &integ.ai;
    let model = |f: F| match ai.model_for(f) {
        Some(m) => (State::Ok, format!("Served by model {}", m.model)),
        None => (State::Warn, "Off: no model chosen (code 100004 \"AI is not set up\")".to_owned()),
    };
    let served = || (State::Ok, "Served by libreboox".to_owned());
    let mut out = Vec::new();
    let mut add = |label, routes, via, (state, state_text): (State, String), set_in| {
        out.push(Feature { label, routes, via, state, state_text, set_in })
    };
    add(
        "Account and sign-in",
        "users/signin, users/me, token/refresh",
        "onyxHostBaseUrl",
        served(),
        "One local account, given to the companion at enrollment (Devices).",
    );
    add(
        "Sync: notes, reader data, calendar",
        "/replicate (WebSocket), users/syncToken",
        "onyxCouchbaseWSSHost, onyxMessageReplicator",
        served(),
        "Sync Gateway: config `[app.gateway] public_url`, `admin_url`, `database` (env `LIBREBOOX__APP__GATEWAY__…`). Status shows its health.",
    );
    add(
        "Note blobs and files",
        "OSS PUT/GET (signed), config/stss",
        "ossConfig",
        served(),
        "Files under config `data_dir` (env `LIBREBOOX__DATA_DIR`).",
    );
    add(
        "Cloud library",
        "Library documents over sync; book files over OSS",
        "onyxCouchbaseWSSHost, ossConfig",
        served(),
        "Integrations → Library.",
    );
    add(
        "Template Hub",
        "/templates/hub, /templates/files",
        "onyxMaterialHostBaseUrl",
        served(),
        "Integrations → Templates.",
    );
    add(
        "AI chat",
        "service/sendMessageWithStream",
        "onyxHostBaseUrl",
        model(F::Chat),
        "Integrations → AI: Chat model, Models on the tablet, Prompts.",
    );
    add(
        "Reading assistant",
        "service/ai/reading",
        "onyxHostBaseUrl",
        model(F::Chat),
        "Integrations → AI: Chat model (Images model for pictures), Prompts.",
    );
    add(
        "Translation (ONYX provider)",
        "service/translate, service/translateViaStream",
        "onyxHostBaseUrl",
        model(F::Translation),
        "Integrations → AI: Translation model (else Chat). Other providers (Bing, Google, Baidu) are called directly.",
    );
    add(
        "Book summary",
        "bookparse/*, /compatible-mode/v1/files",
        "onyxHostBaseUrl",
        model(F::Summary),
        "Integrations → AI: Book summary model (else Chat).",
    );
    add(
        "Meeting minutes",
        "service/ai/meetings/*",
        "onyxHostBaseUrl",
        model(F::Minutes),
        "Integrations → AI: Meeting minutes model (else Images).",
    );
    add(
        "Transcription of recordings",
        "service/asr/createTask, getTask",
        "onyxHostBaseUrl",
        model(F::Transcription),
        "Integrations → AI: Transcription model.",
    );
    add(
        "Cloud OCR (ONYX provider)",
        "service/ocr, service/ocr/file",
        "onyxHostBaseUrl",
        (State::Warn, "Not served: 501, recorded under Requests (planned)".to_owned()),
        "Nothing to set yet.",
    );
    add(
        "Live dictation",
        "service/asr/token, service/volc/speech/LanguageSupport",
        "onyxHostBaseUrl",
        (State::Warn, "Not served: 404, refused (planned)".to_owned()),
        "Nothing to set yet.",
    );
    add(
        "Logs and reports",
        "anything below the log host",
        "onyxLogHostBaseUrl",
        (State::Ok, "Discarded unread (204)".to_owned()),
        "Nothing to set.",
    );
    add(
        "Shop",
        "anything below the shop host",
        "shopBookUrl",
        (State::Ok, "Refused (404)".to_owned()),
        "Nothing to set.",
    );
    add(
        "Telemetry, statistics, app store, backup, push",
        "statistics/*, apks/*, …",
        "onyxHostBaseUrl",
        (State::Ok, "Refused (404), recorded under Requests".to_owned()),
        "Nothing to set.",
    );
    out
}
