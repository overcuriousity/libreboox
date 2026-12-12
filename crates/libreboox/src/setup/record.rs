//! The setup record: per tablet (keyed by the companion's random installation id), every value a step
//! changed, as it was before. It drives Undo, the Devices page and the copy the tablet keeps
//! (provider `record-put`). It holds data only: the undo commands are fixed templates (below) that
//! the runners carry themselves, so the script can undo offline and nothing on the tablet can hand a
//! runner a command to execute.
//!
//! # JSON (`GET /api/v1/setup/record/{id}`, the `record` of a report answer, the tablet's copy)
//!
//! One canonical serialisation ([`canonical`]): fields in exactly this order, no whitespace, no
//! escapes. A decoded tablet copy must be a single line (no LF, CR or NUL) and match
//! [`TABLET_PATTERN`] as a whole (POSIX ERE: `grep -Ex`;
//! JavaScript: `new RegExp('^(?:' + TABLET_PATTERN + ')$')`), have no duplicate key and carry the
//! tablet's `installationId`; otherwise it is ignored ([`parse_tablet_copy`] is the reference).
//! `record-get` answers `Result: Bundle[{ok=true, record=<base64url without padding>}]`: capture
//! after `record=` up to the next `,` or `}`, add `=` padding to a multiple of 4, decode.
//!
//! ```json
//! {"version":1,"installationId":"<uuid>","companion":"0.1.0 (1)","createdAt":1800000000,
//!  "updatedAt":1800000100,
//!  "entries":[{"key":"pkg:com.onyx.igetshop","before":"0"}],
//!  "steps":[{"id":"provision","ok":true,"at":1800000050}]}
//! ```
//!
//! `key` and `before` follow the grammar below, so they never contain `"`, `\`, `'`, whitespace or
//! control characters. `companion` (the stored APK's "versionName (versionCode)") is reduced to
//! `[A-Za-z0-9._+() -]{0,100}`. `installationId` is a
//! lowercase hyphenated UUID; `steps[].id` is a step id. `companion` is null until a `provision` or
//! `grant` report says ok.
//!
//! # Grammar (runners must refuse an entry that does not match, and run nothing for it)
//!
//! `<P>` package, `<N>` setting name, `<OP>` app op: `[A-Za-z0-9._]{1,200}`. `<T>`: `system`,
//! `secure` or `global`. `<V>`: `[A-Za-z0-9._@+/:-]{0,200}`.
//!
//! | key | before |
//! |---|---|
//! | `pkg:<P>` | `0` `1` `2` `3` `4` (the `enabled=N` of user 0) or `absent` |
//! | `setting:<T>:<N>` | `absent` (no row), `null` (a row whose value is NULL), `=<V>` |
//! | `appop:<P>:<OP>` | `allow` `ignore` `deny` `default` `foreground` `errored` |
//!
//! Today's Setup records `pkg:` keys only. `setting:` and `appop:` keys are in records earlier
//! versions wrote (their VPN/DNS app step, dropped on 2026-12-12, recorded
//! `appop:com.celzero.bravedns:ACTIVATE_VPN`, `setting:secure:always_on_vpn_app`,
//! `setting:secure:always_on_vpn_lockdown` and `setting:global:private_dns_mode`). They stay in the
//! grammar, the pattern and the undo templates, and both runners keep every template, so Undo
//! (offline too, from the tablet's copy alone) restores an old record in full.
//!
//! # Undo templates (the contract for both runners; `undo_for` builds the same strings)
//!
//! Run in the device shell; the entry is restored when a stdout line is `LBX_OK`.
//!
//! | entry | command |
//! |---|---|
//! | `pkg:<P>` = `0` | `pm default-state --user 0 <P> >/dev/null; v=$(dumpsys package <P> \| grep 'User 0:.*installed=true'); v=${v##*enabled=}; v=${v%% *}; case $v in 0) echo LBX_OK;; esac` |
//! | `pkg:<P>` = `1` | `pm enable --user 0 <P> >/dev/null; v=$(dumpsys package <P> \| grep 'User 0:.*installed=true'); v=${v##*enabled=}; v=${v%% *}; case $v in 1) echo LBX_OK;; esac` |
//! | `pkg:<P>` = `2` `3` `4` `absent` | nothing to restore: `echo LBX_OK` |
//! | `setting:<T>:<N>` = `absent` | `settings delete <T> <N> >/dev/null; case $(settings get <T> <N>) in null) echo LBX_OK;; esac` |
//! | `setting:<T>:<N>` = `null` | `settings put <T> <N> null >/dev/null; case $(settings get <T> <N>) in null) echo LBX_OK;; esac` |
//! | `setting:<T>:<N>` = `=<V>`, V not empty | `settings put <T> <N> <V> >/dev/null; case x$(settings get <T> <N>) in x<V>) echo LBX_OK;; esac` |
//! | `setting:<T>:<N>` = `=` | `settings put <T> <N> '' >/dev/null; case x$(settings get <T> <N>) in x) echo LBX_OK;; esac` |
//! | `appop:<P>:<OP>` = `<M>`, M not `default` | `appops set <P> <OP> <M>; o=$(appops get <P> <OP>); case $o in *'<OP>: <M>'*) echo LBX_OK;; esac` |
//! | `appop:<P>:<OP>` = `default` | `appops set <P> <OP> default; o=$(appops get <P> <OP>); case $o in *'<OP>: default'*\|*'No operations'*) echo LBX_OK;; esac` |
//!
//! (`\|` in this table is a plain `|`.) Packages are restored to exactly the recorded state (main design §9):
//! `0` (default) with `pm default-state --user 0`, `1` with `pm enable --user 0` (`pm enable` would
//! leave a `0` at `1`; checked on the Go 10.3).
//!
//! # Which copy Restore uses
//!
//! Both, merged ([`restore_plan`]): the union of keys; for a key in both, the tablet's before value
//! (spec §6.2: the tablet's copy is what was changed there); libreboox's entries in record order,
//! then tablet-only keys sorted. Offline, the tablet's copy alone; neither copy → "nothing to undo"
//! before anything changes. One entry outside the grammar → nothing runs. A failed undo does not
//! stop the others; the restore report then has `ok:false` and `failed:[keys]`.
//! Runners put the record on the tablet after every report that carries before values, before the
//! step's action, so the tablet's copy is never behind a change.
//!
//! # `lines` (`?format=lines`)
//!
//! Escaped like the step list. First line `libreboox-record<TAB>1<TAB><installationId><TAB><n>`,
//! then one line per entry: `key<TAB>before`.

