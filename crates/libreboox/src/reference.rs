//! The tablet reference: every host the tablet's apps may call and every setting that routes them,
//! with how libreboox (or the companion's filter, or the owner's own blocker) handles each, and the judgement of what the companion
//! measured on the tablet (`POST /api/v1/companion/probe`).
//!
//! The companion measures, libreboox judges, so the rules live here only:
//! - the cluster entry the tablet really uses (read back by the companion) against
//!   [`crate::boox::cluster::cluster`];
//! - Android's Private DNS settings, for information (BOOX's time server and connectivity check
//!   are accepted BOOX values: their hosts are judged for information only);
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
    /// On the list: the companion's filter (or the owner's own blocker) on the tablet should stop them.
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
    pub block: Block,
    /// Where it is set, in keywords (the table's "Set by").
    pub set_by: &'static str,
    /// How it is handled and what sets it: config keys, environment variables, web settings.
    pub how: &'static str,
    /// Why a host that is not on the list is not blocked, in plain words for the companion's
    /// "Not filtered" section: what BOOX can see and when, and how to block it anyway. Empty for
    /// listed rows.
    pub why: &'static str,
}

/// The reference, in the order the pages show it.
pub const ROWS: &[Row] = &[
    Row {
        id: "main",
        label: "Main API (account, sync control, AI, library, telemetry)",
        hosts: &["data.boox.com", "en-data.boox.com", "eur.boox.com", "en-lon.boox.com"],
        fields: &["clusterHost.onyxHostBaseUrl"],
        block: Block::No,
        set_by: "public_url · LIBREBOOX__PUBLIC_URL",
        how: "Cluster entry onyxHostBaseUrl = libreboox's base URL, from config `public_url` (env `LIBREBOOX__PUBLIC_URL`); libreboox answers by path (AI: Integrations → AI). The Onyx hosts are not on the block list: the cluster entry covers them.",
        why: "Not blocked because the cluster entry already sends the tablet's account, sync, AI, library and telemetry calls to libreboox, so the tablet sends them nothing here. Only if you turn on handwriting recognition does the notes app check its MyScript licence at en-data.boox.com (data.boox.com in China) directly, sending the model and firmware, on activation also the Wi-Fi MAC address and Android ID; add the host as your own entry to block that.",
    },
    Row {
        id: "content",
        label: "Content host, Send2Boox",
        hosts: &["en-client.boox.com", "eu-client.boox.com", "client.send2boox.com", "send2boox.com"],
        fields: &["clusterHost.onyxContentHostBaseUrl", "clusterHost.onyxSend2BooxHostBaseUrl"],
        block: Block::No,
        set_by: "public_url · LIBREBOOX__PUBLIC_URL",
        how: "Cluster entry onyxContentHostBaseUrl and onyxSend2BooxHostBaseUrl = the base URL (`public_url`). The Onyx hosts are not on the block list: the cluster entry covers them.",
        why: "Not blocked because the cluster entry already sends the content host and Send2Boox to libreboox, so the tablet sends nothing to this BOOX host. Blocking it is not needed; add it as your own entry to block it anyway.",
    },
    Row {
        id: "templates",
        label: "Template Hub",
        hosts: &[],
        fields: &["clusterHost.onyxMaterialHostBaseUrl"],
        block: Block::No,
        set_by: "public_url · Integrations → Templates",
        how: "Cluster entry onyxMaterialHostBaseUrl = `public_url` + /templates/hub; templates: Integrations → Templates. Older firmware has no such field.",
        why: "No host of its own: the cluster entry sends the Template Hub to libreboox.",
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
        block: Block::No,
        set_by: "public_url · [app.gateway] public_url, admin_url · LIBREBOOX__APP__GATEWAY__*",
        how: "Cluster entry replication fields = wss://<`public_url` host>/replicate, tunnelled to Sync Gateway: config `[app.gateway] public_url` and `admin_url` (env `LIBREBOOX__APP__GATEWAY__PUBLIC_URL`, `LIBREBOOX__APP__GATEWAY__ADMIN_URL`). The Onyx hosts are not on the block list: the cluster entry covers them.",
        why: "Not blocked because the cluster entry already sends sync (notes, reader data, messages) to libreboox, so your notes never go to this BOOX host. Blocking it is not needed; add it as your own entry to block it anyway.",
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
        block: Block::No,
        set_by: "public_url · data_dir",
        how: "Cluster entry ossConfig: every endpoint = the base URL (`public_url`), every bucket = libreboox's own; files under config `data_dir`/blobs. aliyuncs.com is shared by every Aliyun customer: never block it whole.",
        why: "Not blocked because the cluster entry already sends note files to libreboox's own storage. The Aliyun storage domain is shared by every Aliyun customer, so it is never blocked whole.",
    },
    Row {
        id: "shop",
        label: "Shop",
        hosts: &["push.boox.com"],
        fields: &["clusterHost.shopBookUrl"],
        block: Block::No,
        set_by: "public_url",
        how: "Cluster entry shopBookUrl = `public_url` + /sink/shop (404, refused). push.boox.com is not on the block list: the cluster entry covers it.",
        why: "Not blocked because the cluster entry already sends the shop to libreboox, which refuses it, so the tablet sends nothing to this BOOX host. Blocking it is not needed; add it as your own entry to block it anyway.",
    },
    Row {
        id: "log",
        label: "Log and report upload",
        hosts: &["log.boox.com", "en-log.boox.com"],
        fields: &["clusterHost.onyxLogHostBaseUrl"],
        block: Block::No,
        set_by: "public_url",
        how: "Cluster entry onyxLogHostBaseUrl = `public_url` + /sink/log (discarded unread). The Onyx hosts are not on the block list: the cluster entry covers them.",
        why: "Not blocked because the cluster entry already sends log and report uploads to libreboox, which discards them unread, so no logs reach this BOOX host. Blocking it is not needed; add it as your own entry to block it anyway.",
    },
    Row {
        id: "cloud-data",
        label: "Cloud-storage provider list",
        hosts: &[],
        fields: &["clusterHost.onyxCloudDataHostBaseUrl"],
        block: Block::No,
        set_by: "public_url",
        how: "Cluster entry onyxCloudDataHostBaseUrl = `public_url` + /sink/data (an empty provider list, everything else refused).",
        why: "No host of its own: the cluster entry sends the cloud-storage provider list to libreboox, which answers with an empty list.",
    },
    Row {
        id: "static",
        label: "Static files (cloud fonts)",
        hosts: &["onyx-static.oss-cn-shenzhen.aliyuncs.com"],
        fields: &[],
        block: Block::Listed,
        set_by: "block list",
        how: "Not in the cluster entry: built into the apps. The companion's filter (or your own blocker), this exact host only.",
        why: "",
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
        block: Block::Listed,
        set_by: "block list",
        how: "Built into the apps, not in the cluster entry. The companion's filter (or your own blocker).",
        why: "",
    },
    Row {
        id: "ntp",
        label: "Time server",
        hosts: &["ntp1.boox.com", "ntp2.boox.com"],
        fields: &[],
        block: Block::No,
        set_by: "BOOX launcher",
        how: "Accepted: the BOOX launcher writes ntp1.boox.com into Android's ntp_server whenever Wi-Fi connects. BOOX sees the tablet's IP address and when it goes online; nothing else is sent.",
        why: "Accepted on purpose: the BOOX launcher sets this as the tablet's time server again whenever Wi-Fi connects, so it cannot be replaced. BOOX sees only the tablet's IP address and when it goes online. You can add it as your own entry to block it; the tablet then gets no network time.",
    },
    Row {
        id: "captive",
        label: "Connectivity check",
        // The stock setting (en-ntp.boox.com) and BOOX's NetworkStack defaults when it is missing
        // (boox.com: Chinese locale). Google's addresses in it are out of scope (owner, 2026-12-14).
        hosts: &["en-ntp.boox.com", "en-rom.boox.com", "boox.com"],
        fields: &[],
        block: Block::No,
        set_by: "BOOX launcher",
        how: "Accepted: the BOOX launcher writes its connectivity-check setting (captive_portal_http_url_config: en-ntp.boox.com and Google) on every start. BOOX sees the tablet's IP address and when it goes online; nothing else is sent.",
        why: "Accepted on purpose: the BOOX launcher sets BOOX's connectivity check again on every start, and the tablet calls it whenever it connects to a network, so it cannot be replaced. BOOX sees only the tablet's IP address and when it goes online. You can add it as your own entry to block it; Android may then show the Wi-Fi as without internet.",
    },
    Row {
        id: "launcher-check",
        label: "BOOX launcher's own connectivity check",
        // Also en-ntp.boox.com (accepted, connectivity check row) and Google's clients1/clients3
        // (not listed: Google is out of scope, owner 2026-12-14).
        hosts: &[
            "eu-ntp.boox.com",
            "ntp.send2boox.com",
            "connectivitycheck.platform.hicloud.com",
            "connect.rom.miui.com",
        ],
        fields: &[],
        block: Block::Listed,
        set_by: "block list",
        how: "Built into the BOOX launcher (CheckCaptivePortalRequest), not configurable: BOOX's, Huawei's and Xiaomi's check addresses. The companion's filter (or your own blocker).",
        why: "",
    },
    Row {
        id: "dev",
        label: "Onyx development, test and factory servers",
        hosts: &["test.boox.com", "dev.send2boox.com", "cb-dev.send2boox.com", "oa.o-in.me", "cloud.o-in.me"],
        fields: &[],
        block: Block::Listed,
        set_by: "block list",
        how: "Not used by release builds as far as known. The companion's filter (or your own blocker). (Two IP addresses, 59.41.197.202 and 119.23.143.188, are built in too; a DNS blocker cannot block them.)",
        why: "",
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
        block: Block::Listed,
        set_by: "block list",
        how: "Called directly by the apps, never reaches libreboox. The companion's filter (or your own blocker).",
        why: "",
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
        block: Block::Listed,
        set_by: "block list",
        how: "Built into the sync app's speech recognition (com.baidu.speech), with its usage statistics (yuyin.baidu.com) and HTTP-DNS. Never reaches libreboox. The companion's filter (or your own blocker).",
        why: "",
    },
    Row {
        id: "baidu-tts",
        label: "Baidu text to speech",
        hosts: &["tsn.baidu.com", "tts.baidu.com", "upl.baidu.com"],
        fields: &[],
        block: Block::Listed,
        set_by: "block list",
        how: "Called directly by the apps, never reaches libreboox. The companion's filter (or your own blocker).",
        why: "",
    },
    Row {
        id: "baidu-ocr",
        label: "Baidu OCR and translation",
        hosts: &["aip.baidubce.com", "api.fanyi.baidu.com"],
        fields: &[],
        block: Block::Listed,
        set_by: "block list",
        how: "Called directly by the apps, never reaches libreboox. The companion's filter (or your own blocker).",
        why: "",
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
        block: Block::No,
        set_by: "your own entries (optional)",
        how: "Called directly, only when chosen in an app (for example Bing in the reader's translation). Never reaches libreboox; not on the block list (general-purpose hosts). Add them as your own entries if wanted.",
        why: "Not blocked because these are general-purpose Google, Microsoft and Tencent services, called only when you choose that engine for OCR or translation in an app (for example Bing in the reader). Leave them unselected, or add them as your own entries to block them.",
    },
    Row {
        id: "wechat",
        label: "WeChat login, share, transfer",
        hosts: &["open.weixin.qq.com"],
        fields: &[],
        block: Block::No,
        set_by: "your own entries (optional)",
        how: "Only on user action; never reaches libreboox. Not on the block list.",
        why: "Not blocked because the apps call WeChat only when you log in, share or transfer with WeChat yourself. Add it as your own entry to block it.",
    },
];

