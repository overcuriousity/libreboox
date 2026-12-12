# AGENTS.md

quire answers a BOOX tablet's cloud calls on the owner's own server: one owner, one or more tablets.

## Rules

This app follows the overcuriousity dev manifest **v2026.11.3**:
https://github.com/overcuriousity/overcuriousity-dev-manifest/tree/v2026.11.3/manifest

- Language: rust. Kind: web.
- Profile: everyday.
- Read the manifest files in number order before changing UI, security or ops.
- Before declaring work done, run `manifest/99-review-checklist.md` and `oc-check .`.
- Depends on `oc-kit` at tag `v2026.11.3`, wired as the manifest's `crates/demo/src/app.rs`.

## Layout

- `crates/quire/src/main.rs`: CLI (`serve`, `check-config`, `enroll-code`, `gateway-configure`).
- `crates/quire/src/gateway.rs`: Sync Gateway admin client, its legacy config file (`render_config`), the `quire-native-v1` check.
- `crates/quire/src/boox/blip.rs`: the `/replicate/_blipsync` byte tunnel to Sync Gateway's public port, with a per-tunnel grant watchdog.
- `crates/quire/src/boox/oss.rs`: the OSS-compatible blob store (signed PUT/GET/HEAD/DELETE, bucket listing) and `config/stss`; objects are files under `<data_dir>/blobs/`, uploads stream through `blobs/tmp/`.
- `crates/quire/src/app.rs`: `AppState` and the router: oc-kit auth, prefs, assets, `security::secure`.
- `crates/quire/src/config.rs`: `Config`, `load`, `validate`. Kit keys at the top level, quire's under `[app]`.
- `crates/quire/src/store.rs`: the SQLite pool; kit then app migrations; the `secret` table (Nextcloud app passwords, id `nextcloud:<account id>`).
- `crates/quire/src/webdav.rs`: the Nextcloud WebDAV client (check, list, streamed get); PROPFIND multistatus is parsed with `roxmltree`; same-origin redirects only.
- `crates/quire/src/web/integrations.rs`: the Integrations page (Nextcloud accounts, template source, NTP and captive-portal values). Account state is in memory (`AppState.accounts`); a removed account's app password is deleted when its 10 s Undo window ends, and on startup any `nextcloud:` secret without an account is deleted. Owner-entered addresses render with `:` as `&#58;` (data, not links; keeps `oc-check`'s external-URL lint meaningful).
- `crates/quire/src/boox/templates.rs`, `templates/hub.html`, `assets/hub.js`, `assets/hub.css`: the Template Hub. Each button's `data-library` is a serde-built `LibraryBean`; `hub.js` (same origin, no other origin, no account bridge calls) passes it to `native.downloadLibrary`. The bean JSON and names are rendered with `:`, `#` and `=` as character references too (the browser decodes them before `dataset`), like owner addresses on Integrations.
- `crates/quire/src/boox/template_source.rs`: the hub's index (name, size, MD5, version, file). Local folder: on a hub open, a new or changed file (size, mtime) is copied once into `templates-cache/local/` while the copy is hashed (`tmp-*`, renamed to `<sha256(path)>-<md5>`); the hub advertises and the file route serves that snapshot (the file route uses the last hub open's listing), and unreferenced snapshots are pruned in `local/` only. Nextcloud: `<data_dir>/templates-cache/` holds `index.json` (name → cache file, keyed by name, listed size and etag) and files named `<sha256("<account id>\n<remote path>")>-<md5>`, never the remote name; downloads go through `tmp-*` with the MD5 computed while streaming; files over 64 MiB are skipped. Refresh: when the hub opens and the last attempt is ≥ 60 s old, one at a time; a failure keeps the last index (stale). A hub open while a refresh runs renders from the last index; with no index yet it waits for the refresh (listing 30 s total, streamed bodies 30 s idle but no total timeout). The index is published before old cache files are pruned, and nothing is pruned if `index.json` could not be written. `version` lives in the `template_version` table, cached in memory by (name, md5) so known templates cost no write.
- `crates/quire/migrations/` app tables, 14-digit timestamps.
- `scripts/gateway-fixture.sh`, `fixtures/gateway/`: a loopback Sync Gateway in podman for tests; `config.json` is `render_config` output (`QUIRE_BLESS=1 cargo test -p quire fixture_config` rewrites it). Real-Gateway tests: `QUIRE_TEST_GATEWAY=1 cargo test -p quire --test gateway_real --test blip`.
- `deploy/`: systemd units (`quire.service`, `sync-gateway.service`), `nginx.conf`, `sync-gateway.json.example` (`render_config` output for `config.example.toml`; `QUIRE_BLESS=1 cargo test -p quire deploy_example` rewrites it).
- `install.sh`, `scripts/bundle.sh`: the manifest's installer and bundle script; quire's CLI takes `--config` after the subcommand.
- `scripts/third-party-licenses.sh`: writes THIRD-PARTY-LICENSES (crates plus oc-kit's embedded font, icon and htmx licences); `sh scripts/third-party-licenses.sh > THIRD-PARTY-LICENSES` regenerates it.
- `scripts/check-deploy.sh`: checks the deploy files (no argument) or a running server (`https://host`).
- `docs/guide.md`: the deployment guide. `docs/research/`: findings the design rests on.

## Commands

- `cargo test --workspace`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo deny check`
- `oc-check .`
- `cargo run -- serve --config config.example.toml`

## Deviations

| Rule | Deviation | Why | Status |
|---|---|---|---|
| PRI-07 | Sync Gateway is an external Go/BSL process next to quire, reached over loopback. | Owner decision (spec §5, approach A): it speaks the tablet's replication protocol. | accepted |
| OPS-23 | No LICENSE yet. | The licence is the owner's choice. | planned |
