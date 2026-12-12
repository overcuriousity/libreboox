// The browser runner's step logic (assets/setup-runner.mjs) against a fake tablet and a fake
// libreboox. The step lists and undo commands are the server's own (fixtures written by
// `LIBREBOOX_BLESS=1 cargo test -p libreboox --test setup_runner`). Run `node --test` in the repository root.

import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { execFileSync } from "node:child_process";

import {
  TABLET_PATTERN,
  recordOf,
  capture,
  decodeBase64Url,
  parseTabletCopy,
  providerCommand,
  quoteExtra,
  restorePlan,
  runSteps,
  stripCr,
  undoFor,
} from "../../assets/setup-runner.mjs";
import { COMPANION, Server, Tablet } from "./fake-tablet.mjs";

const fixture = (name) => JSON.parse(readFileSync(new URL(`./fixtures/${name}`, import.meta.url), "utf8"));
const SETUP = fixture("steps-setup.json");
const UPDATE = fixture("steps-update.json");
const UNDO = fixture("steps-undo.json");
const ALL_STEPS = [...SETUP.steps, ...UNDO.steps];
const ID = "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";
const OTHER = "00000000-1111-4222-8333-444444444444";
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

const reportsOf = (server) => server.reports.map((r) => `${r.step}:${"ok" in r ? r.ok : "before"}`);
const record = (server, id = ID) => JSON.parse(readRecord(server, id));
const readRecord = (server, id) => server.canonical(server.records.get(id));
const before = (rec) => Object.fromEntries(rec.entries.map((e) => [e.key, e.before]));
const tabletRecord = (tablet) => JSON.parse(tablet.record);
const STOCK = {
  "pkg:com.onyx.igetshop": "0",
  "pkg:com.onyx.appmarket": "0",
};
/** What an earlier version's RethinkDNS steps recorded on a stock tablet (still undone today). */
const OLD_RETHINK = {
  "appop:com.celzero.bravedns:ACTIVATE_VPN": "default",
  "setting:secure:always_on_vpn_app": "absent",
  "setting:secure:always_on_vpn_lockdown": "absent",
  "setting:global:private_dns_mode": "null",
};

function stockState(t) {
  return {
    igetshop: t.pkg("com.onyx.igetshop"),
    appmarket: t.pkg("com.onyx.appmarket"),
    vpnop: t.appops.get("com.celzero.bravedns:ACTIVATE_VPN"),
    vpnapp: t.setting("secure", "always_on_vpn_app"),
    lockdown: t.setting("secure", "always_on_vpn_lockdown"),
    dns: t.setting("global", "private_dns_mode"),
  };
}
const STOCK_STATE = { igetshop: "0", appmarket: "0", vpnop: "default", vpnapp: undefined, lockdown: undefined, dns: null };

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
  assert.equal(quoteExtra("record", "s", `{"a":1,'q'}`), String.raw`'record:s:{"a"\:1,'\''q'\''}'`);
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
  const out = execFileSync("sh", ["-c", `printf '%s' ${quoteExtra("record", "s", value)}`], { encoding: "utf8" });
  assert.equal(out, `record:s:${value.replaceAll(":", "\\:")}`);
});

test("undo commands are exactly the server's, and out-of-grammar entries are refused", () => {
  const cases = fixture("undo.json");
  assert.ok(cases.length > 30);
  for (const c of cases) assert.equal(undoFor(c.key, c.before), c.cmd, `${c.key} = ${c.before}`);
});

test("base64url without padding decodes; anything else is refused", () => {
  const text = '{"version":1,"x":"é"}';
  const enc = Buffer.from(text).toString("base64url");
  assert.equal(decodeBase64Url(enc), text);
  assert.equal(decodeBase64Url(`${enc}=`), null, "padding is not base64url-without-padding");
  assert.equal(decodeBase64Url("ab+/"), null);
  assert.equal(decodeBase64Url("a"), null);
  assert.equal(decodeBase64Url(Buffer.from([0xff, 0xfe]).toString("base64url")), null, "not UTF-8");
});

