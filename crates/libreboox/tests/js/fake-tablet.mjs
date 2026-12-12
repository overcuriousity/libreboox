// A fake BOOX tablet behind the runner's `adb` interface, and a fake libreboox behind its `server`
// interface. The tablet answers the step lists' exact commands the way the Go 10.3 does (S0 spike,
// U3 report); anything it does not know is logged in `unknown` and answered with nothing.

import { providerCommand, undoFor } from "../../assets/setup-runner.mjs";

export const COMPANION = "dev.overcuriousity.libreboox.companion";
export const RETHINK = "com.celzero.bravedns";
const AUTHORITY = `${COMPANION}.provision`;
const CALL = `content call --uri content://${AUTHORITY} --method `;

/** What a dropped USB connection looks like to the runner. */
export class Gone extends Error {
  constructor() {
    super("The device was disconnected");
  }
}

const b64url = (text) => Buffer.from(text, "utf8").toString("base64url");

/** Splits `--extra '<k>:<t>:<v>'` arguments the way the device shell and `content call` do. */
function extrasOf(rest) {
  const whole = /^((?: --extra '(?:[^']|'\\'')*')*)$/;
  if (!whole.test(rest)) return null;
  const out = {};
  for (const m of rest.matchAll(/ --extra '((?:[^']|'\\'')*)'/g)) {
    const arg = m[1].replaceAll("'\\''", "'");
    const [, key, type, raw] = /^([^:]*):([^:]*):(.*)$/s.exec(arg) ?? [];
    if (/(^|[^\\]):/.test(raw)) return null; // an unescaped `:`: "Binding not well formed"
    out[key] = { type, value: raw.replaceAll("\\:", ":") };
  }
  return out;
}

export class Tablet {
  constructor(o = {}) {
    this.crlf = o.crlf ?? false;
    this.installationId = o.installationId ?? "3f2b8c1e-0d4a-4b6e-9a57-1c2d3e4f5a6b";
    this.pkgs = new Map([
      ["com.onyx.igetshop", "0"],
      ["com.onyx.appmarket", "0"],
    ]);
    // absent: undefined (no row); null: a row whose value is NULL.
    this.settings = new Map([["global:private_dns_mode", null]]);
    this.appops = new Map([[`${RETHINK}:ACTIVATE_VPN`, "default"]]);
    this.granted = false;
    this.journal = "restored";
    this.status = "idle";
    this.provisionOutcome = o.provisionOutcome ?? "connected";
    this.record = null; // the companion's stored copy (exact text)
    this.finishArmed = false;
    this.provisioned = [];
    this.connected = true;
    this.pull = null; // (cmd) => true drops the cable before running cmd
    this.pullAfter = null; // (cmd) => true drops the cable after running cmd
    this.undoFails = new Set(); // keys whose undo does not take
    this.log = [];
    this.unknown = [];
  }

  /** The runner's `adb` for this tablet (a fresh one per "plug in"). */
  adb() {
    this.connected = true;
    const t = this;
    return {
      async shell(cmd) {
        return t.run(cmd);
      },
      async install(bytes, path, cmd) {
        t.check(`push ${path}`);
        t.log.push(`push ${path} ${bytes.length}`);
        return t.run(cmd);
      },
      async call(method, extras) {
        return t.run(providerCommand(method, extras));
      },
      isGone() {
        return !t.connected;
      },
    };
  }

  check(cmd) {
    if (!this.connected) throw new Gone();
    if (this.pull?.(cmd)) {
      this.connected = false;
      throw new Gone();
    }
  }

  run(cmd) {
    this.check(cmd);
    this.log.push(cmd);
    const out = this.exec(cmd);
    if (this.pullAfter?.(cmd)) {
      this.connected = false;
      throw new Gone();
    }
    // Errors go to stderr, like Android's tools (`{ err }`); everything else to stdout.
    const [stdout, stderr] = typeof out === "string" ? [out, ""] : ["", out.err];
    const nl = (x) => (this.crlf ? x.replaceAll("\n", "\r\n") : x);
    return { stdout: nl(stdout), stderr: nl(stderr), exitCode: 0 };
  }

  pkg(p) {
    return this.pkgs.get(p) ?? "absent";
  }

