// libreboox's step runner for the browser (spec §6.4): pure logic, no WebUSB and no page. It runs
// the step list served by GET /api/v1/setup/steps exactly as the runner contract in
// `crates/libreboox/src/setup/steps.rs` and `record.rs` says, like the command-line runner
// (assets/libreboox-setup.sh). setup.js gives it the tablet and libreboox:
//
//   adb.shell(cmd)                 -> {stdout, stderr, exitCode}   device shell
//   adb.install(bytes, path, cmd)  -> {stdout, stderr, exitCode}   pushes bytes to path, then runs cmd
//   adb.call(method, extras)       -> {stdout, stderr, exitCode}   = adb.shell(providerCommand(method, extras))
//   adb.isGone()                   -> bool                         after a rejection: was it the tablet going away?
//                                                                  (else the step fails with the error's text)
//   server.report(body)            -> {status, text}               status 0: libreboox unreachable (transport)
//   server.record(id)              -> text or null                 null: 404; rejects when unreachable, or with an
//                                                                  Error carrying `status` for any other answer
//   server.enrollCode()            -> code                         rejects on failure
//   server.apk(app)                -> Uint8Array                   rejects on failure (incl. a SHA-256 mismatch)
//   server.signedIn(id)            -> bool                         rejects when unreachable
//
// Checks, doneIf and captures read stdout; hints and LBX_INFO lines read stdout and stderr. Every
// output line loses one trailing CR first. Exit codes are never used (Android's tools exit 0 on
// failure).

export const AUTHORITY = "dev.overcuriousity.libreboox.companion.provision";
const OK = "LBX_OK";
const INFO = "LBX_INFO ";
const ENROLL_CODE = "{enroll-code}";
const RECORD = "{record}";
const SIGN_IN_EVERY_MS = 5_000;
const SIGN_IN_FOR_MS = 300_000;
/** The record guard's refusal (steps.rs, action `guard`). */
export const ORPHAN_RECORD = "This tablet holds a setup record libreboox doesn't have. Run Undo first, then set up again.";

/** `record::TABLET_PATTERN`, verbatim (a server test keeps the two equal). */
export const TABLET_PATTERN = String.raw`\{"version":1,"installationId":"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}","companion":(null|"[A-Za-z0-9._+() -]{0,100}"),"createdAt":[0-9]{1,15},"updatedAt":[0-9]{1,15},"entries":\[(\{"key":"(pkg:[A-Za-z0-9._]{1,200}|setting:(system|secure|global):[A-Za-z0-9._]{1,200}|appop:[A-Za-z0-9._]{1,200}:[A-Za-z0-9._]{1,200})","before":"[A-Za-z0-9._@+/:=-]{0,201}"\}(,\{"key":"(pkg:[A-Za-z0-9._]{1,200}|setting:(system|secure|global):[A-Za-z0-9._]{1,200}|appop:[A-Za-z0-9._]{1,200}:[A-Za-z0-9._]{1,200})","before":"[A-Za-z0-9._@+/:=-]{0,201}"\})*)?\],"steps":\[(\{"id":"[a-z0-9.-]{1,100}","ok":(true|false),"at":[0-9]{1,15}\}(,\{"id":"[a-z0-9.-]{1,100}","ok":(true|false),"at":[0-9]{1,15}\})*)?\]\}`;
const TABLET_RE = new RegExp(`^(?:${TABLET_PATTERN})$`);

/** Removes one trailing CR from every line. */
export function stripCr(text) {
  return String(text ?? "")
    .split("\n")
    .map((l) => (l.endsWith("\r") ? l.slice(0, -1) : l))
    .join("\n");
}

const linesOf = (text) => text.split("\n");

/** The value after `<name>=` up to the next `,`, `}` or whitespace; null when absent. */
export function capture(text, name) {
  const at = text.indexOf(`${name}=`);
  if (at < 0) return null;
  const rest = text.slice(at + name.length + 1);
  return /^[^,}\s]*/.exec(rest)[0];
}

/** One provider extra for the device shell: `:` in the value as `\:`, then `'` as `'\''`, then `'…'`. */
export function quoteExtra(key, type, value) {
  const raw = `${key}:${type}:${value.replaceAll(":", "\\:")}`;
  return `'${raw.replaceAll("'", "'\\''")}'`;
}

