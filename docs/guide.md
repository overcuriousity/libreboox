# Deployment guide

libreboox and Sync Gateway on one Linux server with systemd, nginx in front. One owner; the server is not shared with other users.

Which BOOX endpoints libreboox answers, blocks or leaves to BOOX: [endpoints.md](endpoints.md).

## Order

1. **A DNS name** for the server: an A or AAAA record, for example `libreboox.example.org`. It becomes `public_url`.
2. **A certificate** for that name that the tablet trusts: a publicly trusted one, such as from Let's Encrypt. Android apps generally do not trust certificates the user installs, so a self-signed certificate or one from your own CA is not supported. Section 3 shows how to get one.
3. **nginx** in front of libreboox, with that certificate (section 3). Until libreboox runs, nginx answers 502.
4. **The installer** (section 1). It installs and starts libreboox and prints the owner's sign-in.
5. **Sync Gateway**: the installer sets it up with `--system` (section 2).
6. **Check** the deployment from outside (section 4).
7. **Sign in** and change the password (section 5); set up the library, templates and AI in the web app.
8. **The tablet**: section 6 while it still runs stock BOOX, then the USB setup (section 9).

## What runs where

| Process | Listens on | Reachable from |
|---|---|---|
| nginx | 443 (and 80: ACME challenges, otherwise a redirect) | the internet |
| libreboox | `127.0.0.1:8080` | nginx |
| Sync Gateway, public API | `127.0.0.1:4984` | libreboox |
| Sync Gateway, admin API | `127.0.0.1:4985` | libreboox |
| Sync Gateway, metrics | `127.0.0.1:4986` | nobody uses it |

Open only 443 in the firewall. Port 80 is needed only if your certificate is issued over http (ACME http-01); otherwise keep it closed too.

No DNS service runs here: no port 53, no port 853, no resolver in libreboox. Blocking BOOX's own hosts happens on the tablet, in the companion's filter (section 10), or with a firewall or DNS blocker of your choice; libreboox only publishes the list and your own entries. The server needs only an ordinary DNS name (an A/AAAA record) for its host name.

The tablet reaches Sync Gateway only through libreboox's `/replicate`. nginx never proxies 4984 or 4985.

## 1. libreboox

As a system service (the installer downloads the release bundle for this machine, `libreboox-<version>-<x86_64|aarch64>-unknown-linux-musl.tar.gz`, and checks it against the release's `SHA256SUMS` and every file in it against the bundle's own):

```sh
curl -fsSL https://github.com/overcuriousity/libreboox/releases/latest/download/install.sh | sudo sh -s -- --system
```

For your user only, leave out `sudo` and `--system`. The server needs network access to install: libreboox is a cloud for tablets, so installs without network (airgapped) are not supported. The installer never calls `sudo` itself.

This installs `/usr/local/bin/libreboox`, `/etc/libreboox/config.toml` and the hardened unit `libreboox.service` (dynamic user, data in `/var/lib/libreboox`), and starts it; with `--system` it then sets up Sync Gateway (section 2). The bundle's other files land in `/usr/local/share/libreboox/`, among them `companion.apk`, the companion the USB setup installs (section 7). The release also carries build-provenance attestations; with `gh` installed and signed in, the installer checks them.

### Update and rollback

Run the new release's `install.sh` the same way as the first install (`--system`, as root; the `latest` URL moves to each new release). It finds the installed service and updates it:

1. It runs the new binary's `check-config` against `/etc/libreboox/config.toml`. If that fails, nothing changes and the old version keeps running.
2. It stops the service and copies the binary, the unit and the state directory to `/var/backups/libreboox/<UTC timestamp>/`. The newest two backups are kept; older ones are deleted.
3. It replaces the binary. If you have not edited the unit, it replaces that too; otherwise your unit stays and the new one is written as `libreboox.service.new`. Drop-ins are never touched.
4. It restarts the service and waits for it to report ready and answer `/healthz`. If either fails, it restores the backup, starts the old version and exits non-zero with "update to X failed, rolled back to Y".
5. It sets up Sync Gateway if it is not installed yet (section 2); an installed Sync Gateway 3.2.2, its config and an edited unit stay as they are.

The installer refuses to install an older version over a newer one ("downgrade from Y to X"), because an older binary would start on a newer database schema. It also stops with "already at X" for the same version (after checking Sync Gateway). `LIBREBOOX_FORCE=1` overrides both.

The check runs as root, outside the service. It uses the unit's `Environment=` lines, so drop-in overrides count. It does not read `EnvironmentFile=`, and a secret file it cannot read (such as one under `/run/credentials/`) is skipped. A setting that comes only from there is first tested when the service starts, and a failure then triggers the rollback. A `_FILE` variable for a setting that is not a secret, such as `LIBREBOOX__BIND_FILE`, must point at a file root can read, or the check fails.

The files in `/usr/local/share/libreboox/`, `companion.apk` among them, are replaced only after the new version runs healthy, so a rollback leaves the old companion next to the old binary. A running libreboox picks up a replaced `companion.apk` without a restart.

After a rollback, the data the new version left is kept as `/var/lib/private/libreboox.failed.<backup name>`; delete it by hand once you no longer need it.

If the rollback itself fails, the installer leaves the service stopped and disabled and names the backup directory. To go back by hand, stop the service, then copy from a backup directory: `libreboox` to the installed binary (`/usr/local/bin/libreboox` by default, `<prefix>/bin/libreboox` with `--prefix`), `libreboox.service` to `/etc/systemd/system/`, and `state` to `/var/lib/private/libreboox` (`cp -a`, after moving the current one aside). Then run `systemctl daemon-reload` and `systemctl enable --now libreboox`.

### Installer variables

Set these in the environment of `install.sh` (with `sudo`, put them after it: `sudo LIBREBOOX_PUBLIC_URL=… sh -s -- --system`). Every question the installer asks has one, so it runs without a terminal.

| Variable | Effect |
|---|---|
| `LIBREBOOX_PUBLIC_URL` | the https address the tablet and browser use; required on a first install (asked for when not set) |
| `LIBREBOOX_BIND` | the listen address, default `127.0.0.1:8080`; first install |
| `LIBREBOOX_ASSUME_DEFAULTS=1` | take the defaults without asking, even with a terminal |
| `LIBREBOOX_FORCE=1` | reinstall the same version, or install an older one |
| `LIBREBOOX_VERIFY` | unset: verify build provenance if `gh` is installed and signed in; `1`: require it; `0`: skip it |
| `LIBREBOOX_GATEWAY=0` | set up no Sync Gateway (no package, drop-in, config or unit), for one of your own; `--system` only |
| `LIBREBOOX_GATEWAY_RECONFIGURE=1` | rewrite `/etc/sync-gateway/libreboox.json` from libreboox's config (the old file is kept as `libreboox.json.bak`, its rosmar directory is kept) and restart Sync Gateway; without it an existing file stays |

Without a terminal the installer takes the defaults. If a required value such as `public_url` is missing, it stops before writing anything.

From source, a static binary:

```sh
cargo zigbuild --release --locked --target x86_64-unknown-linux-musl --bin libreboox
```

(`cargo build --release --target x86_64-unknown-linux-musl` also works where a musl C compiler, `x86_64-linux-musl-gcc`, is installed; ring and SQLite need one. CI uses zig.)

Settings live in `/etc/libreboox/config.toml`; see `config.example.toml`. The file is world-readable, so it holds no secrets: put a secret in a root-only file and hand it over with `LoadCredential=` (see the comment in `libreboox.service`).

Templates are not in this file: upload them in Integrations (web app). The old keys `templates_dir`, `ntp_hosts` and `captive_portal_url` are refused by `check-config`. The tablet keeps BOOX's time server and connectivity check (section 10).

**Templates.** **Integrations, Templates** takes uploads: PDF or PNG, at most 64 MiB each. Each template has **Preview**, **Download** and **Remove** (with **Undo**, and **Restore** under **Removed (n)** for 30 days); uploading a file with the same name replaces it (with **Undo**). They appear in the tablet's Template Hub. The Template Hub page and its files need no sign-in: anyone who knows the host name can fetch them, so upload only templates.

**WebDAV accounts** live under **Integrations, Library, Import from WebDAV** (section 14). The same address and user cannot be added twice ("This WebDAV account is added already."). A WebDAV account over plain `http` is accepted only for an address on your own network (loopback, private or link-local addresses, `localhost`, single-label names and names under `.lan`, `.local`, `.home.arpa` or `.internal`), because the password goes along with every request. Use `https` for anything else.

