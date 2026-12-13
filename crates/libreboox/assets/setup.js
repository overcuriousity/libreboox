// Set up tablet, in this browser (spec §6.4): the WebUSB side of the runner and the page states.
// The steps themselves run in setup-runner.mjs; this file connects the tablet (Tango's WebUSB adb,
// vendored in vendor/adb/), talks to libreboox with the owner's session, and shows progress.
// Every text that comes from the tablet or from libreboox is set with textContent.

import { providerCommand, runSteps } from "./setup-runner.mjs";
import {
  Adb,
  AdbDaemonTransport,
  AdbDaemonWebUsbDevice,
  AdbDaemonWebUsbDeviceManager,
  AdbWebCredentialStore,
  ReadableStream,
} from "./vendor/adb/adb.mjs";

const API = "/api/v1/setup/";
const ALLOW_MS = 60_000;
const CLOSE_MS = 2_000;
const FETCH_MS = 60_000;
const APK_MS = 900_000;

/** `p`, or a rejection after `ms`. */
function within(p, ms) {
  let timer;
  const late = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error("timed out")), ms);
  });
  return Promise.race([Promise.resolve(p), late]).finally(() => clearTimeout(timer));
}
const PANELS = ["runner-nousb", "runner-start", "runner-asking", "runner-running", "runner-done", "runner-failed"];

const root = document.getElementById("setup-runner");
if (root) init(root);

function el(id) {
  return document.getElementById(id);
}

function show(...ids) {
  for (const p of PANELS) el(p).hidden = !ids.includes(p);
}

function init(section) {
  const mode = section.dataset.mode;
  const manager = "usb" in navigator ? AdbDaemonWebUsbDeviceManager.BROWSER : undefined;
  if (!manager) {
    show("runner-nousb");
    const cli = el("setup-cli");
    if (cli) cli.open = true;
    // Its tips are for the browser route.
    const help = el("setup-help");
    if (help) help.hidden = true;
    return;
  }
  show("runner-start");
  const go = el("runner-go");
  const label = go.textContent.trim();
  let busy = false;
  go.addEventListener("click", async () => {
    if (busy) return;
    busy = true;
    go.disabled = true;
    try {
      await start(manager, mode, label);
    } catch (e) {
      failed({ title: "The setup in this browser stopped.", say: message(e), usb: true });
    } finally {
      busy = false;
      go.disabled = false;
    }
  });
}

function status(text) {
  el("runner-status").textContent = text;
}

function message(e) {
  return String(e?.message ?? e);
}

/** Connects, asks the tablet, fetches the list and runs it. */
async function start(manager, mode, label) {
  show("runner-start");
  status("Choose the tablet in the browser's list.");
  let device;
  try {
    device = await manager.requestDevice();
  } catch (e) {
    return failed({ title: "The browser could not list USB devices.", say: message(e) });
  }
  if (!device) {
    return status(
      "No tablet chosen. If it was not in the list, USB debugging is off or the cable only charges.",
    );
  }
  let connection;
  try {
    connection = await device.connect();
  } catch (e) {
    return failed(blocker(e));
  }
  show("runner-asking");
  let adb;
  try {
    const credentialStore = new AdbWebCredentialStore("libreboox");
    const transport = await within(
      AdbDaemonTransport.authenticate({ serial: device.serial, connection, credentialStore }),
      ALLOW_MS,
    );
    adb = new Adb(transport);
  } catch {
    await within(device.raw.close(), CLOSE_MS).catch(() => {});
    return failed({
      title: "The tablet did not answer 'Allow USB debugging?'.",
      say: `Unlock it, tap Allow (tick 'Always allow'), then press ${label} again.`,
    });
  }
  try {
    const list = await steps(mode);
    if (list.error) return failed({ title: "libreboox did not hand out the steps.", say: list.error });
    show("runner-running");
    el("runner-log").replaceChildren();
    const result = await runSteps(list, tablet(adb), server(), progress, { again: label });
    finished(result, mode);
  } finally {
    // After the restart the device is gone; do not wait for it.
    await within(adb.close(), CLOSE_MS).catch(() => {});
  }
}