use std::collections::HashMap;

use oc_kit::OcError;
use serde::{Deserialize, Serialize};

use super::steps::{OK, escape, join};
use crate::error::Error;
use crate::store::Store;

pub const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetupRecord {
    pub version: u32,
    pub installation_id: String,
    pub companion: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub entries: Vec<Entry>,
    pub steps: Vec<StepState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub key: String,
    pub before: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepState {
    pub id: String,
    pub ok: bool,
    pub at: i64,
}

impl SetupRecord {
    fn new(installation_id: &str, now: i64) -> Self {
        Self {
            version: VERSION,
            installation_id: installation_id.into(),
            companion: None,
            created_at: now,
            updated_at: now,
            entries: Vec::new(),
            steps: Vec::new(),
        }
    }

    /// Packages setup disabled (recorded as enabled before).
    pub fn disabled(&self) -> usize {
        self.entries.iter().filter(|e| e.key.starts_with("pkg:") && matches!(e.before.as_str(), "0" | "1")).count()
    }

    /// Android settings and app ops setup changed.
    pub fn settings(&self) -> usize {
        self.entries.iter().filter(|e| !e.key.starts_with("pkg:")).count()
    }

    /// When the last `finish` reported ok.
    pub fn finished_at(&self) -> Option<i64> {
        self.steps.iter().find(|s| s.id == "finish" && s.ok).map(|s| s.at)
    }

    pub fn lines(&self) -> String {
        let mut out =
            format!("libreboox-record\t{}\t{}\t{}\n", self.version, escape(&self.installation_id), self.entries.len());
        for e in &self.entries {
            out.push_str(&join(&[e.key.clone(), e.before.clone()]));
            out.push('\n');
        }
        out
    }
}

/// A name the device shell may see unquoted.
fn is_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
}

