// The browser runner's step logic (assets/setup-runner.mjs) against a fake tablet and a fake
// libreboox. The step lists are the server's own (fixtures written by
// `LIBREBOOX_BLESS=1 cargo test -p libreboox --test setup_runner`). Run `node --test` in the repository root.

import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { execFileSync } from "node:child_process";

import { capture, listProblem, providerCommand, quoteExtra, runSteps, stripCr } from "../../assets/setup-runner.mjs";
import { COMPANION, Server, Tablet } from "./fake-tablet.mjs";

const fixture = (name) => JSON.parse(readFileSync(new URL(`./fixtures/${name}`, import.meta.url), "utf8"));
const SETUP = fixture("steps-setup.json");
const UPDATE = fixture("steps-update.json");
const ALL_STEPS = [...SETUP.steps, ...UPDATE.steps];
const ID = "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";
const ORIGIN = "https://libreboox.example.org";

/** A fresh world: one tablet, one libreboox, one fake clock that `sleep` advances. */
function world(o = {}) {
  const clock = { t: 1_800_000_000_000 };
  const tablet = new Tablet(o);
  const server = new Server(ALL_STEPS, { clock, signInAfter: o.signInAfter });
  return { tablet, server, clock };
}

async function run(w, list, o = {}) {
  const events = [];
  const result = await runSteps(list, w.tablet.adb(), w.server, (e) => events.push(e), {
    sleep: async (ms) => {
      w.clock.t += ms;
    },
    now: () => w.clock.t,
    ...o,
  });
  return { result, events };
}

const reportsOf = (server) => server.reports.map((r) => `${r.step}:${r.ok}`);
const shops = (t) => [t.pkg("com.onyx.igetshop"), t.pkg("com.onyx.appmarket")];

// ---- helpers carried from the contract ---------------------------------------------------------

test("output lines lose one trailing CR each", () => {
  assert.equal(stripCr("a\r\nb\r\r\nc"), "a\nb\r\nc");
  assert.equal(stripCr("LBX_OK\r"), "LBX_OK");
});

test("capture takes the value up to a comma, brace or whitespace", () => {
  assert.equal(capture(`Result: Bundle[{installationId=${ID}, ok=true}]`, "installationId"), ID);
  assert.equal(capture(`Result: Bundle[{ok=true, installationId=${ID}}]`, "installationId"), ID);
  assert.equal(capture("Result: Bundle[{ok=true}]", "installationId"), null);
});

test("extras are quoted for content call and the device shell, in the contract's order", () => {
  assert.equal(quoteExtra("url", "s", ORIGIN), String.raw`'url:s:https\://libreboox.example.org'`);
  assert.equal(quoteExtra("note", "s", `{"a":1,'q'}`), String.raw`'note:s:{"a"\:1,'\''q'\''}'`);
  assert.equal(
    providerCommand("provision", [
      { key: "url", type: "s", value: ORIGIN },
      { key: "code", type: "s", value: "ABCD2345" },
    ]),
    String.raw`content call --uri content://dev.overcuriousity.libreboox.companion.provision --method provision --extra 'url:s:https\://libreboox.example.org' --extra 'code:s:ABCD2345'`,
  );
  assert.equal(
    providerCommand("whoami", []),
    "content call --uri content://dev.overcuriousity.libreboox.companion.provision --method whoami",
  );
});

test("a quoted extra reaches content call intact through a real sh", () => {
  const value = `{"a":"x y","b":"q's","c":"$(reboot)\`id\`;|&"}`;
  const out = execFileSync("sh", ["-c", `printf '%s' ${quoteExtra("note", "s", value)}`], { encoding: "utf8" });
  assert.equal(out, `note:s:${value.replaceAll(":", "\\:")}`);
});

const SETUP_IDS = SETUP.steps.map((s) => s.id);

