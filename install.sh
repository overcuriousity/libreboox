#!/bin/sh
# Installer for an oc app: first install, update and rollback under systemd, or the binary alone
# for one user. Never calls sudo; with --archive it never uses the network.
# bundle.sh fills in the app, version and repository below.

# Everything sits in main, called on the last line, so a cut-off download runs nothing.
main() {
  set -eu

  app=@APP@
  version=@VERSION@
  repo=@REPO@

  usage() {
    echo "Usage: install.sh [--archive FILE] [--system] [--prefix DIR] [--gateway-package FILE]" >&2
    exit 2
  }
  die() { echo "$*" >&2; exit 1; }
  say() { echo "$*"; }

  # Placeholders bundle.sh has not replaced, as in the template itself.
  baked() { case "$1" in @*@) return 1 ;; esac; }

  env_of() { eval "printf '%s' \"\${${envp}_$1:-}\""; }

  interactive() {
    [ "$(env_of ASSUME_DEFAULTS)" = 1 ] && return 1
    # stdin is the script itself under curl | sh, so questions go to the terminal.
    [ -t 0 ] || (true </dev/tty) 2>/dev/null
  }

  # ask VAR NAME PROMPT DEFAULT: ${envp}_NAME presets the answer and skips the question.
  ask() {
    ask_v=$(env_of "$2")
    if [ -z "$ask_v" ] && interactive; then
      printf '%s [%s]: ' "$3" "$4" >/dev/tty
      read -r ask_v </dev/tty || ask_v=""
    fi
    [ -n "$ask_v" ] || ask_v=$4
    eval "$1=\$ask_v"
  }

  # put_secret NAME VALUE: a root-only credential file, handed to the service with LoadCredential=.
  put_secret() {
    case "$1" in ''|*[!A-Za-z0-9_-]*) die "Invalid credential name: $1" ;; esac
    mkdir -p "$work/credentials"
    (umask 077 && printf '%s' "$2" >"$work/credentials/$1")
    echo "LoadCredential=$1:/etc/$app/credentials/$1" >>"$work/credentials.conf"
  }

  # The app's own first-install questions go here. Use `ask` with a preset name for each, as in
  # `ask host SMTP_HOST "SMTP host" ""`, which ${envp}_SMTP_HOST presets. Keep secrets out of the
  # config with `put_secret` (the config refers to them as file:///run/credentials/$app.service/NAME),
  # and append whole [sections] to "$staged", the config being written.
  ask_app() {
    :
  }

  fetch() {
    if ! baked "$app" || ! baked "$version" || ! baked "$repo"; then
      die "This copy of install.sh has no release baked in; pass --archive FILE."
    fi
    command -v curl >/dev/null 2>&1 || die "curl is needed to download the release; or pass --archive FILE."
    case "$(uname -m)" in
      x86_64|amd64) target=x86_64-unknown-linux-musl ;;
      aarch64|arm64) target=aarch64-unknown-linux-musl ;;
      *) die "No release build for $(uname -m)." ;;
    esac
    name="$app-$version-$target-offline.tar.gz"
    base="https://github.com/$repo/releases/download/v$version"
    say "Downloading $name"
    curl -fsSL --proto '=https' --proto-redir '=https' -o "$work/$name" "$base/$name" || die "Download failed: $base/$name"
    curl -fsSL --proto '=https' --proto-redir '=https' -o "$work/SHA256SUMS" "$base/SHA256SUMS" || die "Download failed: $base/SHA256SUMS"
    grep "  $name\$" "$work/SHA256SUMS" >"$work/sum" || die "SHA256SUMS does not list $name."
    (cd "$work" && sha256sum -c --quiet sum >/dev/null 2>&1) || die "Checksum mismatch: $name. The download is damaged or was altered."
    verify_provenance "$work/$name"
    archive="$work/$name"
  }

  verify_provenance() {
    mode=$(env_of VERIFY)
    [ "$mode" = 0 ] && { say "Skipping the provenance check (${envp}_VERIFY=0)."; return 0; }
    if command -v gh >/dev/null 2>&1 && gh auth status >/dev/null 2>&1 && gh api rate_limit --silent >/dev/null 2>&1; then
      gh attestation verify "$1" --repo "$repo" >"$work/attest.log" 2>&1 || {
        cat "$work/attest.log" >&2
        die "Provenance check failed for $(basename "$1"). Nothing was installed."
      }
      say "Provenance verified."
    elif [ "$mode" = 1 ]; then
      die "${envp}_VERIFY=1 needs gh, signed in and able to reach GitHub, to check provenance."
    else
      echo "Warning: gh is missing, not signed in or offline; provenance not checked. Set ${envp}_VERIFY=1 to require it." >&2
    fi
  }

  is_loopback_bind() {
    case "$1" in 127.*|'[::1]':*) return 0 ;; *) return 1 ;; esac
  }

  # stage_config BIND PUBLIC_URL: the example config with both values set, and companion_apk at
  # this prefix's share directory, in "$staged".
  stage_config() {
    awk -v bind="$1" -v url="$2" -v apk="$prefix/share/$app/companion.apk" '
      function rest() {
        if (!b) print "bind = \"" bind "\""
        if (!u && url != "") print "public_url = \"" url "\""
        b = u = 1
      }
      /^\[/ { rest() }
      !b && /^#? *bind *=/ { print "bind = \"" bind "\""; b = 1; next }
      !u && /^#? *public_url *=/ { if (url != "") print "public_url = \"" url "\""; else print; u = 1; next }
      /^#? *companion_apk *=/ { print "companion_apk = \"" apk "\""; next }
      { print }
      END { rest() }
    ' "$bundle/config.example.toml" >"$staged"
  }

  # with_unit_env CMD [ARG...]: runs CMD with the unit's Environment= and nothing else of root's.
  with_unit_env() {
    env_line=""
    [ -f "$unit" ] && env_line=$(systemctl show -p Environment --value "$app" 2>/dev/null || true)
    # systemctl show quotes each KEY=VALUE word shell-style, so eval splits them as the unit sees them.
    # env -i keeps root's own overrides out. The command goes behind the unit's words.
    (
      n=$#
      eval "set -- \"\$@\" $env_line"
      while [ "$n" -gt 0 ]; do set -- "$@" "$1"; shift; n=$((n - 1)); done
      exec env -i PATH="$PATH" "$@"
    )
  }

  # check_config BIN CONFIG: runs check-config with the unit's Environment=, sets cc_bind and cc_url.
  check_config() {
    cc_bin=$1
    cc_cfg=$2
    if ! with_unit_env "$cc_bin" check-config --config "$cc_cfg" >"$work/check.out" 2>&1; then
      return 1
    fi
    cc_bind=$(sed -n 's/^bind=//p' "$work/check.out")
    cc_url=$(sed -n 's/^public_url=//p' "$work/check.out")
    cc_apk=$(sed -n 's/^companion_apk=//p' "$work/check.out")
    [ -n "$cc_bind" ] && [ -n "$cc_url" ]
  }

  # wait_healthy BIND PUBLIC_URL
  wait_healthy() {
    if command -v curl >/dev/null 2>&1; then
      port=${1##*:}
      addr=${1%:*}
      case "$addr" in 0.0.0.0) addr=127.0.0.1 ;; '[::]') addr='[::1]' ;; esac
      host=${2#*://}
      host=${host%%/*}
      deadline=$(($(date +%s) + 30))
      while [ "$(date +%s)" -lt "$deadline" ]; do
        # A proxy from the environment would answer for loopback, or not at all.
        curl -fsS --noproxy '*' -o /dev/null --max-time 2 -H "Host: $host" "http://$addr:$port/healthz" 2>/dev/null && return 0
        sleep 1
      done
      return 1
    fi
    # Without curl, Type=notify readiness is all there is.
    systemctl is-active --quiet "$app"
  }

  # The companion APK the USB setup installs, from the bundle. Replaced with a rename: a running
  # libreboox reads either the old file or the new one, never half of one. An update puts it in place
  # only once the new version runs, so a rollback leaves the old one with the old binary.
  # A failure only warns, with the command that finishes the job: the binary is in place already.
  install_companion() {
    [ -f "$bundle/companion.apk" ] || return 0
    ic_to="$prefix/share/$app/companion.apk"
    if mkdir -p "$prefix/share/$app" && install -m 0644 "$bundle/companion.apk" "$ic_to.new" &&
      mv -f "$ic_to.new" "$ic_to"; then
      return 0
    fi
    rm -f "$ic_to.new" 2>/dev/null || true
    ic_dir=$(basename "$bundle")
    echo "Warning: could not install the companion to $ic_to; the USB setup cannot install it until it is there." >&2
    if [ -n "$given_archive" ]; then
      echo "  Fix the cause, then run: tar -xzOf '$given_archive' '$ic_dir/companion.apk' >'$ic_to.new' && chmod 0644 '$ic_to.new' && mv -f '$ic_to.new' '$ic_to'" >&2
    else
      echo "  Fix the cause, then run this installer again (with ${envp}_FORCE=1 for --system)." >&2
    fi
    return 0
  }

  install_bin() {
    mkdir -p "$(dirname "$bin")" && install -m 0755 "$1" "$bin.new" && mv -f "$bin.new" "$bin"
  }

  # The unit names /usr/local/bin; point it at the chosen prefix.
  stage_unit() {
    sed "s|/usr/local/bin/|$prefix/bin/|g" "$bundle/$app.service" >"$work/unit"
  }

  sum_of() { sha256sum "$1" | cut -d' ' -f1; }

  summary() {
    say ""
    say "$app $version is running."
    say "  Address:  $cc_url"
    say "  Config:   /etc/$app/config.toml"
    say "  Status:   systemctl status $app"
    say "  Logs:     journalctl -u $app -f"
    say "  Gateway:  $gw_note"
    say "Next: nginx, as $prefix/share/$app/guide.md describes."
    show_owner
  }

  # The first start writes the owner's password to a root-only file; show it once, here on the
  # terminal (never in the journal). Changing it with `owner-password` deletes the file.
  show_owner() {
    pwfile="/var/lib/$app/initial-owner-password"
    n=0
    while [ ! -s "$pwfile" ] && [ "$n" -lt 10 ]; do sleep 1; n=$((n + 1)); done
    if [ -s "$pwfile" ]; then
      say ""
      say "Sign in at $cc_url"
      say "  User:     owner"
      say "  Password: $(cat "$pwfile")"
      say "  After signing in, add a passkey under Account, then replace this password (that deletes $pwfile):"
      say "    sudo systemd-run --pty --wait -p DynamicUser=yes -p User=$app -p StateDirectory=$app $bin owner-password --config /etc/$app/config.toml"
    else
      say "  Owner:    the password set earlier stays; for a new one:"
      say "    sudo systemd-run --pty --wait -p DynamicUser=yes -p User=$app -p StateDirectory=$app $bin owner-password --config /etc/$app/config.toml"
    fi
  }

  first_install() {
    staged="$work/config.toml"
    if [ -f "/etc/$app/config.toml" ]; then
      say "Keeping the existing /etc/$app/config.toml."
      cp "/etc/$app/config.toml" "$staged"
    else
      bind="" url="" # set by ask, through eval
      ask bind BIND "Listen address" 127.0.0.1:8080
      # libreboox needs an https public_url even on loopback: the tablet reaches it through nginx.
      ask url PUBLIC_URL "Public URL the tablet and browser use" ""
      while [ -z "$url" ]; do
        interactive || die "public_url is required; set ${envp}_PUBLIC_URL. Nothing was written."
        printf '%s: ' "Public URL the tablet and browser use" >/dev/tty
        read -r url </dev/tty || die "No public URL given. Nothing was written."
      done
      case "$bind$url$prefix" in *[\"\\]*) die "Quotes and backslashes are not allowed in bind, public_url or the prefix." ;; esac
      stage_config "$bind" "$url"
      ask_app
    fi
    check_config "$bundle/$app" "$staged" || {
      cat "$work/check.out" >&2
      die "check-config refused the config. Nothing was written."
    }

    install_bin "$bundle/$app"
    mkdir -p "/etc/$app"
    if [ ! -f "/etc/$app/config.toml" ]; then
      # World-readable because the service runs as a dynamic user; secrets go in as credentials.
      install -m 0644 "$staged" "/etc/$app/config.toml"
      say "Wrote /etc/$app/config.toml"
    fi
    if [ -f "$work/credentials.conf" ]; then
      install -d -m 0700 "/etc/$app/credentials"
      for f in "$work/credentials"/*; do
        install -m 0600 "$f" "/etc/$app/credentials/$(basename "$f")"
      done
      mkdir -p "/etc/systemd/system/$app.service.d"
      { echo "[Service]"; cat "$work/credentials.conf"; } >"/etc/systemd/system/$app.service.d/credentials.conf"
    fi
    stage_unit
    install -m 0644 "$work/unit" "$unit"
    sum_of "$unit" >"/etc/$app/.unit.sha256"
    # Before the first start, so libreboox finds the companion at once.
    install_companion
    systemctl daemon-reload
    if ! systemctl enable --now "$app" || ! wait_healthy "$cc_bind" "$cc_url"; then
      die "$app did not become healthy. See: journalctl -u $app -n 50"
    fi
  }

  backup() {
    mkdir -p "/var/backups/$app"
    chmod 0700 "/var/backups/$app"
    stamp=$(date -u +%Y%m%dT%H%M%SZ)
    bdir="/var/backups/$app/$stamp"
    n=1
    until mkdir "$bdir" 2>/dev/null; do
      [ -e "$bdir" ] || die "Cannot create $bdir; nothing changed; $old keeps running."
      n=$((n + 1))
      bdir="/var/backups/$app/$stamp-$n"
    done
    trap 'rm -rf "$bdir"; systemctl start "$app" || true; die "Interrupted during the backup; nothing changed."' INT TERM HUP
    # Stopped first so the SQLite files, WAL included, are consistent.
    systemctl stop "$app"
    # DynamicUser keeps StateDirectory under /var/lib/private.
    state=""
    for d in "/var/lib/private/$app" "/var/lib/$app"; do
      if [ -d "$d" ]; then state=$d; break; fi
    done
    if ! { cp -a "$bin" "$bdir/$app" && cp -a "$unit" "$bdir/$app.service" &&
      { [ ! -f "/etc/$app/.unit.sha256" ] || cp -a "/etc/$app/.unit.sha256" "$bdir/unit.sha256"; } &&
      { [ -z "$state" ] || cp -a "$state" "$bdir/state"; }; }; then
      rm -rf "$bdir"
      systemctl start "$app" || true
      die "Backup to $bdir failed; nothing changed; $old keeps running."
    fi
    # dash runs no EXIT trap on a fatal signal, so an interrupted update rolls back here.
    new_ran=0
    trap rollback INT TERM HUP
    say "Backed up to $bdir"
  }

  prune_backups() {
    find "/var/backups/$app" -mindepth 1 -maxdepth 1 -type d \( -name '????????T??????Z' -o -name '????????T??????Z-*' \) |
      LC_ALL=C sort -r | tail -n +3 | while read -r d; do
      rm -rf "$d"
    done
  }

  # Called as `... || rollback` or from a signal trap, so every step is checked by hand.
  # Signals are ignored from here on; rollback always ends the script.
  rollback() {
    trap '' INT TERM HUP
    rb_ok=1
    systemctl stop "$app" 2>/dev/null || true
    { cp -a "$bdir/$app" "$bin.new" && mv -f "$bin.new" "$bin"; } || rb_ok=0
    { cp -a "$bdir/$app.service" "$unit.old" && mv -f "$unit.old" "$unit"; } || rb_ok=0
    if [ -f "$bdir/unit.sha256" ]; then
      cp -a "$bdir/unit.sha256" "/etc/$app/.unit.sha256" || rb_ok=0
    else
      rm -f "/etc/$app/.unit.sha256" || rb_ok=0
    fi
    # Only a started new binary can have migrated the data.
    if [ "$rb_ok" = 1 ] && [ "$new_ran" = 1 ] && [ -n "$state" ]; then
      failed="$state.failed.$(basename "$bdir")"
      if mv "$state" "$failed"; then
        if cp -a "$bdir/state" "$state"; then
          say "The data the new version left is in $failed."
        else
          rm -rf "$state"
          mv "$failed" "$state" || true
          rb_ok=0
        fi
      else
        rb_ok=0
      fi
    fi
    systemctl daemon-reload || rb_ok=0
    if [ "$rb_ok" != 1 ]; then
      # Disabled so a reboot does not start a half-restored install.
      systemctl disable "$app" 2>/dev/null || true
      die "update to $version failed and rollback failed; the old version is in $bdir; restore it by hand (see AIRGAP.md). $app is stopped and disabled."
    fi
    systemctl reset-failed "$app" 2>/dev/null || true
    systemctl start "$app" || die "update to $version failed, rolled back to $old, but $old did not start. See: journalctl -u $app -n 50"
    die "update to $version failed, rolled back to $old. See: journalctl -u $app -n 50"
  }

  # Runs as `replace || rollback`, where set -e is off, so every step is chained.
  replace() {
    install_bin "$bundle/$app" && stage_unit || return 1
    new_sum=$(sum_of "$work/unit")
    cur_sum=$(sum_of "$unit")
    if [ "$(cat "/etc/$app/.unit.sha256" 2>/dev/null)" = "$cur_sum" ] || [ "$cur_sum" = "$new_sum" ]; then
      install -m 0644 "$work/unit" "$unit" && echo "$new_sum" >"/etc/$app/.unit.sha256" || return 1
    else
      install -m 0644 "$work/unit" "$unit.new" || return 1
      say "$unit was edited, so it stays; the new unit is $unit.new."
    fi
    systemctl daemon-reload
  }

  update() {
    check_config "$bundle/$app" "/etc/$app/config.toml" || {
      cat "$work/check.out" >&2
      die "check-config of $version refused /etc/$app/config.toml; nothing changed; $old keeps running."
    }
    backup
    replace || rollback

    new_ran=1
    if systemctl is-enabled --quiet "$app"; then
      systemctl restart "$app" || rollback
    else
      systemctl enable --now "$app" || rollback
    fi
    wait_healthy "$cc_bind" "$cc_url" || rollback
    trap - INT TERM HUP
    prune_backups || echo "Warning: could not prune old backups in /var/backups/$app." >&2
    say "Updated $app from $old to $version."
  }

  archive=""
  system=0
  prefix=""
  gw_pkg=""
  while [ $# -gt 0 ]; do
    case "$1" in
      --archive) [ $# -ge 2 ] || usage; archive=$2; shift 2 ;;
      --system) system=1; shift ;;
      --prefix) [ $# -ge 2 ] || usage; prefix=$2; shift 2 ;;
      --gateway-package) [ $# -ge 2 ] || usage; gw_pkg=$2; shift 2 ;;
      -h|--help) usage ;;
      *) echo "Unknown option: $1" >&2; usage ;;
    esac
  done
  if [ -z "$prefix" ]; then
    if [ "$system" -eq 1 ]; then prefix=/usr/local; else prefix="${HOME:-}/.local"; fi
  fi
  if [ -n "$archive" ] && [ ! -f "$archive" ]; then die "Archive not found: $archive"; fi
  # The archive the deployer passed (a downloaded one is gone when this script ends).
  given_archive=""
  if [ -n "$archive" ]; then
    case "$archive" in /*) given_archive=$archive ;; *) given_archive="$(pwd)/$archive" ;; esac
  fi
  if [ -n "$gw_pkg" ] && [ ! -f "$gw_pkg" ]; then die "Sync Gateway package not found: $gw_pkg"; fi
  if [ "$system" -eq 1 ] && [ "$(id -u)" -ne 0 ]; then
    die "Run as root for --system; this script never calls sudo."
  fi

  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  envp=$(printf '%s' "$app" | tr 'a-z-' 'A-Z_')
  [ -n "$archive" ] || fetch

  mkdir "$work/x"
  tar -C "$work/x" -xzf "$archive"
  set -- "$work/x"/*/
  [ $# -eq 1 ] && [ -d "$1" ] || die "The archive should contain exactly one directory."
  bundle=${1%/}

  if ! (cd "$bundle" && sha256sum -c --quiet SHA256SUMS) >"$work/sums.log" 2>&1; then
    bad=$(grep -v ': OK$' "$work/sums.log" | head -n 1 | cut -d: -f1)
    die "Checksum mismatch: ${bad:-SHA256SUMS}. The bundle is damaged or was altered."
  fi

  name=$(head -n 1 "$bundle/name")
  case "$name" in ''|*[!a-z0-9_-]*) die "The bundle names an invalid app: $name" ;; esac
  if baked "$app"; then
    [ "$name" = "$app" ] || die "The bundle is for $name, this installer for $app."
  else
    app=$name
    envp=$(printf '%s' "$app" | tr 'a-z-' 'A-Z_')
  fi
  bin="$prefix/bin/$app"
  [ -n "$gw_pkg" ] || gw_pkg=$(env_of GATEWAY_PACKAGE)
  if [ -n "$gw_pkg" ] && [ ! -f "$gw_pkg" ]; then die "Sync Gateway package not found: $gw_pkg"; fi

  # The couchbase-sync-gateway package enables its own sync_gateway service on every install and
  # upgrade, on every interface; this drop-in keeps it from ever starting. Ours is sync-gateway.
  quiet_package_gateway() {
    [ "$(env_of GATEWAY)" = 0 ] && return 0
    d=/etc/systemd/system/sync_gateway.service.d
    [ -f "$d/libreboox.conf" ] && return 0
    mkdir -p "$d"
    printf '%s\n' '# Written by libreboox install.sh: libreboox runs Sync Gateway as sync-gateway.service.' '[Unit]' \
      'ConditionPathExists=/nonexistent-libreboox-disabled' >"$d/libreboox.conf"
    systemctl daemon-reload
    say "Wrote $d/libreboox.conf: the package's own sync_gateway service never starts."
  }

  # Sync Gateway Community, the version libreboox is tested with. Couchbase's Community Edition
  # licence allows no redistribution, so no bundle carries it: an online install downloads it from
  # Couchbase, --archive takes it from --gateway-package or from next to the archive. Either way it
  # must match the SHA-256 pinned here (a .sha256 file next to the download proves nothing).
  gw_version=3.2.2
  gw_base=https://packages.couchbase.com/releases/couchbase-sync-gateway/$gw_version
  gw_sha256() {
    case "$1" in
      couchbase-sync-gateway-community_3.2.2_x86_64.deb) echo c231f481de0ae9262166a7b8c5159d1b455af9abfac44f9090e0c5916ba43472 ;;
      couchbase-sync-gateway-community_3.2.2_x86_64.rpm) echo 31d5c2ad1b2ec55b3873aeca6f5e62c332783ab29958d16ead091a305089833d ;;
      couchbase-sync-gateway-community_3.2.2_aarch64.deb) echo 50d939e297e1d85b18432397782b5116aeb57b4e5ab2e7a60c1999639897774f ;;
      couchbase-sync-gateway-community_3.2.2_aarch64.rpm) echo dd2bbbd57acacbd7a37f9a242fa94fb3265414423ef4eac9869e7fa7066fe02f ;;
      *) return 1 ;;
    esac
  }
  gw_home=/opt/couchbase-sync-gateway
  gw_conf=/etc/sync-gateway/$app.json
  gw_unit=/etc/systemd/system/sync-gateway.service
  gw_note="not set up"

  # gw_skip MESSAGE...: Sync Gateway stays as it is; the rest of the install stands.
  gw_skip() {
    echo "Sync Gateway: $1" >&2
    shift
    for l in "$@"; do echo "  $l" >&2; done
    gw_note="not set up; see the message above"
    return 1
  }

  # Sets gw_have to the installed Sync Gateway's version, empty when there is none.
  gateway_installed() {
    gw_have=""
    [ -e "$gw_home/bin/sync_gateway" ] || return 0
    gw_have=$(head -n 1 "$gw_home/VERSION.txt" 2>/dev/null || true)
    [ -n "$gw_have" ] || gw_have=unknown
  }

  # Installs the pinned package unless that version is there already.
  gateway_package() {
    gateway_installed
    case "$gw_have" in
      '') ;;
      "$gw_version"|"$gw_version"-*) say "Sync Gateway $gw_have is installed; keeping it."; return 0 ;;
      *) gw_skip "version $gw_have is installed, libreboox is tested with $gw_version; left as it is." \
        "libreboox's unit and config are not set up; docs/guide.md section 2 has the steps by hand." \
        "To silence this, set ${envp}_GATEWAY=0." ; return 1 ;;
    esac
    case "$(uname -m)" in
      x86_64|amd64) gw_arch=x86_64 ;;
      aarch64|arm64) gw_arch=aarch64 ;;
      *) gw_skip "Couchbase builds no $gw_version package for $(uname -m)."; return 1 ;;
    esac
    if command -v apt-get >/dev/null 2>&1 && command -v dpkg >/dev/null 2>&1; then
      gw_fmt=deb
    elif command -v dnf >/dev/null 2>&1 && command -v rpm >/dev/null 2>&1; then
      gw_fmt=rpm
    else
      gw_skip "this system has neither apt-get nor dnf; install Couchbase's package by hand as docs/guide.md section 2 describes."
      return 1
    fi
    gw_name=couchbase-sync-gateway-community_${gw_version}_$gw_arch.$gw_fmt
    gw_want=$(gw_sha256 "$gw_name")
    gw_file=$gw_pkg
    if [ -z "$gw_file" ] && [ -n "$given_archive" ] && [ -f "$(dirname "$given_archive")/$gw_name" ]; then
      gw_file="$(dirname "$given_archive")/$gw_name"
    fi
    if [ -z "$gw_file" ] && [ -n "$given_archive" ]; then
      gw_skip "--archive never downloads, and no $gw_name was given (--gateway-package) or found next to the archive." \
        "On a machine with network:" \
        "  curl -fsSLO --proto '=https' $gw_base/$gw_name" \
        "  echo '$gw_want  $gw_name' | sha256sum -c" \
        "Put it next to the archive (or pass it with --gateway-package FILE) and run this installer again:" \
        "  sh install.sh --archive '$given_archive' --system"
      return 1
    fi
    if [ -z "$gw_file" ]; then
      command -v curl >/dev/null 2>&1 || { gw_skip "curl is needed to download $gw_name."; return 1; }
      say "Downloading $gw_name from Couchbase"
      if ! curl -fsSL --proto '=https' --proto-redir '=https' -o "$work/$gw_name" "$gw_base/$gw_name"; then
        gw_skip "download failed: $gw_base/$gw_name" "Run this installer again later, or pass --gateway-package FILE."
        return 1
      fi
      gw_file="$work/$gw_name"
    fi
    if [ "$(sum_of "$gw_file")" != "$gw_want" ]; then
      gw_skip "$gw_file does not match the pinned SHA-256 of $gw_name ($gw_want); nothing installed." \
        "It is damaged, altered, or another file; libreboox needs $gw_name exactly."
      return 1
    fi
    # A copy under the work directory, with the name the package manager expects of a local file.
    if [ "$gw_file" != "$work/$gw_name" ]; then
      cp "$gw_file" "$work/$gw_name" || { gw_skip "cannot copy $gw_file to $work."; return 1; }
    fi
    say "Installing $gw_name"
    # --archive never touches the network: the package manager sees no repository, so it can only
    # take dependencies that are installed already.
    if [ "$gw_fmt" = deb ]; then
      set --
      if [ -n "$given_archive" ]; then
        mkdir -p "$work/apt-lists/partial"
        set -- -o "Dir::State::Lists=$work/apt-lists"
      fi
      DEBIAN_FRONTEND=noninteractive apt-get install -y "$@" "$work/$gw_name" >"$work/gw.log" 2>&1
    else
      # Couchbase's rpm carries no digests, which dnf and rpm refuse by default (Fedora 43: "no
      # digest"). The whole file matched the SHA-256 pinned above, a stronger check; rpm alone needs
      # no repository either. Its few dependencies (glibc, zlib, sh) are part of every install.
      rpm -i --nodigest --nosignature "$work/$gw_name" >"$work/gw.log" 2>&1
    fi
    gw_rc=$?
    gateway_installed
    case "$gw_rc:$gw_have" in
      0:"$gw_version"*) say "Installed Sync Gateway $gw_have." ;;
      *)
        tail -n 15 "$work/gw.log" >&2
        if [ "$gw_fmt" = deb ]; then gw_cmd="apt-get install ./$gw_name"; else gw_cmd="rpm -i --nodigest --nosignature $gw_name"; fi
        gw_skip "installing $gw_name failed (above)." "Fix the cause (a missing dependency?), then run $gw_cmd, and this installer again."
        return 1
        ;;
    esac
  }

  # Sync Gateway's config from libreboox's, written once; ${envp}_GATEWAY_RECONFIGURE=1 rewrites it.
  gateway_config() {
    if [ -f "$gw_conf" ] && [ "$(env_of GATEWAY_RECONFIGURE)" != 1 ]; then
      say "Keeping the existing $gw_conf."
      return 0
    fi
    rm -f "$gw_conf.new"
    if ! { install -d -m 0700 /etc/sync-gateway && chmod 0700 /etc/sync-gateway &&
      with_unit_env "$bin" gateway-configure --config "/etc/$app/config.toml" --out "$gw_conf.new" >"$work/gw.log" 2>&1 &&
      mv -f "$gw_conf.new" "$gw_conf"; }; then
      cat "$work/gw.log" >&2
      rm -f "$gw_conf.new"
      gw_skip "could not write $gw_conf." \
        "Fix the cause, then: $bin gateway-configure --config /etc/$app/config.toml --out $gw_conf"
      return 1
    fi
    say "Wrote $gw_conf"
    gw_changed=1
  }

  # libreboox's unit for Sync Gateway; an edited one stays, as with libreboox's own unit.
  gateway_unit() {
    [ -f "$bundle/sync-gateway.service" ] || { gw_skip "the bundle has no sync-gateway.service."; return 1; }
    gw_new=$(sum_of "$bundle/sync-gateway.service")
    gw_rec="/etc/$app/.sync-gateway-unit.sha256"
    gw_cur=""
    [ -f "$gw_unit" ] && gw_cur=$(sum_of "$gw_unit")
    if [ "$gw_cur" = "$gw_new" ]; then
      :
    elif [ -z "$gw_cur" ] || [ "$(cat "$gw_rec" 2>/dev/null)" = "$gw_cur" ]; then
      install -m 0644 "$bundle/sync-gateway.service" "$gw_unit" || { gw_skip "cannot write $gw_unit."; return 1; }
      say "Wrote $gw_unit"
      gw_changed=1
    else
      install -m 0644 "$bundle/sync-gateway.service" "$gw_unit.new" || true
      say "$gw_unit was edited, so it stays; the new unit is $gw_unit.new."
      systemctl daemon-reload
      return 0
    fi
    echo "$gw_new" >"$gw_rec" || true
    systemctl daemon-reload
  }

  # Starts (or, after a change, restarts) sync-gateway and waits for its admin API on loopback.
  gateway_start() {
    if systemctl is-active --quiet sync-gateway; then
      if [ "$gw_changed" = 1 ]; then systemctl restart sync-gateway || true; fi
      systemctl enable --quiet sync-gateway || true
    else
      systemctl enable --now sync-gateway || true
    fi
    gw_admin=$(sed -n 's/^ *"adminInterface": *"\([^"]*\)".*/\1/p' "$gw_conf" | head -n 1)
    [ -n "$gw_admin" ] || gw_admin=127.0.0.1:4985
    if ! command -v curl >/dev/null 2>&1; then
      if systemctl is-active --quiet sync-gateway; then
        gw_note="running (admin API on $gw_admin; not checked without curl)"
        return 0
      fi
      gw_skip "sync-gateway is not running. See: journalctl -u sync-gateway -n 50"
      return 1
    fi
    deadline=$(($(date +%s) + 60))
    while [ "$(date +%s)" -lt "$deadline" ]; do
      if gw_dbs=$(curl -fsS --noproxy '*' --max-time 2 "http://$gw_admin/_all_dbs" 2>/dev/null); then
        gw_dbs=$(printf '%s' "$gw_dbs" | tr -d '[]" ')
        gw_note="running; admin API answers on $gw_admin (database ${gw_dbs:-none})"
        say "Sync Gateway answers on $gw_admin."
        return 0
      fi
      sleep 1
    done
    gw_skip "sync-gateway did not answer on $gw_admin within 60 s. See: journalctl -u sync-gateway -n 50"
  }

  # Sync Gateway next to libreboox: package, config, unit, service. Never stops the install.
  gateway() {
    if [ "$(env_of GATEWAY)" = 0 ]; then
      gw_note="not set up (${envp}_GATEWAY=0)"
      return 0
    fi
    gw_changed=0
    gateway_package && gateway_config && gateway_unit && gateway_start
  }

  if [ "$system" -eq 1 ]; then
    version=$("$bundle/$app" --version 2>/dev/null | cut -d' ' -f2)
    [ -n "$version" ] || die "Cannot run $bundle/$app (wrong architecture, or $work is mounted noexec; set TMPDIR elsewhere)."
    unit="/etc/systemd/system/$app.service"
    if [ ! -f "$unit" ]; then
      first_install
      quiet_package_gateway
    else
      quiet_package_gateway
      [ -x "$bin" ] || die "$unit exists but $bin does not; restore it or remove the unit."
      old=$("$bin" --version 2>/dev/null | cut -d' ' -f2)
      [ -n "$old" ] || die "Cannot run $bin to read the installed version."
      force=$(env_of FORCE)
      if [ "$old" = "$version" ] && [ "$force" != 1 ]; then
        # Sync Gateway may be missing from an earlier run (an --archive without the package).
        gateway || true
        say "Sync Gateway: $gw_note"
        say "$app is already at $version; set ${envp}_FORCE=1 to reinstall."
        exit 0
      fi
      # Migrations ignore unknown ones, so an older binary would start quietly on a newer schema.
      # Versions are CalVer without pre-release suffixes, so sort -V orders them.
      if [ "$old" != "$version" ] && [ "$(printf '%s\n%s\n' "$old" "$version" | sort -V | head -n 1)" = "$version" ] && [ "$force" != 1 ]; then
        die "downgrade from $old to $version; set ${envp}_FORCE=1 to do it anyway."
      fi
      update
    fi
    gateway || true
  else
    install_bin "$bundle/$app"
    say "Installed $bin"
  fi

  doc="$prefix/share/$app"
  mkdir -p "$doc"
  for f in nginx.conf AIRGAP.md THIRD-PARTY-LICENSES config.example.toml guide.md sync-gateway.service \
    sync-gateway.json.example check-deploy.sh; do
    if [ -f "$bundle/$f" ]; then install -m 0644 "$bundle/$f" "$doc/$f"; fi
  done
  install_companion
  if [ -f "$doc/companion.apk" ]; then
    say "Companion for the USB setup: $doc/companion.apk"
    if [ "$system" -eq 1 ] && [ "${cc_apk:-}" != "$doc/companion.apk" ]; then
      echo "Warning: /etc/$app/config.toml has companion_apk = ${cc_apk:-(unset)}. Put this line in its [app] section:" >&2
      echo "  companion_apk = \"$doc/companion.apk\"" >&2
    elif [ "$system" -eq 0 ] && [ "$doc/companion.apk" != "/usr/local/share/$app/companion.apk" ]; then
      # User mode writes no config; libreboox's default is the system path.
      say "In the [app] section of the config you run $app with, set:"
      say "  companion_apk = \"$doc/companion.apk\""
    fi
  fi
  say "Reverse proxy template: $doc/nginx.conf"
  if [ "$system" -eq 1 ]; then
    summary
  else
    say "Sync Gateway is set up only with --system; for a user install see $doc/guide.md, section 2."
  fi
}

main "$@"