/** The plain-words reason a tablet could not be opened. */
function blocker(e) {
  const name = e?.name ?? "";
  const text = message(e);
  if (e instanceof AdbDaemonWebUsbDevice.DeviceBusyError) {
    return {
      title: "Close other programs using the tablet.",
      say: "An adb server on this computer holds the tablet. On the computer run adb kill-server, then press the button again.",
    };
  }
  if (name === "SecurityError" || /access denied/i.test(text)) {
    return {
      title: "The browser may not open the tablet.",
      say: "On Linux, add the udev rule from the libreboox guide (or your distribution's android-udev-rules), then unplug and plug the tablet in again.",
    };
  }
  return { title: "The tablet could not be opened.", say: `Unplug it, plug it in again and retry. (${text})` };
}

function progress(e) {
  const log = el("runner-log");
  const line = (text) => {
    const li = document.createElement("li");
    li.textContent = text;
    log.append(li);
    return li;
  };
  switch (e.type) {
    case "step": {
      el("runner-step").textContent = `Step ${e.index} of ${e.total}: ${e.title}`;
      const bar = el("runner-progress");
      bar.max = e.total;
      bar.value = e.index - 1;
      line(e.title).dataset.step = e.id;
      break;
    }
    case "passed":
    case "skipped": {
      const li = [...log.querySelectorAll("li")].reverse().find((x) => x.dataset.step === e.id);
      if (li) li.textContent = `${li.textContent}: ${e.type === "passed" ? "done" : "skipped"}`;
      break;
    }
    case "info":
      line(e.text);
      break;
    case "warn":
      line(`Note: ${e.text}`);
      break;
    case "signin-wait":
      el("runner-progress").value = el("runner-progress").max;
      el("runner-step").textContent = "The tablet restarts. Waiting for it to sign in to libreboox (up to 5 minutes).";
      break;
    default:
      break;
  }
}

function finished(r, mode) {
  if (!r.ok) {
    return failed({
      title: r.disconnected ? r.message : `${r.title ?? "A step"} failed.`,
      say: r.disconnected ? "" : (r.say ?? r.message),
      lines: r.lines,
      usb: true,
    });
  }
  let text;
  if (mode === "setup") {
    text =
      r.signedIn === true
        ? "Done. The tablet restarted and signed in to libreboox. The companion switches USB debugging off after the restart."
        : "Done, but the tablet has not signed in to libreboox within 5 minutes. Check that it restarted and is on Wi-Fi, then open libreboox Companion on it to see why.";
  } else if (mode === "update") {
    text = "Done. The tablet restarts with the new companion, which switches USB debugging off after the restart.";
  } else {
    text = "Done. Undo restored what setup changed; the tablet restarts and the companion switches USB debugging off.";
    if (!r.serverUpdated) text += " libreboox did not answer, so its record was not updated: run Undo again once it is reachable.";
  }
  el("runner-done-text").textContent = text;
  show("runner-done");
}

function failed({ title, say = "", lines = [], usb = false }) {
  el("runner-fail-title").textContent = title;
  el("runner-fail-say").textContent = say;
  const pre = el("runner-fail-lines");
  pre.textContent = lines.join("\n");
  pre.hidden = lines.length === 0;
  el("runner-fail-usb").hidden = !usb;
  show("runner-failed", "runner-start");
  status("Not connected.");
}

// ---- the tablet: adb over WebUSB -------------------------------------------------------------------

