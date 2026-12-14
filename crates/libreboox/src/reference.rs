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
//! equal to the rows marked [`Block::Listed`].

use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;
use crate::settings::Integrations;

/// Whether the row's hosts are on libreboox's block list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Block {
    /// On the list: the owner's blocker should stop them.
    Listed,
    /// Named in the list's header, not listed: blocking would break the clock or the
    /// connectivity check until the companion writes those settings.
    NotYet,
    /// Not on the list (shared, general-purpose or the owner's choice).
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
        block: Block::Listed,
        how: "Cluster entry onyxHostBaseUrl = libreboox's base URL, from config `public_url` (env `LIBREBOOX__PUBLIC_URL`); libreboox answers by path (AI: Integrations → AI). The Onyx hosts: your blocker, from the block list.",
    },
    Row {
        id: "content",
        label: "Content host, Send2Boox",
        hosts: &["en-client.boox.com", "eu-client.boox.com", "client.send2boox.com", "send2boox.com"],
        fields: &["clusterHost.onyxContentHostBaseUrl", "clusterHost.onyxSend2BooxHostBaseUrl"],
        settings: &[],
        block: Block::Listed,
        how: "Cluster entry onyxContentHostBaseUrl and onyxSend2BooxHostBaseUrl = the base URL (`public_url`). The Onyx hosts: your blocker.",
    },
    Row {
        id: "templates",
        label: "Template Hub",
        hosts: &[],
        fields: &["clusterHost.onyxMaterialHostBaseUrl"],
        settings: &[],
        block: Block::No,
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
        block: Block::Listed,
        how: "Cluster entry replication fields = wss://<`public_url` host>/replicate, tunnelled to Sync Gateway: config `[app.gateway] public_url` and `admin_url` (env `LIBREBOOX__APP__GATEWAY__PUBLIC_URL`, `LIBREBOOX__APP__GATEWAY__ADMIN_URL`). The Onyx hosts: your blocker.",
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
        how: "Cluster entry ossConfig: every endpoint = the base URL (`public_url`), every bucket = libreboox's own; files under config `data_dir`/blobs. aliyuncs.com is shared by every Aliyun customer: never block it whole.",
    },
    Row {
        id: "shop",
        label: "Shop",
        hosts: &["push.boox.com"],
        fields: &["clusterHost.shopBookUrl"],
        settings: &[],
        block: Block::Listed,
        how: "Cluster entry shopBookUrl = `public_url` + /sink/shop (404, refused). push.boox.com: your blocker.",
    },
    Row {
        id: "log",
        label: "Log and report upload",
        hosts: &["log.boox.com", "en-log.boox.com"],
        fields: &["clusterHost.onyxLogHostBaseUrl"],
        settings: &[],
        block: Block::Listed,
        how: "Cluster entry onyxLogHostBaseUrl = `public_url` + /sink/log (discarded unread). The Onyx hosts: your blocker.",
    },
    Row {
        id: "cloud-data",
        label: "Cloud-storage provider list",
        hosts: &[],
        fields: &["clusterHost.onyxCloudDataHostBaseUrl"],
        settings: &[],
        block: Block::No,
        how: "Cluster entry onyxCloudDataHostBaseUrl = `public_url` + /sink/data (an empty provider list, everything else refused).",
    },
    Row {
        id: "static",
        label: "Static files (cloud fonts)",
        hosts: &["onyx-static.oss-cn-shenzhen.aliyuncs.com"],
        fields: &[],
        settings: &[],
        block: Block::Listed,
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
        how: "Built into the apps, not in the cluster entry. Your blocker.",
    },
    Row {
        id: "ntp",
        label: "Time server",
        hosts: &["ntp1.boox.com", "ntp2.boox.com", "en-ntp.boox.com", "eu-ntp.boox.com"],
        fields: &[],
        settings: &["ntp_server"],
        block: Block::NotYet,
        how: "Android setting ntp_server. libreboox hands the companion Integrations → Tablet, Time server (empty: ptbtime1–3.ptb.de); the companion does not write the setting yet, so these hosts stay off the block list.",
    },
    Row {
        id: "captive",
        label: "Connectivity check",
        hosts: &[],
        fields: &[],
        settings: &["captive_portal_http_url", "captive_portal_https_url", "captive_portal_mode"],
        block: Block::NotYet,
        how: "Android captive-portal settings (stock: en-ntp.boox.com/generate_204). libreboox serves /generate_204 and hands the companion Integrations → Tablet, Captive portal check (empty: `public_url` + /generate_204); the companion does not write the settings yet.",
    },
    Row {
        id: "dev",
        label: "Onyx development, test and factory servers",
        hosts: &[
            "test.boox.com",
            "dev.send2boox.com",
            "cb-dev.send2boox.com",
            "oa.o-in.me",
            "cloud.o-in.me",
            "59.41.197.202",
            "119.23.143.188",
        ],
        fields: &[],
        settings: &[],
        block: Block::Listed,
        how: "Not used by release builds as far as known. Your blocker; the two IP addresses need a firewall rule.",
    },
    Row {
        id: "bytedance",
        label: "ByteDance speech SDK (live dictation, text to speech)",
        hosts: &["openspeech.bytedance.com"],
        fields: &[],
        settings: &[],
        block: Block::Listed,
        how: "Called directly by the apps, never reaches libreboox. Your blocker.",
    },
    Row {
        id: "baidu-tts",
        label: "Baidu text to speech",
        hosts: &["tsn.baidu.com", "tts.baidu.com", "upl.baidu.com"],
        fields: &[],
        settings: &[],
        block: Block::Listed,
        how: "Called directly by the apps, never reaches libreboox. Your blocker.",
    },
    Row {
        id: "baidu-ocr",
        label: "Baidu OCR and translation",
        hosts: &["aip.baidubce.com", "api.fanyi.baidu.com"],
        fields: &[],
        settings: &[],
        block: Block::Listed,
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
        how: "Called directly, only when chosen in an app (for example Bing in the reader's translation). Never reaches libreboox; not on the block list (general-purpose hosts). Add them to your blocker yourself if wanted.",
    },
    Row {
        id: "wechat",
        label: "WeChat login, share, transfer",
        hosts: &["open.weixin.qq.com"],
        fields: &[],
        settings: &[],
        block: Block::No,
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
    serde_json::json!({"version": 1, "hosts": hosts, "settings": settings, "port": 443})
}

