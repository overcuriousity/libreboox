#![allow(clippy::unwrap_used, clippy::expect_used)]

//! `scripts/bundle.sh` puts the companion APK into every offline bundle (covered by SHA256SUMS), and
//! `install.sh` (user mode, a temporary prefix) installs it to `<prefix>/share/libreboox/`, on the
//! first install and again on an update. Needs `sh`, `tar`, `sha256sum`. Uses the test-only fixture
//! APKs and a stand-in binary; nothing is built.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const TARGETS: [&str; 2] = ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"];
const VERSION: &str = "2026.12.99";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

fn run(c: &mut Command) -> String {
    let o = c.output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    assert!(o.status.success(), "{c:?}\n{text}");
    text
}

/// Runs bundle.sh with `apk` as the companion; returns the output directory.
fn bundle(dist: &Path, apk: Option<&Path>) -> std::process::Output {
    for t in TARGETS {
        let d = dist.join(format!("bin/bin-{t}"));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("libreboox"), "#!/bin/sh\necho \"libreboox 2026.12.99\"\n").unwrap();
    }
    let licences = dist.join("licences.txt");
    std::fs::write(&licences, "test licences\n").unwrap();
    let mut c = Command::new("sh");
    c.current_dir(root())
        .arg("scripts/bundle.sh")
        .args(["libreboox", VERSION])
        .arg(dist)
        .env("REPO", "example/libreboox")
        .env("SRC_ARCHIVE", "0")
        .env("LICENSES", &licences)
        .env_remove("COMPANION_APK");
    if let Some(apk) = apk {
        c.env("COMPANION_APK", apk);
    }
    c.output().unwrap()
}

#[test]
fn bundle_refuses_to_run_without_a_companion() {
    let dir = tempfile::tempdir().unwrap();
    let o = bundle(dir.path(), None);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("COMPANION_APK"));
    let o = bundle(dir.path(), Some(&dir.path().join("absent.apk")));
    assert!(!o.status.success());
}

#[test]
fn every_bundle_carries_the_companion_and_install_sh_installs_it() {
    let dir = tempfile::tempdir().unwrap();
    let dist = dir.path().join("dist");
    let apk = fixture("companion-debug.apk");
    let o = bundle(&dist, Some(&apk));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let want = std::fs::read(&apk).unwrap();

    for t in TARGETS {
        let name = format!("libreboox-{VERSION}-{t}");
        let x = dir.path().join(format!("x-{t}"));
        std::fs::create_dir_all(&x).unwrap();
        run(Command::new("tar").arg("-C").arg(&x).arg("-xzf").arg(dist.join(format!("out/{name}-offline.tar.gz"))));
        let b = x.join(&name);
        assert_eq!(std::fs::read(b.join("companion.apk")).unwrap(), want, "{t}");
        let sums = std::fs::read_to_string(b.join("SHA256SUMS")).unwrap();
        assert!(sums.lines().any(|l| l.ends_with("  companion.apk")), "{sums}");
        run(Command::new("sha256sum").current_dir(&b).args(["-c", "--quiet", "SHA256SUMS"]));
    }

    // install.sh, user mode, into a temporary prefix: first install, then an update with a new companion.
    let prefix = dir.path().join("prefix");
    let archive = dist.join(format!("out/libreboox-{VERSION}-x86_64-unknown-linux-musl-offline.tar.gz"));
    let install = |archive: &Path| {
        let mut c = Command::new("sh");
        c.arg(dist.join("out/install.sh"))
            .arg("--archive")
            .arg(archive)
            .arg("--prefix")
            .arg(&prefix)
            .env("LIBREBOOX_ASSUME_DEFAULTS", "1")
            .env("TMPDIR", dir.path());
        run(&mut c)
    };
    let text = install(&archive);
    let installed = prefix.join("share/libreboox/companion.apk");
    assert_eq!(std::fs::read(&installed).unwrap(), want);
    assert_eq!(std::fs::metadata(&installed).unwrap().permissions().mode() & 0o777, 0o644);
    assert!(text.contains(&installed.display().to_string()), "{text}");
    assert!(prefix.join("bin/libreboox").exists());
    // User mode writes no config: it says which line points libreboox at this companion.
    assert!(text.contains(&format!("companion_apk = \"{}\"", installed.display())), "{text}");
    // Sync Gateway is a system service; user mode points at the guide in one line.
    assert!(
        text.contains("Sync Gateway is set up only with --system") && text.contains("guide.md, section 2"),
        "{text}"
    );

    let next = fixture("same-key.apk");
    let dist2 = dir.path().join("dist2");
    let o = bundle(&dist2, Some(&next));
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    install(&dist2.join(format!("out/libreboox-{VERSION}-x86_64-unknown-linux-musl-offline.tar.gz")));
    assert_eq!(std::fs::read(&installed).unwrap(), std::fs::read(&next).unwrap(), "an update replaces it");
    let left: Vec<_> = std::fs::read_dir(prefix.join("share/libreboox"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".new"))
        .collect();
    assert!(left.is_empty(), "{left:?}");

    // A companion that cannot be put in place warns with the command that finishes the job; the rest
    // of the install stands.
    let blocker = prefix.join("share/libreboox/companion.apk.new/companion.apk");
    std::fs::create_dir_all(&blocker).unwrap();
    std::fs::write(blocker.join("x"), "x").unwrap();
    let o = Command::new("sh")
        .arg(dist.join("out/install.sh"))
        .arg("--archive")
        .arg(&archive)
        .arg("--prefix")
        .arg(&prefix)
        .env("LIBREBOOX_ASSUME_DEFAULTS", "1")
        .env("TMPDIR", dir.path())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{err}");
    assert!(err.contains("could not install the companion") && err.contains("tar -xzOf"), "{err}");
    assert!(err.contains(&archive.display().to_string()), "{err}");
    assert_eq!(std::fs::read(&installed).unwrap(), std::fs::read(&next).unwrap(), "the old one stays");
}