/** The device command of one provider call (passed as the single shell command string). */
export function providerCommand(method, extras) {
  let cmd = `content call --uri content://${AUTHORITY} --method ${method}`;
  for (const e of extras) cmd += ` --extra ${quoteExtra(e.key, e.type, e.value)}`;
  return cmd;
}

// ---- the setup record ----------------------------------------------------------------------------

const NAME = /^[A-Za-z0-9._]{1,200}$/;
const VALUE = /^[A-Za-z0-9._@+/:-]{0,200}$/;
const APPOP_MODES = ["allow", "ignore", "deny", "default", "foreground", "errored"];

/** The undo command for `key` recorded as `before` (the contract's templates), or null. */
export function undoFor(key, before) {
  const parts = key.split(":");
  if (parts[0] === "pkg" && parts.length === 2 && NAME.test(parts[1])) {
    const p = parts[1];
    if (before === "0" || before === "1") {
      const pm = before === "0" ? "default-state" : "enable";
      return `pm ${pm} --user 0 ${p} >/dev/null; v=$(dumpsys package ${p} | grep 'User 0:.*installed=true'); v=\${v##*enabled=}; v=\${v%% *}; case $v in ${before}) echo ${OK};; esac`;
    }
    return ["2", "3", "4", "absent"].includes(before) ? `echo ${OK}` : null;
  }
  if (parts[0] === "setting" && parts.length === 3 && ["system", "secure", "global"].includes(parts[1]) && NAME.test(parts[2])) {
    const [, t, n] = parts;
    const read = `settings get ${t} ${n}`;
    if (before === "absent") return `settings delete ${t} ${n} >/dev/null; case $(${read}) in null) echo ${OK};; esac`;
    if (before === "null") return `settings put ${t} ${n} null >/dev/null; case $(${read}) in null) echo ${OK};; esac`;
    if (!before.startsWith("=")) return null;
    const v = before.slice(1);
    if (!VALUE.test(v)) return null;
    return `settings put ${t} ${n} ${v === "" ? "''" : v} >/dev/null; case x$(${read}) in x${v}) echo ${OK};; esac`;
  }
  if (parts[0] === "appop" && parts.length === 3 && NAME.test(parts[1]) && NAME.test(parts[2]) && APPOP_MODES.includes(before)) {
    const [, p, op] = parts;
    const extra = before === "default" ? "|*'No operations'*" : "";
    return `appops set ${p} ${op} ${before}; o=$(appops get ${p} ${op}); case $o in *'${op}: ${before}'*${extra}) echo ${OK};; esac`;
  }
  return null;
}

/** base64url without padding → UTF-8 text, or null. */
export function decodeBase64Url(s) {
  if (typeof s !== "string" || !/^[A-Za-z0-9_-]*$/.test(s) || s.length % 4 === 1) return null;
  const b64 = s.replaceAll("-", "+").replaceAll("_", "/") + "=".repeat((4 - (s.length % 4)) % 4);
  try {
    const bin = atob(b64);
    const bytes = Uint8Array.from(bin, (c) => c.charCodeAt(0));
    return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    return null;
  }
}

/**
 * Reads the tablet's copy strictly: no line break, the whole text in TABLET_PATTERN, no duplicate
 * key, this tablet's installation id. The before values' grammar is checked later, by the plan.
 */
export function parseTabletCopy(text, installationId) {
  if (typeof text !== "string") return { error: "it is not base64url text" };
  if (/[\r\n]/.test(text)) return { error: "it contains a line break" };
  if (!TABLET_RE.test(text)) return { error: "it is not in the canonical form" };
  let record;
  try {
    record = JSON.parse(text);
  } catch {
    return { error: "it is not in the canonical form" };
  }
  const seen = new Set();
  for (const e of record.entries) {
    if (seen.has(e.key)) return { error: `it has a duplicate key ${e.key}` };
    seen.add(e.key);
  }
  if (record.installationId !== installationId) return { error: "it is another tablet's record" };
  return { record };
}