test("setup runs every step in order, reports each, finishes last and waits for the sign-in", async () => {
  const w = world();
  const { result, events } = await run(w, SETUP);
  assert.equal(result.ok, true, JSON.stringify(result));
  assert.equal(result.signedIn, true);
  assert.deepEqual(w.tablet.unknown, []);

  // Progress: step n of m, in order.
  const steps = events.filter((e) => e.type === "step");
  assert.deepEqual(steps.map((e) => e.id), SETUP_IDS);
  assert.deepEqual(steps.map((e) => `${e.index}/${e.total}`), SETUP_IDS.map((_, i) => `${i + 1}/${SETUP_IDS.length}`));
  assert.ok(events.some((e) => e.type === "info" && e.text === "Android 15, Go103_2, firmware 4.3.1"));
  assert.ok(events.some((e) => e.type === "signin-wait"));

  // Reports: one ok per step, nothing else (no before values, no record).
  assert.deepEqual(reportsOf(w.server), SETUP_IDS.map((id) => `${id}:true`));
  assert.ok(w.server.reports.every((r) => Object.keys(r).every((k) => ["installationId", "step", "ok"].includes(k))));
  assert.equal(w.server.reports[0].installationId, undefined, "the id is not known before whoami");
  assert.ok(w.server.reports.slice(SETUP_IDS.indexOf("whoami")).every((r) => r.installationId === ID));
  const log = w.tablet.log;
  assert.ok(!log.some((c) => c.includes("record-")), log.join("\n"));
  assert.equal(w.server.infos.get(ID).companion, "0.1.0 (1)");
  assert.ok(w.server.infos.get(ID).finished >= 1_800_000_000, "finish noted");

  // The enrollment code reached the companion through the provider only; finish was the last call.
  assert.deepEqual(w.tablet.provisioned, [{ url: ORIGIN, code: "CODE0001" }]);
  const calls = log.filter((c) => c.startsWith("content call"));
  assert.ok(calls.at(-1).endsWith("--method finish"));
  assert.equal(log.at(-1), "svc power reboot");
  assert.equal(w.tablet.finishArmed, true);
  assert.equal(w.tablet.pkg(COMPANION), "1");
  // No VPN, DNS or other app: the owner blocks BOOX hosts with a firewall or DNS blocker of their choice.
  assert.deepEqual(shops(w.tablet), ["3", "3"]);
  assert.ok(!log.some((c) => /bravedns|vpn|private_dns/.test(c)), log.join("\n"));
  assert.ok(!SETUP.steps.some((s) => s.action.kind === "install" && s.action.app !== "companion"));
});

test("CRLF output from the tablet works the same", async () => {
  const w = world({ crlf: true });
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, true, JSON.stringify(result));
  assert.deepEqual(shops(w.tablet), ["3", "3"]);
  assert.ok(w.server.infos.has(ID));
});

test("cable pulled at a disable step, run again: completes", async () => {
  const w = world();
  const check = SETUP.steps.find((s) => s.id === "disable-com.onyx.igetshop").check.cmd;
  w.tablet.pullAfter = (cmd) => cmd === check; // the shop is disabled, then the cable goes
  const first = await run(w, SETUP);
  assert.equal(first.result.ok, false);
  assert.equal(first.result.disconnected, true);
  assert.match(first.result.message, /Plug the tablet in again and press Set up/);
  assert.equal(first.result.step, "disable-com.onyx.igetshop");
  assert.notEqual(w.server.reports.at(-1).step, "disable-com.onyx.igetshop", "no result reported for the interrupted step");
  assert.equal(w.tablet.pkg("com.onyx.igetshop"), "3");

  w.tablet.pullAfter = null;
  const second = await run(w, SETUP);
  assert.equal(second.result.ok, true, JSON.stringify(second.result));
  assert.deepEqual(shops(w.tablet), ["3", "3"]);
  assert.equal(w.tablet.provisioned.length, 1, "provision is done already (connected-already)");
});

