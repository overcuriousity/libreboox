//! The step list both runners execute (spec §6.3): data, not code. One `Vec<Step>` is served as JSON
//! (the browser runner) and as `lines` (the shell script); both decode to the same [`StepList`].
//!
//! # How a runner executes one step
//!
//! **Output lines.** Every line of every `adb shell` / `content call` output has one trailing `\r`
//! removed before any rule below looks at it (`LBX_OK`, `ok=true`, `contains`, hints, captures).
//!
//! **Reports.** A report is answered `204` with no body. There is no Undo and no setup record
//! (revised 2026-12-14): the companion's Unenroll is the only way back.
//!
//! 1. (Removed with Undo: before values were recorded here.)
//! 2. **Action** (`action.kind`):
//!    - `shell`: `adb shell <cmd>`.
//!    - `install`: download `GET /api/v1/setup/apk/<app>`, `adb push` it to
//!      `/data/local/tmp/libreboox-<app>.apk`, then `adb shell <cmd>` (which installs and deletes it).
//!    - `provider`: `adb shell content call --uri content://<AUTHORITY> --method <method>` plus one
//!      `--extra '<key>:<type>:<value>'` per extra, in order. In `value`, [`ENROLL_CODE`] is replaced by
//!      a fresh code from `POST /api/v1/setup/enroll-code`. Quoting, in this order
//!      ([`quote_extra`]): every `:` in the value becomes `\:` (for `content call`), then every `'` in
//!      `<key>:<type>:<value>` becomes `'\''`, then the whole is wrapped in `'…'` (for the device
//!      shell). The host runner builds the complete device command as one string in a variable and
//!      passes it as the single argument of `adb shell "$cmd"` (WebUSB: as the shell command string);
//!      never through `eval`, never pasted into a host command line.
//!    - `reboot`: `adb shell <cmd>`; the connection dropping is success. Then report the step
//!      (7.) at once; a report that fails here is only a warning (the tablet restarts anyway).
//!      Only after that, with `wait`, poll `GET /api/v1/setup/signed-in/<installationId>` (every
//!      5 s, up to 5 minutes) and say "Tablet signed in" or what to check.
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
//!    Provision is done early on `reason=connected-already` (the companion is connected); its
//!    other refusals (`reason=needs-unenroll` with `phase=<phase>` and `forgotten=true` when
//!    libreboox no longer knows the tablet: a leftover state only Unenroll clears;
//!    `reason=powersync-installed` with `package=<package>`) fail the step with their hint.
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
//! | 3 | action kind: `shell` `install` `provider` `reboot` |
//! | 4 | action arg: shell → cmd; install → app (`companion`, the only one); provider → method; reboot → `wait`/`nowait` |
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
//! | 15 | X = number of provider extras, then X triples: key, type, value |
//! | … | H = number of hints, then H pairs: contains, say |
//!
//! So a step line has `15 + 3X + 1 + 2H` fields. (Version 1 had a record count and records after
//! field 14; version 2 dropped them with Undo.)

use serde::{Deserialize, Serialize};

use crate::tablet_apps::{AppKind, COMPANION_PACKAGE};

/// The `lines` and JSON format version.
pub const VERSION: u32 = 2;
/// The companion's provisioning provider (U3).
pub const AUTHORITY: &str = "dev.overcuriousity.libreboox.companion.provision";
/// Replaced by the runner with a fresh enrollment code.
pub const ENROLL_CODE: &str = "{enroll-code}";
/// How long provision's wait gives the companion to enroll and connect.
pub const PROVISION_SECS: u32 = 180;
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
}

impl Mode {
    pub const ALL: [Self; 2] = [Self::Setup, Self::Update];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::Update => "update",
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
}

// ---- device-shell building blocks -------------------------------------------------------------

/// Sets `$v` to the `enabled=N` state of `pkg` for user 0, or leaves it without a digit when the
/// package is not installed for user 0.
fn state(pkg: &str) -> String {
    format!("v=$(dumpsys package {pkg} | grep 'User 0:.*installed=true'); v=${{v##*enabled=}}; v=${{v%% *}}")
}

/// One provider extra as the device shell must see it: `:` in the value escaped as `\:` for
/// `content call`, then the whole `key:type:value` single-quoted (`'` as `'\''`).
pub fn quote_extra(key: &str, ty: &str, value: &str) -> String {
    let raw = format!("{key}:{ty}:{}", value.replace(':', "\\:"));
    format!("'{}'", raw.replace('\'', "'\\''"))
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
        hint(
            "Could not find provider",
            "The libreboox app (the companion) is not installed on the tablet, or BOOX froze it. Run setup again.",
        ),
        hint("SecurityException", "The companion refused the call: it answers the USB shell only."),
        hint("[ERROR]", "The tablet did not understand the content call command."),
    ]
}

// ---- the steps --------------------------------------------------------------------------------

