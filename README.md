# libreboox

> libreboox is an independent project, not affiliated with or endorsed by Onyx International. BOOX is a trademark of Onyx International.

libreboox answers a BOOX tablet's cloud calls on your own server: sign-in, note sync, note blobs, templates. One owner, one or more tablets. Calls it does not serve (shop, firmware updates, telemetry) get a 404 and show up in a request record.

Books and notes need no other server: upload books in the web app, or let the tablet upload them; a WebDAV server such as Nextcloud is an optional, read-only source of books.

Note sync runs through Couchbase Sync Gateway 3.2.2 Community, next to libreboox on the same server, reached only over loopback. The tablet side is libreboox Companion, in its own repository.

- Deploy: [docs/guide.md](docs/guide.md)
- What the tablet calls, what libreboox replaces and what it cannot: [docs/endpoints.md](docs/endpoints.md)
- Hosts to block in your firewall or DNS blocker: [docs/blocklist/](docs/blocklist/) (also served by libreboox at `/blocklist.txt`), see the guide's "Blocking BOOX hosts"
- Install, update, rollback: [docs/guide.md](docs/guide.md), section 1
- Security reports: [SECURITY.md](SECURITY.md)

## Install

On a machine that can reach GitHub, as a system service:

```sh
curl -fsSL https://github.com/overcuriousity/libreboox/releases/latest/download/install.sh | sudo sh -s -- --system
```

It asks for the public https address the tablet and browser use (or set `LIBREBOOX_PUBLIC_URL`) and prints the owner's sign-in at the end. With `--system` it also sets up Sync Gateway 3.2.2 Community, downloaded from Couchbase and checked against a pinned SHA-256 (`LIBREBOOX_GATEWAY=0` skips it). For your user only, leave out `sudo` and `--system`. Run the same command again to update; rollback and the installer's variables are in the guide's section 1. Installing needs network access: airgapped installs are out of scope.

libreboox exposes no DNS service and opens no outbound connection unless configured.

Build: `cargo build --release`; a static binary: `cargo zigbuild --release --locked --target x86_64-unknown-linux-musl --bin libreboox`.

## Licence

Apache-2.0, see [LICENSE](LICENSE).