/** The runner's `adb`: the device shell (shell protocol v2, else the plain one), push, provider calls. */
function tablet(adb) {
  let gone = false;
  const lost = adb.disconnected.then(() => {
    gone = true;
    throw new Error("The tablet disconnected.");
  });
  lost.catch(() => {});
  // A call that fails as the cable goes may reject a moment before `disconnected` settles: give it
  // up to 2 s, so isGone() tells a pulled cable from an adb error.
  const live = async (p) => {
    if (gone) throw new Error("The tablet disconnected.");
    try {
      return await Promise.race([p, lost]);
    } catch (e) {
      if (!gone) await within(lost, CLOSE_MS).catch(() => {});
      throw e;
    }
  };
  async function shell(cmd) {
    // One argument: the service string is exactly the command, as with `adb shell "$cmd"`.
    const v2 = adb.subprocess.shellProtocol;
    if (v2?.isSupported) {
      const r = await live(v2.spawnWaitText([cmd]));
      return { stdout: r.stdout, stderr: r.stderr, exitCode: r.exitCode };
    }
    const out = await live(adb.subprocess.noneProtocol.spawnWaitText([cmd]));
    return { stdout: out, stderr: "", exitCode: null };
  }
  async function install(bytes, path, cmd) {
    const sync = await live(adb.sync());
    try {
      const file = new ReadableStream({
        start(c) {
          c.enqueue(bytes);
          c.close();
        },
      });
      await live(sync.write({ filename: path, file }));
    } finally {
      await live(sync.dispose()).catch(() => {});
    }
    return shell(cmd);
  }
  return { shell, install, call: (method, extras) => shell(providerCommand(method, extras)), isGone: () => gone };
}

// ---- libreboox: the owner's session, same origin -------------------------------------------------------

async function errorOf(res) {
  try {
    const j = await res.json();
    if (typeof j?.error === "string") return j.error;
  } catch {
    // not JSON
  }
  return `libreboox answered HTTP ${res.status}.`;
}

async function steps(mode) {
  let res;
  try {
    res = await fetch(`${API}steps?mode=${encodeURIComponent(mode)}&format=json`, {
      cache: "no-store",
      signal: AbortSignal.timeout(FETCH_MS),
    });
  } catch {
    return { error: "libreboox did not answer." };
  }
  if (!res.ok) return { error: await errorOf(res) };
  return res.json();
}

function hex(buf) {
  return [...new Uint8Array(buf)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

/**
 * The runner's `server`. A rejected or timed-out fetch is a transport failure ("unreachable",
 * status 0); any answer has its status. The runner reads the report answer itself.
 */
function server() {
  const get = (path, ms = FETCH_MS) => fetch(API + path, { cache: "no-store", signal: AbortSignal.timeout(ms) });
  return {
    async report(body) {
      try {
        const res = await fetch(`${API}report`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(body),
          cache: "no-store",
          signal: AbortSignal.timeout(FETCH_MS),
        });
        return { status: res.status, text: await res.text() };
      } catch {
        return { status: 0, text: "" };
      }
    },
    async record(id) {
      // Rejects when libreboox cannot be reached, and with `status` for an answer other than 200
      // or 404; null for 404 (no record).
      const res = await get(`record/${encodeURIComponent(id)}`);
      const text = await res.text();
      if (res.status === 404) return null;
      if (res.status !== 200) throw Object.assign(new Error(`HTTP ${res.status}`), { status: res.status });
      return text;
    },
    async enrollCode() {
      const res = await fetch(`${API}enroll-code`, {
        method: "POST",
        cache: "no-store",
        signal: AbortSignal.timeout(FETCH_MS),
      });
      if (!res.ok) throw new Error(await errorOf(res));
      const j = await res.json();
      if (typeof j?.code !== "string") throw new Error("libreboox sent no code.");
      return j.code;
    },
    async apk(app) {
      const res = await get(`apk/${encodeURIComponent(app)}`, APK_MS);
      if (!res.ok) throw new Error(await errorOf(res));
      const bytes = new Uint8Array(await res.arrayBuffer());
      const want = (res.headers.get("x-libreboox-sha256") ?? "").toLowerCase();
      const have = hex(await crypto.subtle.digest("SHA-256", bytes));
      if (want !== have) throw new Error("the download does not match its SHA-256, so it was not installed.");
      return bytes;
    },
    async signedIn(id) {
      const res = await get(`signed-in/${encodeURIComponent(id)}`);
      if (!res.ok) throw new Error(await errorOf(res));
      return (await res.json())?.signedIn === true;
    },
  };
}