function copyOf(o = {}) {
  return JSON.stringify({
    version: 1,
    installationId: o.id ?? ID,
    companion: "0.1.0 (1)",
    createdAt: 1800000000,
    updatedAt: 1800000100,
    entries: o.entries ?? [{ key: "pkg:com.onyx.igetshop", before: "0" }],
    steps: [{ id: "provision", ok: true, at: 1800000050 }],
  });
}

test("the tablet's copy is accepted only in canonical form, for this tablet, without duplicates or newlines", () => {
  const good = copyOf();
  assert.ok(new RegExp(`^(?:${TABLET_PATTERN})$`).test(good));
  assert.ok(parseTabletCopy(good, ID).record);
  assert.match(parseTabletCopy(copyOf({ id: OTHER }), ID).error, /another tablet/);
  assert.match(parseTabletCopy(good.replace(",", ", "), ID).error, /canonical/);
  assert.match(parseTabletCopy(`${good}\n`, ID).error, /line break/);
  assert.match(parseTabletCopy(good.replace('"before":"0"', '"before":"0\n"'), ID).error, /line break/);
  assert.match(parseTabletCopy(good.replace("pkg:com.onyx.igetshop", "pkg:x;reboot"), ID).error, /canonical/);
  assert.match(parseTabletCopy(good.replace('"version":1', '"version":2'), ID).error, /canonical/);
  assert.match(parseTabletCopy(`${good}{}`, ID).error, /canonical/);
  const dup = copyOf({
    entries: [
      { key: "pkg:a", before: "0" },
      { key: "pkg:a", before: "1" },
    ],
  });
  assert.match(parseTabletCopy(dup, ID).error, /duplicate/);
  // In the pattern but outside a key's grammar: accepted here, refused by the restore plan.
  const odd = copyOf({ entries: [{ key: "pkg:com.onyx.igetshop", before: "9" }] });
  assert.ok(parseTabletCopy(odd, ID).record);
  assert.deepEqual(restorePlan(null, parseTabletCopy(odd, ID).record), { refused: "bad", key: "pkg:com.onyx.igetshop" });
});

test("restore plan: libreboox's order, then tablet-only keys sorted, tablet wins", () => {
  const server = { entries: [{ key: "pkg:b", before: "0" }, { key: "pkg:a", before: "1" }] };
  const tablet = {
    entries: [
      { key: "setting:global:z", before: "null" },
      { key: "pkg:a", before: "0" },
      { key: "appop:p:OP", before: "allow" },
    ],
  };
  assert.deepEqual(restorePlan(server, tablet).entries, [
    { key: "pkg:b", before: "0" },
    { key: "pkg:a", before: "0" },
    { key: "appop:p:OP", before: "allow" },
    { key: "setting:global:z", before: "null" },
  ]);
  assert.deepEqual(restorePlan(null, null), { refused: "nothing" });
  assert.deepEqual(restorePlan({ entries: [{ key: "pkg:x", before: "zz" }, { key: "pkg:y", before: "0" }] }, null), {
    refused: "bad",
    key: "pkg:x",
  });
});

// ---- whole runs ---------------------------------------------------------------------------------

const SETUP_IDS = SETUP.steps.map((s) => s.id);