/// The Android settings the companion reads (Private DNS shows a system blocker).
pub const SETTINGS: [&str; 2] = ["private_dns_mode", "private_dns_specifier"];

/// What the companion is asked to measure (`GET /api/v1/companion/reference`).
pub fn request(custom: &[String]) -> Value {
    let mut hosts: Vec<&str> = ROWS.iter().flat_map(|r| r.hosts.iter().copied()).collect();
    hosts.dedup();
    hosts.extend(custom.iter().map(|c| measured(c)));
    serde_json::json!({"version": 1, "hosts": hosts, "settings": SETTINGS, "port": 443})
}

/// The hosts of the rows on the block list, in list order.
pub fn listed() -> Vec<&'static str> {
    ROWS.iter().filter(|r| r.block == Block::Listed).flat_map(|r| r.hosts.iter().copied()).collect()
}

/// The host measured for a custom entry: `*.x.org` is measured as `x.org`.
fn measured(entry: &str) -> &str {
    entry.strip_prefix("*.").unwrap_or(entry)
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

/// Most cluster entry fields a report keeps (the entry has about 20).
const MAX_CLUSTER: usize = 64;
/// Most hosts a report keeps: every host of the rows plus every custom entry the owner may have.
fn max_hosts() -> usize {
    ROWS.iter().map(|r| r.hosts.len()).sum::<usize>() + crate::settings::MAX_FILTER_ENTRIES
}
/// Most addresses per host a report keeps.
const MAX_ADDRESSES: usize = 16;
const DNS: [&str; 4] = ["ok", "none", "error", "skipped"];
const TCP: [&str; 5] = ["open", "refused", "timeout", "unreachable", "skipped"];

impl Report {
    /// Makes the report fit what libreboox keeps instead of refusing it, so one odd value never
    /// loses the whole measurement: hosts the reference did not ask for (its rows and the owner's `custom` entries) or with unknown results,
    /// addresses that are no IP address and settings not asked for are dropped; an IPv6 zone
    /// (`%wlan0`) is cut off; control characters in texts become spaces and texts are cut to
    /// [`MAX_TEXT`] bytes; lists are cut to their limits, the cluster entry's judged fields kept
    /// first. `false` only for another report version.
    pub fn sanitize(&mut self, custom: &[String]) -> bool {
        if self.version != 1 {
            return false;
        }
        let mut asked: Vec<&str> = ROWS.iter().flat_map(|r| r.hosts.iter().copied()).collect();
        asked.extend(custom.iter().map(|c| measured(c)));
        self.server_addresses = addresses(std::mem::take(&mut self.server_addresses));
        self.hosts.retain(|h| {
            asked.contains(&h.host.as_str()) && DNS.contains(&h.dns.as_str()) && TCP.contains(&h.tcp.as_str())
        });
        self.hosts.truncate(max_hosts());
        for h in &mut self.hosts {
            h.addresses = addresses(std::mem::take(&mut h.addresses));
        }
        self.settings.retain(|k, _| SETTINGS.contains(&k.as_str()));
        for v in self.settings.values_mut() {
            *v = text(v);
        }
        if let Some(c) = self.cluster.take() {
            let judged: Vec<&str> = ROWS.iter().flat_map(|r| r.fields.iter().copied()).collect();
            let (first, rest): (Vec<_>, Vec<_>) = c
                .into_iter()
                .filter(|(k, _)| k.len() <= MAX_TEXT && !k.chars().any(char::is_control))
                .partition(|(k, _)| judged.contains(&k.as_str()));
            self.cluster = Some(first.into_iter().chain(rest).take(MAX_CLUSTER).map(|(k, v)| (k, text(&v))).collect());
        }
        true
    }
}

/// The IP addresses among `v`, an IPv6 zone cut off, at most [`MAX_ADDRESSES`].
fn addresses(v: Vec<String>) -> Vec<String> {
    v.into_iter()
        .filter_map(|a| {
            let a = a.split('%').next().unwrap_or_default();
            a.parse::<IpAddr>().is_ok().then(|| a.to_owned())
        })
        .take(MAX_ADDRESSES)
        .collect()
}

/// `s` with control characters as spaces, cut to at most [`MAX_TEXT`] bytes on a character boundary.
fn text(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_TEXT));
    for c in s.chars().map(|c| if c.is_control() { ' ' } else { c }) {
        if out.len() + c.len_utf8() > MAX_TEXT {
            break;
        }
        out.push(c);
    }
    out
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