/// The config the system install generates names the companion at its prefix.
#[test]
fn the_generated_config_points_at_the_installed_companion() {
    let dir = tempfile::tempdir().unwrap();
    let staged = dir.path().join("config.toml");
    // stage_config, lifted out of install.sh's main (the system install needs root).
    let script = std::fs::read_to_string(root().join("install.sh")).unwrap();
    let start = script.find("  stage_config() {").unwrap();
    let end = start + script[start..].find("\n  }\n").unwrap() + 4;
    let body = &script[start..end];
    let sh = format!(
        "set -eu\napp=libreboox\nprefix=/opt/lb\nbundle={root:?}\nstaged={staged:?}\n{body}\nstage_config 127.0.0.1:8080 https://lb.example.net\n",
        root = root(),
        staged = staged
    );
    // bundle.sh copies config.example.toml into the bundle as is, so the repository root stands in.
    run(Command::new("sh").arg("-c").arg(sh));
    let cfg = std::fs::read_to_string(&staged).unwrap();
    assert!(cfg.lines().any(|l| l == "companion_apk = \"/opt/lb/share/libreboox/companion.apk\""), "{cfg}");
    assert!(cfg.lines().any(|l| l == "public_url = \"https://lb.example.net\""), "{cfg}");
    let c = libreboox::config::load(&staged).unwrap();
    assert_eq!(c.companion_apk, Path::new("/opt/lb/share/libreboox/companion.apk"));
}