test("setup runs every step in order, records before acting, finishes last and waits for the sign-in", async () => {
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

  // Reports: one ok per step; a before report first for every recording step.
  const expected = [];
  for (const s of SETUP.steps) {
    if (s.record.length) expected.push(`${s.id}:before`);
    expected.push(`${s.id}:true`);
  }
  assert.deepEqual(reportsOf(w.server), expected);
  assert.equal(w.server.reports[0].installationId, undefined, "the id is not known before whoami");
  assert.ok(w.server.reports.slice(SETUP_IDS.indexOf("whoami")).every((r) => r.installationId === ID));
  // Record before act: after each before report, record-put, then the step's action.
  const log = w.tablet.log;
  for (const s of SETUP.steps.filter((x) => x.record.length)) {
    const put = log.findIndex((c, i) => c.includes("--method record-put") && log[i - 1] === s.record.at(-1).probe);
    assert.ok(put > 0, `record-put right after ${s.id}'s probes`);
    assert.equal(log[put + 1], s.action.cmd, `${s.id} acts right after the record-put`);
  }
  assert.deepEqual(before(record(w.server)), STOCK);
  assert.deepEqual(tabletRecord(w.tablet).entries, record(w.server).entries, "the tablet keeps libreboox's entries");
  assert.match(w.tablet.record, new RegExp(`^(?:${TABLET_PATTERN})$`), "in canonical form");

  // The enrollment code reached the companion through the provider only; finish was the last call.
  assert.deepEqual(w.tablet.provisioned, [{ url: ORIGIN, code: "CODE0001" }]);
  const calls = log.filter((c) => c.startsWith("content call"));
  assert.ok(calls.at(-1).endsWith("--method finish"));
  assert.equal(log.at(-1), "svc power reboot");
  assert.equal(w.tablet.finishArmed, true);
  assert.equal(w.tablet.pkg(COMPANION), "1");
  // No VPN, DNS or other app: the owner blocks BOOX hosts with a firewall or DNS blocker of their choice.
  assert.deepEqual(stockState(w.tablet), { ...STOCK_STATE, igetshop: "3", appmarket: "3" });
  assert.ok(!log.some((c) => /bravedns|vpn|private_dns/.test(c)), log.join("\n"));
  assert.ok(!SETUP.steps.some((s) => s.action.kind === "install" && s.action.app !== "companion"));
});

test("CRLF output from the tablet works the same", async () => {
  const w = world({ crlf: true });
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, true, JSON.stringify(result));
  assert.deepEqual(before(record(w.server)), STOCK);
  assert.equal(record(w.server).installationId, ID);
});

test("cable pulled at step 7, run again: completes, keeps the first before values, Undo restores stock", async () => {
  const w = world();
  const check = SETUP.steps.find((s) => s.id === "disable-com.onyx.igetshop").check.cmd;
  w.tablet.pullAfter = (cmd) => cmd === check; // the shop is disabled, then the cable goes
  const first = await run(w, SETUP);
  assert.equal(first.result.ok, false);
  assert.equal(first.result.disconnected, true);
  assert.match(first.result.message, /Plug the tablet in again and press Set up/);
  assert.equal(first.result.step, "disable-com.onyx.igetshop");
  const reported = w.server.reports.length;
  assert.equal(w.server.reports.at(-1).step, "disable-com.onyx.igetshop", "the record is as reported so far");
  assert.ok(!("ok" in w.server.reports.at(-1)), "no result reported for the interrupted step");
  assert.deepEqual(before(record(w.server)), { "pkg:com.onyx.igetshop": "0" });
  assert.deepEqual(before(tabletRecord(w.tablet)), { "pkg:com.onyx.igetshop": "0" });
  assert.equal(w.tablet.pkg("com.onyx.igetshop"), "3");

  w.tablet.pullAfter = null;
  const second = await run(w, SETUP);
  assert.equal(second.result.ok, true, JSON.stringify(second.result));
  assert.ok(w.server.reports.length > reported);
  const again = w.server.reports.find((r, i) => i >= reported && r.step === "disable-com.onyx.igetshop" && r.before);
  assert.deepEqual(again.before, { "pkg:com.onyx.igetshop": "3" }, "the second run probes the half-set state");
  assert.deepEqual(before(record(w.server)), STOCK, "but the record keeps the original values");
  assert.deepEqual(before(tabletRecord(w.tablet)), STOCK);
  assert.equal(w.tablet.provisioned.length, 1, "provision is done already (connected-already)");

  const undo = await run(w, UNDO, { again: "Undo" });
  assert.equal(undo.result.ok, true, JSON.stringify(undo.result));
  assert.deepEqual(stockState(w.tablet), STOCK_STATE);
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

test("update never creates a record and runs no record step", async () => {
  const w = world();
  const { result } = await run(w, UPDATE);
  assert.equal(result.ok, true);
  assert.equal(w.server.records.size, 0);
  assert.equal(w.tablet.record, null);
});

test("libreboox unreachable for a before report: setup stops before changing anything", async () => {
  const w = world();
  const origReport = w.server.report.bind(w.server);
  w.server.report = async (b) => (b.before ? { status: 0, text: "" } : origReport(b));
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, false);
  assert.equal(result.step, "disable-com.onyx.igetshop");
  assert.equal(result.usbDebuggingOn, true);
  assert.match(result.message, /libreboox cannot be reached/);
  assert.equal(w.tablet.pkg("com.onyx.igetshop"), "0", "nothing changed");
  assert.ok(!w.tablet.log.some((c) => c.includes("pm disable-user")));
});

test("libreboox refusing a probed value (400): the step fails, nothing changes", async () => {
  const w = world();
  w.tablet.pkgs.set("com.onyx.igetshop", "7"); // the probe prints something outside the grammar
  w.tablet.exec = ((exec) =>
    function (cmd) {
      if (cmd.startsWith("v=$(dumpsys package com.onyx.igetshop") && cmd.includes("echo absent")) return "unknown\n";
      return exec.call(this, cmd);
    })(w.tablet.exec);
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, false);
  assert.equal(result.step, "disable-com.onyx.igetshop");
  assert.ok(!w.tablet.log.some((c) => c.includes("--method record-put")));
  assert.ok(!w.tablet.log.some((c) => c.includes("pm disable-user")));
  assert.deepEqual(reportsOf(w.server).slice(-2), ["disable-com.onyx.igetshop:before", "disable-com.onyx.igetshop:false"]);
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
  assert.match(result.say, /PowerSync still holds a connection/);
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
  assert.ok(waited >= 60_000 && waited <= 62_000, `waited ${waited} ms`);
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
  assert.match(result.say, /not installed, or BOOX froze it/);
});