fn check_tablet() -> Step {
    let cmd = "echo \"LBX_INFO Android $(getprop ro.build.version.release), $(getprop ro.product.model), firmware $(getprop ro.build.display.id)\"; \
ok=1; [ \"$(getprop ro.build.version.sdk)\" -ge 30 ] 2>/dev/null || { echo LBX_FAIL android; ok=0; }; \
set -- $(df -k /data | tail -n 1); [ \"${4:-0}\" -ge 204800 ] 2>/dev/null || { echo LBX_FAIL space; ok=0; }; \
pm list packages --user 0 dev.aragonite.powersync | grep -qE '^package:dev[.]aragonite[.]powersync([.]client)?$' && echo 'LBX_INFO PowerSync is installed (also when disabled): uninstall it, or the companion may not connect.'; \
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
        AppKind::Companion => {
            ("install-companion", "Install the companion (the libreboox app)", "libreboox app (the companion)")
        }
    };
    let mut s = step(id, title, Action::Install { app, cmd: install_cmd(app) }, output_contains("Success"));
    let incompatible = match app {
        AppKind::Companion => {
            "The tablet has a libreboox app (the companion) signed with a different key. Press Unenroll in it, uninstall it, and set up again."
        }
    };
    s.hints = vec![
        hint("INSTALL_FAILED_UPDATE_INCOMPATIBLE", incompatible),
        hint(
            "INSTALL_FAILED_VERSION_DOWNGRADE",
            &format!(
                "The tablet has a newer {who} than libreboox bundles. Update libreboox to a release that bundles a newer companion."
            ),
        ),
        hint("INSTALL_FAILED_INSUFFICIENT_STORAGE", "The tablet is out of space. Free some space, then start again."),
        hint("No such file", "The APK did not reach the tablet. Check the cable, then start again."),
        hint("Failure [", &format!("Android refused to install the {who}.")),
    ];
    s
}

fn enable(app: AppKind) -> Step {
    let (id, title) = match app {
        AppKind::Companion => ("enable-companion", "Make sure BOOX has not frozen the companion (the libreboox app)"),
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
        "pm grant --user 0 {c} android.permission.WRITE_SECURE_SETTINGS; appops set {c} MANAGE_EXTERNAL_STORAGE allow; appops set {c} ACTIVATE_VPN allow; pm grant --user 0 {c} android.permission.POST_NOTIFICATIONS 2>/dev/null; true"
    );
    let check = format!(
        "dumpsys package {c} | grep -q 'android.permission.WRITE_SECURE_SETTINGS: granted=true' && appops get {c} MANAGE_EXTERNAL_STORAGE | grep -q 'MANAGE_EXTERNAL_STORAGE: allow' && appops get {c} ACTIVATE_VPN | grep -q 'ACTIVATE_VPN: allow' && echo {OK}"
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
        // Enrolling, signing in and applying the cluster entry can take a while on a slow network.
        timeout_secs: PROVISION_SECS,
    });
    s.hints = vec![
        hint("reason=bad-url", "The companion refused libreboox's address: public_url must be https with no path."),
        hint("reason=boox-host", "The companion refused libreboox's address: it is a BOOX host."),
        hint("reason=missing-code", "No enrollment code reached the companion. Start again."),
        hint("reason=busy", "The companion is busy with another operation. Wait a minute, then start again."),
        hint(
            "forgotten=true",
            "libreboox no longer knows this tablet. Open the libreboox app on the tablet (the companion), press Unenroll, then run setup again.",
        ),
        hint(
            "reason=needs-unenroll",
            "Open the libreboox app on the tablet (the companion), press Unenroll, then run setup again.",
        ),
        hint("state=idle", "The companion stopped before it connected. Run setup again."),
        // Matched exactly: other failure keys of the companion's contain "powersync" too.
        hint("reason=powersync-installed", POWERSYNC),
        hint("failed:error_uninstall_powersync", POWERSYNC),
        hint("failed:error_server_http_status", "libreboox refused the enrollment. Start again for a fresh code."),
        hint("failed:", "The companion could not connect. Open it on the tablet to see why, then start again."),
    ];
    s.hints.extend(provider_hints());
    s
}

/// The hint for a tablet with PowerSync installed (the provider's refusal, or a connection's).
const POWERSYNC: &str = "PowerSync is installed on the tablet. Uninstall it, then run setup again.";

fn disable(pkg: &str, what: &str) -> Step {
    let action = format!("{}; case $v in 0|1) pm disable-user --user 0 {pkg};; esac", state(pkg));
    let check = format!("{}; case $v in 0|1) ;; *) echo {OK};; esac", state(pkg));
    step(&format!("disable-{pkg}"), &format!("Disable {what} ({pkg})"), shell(action), line_ok(check))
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

/// The steps of `mode` (spec §6.3). Setup: 1 check, 2 install and unfreeze, whoami, 3 grant,
/// 4 provision, 5 disable, 7 finish and restart. Step 6 (a VPN/DNS app) was dropped on 2026-12-12,
/// Undo and the setup record on 2026-12-14. Update: 1, 2, whoami, 3, 7.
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
                grant(),
                provision(&ctx.public_url),
            ]);
            steps.extend(DISABLE.iter().map(|(p, w)| disable(p, w)));
            steps.extend([finish(), reboot(true)]);
        }
        Mode::Update => steps.extend([
            check_tablet(),
            install(AppKind::Companion),
            enable(AppKind::Companion),
            whoami(),
            grant(),
            finish(),
            reboot(false),
        ]),
    }
    StepList { version: VERSION, mode, steps }
}

/// Every step of every mode: what a report may name.
pub fn all_steps(public_url: &str) -> Vec<Step> {
    let ctx = Ctx { public_url: public_url.into() };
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
        Action::Provider { .. } => {}
    }
    v.push(&s.check.cmd);
    if let Some(w) = &s.wait {
        v.push(&w.cmd);
    }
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
    ];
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
        _ => return Err(format!("unknown action {kind}")),
    };
    if !extras.is_empty() {
        return Err("extras on a step that is not a provider call".into());
    }
    Ok(Step { id, title, action, done_if, check, wait, capture, hints })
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
