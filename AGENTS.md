# AGENTS.md

libreboox answers a BOOX tablet's cloud calls on the owner's own server: one owner, one or more tablets.

## Rules

This app follows the overcuriousity dev manifest **v2026.11.3**:
https://github.com/overcuriousity/overcuriousity-dev-manifest/tree/v2026.11.3/manifest

- Language: rust. Kind: web.
- Profile: everyday.
- Read the manifest files in number order before changing UI, security or ops.
- Before declaring work done, run `manifest/99-review-checklist.md` and `oc-check .`.
- Depends on `oc-kit` at tag `v2026.11.3`, wired as the manifest's `crates/demo/src/app.rs`.

## Layout

- `crates/libreboox/src/main.rs`: CLI (`serve`, `check-config`, `enroll-code`, `gateway-configure`).
- `crates/libreboox/src/gateway.rs`: Sync Gateway admin client, its legacy config file (`render_config`), the `libreboox-native-v1` check.
- `crates/libreboox/src/boox/blip.rs`: the `/replicate/_blipsync` byte tunnel to Sync Gateway's public port, with a per-tunnel grant watchdog.
- `crates/libreboox/src/boox/oss.rs`: the OSS-compatible blob store (signed PUT/GET/HEAD/DELETE, bucket listing) and `config/stss`; objects are files under `<data_dir>/blobs/`, uploads stream through `blobs/tmp/`.
- `crates/libreboox/src/app.rs`: `AppState` and the router: oc-kit auth (local passwords and passkeys; no OIDC: `config.rs` refuses `[auth.oidc]`, owner decision 2026-12-13), prefs, assets, `security::secure`.
- `crates/libreboox/src/web/mod.rs`, `src/web/account.rs`: the owner pages' shell (tabs Integrations, Devices, Requests, Status, Account; sign-in lands on Integrations) and the one account. The account is named `owner` on first start (`web::OWNER`); Account renames it and changes its password (current password required; a password change deletes every other `oc_sessions` row and `initial-owner-password`). Code that needs the account uses `web::owner`, never the name.
- `crates/libreboox/src/config.rs`: `Config`, `load`, `validate`. Kit keys at the top level, libreboox's under `[app]`.
- `crates/libreboox/src/store.rs`: the SQLite pool; kit then app migrations; the `secret` table (Nextcloud app passwords, id `nextcloud:<account id>`).
- `crates/libreboox/src/webdav.rs`: the Nextcloud WebDAV client (check, list, streamed get); PROPFIND multistatus is parsed with `roxmltree`; same-origin redirects only.
- `crates/libreboox/src/web/integrations.rs`: the Integrations page (Nextcloud accounts, template source, NTP and captive-portal values). Account state is in memory (`AppState.accounts`); a removed account's app password is deleted when its 10 s Undo window ends, and on startup any `nextcloud:` secret without an account is deleted. Owner-entered addresses render with `:` as `&#58;` (data, not links; keeps `oc-check`'s external-URL lint meaningful).
- `crates/libreboox/src/boox/templates.rs`, `templates/hub.html`, `assets/hub.js`, `assets/hub.css`: the Template Hub. Each button's `data-library` is a serde-built `LibraryBean`; `hub.js` (same origin, no other origin, no account bridge calls) passes it to `native.downloadLibrary`. The bean JSON and names are rendered with `:`, `#` and `=` as character references too (the browser decodes them before `dataset`), like owner addresses on Integrations.
- `crates/libreboox/src/boox/template_source.rs`: the hub's index (name, size, MD5, version, file). Local folder: on a hub open, a new or changed file (size, mtime) is copied once into `templates-cache/local/` while the copy is hashed (`tmp-*`, renamed to `<sha256(path)>-<md5>`); the hub advertises and the file route serves that snapshot (the file route uses the last hub open's listing), and unreferenced snapshots are pruned in `local/` only. Nextcloud: `<data_dir>/templates-cache/` holds `index.json` (name → cache file, keyed by name, listed size and etag) and files named `<sha256("<account id>\n<remote path>")>-<md5>`, never the remote name; downloads go through `tmp-*` with the MD5 computed while streaming; files over 64 MiB are skipped. Refresh: when the hub opens and the last attempt is ≥ 60 s old, one at a time; a failure keeps the last index (stale). A hub open while a refresh runs renders from the last index; with no index yet it waits for the refresh (listing 30 s total, streamed bodies 30 s idle but no total timeout). The index is published before old cache files are pruned, and nothing is pruned if `index.json` could not be written. `version` lives in the `template_version` table, cached in memory by (name, md5) so known templates cost no write.
- `crates/libreboox/migrations/` app tables, 14-digit timestamps.
- `scripts/gateway-fixture.sh`, `fixtures/gateway/`: a loopback Sync Gateway in podman for tests; `config.json` is `render_config` output (`LIBREBOOX_BLESS=1 cargo test -p libreboox fixture_config` rewrites it). Real-Gateway tests: `LIBREBOOX_TEST_GATEWAY=1 cargo test -p libreboox --test gateway_real --test blip`.
- `deploy/`: systemd units (`libreboox.service`, `sync-gateway.service`), `nginx.conf`, `sync-gateway.json.example` (`render_config` output for `config.example.toml`; `LIBREBOOX_BLESS=1 cargo test -p libreboox deploy_example` rewrites it).
- `install.sh`, `scripts/bundle.sh`: the manifest's installer and bundle script; libreboox's CLI takes `--config` after the subcommand. Every bundle carries `companion.apk` (`COMPANION_APK`, required); `install.sh` puts it at `<prefix>/share/libreboox/companion.apk` with a rename and writes `companion_apk` into the config it generates. `install.sh` always downloads its release bundle (`<app>-<version>-<target>.tar.gz`, checked against the release's `SHA256SUMS`); there is no `--archive`. `tests/bundle.rs` runs both (user mode, temporary prefix, fixture APKs, a fake `curl` on PATH serving `dist/out/`; `LICENSES` skips the slow part). `install.sh --system` also sets up Sync Gateway (`gateway()`, called after a first install, an update, and on a same-version re-run): the 3.2.2 Community package is never bundled (Couchbase's CE licence, §4/§5(d), forbids redistribution), so it is downloaded from packages.couchbase.com; `gw_sha256` pins all four packages (x86_64/aarch64, deb/rpm), and the guide's section 2 table repeats them (a test keeps them equal). Its failures only warn. `LIBREBOOX_TEST_GATEWAY_DEB=<deb>` lets `tests/bundle.rs` run the package step on the real deb (fake curl and apt-get).
- `companion.lock`, `scripts/fetch-companion.sh`: the companion release libreboox bundles (version, GitHub asset URL, SHA-256, certificate SHA-256), written by the companion repository's `scripts/release.sh`. `release.yml` refuses an empty lock (`--check`), downloads over https and checks hash, package, version and certificate (`libreboox inspect-apk`); CI only lints it (`--lint`, empty allowed). Signing stays on the owner's machine; agents never run the companion's `--publish`.
- `scripts/third-party-licenses.sh`: writes THIRD-PARTY-LICENSES (crates plus oc-kit's embedded font, icon and htmx licences); `sh scripts/third-party-licenses.sh > THIRD-PARTY-LICENSES` regenerates it.
- `scripts/check-deploy.sh`: checks the deploy files (no argument) or a running server (`https://host`).
- `crates/libreboox/assets/libreboox-setup.sh`: the command-line USB runner (POSIX sh, curl, Google's adb), served at `/setup/libreboox-setup.sh`; it follows the runner contract in `src/setup/steps.rs` and `src/setup/record.rs` and carries copies of `TABLET_PATTERN`, the undo templates, `quote_extra` and the Undo step list (a test keeps them equal). `tests/setup_script.rs` runs it against the real server with `tests/fixtures/fake-adb.sh` (a tablet emulated in a directory); `scripts/test-setup-sh.sh` adds shellcheck. `LIBREBOOX_TEST_SH=<sh>` runs the script with another shell (checked: bash + gawk, busybox sh + awk). **Open release check:** run the script's tests on macOS (BSD `grep -E` with `{n,m}` intervals over the long `TABLET_PATTERN`, BSD awk, `base64 -D`, `shasum`); not done yet.
- `crates/libreboox/assets/setup-runner.mjs`, `setup.js`, `vendor/adb/`: the browser USB runner on `/setup`. `setup.css` styles the mode tabs; `setup-runner.mjs` is the pure runner (same contract as the script; carries `TABLET_PATTERN` and the undo templates, tests keep them equal); `setup.js` is the WebUSB adapter and page states (without WebUSB the page shows the command-line route). `vendor/adb/adb.mjs` is Tango ADB (MIT) bundled by `scripts/vendor-adb.sh bundle` from pinned npm tarballs (`VENDORED.md`); `vendor-adb.sh fetch DIR` downloads those tarballs. Tests: `node --test 'crates/libreboox/tests/js/*.test.mjs'` (a fake tablet and libreboox) on fixtures that `tests/setup_runner.rs` keeps equal to the server's step lists (`LIBREBOOX_BLESS=1 cargo test -p libreboox --test setup_runner` rewrites them).
- `crates/libreboox/src/setup/` (`steps.rs` the step lists, `record.rs` the setup record and its tablet copy, `session.rs` setup sessions and codes), `src/web/setup.rs` (`/setup` and `/api/v1/setup/*`), `src/apk.rs` (APK manifest and signing-certificate reader), `src/bundled.rs` (the bundled companion: `[app] companion_apk`, inspected at start and again whenever the file changes; serving checks the open handle is the inspected file), `src/tablet_apps.rs` (app kinds for the step list; deletes `<data_dir>/apks/` left by the retired uploads) and `src/web/tablet_apps.rs` (Integrations, Tablet apps: the bundled companion, read-only; nothing is uploaded), `src/companion.rs` (companion API). Design: `docs/specs/2026-12-12-usb-setup-design.md` outside the repository; the owner's release signing steps are in `docs/guide.md` (agents never create keys).
- `docs/blocklist/`, `src/web/blocklist.rs`: the block list (one host per line, and hosts-file format), generated from the Block list column of `docs/endpoints.md`'s Hosts table by `tests/blocklist.rs` (`LIBREBOOX_BLESS=1 cargo test -p libreboox --test blocklist` rewrites both; the test fails when they drift), embedded at build time and served to anyone at `/blocklist.txt` and `/blocklist-hosts.txt`; Integrations (Tablet) links them. Owner decision 2026-12-12: libreboox ships, installs, recommends and names no VPN, DNS or firewall product; setup changes no network setting, but Undo keeps restoring the `setting:`/`appop:` keys older records hold.
- `docs/guide.md`: the deployment guide. `docs/research/`: findings the design rests on.

## Commands

- `cargo test --workspace`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo deny check`
- `oc-check .`
- `sh scripts/test-setup-sh.sh` (shellcheck and the setup script's tests; needs `shellcheck`, `curl`)
- `shellcheck install.sh scripts/*.sh fixtures/gateway/*.sh crates/libreboox/tests/fixtures/*.sh`
- `node --test 'crates/libreboox/tests/js/*.test.mjs'` (the browser runner's tests; a glob, Node 22 does not take the directory)
- `cargo run -- serve --config config.example.toml`

## Deviations

| Rule | Deviation | Why | Status |
|---|---|---|---|
| PRI-07 | Sync Gateway is an external Go/BSL process next to libreboox, reached over loopback. | Owner decision (spec §5, approach A): it speaks the tablet's replication protocol. | accepted |
| PRI-06 | No airgapped install: `install.sh` needs network access (GitHub for the release, packages.couchbase.com for Sync Gateway). libreboox itself still opens no outbound connection unless configured. | Owner decision 2026-12-13: a tablet-cloud server is online by nature; airgapped installs are out of scope. | accepted |
| OPS-06 | Releases ship a bundle per target (licences, `SHA256SUMS`) for `install.sh` to download, not an offline bundle; it is named without `-offline`. | Owner decision 2026-12-13: a tablet-cloud server is online by nature; airgapped installs are out of scope. | accepted |
| OPS-07 | The bundle holds binary, `install.sh`, units, nginx template and example config, but releases carry no vendored source archive. | Owner decision 2026-12-13: a tablet-cloud server is online by nature; airgapped installs are out of scope. | accepted |
| OPS-09 | `install.sh` has no `--archive FILE` mode; it always downloads and verifies its release bundle (never calls sudo). | Owner decision 2026-12-13: a tablet-cloud server is online by nature; airgapped installs are out of scope. | accepted |
| OPS-15 | No `AIRGAP.md`: install, update, rollback and the installer's variables are in `docs/guide.md` section 1; no local-CA, plain-http or offline-build guide. | Owner decision 2026-12-13: a tablet-cloud server is online by nature; airgapped installs are out of scope. | accepted |
| OPS-23 | The repository has no `AIRGAP.md`. | Owner decision 2026-12-13: a tablet-cloud server is online by nature; airgapped installs are out of scope. | accepted |