/// A setting value that needs no quoting and has no `"`/`\`.
fn is_value(s: &str) -> bool {
    s.len() <= 200 && s.chars().all(|c| c.is_ascii_alphanumeric() || "._@+/:-".contains(c))
}

const APPOP_MODES: [&str; 6] = ["allow", "ignore", "deny", "default", "foreground", "errored"];

/// The undo command (template above) for `key` recorded as `before`, or `None` when either breaks
/// the grammar.
pub fn undo_for(key: &str, before: &str) -> Option<String> {
    let parts: Vec<&str> = key.split(':').collect();
    match parts.as_slice() {
        ["pkg", p] if is_name(p) => match before {
            "0" | "1" => {
                let pm = if before == "0" { "default-state" } else { "enable" };
                Some(format!(
                    "pm {pm} --user 0 {p} >/dev/null; v=$(dumpsys package {p} | grep 'User 0:.*installed=true'); v=${{v##*enabled=}}; v=${{v%% *}}; case $v in {before}) echo {OK};; esac"
                ))
            }
            "2" | "3" | "4" | "absent" => Some(format!("echo {OK}")),
            _ => None,
        },
        ["setting", t @ ("system" | "secure" | "global"), n] if is_name(n) => {
            let read = format!("settings get {t} {n}");
            match before {
                "absent" => {
                    Some(format!("settings delete {t} {n} >/dev/null; case $({read}) in null) echo {OK};; esac"))
                }
                "null" => {
                    Some(format!("settings put {t} {n} null >/dev/null; case $({read}) in null) echo {OK};; esac"))
                }
                v => {
                    let v = v.strip_prefix('=')?;
                    if !is_value(v) {
                        return None;
                    }
                    let put = if v.is_empty() { "''" } else { v };
                    Some(format!("settings put {t} {n} {put} >/dev/null; case x$({read}) in x{v}) echo {OK};; esac"))
                }
            }
        }
        ["appop", p, op] if is_name(p) && is_name(op) && APPOP_MODES.contains(&before) => {
            let extra = if before == "default" { "|*'No operations'*" } else { "" };
            Some(format!(
                "appops set {p} {op} {before}; o=$(appops get {p} {op}); case $o in *'{op}: {before}'*{extra}) echo {OK};; esac"
            ))
        }
        _ => None,
    }
}

/// The companion version as the record holds it: only `[A-Za-z0-9._+() -]`, at most 100 characters.
pub fn clean(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric() || "._+() -".contains(*c)).take(100).collect()
}

/// The whole-string pattern (POSIX ERE, also a valid JavaScript `RegExp` source; anchor it with
/// `^…$` there, use `grep -Ex` in the script) the decoded tablet copy must match. It fixes the field
/// order and forbids whitespace and escapes; the grammar of each before value and duplicate keys
/// are checked after it ([`parse_tablet_copy`] is the reference).
pub const TABLET_PATTERN: &str = concat!(
    r#"\{"version":1,"installationId":"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}","#,
    r#""companion":(null|"[A-Za-z0-9._+() -]{0,100}"),"createdAt":[0-9]{1,15},"updatedAt":[0-9]{1,15},"#,
    r#""entries":\[(\{"key":"(pkg:[A-Za-z0-9._]{1,200}|setting:(system|secure|global):[A-Za-z0-9._]{1,200}|appop:[A-Za-z0-9._]{1,200}:[A-Za-z0-9._]{1,200})","before":"[A-Za-z0-9._@+/:=-]{0,201}"\}"#,
    r#"(,\{"key":"(pkg:[A-Za-z0-9._]{1,200}|setting:(system|secure|global):[A-Za-z0-9._]{1,200}|appop:[A-Za-z0-9._]{1,200}:[A-Za-z0-9._]{1,200})","before":"[A-Za-z0-9._@+/:=-]{0,201}"\})*)?\],"#,
    r#""steps":\[(\{"id":"[a-z0-9.-]{1,100}","ok":(true|false),"at":[0-9]{1,15}\}(,\{"id":"[a-z0-9.-]{1,100}","ok":(true|false),"at":[0-9]{1,15}\})*)?\]\}"#
);

