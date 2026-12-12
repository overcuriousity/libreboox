//! The step list both runners execute (spec §6.3): data, not code. One `Vec<Step>` is served as JSON
//! (the browser runner) and as `lines` (the shell script); both decode to the same [`StepList`].
//!
//! # How a runner executes one step
//!
//! **Output lines.** Every line of every `adb shell` / `content call` output has one trailing `\r`
//! removed before any rule below looks at it (`LBX_OK`, `ok=true`, `contains`, hints, captures).
//!
//! **Reports.** A report answer is exactly `{"record":<canonical record>}` or `{"record":null}`
//! (`setup::record::canonical`); the record is the text between `{"record":` and the final `}`. In
//! Setup and Update a report that fails (no answer, or not 200) stops the run before the step acts
//! (record before acting). In Undo a report that cannot reach libreboox does not stop it: continue,
//! warn, and say at the end that libreboox was not updated.
//!
//! 1. **Record.** For every [`Record`]: run `probe` in the device shell (`adb shell <probe>`), take its
//!    stdout with trailing `\r`/`\n` removed, and collect `{key: value}`. If there is at least one,
//!    `POST /api/v1/setup/report {installationId, step, before}` (no `ok`) and continue only on 200.
//!    Then put the answer's `record` on the tablet (provider `record-put`, quoted as below) and
//!    continue only on `ok=true`. So both copies hold a before value before anything changes.
//! 2. **Action** (`action.kind`):
//!    - `shell`: `adb shell <cmd>`.
//!    - `install`: download `GET /api/v1/setup/apk/<app>`, `adb push` it to
//!      `/data/local/tmp/libreboox-<app>.apk`, then `adb shell <cmd>` (which installs and deletes it).
//!    - `provider`: `adb shell content call --uri content://<AUTHORITY> --method <method>` plus one
//!      `--extra '<key>:<type>:<value>'` per extra, in order. In `value`, [`ENROLL_CODE`] is replaced by
//!      a fresh code from `POST /api/v1/setup/enroll-code` and [`RECORD`] by the latest record JSON
//!      (from the last report answer, else `GET /api/v1/setup/record/<id>`). Quoting, in this order
//!      ([`quote_extra`]): every `:` in the value becomes `\:` (for `content call`), then every `'` in
//!      `<key>:<type>:<value>` becomes `'\''`, then the whole is wrapped in `'…'` (for the device
//!      shell). The host runner builds the complete device command as one string in a variable and
//!      passes it as the single argument of `adb shell "$cmd"` (WebUSB: as the shell command string);
//!      never through `eval`, never pasted into a host command line.
//!    - `reboot`: `adb shell <cmd>`; the connection dropping is success. Then report the step
//!      (7.) at once; a report that fails here is only a warning (the tablet restarts anyway).
//!      Only after that, with `wait`, poll `GET /api/v1/setup/signed-in/<installationId>` (every
//!      5 s, up to 5 minutes) and say "Tablet signed in" or what to check.
//!    - `restore` (`setup::record::restore_plan` is the reference):
//!      1. Read libreboox's copy (`GET /api/v1/setup/record/<installationId>`; 404 or unreachable =
//!         none) and the tablet's: provider `record-get`; on `ok=true` capture `record=<value>` up to
//!         the next `,` or `}`, add `=` padding, base64url-decode, and accept it only if it is a
//!         single line (no LF, CR or NUL anywhere: line-based matchers such as `grep` would otherwise
//!         accept one good line of several), matches `setup::record::TABLET_PATTERN` as a whole, has
//!         no duplicate key, and its `installationId` is the one `whoami` captured (the pattern
//!         fixes `version` 1). Otherwise
//!         ignore the tablet's copy, use libreboox's, and say so.
//!      2. Neither copy → the step fails with "nothing to undo" before anything changes.
//!      3. Merge: libreboox's entries in record order, then keys only the tablet's copy has, sorted
//!         by key; for a key in both, the tablet's before value.
//!      4. Validate every entry against the grammar first; if any fails, run nothing and fail,
//!         naming that key.
//!      5. Run every entry's undo template (`setup::record`, carried by the runner; never a command
//!         from the record) in that order, continuing past a failed one (no `LBX_OK` line).
//!      6. Report `{installationId, step: "restore", ok, failed: [keys whose undo failed]}`; ok only
//!         when every undo printed `LBX_OK` (libreboox then clears the entries).
//!    - `guard` (Setup and Update, right after `whoami`): read the tablet's copy (provider
//!      `record-get`, accepted exactly as in `restore` 1.). If it is accepted and has at least one
//!      entry, `GET /api/v1/setup/record/<installationId>`: 200 passes; 404 fails with "This tablet
//!      holds a setup record libreboox doesn't have. Run Undo first, then set up again."; no answer
//!      or another status fails too. No accepted copy, or one without entries: the step passes
//!      without asking libreboox. Nothing changes on the tablet either way, and a failed guard stops
//!      the run before any change (Setup would otherwise overwrite the only record of the before
//!      values with a new one).
//!    - `provider` with [`RECORD`] when there is no record at all (no report answer carried one and
//!      `GET record` is 404/unreachable, and in Undo no valid tablet copy): skip the step
//!      (`save-record`), say so, continue.
//! 3. **Done early.** If `doneIf` is not empty and the action's stdout contains it, the step passed
//!    (skip 4 and 5).
//! 4. **Check.** `expect` `none`: passed. Otherwise the text checked is the action's stdout when
//!    `check.cmd` is empty, else the stdout of `adb shell <check.cmd>`. `line`: some line, with a
//!    trailing `\r` removed, equals `value`. `contains`: the text contains `value`. Exit codes are
//!    never used: Android's tools exit 0 on failure.
//! 5. **Wait** (if not null): run `adb shell <wait.cmd>` every second until its stdout contains
//!    `until` (passed), contains any of the `fail` values (failed), or `timeoutSecs` have passed
//!    (failed). Provision's wait fails on `state=failed` and on `state=idle` (after `ok=started`,
//!    `idle` means the companion's process died and lost its result; it never turns `connected`).
//! 6. **Capture.** If `capture` is not empty, take the value after `<capture>=` in the action's stdout
//!    up to the next `,` `}` or whitespace (the provider answers `Result: Bundle[{ok=true, k=v}]`).
//!    `whoami` captures `installationId`, which every later report carries.
//! 7. **Report.** `POST /api/v1/setup/report {installationId?, step, ok}`. On failure stop, show the
//!    `say` of the first hint whose `contains` occurs in any output of this step (else the last lines
//!    of output), and say that USB debugging is still on.
//!
//! Lines of any output that start with `LBX_INFO ` are shown to the owner (without the prefix).
//!
//! # The `lines` encoding
//!
//! UTF-8, `\n`-terminated lines, fields separated by one TAB. Split with `awk -F'\t'` (fields may be
//! empty; `IFS=<TAB> read` would merge adjacent empty fields). In every field `\` is written `\\`,
//! TAB `\t`, LF `\n` and CR `\r`; no other `\` sequence occurs (a decoder refuses one). The first line
//! is `libreboox-steps<TAB>1<TAB><mode><TAB><number of steps>`. Then one line per step, fields in
//! this order (empty field = empty string):
//!
//! | # | field |
//! |---|---|
//! | 1 | `id` |
//! | 2 | `title` |
//! | 3 | action kind: `shell` `install` `provider` `reboot` `restore` `guard` |
//! | 4 | action arg: shell → cmd; install → app (`companion`/`rethinkdns`); provider → method; reboot → `wait`/`nowait`; restore, guard → empty |
//! | 5 | action arg2: install → cmd; reboot → cmd; else empty |
//! | 6 | `doneIf` |
//! | 7 | check cmd |
//! | 8 | check expect: `none` `line` `contains` |
//! | 9 | check value |
//! | 10 | wait cmd (empty = no wait; then 11–12 are empty and 13 is `0`) |
//! | 11 | wait until |
//! | 12 | wait fail values, joined by LF (so written `\n`); each value non-empty, without TAB, LF, CR or `\` |
//! | 13 | wait timeout, decimal seconds |
//! | 14 | capture |
//! | 15 | R = number of records, then R pairs: key, probe |
//! | … | X = number of provider extras, then X triples: key, type, value |
//! | … | H = number of hints, then H pairs: contains, say |
//!
//! So a step line has `15 + 2R + 1 + 3X + 1 + 2H` fields.