/**
 * What Restore runs: libreboox's entries in record order, then keys only the tablet has, sorted;
 * the tablet's value wins. `{refused: "nothing"}` without either copy, `{refused: "bad", key}` when
 * any entry breaks the grammar (then nothing runs).
 */
export function restorePlan(server, tablet) {
  if (!server && !tablet) return { refused: "nothing" };
  const entries = (server?.entries ?? []).map((e) => ({ key: e.key, before: e.before }));
  const only = [];
  for (const e of tablet?.entries ?? []) {
    const mine = entries.find((o) => o.key === e.key);
    if (mine) mine.before = e.before;
    else only.push({ key: e.key, before: e.before });
  }
  only.sort((a, b) => (a.key < b.key ? -1 : a.key > b.key ? 1 : 0));
  entries.push(...only);
  const bad = entries.find((e) => undoFor(e.key, e.before) === null);
  return bad ? { refused: "bad", key: bad.key } : { entries };
}

// ---- running a list ------------------------------------------------------------------------------

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const APPS = ["companion", "rethinkdns"];
const METHOD = /^[a-z-]+$/;
/** Errors that are bugs, never a tablet's or a cable's doing: they are not turned into a step failure. */
const BUGS = [TypeError, ReferenceError, SyntaxError, RangeError];

/** The record of a report answer: the text of `{"record":<text>}`, `null`, or `undefined` (not an answer). */
export function recordOf(text) {
  const head = '{"record":';
  if (typeof text !== "string" || !text.startsWith(head) || !text.endsWith("}")) return undefined;
  const rec = text.slice(head.length, -1);
  return rec === "null" ? null : rec;
}

/** The tablet went away (an adb call rejected and the adapter's `isGone()` says so). */
class Gone extends Error {}
/** An adb call failed with the tablet still there: the step fails with this text. */
class AdbError extends Error {}
/** The run stops here without another report. */
class Stop extends Error {}

/**
 * Runs `list` ({version, mode, steps}) and resolves to
 * {ok, mode, step, title, message, say, lines, disconnected, usbDebuggingOn, serverUpdated, signedIn}.
 * `onProgress` gets {type: "step", index, total, id, title} | {type: "passed"|"skipped", id} |
 * {type: "info"|"warn", text} | {type: "signin-wait"}. `opts`: sleep(ms), now(), again (the button
 * the owner presses to start over, for the disconnect message). Programming errors reject.
 */
