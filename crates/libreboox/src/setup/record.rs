//! The setup record: per tablet (keyed by the companion's random installation id), every value a step
//! changed, as it was before, and the device-shell command that puts it back. It drives Undo, the
//! Devices page and the copy the tablet keeps (provider `record-put`).
//!
//! # JSON (`GET /api/v1/setup/record/{id}`, the `record` of a report answer, the tablet's copy)
//!
//! ```json
//! {"version":1,"installationId":"<uuid>","companion":"0.1.0 (1)","createdAt":1800000000,
//!  "updatedAt":1800000100,
//!  "entries":[{"key":"pkg:com.onyx.igetshop","before":"0","undo":"pm enable --user 0 …","step":"disable-com.onyx.igetshop"}],
//!  "steps":[{"id":"grant","ok":true,"at":1800000050}]}
//! ```
//!
//! No string in it contains `"` or `\`, so a shell script can read it without a JSON parser.
//! `companion` is null until a `grant` report says ok (it is the stored APK's version then).
//!
//! # Keys and before values
//!
//! | key | before | undo |
//! |---|---|---|
//! | `pkg:<package>` | `0`–`4` (`enabled=N` for user 0) or `absent` | `0`/`1`: `pm enable --user 0`; else nothing |
//! | `setting:<table>:<name>` | `absent` (no row), `null` (row, NULL value), `=<value>` | `settings delete` / `settings put … null` / `settings put … <value>` |
//! | `appop:<package>:<OP>` | `allow` `ignore` `deny` `default` `foreground` `errored` | `appops set <package> <OP> <mode>` |
//!
//! Every `undo` prints `LBX_OK` when the read-back shows the old value.
//!
//! # `lines` (`?format=lines`)
//!
//! Escaped like the step list. First line `libreboox-record<TAB>1<TAB><installationId><TAB><n>`,
//! then one line per entry: `key<TAB>before<TAB>undo<TAB>step`.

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
    pub undo: String,
    pub step: String,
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

    pub fn lines(&self) -> String {
        let mut out =
            format!("libreboox-record\t{}\t{}\t{}\n", self.version, escape(&self.installation_id), self.entries.len());
        for e in &self.entries {
            out.push_str(&join(&[e.key.clone(), e.before.clone(), e.undo.clone(), e.step.clone()]));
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

/// The undo command for `key` recorded as `before`, or `None` when either is malformed.
pub fn undo_for(key: &str, before: &str) -> Option<String> {
    let parts: Vec<&str> = key.split(':').collect();
    match parts.as_slice() {
        ["pkg", p] if is_name(p) => match before {
            "0" | "1" => Some(format!(
                "pm enable --user 0 {p} >/dev/null; v=$(dumpsys package {p} | grep 'User 0:.*installed=true'); v=${{v##*enabled=}}; v=${{v%% *}}; case $v in 0|1) echo {OK};; esac"
            )),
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

/// Keeps a version string free of characters the record must not hold.
pub fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() && *c != '"' && *c != '\\').take(100).collect()
}

/// One report, already validated.
pub struct Change<'a> {
    pub step: &'a str,
    pub ok: Option<bool>,
    /// `(key, before, undo)`.
    pub before: Vec<(String, String, String)>,
    /// Set as the record's `companion` when present.
    pub companion: Option<String>,
}

/// One device's record, for the Devices page.
#[derive(Debug, Clone)]
pub struct Summary {
    pub companion: Option<String>,
    pub updated_at: i64,
    pub disabled: usize,
    pub settings: usize,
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

    /// Applies a report: before values are added only for keys not recorded yet (a re-run keeps the
    /// first value), the step's result replaces its previous one.
    pub async fn apply_report(&self, installation: &str, c: Change<'_>) -> Result<SetupRecord, Error> {
        let now = (self.clock)();
        let mut tx = self.pool().begin().await.map_err(OcError::from)?;
        let row = sqlx::query_scalar!("SELECT record FROM setup_record WHERE installation_id = ?", installation)
            .fetch_optional(&mut *tx)
            .await
            .map_err(OcError::from)?;
        let mut r = match row {
            Some(json) => parse(&json)?,
            None => SetupRecord::new(installation, now),
        };
        for (key, before, undo) in c.before {
            if !r.entries.iter().any(|e| e.key == key) {
                r.entries.push(Entry { key, before, undo, step: c.step.into() });
            }
        }
        if let Some(ok) = c.ok {
            r.steps.retain(|s| s.id != c.step);
            r.steps.push(StepState { id: c.step.into(), ok, at: now });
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
        Ok(r)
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
        assert!(undo_for("pkg:com.onyx.igetshop", "0").unwrap().starts_with("pm enable --user 0 com.onyx.igetshop"));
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
}