  setting(t, n) {
    return this.settings.get(`${t}:${n}`);
  }

  get(t, n) {
    const v = this.setting(t, n);
    return v === undefined || v === null ? "null" : v;
  }

  exec(cmd) {
    let m;
    if (cmd.startsWith(CALL)) return this.provider(cmd.slice(CALL.length));
    if (cmd.includes("getprop ro.build.version.sdk")) return "LBX_INFO Android 15, Go103_2, firmware 4.3.1\nLBX_OK\n";
    if ((m = /^pm install -r --user 0 \/data\/local\/tmp\/libreboox-(\w+)\.apk; rm -f \/data\/local\/tmp\/libreboox-\1\.apk$/.exec(cmd))) {
      const p = m[1] === "companion" ? COMPANION : RETHINK;
      if (!this.pkgs.has(p)) this.pkgs.set(p, "3"); // BOOX freezes a fresh install
      return "Performing Streamed Install\nSuccess\n";
    }
    if ((m = /^i=0; while .*; pm enable --user 0 ([\w.]+)$/.exec(cmd))) {
      if (!this.pkgs.has(m[1])) return "";
      this.pkgs.set(m[1], "1");
      return `Package ${m[1]} new state: enabled\n`;
    }
    if ((m = /^sleep 3; v=\$\(dumpsys package ([\w.]+) .*case \$v in 0\|1\) echo LBX_OK;; esac$/.exec(cmd)))
      return ["0", "1"].includes(this.pkg(m[1])) ? "LBX_OK\n" : "";
    if (cmd.startsWith(`pm grant --user 0 ${COMPANION} android.permission.WRITE_SECURE_SETTINGS;`)) {
      this.granted = this.pkgs.has(COMPANION);
      return "";
    }
    if (cmd.startsWith(`dumpsys package ${COMPANION} | grep -q 'android.permission.WRITE_SECURE_SETTINGS: granted=true'`))
      return this.granted ? "LBX_OK\n" : "";
    if ((m = /^pm (default-state|enable) --user 0 ([\w.]+) >\/dev\/null; .*case \$v in ([01])\) echo LBX_OK;; esac$/.exec(cmd))) {
      const key = `pkg:${m[2]}`;
      if (!this.undoFails.has(key) && this.pkgs.has(m[2])) this.pkgs.set(m[2], m[1] === "enable" ? "1" : "0");
      return this.pkg(m[2]) === m[3] ? "LBX_OK\n" : "";
    }
    if ((m = /^v=\$\(dumpsys package ([\w.]+) .*case \$v in \[0-4\]\) echo \$v;; \*\) echo absent;; esac$/.exec(cmd)))
      return `${this.pkg(m[1])}\n`;
    if ((m = /^v=\$\(dumpsys package ([\w.]+) .*case \$v in 0\|1\) pm disable-user --user 0 \1;; esac$/.exec(cmd))) {
      if (!["0", "1"].includes(this.pkg(m[1]))) return "";
      this.pkgs.set(m[1], "3");
      return `Package ${m[1]} new state: disabled-user\n`;
    }
    if ((m = /^v=\$\(dumpsys package ([\w.]+) .*case \$v in 0\|1\) ;; \*\) echo LBX_OK;; esac$/.exec(cmd)))
      return ["0", "1"].includes(this.pkg(m[1])) ? "" : "LBX_OK\n";
    if ((m = /^o=\$\(appops get ([\w.]+) (\w+)\); case \$o in /.exec(cmd))) return `${this.appops.get(`${m[1]}:${m[2]}`) ?? "default"}\n`;
    if ((m = /^appops set ([\w.]+) (\w+) (\w+)(; o=.*)?$/.exec(cmd))) {
      const key = `${m[1]}:${m[2]}`;
      if (!(m[4] && this.undoFails.has(`appop:${key}`))) this.appops.set(key, m[3]);
      return m[4] && this.appops.get(key) === m[3] ? "LBX_OK\n" : "";
    }
    if (cmd === `appops get ${RETHINK} ACTIVATE_VPN | grep -q 'ACTIVATE_VPN: allow' && echo LBX_OK`)
      return this.appops.get(`${RETHINK}:ACTIVATE_VPN`) === "allow" ? "LBX_OK\n" : "";
    if ((m = /^o=\$\(content query --uri content:\/\/settings\/(\w+)\/(\w+)\); /.exec(cmd))) {
      const v = this.setting(m[1], m[2]);
      return v === undefined ? "absent\n" : v === null ? "null\n" : `=${v}\n`;
    }
    if (cmd === `settings put secure always_on_vpn_app ${RETHINK}; settings put secure always_on_vpn_lockdown 0`) {
      this.settings.set("secure:always_on_vpn_app", RETHINK);
      this.settings.set("secure:always_on_vpn_lockdown", "0");
      return "";
    }
    if (cmd === "settings put global private_dns_mode opportunistic") {
      this.settings.set("global:private_dns_mode", "opportunistic");
      return "";
    }
    if (cmd.startsWith("case x$(settings get secure always_on_vpn_app):"))
      return `${this.get("secure", "always_on_vpn_app")}:${this.get("secure", "always_on_vpn_lockdown")}` === `${RETHINK}:0` ? "LBX_OK\n" : "";
    if (cmd.startsWith("case x$(settings get global private_dns_mode) in xopportunistic)"))
      return this.get("global", "private_dns_mode") === "opportunistic" ? "LBX_OK\n" : "";
    if ((m = /^settings (delete|put) (\w+) (\w+)(?: (\S+))? >\/dev\/null; case (x?)\$\(settings get \2 \3\) in x?(\S*)\) echo LBX_OK;; esac$/.exec(cmd))) {
      const [, op, t, n, val, , expect] = m;
      if (!this.undoFails.has(`setting:${t}:${n}`)) {
        if (op === "delete") this.settings.delete(`${t}:${n}`);
        else this.settings.set(`${t}:${n}`, val === "null" ? null : val === "''" ? "" : val);
      }
      return this.get(t, n) === expect ? "LBX_OK\n" : "";
    }
    if (cmd === "echo LBX_OK") return "LBX_OK\n";
    if (cmd === "svc power reboot") {
      this.rebooted = true;
      this.connected = false;
      throw new Gone();
    }
    this.unknown.push(cmd);
    return "";
  }

  provider(rest) {
    const [method, ...more] = rest.split(" ");
    const extras = extrasOf(more.length ? ` ${more.join(" ")}` : "");
    if (extras === null) return { err: "[ERROR] Binding not well formed\n" };
    if (["absent", "3"].includes(this.pkg(COMPANION)))
      return { err: `Error while accessing provider:${AUTHORITY}\njava.lang.IllegalStateException: Could not find provider: ${AUTHORITY}\n` };
    if (method !== "finish") this.finishArmed = false;
    switch (method) {
      case "whoami":
        return `Result: Bundle[{installationId=${this.installationId}, ok=true}]\n`;
      case "provision":
        if (this.journal !== "restored") return `Result: Bundle[{ok=false, reason=connected-already, phase=${this.journal}}]\n`;
        if (!extras.code?.value) return "Result: Bundle[{ok=false, reason=missing-code}]\n";
        this.provisioned.push({ url: extras.url?.value, code: extras.code.value });
        this.status = "running";
        return "Result: Bundle[{ok=started}]\n";
      case "status":
        if (this.status === "running") {
          this.status = this.provisionOutcome;
          if (this.status === "connected") this.journal = "active";
          return "Result: Bundle[{ok=true, state=running}]\n";
        }
        return `Result: Bundle[{ok=true, state=${this.status}}]\n`;
      case "record-put": {
        const text = extras.record?.value;
        try {
          if (typeof JSON.parse(text) !== "object") throw new Error();
        } catch {
          return "Result: Bundle[{ok=false, reason=bad-record}]\n";
        }
        this.record = text;
        return "Result: Bundle[{ok=true}]\n";
      }
      case "record-get":
        if (this.record === null) return "Result: Bundle[{ok=false, reason=no-record}]\n";
        return `Result: Bundle[{ok=true, record=${b64url(this.record).replace(/=+$/, "")}}]\n`;
      case "finish":
        this.finishArmed = true;
        return "Result: Bundle[{ok=true}]\n";
      default:
        return "Result: Bundle[{ok=false, reason=unknown-method}]\n";
    }
  }
}