/// `fetch-companion.sh`: CI tolerates an empty companion.lock, the release refuses it.
#[test]
fn companion_lock_empty_is_linted_but_refused_for_a_release() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("companion.lock");
    let script = root().join("scripts/fetch-companion.sh");
    let run_with = |arg: &str| {
        let o = Command::new("sh").arg(&script).arg(arg).env("LOCK", &lock).output().unwrap();
        (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
    };
    // The repository's own lock is accepted by CI's lint.
    let o = Command::new("sh").arg(&script).arg("--lint").current_dir(root()).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));

    std::fs::write(&lock, "# comment\nversion=\nurl=\nsha256=\ncert_sha256=\n").unwrap();
    assert!(run_with("--lint").0);
    let (ok, text) = run_with("--check");
    assert!(!ok && text.contains("is empty") && text.contains("release.sh"), "{text}");
    let (ok, text) = run_with(&dir.path().join("out.apk").display().to_string());
    assert!(!ok && text.contains("is empty"), "{text}");

    let good = format!(
        "version=2026.12.1\nurl=https://github.com/overcuriousity/libreboox-companion/releases/download/v2026.12.1/libreboox-companion-2026.12.1.apk\nsha256={}\ncert_sha256={}\n",
        "a".repeat(64),
        "b".repeat(64)
    );
    std::fs::write(&lock, &good).unwrap();
    assert!(run_with("--lint").0);
    assert!(run_with("--check").0);
    // Malformed lines are named as such, never taken for an empty lock.
    for (bad, says) in [
        (format!("{good}sha256 = {}\n", "a".repeat(64)), "line 5: not key=value"),
        (format!("{good}version=2026.12.2\n"), "version= appears twice"),
        ("version=\nurl=\nsha256=\n".to_owned(), "cert_sha256="),
        ("version= \nurl=\nsha256=\ncert_sha256=\n".to_owned(), "version="),
    ] {
        std::fs::write(&lock, &bad).unwrap();
        for mode in ["--lint", "--check"] {
            let (ok, text) = run_with(mode);
            assert!(!ok && text.contains(says) && !text.contains("is empty"), "{mode} {bad}: {text}");
        }
    }
    for bad in [
        good.replace("https://github.com", "http://github.com"),
        good.replace("/v2026.12.1/", "/v2026.12.2/"),
        good.replace(&"a".repeat(64), &"A".repeat(64)),
        good.replace(&"b".repeat(64), "bb"),
    ] {
        std::fs::write(&lock, &bad).unwrap();
        assert!(!run_with("--lint").0, "{bad}");
        assert!(!run_with("--check").0, "{bad}");
    }
}

/// The Sync Gateway packages install.sh pins: (file name, SHA-256), from its `gw_sha256`.
fn gateway_pins() -> Vec<(String, String)> {
    let script = std::fs::read_to_string(root().join("install.sh")).unwrap();
    script
        .lines()
        .filter_map(|l| l.trim().strip_prefix("couchbase-sync-gateway-community_"))
        .map(|l| {
            let (name, rest) = l.split_once(") echo ").unwrap();
            (format!("couchbase-sync-gateway-community_{name}"), rest.trim_end_matches(" ;;").to_owned())
        })
        .collect()
}

/// Couchbase's licence allows no redistribution, so install.sh downloads the package (or takes it
/// from the deployer) and checks it against a pin; the guide's steps by hand name the same pins.
#[test]
fn gateway_pins_cover_both_arches_and_formats_and_match_the_docs() {
    let pins = gateway_pins();
    let names: Vec<_> = pins.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "couchbase-sync-gateway-community_3.2.2_x86_64.deb",
            "couchbase-sync-gateway-community_3.2.2_x86_64.rpm",
            "couchbase-sync-gateway-community_3.2.2_aarch64.deb",
            "couchbase-sync-gateway-community_3.2.2_aarch64.rpm",
        ]
    );
    let guide = std::fs::read_to_string(root().join("docs/guide.md")).unwrap();
    let airgap = std::fs::read_to_string(root().join("AIRGAP.md")).unwrap();
    for (name, sum) in &pins {
        assert!(
            sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{name}: {sum}"
        );
        assert!(guide.contains(&format!("{sum}  {name}")), "guide.md lacks the pin of {name}");
        assert!(airgap.contains(name.as_str()), "AIRGAP.md lacks {name}");
    }
    // Nothing of it goes into a bundle.
    let bundle_sh = std::fs::read_to_string(root().join("scripts/bundle.sh")).unwrap();
    assert!(!bundle_sh.contains("couchbase-sync-gateway-community"));
}

