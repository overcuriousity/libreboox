# libreboox

> libreboox is an independent project, not affiliated with or endorsed by Onyx International. BOOX is a trademark of Onyx International.

This project is for everyone who appreciates the great apps that ship with BOOX devices, but cares about data privacy and vendor lock-in.

Thankfully, Onyx chose to keep the software stack relatively open and accessible by building on Android: most of the data can easily be redirected to servers you own.

libreboox is a drop-in replacement for Onyx's cloud services: sign-in, note sync, books, templates and the AI features. Calls it does not serve (shop, firmware updates, reading statistics, telemetry) are refused with a 404 (501 for unknown paths of the main API) instead of reaching Onyx, as far as the apps could be decompiled; [docs/endpoints.md](docs/endpoints.md) lists everything. libreboox exposes no DNS service and opens no outbound connection unless configured.

Books are stored on the libreboox server; reading progress and annotations stay with libreboox and the tablets. Optionally, add a WebDAV server (e.g. Nextcloud) as a book source, so you can manage your library from outside. libreboox only ever reads from it and never writes to it.

Note sync runs through Couchbase Sync Gateway 3.2.2 Community, next to libreboox on the same server, reached only over loopback. The tablet side is libreboox Companion, in its own repository.

libreboox also redirects the AI features (LLM interaction) to any OpenAI-compatible provider you like (Anthropic works too): free choice of model, no BOOX quota, and even local models.

- Deploy: [docs/guide.md](docs/guide.md)
- What the tablet calls, what libreboox replaces and what it cannot: [docs/endpoints.md](docs/endpoints.md)
- Hosts to block on the tablet with the firewall or DNS blocker of your choice: [docs/blocklist/](docs/blocklist/) (also served by libreboox at `/blocklist.txt`, and shown by the companion under Check connections), see the guide's "Blocking BOOX hosts"
- Install, update, rollback: [docs/guide.md](docs/guide.md), section 1
- Security reports: [SECURITY.md](SECURITY.md)

## Install

In this order ([docs/guide.md](docs/guide.md) has every step):

1. A DNS name for the server (an A or AAAA record), for example `libreboox.example.org`.
2. nginx (or another reverse proxy) for that name, with a certificate the tablet trusts: use a publicly trusted one, for example from Let's Encrypt. Android apps generally do not trust certificates the user installs, so a self-signed certificate or one from your own CA is not supported. [deploy/nginx.conf](deploy/nginx.conf) is the template; it keeps port 80 open for Let's Encrypt's http challenge ([guide, section 3](docs/guide.md#3-nginx)).
3. The server, with the installer below. With `--system` it also sets up Sync Gateway.
4. Check the deployment from outside with `check-deploy.sh` ([guide, section 4](docs/guide.md#4-check)).
5. Sign in to the web app with the password the installer printed, change it, and configure the library, templates and AI providers.
6. On the tablet, while it still runs stock BOOX: use handwriting recognition once and download the dictionaries and fonts you want. These need BOOX's servers once and cannot be fetched afterwards ([guide, section 6](docs/guide.md#6-before-connecting-the-tablet)).
7. Turn on USB debugging on the tablet: Settings, About, tap the build number until developer options appear, then turn on USB debugging ([guide, section 9](docs/guide.md#9-setting-up-the-tablet)).
8. Plug the tablet in over USB, open your libreboox instance in a Chromium-based browser (Firefox and other browsers get a command-line route instead), go to Devices, **Set up tablet**, and confirm on the tablet when prompted.
9. Wait for the restart. The companion turns USB debugging off again by itself.

That leaves you with a device that thinks it is signed into the BOOX cloud, but actually uses yours.

## Server installation

```sh
curl -fsSL https://github.com/overcuriousity/libreboox/releases/latest/download/install.sh | sudo sh -s -- --system
```

It asks for the public https address the tablet and browser use (or set `LIBREBOOX_PUBLIC_URL`) and prints the owner's sign-in at the end; the address works once nginx serves it. With `--system` it also sets up Sync Gateway 3.2.2 Community, downloaded from Couchbase and checked against a pinned SHA-256 (`LIBREBOOX_GATEWAY=0` skips it). For your user only, leave out `sudo` and `--system`. Run the same command again to update.

Build: `cargo build --release`; a static binary: `cargo zigbuild --release --locked --target x86_64-unknown-linux-musl --bin libreboox`.

## Licence

Apache-2.0, see [LICENSE](LICENSE).
