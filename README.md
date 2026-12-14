# libreboox

> libreboox is an independent project, not affiliated with or endorsed by Onyx International. BOOX is a trademark of Onyx International.

This project is for everyone who appreciates the great apps that ship with BOOX devices, but cares about data privacy and vendor lock-in.

Thankfully, Onyx chose to keep the software stack relatively open and accessible by building on Android: most of the data can easily be redirected to servers you own.

libreboox is a drop-in replacement for Onyx's cloud services: sign-in, note sync, books, templates and the AI features. Calls it does not serve (shop, firmware updates, reading statistics, telemetry) get a 404 instead of reaching Onyx, as far as the apps could be decompiled; [docs/endpoints.md](docs/endpoints.md) lists everything. libreboox exposes no DNS service and opens no outbound connection unless configured.

Books are stored on the libreboox server; reading progress and annotations stay with libreboox and the tablets. Optionally, add a WebDAV server (e.g. Nextcloud) as a book source, so you can manage your library from outside. libreboox only ever reads from it and never writes to it.

Note sync runs through Couchbase Sync Gateway 3.2.2 Community, next to libreboox on the same server, reached only over loopback. The tablet side is libreboox Companion, in its own repository.

libreboox also redirects the AI features (LLM interaction) to any OpenAI-compatible provider you like (Anthropic works too): free choice of model, no BOOX quota, and even local models.

- Deploy: [docs/guide.md](docs/guide.md)
- What the tablet calls, what libreboox replaces and what it cannot: [docs/endpoints.md](docs/endpoints.md)
- Hosts to block on the tablet with the firewall or DNS blocker of your choice: [docs/blocklist/](docs/blocklist/) (also served by libreboox at `/blocklist.txt`, and shown by the companion under Check connections), see the guide's "Blocking BOOX hosts"
- Install, update, rollback: [docs/guide.md](docs/guide.md), section 1
- Security reports: [SECURITY.md](SECURITY.md)

## Install

Installing libreboox is meant to be simple:

1. Install the server (see below).
2. Configure the integrations, AI providers, etc. in the web app.
3. On the tablet, while it still runs stock BOOX: use handwriting recognition once and download the dictionaries and fonts you want. These need BOOX's servers once and cannot be fetched afterwards ([guide, section 6](docs/guide.md#6-before-connecting-the-tablet)).
4. Turn on USB debugging on the tablet: Settings, About, tap the build number until developer options appear, then turn on USB debugging ([guide, section 9](docs/guide.md#9-setting-up-the-tablet)).
5. Plug the tablet in over USB.
6. Open your libreboox instance in a Chromium-based browser (Firefox and other browsers get a command-line route instead).
7. Run the browser-based setup and confirm on the tablet when prompted.
8. Wait for the restart. The companion turns USB debugging off again by itself.

That leaves you with a device that thinks it is signed into the BOOX cloud, but actually uses yours.
I had a seamless experience.

## Server installation

```sh
curl -fsSL https://github.com/overcuriousity/libreboox/releases/latest/download/install.sh | sudo sh -s -- --system
```

It asks for the public https address the tablet and browser use (or set `LIBREBOOX_PUBLIC_URL`) and prints the owner's sign-in at the end. With `--system` it also sets up Sync Gateway 3.2.2 Community, downloaded from Couchbase and checked against a pinned SHA-256 (`LIBREBOOX_GATEWAY=0` skips it). For your user only, leave out `sudo` and `--system`. Run the same command again to update.

Build: `cargo build --release`; a static binary: `cargo zigbuild --release --locked --target x86_64-unknown-linux-musl --bin libreboox`.

## Licence

Apache-2.0, see [LICENSE](LICENSE).