## 2. Sync Gateway

libreboox needs Couchbase Sync Gateway **3.2.2 Community**, on rosmar (SQLite) storage. Other versions are untested.

`install.sh --system` sets it up on Debian and Ubuntu (apt) and on Fedora and RHEL (rpm), x86_64 and aarch64, on a first install, on an update of a libreboox that has none yet, and on a re-run:

- the package: the installer downloads `couchbase-sync-gateway-community_3.2.2_<arch>.<deb|rpm>` from `packages.couchbase.com` (https only) and checks it against the SHA-256 pinned in `install.sh` (table below). Couchbase's Community Edition licence does not allow redistributing it, so no libreboox bundle carries it. A 3.2.2 already installed stays; another version is left alone with a warning, and the steps below are skipped;
- the drop-in that keeps the package's own `sync_gateway` service from ever starting (step 3 below), written before the package is installed;
- `/etc/sync-gateway/libreboox.json` from libreboox's config, only when it is missing (`LIBREBOOX_GATEWAY_RECONFIGURE=1` rewrites it, keeping the old file as `.bak` and the rosmar directory it names);
- libreboox's unit `sync-gateway.service` (an edited one stays, the new one is written next to it as `.new`), enabled and started; the installer waits until the admin API answers on loopback and reports it in its summary.

If a step fails, the installer says why; fix the cause and run it again. libreboox itself stays installed. `LIBREBOOX_GATEWAY=0` skips all of it, for a Sync Gateway of your own. A user install (without `--system`) sets up no Sync Gateway. Other distributions: install the package by hand (step 2), then run `install.sh` again.

| Package | SHA-256 |
|---|---|
| `couchbase-sync-gateway-community_3.2.2_x86_64.deb` | `c231f481de0ae9262166a7b8c5159d1b455af9abfac44f9090e0c5916ba43472` |
| `couchbase-sync-gateway-community_3.2.2_x86_64.rpm` | `31d5c2ad1b2ec55b3873aeca6f5e62c332783ab29958d16ead091a305089833d` |
| `couchbase-sync-gateway-community_3.2.2_aarch64.deb` | `50d939e297e1d85b18432397782b5116aeb57b4e5ab2e7a60c1999639897774f` |
| `couchbase-sync-gateway-community_3.2.2_aarch64.rpm` | `dd2bbbd57acacbd7a37f9a242fa94fb3265414423ef4eac9869e7fa7066fe02f` |

### By hand

The same steps without the installer, for another distribution or to see what it does:

1. Download the package from Couchbase and check it against the pin above (not only against the `.sha256` file next to it, which comes from the same place):

   ```sh
   base=https://packages.couchbase.com/releases/couchbase-sync-gateway/3.2.2
   curl -fsSLO --proto '=https' $base/couchbase-sync-gateway-community_3.2.2_x86_64.deb
   echo 'c231f481de0ae9262166a7b8c5159d1b455af9abfac44f9090e0c5916ba43472  couchbase-sync-gateway-community_3.2.2_x86_64.deb' | sha256sum -c
   ```

   For the other packages, use their names and hashes from the table:

   ```sh
   echo '31d5c2ad1b2ec55b3873aeca6f5e62c332783ab29958d16ead091a305089833d  couchbase-sync-gateway-community_3.2.2_x86_64.rpm' | sha256sum -c
   echo '50d939e297e1d85b18432397782b5116aeb57b4e5ab2e7a60c1999639897774f  couchbase-sync-gateway-community_3.2.2_aarch64.deb' | sha256sum -c
   echo 'dd2bbbd57acacbd7a37f9a242fa94fb3265414423ef4eac9869e7fa7066fe02f  couchbase-sync-gateway-community_3.2.2_aarch64.rpm' | sha256sum -c
   ```

