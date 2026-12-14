// libreboox's step runner for the browser (spec §6.4): pure logic, no WebUSB and no page. It runs
// the step list served by GET /api/v1/setup/steps exactly as the runner contract in
// `crates/libreboox/src/setup/steps.rs` says, like the command-line runner
// (assets/libreboox-setup.sh). setup.js gives it the tablet and libreboox:
//
//   adb.shell(cmd)                 -> {stdout, stderr, exitCode}   device shell
//   adb.install(bytes, path, cmd)  -> {stdout, stderr, exitCode}   pushes bytes to path, then runs cmd
//   adb.call(method, extras)       -> {stdout, stderr, exitCode}   = adb.shell(providerCommand(method, extras))
//   adb.isGone()                   -> bool                         after a rejection: was it the tablet going away?
//                                                                  (else the step fails with the error's text)
//   server.report(body)            -> {status}                     status 0: libreboox unreachable (transport)
//   server.enrollCode()            -> code                         rejects on failure
//   server.apk(app)                -> Uint8Array                   rejects on failure (incl. a SHA-256 mismatch)
//   server.signedIn(id)            -> bool                         rejects when unreachable
//
// Checks, doneIf and captures read stdout; hints and LBX_INFO lines read stdout and stderr. Every
// output line loses one trailing CR first. Exit codes are never used (Android's tools exit 0 on
// failure).

export const AUTHORITY = "dev.overcuriousity.libreboox.companion.provision";
/** The step list format this runner speaks (`steps::VERSION`). */
export const VERSION = 2;
const OK = "LBX_OK";
const INFO = "LBX_INFO ";
const ENROLL_CODE = "{enroll-code}";
const SIGN_IN_EVERY_MS = 5_000;
const SIGN_IN_FOR_MS = 300_000;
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

/** Why `list` is not a step list for `mode` this runner can run; null when it is (like the script's check). */
export function listProblem(list, mode) {
  if (list?.version !== VERSION || list?.mode !== mode || !Array.isArray(list?.steps)) {
    return "The step list from libreboox is not in the expected form. Reload this page, then try again.";
  }
  return null;
}

// ---- running a list ------------------------------------------------------------------------------

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const APPS = ["companion"];
const METHOD = /^[a-z-]+$/;
/** Errors that are bugs, never a tablet's or a cable's doing: they are not turned into a step failure. */
const BUGS = [TypeError, ReferenceError, SyntaxError, RangeError];

/** The tablet went away (an adb call rejected and the adapter's `isGone()` says so). */
class Gone extends Error {}
/** An adb call failed with the tablet still there: the step fails with this text. */
class AdbError extends Error {}
/** The run stops here without another report. */
class Stop extends Error {}

/**
 * Runs `list` ({version, mode, steps}) and resolves to
 * {ok, mode, step, title, message, say, lines, disconnected, usbDebuggingOn, signedIn}.
 * `onProgress` gets {type: "step", index, total, id, title} | {type: "passed", id} |
 * {type: "info"|"warn", text} | {type: "signin-wait"}. `opts`: sleep(ms), now(), again (the button
 * the owner presses to start over, for the disconnect message). Programming errors reject.
 */
export async function runSteps(list, adb, server, onProgress = () => {}, opts = {}) {
  const sleep = opts.sleep ?? ((ms) => new Promise((r) => setTimeout(r, ms)));
  const now = opts.now ?? (() => Date.now());
  const again = opts.again ?? "Set up";
  const emit = (e) => {
    try {
      onProgress(e);
    } catch {
      // the page's problem, not the run's
    }
  };
  const st = { id: null, finished: false };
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
    signedIn: null,
    ...o,
  });

  /** POST a report: `{accepted, why}`. Only 204 is accepted: a proxy answering 200 has not passed it on. */
  async function post(body) {
    let res;
    try {
      res = await server.report(body);
    } catch {
      res = { status: 0 };
    }
    if (res.status === 204) return { accepted: true, why: "" };
    return { accepted: false, why: res.status === 0 ? "it cannot be reached" : `HTTP ${res.status}` };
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
    const res = await post({ ...(st.id ? { installationId: st.id } : {}), step: step.id, ok: r.ok });
    if (!res.accepted && r.ok) {
      // The restart has happened by then: a lost report only leaves libreboox's list short.
      if (step.action.kind === "reboot") emit({ type: "warn", text: "libreboox did not take the report of the restart; the tablet restarts anyway." });
      else return done({ step: step.id, title: step.title, message: refused(res.why), lines: tail(outputs) });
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

  async function runStep(step, outputs) {
    const sh = (cmd) => io(adb.shell(cmd), outputs);
    const call = (method, extras) => io(adb.call(method, extras), outputs);
    const a = step.action;

    // The step list is data from libreboox; anything outside the known shapes stops the run.
    if (!["shell", "install", "provider", "reboot"].includes(a.kind)) throw new Stop(`The step list has an unknown kind of step: ${a.kind}.`);
    if (a.kind === "install" && !APPS.includes(a.app)) throw new Stop("The step list names an unknown app.");
    if (a.kind === "provider" && !METHOD.test(a.method ?? "")) throw new Stop("The step list names a strange provider method.");
    if (!["none", "line", "contains"].includes(step.check.expect)) throw new Stop(`The step list has an unknown check: ${step.check.expect}.`);

    // 1. The action.
    let out = "";
    switch (a.kind) {
      case "shell":
        out = await sh(a.cmd);
        break;
      case "install": {
        let bytes;
        try {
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
              value = await server.enrollCode();
            } catch {
              return { ok: false, message: "libreboox did not hand out an enrollment code." };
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
    }

    // 2.–4. Done early, check, wait.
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

    // 5. Capture.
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