/// The one serialisation of a record that libreboox hands out and runners put on the tablet:
/// fields in the struct's order, no whitespace, no escapes (every value is in its grammar).
pub fn canonical(r: &SetupRecord) -> String {
    serde_json::to_string(r).unwrap_or_default()
}

/// Reads a decoded tablet copy strictly: exactly the canonical form of a version-1 record of
/// `installation`, every entry in the grammar, no duplicate key. The error says why.
pub fn parse_tablet_copy(text: &str, installation: &str) -> Result<SetupRecord, String> {
    let r: SetupRecord = serde_json::from_str(text).map_err(|e| format!("not a record: {e}"))?;
    if r.version != VERSION {
        return Err("another record version".into());
    }
    if r.installation_id != installation {
        return Err("another tablet's record".into());
    }
    if r.companion.as_deref().is_some_and(|c| clean(c) != c) {
        return Err("companion outside its grammar".into());
    }
    for (i, e) in r.entries.iter().enumerate() {
        if undo_for(&e.key, &e.before).is_none() {
            return Err(format!("entry {} outside the grammar", e.key));
        }
        if r.entries[..i].iter().any(|o| o.key == e.key) {
            return Err(format!("duplicate key {}", e.key));
        }
    }
    let id_ok = |id: &str| {
        !id.is_empty()
            && id.len() <= 100
            && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
    };
    if r.steps.iter().any(|s| !id_ok(&s.id) || s.at < 0) || r.created_at < 0 || r.updated_at < 0 {
        return Err("a field outside its grammar".into());
    }
    if canonical(&r) != text {
        return Err("not in the canonical form".into());
    }
    Ok(r)
}

/// Why Restore runs nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// Neither libreboox nor the tablet has a record.
    Nothing,
    /// This key (or its before value) breaks the grammar.
    Bad(String),
}

/// What Restore runs, in order: libreboox's entries in record order, then keys only the tablet's
/// copy has, sorted by key; the tablet's value wins for a key in both. Every entry is checked
/// against the grammar first: one bad entry and nothing runs.
pub fn restore_plan(server: Option<&SetupRecord>, tablet: Option<&SetupRecord>) -> Result<Vec<Entry>, Refused> {
    if server.is_none() && tablet.is_none() {
        return Err(Refused::Nothing);
    }
    let plan = merge(server, tablet);
    if let Some(bad) = plan.iter().find(|e| undo_for(&e.key, &e.before).is_none()) {
        return Err(Refused::Bad(bad.key.clone()));
    }
    Ok(plan)
}

/// Whether `key` is a key of the grammar (any before value).
pub fn valid_key(key: &str) -> bool {
    ["0", "absent", "allow"].iter().any(|b| undo_for(key, b).is_some())
}

/// The union of both copies, the tablet's value winning for a key in both. Order: libreboox's
/// entries in record order, then keys only the tablet has, sorted by key. No grammar check (see
/// [`restore_plan`]).
pub fn merge(server: Option<&SetupRecord>, tablet: Option<&SetupRecord>) -> Vec<Entry> {
    let mut out: Vec<Entry> = server.map(|r| r.entries.clone()).unwrap_or_default();
    let mut only: Vec<Entry> = Vec::new();
    for e in tablet.map(|r| r.entries.as_slice()).unwrap_or_default() {
        match out.iter_mut().find(|o| o.key == e.key) {
            Some(o) => o.before.clone_from(&e.before),
            None => only.push(e.clone()),
        }
    }
    only.sort_by(|a, b| a.key.cmp(&b.key));
    out.extend(only);
    out
}

/// One report, already validated.
pub struct Change<'a> {
    pub step: &'a str,
    pub ok: Option<bool>,
    /// `(key, before)`, each valid for [`undo_for`].
    pub before: Vec<(String, String)>,
    /// Set as the record's `companion` when present.
    pub companion: Option<String>,
}

/// The step whose ok report starts a record (Setup's provision); otherwise only before values do.
const STARTS_RECORD: &str = "provision";

/// One device's record, for the Devices page.
#[derive(Debug, Clone)]
pub struct Summary {
    pub companion: Option<String>,
    pub updated_at: i64,
    pub disabled: usize,
    pub settings: usize,
    /// Entries left to undo (none after a successful Undo).
    pub entries: usize,
}