test("signed-in is polled every 5 s for up to 5 minutes", async () => {
  const w = world({ signInAfter: Infinity });
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, true);
  assert.equal(result.signedIn, false);
  assert.ok(w.server.signedInPolls >= 60 && w.server.signedInPolls <= 62, `${w.server.signedInPolls} polls`);
});

// ---- Undo ----------------------------------------------------------------------------------------

async function setUp(w) {
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, true);
  w.server.reports.length = 0;
  w.tablet.log.length = 0;
}

const UNDO_KEYS = Object.keys(STOCK);

test("undo restores every recorded value in record order and clears both copies", async () => {
  const w = world();
  await setUp(w);
  const { result } = await run(w, UNDO, { again: "Undo" });
  assert.equal(result.ok, true, JSON.stringify(result));
  assert.equal(result.serverUpdated, true);
  assert.deepEqual(stockState(w.tablet), STOCK_STATE);
  const undos = w.tablet.log.filter((c) => !c.startsWith("content call") && c !== "svc power reboot");
  const rec = record(w.server);
  assert.deepEqual(rec.entries, [], "libreboox cleared the entries");
  const expected = UNDO_KEYS.map((k) => undoFor(k, STOCK[k]));
  assert.deepEqual(undos, expected);
  assert.deepEqual(reportsOf(w.server), ["whoami:true", "restore:true", "save-record:true", "finish:true", "reboot:true"]);
  assert.deepEqual(w.server.reports[1].failed, []);
  assert.deepEqual(tabletRecord(w.tablet).entries, [], "save-record put the cleared record on the tablet");
  assert.equal(result.signedIn, null);
});

/** An earlier version's setup: today's record plus its RethinkDNS keys in both copies, and the
 * tablet as those steps left it. */
async function setUpOld(w) {
  await setUp(w);
  const r = w.server.records.get(ID);
  for (const [key, b] of Object.entries(OLD_RETHINK)) r.entries.push({ key, before: b });
  w.tablet.record = w.server.canonical(r);
  w.tablet.pkgs.set("com.celzero.bravedns", "1");
  w.tablet.appops.set("com.celzero.bravedns:ACTIVATE_VPN", "allow");
  w.tablet.settings.set("secure:always_on_vpn_app", "com.celzero.bravedns");
  w.tablet.settings.set("secure:always_on_vpn_lockdown", "0");
  w.tablet.settings.set("global:private_dns_mode", "opportunistic");
}

