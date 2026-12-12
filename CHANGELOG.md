# Changelog

All notable changes are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions are CalVer `YYYY.M.N`.

## [Unreleased]

### Added

- Settings store (`setting` table, cached, live without restart). `templates_dir`, `ntp_hosts` and `captive_portal_url` move from `[app]` to Integrations (web app); a config that still has them is refused with a pointer. A Nextcloud template source is stored but not listed until it is resolved.
- Integrations page: add, test, remove (with Undo) Nextcloud accounts and replace their app passwords (stored, never shown); choose the template source (none, a folder on this server, a Nextcloud folder) with a Test that counts PDF and PNG files; set the captive-portal address and the NTP host.
- Deployment: `install.sh`, `scripts/bundle.sh`, systemd units for quire and Sync Gateway (`deploy/`), the nginx template (WebSocket `/replicate`, no body cap for note blobs), `deploy/sync-gateway.json.example`, `docs/guide.md`, `AIRGAP.md`, `README.md` and `scripts/check-deploy.sh`, which checks the deploy files or a running server.

- `quire serve --config <path>` and `quire check-config --config <path>`: config with an https `public_url`, a loopback Sync Gateway under `[app.gateway]`, and `QUIRE__…` environment overrides.
- Owner sign-in (oc-kit local passwords and passkeys), `/healthz`, oc-kit security headers and host checks.
- Owner web UI: devices (one-time enrollment codes, revoke with Undo, last sign-in), the request record filtered by category, and a status page (Gateway admin, database, stored objects). The `owner` account is created on first start with a password printed once; `quire owner-password` sets a new one.