fn parse(json: &str) -> Result<SetupRecord, Error> {
    serde_json::from_str(json).map_err(|e| Error::Config(format!("A stored setup record is unreadable: {e}.")))
}

fn to_json(r: &SetupRecord) -> Result<String, Error> {
    serde_json::to_string(r).map_err(|e| Error::Config(format!("Cannot write a setup record: {e}.")))
}

impl Store {
    pub async fn setup_record(&self, installation: &str) -> Result<Option<SetupRecord>, Error> {
        let row = sqlx::query_scalar!("SELECT record FROM setup_record WHERE installation_id = ?", installation)
            .fetch_optional(self.pool())
            .await
            .map_err(OcError::from)?;
        row.as_deref().map(parse).transpose()
    }

    /// Applies a report. A record is created only by a report with before values or by an ok
    /// `provision` (so an Update of a tablet never set up over USB leaves none); other reports
    /// update an existing record or do nothing (`None`). Before values are added only for keys not
    /// recorded yet (a re-run keeps the first value); the step's result replaces its previous one;
    /// an ok `restore` clears the entries (the tablet is back at those values).
    pub async fn apply_report(&self, installation: &str, c: Change<'_>) -> Result<Option<SetupRecord>, Error> {
        let now = (self.clock)();
        let mut tx = self.pool().begin().await.map_err(OcError::from)?;
        let row = sqlx::query_scalar!("SELECT record FROM setup_record WHERE installation_id = ?", installation)
            .fetch_optional(&mut *tx)
            .await
            .map_err(OcError::from)?;
        let mut r = match row {
            Some(json) => parse(&json)?,
            None if !c.before.is_empty() || (c.step == STARTS_RECORD && c.ok == Some(true)) => {
                SetupRecord::new(installation, now)
            }
            None => return Ok(None),
        };
        for (key, before) in c.before {
            if !r.entries.iter().any(|e| e.key == key) {
                r.entries.push(Entry { key, before });
            }
        }
        if let Some(ok) = c.ok {
            r.steps.retain(|s| s.id != c.step);
            r.steps.push(StepState { id: c.step.into(), ok, at: now });
            if ok && c.step == "restore" {
                r.entries.clear();
            }
        }
        if let Some(v) = c.companion {
            r.companion = Some(v);
        }
        r.updated_at = now;
        let json = to_json(&r)?;
        sqlx::query!(
            "INSERT INTO setup_record (installation_id, record, updated_at) VALUES (?, ?, ?)
             ON CONFLICT(installation_id) DO UPDATE SET record = excluded.record, updated_at = excluded.updated_at",
            installation,
            json,
            now
        )
        .execute(&mut *tx)
        .await
        .map_err(OcError::from)?;
        tx.commit().await.map_err(OcError::from)?;
        Ok(Some(r))
    }