export async function runSteps(list, adb, server, onProgress = () => {}, opts = {}) {
  const sleep = opts.sleep ?? ((ms) => new Promise((r) => setTimeout(r, ms)));
  const now = opts.now ?? (() => Date.now());
  const again = opts.again ?? "Set up";
  const undo = list.mode === "undo";
  const emit = (e) => {
    try {
      onProgress(e);
    } catch {
      // the page's problem, not the run's
    }
  };
  // unreachable: Undo met a transport failure, so nothing more is sent to libreboox (offline Undo).
  const st = { id: null, record: null, tabletCopy: null, finished: false, missed: false, unreachable: false };
  const total = list.steps.length;

  const done = (o) => ({
    ok: false,
    mode: list.mode,
    step: null,
    title: null,
    message: "",
    say: null,
    lines: [],
    disconnected: false,
    usbDebuggingOn: !o.ok,
    serverUpdated: !st.missed,
    signedIn: null,
    ...o,
  });

  /** Undo carries on without libreboox; the first miss is said once. */
  function missed(why) {
    if (!st.missed) emit({ type: "warn", text: `libreboox could not be told (${why}). Undo goes on; libreboox is not updated.` });
    st.missed = true;
  }

  /**
   * POST a report. `{status, record, accepted, why}`: record is this answer's (null or text),
   * accepted means a 200 with a record answer. In Undo every failure only warns.
   */
  async function post(body) {
    if (st.unreachable) return { status: 0, record: null, accepted: true, why: "it cannot be reached" };
    let res;
    try {
      res = await server.report(body);
    } catch {
      res = { status: 0, text: "" };
    }
    const record = res.status === 200 ? recordOf(res.text) : undefined;
    const why =
      res.status === 0
        ? "it cannot be reached"
        : res.status !== 200
          ? `HTTP ${res.status}`
          : record === undefined
            ? "its answer is not a setup record"
            : "";
    if (!why) {
      if (record) st.record = record;
      return { status: 200, record, accepted: true, why };
    }
    if (undo) {
      if (res.status === 0) st.unreachable = true;
      missed(why);
      return { status: res.status, record: null, accepted: true, why };
    }
    return { status: res.status, record: null, accepted: false, why };
  }

  const refused = (why) => `libreboox did not take the report (${why}), so the run stopped before changing anything more.`;

  for (let i = 0; i < total; i += 1) {
    const step = list.steps[i];
    emit({ type: "step", index: i + 1, total, id: step.id, title: step.title });
    const outputs = [];
    let r;
    try {
      r = await runStep(step, outputs);
    } catch (e) {
      if (e instanceof Stop) return done({ step: step.id, title: step.title, message: e.message, lines: tail(outputs) });
      if (e instanceof AdbError) {
        r = { ok: false, message: `${step.title}: ${e.message}` };
      } else if (e instanceof Gone) {
        if (!st.finished) {
          return done({
            step: step.id,
            title: step.title,
            disconnected: true,
            message: `The tablet disconnected. Plug the tablet in again and press ${again}.`,
            lines: tail(outputs),
          });
        }
        r = { ok: true }; // after finish, the tablet going away is the restart
      } else {
        throw e;
      }
    }
    if (r.skipped) {
      emit({ type: "skipped", id: step.id });
      continue;
    }
    if (!r.reported) {
      const res = await post({ ...(st.id ? { installationId: st.id } : {}), step: step.id, ok: r.ok });
      if (!res.accepted && r.ok) {
        // The restart has happened by then: a lost report only leaves libreboox's list short.
        if (step.action.kind === "reboot") emit({ type: "warn", text: "libreboox did not take the report of the restart; the tablet restarts anyway." });
        else return done({ step: step.id, title: step.title, message: refused(res.why), lines: tail(outputs) });
      }
    }
    if (!r.ok) {
      return done({
        step: step.id,
        title: step.title,
        message: r.message ?? `${step.title}: the tablet did not answer as expected.`,
        say: r.say ?? hint(step, outputs),
        lines: tail(outputs),
      });
    }
    emit({ type: "passed", id: step.id });
    if (step.action.kind === "provider" && step.action.method === "finish") st.finished = true;
    if (step.action.kind === "reboot" && step.action.wait && st.id) {
      emit({ type: "signin-wait" });
      return done({ ok: true, signedIn: await waitForSignIn() });
    }
  }
  return done({ ok: true });

  async function waitForSignIn() {
    if (st.unreachable) return false;
    const end = now() + SIGN_IN_FOR_MS;
    for (;;) {
      try {
        if (await server.signedIn(st.id)) return true;
      } catch {
        // keep asking until the time is up
      }
      if (now() >= end) return false;
      await sleep(SIGN_IN_EVERY_MS);
    }
  }

  /** One adb call; output lines lose a trailing CR; LBX_INFO lines are shown. */
  async function io(promise, outputs) {
    let res;
    try {
      res = await promise;
    } catch (e) {
      if (BUGS.some((b) => e instanceof b)) throw e;
      const text = String(e?.message ?? e);
      if (adb.isGone?.()) throw new Gone(text);
      throw new AdbError(text);
    }
    const stdout = stripCr(res?.stdout);
    const stderr = stripCr(res?.stderr);
    outputs.push(stdout, stderr);
    for (const l of [...linesOf(stdout), ...linesOf(stderr)]) {
      if (l.startsWith(INFO)) emit({ type: "info", text: l.slice(INFO.length) });
    }
    return stdout;
  }

  /** libreboox's copy: text, or null (none, another status); a transport failure in Undo is remembered. */
  async function serverRecord() {
    if (!st.id || st.unreachable) return null;
    try {
      const text = await server.record(st.id);
      return typeof text === "string" && text.startsWith('{"version":1,"installationId":"') ? text : null;
    } catch (e) {
      if (undo && !e?.status) {
        st.unreachable = true;
        missed("it cannot be reached");
      }
      return null;
    }
  }

  async function currentRecord() {
    return st.record ?? (await serverRecord()) ?? (undo ? st.tabletCopy : null);
  }

  async function runStep(step, outputs) {
    const sh = (cmd) => io(adb.shell(cmd), outputs);
    const call = (method, extras) => io(adb.call(method, extras), outputs);
    const a = step.action;

    // The step list is data from libreboox; anything outside the known shapes stops the run.
    if (!["shell", "install", "provider", "reboot", "restore", "guard"].includes(a.kind)) throw new Stop(`The step list has an unknown kind of step: ${a.kind}.`);
    if (a.kind === "install" && !APPS.includes(a.app)) throw new Stop("The step list names an unknown app.");
    if (a.kind === "provider" && !METHOD.test(a.method ?? "")) throw new Stop("The step list names a strange provider method.");
    if (!["none", "line", "contains"].includes(step.check.expect)) throw new Stop(`The step list has an unknown check: ${step.check.expect}.`);

    // 1. Record before acting: probes, report, then this answer's record onto the tablet.
    if (step.record.length) {
      if (!st.id) throw new Stop(`Step "${step.id}" records before values, but the companion's installation id is unknown.`);
      const before = {};
      for (const rec of step.record) before[rec.key] = (await sh(rec.probe)).replace(/\n+$/, "");
      const res = await post({ installationId: st.id, step: step.id, before });
      if (res.status === 0 && !undo) {
        throw new Stop("libreboox cannot be reached, so the step's before values could not be recorded. Nothing was changed.");
      }
      if (res.status !== 200) {
        return { ok: false, message: `libreboox refused the values the tablet reported (${res.why}). Nothing was changed.` };
      }
      if (!res.record) return { ok: false, message: "libreboox kept no record of the before values. Nothing was changed." };
      const put = await call("record-put", [{ key: "record", type: "s", value: res.record }]);
      if (!put.includes("ok=true")) return { ok: false, message: "The tablet did not keep the setup record. Nothing was changed." };
    }

    // 2. The action.
    let out = "";
    switch (a.kind) {
      case "shell":
        out = await sh(a.cmd);
        break;
      case "install": {
        let bytes;
        try {
          if (st.unreachable) throw new Error("libreboox cannot be reached");
          bytes = await server.apk(a.app);
        } catch (e) {
          return { ok: false, message: `libreboox did not hand out the ${a.app} APK: ${e?.message ?? e}` };
        }
        out = await io(adb.install(bytes, `/data/local/tmp/libreboox-${a.app}.apk`, a.cmd), outputs);
        break;
      }
      case "provider": {
        const extras = [];
        for (const e of a.extras) {
          let value = e.value;
          if (value === ENROLL_CODE) {
            try {
              if (st.unreachable) throw new Error("unreachable");
              value = await server.enrollCode();
            } catch {
              return { ok: false, message: "libreboox did not hand out an enrollment code." };
            }
          } else if (value === RECORD) {
            value = await currentRecord();
            if (!value) {
              emit({ type: "warn", text: `There is no setup record anywhere, so "${step.title}" is skipped.` });
              return { skipped: true };
            }
          }
          extras.push({ key: e.key, type: e.type, value });
        }
        out = await call(a.method, extras);
        break;
      }
      case "reboot":
        try {
          out = await sh(a.cmd);
        } catch (e) {
          if (!(e instanceof Gone)) throw e; // only a real disconnect is the restart
        }
        break;
      case "guard":
        return guard(call);
      default:
        return restore(step, outputs, sh, call);
    }

    // 3.–5. Done early, check, wait.
    const early = step.doneIf !== "" && out.includes(step.doneIf);
    if (!early) {
      const c = step.check;
      if (c.expect !== "none") {
        const text = c.cmd === "" ? out : await sh(c.cmd);
        const pass = c.expect === "line" ? linesOf(text).includes(c.value) : text.includes(c.value);
        if (!pass) return { ok: false };
      }
      if (step.wait) {
        const w = step.wait;
        const end = now() + w.timeoutSecs * 1000;
        for (;;) {
          const o = await sh(w.cmd);
          if (o.includes(w.until)) break;
          if (failValues(w).some((f) => o.includes(f))) return { ok: false };
          if (now() >= end) return { ok: false, message: `${step.title}: no answer within ${w.timeoutSecs} seconds.` };
          await sleep(1000);
        }
      }
    }

    // 6. Capture.
    if (step.capture !== "") {
      const v = capture(out, step.capture);
      if (!v) return { ok: false, message: `The tablet did not say its ${step.capture}.` };
      if (step.capture === "installationId") {
        if (!UUID.test(v)) return { ok: false, message: "The companion's installation id is not a UUID." };
        st.id = v;
      }
    }
    return { ok: true };
  }

  /** The tablet's accepted copy (as in Restore 1.), or null; says why a copy is ignored when `warn`. */
  async function tabletCopy(call, warn) {
    const got = await call("record-get", []);
    if (!got.includes("ok=true")) return { record: null, none: true };
    const m = /record=([^,}]*)/.exec(got);
    const decoded = decodeBase64Url(m ? m[1] : "");
    const parsed = parseTabletCopy(decoded, st.id);
    if (parsed.record) return { record: parsed.record, text: decoded };
    if (warn) emit({ type: "warn", text: `The tablet's copy of the setup record is ignored: ${parsed.error}. Using libreboox's.` });
    return { record: null };
  }

  /** Setup and Update: a tablet copy with entries that libreboox does not have stops the run. */
  async function guard(call) {
    if (!st.id) return { ok: false, message: "The companion's installation id is unknown." };
    const copy = await tabletCopy(call, false);
    if (!copy.record || copy.record.entries.length === 0) return { ok: true };
    let text;
    try {
      text = await server.record(st.id);
    } catch (e) {
      const why = e?.status ? `HTTP ${e.status}` : "it cannot be reached";
      return { ok: false, message: `libreboox did not hand out its setup record (${why}), so the tablet's copy could not be compared. Nothing was changed.` };
    }
    return text === null ? { ok: false, message: ORPHAN_RECORD } : { ok: true };
  }

  async function restore(step, outputs, sh, call) {
    if (!st.id) return { ok: false, message: "The companion's installation id is unknown." };
    // 1. Both copies.
    let fromServer = null;
    const text = await serverRecord();
    if (text) {
      try {
        fromServer = JSON.parse(text);
      } catch {
        fromServer = null;
      }
    }
    if (!fromServer) emit({ type: "warn", text: "libreboox has no copy of this tablet's setup record (or did not answer)." });
    const copy = await tabletCopy(call, true);
    const tablet = copy.record;
    if (tablet) st.tabletCopy = copy.text;
    else if (copy.none) emit({ type: "warn", text: "The tablet has no copy of the setup record." });

    // 2.–4. The plan, all checked first.
    const plan = restorePlan(fromServer, tablet);
    if (plan.refused === "nothing") {
      return { ok: false, message: "Nothing to undo: neither libreboox nor the tablet has a setup record for this tablet." };
    }
    if (plan.refused === "bad") {
      return { ok: false, message: `The setup record has an entry Undo cannot restore: ${plan.key}. Nothing was changed.` };
    }

    // 5. Every undo, continuing past a failed one.
    const failed = [];
    for (const e of plan.entries) {
      const o = await sh(undoFor(e.key, e.before));
      if (!linesOf(o).includes(OK)) failed.push(e.key);
    }

    // 6. The report (Undo: a failed one only warns), then the step's own result and reason.
    const ok = failed.length === 0;
    await post({ installationId: st.id, step: step.id, ok, failed });
    if (!ok) return { ok: false, reported: true, message: `Undo could not restore: ${failed.join(", ")}.` };
    return { ok: true, reported: true };
  }
}

/** `wait.fail`: a list of texts (a single string is taken too); any of them fails the wait. */
function failValues(w) {
  return (Array.isArray(w.fail) ? w.fail : [w.fail]).filter((f) => typeof f === "string" && f !== "");
}

/** The say of the first hint whose text occurs in any output of the step (empty = fallback). */
function hint(step, outputs) {
  const all = outputs.join("\n");
  const h = step.hints.find((x) => all.includes(x.contains));
  return h ? h.say : null;
}

function tail(outputs) {
  return outputs
    .flatMap((o) => linesOf(o))
    .filter((l) => l.trim() !== "")
    .slice(-6);
}