test("undo restores the RethinkDNS keys an old record holds, online and offline", async () => {
  for (const down of [false, true]) {
    const w = world();
    await setUpOld(w);
    w.server.down = down;
    const { result } = await run(w, UNDO, { again: "Undo" });
    assert.equal(result.ok, true, JSON.stringify(result));
    assert.equal(result.serverUpdated, !down);
    assert.deepEqual(stockState(w.tablet), STOCK_STATE, `down=${down}`);
    const all = { ...STOCK, ...OLD_RETHINK };
    const undos = w.tablet.log.filter((c) => !c.startsWith("content call") && c !== "svc power reboot");
    // Online: libreboox's record order; offline: the tablet's copy alone, sorted by key.
    const keys = down ? Object.keys(all).sort() : Object.keys(all);
    assert.deepEqual(undos, keys.map((k) => undoFor(k, all[k])), `down=${down}`);
    assert.equal(w.tablet.pkg("com.celzero.bravedns"), "1", "the app itself was never recorded: it stays");
  }
});

test("undo with libreboox unreachable restores from the tablet's copy and says libreboox was not updated", async () => {
  const w = world();
  await setUp(w);
  w.server.down = true;
  const { result, events } = await run(w, UNDO, { again: "Undo" });
  assert.equal(result.ok, true, JSON.stringify(result));
  assert.equal(result.serverUpdated, false);
  assert.deepEqual(stockState(w.tablet), STOCK_STATE);
  assert.ok(events.some((e) => e.type === "warn"));
  assert.ok(w.tablet.log.some((c) => c.includes("--method record-put")), "the tablet's copy is put back");
});

