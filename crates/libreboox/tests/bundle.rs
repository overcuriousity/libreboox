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