/// Where the companion's overview files a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Group {
    /// Named in the overview's problem list (every `Warn` and `Fail` line).
    Problem,
    /// A listed host that is blocked.
    Blocked,
    /// Sent to libreboox (DNS or a cluster field).
    Libreboox,
    /// One of the owner's entries, blocked.
    Custom,
    /// A host that is not on the list, reachable as it may be.
    NotFiltered,
    /// Information only: settings, unmeasured, unknown.
    Info,
}

/// One measured item under a row, in keywords for the table and as a sentence for the companion.
#[derive(Debug, Clone, Serialize)]
pub struct Line {
    pub state: State,
    /// The companion's section for this line.
    pub group: Group,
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
    /// For a host in the "Not filtered" group: why it is not blocked ([`Row::why`]); omitted otherwise.
    #[serde(skip_serializing_if = "str::is_empty")]
    pub why: &'static str,
}

impl Line {
    fn new(state: State, item: &str, via: &'static str, expected: &str, result: String) -> Self {
        let text = format!("{item}: {result} (expected: {expected})");
        let group = if matches!(state, State::Warn | State::Fail) { Group::Problem } else { Group::Info };
        Line {
            state,
            group,
            item: item.to_owned(),
            via,
            expected: bare(expected),
            result: bare(&result),
            text,
            why: "",
        }
    }