test("a disconnect after finish is success; a disconnect during finish is not", async () => {
  const w = world();
  const { result } = await run(w, UPDATE);
  assert.equal(result.ok, true, "svc power reboot drops the connection");
  assert.equal(result.signedIn, null, "update does not wait for a sign-in");
  assert.deepEqual(reportsOf(w.server).slice(-2), ["finish:true", "reboot:true"]);

  const w2 = world();
  w2.tablet.pullAfter = (cmd) => cmd.endsWith("--method finish");
  const r2 = await run(w2, UPDATE);
  assert.equal(r2.result.ok, false);
  assert.match(r2.result.message, /Plug the tablet in again and press Set up/);
  assert.equal(w2.server.reports.at(-1).step, "grant");

  const w3 = world();
  w3.tablet.pull = (cmd) => cmd === "svc power reboot";
  const r3 = await run(w3, UPDATE);
  assert.equal(r3.result.ok, true, "gone before the reboot command, after finish");
});

test("update notes the companion version and the finish", async () => {
  const w = world();
  const { result } = await run(w, UPDATE);
  assert.equal(result.ok, true);
  assert.equal(w.server.infos.get(ID).companion, "0.1.0 (1)");
  assert.ok(w.server.infos.get(ID).finished >= 1_800_000_000, "finish noted");
});

test("libreboox unreachable for a report: the run stops before the next change", async () => {
  const w = world();
  const origReport = w.server.report.bind(w.server);
  w.server.report = async (b) => (b.step === "provision" ? { status: 0 } : origReport(b));
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, false);
  assert.equal(result.step, "provision");
  assert.equal(result.usbDebuggingOn, true);
  assert.match(result.message, /cannot be reached/);
  assert.deepEqual(shops(w.tablet), ["0", "0"], "nothing after provision ran");
});

test("any failed report stops setup", async () => {
  const w = world();
  w.server.refuse = (b) => (b.step === "grant" ? 401 : undefined);
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, false);
  assert.equal(result.step, "grant");
  assert.ok(!w.tablet.log.some((c) => c.includes("--method provision")));
});

test("provision: a failure shows its hint; idle after started is a failure; a timeout fails", async () => {
  const w = world({ provisionOutcome: "failed:error_uninstall_powersync" });
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, false);
  assert.equal(result.step, "provision");
  assert.match(result.say, /PowerSync is installed on the tablet\. Uninstall it/);
  assert.equal(result.usbDebuggingOn, true);
  assert.deepEqual(reportsOf(w.server).slice(-1), ["provision:false"]);

  // `idle` after `ok=started` is one of the served wait's fail values, with its own hint.
  const prov = SETUP.steps.find((s) => s.id === "provision");
  assert.deepEqual(prov.wait.fail, ["state=failed", "state=idle"]);
  const say = prov.hints.find((h) => h.contains === "state=idle").say;
  const w2 = world({ provisionOutcome: "idle" });
  const r2 = await run(w2, SETUP);
  assert.equal(r2.result.ok, false);
  assert.equal(r2.result.step, "provision");
  assert.ok(w2.clock.t - 1_800_000_000_000 < 10_000, "fails at once, not after the timeout");
  assert.equal(r2.result.say, say);
  const r2b = await run(world({ provisionOutcome: "idle" }), {
    ...SETUP,
    steps: SETUP.steps.map((s) => (s.id === "provision" ? { ...s, wait: { ...s.wait, fail: "state=idle" } } : s)),
  });
  assert.equal(r2b.result.say, say, "a single fail text works too");

  const w3 = world({ provisionOutcome: "running" });
  const r3 = await run(w3, SETUP);
  assert.equal(r3.result.ok, false);
  assert.equal(r3.result.step, "provision");
  const waited = w3.clock.t - 1_800_000_000_000;
  assert.equal(prov.wait.timeoutSecs, 180);
  assert.ok(waited >= 180_000 && waited <= 182_000, `waited ${waited} ms`);
});