use serde::{Deserialize, Serialize};

use crate::tablet_apps::{AppKind, COMPANION_PACKAGE, RETHINKDNS_PACKAGE};

/// The `lines` and JSON format version.
pub const VERSION: u32 = 1;
/// The companion's provisioning provider (U3).
pub const AUTHORITY: &str = "dev.overcuriousity.libreboox.companion.provision";
/// Replaced by the runner with a fresh enrollment code.
pub const ENROLL_CODE: &str = "{enroll-code}";
/// Replaced by the runner with the latest setup record JSON.
pub const RECORD: &str = "{record}";
/// The line a check prints when it passed.
pub const OK: &str = "LBX_OK";
/// The shop and BOOX-only apps setup disables (S0 §5; owner may extend).
pub const DISABLE: [(&str, &str); 2] =
    [("com.onyx.igetshop", "the BOOX book shop"), ("com.onyx.appmarket", "the BOOX app store")];
const HEAD: &str = "libreboox-steps";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Setup,
    Update,
    Undo,
}

impl Mode {
    pub const ALL: [Self; 3] = [Self::Setup, Self::Update, Self::Undo];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::Update => "update",
            Self::Undo => "undo",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StepList {
    pub version: u32,
    pub mode: Mode,
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Step {
    pub id: String,
    pub title: String,
    pub action: Action,
    pub done_if: String,
    pub check: Check,
    pub wait: Option<Wait>,
    pub capture: String,
    pub record: Vec<Record>,
    pub hints: Vec<Hint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Action {
    Shell {
        cmd: String,
    },
    Install {
        #[serde(with = "app_kind")]
        app: AppKind,
        cmd: String,
    },
    Provider {
        method: String,
        extras: Vec<Extra>,
    },
    Reboot {
        wait: bool,
        cmd: String,
    },
    Restore,
    /// Stops Setup and Update when the tablet holds a record libreboox does not (see the module
    /// documentation).
    Guard,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Extra {
    pub key: String,
    /// `content call`'s type letter: `s` string, `i` int, `b` boolean, …
    #[serde(rename = "type")]
    pub ty: String,
    pub value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Expect {
    None,
    Line,
    Contains,
}

impl Expect {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Line => "line",
            Self::Contains => "contains",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        [Self::None, Self::Line, Self::Contains].into_iter().find(|e| e.as_str() == s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Check {
    /// Empty: check the action's own output.
    pub cmd: String,
    pub expect: Expect,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Wait {
    pub cmd: String,
    pub until: String,
    /// Any of these in the output fails the wait. Each is non-empty and has no TAB, LF, CR or `\`.
    pub fail: Vec<String>,
    pub timeout_secs: u32,
}

/// A value recorded before the step changes anything: `probe` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub key: String,
    pub probe: String,
}

/// On failure, `say` is shown when an output of the step contains `contains`. An empty `contains`
/// matches always: a fallback, listed last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hint {
    pub contains: String,
    pub say: String,
}

mod app_kind {
    use serde::{Deserialize, Deserializer, Serializer};

    use crate::tablet_apps::AppKind;

    pub fn serialize<S: Serializer>(k: &AppKind, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(k.as_str())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<AppKind, D::Error> {
        let s = String::deserialize(d)?;
        AppKind::parse(&s).ok_or_else(|| serde::de::Error::custom("unknown app"))
    }
}

/// What the list depends on.
pub struct Ctx {
    /// libreboox's public origin, e.g. `https://libreboox.example.org`.
    pub public_url: String,
    /// Whether a RethinkDNS APK is stored.
    pub rethinkdns: bool,
}

// ---- device-shell building blocks -------------------------------------------------------------

/// Sets `$v` to the `enabled=N` state of `pkg` for user 0, or leaves it without a digit when the
/// package is not installed for user 0.
fn state(pkg: &str) -> String {
    format!("v=$(dumpsys package {pkg} | grep 'User 0:.*installed=true'); v=${{v##*enabled=}}; v=${{v%% *}}")
}

/// Prints the `enabled=N` state of `pkg` (`0`–`4`) or `absent`.
pub(crate) fn pkg_probe(pkg: &str) -> String {
    format!("{}; case $v in [0-4]) echo $v;; *) echo absent;; esac", state(pkg))
}

/// Prints `absent` (no row), `null` (a row whose value is NULL) or `=<value>`.
///
/// The row reads `Row: 0 _id=370, name=private_dns_mode, value=NULL, is_preserved_in_restore=true`
/// on the Go 10.3: the value is cut after `, value=` and before the first following `, <name>=`
/// column (repeatedly, from the end). A value outside the grammar of `setup::record` prints
/// `unknown`, which libreboox refuses. In theory a value that itself contains `, <word>=` would be
/// cut there; accepted, the recorded settings (VPN app, lockdown, Private DNS mode) never have
/// such values.
pub fn setting_probe(table: &str, name: &str) -> String {
    format!(
        "o=$(content query --uri content://settings/{table}/{name}); case $o in *'No result found'*) echo absent;; \
*', value='*) v=${{o#*, value=}}; while :; do w=${{v%, [a-z_]*=*}}; [ \"$w\" = \"$v\" ] && break; v=$w; done; \
case $v in NULL) echo null;; *[!A-Za-z0-9._@+/:-]*) echo unknown;; *) echo =$v;; esac;; *) echo unknown;; esac"
    )
}

/// One provider extra as the device shell must see it: `:` in the value escaped as `\:` for
/// `content call`, then the whole `key:type:value` single-quoted (`'` as `'\''`).
pub fn quote_extra(key: &str, ty: &str, value: &str) -> String {
    let raw = format!("{key}:{ty}:{}", value.replace(':', "\\:"));
    format!("'{}'", raw.replace('\'', "'\\''"))
}

/// Prints the app op's mode (`allow`, `ignore`, …) or `default`.
pub(crate) fn appop_probe(pkg: &str, op: &str) -> String {
    format!(
        "o=$(appops get {pkg} {op}); case $o in *'{op}: '*) m=${{o##*'{op}: '}}; echo ${{m%%[;, ]*}};; *'No operations'*) echo default;; *) echo unknown;; esac"
    )
}

/// Runs `pm enable --user 0` once BOOX's launcher has frozen a fresh install (it does so about 1 s
/// after install, asynchronously; S0 §1), or after 15 s if it never does.
fn unfreeze(pkg: &str) -> String {
    format!(
        "i=0; while [ $i -lt 30 ]; do {}; [ \"$v\" = 3 ] && break; sleep 0.5; i=$((i+1)); done; pm enable --user 0 {pkg}",
        state(pkg)
    )
}

/// Passes when `pkg` is still enabled a few seconds later.
fn enabled_check(pkg: &str) -> String {
    format!("sleep 3; {}; case $v in 0|1) echo {OK};; esac", state(pkg))
}

fn apk_path(app: AppKind) -> String {
    format!("/data/local/tmp/libreboox-{}.apk", app.as_str())
}

fn install_cmd(app: AppKind) -> String {
    let p = apk_path(app);
    format!("pm install -r --user 0 {p}; rm -f {p}")
}

fn provider_call(method: &str) -> String {
    format!("content call --uri content://{AUTHORITY} --method {method}")
}

fn hint(contains: &str, say: &str) -> Hint {
    Hint { contains: contains.into(), say: say.into() }
}

fn line_ok(cmd: String) -> Check {
    Check { cmd, expect: Expect::Line, value: OK.into() }
}

fn output_contains(value: &str) -> Check {
    Check { cmd: String::new(), expect: Expect::Contains, value: value.into() }
}

fn no_check() -> Check {
    Check { cmd: String::new(), expect: Expect::None, value: String::new() }
}

fn step(id: &str, title: &str, action: Action, check: Check) -> Step {
    Step {
        id: id.into(),
        title: title.into(),
        action,
        done_if: String::new(),
        check,
        wait: None,
        capture: String::new(),
        record: Vec::new(),
        hints: Vec::new(),
    }
}

fn shell(cmd: impl Into<String>) -> Action {
    Action::Shell { cmd: cmd.into() }
}

fn provider(method: &str, extras: Vec<Extra>) -> Action {
    Action::Provider { method: method.into(), extras }
}

fn provider_hints() -> Vec<Hint> {
    vec![
        hint("Could not find provider", "libreboox Companion is not installed, or BOOX froze it. Run setup again."),
        hint("SecurityException", "The companion refused the call: it answers the USB shell only."),
        hint("[ERROR]", "The tablet did not understand the content call command."),
    ]
}

// ---- the steps --------------------------------------------------------------------------------

fn check_tablet() -> Step {
    let cmd = "echo \"LBX_INFO Android $(getprop ro.build.version.release), $(getprop ro.product.model), firmware $(getprop ro.build.display.id)\"; \
ok=1; [ \"$(getprop ro.build.version.sdk)\" -ge 30 ] 2>/dev/null || { echo LBX_FAIL android; ok=0; }; \
set -- $(df -k /data | tail -n 1); [ \"${4:-0}\" -ge 204800 ] 2>/dev/null || { echo LBX_FAIL space; ok=0; }; \
pm list packages -e --user 0 dev.aragonite.powersync.client | grep -q powersync && echo 'LBX_INFO PowerSync is installed. If it still holds a connection the companion will not connect: use Return in PowerSync or uninstall it.'; \
[ $ok = 1 ] && echo LBX_OK";
    let mut s = step("check", "Check the tablet", shell(cmd), output_line_ok());
    s.hints = vec![
        hint("LBX_FAIL android", "libreboox needs Android 11 or newer on the tablet."),
        hint("LBX_FAIL space", "The tablet has less than 200 MB free. Free some space, then start again."),
    ];
    s
}

/// `line LBX_OK` on the action's own output.
fn output_line_ok() -> Check {
    Check { cmd: String::new(), expect: Expect::Line, value: OK.into() }
}

fn install(app: AppKind) -> Step {
    let (id, title, who) = match app {
        AppKind::Companion => ("install-companion", "Install libreboox Companion", "libreboox Companion"),
        AppKind::Rethinkdns => ("install-rethinkdns", "Install RethinkDNS", "RethinkDNS"),
    };
    let mut s = step(id, title, Action::Install { app, cmd: install_cmd(app) }, output_contains("Success"));
    let incompatible = match app {
        AppKind::Companion => "The tablet has libreboox Companion signed with a different key. Run Undo first, then use Return to stock in the companion, uninstall it, and set up again.".to_owned(),
        AppKind::Rethinkdns => "The tablet has RethinkDNS signed with a different key. Uninstall RethinkDNS on the tablet, then set up again.".to_owned(),
    };
    s.hints = vec![
        hint("INSTALL_FAILED_UPDATE_INCOMPATIBLE", &incompatible),
        hint(
            "INSTALL_FAILED_VERSION_DOWNGRADE",
            &format!(
                "The tablet has a newer {who} than libreboox stores. Upload the newer APK under Integrations, Tablet apps."
            ),
        ),
        hint("INSTALL_FAILED_INSUFFICIENT_STORAGE", "The tablet is out of space. Free some space, then start again."),
        hint("No such file", "The APK did not reach the tablet. Check the cable, then start again."),
        hint("Failure [", &format!("Android refused to install {who}.")),
    ];
    s
}

fn enable(app: AppKind) -> Step {
    let (id, title) = match app {
        AppKind::Companion => ("enable-companion", "Make sure BOOX has not frozen libreboox Companion"),
        AppKind::Rethinkdns => ("enable-rethinkdns", "Make sure BOOX has not frozen RethinkDNS"),
    };
    let pkg = app.package();
    let mut s = step(id, title, shell(unfreeze(pkg)), line_ok(enabled_check(pkg)));
    s.hints = vec![hint("", "Android still has the app disabled. Start again.")];
    s
}

fn whoami() -> Step {
    let mut s = step(
        "whoami",
        "Ask the companion for its installation id",
        provider("whoami", Vec::new()),
        output_contains("ok=true"),
    );
    s.capture = "installationId".into();
    s.hints = provider_hints();
    s
}

fn grant() -> Step {
    let c = COMPANION_PACKAGE;
    let cmd = format!(
        "pm grant --user 0 {c} android.permission.WRITE_SECURE_SETTINGS; appops set {c} MANAGE_EXTERNAL_STORAGE allow; pm grant --user 0 {c} android.permission.POST_NOTIFICATIONS 2>/dev/null; true"
    );
    let check = format!(
        "dumpsys package {c} | grep -q 'android.permission.WRITE_SECURE_SETTINGS: granted=true' && appops get {c} MANAGE_EXTERNAL_STORAGE | grep -q 'MANAGE_EXTERNAL_STORAGE: allow' && echo {OK}"
    );
    let mut s = step("grant", "Grant the companion its permissions", shell(cmd), line_ok(check));
    s.hints = vec![hint(
        "",
        "Android did not grant the companion's permissions. Update the companion APK, then start again.",
    )];
    s
}

fn provision(public_url: &str) -> Step {
    let extras = vec![
        Extra { key: "url".into(), ty: "s".into(), value: public_url.into() },
        Extra { key: "code".into(), ty: "s".into(), value: ENROLL_CODE.into() },
    ];
    let mut s = step(
        "provision",
        "Connect the companion to libreboox",
        provider("provision", extras),
        output_contains("ok=started"),
    );
    s.done_if = "reason=connected-already".into();
    s.wait = Some(Wait {
        cmd: provider_call("status"),
        until: "state=connected".into(),
        // `idle` after `ok=started`: the companion's process died and lost its result (U3).
        fail: vec!["state=failed".into(), "state=idle".into()],
        timeout_secs: 60,
    });
    s.hints = vec![
        hint("reason=bad-url", "The companion refused libreboox's address: public_url must be https with no path."),
        hint("reason=boox-host", "The companion refused libreboox's address: it is a BOOX host."),
        hint("reason=missing-code", "No enrollment code reached the companion. Start again."),
        hint("reason=busy", "The companion is busy with another operation. Wait a minute, then start again."),
        hint("state=idle", "The companion stopped before it connected; run the command again for a fresh code."),
        hint(
            "failed:error_uninstall_powersync",
            "PowerSync still holds a connection. Use Return in PowerSync or uninstall it, then start again.",
        ),
        hint("failed:error_server_http_status", "libreboox refused the enrollment. Start again for a fresh code."),
        hint("failed:", "The companion could not connect. Open it on the tablet to see why, then start again."),
    ];
    s.hints.extend(provider_hints());
    s
}

fn disable(pkg: &str, what: &str) -> Step {
    let action = format!("{}; case $v in 0|1) pm disable-user --user 0 {pkg};; esac", state(pkg));
    let check = format!("{}; case $v in 0|1) ;; *) echo {OK};; esac", state(pkg));
    let mut s = step(&format!("disable-{pkg}"), &format!("Disable {what} ({pkg})"), shell(action), line_ok(check));
    s.record = vec![Record { key: format!("pkg:{pkg}"), probe: pkg_probe(pkg) }];
    s
}

fn rethinkdns_vpn() -> Step {
    let r = RETHINKDNS_PACKAGE;
    let check = format!("appops get {r} ACTIVATE_VPN | grep -q 'ACTIVATE_VPN: allow' && echo {OK}");
    let mut s = step(
        "rethinkdns-vpn",
        "Allow RethinkDNS to run a VPN",
        shell(format!("appops set {r} ACTIVATE_VPN allow")),
        line_ok(check),
    );
    s.record = vec![Record { key: format!("appop:{r}:ACTIVATE_VPN"), probe: appop_probe(r, "ACTIVATE_VPN") }];
    s
}

fn always_on_vpn() -> Step {
    let r = RETHINKDNS_PACKAGE;
    let cmd = format!("settings put secure always_on_vpn_app {r}; settings put secure always_on_vpn_lockdown 0");
    let check = format!(
        "case x$(settings get secure always_on_vpn_app):$(settings get secure always_on_vpn_lockdown) in x{r}:0) echo {OK};; esac"
    );
    let mut s = step("always-on-vpn", "Make RethinkDNS the always-on VPN, lockdown off", shell(cmd), line_ok(check));
    s.record = vec![
        Record { key: "setting:secure:always_on_vpn_app".into(), probe: setting_probe("secure", "always_on_vpn_app") },
        Record {
            key: "setting:secure:always_on_vpn_lockdown".into(),
            probe: setting_probe("secure", "always_on_vpn_lockdown"),
        },
    ];
    s
}

fn private_dns() -> Step {
    let check = format!("case x$(settings get global private_dns_mode) in xopportunistic) echo {OK};; esac");
    let mut s = step(
        "private-dns",
        "Set Private DNS to Automatic",
        shell("settings put global private_dns_mode opportunistic"),
        line_ok(check),
    );
    s.record = vec![Record {
        key: "setting:global:private_dns_mode".into(),
        probe: setting_probe("global", "private_dns_mode"),
    }];
    s
}

fn save_record() -> Step {
    let extras = vec![Extra { key: "record".into(), ty: "s".into(), value: RECORD.into() }];
    let mut s = step(
        "save-record",
        "Keep a copy of the setup record on the tablet",
        provider("record-put", extras),
        output_contains("ok=true"),
    );
    s.hints = vec![hint("reason=record-too-large", "The setup record is too large for the tablet's copy.")];
    s.hints.extend(provider_hints());
    s
}

fn finish() -> Step {
    let mut s = step(
        "finish",
        "Have the companion switch USB debugging off after the restart",
        provider("finish", Vec::new()),
        output_contains("ok=true"),
    );
    s.hints = provider_hints();
    s
}

fn reboot(wait: bool) -> Step {
    step("reboot", "Restart the tablet", Action::Reboot { wait, cmd: "svc power reboot".into() }, no_check())
}

fn restore() -> Step {
    step("restore", "Restore what setup changed", Action::Restore, no_check())
}

fn record_guard() -> Step {
    step("record-guard", "Make sure libreboox has the tablet's setup record", Action::Guard, no_check())
}

/// The steps of `mode` (spec §6.3). Setup: 1 check, 2 install and unfreeze, whoami, the record
/// guard, 3 grant, 4 provision, 5 disable, 6 RethinkDNS (only with its APK), the tablet's record
/// copy, 7 finish and restart. Update: 1, 2, whoami, guard, 3, 7. Undo: whoami, restore from the
/// record, its copy, 7.
/// `finish` is always the last provider call: any other provider call cancels it (U3).
pub fn list(mode: Mode, ctx: &Ctx) -> StepList {
    let mut steps = Vec::new();
    match mode {
        Mode::Setup => {
            steps.extend([
                check_tablet(),
                install(AppKind::Companion),
                enable(AppKind::Companion),
                whoami(),
                record_guard(),
                grant(),
                provision(&ctx.public_url),
            ]);
            steps.extend(DISABLE.iter().map(|(p, w)| disable(p, w)));
            if ctx.rethinkdns {
                steps.extend([
                    install(AppKind::Rethinkdns),
                    enable(AppKind::Rethinkdns),
                    rethinkdns_vpn(),
                    always_on_vpn(),
                    private_dns(),
                ]);
            }
            steps.extend([save_record(), finish(), reboot(true)]);
        }
        Mode::Update => steps.extend([
            check_tablet(),
            install(AppKind::Companion),
            enable(AppKind::Companion),
            whoami(),
            record_guard(),
            grant(),
            finish(),
            reboot(false),
        ]),
        Mode::Undo => steps.extend([whoami(), restore(), save_record(), finish(), reboot(false)]),
    }
    StepList { version: VERSION, mode, steps }
}

/// Every step of every mode, RethinkDNS included: what a report may name.
pub fn all_steps(public_url: &str) -> Vec<Step> {
    let ctx = Ctx { public_url: public_url.into(), rethinkdns: true };
    let mut out: Vec<Step> = Vec::new();
    for m in Mode::ALL {
        for s in list(m, &ctx).steps {
            if !out.iter().any(|o| o.id == s.id) {
                out.push(s);
            }
        }
    }
    out
}

/// Every device-shell command a step may run (action, check, wait, probes).
pub fn commands(s: &Step) -> Vec<&str> {
    let mut v: Vec<&str> = Vec::new();
    match &s.action {
        Action::Shell { cmd } | Action::Install { cmd, .. } | Action::Reboot { cmd, .. } => v.push(cmd),
        Action::Provider { .. } | Action::Restore | Action::Guard => {}
    }
    v.push(&s.check.cmd);
    if let Some(w) = &s.wait {
        v.push(&w.cmd);
    }
    v.extend(s.record.iter().map(|r| r.probe.as_str()));
    v.retain(|c| !c.is_empty());
    v
}

// ---- lines ------------------------------------------------------------------------------------

pub(crate) fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out
}

fn unescape(s: &str) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('\\') => out.push('\\'),
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            other => return Err(format!("bad escape \\{}", other.map(String::from).unwrap_or_default())),
        }
    }
    Ok(out)
}

pub(crate) fn join(fields: &[String]) -> String {
    fields.iter().map(|f| escape(f)).collect::<Vec<_>>().join("\t")
}

fn fields(s: &Step) -> Vec<String> {
    let (kind, arg, arg2) = match &s.action {
        Action::Shell { cmd } => ("shell", cmd.clone(), String::new()),
        Action::Install { app, cmd } => ("install", app.as_str().to_owned(), cmd.clone()),
        Action::Provider { method, .. } => ("provider", method.clone(), String::new()),
        Action::Reboot { wait, cmd } => ("reboot", if *wait { "wait" } else { "nowait" }.to_owned(), cmd.clone()),
        Action::Restore => ("restore", String::new(), String::new()),
        Action::Guard => ("guard", String::new(), String::new()),
    };
    let w =
        s.wait.clone().unwrap_or(Wait { cmd: String::new(), until: String::new(), fail: Vec::new(), timeout_secs: 0 });
    let mut f = vec![
        s.id.clone(),
        s.title.clone(),
        kind.into(),
        arg,
        arg2,
        s.done_if.clone(),
        s.check.cmd.clone(),
        s.check.expect.as_str().into(),
        s.check.value.clone(),
        w.cmd,
        w.until,
        w.fail.join("\n"),
        w.timeout_secs.to_string(),
        s.capture.clone(),
        s.record.len().to_string(),
    ];
    for r in &s.record {
        f.extend([r.key.clone(), r.probe.clone()]);
    }
    let extras: &[Extra] = match &s.action {
        Action::Provider { extras, .. } => extras,
        _ => &[],
    };
    f.push(extras.len().to_string());
    for e in extras {
        f.extend([e.key.clone(), e.ty.clone(), e.value.clone()]);
    }
    f.push(s.hints.len().to_string());
    for h in &s.hints {
        f.extend([h.contains.clone(), h.say.clone()]);
    }
    f
}

/// The `lines` encoding of `l` (see the module documentation).
pub fn encode_lines(l: &StepList) -> String {
    let mut out = format!("{HEAD}\t{}\t{}\t{}\n", l.version, l.mode.as_str(), l.steps.len());
    for s in &l.steps {
        out.push_str(&join(&fields(s)));
        out.push('\n');
    }
    out
}

/// Reads fields one after another.
struct Fields(std::vec::IntoIter<String>);

impl Fields {
    fn next(&mut self) -> Result<String, String> {
        self.0.next().ok_or_else(|| "too few fields".to_owned())
    }

    fn count(&mut self) -> Result<usize, String> {
        self.next()?.parse().map_err(|_| "bad count".to_owned())
    }
}

fn decode_step(line: &str) -> Result<Step, String> {
    let raw: Vec<String> = line.split('\t').map(unescape).collect::<Result<_, _>>()?;
    let mut f = Fields(raw.into_iter());
    let (id, title, kind, arg, arg2) = (f.next()?, f.next()?, f.next()?, f.next()?, f.next()?);
    let done_if = f.next()?;
    let cmd = f.next()?;
    let expect = Expect::parse(&f.next()?).ok_or("bad expect")?;
    let check = Check { cmd, expect, value: f.next()? };
    let (wcmd, until, fail) = (f.next()?, f.next()?, f.next()?);
    let timeout_secs: u32 = f.next()?.parse().map_err(|_| "bad timeout")?;
    let wait = if wcmd.is_empty() {
        if !until.is_empty() || !fail.is_empty() || timeout_secs != 0 {
            return Err("wait fields without a wait command".into());
        }
        None
    } else {
        let fail: Vec<String> = fail.split('\n').map(str::to_owned).collect();
        if fail.iter().any(String::is_empty) {
            return Err("an empty wait fail value".into());
        }
        Some(Wait { cmd: wcmd, until, fail, timeout_secs })
    };
    let capture = f.next()?;
    let mut record = Vec::new();
    for _ in 0..f.count()? {
        record.push(Record { key: f.next()?, probe: f.next()? });
    }
    let mut extras = Vec::new();
    for _ in 0..f.count()? {
        extras.push(Extra { key: f.next()?, ty: f.next()?, value: f.next()? });
    }
    let mut hints = Vec::new();
    for _ in 0..f.count()? {
        hints.push(Hint { contains: f.next()?, say: f.next()? });
    }
    if f.0.next().is_some() {
        return Err("too many fields".into());
    }
    let empty = |s: &str| if s.is_empty() { Ok(()) } else { Err(format!("unexpected field in a {kind} step")) };
    let action = match kind.as_str() {
        "shell" => {
            empty(&arg2)?;
            Action::Shell { cmd: arg }
        }
        "install" => Action::Install { app: AppKind::parse(&arg).ok_or("unknown app")?, cmd: arg2 },
        "provider" => {
            empty(&arg2)?;
            Action::Provider { method: arg, extras: std::mem::take(&mut extras) }
        }
        "reboot" => Action::Reboot {
            wait: match arg.as_str() {
                "wait" => true,
                "nowait" => false,
                _ => return Err("bad reboot argument".into()),
            },
            cmd: arg2,
        },
        "restore" => {
            empty(&arg)?;
            empty(&arg2)?;
            Action::Restore
        }
        "guard" => {
            empty(&arg)?;
            empty(&arg2)?;
            Action::Guard
        }
        _ => return Err(format!("unknown action {kind}")),
    };
    if !extras.is_empty() {
        return Err("extras on a step that is not a provider call".into());
    }
    Ok(Step { id, title, action, done_if, check, wait, capture, record, hints })
}

/// Decodes the `lines` encoding.
pub fn decode_lines(text: &str) -> Result<StepList, String> {
    let mut lines = text.split('\n');
    let head: Vec<&str> = lines.next().unwrap_or_default().split('\t').collect();
    let [h, v, m, n] = head.as_slice() else { return Err("bad version line".into()) };
    if *h != HEAD || *v != VERSION.to_string() {
        return Err("not a version 1 step list".into());
    }
    let mode = Mode::parse(m).ok_or("unknown mode")?;
    let n: usize = n.parse().map_err(|_| "bad step count")?;
    let mut steps = Vec::with_capacity(n);
    for line in lines {
        if line.is_empty() {
            continue;
        }
        steps.push(decode_step(line)?);
    }
    if steps.len() != n {
        return Err("step count does not match".into());
    }
    Ok(StepList { version: VERSION, mode, steps })
}