test("a tampered tablet copy is ignored and libreboox's is used; the reason is said", async () => {
  for (const tamper of [
    (t) => t.replace(ID, OTHER),
    (t) => t.replace('"entries":[', '"entries": ['),
    (t) => `${t}\n`,
    (t) => t.replace('"key":"pkg:com.onyx.appmarket"', '"key":"pkg:com.onyx.igetshop"'),
    (t) => t.replace('"pkg:com.onyx.igetshop"', '"pkg:com.onyx.igetshop;reboot"'),
  ]) {
    const w = world();
    await setUp(w);
    w.tablet.record = tamper(w.tablet.record);
    const { result, events } = await run(w, UNDO, { again: "Undo" });
    assert.equal(result.ok, true, JSON.stringify(result));
    assert.ok(events.some((e) => e.type === "warn" && /tablet's copy/.test(e.text)), "says so");
    assert.deepEqual(stockState(w.tablet), STOCK_STATE);
    assert.ok(!w.tablet.log.some((c) => c.includes(";reboot") || c.includes(OTHER)));
  }
});

test("the tablet's value wins for a key in both; a tablet-only key is restored after libreboox's", async () => {
  const w = world();
  await setUp(w);
  const copy = tabletRecord(w.tablet);
  copy.entries = copy.entries.map((e) => (e.key === "pkg:com.onyx.appmarket" ? { ...e, before: "1" } : e));
  copy.entries.push({ key: "pkg:com.onyx.calculator", before: "0" });
  w.tablet.pkgs.set("com.onyx.calculator", "3");
  w.tablet.record = JSON.stringify(copy);
  const { result } = await run(w, UNDO, { again: "Undo" });
  assert.equal(result.ok, true, JSON.stringify(result));
  assert.equal(w.tablet.pkg("com.onyx.appmarket"), "1");
  assert.equal(w.tablet.pkg("com.onyx.calculator"), "0");
  const undos = w.tablet.log.filter((c) => c.startsWith("pm ") || c.startsWith("settings ") || c.startsWith("appops "));
  assert.equal(undos.at(-1), undoFor("pkg:com.onyx.calculator", "0"));
});

test("a tablet copy in the pattern but outside a key's grammar fails Restore naming the key; nothing runs", async () => {
  const w = world();
  await setUp(w);
  w.tablet.record = w.tablet.record.replace(
    '{"key":"pkg:com.onyx.appmarket","before":"0"}',
    '{"key":"pkg:com.onyx.appmarket","before":"9"}',
  );
  const { result } = await run(w, UNDO, { again: "Undo" });
  assert.equal(result.ok, false);
  assert.equal(result.step, "restore");
  assert.match(result.message, /pkg:com\.onyx\.appmarket/);
  assert.ok(!w.tablet.log.some((c) => c.startsWith("pm ") || c.startsWith("settings ") || c.startsWith("appops ")));
  assert.equal(w.tablet.pkg("com.onyx.igetshop"), "3", "nothing restored");
  assert.deepEqual(reportsOf(w.server).slice(-1), ["restore:false"]);
});

test("setup and update stop before any change when the tablet holds a record libreboox lacks", async () => {
  for (const list of [SETUP, UPDATE]) {
    const w = world();
    await setUp(w);
    const copy = w.tablet.record;
    w.server.records.clear(); // libreboox lost its record; the tablet keeps its copy
    w.tablet.pkgs.set("com.onyx.igetshop", "0");
    const { result } = await run(w, list);
    assert.equal(result.ok, false, list.mode);
    assert.equal(result.step, "record-guard");
    assert.equal(result.message, "This tablet holds a setup record libreboox doesn't have. Run Undo first, then set up again.");
    assert.equal(result.usbDebuggingOn, true);
    assert.ok(!w.tablet.log.some((c) => c.includes("pm grant") || c.includes("record-put") || c.includes("disable-user")), list.mode);
    assert.equal(w.tablet.record, copy, "the tablet's copy is untouched");
    assert.equal(w.tablet.pkg("com.onyx.igetshop"), "0");
    assert.deepEqual(reportsOf(w.server).slice(-1), ["record-guard:false"]);
  }
  // Another answer than 200 or 404 stops too, saying so; a cleared copy or none never asks.
  const w = world();
  await setUp(w);
  w.server.recordStatus = 500;
  const { result } = await run(w, SETUP);
  assert.equal(result.step, "record-guard");
  assert.match(result.message, /HTTP 500/);
  const w2 = world();
  await setUp(w2);
  const cleared = JSON.parse(w2.tablet.record);
  cleared.entries = [];
  w2.tablet.record = w2.server.canonical(cleared);
  w2.server.records.clear();
  w2.server.recordStatus = 500;
  assert.equal((await run(w2, SETUP)).result.ok, true, "a copy without entries passes without asking");
});

test("nothing to undo: no record anywhere fails before anything changes", async () => {
  const w = world();
  w.tablet.pkgs.set(COMPANION, "1");
  const { result } = await run(w, UNDO, { again: "Undo" });
  assert.equal(result.ok, false);
  assert.equal(result.step, "restore");
  assert.match(result.message, /[Nn]othing to undo/);
  assert.ok(!w.tablet.log.some((c) => !c.startsWith("content call")));
});

test("a failed undo does not stop the others; the report names it", async () => {
  const w = world();
  await setUp(w);
  w.tablet.undoFails.add("pkg:com.onyx.igetshop");
  const { result } = await run(w, UNDO, { again: "Undo" });
  assert.equal(result.ok, false);
  assert.equal(result.step, "restore");
  assert.match(result.message, /pkg:com\.onyx\.igetshop/);
  const rep = w.server.reports.find((r) => r.step === "restore");
  assert.deepEqual(rep, { installationId: ID, step: "restore", ok: false, failed: ["pkg:com.onyx.igetshop"] });
  assert.equal(w.tablet.pkg("com.onyx.appmarket"), "0", "the next entry was still restored");
  assert.deepEqual(before(record(w.server)), STOCK, "libreboox keeps the entries");
});

test("save-record without any record is skipped and said; the run goes on", async () => {
  const w = world();
  w.tablet.pkgs.set(COMPANION, "1");
  const list = { ...UNDO, steps: UNDO.steps.filter((s) => s.id !== "restore") };
  const { result, events } = await run(w, list, { again: "Undo" });
  assert.equal(result.ok, true, JSON.stringify(result));
  assert.ok(!w.tablet.log.some((c) => c.includes("record-put")));
  assert.ok(events.some((e) => e.type === "warn" && /save-record|record/.test(e.text)));
  assert.ok(w.tablet.log.some((c) => c.endsWith("--method finish")));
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
    record: [],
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

test("a report answer is a record only as {\"record\":…}", () => {
  assert.equal(recordOf('{"record":null}'), null);
  assert.equal(recordOf('{"record":{"version":1}}'), '{"version":1}');
  assert.equal(recordOf('{"error":"x"}'), undefined);
  assert.equal(recordOf(""), undefined);
  assert.equal(recordOf('{"record":{"version":1}} '), undefined);
});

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

test("a 200 answer that is not a record is a failed report", async () => {
  const w = world();
  w.server.answer = (b, text) => (b.step === "grant" ? "<html>proxy</html>" : text);
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, false);
  assert.equal(result.step, "grant");
  assert.ok(!w.tablet.log.some((c) => c.includes("--method provision")));
});

test("record-put after a before report puts that answer's record; a null record fails the step", async () => {
  const w = world();
  const seen = [];
  w.server.answer = (b, text) => {
    if (b.before) seen.push(text.slice('{"record":'.length, -1));
    return text;
  };
  const { result } = await run(w, SETUP);
  assert.equal(result.ok, true);
  const puts = w.tablet.log.filter((c) => c.includes("--method record-put"));
  assert.equal(puts.length, 3, "two before reports and save-record");
  assert.equal(puts[0], providerCommand("record-put", [{ key: "record", type: "s", value: seen[0] }]));
  assert.equal(puts[1], providerCommand("record-put", [{ key: "record", type: "s", value: seen[1] }]));

  const w2 = world();
  w2.server.answer = (b, text) => (b.before ? '{"record":null}' : text);
  const r2 = await run(w2, SETUP);
  assert.equal(r2.result.ok, false);
  assert.equal(r2.result.step, "disable-com.onyx.igetshop");
  assert.ok(!w2.tablet.log.some((c) => c.includes("--method record-put") || c.includes("pm disable-user")));
});

test("offline Undo: after the first transport failure nothing more is sent to libreboox", async () => {
  const w = world();
  await setUp(w);
  w.server.down = true;
  w.server.calls = 0;
  const { result } = await run(w, UNDO, { again: "Undo" });
  assert.equal(result.ok, true, JSON.stringify(result));
  assert.equal(result.serverUpdated, false);
  assert.equal(w.server.calls, 1, "only the whoami report was tried");
  assert.deepEqual(stockState(w.tablet), STOCK_STATE);
});

test("Undo: libreboox refusing reports (401, 5xx, not a record) only warns", async () => {
  for (const refuse of [() => 401, () => 503]) {
    const w = world();
    await setUp(w);
    w.server.refuse = refuse;
    const { result, events } = await run(w, UNDO, { again: "Undo" });
    assert.equal(result.ok, true, JSON.stringify(result));
    assert.equal(result.serverUpdated, false);
    assert.ok(events.some((e) => e.type === "warn"));
    assert.deepEqual(stockState(w.tablet), STOCK_STATE);
  }
});

test("a failed Restore keeps its own reason when its report fails too", async () => {
  const w = world();
  await setUp(w);
  w.tablet.undoFails.add("pkg:com.onyx.igetshop");
  w.server.refuse = (b) => (b.step === "restore" ? 500 : undefined);
  const { result } = await run(w, UNDO, { again: "Undo" });
  assert.equal(result.ok, false);
  assert.equal(result.step, "restore");
  assert.match(result.message, /pkg:com\.onyx\.igetshop/);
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