test("provision refusals: Unenroll for a leftover state, uninstall for PowerSync; connected-already is done", async () => {
  for (const [refusal, say] of [
    ["needs-unenroll, phase=broken", /^Open the libreboox app on the tablet \(the companion\), press Unenroll, then run setup again\.$/],
    ["needs-unenroll, phase=needs_signin, forgotten=true", /^libreboox no longer knows this tablet\. Open the libreboox app on the tablet/],
    ["powersync-installed, package=dev.aragonite.powersync.client", /^PowerSync is installed on the tablet\. Uninstall it/],
  ]) {
    const w = world({ provisionRefusal: refusal });
    const { result } = await run(w, SETUP);
    assert.equal(result.ok, false, refusal);
    assert.equal(result.step, "provision");
    assert.match(result.say, say, refusal);
    assert.ok(!w.tablet.log.some((c) => c.includes("--method finish")), "nothing after provision ran");
  }
  const w = world({ provisionRefusal: "connected-already, phase=active" });
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, true, "genuinely connected: done early");
});

test("a step list of another version or mode is refused before the tablet is touched, like the script", () => {
  assert.equal(listProblem(SETUP, "setup"), null);
  assert.equal(listProblem(UPDATE, "update"), null);
  assert.match(listProblem(SETUP, "update"), /not in the expected form/);
  assert.match(listProblem({ ...SETUP, version: 1 }, "setup"), /not in the expected form/);
  assert.match(listProblem({ version: 2, mode: "setup" }, "setup"), /not in the expected form/);
  assert.match(listProblem(null, "setup"), /not in the expected form/);
});

test("an install failure shows the step's hint and the last output", async () => {
  const w = world();
  w.tablet.exec = ((exec) =>
    function (cmd) {
      if (cmd.startsWith("pm install")) return { err: "Failure [INSTALL_FAILED_UPDATE_INCOMPATIBLE: signatures do not match]\n" };
      return exec.call(this, cmd);
    })(w.tablet.exec);
  const { result } = await run(w, SETUP);
  assert.equal(result.step, "install-companion");
  assert.match(result.say, /signed with a different key/);
  assert.ok(result.lines.some((l) => l.includes("INSTALL_FAILED_UPDATE_INCOMPATIBLE")));
});

test("the companion frozen: whoami fails with its hint", async () => {
  const w = world();
  w.tablet.exec = ((exec) =>
    function (cmd) {
      if (cmd.startsWith("i=0; while")) return ""; // pretend pm enable did nothing
      return exec.call(this, cmd);
    })(w.tablet.exec);
  const list = { ...UPDATE, steps: UPDATE.steps.filter((s) => s.id !== "enable-companion") };
  const { result } = await run(w, list);
  assert.equal(result.step, "whoami");
  assert.match(result.say, /not installed on the tablet, or BOOX froze it/);
});

test("signed-in is polled every 5 s for up to 5 minutes", async () => {
  const w = world({ signInAfter: Infinity });
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, true);
  assert.equal(result.signedIn, false);
  assert.ok(w.server.signedInPolls >= 60 && w.server.signedInPolls <= 62, `${w.server.signedInPolls} polls`);
});

test("checks, doneIf and captures read stdout only; hints and LBX_INFO read stderr too", async () => {
  const step = (id, cmd, o = {}) => ({
    id,
    title: id,
    action: { kind: "shell", cmd },
    doneIf: o.doneIf ?? "",
    check: { cmd: "", expect: "line", value: "LBX_OK" },
    wait: null,
    capture: "",
    hints: o.hints ?? [],
  });
  const adb = {
    async shell(cmd) {
      if (cmd === "a") return { stdout: "LBX_OK\r\n", stderr: "LBX_INFO from stderr\n", exitCode: 1 };
      return { stdout: "", stderr: "LBX_OK\nboom DONE\n", exitCode: 0 };
    },
  };
  const server = new Server(ALL_STEPS);
  const events = [];
  const list = {
    version: 1,
    mode: "update",
    steps: [step("check", "a"), step("grant", "b", { doneIf: "DONE", hints: [{ contains: "boom", say: "It went boom." }] })],
  };
  const result = await runSteps(list, adb, server, (e) => events.push(e), { sleep: async () => {}, now: () => 0 });
  assert.ok(events.some((e) => e.type === "info" && e.text === "from stderr"));
  assert.equal(result.ok, false, "LBX_OK and the doneIf text on stderr do not pass");
  assert.equal(result.step, "grant");
  assert.equal(result.say, "It went boom.");
});