/// A setting's value when Android refused to let the companion read it.
pub const UNREADABLE: &str = "?unreadable";

/// Longest text the report keeps per value.
const MAX_TEXT: usize = 512;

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

/// One measured line under a row.
#[derive(Debug, Clone, Serialize)]
pub struct Line {
    pub state: State,
    pub text: String,
}

/// A row with its measured lines.
#[derive(Debug, Clone, Serialize)]
pub struct Judged {
    pub id: &'static str,
    pub label: &'static str,
    pub how: &'static str,
    pub block: &'static str,
    /// The worst line's state (`Info` without lines).
    pub state: State,
    pub lines: Vec<Line>,
}

fn block_text(b: Block) -> &'static str {
    match b {
        Block::Listed => "On the block list",
        Block::NotYet => "Not on the block list yet",
        Block::No => "Not on the block list",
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
    let (blocked, at_libreboox, what) = match (f.dns.as_str(), f.tcp.as_str()) {
        ("none", _) => (true, false, "does not resolve (blocked by DNS)".to_owned()),
        ("ok", _) if !addrs.is_empty() && addrs.iter().all(sinkhole) => {
            (true, false, format!("resolves to {} (blocked by DNS)", f.addresses.join(", ")))
        }
        ("ok", _) if !addrs.is_empty() && addrs.iter().all(|a| server.contains(a)) => {
            (true, true, format!("resolves to libreboox's address ({})", f.addresses.join(", ")))
        }
        ("error", _) => (false, false, "lookup failed (no network?)".to_owned()),
        (_, "open") => (false, false, format!("reachable ({}, port 443 open)", shown(f))),
        (_, "refused") => (true, false, format!("connection refused ({})", shown(f))),
        (_, "timeout") => (true, false, format!("no connection: timed out ({})", shown(f))),
        (_, "unreachable") => (true, false, format!("no connection: unreachable ({})", shown(f))),
        _ => (false, false, "not measured".to_owned()),
    };
    let unknown = f.dns == "error" || (f.dns != "none" && f.tcp == "skipped" && !blocked);
    let state = match block {
        _ if unknown => State::Info,
        Block::Listed if blocked || at_libreboox => State::Ok,
        Block::Listed => State::Warn,
        Block::NotYet if blocked && !at_libreboox => State::Warn,
        Block::NotYet | Block::No => State::Info,
    };
    let text = match (block, state) {
        (Block::Listed, State::Warn) => format!("{}: {what}. Your blocker does not stop it.", f.host),
        (Block::NotYet, State::Warn) => {
            format!("{}: {what}. Blocked while the tablet may still need it (clock, connectivity check).", f.host)
        }
        _ => format!("{}: {what}.", f.host),
    };
    Line { state, text }
}