/** libreboox's side of the contract (reports, records, codes, APKs, signed-in), in memory. */
export class Server {
  constructor(steps, o = {}) {
    this.steps = steps; // every mode's steps, to validate before keys like the server
    this.records = new Map();
    this.reports = [];
    this.down = false;
    this.refuse = null; // (body) => status
    this.codes = 0;
    this.clock = o.clock ?? { t: 1_800_000_000_000 };
    this.signInAfter = o.signInAfter ?? 2; // signed-in polls until true (Infinity: never)
    this.signedInPolls = 0;
    this.companion = "0.1.0 (1)";
    this.calls = 0; // every request, to see that offline Undo stops asking
    this.answer = null; // (body, text) => text: rewrite a 200 answer
    this.recordStatus = null; // a status other than 200/404 for GET record
  }

  canonical(r) {
    return JSON.stringify({
      version: 1,
      installationId: r.installationId,
      companion: r.companion,
      createdAt: r.createdAt,
      updatedAt: r.updatedAt,
      entries: r.entries.map((e) => ({ key: e.key, before: e.before })),
      steps: r.steps.map((s) => ({ id: s.id, ok: s.ok, at: s.at })),
    });
  }

  /** The route's answer: `{status, text}`; status 0 = libreboox unreachable. */
  async report(body) {
    this.calls += 1;
    this.reports.push(structuredClone(body));
    if (this.down) return { status: 0, text: "" };
    const status = this.refuse?.(body);
    if (status) return { status, text: '{"error":"refused"}' };
    const r = this.apply(body);
    if (r.status !== 200) return { status: r.status, text: '{"error":"bad report"}' };
    const text = `{"record":${r.record ?? "null"}}`;
    return { status: 200, text: this.answer ? this.answer(body, text) : text };
  }

