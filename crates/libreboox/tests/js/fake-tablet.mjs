// A fake BOOX tablet behind the runner's `adb` interface, and a fake libreboox behind its `server`
// interface. The tablet answers the step lists' exact commands the way the Go 10.3 does (S0 spike,
// U3 report); anything it does not know is logged in `unknown` and answered with nothing.

import { providerCommand } from "../../assets/setup-runner.mjs";

export const COMPANION = "dev.overcuriousity.libreboox.companion";
const AUTHORITY = `${COMPANION}.provision`;
const CALL = `content call --uri content://${AUTHORITY} --method `;

/** What a dropped USB connection looks like to the runner. */
export class Gone extends Error {
  constructor() {
    super("The device was disconnected");
  }
}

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
    this.granted = false;
    this.journal = "restored";
    this.status = "idle";
    this.provisionOutcome = o.provisionOutcome ?? "connected";
    this.provisionRefusal = o.provisionRefusal ?? null; // "needs-unenroll, phase=x": provision refuses
    this.finishArmed = false;
    this.provisioned = [];
    this.connected = true;
    this.pull = null; // (cmd) => true drops the cable before running cmd
    this.pullAfter = null; // (cmd) => true drops the cable after running cmd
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

  exec(cmd) {
    let m;
    if (cmd.startsWith(CALL)) return this.provider(cmd.slice(CALL.length));
    if (cmd.includes("getprop ro.build.version.sdk")) return "LBX_INFO Android 15, Go103_2, firmware 4.3.1\nLBX_OK\n";
    if (cmd === "pm install -r --user 0 /data/local/tmp/libreboox-companion.apk; rm -f /data/local/tmp/libreboox-companion.apk") {
      const p = COMPANION;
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
    if ((m = /^v=\$\(dumpsys package ([\w.]+) .*case \$v in 0\|1\) pm disable-user --user 0 \1;; esac$/.exec(cmd))) {
      if (!["0", "1"].includes(this.pkg(m[1]))) return "";
      this.pkgs.set(m[1], "3");
      return `Package ${m[1]} new state: disabled-user\n`;
    }
    if ((m = /^v=\$\(dumpsys package ([\w.]+) .*case \$v in 0\|1\) ;; \*\) echo LBX_OK;; esac$/.exec(cmd)))
      return ["0", "1"].includes(this.pkg(m[1])) ? "" : "LBX_OK\n";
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
        if (this.provisionRefusal) return `Result: Bundle[{ok=false, reason=${this.provisionRefusal}}]\n`;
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
      case "finish":
        this.finishArmed = true;
        return "Result: Bundle[{ok=true}]\n";
      default:
        return "Result: Bundle[{ok=false, reason=unknown-method}]\n";
    }
  }
}

/** libreboox's side of the contract (reports, codes, APKs, signed-in), in memory. */
export class Server {
  constructor(steps, o = {}) {
    this.steps = steps; // every mode's steps, to refuse an unknown step like the server
    this.reports = [];
    this.infos = new Map(); // installation id -> {companion, finished}
    this.down = false;
    this.refuse = null; // (body) => status
    this.answer = null; // (body) => status: replace a 204 (a proxy in between, say)
    this.codes = 0;
    this.clock = o.clock ?? { t: 1_800_000_000_000 };
    this.signInAfter = o.signInAfter ?? 2; // signed-in polls until true (Infinity: never)
    this.signedInPolls = 0;
    this.companion = "0.1.0 (1)";
  }

  /** The route's answer: `{status}`; status 0 = libreboox unreachable. */
  async report(body) {
    this.reports.push(structuredClone(body));
    if (this.down) return { status: 0 };
    const status = this.refuse?.(body);
    if (status) return { status };
    if (!this.steps.some((s) => s.id === body.step) || "before" in body) return { status: 400 };
    const id = body.installationId;
    if (id) {
      const info = this.infos.get(id) ?? { companion: null, finished: null };
      if (["provision", "grant"].includes(body.step) && body.ok) info.companion = this.companion;
      if (body.step === "finish" && body.ok) info.finished = Math.floor(this.clock.t / 1000);
      this.infos.set(id, info);
    }
    return { status: this.answer?.(body) ?? 204 };
  }

  async enrollCode() {
    if (this.down) throw new Error("unreachable");
    this.codes += 1;
    return `CODE${String(this.codes).padStart(4, "0")}`;
  }

  async apk(app) {
    if (this.down) throw new Error("unreachable");
    return new Uint8Array(app === "companion" ? 1000 : 2000);
  }

  async signedIn() {
    if (this.down) throw new Error("unreachable");
    this.signedInPolls += 1;
    return this.signedInPolls > this.signInAfter;
  }
}
