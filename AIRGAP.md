# Airgapped install

Every release can be installed on a machine with no network access. Sync Gateway is Couchbase's package, which libreboox may not redistribute: carry it across next to the bundle (below), and `install.sh --system` installs it from there.

## What to carry across

Download these from the release page on a connected machine:

| File | Purpose |
|---|---|
| `libreboox-<version>-x86_64-unknown-linux-musl-offline.tar.gz` (or `aarch64`) | static binary, `install.sh`, systemd units for libreboox and Sync Gateway, nginx template, example configs, the guide, `check-deploy.sh`, `companion.apk` (the release-signed companion the USB setup installs), licences, `SHA256SUMS` |
| `install.sh` | the installer, also inside each bundle |
| `SHA256SUMS` | checksums of the release files |
| `libreboox-<version>-src-vendored.tar.gz` | optional: source with every dependency vendored, to build without network |

And from Couchbase, the Sync Gateway package for the target machine (for `--system`):

| Package | For |
|---|---|
| `couchbase-sync-gateway-community_3.2.2_x86_64.deb` | Debian, Ubuntu on x86_64 |
| `couchbase-sync-gateway-community_3.2.2_x86_64.rpm` | Fedora, RHEL on x86_64 |
| `couchbase-sync-gateway-community_3.2.2_aarch64.deb` | Debian, Ubuntu on aarch64 |
| `couchbase-sync-gateway-community_3.2.2_aarch64.rpm` | Fedora, RHEL on aarch64 |

```sh
curl -fsSLO --proto '=https' https://packages.couchbase.com/releases/couchbase-sync-gateway/3.2.2/couchbase-sync-gateway-community_3.2.2_x86_64.deb
```

`install.sh` checks it against the SHA-256 it pins (listed in [docs/guide.md](docs/guide.md), section 2) and refuses any other file. Put it in the same directory as the bundle, or name it with `--gateway-package FILE`. Without it, the install goes ahead without Sync Gateway and prints the commands that finish it; once the package is there, run the same `install.sh` command again (it sets up Sync Gateway even when libreboox is already at that version).

Offline, the package manager sees no repository, so the package's dependencies must be installed already: on Debian and Ubuntu `libc6`, `zlib1g`, `lsb-base` (on Debian 13, `sysvinit-utils` provides it) and `systemd`; on Fedora and RHEL glibc, zlib and `shadow-utils`. If one is missing, the installer shows the package manager's message; carry that package across and install it first.

Check the downloads before you carry them across:

```sh
sha256sum -c SHA256SUMS --ignore-missing
```

The release also carries build-provenance attestations. On a connected machine, check them with `gh attestation verify <file> --repo overcuriousity/libreboox`, where `overcuriousity/libreboox` is the repository the release came from.

## Install

With `--archive` the installer never uses the network. It never calls `sudo`.

For your user only, into `~/.local/bin`:

```sh
sh install.sh --archive libreboox-<version>-x86_64-unknown-linux-musl-offline.tar.gz
```

As a system service, run as root. This installs to `/usr/local/bin`, sets up a hardened systemd unit and creates `/etc/libreboox/config.toml`:

```sh
sh install.sh --archive libreboox-<version>-x86_64-unknown-linux-musl-offline.tar.gz --system
```

The installer checks every file against the bundle's `SHA256SUMS`. If any file has changed, it stops with "Checksum mismatch".

With `--system` it then sets up Sync Gateway: the package from next to the archive (or `--gateway-package FILE`), `/etc/sync-gateway/libreboox.json`, `sync-gateway.service`, started and checked on its loopback admin port. Details: [docs/guide.md](docs/guide.md), section 2.

### Online install

On a machine that can reach GitHub, the installer downloads the bundle itself and checks it against the release's `SHA256SUMS`. For one release:

```sh
curl -fsSL https://github.com/overcuriousity/libreboox/releases/download/v<version>/install.sh | sudo sh -s -- --system
```

For the latest release, use `https://github.com/overcuriousity/libreboox/releases/latest/download/install.sh`. Leave out `sudo` and `--system` for a user install. Run the same command again to update: the latest URL moves to each new release.

## Update and rollback

Run the new release's `install.sh` the same way as the first install (`--system`, as root). It finds the installed service and updates it:

1. It runs the new binary's `check-config` against `/etc/libreboox/config.toml`. If that fails, nothing changes and the old version keeps running.
2. It stops the service and copies the binary, the unit and the state directory to `/var/backups/libreboox/<UTC timestamp>/`. The newest two backups are kept; older ones are deleted.
3. It replaces the binary. If you have not edited the unit, it replaces that too; otherwise your unit stays and the new one is written as `libreboox.service.new`. Drop-ins are never touched.
4. It restarts the service and waits for it to report ready and answer `/healthz`. If either fails, it restores the backup, starts the old version and exits non-zero with "update to X failed, rolled back to Y".

The installer refuses to install an older version over a newer one ("downgrade from Y to X"), because an older binary would start on a newer database schema. It also stops with "already at X" for the same version. `LIBREBOOX_FORCE=1` overrides both.

The check runs as root, outside the service. It uses the unit's `Environment=` lines, so drop-in overrides count. It does not read `EnvironmentFile=`, and a secret file it cannot read (such as one under `/run/credentials/`) is skipped. A setting that comes only from there is first tested when the service starts, and a failure then triggers the rollback. A `_FILE` variable for a setting that is not a secret, such as `LIBREBOOX__BIND_FILE`, must point at a file root can read, or the check fails.