    /// The setup record of each device that has one, by device id.
    pub async fn setup_summaries(&self) -> Result<HashMap<String, Summary>, Error> {
        let rows = sqlx::query!(
            r#"SELECT d.id AS "id!", r.record AS "record!" FROM device d
               JOIN setup_record r ON r.installation_id = d.installation_id"#
        )
        .fetch_all(self.pool())
        .await
        .map_err(OcError::from)?;
        let mut out = HashMap::new();
        for row in rows {
            match parse(&row.record) {
                Ok(r) => {
                    out.insert(
                        row.id,
                        Summary {
                            companion: r.companion.clone(),
                            updated_at: r.updated_at,
                            disabled: r.disabled(),
                            settings: r.settings(),
                            entries: r.entries.len(),
                        },
                    );
                }
                Err(e) => tracing::warn!("{e}"),
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn undo_commands_restore_exactly() {
        // Exact restore (main design §9): 0 (default) via default-state, 1 via enable; each read back exactly.
        let zero = undo_for("pkg:com.onyx.igetshop", "0").unwrap();
        assert!(zero.starts_with("pm default-state --user 0 com.onyx.igetshop >/dev/null;"), "{zero}");
        assert!(zero.ends_with("case $v in 0) echo LBX_OK;; esac"), "{zero}");
        let one = undo_for("pkg:com.onyx.igetshop", "1").unwrap();
        assert!(one.starts_with("pm enable --user 0 com.onyx.igetshop >/dev/null;"), "{one}");
        assert!(one.ends_with("case $v in 1) echo LBX_OK;; esac"), "{one}");
        assert_eq!(undo_for("pkg:com.onyx.igetshop", "3").unwrap(), "echo LBX_OK");
        assert!(undo_for("pkg:com.onyx.igetshop", "9").is_none());
        assert!(undo_for("pkg:a b", "0").is_none());
        assert!(undo_for("setting:secure:x", "absent").unwrap().starts_with("settings delete secure x "));
        assert!(undo_for("setting:global:x", "null").unwrap().starts_with("settings put global x null "));
        assert!(undo_for("setting:global:x", "=").unwrap().starts_with("settings put global x '' "));
        assert!(undo_for("setting:global:x", "=a b").is_none());
        assert!(undo_for("setting:global:x", "=a;b").is_none());
        assert!(undo_for("setting:other:x", "null").is_none());
        assert!(undo_for("appop:p.q:ACTIVATE_VPN", "default").unwrap().contains("No operations"));
        assert!(undo_for("appop:p.q:ACTIVATE_VPN", "maybe").is_none());
        assert!(undo_for("serial:x", "1").is_none());
        for (k, b) in [("pkg:a", "0"), ("setting:global:x", "=h.example:853"), ("appop:a:B", "allow")] {
            let u = undo_for(k, b).unwrap();
            assert!(!u.contains('"') && !u.contains('\\'), "{u}");
        }
    }

    /// A record an earlier version wrote, with its VPN/DNS app step's keys: still accepted as the
    /// tablet's copy and undone key by key.
    #[test]
    fn an_old_record_with_vpn_and_dns_keys_is_restored_in_full() {
        let id = "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";
        let old = format!(
            r#"{{"version":1,"installationId":"{id}","companion":"0.1.0 (1)","createdAt":1800000000,"updatedAt":1800000100,"entries":[{{"key":"pkg:com.onyx.igetshop","before":"0"}},{{"key":"pkg:com.onyx.appmarket","before":"1"}},{{"key":"appop:com.celzero.bravedns:ACTIVATE_VPN","before":"default"}},{{"key":"setting:secure:always_on_vpn_app","before":"absent"}},{{"key":"setting:secure:always_on_vpn_lockdown","before":"=0"}},{{"key":"setting:global:private_dns_mode","before":"null"}}],"steps":[{{"id":"rethinkdns-vpn","ok":true,"at":1800000050}},{{"id":"always-on-vpn","ok":true,"at":1800000060}}]}}"#
        );
        let r = parse_tablet_copy(&old, id).unwrap();
        // As libreboox's copy (record order) and offline as the tablet's alone (sorted by key).
        assert_eq!(restore_plan(Some(&r), None).unwrap(), r.entries);
        let plan = restore_plan(None, Some(&r)).unwrap();
        assert_eq!(plan.len(), 6);
        let cmds: Vec<String> = r.entries.iter().map(|e| undo_for(&e.key, &e.before).unwrap()).collect();
        assert_eq!(
            cmds[2],
            "appops set com.celzero.bravedns ACTIVATE_VPN default; o=$(appops get com.celzero.bravedns ACTIVATE_VPN); case $o in *'ACTIVATE_VPN: default'*|*'No operations'*) echo LBX_OK;; esac"
        );
        assert_eq!(
            cmds[3],
            "settings delete secure always_on_vpn_app >/dev/null; case $(settings get secure always_on_vpn_app) in null) echo LBX_OK;; esac"
        );
        assert_eq!(
            cmds[4],
            "settings put secure always_on_vpn_lockdown 0 >/dev/null; case x$(settings get secure always_on_vpn_lockdown) in x0) echo LBX_OK;; esac"
        );
        assert_eq!(
            cmds[5],
            "settings put global private_dns_mode null >/dev/null; case $(settings get global private_dns_mode) in null) echo LBX_OK;; esac"
        );
        assert_eq!((r.disabled(), r.settings()), (2, 4));
        assert!(plan.iter().all(|e| valid_key(&e.key)));
    }
}
