# Deployment guide

libreboox and Sync Gateway on one Linux server with systemd, nginx in front. One owner; the server is not shared with other users.

## What runs where

| Process | Listens on | Reachable from |
|---|---|---|
| nginx | 443 (and 80, which only redirects) | the internet |
| libreboox | `127.0.0.1:8080` | nginx |
| Sync Gateway, public API | `127.0.0.1:4984` | libreboox |
| Sync Gateway, admin API | `127.0.0.1:4985` | libreboox |
| Sync Gateway, metrics | `127.0.0.1:4986` | nobody uses it |

Open only 443 in the firewall. Port 80 is needed only if your certificate is issued over http (ACME http-01); otherwise keep it closed too.

No DNS service runs here: no port 53, no port 853, no resolver in libreboox. Blocking BOOX's own hosts is done on the tablet (RethinkDNS), as the companion's guide describes. The server needs only an ordinary DNS name (an A/AAAA record) for its host name.

The tablet reaches Sync Gateway only through libreboox's `/replicate`. nginx never proxies 4984 or 4985.

## 1. libreboox

From a release bundle, as root:

```sh
LIBREBOOX_PUBLIC_URL=https://libreboox.example.org sh install.sh --archive libreboox-<version>-x86_64-unknown-linux-musl-offline.tar.gz --system
```

This installs `/usr/local/bin/libreboox`, `/etc/libreboox/config.toml` and the hardened unit `libreboox.service` (dynamic user, data in `/var/lib/libreboox`), and starts it. Updates and rollback: see `AIRGAP.md` (next to this guide in `/usr/local/share/libreboox/`, and at the top of the source tree). The bundle's other files land in `/usr/local/share/libreboox/`.

From source, a static binary:

```sh
cargo zigbuild --release --locked --target x86_64-unknown-linux-musl --bin libreboox
```

(`cargo build --release --target x86_64-unknown-linux-musl` also works where a musl C compiler, `x86_64-linux-musl-gcc`, is installed; ring and SQLite need one. CI uses zig.)

Settings live in `/etc/libreboox/config.toml`; see `config.example.toml`. The file is world-readable, so it holds no secrets: put a secret in a root-only file and hand it over with `LoadCredential=` (see the comment in `libreboox.service`).

What the tablet uses (template source, the NTP host, the captive-portal address) is not in this file: set it in Integrations (web app). The old keys `templates_dir`, `ntp_hosts` and `captive_portal_url` are refused by `check-config`. Without a setting, NTP answers `ptbtime1/2/3.ptb.de` and the captive-portal address is `<public_url>/generate_204`.

**Template folder.** A "Folder on this server" must be readable by the service, which runs as a dynamic user with `ProtectHome=yes`: put it outside `/home`, `/root` and `/run/user`, and make it and its files world-readable, for example `/srv/libreboox-templates` with mode `0755` and the files `0644`. A folder under `/home`, or one only its owner can read, shows "The folder cannot be read". The Template Hub page and its files need no sign-in: every file in the chosen folder (on this server or in Nextcloud) can be fetched by anyone who knows the host name, so keep only templates there.

A Nextcloud account over plain `http` is accepted only for an address on your own network (loopback, private or link-local addresses, `localhost`, single-label names and names under `.lan`, `.local`, `.home.arpa` or `.internal`), because the app password goes along with every request. Use `https` for anything else. The first time the Template Hub opens with a Nextcloud folder, libreboox downloads every template before it can list them; with a large folder the notes app may show its retry page. The download continues, and a retry a little later shows the list.

## 2. Sync Gateway

libreboox needs Couchbase Sync Gateway **3.2.2 Community**, on rosmar (SQLite) storage. Other versions are untested.

1. Download the package from Couchbase and check it:

   ```sh
   base=https://packages.couchbase.com/releases/couchbase-sync-gateway/3.2.2
   curl -fsSLO $base/couchbase-sync-gateway-community_3.2.2_x86_64.deb       # or _x86_64.rpm, _aarch64.deb
   curl -fsSL $base/couchbase-sync-gateway-community_3.2.2_x86_64.deb.sha256 | sha256sum -c
   ```

2. Install it (`apt install ./couchbase-sync-gateway-community_3.2.2_x86_64.deb`, or `dnf install` the rpm). The binary lands in `/opt/couchbase-sync-gateway/bin/sync_gateway`.

3. Stop the package's own service, and keep it from ever starting again. The package enables and starts `sync_gateway` on every install and upgrade, with an in-memory database, listening on `:4984` on every interface. `install.sh --system` writes the drop-in below if it is missing; by hand:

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

   The file is root-only (0600). `deploy/sync-gateway.json.example` shows what it looks like. Run this again after changing `[app.gateway]` in libreboox's config, then restart Sync Gateway.

5. Install libreboox's unit for it and start it:

   ```sh
   install -m 0644 /usr/local/share/libreboox/sync-gateway.service /etc/systemd/system/
   systemctl daemon-reload
   systemctl enable --now sync-gateway
   ```

   It runs the package's binary with `--disable_persistent_config=true` (rosmar cannot keep a database defined over the REST API; the config file defines it) and with admin and metrics authentication off (rosmar cannot authenticate). Data is in `/var/lib/sync-gateway/rosmar`. It logs to the journal at warning level and writes no log files; the startup line "No log_file_path property specified" is expected.