After a successful update, the installer sets up Sync Gateway if it is not installed yet (as on a first install); an installed Sync Gateway 3.2.2, its config and an edited unit stay as they are, and a changed config or unit restarts it.

The files in `/usr/local/share/libreboox/`, `companion.apk` among them, are replaced only after the new version runs healthy, so a rollback leaves the old companion next to the old binary. A running libreboox picks up a replaced `companion.apk` without a restart.

After a rollback, the data the new version left is kept as `/var/lib/private/libreboox.failed.<backup name>`; delete it by hand once you no longer need it.

If the rollback itself fails, the installer leaves the service stopped and disabled and names the backup directory. To go back by hand, stop the service, then copy from a backup directory: `libreboox` to the installed binary (`/usr/local/bin/libreboox` by default, `<prefix>/bin/libreboox` with `--prefix`), `libreboox.service` to `/etc/systemd/system/`, and `state` to `/var/lib/private/libreboox` (`cp -a`, after moving the current one aside). Then run `systemctl daemon-reload` and `systemctl enable --now libreboox`.

## Installer variables

Set these in the environment of `sh install.sh`. Every question the installer asks has one, so it runs without a terminal.

| Variable | Effect |
|---|---|
| `LIBREBOOX_FORCE=1` | reinstall the same version, or install an older one |
| `LIBREBOOX_VERIFY` | unset: verify build provenance if `gh` is installed and signed in; `1`: require it; `0`: skip it. Only an online install verifies |
| `LIBREBOOX_PUBLIC_URL` | the https address the tablet and browser use; required on a first install (asked for when not set) |
| `LIBREBOOX_BIND` | the listen address, default `127.0.0.1:8080`; first install |
| `LIBREBOOX_ASSUME_DEFAULTS=1` | take the defaults without asking, even with a terminal |
| `LIBREBOOX_GATEWAY=0` | set up no Sync Gateway (no package, drop-in, config or unit), for one of your own; `--system` only |
| `LIBREBOOX_GATEWAY_PACKAGE` | the Sync Gateway package file, like `--gateway-package FILE` |
| `LIBREBOOX_GATEWAY_RECONFIGURE=1` | rewrite `/etc/sync-gateway/libreboox.json` from libreboox's config and restart Sync Gateway; without it an existing file stays |

Without a terminal the installer takes the defaults. If a required value such as `public_url` is missing, it stops before writing anything.

## TLS on an airgapped network

libreboox never terminates TLS itself. By default it listens on `127.0.0.1:8080`, and nginx on the same machine serves https. 

Use either of these:
- A certificate from your local CA. This is best: browsers trust it once the CA is installed on each client.
- A self-signed certificate. Browsers will warn until each client trusts it.

```sh
openssl req -x509 -newkey rsa:3072 -sha256 -days 825 -nodes \
  -keyout /etc/ssl/private/libreboox.lan.key -out /etc/ssl/certs/libreboox.lan.pem \
  -subj "/CN=libreboox.lan" -addext "subjectAltName=DNS:libreboox.lan"
```

Keep secrets out of `config.toml`; it is world-readable so the service's dynamic user can read it. Put a secret in a root-only file and hand it to the service as a credential:

```sh
printf '%s' 'the-client-secret' | install -m 0600 /dev/stdin /etc/libreboox/oidc-secret
systemctl edit libreboox   # add: [Service] LoadCredential=oidc-secret:/etc/libreboox/oidc-secret
```

and in `config.toml`: `client_secret = "file:///run/credentials/libreboox.service/oidc-secret"`.

Then:
1. Copy `nginx.conf` from the bundle (also in `~/.local/share/libreboox/` or `/usr/local/share/libreboox/`) to `/etc/nginx/conf.d/libreboox.conf`. Replace `libreboox.example.org` and the certificate paths, then reload nginx.
2. Set the address users type in `/etc/libreboox/config.toml`:

   ```toml
   public_url = "https://libreboox.lan"
   ```

libreboox refuses to start if `public_url` is not https.

## Plain http

Not supported. The tablet's sign-in and sync tokens would cross the network in clear, and `check-config` refuses a `public_url` that is not https.

## Build from source without network

```sh
tar -xzf libreboox-<version>-src-vendored.tar.gz
cd libreboox-<version>
SQLX_OFFLINE=true cargo build --release --offline --locked -p libreboox
```

The archive's `.cargo/config.toml` points Cargo at the bundled `vendor/` directory. Fonts, icons and htmx are already inside the source tree. The source archive holds no companion APK: copy `companion.apk` from the offline bundle to the path `[app] companion_apk` names (default `/usr/local/share/libreboox/companion.apk`).

## First start

On first start libreboox creates the account `owner` and logs its password once (`journalctl -u libreboox | grep 'shown once'`). To set a new one, run the command inside the service's sandbox as its own dynamic user (`User=libreboox`), so it uses the service's data directory and works while libreboox runs:

```sh
systemd-run --pty --wait -p DynamicUser=yes -p User=libreboox -p StateDirectory=libreboox \
  /usr/local/bin/libreboox owner-password --config /etc/libreboox/config.toml
```

nginx and the tablet: [docs/guide.md](docs/guide.md).
