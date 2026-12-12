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
- `crates/quire/src/store.rs`: the SQLite pool; kit then app migrations.
- `crates/quire/migrations/` app tables, 14-digit timestamps.
- `scripts/gateway-fixture.sh`, `fixtures/gateway/`: a loopback Sync Gateway in podman for tests; `config.json` is `render_config` output (`QUIRE_BLESS=1 cargo test -p quire fixture_config` rewrites it). Real-Gateway tests: `QUIRE_TEST_GATEWAY=1 cargo test -p quire --test gateway_real --test blip`.
- `docs/research/`: findings the design rests on.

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
| OPS-08 | No `install.sh`, deploy files or bundle script yet. | Written with the deployment guide. | planned |
| OPS-23 | No README, LICENSE, AIRGAP.md or THIRD-PARTY-LICENSES yet; the licence is the owner's choice. | Written with the deployment guide. | planned |
