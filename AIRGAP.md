# Airgapped install

Every release can be installed on a machine with no network access. Sync Gateway is a separate package; carry it across too, as [docs/guide.md](docs/guide.md) describes.

## What to carry across

Download these from the release page on a connected machine:

| File | Purpose |
|---|---|
| `quire-<version>-x86_64-unknown-linux-musl-offline.tar.gz` (or `aarch64`) | static binary, `install.sh`, systemd units for quire and Sync Gateway, nginx template, example configs, the guide, `check-deploy.sh`, licences, `SHA256SUMS` |
| `install.sh` | the installer, also inside each bundle |
| `SHA256SUMS` | checksums of the release files |
| `quire-<version>-src-vendored.tar.gz` | optional: source with every dependency vendored, to build without network |

Check the downloads before you carry them across:

```sh
sha256sum -c SHA256SUMS --ignore-missing
```

The release also carries build-provenance attestations. On a connected machine, check them with `gh attestation verify <file> --repo OWNER/quire`, where `OWNER/quire` is the repository the release came from.

## Install

With `--archive` the installer never uses the network. It never calls `sudo`.

For your user only, into `~/.local/bin`:

```sh
sh install.sh --archive quire-<version>-x86_64-unknown-linux-musl-offline.tar.gz
```

As a system service, run as root. This installs to `/usr/local/bin`, sets up a hardened systemd unit and creates `/etc/quire/config.toml`:

```sh
sh install.sh --archive quire-<version>-x86_64-unknown-linux-musl-offline.tar.gz --system
```

The installer checks every file against the bundle's `SHA256SUMS`. If any file has changed, it stops with "Checksum mismatch".

### Online install

On a machine that can reach GitHub, the installer downloads the bundle itself and checks it against the release's `SHA256SUMS`. For one release:

```sh
curl -fsSL https://github.com/OWNER/quire/releases/download/v<version>/install.sh | sudo sh -s -- --system
```

For the latest release, use `https://github.com/OWNER/quire/releases/latest/download/install.sh`. Leave out `sudo` and `--system` for a user install. Run the same command again to update: the latest URL moves to each new release.

## Update and rollback

Run the new release's `install.sh` the same way as the first install (`--system`, as root). It finds the installed service and updates it:

1. It runs the new binary's `check-config` against `/etc/quire/config.toml`. If that fails, nothing changes and the old version keeps running.
2. It stops the service and copies the binary, the unit and the state directory to `/var/backups/quire/<UTC timestamp>/`. The newest two backups are kept; older ones are deleted.
3. It replaces the binary. If you have not edited the unit, it replaces that too; otherwise your unit stays and the new one is written as `quire.service.new`. Drop-ins are never touched.
4. It restarts the service and waits for it to report ready and answer `/healthz`. If either fails, it restores the backup, starts the old version and exits non-zero with "update to X failed, rolled back to Y".

The installer refuses to install an older version over a newer one ("downgrade from Y to X"), because an older binary would start on a newer database schema. It also stops with "already at X" for the same version. `QUIRE_FORCE=1` overrides both.

The check runs as root, outside the service. It uses the unit's `Environment=` lines, so drop-in overrides count. It does not read `EnvironmentFile=`, and a secret file it cannot read (such as one under `/run/credentials/`) is skipped. A setting that comes only from there is first tested when the service starts, and a failure then triggers the rollback. A `_FILE` variable for a setting that is not a secret, such as `QUIRE__BIND_FILE`, must point at a file root can read, or the check fails.

After a rollback, the data the new version left is kept as `/var/lib/private/quire.failed.<backup name>`; delete it by hand once you no longer need it.

If the rollback itself fails, the installer leaves the service stopped and disabled and names the backup directory. To go back by hand, stop the service, then copy from a backup directory: `quire` to the installed binary (`/usr/local/bin/quire` by default, `<prefix>/bin/quire` with `--prefix`), `quire.service` to `/etc/systemd/system/`, and `state` to `/var/lib/private/quire` (`cp -a`, after moving the current one aside). Then run `systemctl daemon-reload` and `systemctl enable --now quire`.

## Installer variables

Set these in the environment of `sh install.sh`. Every question the installer asks has one, so it runs without a terminal.

| Variable | Effect |
|---|---|
| `QUIRE_FORCE=1` | reinstall the same version, or install an older one |
| `QUIRE_VERIFY` | unset: verify build provenance if `gh` is installed and signed in; `1`: require it; `0`: skip it. Only an online install verifies |
| `QUIRE_PUBLIC_URL` | the https address the tablet and browser use; required on a first install, and the example host is refused |
| `QUIRE_BIND` | the listen address, default `127.0.0.1:8080`; first install |
| `QUIRE_ASSUME_DEFAULTS=1` | take the defaults without asking, even with a terminal |

Without a terminal the installer takes the defaults. If a required value such as `public_url` is missing, it stops before writing anything.

## TLS on an airgapped network

quire never terminates TLS itself. By default it listens on `127.0.0.1:8080`, and nginx on the same machine serves https. 

Use either of these:
- A certificate from your local CA. This is best: browsers trust it once the CA is installed on each client.
- A self-signed certificate. Browsers will warn until each client trusts it.

```sh
openssl req -x509 -newkey rsa:3072 -sha256 -days 825 -nodes \
  -keyout /etc/ssl/private/quire.lan.key -out /etc/ssl/certs/quire.lan.pem \
  -subj "/CN=quire.lan" -addext "subjectAltName=DNS:quire.lan"
```

Keep secrets out of `config.toml`; it is world-readable so the service's dynamic user can read it. Put a secret in a root-only file and hand it to the service as a credential:

```sh
printf '%s' 'the-client-secret' | install -m 0600 /dev/stdin /etc/quire/oidc-secret
systemctl edit quire   # add: [Service] LoadCredential=oidc-secret:/etc/quire/oidc-secret
```

and in `config.toml`: `client_secret = "file:///run/credentials/quire.service/oidc-secret"`.

Then:
1. Copy `nginx.conf` from the bundle (also in `~/.local/share/quire/` or `/usr/local/share/quire/`) to `/etc/nginx/conf.d/quire.conf`. Replace `quire.example.org` and the certificate paths, then reload nginx.
2. Set the address users type in `/etc/quire/config.toml`:

   ```toml
   public_url = "https://quire.lan"
   ```

quire refuses to start if `public_url` is not https.

## Plain http

Not supported. The tablet's sign-in and sync tokens would cross the network in clear, and `check-config` refuses a `public_url` that is not https.

## Build from source without network

```sh
tar -xzf quire-<version>-src-vendored.tar.gz
cd quire-<version>
SQLX_OFFLINE=true cargo build --release --offline --locked -p quire
```

The archive's `.cargo/config.toml` points Cargo at the bundled `vendor/` directory. Fonts, icons and htmx are already inside the source tree.

## First start

On first start quire creates the account `owner` and logs its password once (`journalctl -u quire | grep 'shown once'`). To set a new one, run the command inside the service's sandbox as its own dynamic user (`User=quire`), so it uses the service's data directory and works while quire runs:

```sh
systemd-run --pty --wait -p DynamicUser=yes -p User=quire -p StateDirectory=quire \
  /usr/local/bin/quire owner-password --config /etc/quire/config.toml
```

Sync Gateway, nginx and the tablet: [docs/guide.md](docs/guide.md).