fn shown(f: &HostFacts) -> String {
    if f.addresses.is_empty() { f.host.clone() } else { f.addresses.join(", ") }
}

/// The value a cluster field should hold (`part.key` of [`crate::boox::cluster::cluster`]).
fn expected_field(cluster: &Value, field: &str) -> Option<String> {
    let (part, key) = field.split_once('.')?;
    cluster.get(part)?.get(key)?.as_str().map(str::to_owned)
}

fn field_line(field: &str, want: Option<&str>, got: Option<&str>) -> Line {
    let name = field.split_once('.').map_or(field, |(_, k)| k);
    match (want, got) {
        (Some(w), Some(g)) if w == g => Line { state: State::Ok, text: format!("{name} = {g}") },
        (Some(w), Some(g)) => Line {
            state: State::Fail,
            text: format!("{name} = {g}, libreboox expects {w}. Update the endpoints in the companion."),
        },
        (_, None) if field == "clusterHost.onyxMaterialHostBaseUrl" => {
            Line { state: State::Info, text: format!("{name}: not in this firmware's cluster entry") }
        }
        (_, None) => Line { state: State::Fail, text: format!("{name}: missing from the tablet's cluster entry") },
        (None, Some(g)) => Line { state: State::Info, text: format!("{name} = {g}") },
    }
}

/// libreboox's value for an Android setting, when it has one.
fn expected_setting(cfg: &Config, integ: &Integrations, key: &str) -> Option<Vec<String>> {
    let s = crate::boox::cluster::settings(cfg, integ);
    match key {
        "ntp_server" => Some(s["ntp"].as_array()?.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()),
        "captive_portal_http_url" | "captive_portal_https_url" => Some(vec![s["captivePortal"].as_str()?.to_owned()]),
        _ => None,
    }
}

fn setting_line(cfg: &Config, integ: &Integrations, key: &str, got: Option<&String>) -> Line {
    if got.is_some_and(|g| g == UNREADABLE) {
        return Line { state: State::Info, text: format!("{key}: Android does not let apps read it") };
    }
    let got_text = got.map_or_else(|| "not set (Android's default)".to_owned(), |v| v.clone());
    match expected_setting(cfg, integ, key) {
        Some(want) if got.is_some_and(|g| want.contains(g)) => {
            Line { state: State::Ok, text: format!("{key} = {got_text}") }
        }
        Some(want) => Line {
            state: State::Warn,
            text: format!(
                "{key} = {got_text}; libreboox hands out {} (the companion does not write it yet)",
                want.join(", ")
            ),
        },
        None => Line { state: State::Info, text: format!("{key} = {got_text}") },
    }
}

/// Judges a report against the reference, row by row; then a last row with the Private DNS
/// settings (a blocker built into Android).
pub fn judge(cfg: &Config, integ: &Integrations, uid: &str, bucket: &str, r: &Report) -> Vec<Judged> {
    let cluster = crate::boox::cluster::cluster(cfg, uid, bucket);
    let server: Vec<IpAddr> = r.server_addresses.iter().filter_map(|a| a.parse().ok()).collect();
    let mut out: Vec<Judged> = ROWS
        .iter()
        .map(|row| {
            let mut lines = Vec::new();
            for field in row.fields {
                let want = expected_field(&cluster, field);
                match &r.cluster {
                    Some(c) => lines.push(field_line(field, want.as_deref(), c.get(*field).map(String::as_str))),
                    None => lines.push(Line {
                        state: State::Info,
                        text: format!(
                            "{}: the cluster entry could not be read",
                            field.split_once('.').map_or(*field, |(_, k)| k)
                        ),
                    }),
                }
            }
            for key in row.settings {
                lines.push(setting_line(cfg, integ, key, r.settings.get(*key)));
            }
            for host in row.hosts {
                match r.hosts.iter().find(|h| h.host == *host) {
                    Some(f) => lines.push(host_line(f, row.block, &server)),
                    None => lines.push(Line { state: State::Info, text: format!("{host}: not measured") }),
                }
            }
            Judged {
                id: row.id,
                label: row.label,
                how: row.how,
                block: block_text(row.block),
                state: worst(&lines),
                lines,
            }
        })
        .collect();
    let lines: Vec<Line> = EXTRA_SETTINGS.iter().map(|k| setting_line(cfg, integ, k, r.settings.get(*k))).collect();
    out.push(Judged {
        id: "private-dns",
        label: "Android Private DNS (a blocker on the tablet)",
        how: "Set on the tablet: Settings, Network, Private DNS. A DNS blocker with the block list here blocks the listed hosts for every app.",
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
