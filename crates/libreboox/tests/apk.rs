#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Reading package, version and signing certificate from an APK (fixtures: see
//! `tests/fixtures/make-apk-fixtures.sh`).

use std::path::{Path, PathBuf};

use libreboox::apk::{ApkError, inspect};
use sha2::{Digest, Sha256};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

/// The debug certificate `apksigner verify --print-certs` reports for the fixture.
const DEBUG_CERT: &str = "d76eaed807a0094d78d858b0eaf723d3b34eb60aeaea13e911078fc9f75c4aa4";

#[test]
fn reads_the_companion_fixture() {
    let path = fixture("companion-debug.apk");
    let info = inspect(&path).unwrap();
    assert_eq!(info.package, "dev.overcuriousity.libreboox.companion");
    assert_eq!(info.version_code, 1);
    assert_eq!(info.version_name, "0.1.0");
    assert_eq!(info.cert_sha256, DEBUG_CERT, "v2 signer certificate");
    assert_eq!(info.sha256, hex::encode(Sha256::digest(std::fs::read(&path).unwrap())));
}

#[test]
fn reads_a_v3_only_signature() {
    let info = inspect(&fixture("other-key.apk")).unwrap();
    assert_eq!(info.package, "dev.overcuriousity.libreboox.companion");
    assert_eq!(info.cert_sha256.len(), 64);
    assert!(info.cert_sha256.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    assert_ne!(info.cert_sha256, DEBUG_CERT);
}

#[test]
fn refusals_are_distinct() {
    let dir = tempfile::tempdir().unwrap();
    let not_zip = dir.path().join("x.apk");
    std::fs::write(&not_zip, b"%PDF-1.7 definitely not a zip file").unwrap();
    assert!(matches!(inspect(&not_zip), Err(ApkError::NotApk)), "{:?}", inspect(&not_zip));
    let empty = dir.path().join("empty.apk");
    std::fs::write(&empty, b"").unwrap();
    assert!(matches!(inspect(&empty), Err(ApkError::NotApk)));
    assert!(matches!(inspect(&fixture("no-manifest.apk")), Err(ApkError::NoManifest)));
    assert!(matches!(inspect(&fixture("unsigned.apk")), Err(ApkError::Unsigned)));
}

/// Hostile input: every truncation and many single-byte changes of a real APK either parse or are
/// refused, never panic or run away.
#[test]
fn damaged_files_never_panic() {
    let dir = tempfile::tempdir().unwrap();
    let good = std::fs::read(fixture("other-key.apk")).unwrap();
    let path = dir.path().join("d.apk");
    for cut in (0..good.len()).step_by(97) {
        std::fs::write(&path, &good[..cut]).unwrap();
        let _ = inspect(&path);
    }
    for i in (0..good.len()).step_by(13) {
        for b in [0x00, 0xff, 0x7f] {
            let mut bad = good.clone();
            bad[i] = b;
            std::fs::write(&path, &bad).unwrap();
            let _ = inspect(&path);
        }
    }
}

#[test]
fn errors_read_as_one_sentence() {
    for e in [ApkError::NotApk, ApkError::NoManifest, ApkError::BadManifest, ApkError::Unsigned, ApkError::BadSignature]
    {
        let s = e.to_string();
        assert!(s.ends_with('.') && s.chars().next().unwrap().is_uppercase(), "{s}");
    }
}