    /// Files the line in `group` unless it is a problem.
    fn in_group(mut self, group: Group) -> Self {
        if self.group != Group::Problem {
            self.group = group;
        }
        self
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
    /// Backticks mark code; the web page shows it as code, the companion's JSON gets plain text.
    #[serde(serialize_with = "plain")]
    pub how: &'static str,
    /// Where it is set, in keywords.
    pub set_by: &'static str,
    pub block: &'static str,
    /// The worst line's state (`Info` without lines).
    pub state: State,
    pub lines: Vec<Line>,
}

/// `how` for the companion: its text view would show the backticks literally.
fn plain<S: serde::Serializer>(how: &&'static str, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&how.replace('`', ""))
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
    let group = match (at_libreboox, block) {
        _ if unknown => Group::Info,
        (true, _) => Group::Libreboox,
        (_, Block::Listed) => Group::Blocked,
        (_, Block::No) => Group::NotFiltered,
    };
    Line::new(state, &f.host, via(block), host_expected(block), result).in_group(group)
}

/// One of the owner's entries: blocked is as wanted, reachable is a problem.
fn custom_line(entry: &str, f: Option<&HostFacts>, server: &[IpAddr]) -> Line {
    let Some(f) = f else { return Line::new(State::Info, entry, CUSTOM_VIA, "blocked", "not measured".to_owned()) };
    let mut line = host_line(&HostFacts { host: entry.to_owned(), ..f.clone() }, Block::Listed, server);
    line.via = CUSTOM_VIA;
    if line.group == Group::Blocked {
        line.group = Group::Custom;
    }
    line
}

const CUSTOM_VIA: &str = "your entry";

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
    let line = Line::new(state, name, "cluster entry", &expected, result);
    if state == State::Ok { line.in_group(Group::Libreboox) } else { line }
}

/// A setting's value for the table: an empty one as `empty`.
fn shown(v: &str) -> String {
    if v.is_empty() { "empty".to_owned() } else { v.to_owned() }
}

/// No Android setting is libreboox's to set: each is shown for information.
fn setting_line(key: &str, got: Option<&String>) -> Line {
    let result = match got {
        Some(g) if g == UNREADABLE => "unreadable".to_owned(),
        Some(g) => shown(g),
        None => "unset".to_owned(),
    };
    if key == "private_dns_mode" && got.is_some_and(|g| g == "hostname") {
        // Strict Private DNS sends every lookup past the filter.
        let result = "hostname (bypasses the filter)".to_owned();
        return Line::new(State::Warn, key, "Android setting", "off or automatic", result);
    }
    Line::new(State::Info, key, "Android setting", "—", result)
}

/// A line before any measurement: what is expected, nothing measured.
fn unmeasured(item: &str, via: &'static str, expected: &str) -> Line {
    Line::new(State::Info, item, via, expected, "—".to_owned())
}

/// Judges a report against the reference, row by row, then a last row with the Private DNS
/// settings (a blocker built into Android). `custom` are the owner's entries, a row of their own.
/// Without a report: the expectations only.
pub fn judge(cfg: &Config, uid: &str, bucket: &str, r: Option<&Report>, custom: &[String]) -> Vec<Judged> {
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
            for host in row.hosts {
                lines.push(match r.map(|r| r.hosts.iter().find(|h| h.host == *host)) {
                    None => unmeasured(host, via(row.block), host_expected(row.block)),
                    Some(Some(f)) => {
                        let mut line = host_line(f, row.block, &server);
                        if line.group == Group::NotFiltered {
                            line.why = row.why;
                        }
                        line
                    }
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
    let lines: Vec<Line> = custom
        .iter()
        .map(|c| match r {
            None => unmeasured(c, CUSTOM_VIA, "blocked"),
            Some(r) => custom_line(c, r.hosts.iter().find(|h| h.host == measured(c)), &server),
        })
        .collect();
    out.push(Judged {
        id: "custom",
        label: "Your entries",
        how: "Your own entries (Tablet page, Your blocked hosts): each blocks the name and its subdomains on the tablet, like the block list.",
        set_by: "web: Tablet → Your blocked hosts",
        block: "",
        state: worst(&lines),
        lines,
    });
    let lines: Vec<Line> = SETTINGS
        .iter()
        .map(|k| match r {
            None => unmeasured(k, "Android setting", "—"),
            Some(r) => setting_line(k, r.settings.get(*k)),
        })
        .collect();
    out.push(Judged {
        id: "private-dns",
        label: "Android Private DNS",
        how: "Set on the tablet: Settings, Network, Private DNS. Set to a host name (strict), it sends every lookup past the companion's filter.",
        set_by: "tablet: Settings → Network → Private DNS",
        block: "",
        state: State::Info,
        lines,
    });
    out
}

/// How many lines are problems.
pub fn problems(rows: &[Judged]) -> usize {
    rows.iter().flat_map(|r| &r.lines).filter(|l| l.group == Group::Problem).count()
}

/// The two addresses built into the apps: a DNS filter cannot see them, so they are not measured.
pub const NOT_MEASURED: [&str; 2] = ["59.41.197.202", "119.23.143.188"];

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