2. Write the drop-in of step 3 first, then install the package: `apt-get install ./couchbase-sync-gateway-community_3.2.2_x86_64.deb`, or `rpm -i --nodigest --nosignature couchbase-sync-gateway-community_3.2.2_x86_64.rpm` (Couchbase's rpm carries no digests, which `dnf` and `rpm` refuse by default since Fedora 43; the SHA-256 check above replaces them). The binary lands in `/opt/couchbase-sync-gateway/bin/sync_gateway`.

3. Keep the package's own service from ever starting. The package enables and starts `sync_gateway` on every install and upgrade, with an in-memory database, listening on `:4984` on every interface. `install.sh --system` writes this drop-in if it is missing (not with `LIBREBOOX_GATEWAY=0`); by hand:

   ```sh
   systemctl disable --now sync_gateway
   mkdir -p /etc/systemd/system/sync_gateway.service.d
   printf '[Unit]\nConditionPathExists=/nonexistent-libreboox-disabled\n' >/etc/systemd/system/sync_gateway.service.d/libreboox.conf
   systemctl daemon-reload
   ```

   With the drop-in, `systemctl start sync_gateway` (as the package's upgrade runs it) succeeds without starting anything. Masking the unit instead would make the package's install script fail.

4. Write Sync Gateway's config from libreboox's (database `neocloud`, libreboox's sync function, guest off, loopback ports):

   ```sh
   install -d -m 0700 /etc/sync-gateway
   libreboox gateway-configure --config /etc/libreboox/config.toml --out /etc/sync-gateway/libreboox.json
   ```

   The file is root-only (0600). `deploy/sync-gateway.json.example` shows what it looks like. Run this again after changing `[app.gateway]` in libreboox's config, then restart Sync Gateway (or run `install.sh` again with `LIBREBOOX_GATEWAY_RECONFIGURE=1`).

5. Install libreboox's unit for it and start it:

   ```sh
   install -m 0644 /usr/local/share/libreboox/sync-gateway.service /etc/systemd/system/
   systemctl daemon-reload
   systemctl enable --now sync-gateway
   ```

### What runs

`sync-gateway.service` runs the package's binary with `--disable_persistent_config=true` (rosmar cannot keep a database defined over the REST API; the config file defines it) and with admin and metrics authentication off (rosmar cannot authenticate). The config reaches it as a systemd credential (`LoadCredential=`). Data is in `/var/lib/sync-gateway/rosmar`. It logs to the journal at warning level and writes no log files; the startup line "No log_file_path property specified" is expected.

The Status page in libreboox shows "Sync service (Sync Gateway)" as "Reachable" and "Sync database" as "Set up for libreboox". Otherwise the line under it says what to do and points here. libreboox waits for Sync Gateway on its own; until then replication answers 503 and everything else works. (On a first install libreboox starts before Sync Gateway, so its journal has one "Sync Gateway check failed" line from that start; the Status page checks afresh each time.)

**The admin API has no authentication.** Binding it to `127.0.0.1` is its only protection, plus the unit's IP filter (`IPAddressAllow=localhost`). Anyone with a shell on this server can read and change every note through it. That is accepted because the server has a single owner and no other users. Do not run this setup on a shared server.

## 3. nginx

The tablet only talks to a certificate it trusts: use a publicly trusted one for the host name of `public_url`, for example from Let's Encrypt. Android apps generally do not trust certificates the user installs, so a self-signed certificate or one from your own CA is not supported.

```sh
cp /usr/local/share/libreboox/nginx.conf /etc/nginx/conf.d/libreboox.conf
```

(Before the installer has run, take `deploy/nginx.conf` from the repository.) Replace `libreboox.example.org` with the host name of `public_url` and set the certificate paths, then `nginx -t && systemctl reload nginx`.

**Getting the certificate with ACME** (certbot here; any ACME client works). The template names the certificate files, so nginx refuses it until they exist. Get the first certificate with nginx stopped, then let renewals use the template's webroot:

```sh
systemctl stop nginx
certbot certonly --standalone -d libreboox.example.org
# ssl_certificate /etc/letsencrypt/live/libreboox.example.org/fullchain.pem;
# ssl_certificate_key /etc/letsencrypt/live/libreboox.example.org/privkey.pem;
mkdir -p /var/www/acme
nginx -t && systemctl start nginx
certbot reconfigure --cert-name libreboox.example.org --webroot -w /var/www/acme
```

`certbot reconfigure` needs certbot 2.3 or later; with an older one, set `authenticator = webroot` and `webroot_path = /var/www/acme` in `/etc/letsencrypt/renewal/libreboox.example.org.conf`. Renewals then go through port 80, which nginx keeps open for `/.well-known/acme-challenge/` only, and need `systemctl reload nginx` afterwards (certbot's `--deploy-hook "systemctl reload nginx"`). With a DNS-01 challenge port 80 can stay closed; remove the template's port 80 server then.

What the template does:
- one TLS server for that host name; port 80 serves `/.well-known/acme-challenge/` from `/var/www/acme` and redirects everything else to 443;
- no body size limit and no request buffering, because note blobs (OSS PUT) are tens of MB and may go to any path; libreboox limits every other body itself;
- `/replicate` as a WebSocket upgrade with 1 h read and send timeouts and no buffering;
- `/backup/` (backup download and restore upload) with 3 h read and send timeouts and no buffering either way: a download starts only once the synced documents and the database are copied, an upload is checked after its last byte, and both hold every secret, so nginx keeps no copy in its temporary files;
- `X-Forwarded-For` set to the connecting address, never passed through from the client; libreboox trusts it only from loopback (`trusted_proxies`).

libreboox sets HSTS and the other security headers itself; nginx adds none.

**Updating an existing install:** the installer ships the template but never changes nginx's configuration. A configuration from before the Backup tab lacks the `location /backup/` block: copy it from the template (`/usr/local/share/libreboox/nginx.conf`) into your server block, then `nginx -t && systemctl reload nginx`. Without it a large backup or restore stops after 60 seconds with 504.

## 4. Check

On the server, where the installer put the script:

```sh
bash /usr/local/share/libreboox/check-deploy.sh https://libreboox.example.org
```

From another machine, run a copy of it (`scripts/check-deploy.sh` in the repository, or `check-deploy.sh` in the release bundle) the same way; it needs `bash` and `curl`. It needs no credentials and checks: the TLS certificate, HSTS, a refused BOOX route answering in the BOOX JSON envelope, `/replicate` without credentials → 401 (a 502 means nginx does not reach libreboox), the owner UI sending a signed-out browser to sign-in, and Sync Gateway's ports 4984, 4985 and 4986 closed on the public host name. Run on the server itself, it also fails if the package's `sync_gateway` service is running. Each run adds one "refused" row (`GET /api/1/apks`) to the request record.

## 5. First sign-in

The first start creates the account `owner` and writes its password to a file only libreboox's service user can read (the journal only names the file):

```sh
sudo cat /var/lib/libreboox/initial-owner-password
```

Sign in at `https://libreboox.example.org/` (you land on Integrations). Under **Account**, change the password (at least 12 characters; the current one is asked first). That deletes the file and signs out every other browser; this one stays signed in. Account also changes the username (with the current password) and adds passkeys. There is one owner and no sign-in through an identity provider (OIDC): a config file with `[auth.oidc]` is refused.

If the password is lost, `owner-password` (below) sets a new random one and prints it with the account's current name; it deletes the file too. Sign-ins made before such a reset stay signed in. This runs inside the service's sandbox as the service's own dynamic user (`User=libreboox`), so it uses the service's data and works while libreboox runs:

```sh
systemd-run --pty --wait -p DynamicUser=yes -p User=libreboox -p StateDirectory=libreboox \
  /usr/local/bin/libreboox owner-password --config /etc/libreboox/config.toml
```

Leave out `-p User=libreboox` and systemd gives the command a different dynamic user and hands libreboox's whole data directory over to it.

## 6. Before connecting the tablet

Some BOOX features need BOOX's servers once and never again. On the tablet, **still on stock BOOX**:

1. Use handwriting recognition once, so its licence is activated and its model downloaded.
2. Download every dictionary you want.
3. Download every font you want.

After the switch these paths answer 404 and show up under Requests as refused or unknown.

## 7. Tablet apps

The USB setup installs **libreboox Companion**, the companion app; on the tablet it is named **libreboox**. It is not uploaded: every libreboox release bundle carries the release-signed companion as `companion.apk`, and `install.sh` puts it at `<prefix>/share/libreboox/companion.apk` (`/usr/local/share/libreboox/companion.apk` for `--system` with the default prefix) on every install and update. The config key `[app] companion_apk` names that file; the config `install.sh --system` writes sets it (for a kept config or a user install it prints the line to add), and the default is `/usr/local/share/libreboox/companion.apk`. If the companion cannot be put in place, the installer warns and prints the command that finishes the job. libreboox reads the file at start and again whenever it changes, and refuses it unless it is a signed APK of `dev.overcuriousity.libreboox.companion`.

**Integrations, Tablet, Tablet apps** shows the bundled companion read-only: version, SHA-256, signing certificate and file. Without a file there, the page and **Set up tablet** say "This libreboox has no companion bundled; install a release bundle or set companion_apk", and setup and update refuse to start. A libreboox built from source has no companion: put a release-signed APK at `companion_apk` yourself, or install a release bundle.

A tablet set up with one signing key can only be updated with an APK signed by the same key. Keep the key (section 8) and the certificate fingerprint you see on that page; if a newer libreboox bundles a companion with another certificate, the tablet refuses the update.

## 8. Release signing and the companion release (the owner does this; libreboox never holds the key)

Signing stays on your computer: the key never goes to GitHub, CI or the server. The companion is released from its own repository with `scripts/release.sh`, and the libreboox release pins that release in `companion.lock`; GitHub Actions only downloads and checks it.

Needs JDK 17 and the Android SDK (build-tools) used for the companion build. Commands run on your computer; the paths below are the ones the companion's build expects.

1. Create the key once. It is valid for 10000 days. `keytool` asks for a password and for a name and organisation (any text):

   ```sh
   export JAVA_HOME=$HOME/.local/share/jdks/jdk-17.0.21.1+2
   export PATH=$JAVA_HOME/bin:$PATH
   keytool -genkeypair -v -keystore ~/libreboox-release.jks -alias libreboox -keyalg RSA -keysize 4096 -validity 10000
   chmod 600 ~/libreboox-release.jks
   ```

   (An EC P-256 key works as well: `-keyalg EC -groupname secp256r1`.) The keystore is PKCS12, so the key's password is the keystore's password. Back the file and its password up somewhere safe and offline. Never commit either. If the key is lost or you change it, a tablet cannot be updated: in the companion use **Unenroll**, then uninstall the companion (Settings, Apps), install a libreboox release that bundles the companion signed with the new key, and set up again.

2. Tell the build where the key is. The companion's Gradle build reads `~/.local/share/libreboox-companion/signing/app.properties`:

   ```sh
   mkdir -p ~/.local/share/libreboox-companion/signing
   chmod 700 ~/.local/share/libreboox-companion/signing
   $EDITOR ~/.local/share/libreboox-companion/signing/app.properties
   chmod 600 ~/.local/share/libreboox-companion/signing/app.properties
   ```

   with these four lines (use your real password; `keyPassword` is the same):

   ```properties
   storeFile=/home/YOU/libreboox-release.jks
   storePassword=...
   keyAlias=libreboox
   keyPassword=...
   ```

3. Release the companion, in the `libreboox-companion` checkout, on a clean `main`. Set `versionName` (and a higher `versionCode`) in `app/build.gradle.kts` and commit first; VERSION must equal `versionName`. A dry run first, then the release:

   ```sh
   scripts/release.sh VERSION              # builds, tests, lints, verifies; writes dist/ only
   scripts/release.sh VERSION --publish    # push main first; the same, then the GitHub release (gh creates tag vVERSION at HEAD)
   ```

   (`GRADLE_FLAGS=--offline` builds without a network; `JAVA_HOME`, `ANDROID_HOME` and `BUILD_TOOLS` override the defaults.) The script refuses an unsigned build (no properties file), runs `apksigner verify --print-certs`, writes `dist/libreboox-companion-VERSION.apk` with its SHA-256 and the certificate SHA-256, and prints the `companion.lock` for libreboox:

   ```
   version=VERSION
   url=https://github.com/overcuriousity/libreboox-companion/releases/download/vVERSION/libreboox-companion-VERSION.apk
   sha256=…
   cert_sha256=…
   ```

4. Paste those four lines into `companion.lock` at the root of the libreboox repository (keep the comment lines), commit, and release libreboox as usual (CHANGELOG section, version in `Cargo.toml`, tag `vYYYY.M.N`). The release workflow refuses to run while `companion.lock` is empty. It downloads the APK over https, refuses it unless its SHA-256 matches, checks package, version and certificate with `libreboox inspect-apk`, and puts it into every release bundle as `companion.apk` (listed in `SHA256SUMS`). CI accepts an empty `companion.lock`.

5. Install or update libreboox from that release (section 1). **Integrations, Tablet, Tablet apps** then shows the certificate SHA-256 from step 3.

To check an APK by hand: `$ANDROID_HOME/build-tools/36.0.0/apksigner verify --print-certs FILE` prints `Signer #1 certificate SHA-256 digest`; `libreboox inspect-apk FILE` prints the same certificate with package, version and SHA-256.

The debug build is for development and tests only; never put it on a tablet you use.

## 9. Setting up the tablet

One operation from libreboox's web app does all of it: the companion is installed, enabled, granted, enrolled and connected without typing anything on the tablet; the BOOX shop and app store are disabled; and USB debugging ends off.

**Before.** Do section 6 first (stock BOOX) and check that **Integrations, Tablet, Tablet apps** shows the bundled companion (section 7). A tablet that already runs the old PowerSync must have it uninstalled first.

**On the tablet, once:**
1. Settings, About: tap the build number until developer options appear.
2. Developer options: turn USB debugging on. Nothing else.

**In Chromium, Chrome or Edge** (WebUSB; https is required):
1. Sign in to libreboox, open **Devices**, then **Set up tablet**. "What setup changes" on that page lists the changes before it runs.
2. Plug the tablet in and press **Set up**. The browser shows a device chooser: pick the tablet.
3. The tablet asks "Allow USB debugging?": tap **Allow**. The browser keeps its own key, so this is asked once per browser. These two prompts are the only taps.
4. The page shows each step and its result as text. It ends with the tablet's restart.

**In Firefox or any browser without WebUSB**, use the command line. Install Google's platform tools (they bring `adb`; `curl` is needed too). On the **Set up tablet** page, open **Command line (Firefox)** and press **Create setup code** (in the Set up or Update the companion tab, for that operation): the page shows a one-time setup code (once, valid 30 minutes) and the command. To set up several tablets at once, press it again for each: earlier codes keep working (up to 10 open). Download `libreboox-setup.sh` from the page, plug the tablet in, and run:

```sh
LIBREBOOX_SETUP_CODE=<code> sh libreboox-setup.sh https://libreboox.example.org setup
```

Passing the code in the environment keeps it out of the process list. The form `sh libreboox-setup.sh https://libreboox.example.org <code> setup` works too. The script does the same steps and prints each one. Allow on the tablet is asked once per computer. The script is a POSIX `sh` script and is tested on Linux; macOS and the BSDs are untested.

**What happens**, in order: check (Android version, free space, whether PowerSync is installed, even disabled); install the companion; grant what it needs; provision (the companion enrolls and connects with a one-time enrollment code that never touches the tablet's screen); disable the BOOX shop and app store; finish. libreboox keeps the companion's version and when setup last finished (shown on the Devices page), nothing else. Running setup again does no harm, so an unplugged cable is fixed by starting over.

**Finish.** The tablet restarts, because the BOOX apps take their new endpoints only after a restart. The companion switches USB debugging off after that restart. The page then waits up to 5 minutes for the tablet to sign in to libreboox or use its account again and shows "Tablet signed in" or what to check. If the companion cannot switch it off, it shows "USB debugging is still on: turn it off in Developer options": do that. After a failed run the page also says USB debugging is still on.

**Update the companion.** Update libreboox to a release that bundles the newer companion (same key; section 8), open **Set up tablet**, choose **Update the companion**, plug the tablet in, press the button. The connection to libreboox stays. The tablet restarts afterwards, and USB debugging is off again after that.

**Going back.** There is one way back, in the libreboox app on the tablet (the companion): **Unenroll** disconnects the tablet from libreboox, restores the BOOX settings (the cluster entry) and removes the device from libreboox. It also switches the companion's filter off (section 10). Then uninstall the companion (Settings, Apps). The BOOX shop and app store stay disabled: re-enable them by hand if you want them (Settings, Apps, the app, **Enable**). Do it before a firmware update (section 11), and switch off any other blocker of BOOX hosts (section 10) first.

**If the tablet does not connect:**

| Symptom | Fix |
|---|---|
| The tablet is not in the browser's list | USB debugging is off (Developer options), or the cable only charges. Try another cable or port. |
| "Close other programs using the tablet" | An adb server on this computer holds it. Run `adb kill-server`, then press the button again. |
| Linux: access denied | Add the udev rule below, then unplug and plug the tablet in again. |
| Nothing happens after choosing the tablet | It waits for Allow on the tablet's screen. If the prompt never came, switch USB debugging off and on. |
| "USB debugging is still on" | Turn it off in Developer options. |
| "The libreboox app (the companion) is not installed …" or frozen | BOOX froze it. Run setup again; it enables the companion. |
| "Open the libreboox app on the tablet (the companion), press Unenroll" | The companion holds a leftover or broken connection (or libreboox no longer knows the tablet). Press **Unenroll** in the companion, then run setup again. |
| "PowerSync is installed" | Uninstall PowerSync (Settings, Apps), then run setup again. |
| The restart failed | The tablet stayed on. Restart it by hand; the companion switches USB debugging off after that. |

**Linux udev rule.** The tablet's USB vendor id is `18d1` (check with `lsusb`). Give the logged-in user access:

```sh
printf 'SUBSYSTEM=="usb", ATTR{idVendor}=="18d1", TAG+="uaccess"\n' | sudo tee /etc/udev/rules.d/51-libreboox-tablet.rules
sudo udevadm control --reload-rules && sudo udevadm trigger
```

`uaccess` (systemd-logind) grants the user at the keyboard access without a group. On a system without it, use a group instead: `SUBSYSTEM=="usb", ATTR{idVendor}=="18d1", GROUP="plugdev", MODE="0660"`, add yourself to `plugdev` (create the group if it does not exist) and log in again. Then unplug and plug the tablet in.

USB setup is the only way to connect a tablet: the companion has no form for an address or a code. A tablet that was wiped is set up again the same way; it may show up as a new device row, so **Remove** the old one on the Devices page.

## 10. Blocking BOOX hosts

**Two levels.** Choose the one you want; both are supported.

- **Own cloud** (sections 1–9, nothing more): libreboox replaces the BOOX cloud. Account, sync, notes, library, templates, AI and the other cloud services go to your server, set up by the companion through the cluster entry. No extra software on the tablet, no root. The tablet still contacts some hosts on its own: BOOX's time server and connectivity check (accepted: they show BOOX the IP address and when the tablet goes online), handwriting recognition's licence check after you turn it on, the addresses built into the apps (server discovery, Onyx's static files, the launcher's extra connectivity check) and, when you use them, the speech, OCR and translation engines. Google's services are Android's, not BOOX's, and stay as they are.
- **Locked down** (this section on top): the companion's filter stops the built-in addresses and engines on libreboox's block list, and any hosts you add yourself. It is part of the companion: no second app, no root. It is off after setup; you turn it on in the companion (**Turn BOOX filter on**). Two IP addresses built into the apps (endpoints.md, Hosts) cannot be stopped by a DNS filter, only by a firewall that filters addresses. Time server, connectivity check and handwriting recognition are left off the list on purpose; add them as your own entries if you want them stopped too. Then the tablet gets no network time from BOOX, and Android may show the Wi-Fi as without internet.

**Why.** Once the companion is connected, the BOOX apps reach libreboox through the cluster entry, not BOOX's servers. Some hosts are built into the apps instead (server discovery, Onyx's static files, test servers) and some engines call third parties directly (ByteDance speech, Baidu speech, OCR and translation). Blocking them makes sure nothing leaves the tablet for BOOX or those engines. The hosts the cluster entry sends to libreboox are not on the list, and neither are third parties you choose to use (cloud storage, a translation engine): the list stays minimal.

**The companion's filter.** It blocks exactly the hosts on libreboox's block list plus your own entries, and nothing else: no ad lists, no allow list, no statistics. A listed name and all its subdomains get no address (`0.0.0.0` or `::`), so the apps cannot connect. It works through Android's VPN slot, but only DNS lookups go through it; all other traffic stays outside, and no root is needed. If the companion stops, Android drops the filter and the tablet's normal DNS is back: the tablet never loses its internet because of the filter. libreboox itself still runs no DNS service (no port 53, no resolver on the server); the filtering happens on the tablet.

1. **Turn it on** in the companion (the libreboox app on the tablet): its home screen shows the **BOOX filter** panel with the filter's state and one button, **Turn BOOX filter on** (the same panel is on **Check connections**). USB setup has already allowed the VPN, so no consent dialog appears. Tablets set up before the filter existed: run USB setup again once (section 9), or tap **Allow and turn on** and accept Android's one-time dialog. The filter then starts again by itself after a restart, as long as it is on.
2. **Your own entries.** On **Integrations, Tablet**, **Your blocked hosts**: one host per line. An entry blocks that name and all its subdomains; a leading `*.` is accepted and means the same. IP addresses and the host of this libreboox are refused (never block your libreboox host). The entries are private: they are not in `/blocklist.txt`. The companion fetches the list and your entries from libreboox when it opens, when you check connections and when you switch the filter on, and keeps the last one it got, so the filter works offline and after a restart.
3. **Together with a VPN such as WireGuard.** Android allows one VPN at a time. While another VPN app (WireGuard, for example) is connected, the filter is paused: the companion says "paused, another VPN is active", and BOOX hosts are not blocked until that VPN disconnects. The filter then resumes by itself. The companion never sets itself as the always-on VPN, so other VPN apps can always start. If Android asks for consent again after the other VPN, the panel says the filter needs Android's permission and shows **Allow and turn on**.
4. **Check connections** shows at a glance whether it works: the state of the filter, one verdict, the problems by name, and folded lists of what is blocked, what goes to libreboox, your entries, and what is accepted as not filtered. The verdict comes from lookups measured on the tablet, never from the filter's state alone. **Integrations, Tablet**, **Measured on the tablet** keeps the last measurement per tablet, with your entries included.

**What the filter does not cover.**

- Apps that bring their own encrypted DNS (DNS over HTTPS or TLS) bypass it. Android's Private DNS set to a host name does the same; Check connections lists it as a problem.
- The two IP addresses built into the apps (endpoints.md, Hosts) need no lookup, so no DNS filter sees them. The overview lists them as not filtered and does not contact them.
- Answers are cached. After you switch the filter on, an app that looked a host up earlier may still connect until the cached answer runs out (its TTL, usually minutes); a restart of the app, or of the tablet, clears it.

**Another blocker.** You can still block with a firewall or DNS blocker of your choice instead of, or on top of, the filter. libreboox publishes the list in two formats, the same for every libreboox:

- `https://<your libreboox>/blocklist.txt`: one host per line (for DNS blockers and firewalls that take a domain list).
- `https://<your libreboox>/blocklist-hosts.txt`: hosts-file format, `0.0.0.0 <host>` per line.

Both are linked on **Integrations, Tablet** and kept in the repository under [`docs/blocklist/`](blocklist/); [endpoints.md](endpoints.md) (Hosts) says why each host is on it or not. Your own entries are not in them.

**How, with another firewall or DNS blocker:**

1. Add the list as a block list or subscription. If the app only imports files, download `blocklist.txt` (or `blocklist-hosts.txt` if it wants a hosts file) and import it.
2. Block exactly these host names. Do not widen them to whole domains such as `aliyuncs.com`: other services share those.
3. Never block your libreboox host. BOOX's time server (`ntp1.boox.com`) and connectivity check (`en-ntp.boox.com`) are not on the list: the BOOX launcher writes both settings back on every start, so the tablet keeps using them. They tell BOOX the tablet's IP address and when it goes online, nothing more; that is accepted. The launcher's own extra check addresses (`eu-ntp.boox.com`, `ntp.send2boox.com`, Huawei's and Xiaomi's) are on the list: a blocked check counts as "no login page", so blocking them is harmless.
   Handwriting recognition is a separate case: when you turn it on and agree, the notes app checks and activates the MyScript licence at `en-data.boox.com` directly, without a BOOX account, sending the model, firmware fingerprint, Wi-Fi MAC address and Android ID. That is your decision, so the host is not on the list.
4. Check: open **Requests** in libreboox after a sync. Calls that should reach libreboox still do; a blocked host shows up in your blocker's log, not in libreboox.
5. Measure on the tablet: in the companion, **Check connections**. It reads the cluster entry the tablet uses and the Private DNS settings, and for every host in [endpoints.md](endpoints.md) and every entry of yours looks it up and opens a connection to port 443 without sending anything. **Integrations, Tablet**, **Measured on the tablet** keeps the last one per tablet, each row with how it is handled (cluster entry field, config key and environment variable, block list). A listed host that is reachable is marked **Check**; a cluster entry field that does not point at libreboox is marked **Wrong**. A host the cluster entry covers is shown for information only: reachable is fine, as the apps go to libreboox. The same page lists the features behind the cluster entry and how libreboox answers each now (**Features through libreboox**).

**Before going back to stock.** Stock BOOX needs these hosts. **Unenroll** in the companion switches the filter off. If you use another blocker as well, switch it off before **Unenroll** or a firmware update on stock (section 11), and on again after setting up; the companion's filter you switch on again in the companion.

## 11. Firmware updates

libreboox answers the firmware's update check with 404, so the tablet never updates on its own. To update deliberately:

1. If you use another blocker of BOOX hosts (section 10), switch it off. The companion's filter is switched off by **Unenroll** in the next step.
2. Open the libreboox app on the tablet (the companion) and press **Unenroll**. The stock BOOX settings (the cluster entry) come back and libreboox removes the device.
3. Update the firmware in the tablet's settings, the BOOX way.
4. Set the tablet up again over USB (section 9: Devices, **Set up tablet**). If it shows up as a new device row, **Remove** the old one.
5. Switch the blocking on again: the companion's filter in the companion, another blocker in its own app.

## 12. Backup and restore

Open **Backup** in the owner pages. **Download backup** gives one .tar file. **Restore** takes such a file and replaces everything on the server with it.

### What is in the backup

- Books, notes, templates, reading progress, AI answers and the synced documents (everything Sync Gateway holds).
- Settings, including the AI keys and the WebDAV passwords, and the server's identity.

Not in the backup:

- Your sign-in: owner account, password, passkeys, API tokens and sessions.
- The tablets' pairing: devices, their grants and Sync Gateway's tablet sign-ins. Set the tablet up again after a restore.
- The AI capture folder, the templates download cache (`templates-cache/`; your templates are in the backup), the APKs, temporary files and `/etc/libreboox/config.toml`.

The file holds every note, the AI keys and the WebDAV passwords. Keep it as private as the server.

A backup made by a newer libreboox is refused: update the server first. An older one is migrated forward.

### Restore on a fresh install

1. Install libreboox (section 1) and sign in with the new password (section 5).
2. Open **Backup**, then upload the file under **Restore a backup**. libreboox checks it first and shows what it holds (date, host, version, books, templates, synced documents). Nothing changes yet. **Cancel** drops the file.
3. Check the summary, press **Restore…**, type `restore` and press **Restore**.
4. Wait. The page says "Restoring…" and updates by itself while libreboox restarts. Under systemd it starts again alone. Without systemd, start libreboox again by hand.
5. The page then shows the result. **Dismiss** removes it.
6. On the tablet, open the libreboox app and press **Unenroll**. Then on the server: Devices, **Set up tablet**.

Restore replaces and never merges. Your own sign-in stays as it is: you sign in as before.

Free space: the server needs about three times the backup's size on the disk that holds `/var/lib/libreboox`. The upload is refused when there is less.

### While it runs

The tablet is paused while the synced documents are replaced: it gets 503 and tries again later, and open sync connections end. The owner pages stay up. Do not run a backup and a restore at the same time; the second is refused.

If a restore fails, the server is as it was before and the Backup page says so with the reason. The tablets sign in again by themselves.

Behind nginx, the `location /backup/` block of section 3 must be in place; an older configuration cuts a large backup or restore after 60 seconds.

### Gaps

- Work done on the tablet after the last backup may miss pages or pictures. Back up regularly.
- A book or note deleted before the backup is not removed from a tablet that is paired afterwards: Sync Gateway sends a deletion only to accounts that existed when it was written.
- A new address works: no synced document holds the server's address (libreboox's own documents and the tablet's were checked), and the tablet's settings are made again at setup. See `docs/research/2026-12-16-stored-host-urls.md`.

### By hand

If the web app does not start, copy the directories. libreboox's data (`/var/lib/libreboox`: SQLite database and note blobs) and Sync Gateway's data (`/var/lib/sync-gateway/rosmar`) belong together: copy both, with both services stopped. Both units use a dynamic user, so the real directories are under `/var/lib/private/`.

```sh
systemctl stop libreboox sync-gateway
tar -C /var/lib/private -czf /root/libreboox-$(date -u +%Y%m%dT%H%M%SZ).tar.gz libreboox sync-gateway
tar -C /etc -czf /root/libreboox-etc-$(date -u +%Y%m%dT%H%M%SZ).tar.gz libreboox sync-gateway
systemctl start sync-gateway libreboox
```

To restore, stop both, replace both directories under `/var/lib/private/` from the same archive, and start both. This archive holds the sign-in and the device credentials too; keep it as private as the server.

`install.sh` backs up only libreboox's directory on an update, because an update does not touch Sync Gateway. Use **Download backup** before an update if you want both.

## 13. AI

The tablet's AI features run on your own OpenAI-compatible endpoint (any server that offers the OpenAI API). libreboox translates between the tablet and that endpoint. Until you set an endpoint, libreboox makes no outbound call. Then it calls only that endpoint's origin, and it follows no redirect and no proxy from the environment.

**Set up:** **Integrations**, **AI**. The Integrations overview shows the AI's state: Off (no endpoint), Failing, Needs a model (an endpoint but no feature has a model, so the tablet gets "not set up"), Working, or Not checked.

| Field | What to enter |
|---|---|
| Endpoints | Add one or more: **Address**, the base URL ending in `/v1` (libreboox adds `chat/completions`, `audio/transcriptions` and `models`; `http` works only for a host on your own network: private or loopback address, a single-label name, `.lan`, `.local`, `.home.arpa`, `.internal`, because the key is sent as `Authorization: Bearer`), **API key** (stored, never shown again; empty for an endpoint without a key) and an optional **Name** (the address's host otherwise). Each endpoint shows how many models it offers or why it failed, with **Refresh**, **Change key** (an empty field changes nothing), **Remove key** (with Undo) and **Remove** (with Undo). Adding an endpoint and changing a key wait until the endpoint has listed its models; the form says "Checking the endpoint…" meanwhile. An endpoint a feature or tablet model still uses cannot be removed. The same address cannot be added twice, and no two endpoints may be shown under one name (an endpoint without a name is shown as its host, so a second one on that host needs a name). Until an endpoint exists, the model sections say "Add an endpoint first." Anthropic works with the address `https://api.anthropic.com/v1` and a Claude Console API key: its model list gets the `anthropic-version` header it requires, and a list sent in pages is read to the end. |
| Chat model | Chat, the reading assistant, follow-up questions. Off: chat and the reading assistant are off; translation and book summary, which otherwise fall back to it, work only with their own model. |
| Images model | A vision model: reading questions with a picture of the page. |
| Other features | Translation and Book summary (default: same as Chat), Meeting minutes (default: same as Images), Transcription (default: off; needs `audio/transcriptions` with `verbose_json`). |
| Models on the tablet | Names in the tablet's model picker, each mapped to an endpoint's model; one is the default. None: the tablet shows one model, `libreboox` (the chat model). They answer only while a Chat model is set: with Chat Off the tablet's chat answers "not set up" whatever is picked, so the section says so and **Add a model** is off until a chat model is chosen. |
| Prompts | What each request is answered with. **Built-in prompts** (Reading, Writing, Asking, Document; chosen by the chat's type, Reading also for the reading assistant): text, a preview of what is sent, **Change** and **Reset to built-in** (with Undo). **Your prompts**: picked by name, the chat by the name the tablet sends or by the title at the start of the message (tapping a chip types its title), the reading assistant by the scene or highlight type; otherwise the built-in prompt. **Add a chat suggestion** (title and template; listed under a new chat after the tablet's refresh) and **Answer a tablet action** (choose the reader's For example or Deep analysis, the reading assistant, or another action seen from the tablet) add one; a name that exists is refused. **Edit** changes title, scene and template; scene `conversation` lists a prompt in the chat. **Fixed prompts** (translation, book summary, minutes) are shown as sent. **Seen from the tablet** lists the names the tablet sent and what each gets. libreboox adds only "Answer in" and the tablet's language (and, for the reading assistant, the book's text). Placeholders: `{author}`, `{book}`, `{text}`, `{lang}`, `{words}`. |

Every model is chosen from a list, grouped by endpoint: libreboox asks each endpoint for its models (`GET <address>/models`) when it is added or its key changes, when the page opens and the last list is older than 5 minutes, and on **Refresh**. A saved model the endpoint no longer lists stays chosen and is marked "(not offered now)". An endpoint that does not list its models offers nothing to choose.

**Coming from 2026.12.6.** The one endpoint, its key and the model names you had carry over unchanged when the settings load: libreboox keeps them as one endpoint (id `default`, shown by its address's host) and copies the key. The old text fields became dropdowns showing those models. The AI settings are saved again in the new form, so if you go back to 2026.12.6 it shows its AI settings as defaults (enter them again there). Only the old key stays as it was, until you change or remove that endpoint's key or remove the endpoint; then it is deleted too.

**What each feature needs**

| Feature on the tablet | Model | Notes |
|---|---|---|
| AI chat (reader "ask", notes "writing", dictionary "asking") | chat, or the picked tablet model | Answers stream. libreboox sends the tablet a keepalive every 20 s, so a slow model does not time out; 50 s with nothing at all from the endpoint ends the answer with "The AI endpoint did not answer." |
| Reading assistant | chat; images for a photographed page | Up to 3 follow-up questions. |
| Translation (provider ONYX, in the reader and the dictionary) | translation | At most 50 texts per call. With a translation model set up, ONYX is the only provider the tablet offers after its next sync; without one it also lists Bing, which does not work. |
| Book summary | summary | EPUB, PDF, TXT only (no MOBI, AZW3, DJVU, scanned PDFs). See below. |
| Meeting minutes | minutes (a vision model: it reads the handwritten pages) | Three options: Summary, To-dos, Decisions. |
| Transcription of recordings | transcription | At most 100 MiB per recording; at most 3 waiting. |
| Dictation (microphone key of the BOOX keyboard) | transcription | See below. Not confirmed on a tablet yet. |

**Not set up.** Without an endpoint, or with a feature's model empty, chat, reading, translation, minutes, book summary and transcription answer with code `100004` and the message "AI is not set up in libreboox." Lists, polls and uploads answer as before (refused; [endpoints.md](endpoints.md), AI). Conversations are stored either way.

**Errors on the tablet.** libreboox sends a sentence with every failure: "AI is not set up in libreboox." (code `100004`); "The AI endpoint did not answer.", "The AI endpoint refused the request." or, when it answered HTTP 429, "The AI endpoint is rate-limiting; try again later." (code `100008`). A failed job's sentence goes with its poll too: in the book summary's `errorMessage`, and in the answer's `message` for minutes and transcription, whose answers have no field for it. Whether and where the tablet shows these sentences is not confirmed yet (it may show its own text instead); the job list on the AI page always shows them.

**Stays off:** online text-to-speech (it calls a third party directly); live transcription in the notes app (shown only in the China cluster); sending minutes to WeChat or by mail; feedback (thumbs down). When generating minutes the tablet may ask to bind WeChat; no answer of libreboox is known to stop that. Dismiss it. The tablet test records whether it appears.

**Page OCR.** Makes the text of scanned pages selectable in the reader, with Tesseract on your server instead of an AI endpoint.
- Install Tesseract and the languages of your books on the server, for German and English on Debian or Ubuntu: `sudo apt install tesseract-ocr tesseract-ocr-deu tesseract-ocr-eng`. Then tick them on **Integrations**, **AI**, **Page OCR** and Save. The tablet does not say which language a page is in, so all ticked languages are tried on every page: fewer are faster and more accurate.
- On the tablet choose **Online Recognition** in the reader's OCR dialog. Its label says "Only Chinese and English"; that is fixed in the app, and the languages you ticked apply. The offline choice in the same dialog runs on the tablet and never asks libreboox.
- The tablet learns about it with its next sync. One page is read at a time, and a page that takes longer than 50 s fails. Printed text only: Tesseract does not read handwriting.
- The page image is deleted once it is read, and one left by a cancelled request with a later page, after an hour. The recognised text stays on the tablet; libreboox keeps none.

**Book summary.**
- The tablet uploads the book to libreboox with its own key, the files key. libreboox puts it in the `aliyunAI` document in Sync Gateway (in the format the tablet requires, which carries its own key, so treat it as readable; channels of your uid, which every enrolled tablet reads). Revoking a device replaces the key.
- Uploads: at most 128 MiB each and 2 GiB in all; when full the tablet gets "libreboox has no room for more books." Old books go after 7 days.
- The text is read in a separate process limited to 1 GiB of memory and 120 s. A book longer than about 1.9 million characters is refused ("This book is too long to summarise.").

**Dictation.** The microphone key of the BOOX keyboard, answered by your **Transcription** model.
- The tablet streams the microphone to libreboox, which splits the speech at the pauses and sends each piece to the model; silence is not sent. While you speak, the piece so far is sent again now and then for the text that shows meanwhile, so one minute of speech is a few minutes of audio for the model. A model that answers a few seconds of speech in under a second feels best. If your server loads the model only when it is asked, the first text after a break comes that much later; libreboox waits up to 90 seconds, but the tablet may give up sooner, so keep the model loaded if you can.
- Choose the language on the tablet; it starts with English. **Automatic** leaves it to the model, which is less reliable for short sentences.
- The tablet learns about it with its next sync after you choose the model. Nothing to change in nginx: the connection runs below `/replicate`.
- The address the tablet gets holds a key, which reaches the tablet like the files key does. Whoever learns it, for example from a reverse-proxy access log, can transcribe on your endpoint until a device revoke replaces it. libreboox keeps no audio and no text of a dictation.

**Transcription link.** When a transcription is done, the tablet fetches its result from `https://<your libreboox>/api/1/service/asr/result/<id>` without a token. The id is random (128 bits), but anyone who learns the link, for example from a reverse-proxy access log, can read that transcript for up to 7 days.

**Jobs.** Meeting minutes, book summaries and transcriptions run as background jobs in one queue: one at a time, in the order the tablet asked; the others wait (chat, reading and translation answer at once and do not queue). The **Jobs** list on the AI page shows every waiting or running job and the last 20: what it is (a book summary with its book), its state (Waiting, Running, Done, Failed), when it was asked, started and finished, what a waiting job waits behind, and why a job failed. It updates by itself. A restart fails the jobs that were waiting or running ("libreboox restarted.").

**Kept on the server.** Jobs, uploaded books and transcripts: 7 days. Conversations and their messages: until deleted on the tablet. Logs name the route and the error kind only, never a prompt, an answer or a key.

**Capture** (for checking what the tablet sends; section **Capture** on the same page):
- On for at most 24 hours. Every owner page shows a banner with the end (date and time, UTC) and **Turn off** while it runs; it says when capture is full, and goes when capture ends, without a reload.
- Writes one file a day, `<data_dir>/ai-capture/<YYYY-MM-DD>.jsonl` (owner-only, mode 0600): route, direction, status, a few headers, and bodies up to 256 KiB. The files hold your prompts, the AI's answers and the book text the tablet sends. Audio, books, images and uploads are noted by size only. Writing stops at 64 MiB ("Full").
- Keys, tokens, passwords, device ids and the values of other request headers are replaced by `[removed]`. The rule is broad and may hide more than needed, for example an OSS object `key`.
- The files are deleted when capture ends: on **Turn off** (with Undo for 10 seconds, which turns capture back on) and when the 24 hours are over (within a minute, or at the next start). Read them on the server while capture is on; there is no download. **Remove files** removes them earlier (with Undo).

## 14. Books

libreboox is the tablet's cloud library: books need no other server. **Integrations, Library** starts with a short Books line ("12 books · 2 from the tablet · 1 in the tablet's trash · 1 deleted"), the upload box and **Browse books**; the WebDAV import follows right below.

**Browse books** opens the **Books** dialog: every book, newest first, 50 per page, with a search field that filters as you type (any part of the title or file name, case does not matter) and **Deleted (n)** for the deleted WebDAV books. The dialog keeps its search, page and view through every action and upload; **Close** closes it.

**Adding books.**
- **Upload books** (or drop files on the box): EPUB or PDF, at most 512 MiB each, any number at once. A file over 512 MiB is refused in the browser before anything is sent. Each file is reported on its own; one bad file does not stop the others ("notes.txt: Not an EPUB or PDF file.", "Copy.epub: Already in the library as 'Snow Crash.epub'."). Uploading bytes that are being removed says so ("… which is being removed. Undo that in Browse books, or upload again in a minute."). Uploading the bytes of a deleted book brings it back as an upload. An uploaded book appears in the cloud library of every tablet signed in to this libreboox; a tap downloads and opens it.
- **From the tablet**: a book the tablet uploads to its cloud library ("upload to cloud") is stored by libreboox and reaches the other tablets. It shows as "From the tablet" within a minute, with **Download** only, until the tablet test has confirmed what such a record looks like. libreboox computes its SHA-256 and keeps its BOOX fingerprint, so the same bytes uploaded or imported again are reported as a duplicate, and the same book uploaded by two tablets is listed once.
- **Import from WebDAV** (optional, below): books from folders on a WebDAV server.

Identical content is added once, whatever its name or where it came from. Reading progress, handwriting and annotations are kept by libreboox and the tablets, never written into the book file.

**Sources.** A book can be held by several sources: files in listed WebDAV folders, and an upload (uploading the bytes of a WebDAV book adds one). The rule is "folder wins": a listed folder that holds a book keeps it in the library, and removing a folder with its books takes every book no listed folder still holds, uploaded or not.

**Each book** shows its title, file name and size, where it came from ("Uploaded here", "From the tablet", "WebDAV · <folder>", "+n" when more folders hold it, "Uploaded here · WebDAV · <folder>", "Kept from WebDAV · <folder>") and its state where that is not plain "In library" ("Waiting", "Not added: record already used on the tablet"). **Download** gives libreboox's copy of the file.
- **Delete** (every book except those the tablet uploaded) takes the book out of every tablet's cloud library and deletes libreboox's copy with its handwriting, notes and reading progress. The book leaves the list at once; the notice offers **Undo** for 6 seconds, and the deletion runs right after. Undo does not work once the tablet has deleted the same book for good. If Sync Gateway is not answering, the Books line says "Waiting to delete books." and the deletion is tried again every minute.
- A book whose Library record on the tablet is not libreboox's ("Not added: record already used on the tablet") is deleted on libreboox only: its copy goes, the tablet's record is left alone.
- **Deleting a book on the tablet** (**Delete** in its Library) moves it to the Library's trash on the tablet, from which it can be restored. libreboox keeps the book, its handwriting, notes and reading progress, and lists it as "In the tablet's trash"; a restore on the tablet brings it back and downloads it again. Only **Delete permanently** in the tablet's trash deletes the book on libreboox too, at the next minute's check and without Undo; a book the tablet uploaded itself then loses its files on libreboox as well (owner decision 2026-12-15, as the BOOX cloud does). **Delete** here works for a book in the tablet's trash too; the tablet then cannot restore it.
- A deleted book that a listed WebDAV folder holds is listed under **Deleted (n)**, so no check publishes it again. Nothing is deleted on WebDAV. **Publish again** starts a check at once that downloads the file from WebDAV and publishes it as a new book, without the old handwriting; if no listed folder has the file any more, nothing comes back. An entry no listed folder holds any more is forgotten after the next complete check of every folder. libreboox recognises a deleted book by its content: a file whose content later changes on WebDAV is a new book and is published. A deleted book no listed folder holds (an upload, a kept book) is gone.
- A book whose Library record on the tablet was not published by libreboox is left on the tablet. libreboox remembers the ids of the records it wrote, so a record the tablet rewrote without libreboox's `librebooxBook` field still counts as libreboox's.

To keep a copy of an annotated PDF elsewhere, share it from the tablet (Android **Share**, for example to KDE Connect).

### Import from WebDAV

Without a WebDAV account this is one line, **Import books from a WebDAV server**, and **Add account**. libreboox only reads from these folders (PROPFIND and GET). It never writes, moves or deletes there; deleting a book on the tablet leaves the WebDAV file alone.

- **WebDAV accounts**: **Add account** (Label, WebDAV address, User, app password; the dialog opens empty each time). Each account's **Edit** has **Test** (its result shows as a notice), **Replace password** and **Remove** (with Undo; refused while a folder uses the account, and the refusal shows in the dialog).
- **Folders**: **Add folders** opens the picker at the account's root, one level at a time, as a list of folders with icons. The path at the top starts at the account (the house icon) and goes back up; a click on a folder's row goes into it, and the box at its left ticks it; **This folder**, the first row, is the folder shown (not offered when the folder cannot be listed). Ticks stay while you move between folders and accounts and collect in a **Selected (n)** line under the list, each removable with ×. **Include subfolders** applies to every folder added; **Add n folders** adds them and starts a check at once (a refusal keeps the picker open with its ticks). A folder already listed shows "already listed" and cannot be ticked, but it can be opened to tick folders inside it. The picker only lists folders; it creates nothing. Each folder shows its account and path, "With subfolders" or "This folder only", its number of books, its last check ("Not checked yet" until the first) with what went wrong, and what was skipped there, with names ("Skipped: 2 larger than 512 MiB (a.pdf, b.pdf) · 1 not a valid EPUB/PDF (c.epub) · 3 same content as another file"). Its **Edit** switches Include subfolders (turning it on starts a check; a notice says what changed) and has **Remove…** (see Changes).
- **Include subfolders**: off reads only the files directly in the folder. On also reads every folder inside it, down to 10 levels and at most 10 000 folders and 10 000 books per folder; then the folder says which limit stopped it ("Stopped at 10 000 files.", "Stopped at 10 000 folders.", "Stopped at 10 levels of subfolders.") and the books found so far are used. Names starting with `.` are skipped.
- **Checked <time> · every n minutes**: **Change interval** sets 5 to 1440 minutes (default 30). **Check now** runs a pass at once. One pass runs at a time; it takes its lock per file, so removals, the tablet's books and uploads go ahead while it runs. Removing a folder stops a running check for it. While a check or a removal runs the line is refreshed every 3 seconds (every 30 seconds while removals wait for Sync Gateway); the books list reloads only when books changed.

**What is read.** Files ending in `.epub` or `.pdf`, any case. Everything else is ignored. Books show in one flat list; folders do not become shelves. A file over 512 MiB is skipped, and so is one that is not a valid EPUB or PDF, one the tablet uploaded already, or one whose book was deleted (listed under **Deleted (n)**); the folder card names them.

**Changes**
- A file whose content changes replaces its book: the new content is published, and the old book leaves the tablet within a minute, with its reading progress and annotations, unless another listed file or an upload still holds the old content (owner decision 2026-12-14).
- A file deleted, moved or renamed on WebDAV is forgotten after the next complete listing of its folder; a listing with an unreadable subfolder or a limit forgets nothing. Its book then goes the same way when nothing else holds it. A file moved within the account with the same size and ETag is recognised and not downloaded again; otherwise it is downloaded again and deduplicated by content. Checks of such books wait while a check runs, so a file moved into another listed folder keeps its book.
- **Remove…** on a folder offers two choices. **Remove folder, keep books** leaves its books in the library, kept on their own ("Kept from WebDAV"): they stay until deleted one by one, and a later removal of a parent folder does not take them. Its notice offers **Undo** (10 seconds), which lists the folder again as it was. **Remove folder and its books…** asks for the folder's name (the last part of its path, or the account's label for the account's root) and cannot be undone. It takes the books out of the tablet's Library within a minute or two ("Removing books…" until done) and deletes libreboox's copy and their annotations; a book that a folder still listed also holds stays, an uploaded one does not. Nothing is deleted on the WebDAV server. Adding the folder again brings the books back as new books, without the tablet's old handwriting.
- Otherwise libreboox keeps its own copy of every book until it is deleted (here, or for good on the tablet). The server needs disk space for the whole library.
- A file still being uploaded is skipped and tried again at the next check.
- libreboox never overwrites a record it did not create. If one is in the way, the book shows "Not added: record already used on the tablet". Taking a book off the tablet writes its record only over the version libreboox read; a change the tablet made in between is read again first.
- A file stored for a new book whose journal row never came (a crash in between) is deleted at start and hourly. Only files libreboox noted for that purpose are deleted; the tablet's own objects never are.
- libreboox cannot see books stored only on the tablet. The same book copied there by hand may appear twice.

While **Removing books…** shows, removals are running. If they cannot finish, the line says "Waiting to remove books." with the reason, and libreboox tries again every minute: "The sync service (Sync Gateway) is not answering; removals wait until it is back.", or "A step on this server failed (see the log); removals are tried again every minute."

## 15. Notes

Notebooks sync between the tablets and libreboox on their own (the notes app's cloud sync, through Sync Gateway); libreboox does not show them. The **Notes** row of the Integrations overview is only a cue that they are there: "6 notebooks on libreboox (12.4 MiB) · tablet "Go 10.3": 6 notebooks (as of 14:02 UTC)".

- **On libreboox**: the notebooks Sync Gateway holds, counted every minute from what changed (notebooks in the notes app's trash do not count), and the size of the notes' files libreboox stores.
- **Per tablet**: the companion counts the notebooks in the notes app (trash left out) when it opens and with **Check connections**, and sends only the numbers, never titles or content. "notebooks unknown" means the companion could not read the notes app; a tablet without a count is not listed.
- **"not all notes have synced yet"** (a warning): a tablet has counted more notebooks than libreboox holds for over an hour. Open the notes app on that tablet and check its sync.
- When Sync Gateway cannot be read, the row says why and shows the last count.

## 16. Sharing by QR code

In NeoReader, sharing a screenshot or a PDF exported from Markdown as a QR code puts the file on your libreboox. Whoever scans the code opens it without signing in, so the phone must be able to reach your libreboox.

- The link holds a random 256-bit token and works for 24 hours. Until then anyone who has it, for example from a reverse-proxy access log, can open that file and nothing else. It cannot be withdrawn earlier.
- Pictures and text open in the browser; other files are downloaded. Expired files are deleted within the hour.

If your libreboox is not reachable from outside, use a [bitvault](https://github.com/overcuriousity/bitvault) that is: enter its address under **Integrations → Sharing**, and its uploader password if it has one. Each shared file then becomes an unlisted paste there for 24 hours, and the code opens that page.

- Unlisted pastes are not encrypted: whoever runs or administers that bitvault can read the file.
- Its settings must offer `unlisted` pastes and an expiry of 24 hours. Saving checks this.
- Any address that opens it in a browser will do: libreboox adds `https://` and drops the path. If something is wrong, the message under the field says what, for example that there is no server with that name.
- When bitvault does not answer, sharing fails on the tablet. libreboox never makes a link of its own instead.

## 17. Sending files to the tablet

**Integrations → Send to tablet** takes any file up to 512 MiB. The tablet learns of it with its next sync and lists it in BooxDrop, which saves it in the tablet's `Push` folder: by itself during the first day, after that when you tap it. Every tablet of this libreboox gets it.

- Files stay on libreboox until you remove them there or delete them in BooxDrop. They are part of a backup.
- BooxDrop's transfer within your network needs no server and keeps working as before. Its remote access from outside and its WeChat transfer do not work with libreboox.

## Logs and privacy

- Keep the default log level in production. With `RUST_LOG=debug`, oc-kit's trace layer logs the URIs of requests the owner UI answers, unknown paths included, and those paths can carry account ids or keys.
- libreboox stores no request body, query, header value, device identifier or client address. The request record keeps only the method and a path template with ids collapsed. Exceptions: the AI features keep what section 13 lists, and AI capture writes bodies while it is on.
- Sync Gateway logs to the journal at warning level only, and writes no log files.

## Troubleshooting

| Symptom | Cause |
|---|---|
| `/replicate` answers 502 | nginx does not reach libreboox: is `libreboox.service` running on `127.0.0.1:8080`? |
| `/replicate` answers 503, sync fails | Sync Gateway is down or its database is not libreboox's; see the Status page and `journalctl -u sync-gateway`. |
| A book or notebook on the tablet shows a cloud with an exclamation mark; uploads over 1 MB fail (the tablet's log: `stream was reset`) | nginx refuses large uploads with 413: `location /` needs `client_max_body_size 0;` (section 3). `scripts/check-deploy.sh https://<host>` checks it. |
| Everything answers 421 | the `Host` nginx forwards is not `public_url`'s host name. |
| `sync-gateway` fails with "address already in use" | the package's `sync_gateway` service is running: the drop-in from step 2.3 is missing. |
