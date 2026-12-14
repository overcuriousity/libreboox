# libreboox

> libreboox is an independent project, not affiliated with or endorsed by Onyx International. BOOX is a trademark of Onyx International.

This project is intended for all users, which really appreciate the great apps which is shipped with the Boox products, while at the same time being sensitive to data privacy and vendor lock-in.

Thankfully, Onyx chose to keep the software stack relatively open and accessible by using android - most of the data can be easily redirected to servers you own.

libreboox serves as a drop-in replacement for the cloud services offered by Onyx, at the same removing telemetry which is not necessary (as far as the apps could be decompiled). 

Books are stored on the libreboox server, along with the reading progress. Optionally you can add a WebDAV (e.g. Nextcloud) endpoint to the libreboox server, which allows you to easily externally manage your library.

Note sync runs through Couchbase Sync Gateway 3.2.2 Community, next to libreboox on the same server, reached only over loopback. The tablet side is libreboox Companion, in its own repository.

We also redirect the AI features (LLM interaction) to any provider we like - with the advantages of freedom of choice for the model, unlimited quota, and even local models being able to be used.

- Deploy: [docs/guide.md](docs/guide.md)
- What the tablet calls, what libreboox replaces and what it cannot: [docs/endpoints.md](docs/endpoints.md)
- Hosts to block in your firewall or DNS blocker: [docs/blocklist/](docs/blocklist/) (also served by libreboox at `/blocklist.txt`), see the guide's "Blocking BOOX hosts"
- Install, update, rollback: [docs/guide.md](docs/guide.md), section 1
- Security reports: [SECURITY.md](SECURITY.md)

## Install

The install of the libreboox project is meant to be simple:
- install server instance (see below)
- configure the integrations, AI providers, etc
- put your tablet in USB debug mode (instructions here)
- plug in USB
- access your libreboox instance with a chromium-based browser
- do the browser-based setup (confirm on tablet when prompted)
- wait for reboot, and deactivate USB debugging

That leaves you with a device which thinks it is signed into the ONYX cloud - but actually uses yours.
I had a quite seemless experience.

## Server installation

```sh
curl -fsSL https://github.com/overcuriousity/libreboox/releases/latest/download/install.sh | sudo sh -s -- --system
```

It asks for the public https address the tablet and browser use (or set `LIBREBOOX_PUBLIC_URL`) and prints the owner's sign-in at the end. With `--system` it also sets up Sync Gateway 3.2.2 Community, downloaded from Couchbase and checked against a pinned SHA-256 (`LIBREBOOX_GATEWAY=0` skips it). 

Build: `cargo build --release`; a static binary: `cargo zigbuild --release --locked --target x86_64-unknown-linux-musl --bin libreboox`.

## Licence

Apache-2.0, see [LICENSE](LICENSE).