/// Runs install.sh's Sync Gateway package step (lifted out of main; the system install needs root)
/// with a fake apt-get and dpkg on PATH. Returns (succeeded, output, apt-get's arguments).
fn gateway_package_step(dir: &Path, archive: Option<&Path>, pkg: Option<&Path>) -> (bool, String, String) {
    let script = std::fs::read_to_string(root().join("install.sh")).unwrap();
    let start = script.find("  gw_version=").unwrap();
    let end = script.find("  # Sync Gateway's config from").unwrap();
    let body = &script[start..end];
    let fake = dir.join("fakebin");
    std::fs::create_dir_all(&fake).unwrap();
    let home = dir.join("gw-home");
    // The fake apt-get "installs" the package: the binary and VERSION.txt appear.
    let apt = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >{log:?}\nmkdir -p {home:?}/bin && : >{home:?}/bin/sync_gateway && echo 3.2.2-21 >{home:?}/VERSION.txt\n",
        log = dir.join("apt.log"),
        home = home
    );
    for (name, text) in [
        ("apt-get", apt.as_str()),
        ("dpkg", "#!/bin/sh\nexit 0\n"),
        ("curl", "#!/bin/sh\necho curl must not run >&2\nexit 9\n"),
    ] {
        let p = fake.join(name);
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let arch = if std::env::consts::ARCH == "aarch64" { "aarch64" } else { "x86_64" };
    let sh = format!(
        "set -eu\napp=libreboox\nenvp=LIBREBOOX\nwork={work:?}\ngiven_archive={ga:?}\ngw_pkg={pkg:?}\n\
         say() {{ echo \"$*\"; }}\nsum_of() {{ sha256sum \"$1\" | cut -d' ' -f1; }}\n\
         uname() {{ echo {arch}; }}\n{body}\ngw_home={home:?}\ngateway_package\n",
        ga = archive.map(|a| a.display().to_string()).unwrap_or_default(),
        pkg = pkg.map(|a| a.display().to_string()).unwrap_or_default(),
    );
    let o = Command::new("sh")
        .arg("-c")
        .arg(sh)
        .env("PATH", format!("{}:{}", fake.display(), std::env::var("PATH").unwrap()))
        .output()
        .unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    (o.status.success(), text, std::fs::read_to_string(dir.join("apt.log")).unwrap_or_default())
}

#[test]
fn archive_mode_without_the_package_skips_with_the_commands_and_never_downloads() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("libreboox-x.tar.gz");
    std::fs::write(&archive, "x").unwrap();
    let (ok, text, apt) = gateway_package_step(dir.path(), Some(&archive), None);
    assert!(!ok, "{text}");
    assert!(text.contains("--archive never downloads") && text.contains("curl -fsSLO --proto '=https' https://packages.couchbase.com/releases/couchbase-sync-gateway/3.2.2/couchbase-sync-gateway-community_3.2.2_"), "{text}");
    assert!(
        text.contains("| sha256sum -c")
            && text.contains(&format!("sh install.sh --archive '{}' --system", archive.display())),
        "{text}"
    );
    assert!(!text.contains("curl must not run") && apt.is_empty(), "{text}");
}

#[test]
fn a_package_that_does_not_match_the_pin_is_not_installed() {
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("libreboox-x.tar.gz");
    std::fs::write(&archive, "x").unwrap();
    let pkg = dir.path().join("other.deb");
    std::fs::write(&pkg, "not couchbase").unwrap();
    let (ok, text, apt) = gateway_package_step(dir.path(), Some(&archive), Some(&pkg));
    assert!(!ok && text.contains("does not match the pinned SHA-256"), "{text}");
    assert!(apt.is_empty(), "{apt}");
}

/// With the real package next to the archive (only when it is at hand: `LIBREBOOX_TEST_GATEWAY_DEB`
/// names the deb for this machine's architecture), apt-get gets it with no repository lists.
#[test]
fn archive_mode_installs_the_package_next_to_the_archive_without_repositories() {
    let Some(deb) = std::env::var_os("LIBREBOOX_TEST_GATEWAY_DEB") else {
        eprintln!("skipped: set LIBREBOOX_TEST_GATEWAY_DEB to the Sync Gateway 3.2.2 deb");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("libreboox-x.tar.gz");
    std::fs::write(&archive, "x").unwrap();
    let deb = Path::new(&deb);
    std::fs::copy(deb, dir.path().join(deb.file_name().unwrap())).unwrap();
    let (ok, text, apt) = gateway_package_step(dir.path(), Some(&archive), None);
    assert!(ok, "{text}");
    assert!(text.contains("Installed Sync Gateway 3.2.2-21."), "{text}");
    assert!(apt.contains("Dir::State::Lists=") && apt.lines().last().unwrap().ends_with(".deb"), "{apt}");
}

#[test]
fn a_missing_gateway_package_stops_before_anything_is_installed() {
    let dir = tempfile::tempdir().unwrap();
    let prefix = dir.path().join("prefix");
    let o = Command::new("sh")
        .arg(root().join("install.sh"))
        .arg("--archive")
        .arg(root().join("Cargo.toml"))
        .arg("--prefix")
        .arg(&prefix)
        .arg("--gateway-package")
        .arg(dir.path().join("absent.deb"))
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("Sync Gateway package not found"));
    assert!(!prefix.exists());
}