test("a failed reboot report is only a warning: the tablet has restarted already", async () => {
  const w = world();
  w.server.refuse = (b) => (b.step === "reboot" ? 401 : undefined);
  const { result, events } = await run(w, SETUP);
  assert.equal(result.ok, true, JSON.stringify(result));
  assert.equal(result.signedIn, true);
  assert.ok(events.some((e) => e.type === "warn" && /restart/.test(e.text)));
});

// ---- fix round 1 ------------------------------------------------------------------------------------

test("an adb error while the tablet is still there fails the step with its text, not as a disconnect", async () => {
  const w = world();
  const adb = w.tablet.adb();
  const install = adb.install;
  adb.install = async () => {
    throw new Error("adb could not copy the APK");
  };
  const events = [];
  const result = await runSteps(SETUP, adb, w.server, (e) => events.push(e), { sleep: async () => {}, now: () => 0 });
  assert.equal(result.ok, false);
  assert.equal(result.disconnected, false);
  assert.equal(result.step, "install-companion");
  assert.match(result.message, /adb could not copy the APK/);
  assert.doesNotMatch(result.message, /Plug the tablet in again/);
  assert.deepEqual(reportsOf(w.server).slice(-1), ["install-companion:false"]);
  assert.ok(install);
});

test("a programming error in the adapter is not swallowed", async () => {
  const w = world();
  const adb = w.tablet.adb();
  adb.shell = async () => {
    throw new TypeError("x is not a function");
  };
  await assert.rejects(runSteps(SETUP, adb, w.server, () => {}, { sleep: async () => {}, now: () => 0 }), TypeError);
});

test("after finish only a real disconnect is success", async () => {
  const w = world();
  const adb = w.tablet.adb();
  const shell = adb.shell;
  adb.shell = async (cmd) => {
    if (cmd === "svc power reboot") throw new Error("shell stream broke");
    return shell(cmd);
  };
  const result = await runSteps(UPDATE, adb, w.server, () => {}, { sleep: async () => {}, now: () => 0 });
  assert.equal(result.ok, false);
  assert.equal(result.step, "reboot");
  assert.match(result.message, /shell stream broke/);
});

test("an installation id that is not a UUID fails whoami", async () => {
  const w = world({ installationId: "6F1C-not-a-uuid" });
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, false);
  assert.equal(result.step, "whoami");
  assert.ok(w.server.reports.every((r) => !r.installationId));
});

test("a report answer other than 204 is a failed report (a proxy answering 200, say)", async () => {
  const w = world();
  w.server.answer = (b) => (b.step === "grant" ? 200 : undefined);
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, false);
  assert.equal(result.step, "grant");
  assert.ok(!w.tablet.log.some((c) => c.includes("--method provision")));
});

test("Undo is gone: the runner refuses the old step kinds", async () => {
  for (const kind of ["restore", "guard"]) {
    const w = world();
    const list = { ...UPDATE, steps: [{ ...UPDATE.steps[0], action: { kind } }] };
    const { result } = await run(w, list);
    assert.equal(result.ok, false);
    assert.match(result.message, /unknown kind of step/);
    assert.deepEqual(w.tablet.log, []);
  }
});

test("a provider method or app outside the known sets stops the run before the tablet sees it", async () => {
  for (const change of [
    (s) => (s.id === "whoami" ? { ...s, action: { ...s.action, method: "whoami;reboot" } } : s),
    (s) => (s.id === "install-companion" ? { ...s, action: { ...s.action, app: "../evil" } } : s),
    // No app but the companion is installed any more.
    (s) => (s.id === "install-companion" ? { ...s, action: { ...s.action, app: "rethinkdns" } } : s),
  ]) {
    const w = world();
    const { result } = await run(w, { ...SETUP, steps: SETUP.steps.map(change) });
    assert.equal(result.ok, false);
    assert.ok(!w.tablet.log.some((c) => c.includes(";reboot") || c.includes("evil") || c.includes("rethinkdns")));
  }
});
