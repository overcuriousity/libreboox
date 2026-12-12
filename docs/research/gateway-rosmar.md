# Sync Gateway on rosmar: go/no-go (Task 0b)

Date: 2026-12-12. Image: `docker.io/couchbase/sync-gateway:3.2.2-community` (build 3.2.2-21, Ubuntu 22.04 base, podman 6.2.1 rootless).

## Result: GO, with two constraints

Sync Gateway 3.2.2 Community runs on rosmar (SQLite) storage. The fixture's go/no-go criteria all pass
(`fixtures/gateway/smoke.sh`, run twice, the second time after removing and recreating the container on the kept volume):

- database `neocloud` with the Alexandria sync function (guest disabled, shared bucket access) loads on rosmar;
- user `q_test` (channel `q_test`), session cookie, doc `{"user":"q_test","dbId":"q_test-1"}` written through the public API;
  a doc for another user is rejected by the sync function (403); guest access is 401;
- a 5 MB attachment is stored; admin `_changes` lists the doc;
- after a container restart the doc and the attachment are readable and the attachment SHA-256 matches (also after `down` + `up`
  on the same volume; user and docs persist);
- `GET /neocloud/_blipsync` on the public port with the session cookie and `Upgrade: websocket`, `Sec-WebSocket-Protocol: BLIP_3+CBMobile_3`
  (`curl --http1.1 -i -N --max-time 5`) answers `101` and echoes the subprotocol.

Smoke output (final run):

```
ok  database neocloud loaded on rosmar from config.json
ok  database creation over the admin REST API works (scratch db)
ok  guest access refused (401)
ok  user q_test created
ok  session created
ok  doc written rev=1-5f85be598262748736de2d6a88a0e9f8
ok  sync function rejects foreign user
ok  5 MB attachment stored
ok  admin _changes lists doc-...
ok  container restarted
ok  doc present after restart
ok  attachment sha256 matches after restart (...)
ok  _blipsync answers 101 with BLIP_3+CBMobile_3
smoke passed
```

The Couchbase Server CE fallback was not needed and was not built.

## Constraint 1: no persistent (REST-created) database config on rosmar in 3.2.2

The brief's `"disable_persistent_config": true` is not a startup-config field in 3.2.2. Bootstrap-format config with
`"server": "rosmar:///rosmar"` (also `rosmar:///rosmar/`, `file:///rosmar`, `rosmar:///rosmar/neocloud`) starts fine, but
`PUT /neocloud/` fails with 500:

```
couldn't save database config: bucket "neocloud" already exists at "rosmar:/rosmar/neocloud", will not open at "rosmar:/rosmar"
```

The database is created and then torn down; nothing survives. `walrus:` and `rosmar://host/...` URLs are rejected.
What works is the 3.2 equivalent: the CLI flag `--disable_persistent_config=true` (help text: "read all configuration from a legacy config file")
plus a legacy-format config file that defines the database (`databases.neocloud` with `server: "rosmar:/rosmar"`, `bucket`, `sync`,
`users.GUEST.disabled`). In that mode the REST `PUT /<db>/` still works but is not persisted, and a restart reloads only what is in the file.

Consequence for libreboox: `gateway-configure` cannot rely on Gateway persisting the db. Either it renders the legacy config file
(then restart/reload Gateway), or the service re-PUTs the db config on each start. The fixture takes the file route.
Since Task A6 `libreboox gateway-configure` renders that file (`gateway::render_config`, marker `libreboox-native-v1`);
`fixtures/gateway/config.json` is its output for the container (interfaces on 0.0.0.0), checked by a unit test.

## Constraint 2: no admin authentication on rosmar