  apply(body) {
    const step = this.steps.find((s) => s.id === body.step);
    if (!step) return { status: 400, record: null };
    for (const [k, v] of Object.entries(body.before ?? {})) {
      if (!step.record.some((r) => r.key === k) || undoFor(k, v) === null) return { status: 400, record: null };
    }
    const id = body.installationId;
    if (!id) return { status: 200, record: null };
    const now = Math.floor(this.clock.t / 1000);
    let r = this.records.get(id);
    const before = Object.entries(body.before ?? {});
    if (!r && (before.length || (body.step === "provision" && body.ok === true))) {
      r = { installationId: id, companion: null, createdAt: now, updatedAt: now, entries: [], steps: [] };
      this.records.set(id, r);
    }
    if (!r) return { status: 200, record: null };
    for (const [key, value] of before) if (!r.entries.some((e) => e.key === key)) r.entries.push({ key, before: value });
    if (typeof body.ok === "boolean") {
      r.steps = r.steps.filter((s) => s.id !== body.step);
      r.steps.push({ id: body.step, ok: body.ok, at: now });
      if (["provision", "grant"].includes(body.step) && body.ok) r.companion = this.companion;
      if (body.step === "restore" && body.ok) r.entries = [];
    }
    r.updatedAt = now;
    return { status: 200, record: this.canonical(r) };
  }

  /** text (200), null (404); rejects when unreachable, or with `status` for another answer. */
  async record(id) {
    this.calls += 1;
    if (this.down) throw new Error("unreachable");
    if (this.recordStatus) throw Object.assign(new Error(`HTTP ${this.recordStatus}`), { status: this.recordStatus });
    const r = this.records.get(id);
    return r ? this.canonical(r) : null;
  }

  async enrollCode() {
    this.calls += 1;
    if (this.down) throw new Error("unreachable");
    this.codes += 1;
    return `CODE${String(this.codes).padStart(4, "0")}`;
  }

  async apk(app) {
    this.calls += 1;
    if (this.down) throw new Error("unreachable");
    return new Uint8Array(app === "companion" ? 1000 : 2000);
  }

  async signedIn() {
    this.calls += 1;
    if (this.down) throw new Error("unreachable");
    this.signedInPolls += 1;
    return this.signedInPolls > this.signInAfter;
  }
}
