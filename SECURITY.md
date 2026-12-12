# Security

Report vulnerabilities privately through GitHub: **Security → Report a vulnerability** on this repository. Do not open public issues for security problems.

Supported: the latest release.

## Deployment notes

- Sync Gateway's admin API runs without authentication (its rosmar storage cannot authenticate). It listens on `127.0.0.1:4985` only, and its unit allows loopback traffic only. Anyone with a shell on the server can use it; libreboox is meant for a server with a single owner and no other users.
- Keep the default log level. With `RUST_LOG=debug`, oc-kit's trace layer logs the URIs of requests the owner UI answers, unknown paths included; such paths can carry account ids or keys.