6. The Status page in libreboox shows "Gateway admin" and "Database configured" as "Yes". libreboox waits for Sync Gateway on its own; until then replication answers 503 and everything else works.

**The admin API has no authentication.** Binding it to `127.0.0.1` is its only protection, plus the unit's IP filter (`IPAddressAllow=localhost`). Anyone with a shell on this server can read and change every note through it. That is accepted because the server has a single owner and no other users. Do not run this setup on a shared server.

## 3. nginx

```sh
cp /usr/local/share/libreboox/nginx.conf /etc/nginx/conf.d/libreboox.conf
```

Replace `libreboox.example.org` with the host name of `public_url`, set the certificate paths, then `nginx -t && systemctl reload nginx`.

What the template does:
- one TLS server for that host name; 80 redirects to 443;
- no body size limit and no request buffering, because note blobs (OSS PUT) are tens of MB and may go to any path; libreboox limits every other body itself;
- `/replicate` as a WebSocket upgrade with 1 h read and send timeouts and no buffering;
- `X-Forwarded-For` set to the connecting address, never passed through from the client; libreboox trusts it only from loopback (`trusted_proxies`).

libreboox sets HSTS and the other security headers itself; nginx adds none.

## 4. Check

From any machine:

```sh
bash /usr/local/share/libreboox/check-deploy.sh https://libreboox.example.org
```

It needs no credentials and checks: the TLS certificate, `/generate_204` → 204, HSTS, a refused BOOX route answering in the BOOX JSON envelope, `/replicate` without credentials → 401 (a 502 means nginx does not reach libreboox), the owner UI sending a signed-out browser to sign-in, and Sync Gateway's ports 4984, 4985 and 4986 closed on the public host name. Run on the server itself, it also fails if the package's `sync_gateway` service is running. Each run adds one "refused" row (`GET /api/1/apks`) to the request record.

## 5. First sign-in

The first start creates the account `owner` and writes its password to a file only libreboox's service user can read (the journal only names the file):

```sh
sudo cat /var/lib/libreboox/initial-owner-password
```

Sign in at `https://libreboox.example.org/`. Under Account you can add a passkey. Then replace the first password with `owner-password` (below): that also deletes the file. If the password is lost, set a new one the same way. Sign-ins made before a reset stay signed in. This runs inside the service's sandbox as the service's own dynamic user (`User=libreboox`), so it uses the service's data and works while libreboox runs:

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

## 7. Connecting the tablet

On the Devices page, **New enrollment code** shows a single-use code, valid for 10 minutes. On the server, `libreboox enroll-code` prints one too (run it like `owner-password` above).

The code goes into libreboox Companion on the tablet. The companion, its adb setup script and the RethinkDNS checklist live in the `libreboox-companion` repository, whose guide covers connecting, firmware updates and disconnecting. It is not published yet.

Re-enrolling after a wipe adds a new device row; revoke the old one on the Devices page.

## 8. Firmware updates

libreboox answers the firmware's update check with 404, so the tablet never updates on its own. To update deliberately: in the companion, **Return** (the stock BOOX settings come back), update the firmware, then reconnect with a new enrollment code. The companion's guide has the steps.

## 9. Backup and restore

libreboox's data (`/var/lib/libreboox`: SQLite database and note blobs) and Sync Gateway's data (`/var/lib/sync-gateway/rosmar`) belong together: copy both, with both services stopped. Both units use a dynamic user, so the real directories are under `/var/lib/private/`.

```sh
systemctl stop libreboox sync-gateway
tar -C /var/lib/private -czf /root/libreboox-$(date -u +%Y%m%dT%H%M%SZ).tar.gz libreboox sync-gateway
tar -C /etc -czf /root/libreboox-etc-$(date -u +%Y%m%dT%H%M%SZ).tar.gz libreboox sync-gateway
systemctl start sync-gateway libreboox
```

To restore, stop both, replace both directories under `/var/lib/private/` from the same archive, and start both. The archive holds every note and the device credentials; keep it as private as the server.

`install.sh` backs up only libreboox's directory on an update, because an update does not touch Sync Gateway.

## Logs and privacy

- Keep the default log level in production. With `RUST_LOG=debug`, oc-kit's trace layer logs the URIs of requests the owner UI answers, unknown paths included, and those paths can carry account ids or keys.
- libreboox stores no request body, query, header value, device identifier or client address. The request record keeps only the method and a path template with ids collapsed.
- Sync Gateway logs to the journal at warning level only, and writes no log files.

## Troubleshooting

| Symptom | Cause |
|---|---|
| `/replicate` answers 502 | nginx does not reach libreboox: is `libreboox.service` running on `127.0.0.1:8080`? |
| `/replicate` answers 503, sync fails | Sync Gateway is down or its database is not libreboox's; see the Status page and `journalctl -u sync-gateway`. |
| Everything answers 421 | the `Host` nginx forwards is not `public_url`'s host name. |
| `sync-gateway` fails with "address already in use" | the package's `sync_gateway` service is running: the drop-in from step 2.3 is missing. |