With rosmar, the admin API refuses authenticated mode: `401 Authorization not possible with Walrus server. Either use Couchbase Server or
disable admin auth by setting api.admin_interface_authentication and api.metrics_interface_authentication to false.`
The legacy file has no keys for that, so the fixture passes `--api.admin_interface_authentication=false --api.metrics_interface_authentication=false`.
No admin credential file exists (the brief's generated credential is moot); the admin port 4985 is protected only by binding it to loopback
(host side `127.0.0.1:19768`; in a native deployment use `adminInterface: 127.0.0.1:4985`). Never expose 4985. Public API users still
authenticate normally (basic or session cookie).

Other notes: the data volume must be writable by uid 1000 (`sync_gateway`; with rootless podman, `:Z` on the volume works);
database files are `/rosmar/rosmar.sqlite3` (bootstrap) and `/rosmar/<bucket>/rosmar.sqlite3`; the `rosmar:/?mode=memory` example in
the image's `examples/serviceconfig.json` is the in-memory variant. `entrypoint.sh` is `exec sync_gateway --defaultLogFilePath=/var/log/sync_gateway "$@"`;
the image's default CMD is `/etc/sync_gateway/config.json` (a Couchbase Server config, unusable here).

## Fixture

- `scripts/gateway-fixture.sh up|down|status|restart`: container `libreboox-gateway-fixture`, volume `libreboox-gateway-rosmar`, ports
  `127.0.0.1:19767->4984`, `127.0.0.1:19768->4985`. `down` removes the container and keeps the volume (`podman volume rm libreboox-gateway-rosmar` to reset).
- `fixtures/gateway/config.json`: legacy-format startup file incl. the `neocloud` db and sync function.
- `fixtures/gateway/smoke.sh`: the go/no-go test above. Re-runnable (new doc id each run).

## How Couchbase ships Sync Gateway Community natively (for Task A11)

Taken from the image, where it was installed by the deb (`dpkg -l`: `couchbase-sync-gateway 3.2.2-21 amd64`, maintainer Couchbase,
Depends: `libc6 (>= 2.14), zlib1g, lsb-base, systemctl | systemd`; the rpm is `couchbase-sync-gateway` as well; the dpkg database was not
checked against an rpm, so confirm the rpm name and file name on Couchbase's download page):

- Install root `/opt/couchbase-sync-gateway/`: `bin/sync_gateway` (single static-ish Go binary), `examples/`, `service/`, `tools/sgcollect_info`, `LICENSE.txt`, `VERSION.txt`.
- `service/sync_gateway_service_install.sh` (run as root) renders a unit from `service/script_templates/systemd_sync_gateway.tpl`
  (`systemd_debian_sync_gateway.tpl` for Debian). Options: `--runas=sync_gateway --runbase=/home/sync_gateway --sgpath=/opt/couchbase-sync-gateway/bin/sync_gateway --cfgpath=/home/sync_gateway/sync_gateway.json --logsdir=/home/sync_gateway/logs`.
  The `sync_gateway` user must already exist. The default config file is rendered from `examples/serviceconfig.json`, which is
  `{"bootstrap":{"server":"rosmar:/?mode=memory"}}` in 3.2.2 (in-memory, nothing persists, so replace it).
- Unit shape (template): `Type=simple`, `User=sync_gateway`, `WorkingDirectory=/home/sync_gateway`, `LimitNOFILE=65535`, `Restart=on-failure`,
  `TimeoutSec=60`, `WantedBy=multi-user.target`, `ExecStartPre` mkdir/chown for logs and `data`,
  `ExecStart=/usr/bin/bash -c '${GATEWAY} --defaultLogFilePath "${LOGS}" ${CONFIG}'`. Service name `sync_gateway`.
- For libreboox's rosmar setup the unit must add `--disable_persistent_config=true --api.admin_interface_authentication=false --api.metrics_interface_authentication=false`
  and point at a legacy config with `adminInterface: 127.0.0.1:4985` (the container used 0.0.0.0 only because of port publishing).
  deploy/sync-gateway.service in Task A11 should be our own unit based on this template (own user, `ReadWritePaths` for the rosmar dir, hardening)
  rather than running Couchbase's install script.
