//! Native reader records for mirrored books (phase 3c): file checks, the
//! BOOX sampled fingerprint, and the metadata, commit and MESSAGE documents.
//! Pure functions; nothing here touches the network or the store.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use md5::{Digest, Md5};
use rand::RngExt;
use serde_json::{Value, json};
use sha2::Sha256;
use uuid::Uuid;

/// Marker field on every record libreboox publishes.
pub const MARKER: &str = "librebooxBook";

/// `"epub"` or `"pdf"` for a file name (case-insensitive), else `None`.
pub fn ext_of(name: &str) -> Option<&'static str> {
    let (_, ext) = name.rsplit_once('.')?;
    if ext.eq_ignore_ascii_case("epub") {
        Some("epub")
    } else if ext.eq_ignore_ascii_case("pdf") {
        Some("pdf")
    } else {
        None
    }
}

/// BOOX `hashTag`: MD5 of the whole file up to 1536 bytes, else of the first
/// 512 bytes, the 512 from `len/2 - 256`, and the last 512. Reads only those.
pub fn fingerprint(file: &Path, len: u64) -> io::Result<String> {
    let mut f = File::open(file)?;
    let mut h = Md5::new();
    let mut buf = Vec::new();
    if len <= 1536 {
        f.take(len).read_to_end(&mut buf)?;
        if buf.len() as u64 != len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        h.update(&buf);
    } else {
        for start in [0, len / 2 - 256, len - 512] {
            f.seek(SeekFrom::Start(start))?;
            buf.clear();
            (&mut f).take(512).read_to_end(&mut buf)?;
            if buf.len() != 512 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            h.update(&buf);
        }
    }
    Ok(hex::encode(h.finalize()))
}

/// Cheap sanity check of the file's start; no full parse.
pub fn looks_valid(file: &Path, ext: &str) -> bool {
    match ext {
        "pdf" => {
            let Ok(f) = File::open(file) else {
                return false;
            };
            let mut head = Vec::new();
            if f.take(1024).read_to_end(&mut head).is_err() {
                return false;
            }
            head.windows(5).any(|w| w == b"%PDF-")
        }
        "epub" => {
            let Ok(f) = File::open(file) else {
                return false;
            };
            let Ok(mut zip) = zip::ZipArchive::new(f) else {
                return false;
            };
            let Ok(mut first) = zip.by_index(0) else {
                return false;
            };
            if first.name().as_deref().ok() != Some("mimetype") {
                return false;
            }
            let mut body = Vec::new();
            (&mut first).take(64).read_to_end(&mut body).is_ok() && body == b"application/epub+zip"
        }
        _ => false,
    }
}

/// A fresh v4 UUID, lowercase hex without dashes.
pub fn new_book_id() -> String {
    let mut b = [0u8; 16];
    rand::rng().fill(&mut b);
    uuid::Builder::from_random_bytes(b).into_uuid().simple().to_string()
}

/// OSS key of the book's bytes.
pub fn native_key(uid: &str, book: &str, ext: &str) -> String {
    format!("{uid}/reader/{book}/book/{book}.{ext}")
}

/// Path the tablet stores the book at.
pub fn native_path(uid: &str, book: &str, ext: &str) -> String {
    format!("/storage/emulated/0/.ksync/{}", native_key(uid, book, ext))
}

/// The READER_LIBRARY metadata record (`_id` `<uid>#<book>`).
pub fn metadata_doc(uid: &str, book: &str, name: &str, ext: &str, size: u64, fingerprint: &str, now_ms: i64) -> Value {
    let path = native_path(uid, book, ext);
    let title = name.rsplit_once('.').map_or(name, |(t, _)| t);
    json!({
        "_id": format!("{uid}#{book}"),
        "uniqueId": book,
        "user": uid,
        "dbId": format!("{uid}-READER_LIBRARY"),
        "modeType": 4,
        "name": name,
        "title": title,
        "type": ext,
        "size": size,
        "fileOriginSize": size,
        "hashTag": fingerprint,
        "status": 0,
        "fetchSource": 0,
        "fileSyncStatus": 1,
        "userDataSyncStatus": 1,
        "readingStatus": 0,
        "nativeAbsolutePath": path,
        "idString": path,
        "location": path,
        "createdAt": now_ms,
        "updatedAt": now_ms,
        "lastModified": now_ms,
        "extraAttributes": "{}",
        MARKER: book,
    })
}

/// The commit record: id (first 32 hex of SHA-256 of
/// `libreboox-library-commit:<book>`) and body.
pub fn commit_doc(uid: &str, book: &str, at_ms: i64) -> (String, Value) {
    commit_with(uid, book, &format!("libreboox-library-commit:{book}"), at_ms)
}

/// The seed of the commit and MESSAGE ids that tell the tablet a book was removed at `at_ms`.
fn removal_seed(book: &str, at_ms: i64) -> String {
    format!("libreboox-library-remove:{book}:{at_ms}")
}

/// The commit record of a removal at `at_ms`: [`commit_doc`]'s shape, its id from
/// `libreboox-library-remove:<book>:<at_ms>`.
pub fn removal_commit_doc(uid: &str, book: &str, at_ms: i64) -> (String, Value) {
    commit_with(uid, book, &removal_seed(book, at_ms), at_ms)
}

/// The MESSAGE record of a removal at `at_ms`: [`message_doc`]'s shape, its id from
/// `libreboox-library-remove:<book>:<at_ms>`.
pub fn removal_message_doc(uid: &str, book: &str, lang: &Value, at_ms: i64) -> (String, Value) {
    message_with(uid, book, lang, &removal_seed(book, at_ms), at_ms)
}

fn commit_with(uid: &str, book: &str, seed: &str, at_ms: i64) -> (String, Value) {
    let digest = Sha256::digest(seed.as_bytes());
    let id = hex::encode(digest)[..32].to_string();
    let doc = json!({
        "_id": id,
        "uniqueId": id,
        "user": uid,
        "dbId": format!("{uid}-READER_LIBRARY"),
        "documentUniqueId": book,
        "commitType": 4,
        "commitStatus": 1,
        "recordType": 1,
        "createdAt": at_ms,
        "updatedAt": at_ms,
        MARKER: book,
    });
    (id, doc)
}

/// The MESSAGE record that tells the tablet to sync READER_LIBRARY; its id
/// is UUID v5 (OID namespace) of `libreboox-library:<book>`.
pub fn message_doc(uid: &str, book: &str, lang: &Value, at_ms: i64) -> (String, Value) {
    message_with(uid, book, lang, &format!("libreboox-library:{book}"), at_ms)
}

fn message_with(uid: &str, book: &str, lang: &Value, seed: &str, at_ms: i64) -> (String, Value) {
    let id = Uuid::new_v5(&Uuid::NAMESPACE_OID, seed.as_bytes()).to_string();
    let doc = json!({
        "_id": id,
        "uniqueId": id,
        "user": uid,
        "dbId": format!("{uid}-MESSAGE"),
        "msgType": 6,
        "replicatorName": "READER_LIBRARY",
        "syncAt": at_ms,
        "msgStatus": 0,
        "clusterLang": lang,
        "createdAt": at_ms,
        "updatedAt": at_ms,
        MARKER: book,
    });
    (id, doc)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmp(bytes: &[u8]) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(bytes).unwrap();
        f.flush().unwrap();
        f
    }

    fn md5hex(b: &[u8]) -> String {
        hex::encode(Md5::digest(b))
    }

    #[test]
    fn fingerprint_small() {
        let b: Vec<u8> = (0..10).collect();
        let f = tmp(&b);
        assert_eq!(fingerprint(f.path(), 10).unwrap(), "c56bd5480f6e5413cb62a0ad9666613a");
    }

    #[test]
    fn fingerprint_sampled() {
        let b: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        let f = tmp(&b);
        let mut s = b[0..512].to_vec();
        s.extend(&b[1792..2304]);
        s.extend(&b[3584..4096]);
        assert_eq!(fingerprint(f.path(), 4096).unwrap(), md5hex(&s));
    }

    #[test]
    fn fingerprint_edge() {
        let b: Vec<u8> = (0..1536).map(|i| (i % 251) as u8).collect();
        let f = tmp(&b);
        assert_eq!(fingerprint(f.path(), 1536).unwrap(), md5hex(&b));
        let b: Vec<u8> = (0..1537).map(|i| (i % 251) as u8).collect();
        let f = tmp(&b);
        let mut s = b[0..512].to_vec();
        s.extend(&b[512..1024]); // 1537/2 - 256 = 512
        s.extend(&b[1025..1537]);
        assert_eq!(fingerprint(f.path(), 1537).unwrap(), md5hex(&s));
    }

    #[test]
    fn ext_of_cases() {
        assert_eq!(ext_of("A.EPUB"), Some("epub"));
        assert_eq!(ext_of("b.pdf"), Some("pdf"));
        assert_eq!(ext_of("c.mobi"), None);
        assert_eq!(ext_of("noext"), None);
    }

    fn epub(first: &str, mime: &[u8]) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        z.start_file(first, o).unwrap();
        z.write_all(mime).unwrap();
        z.finish().unwrap().into_inner()
    }

    #[test]
    fn looks_valid_cases() {
        let good = tmp(&epub("mimetype", b"application/epub+zip"));
        assert!(looks_valid(good.path(), "epub"));
        assert!(!looks_valid(tmp(&epub("other", b"application/epub+zip")).path(), "epub"));
        assert!(!looks_valid(tmp(&epub("mimetype", b"text/plain")).path(), "epub"));
        assert!(!looks_valid(tmp(b"not a zip").path(), "epub"));
        assert!(looks_valid(tmp(b"%PDF-1.7\nrest").path(), "pdf"));
        assert!(!looks_valid(tmp(b"hello").path(), "pdf"));
        assert!(!looks_valid(good.path(), "mobi"));
    }

    #[test]
    fn ids_and_keys() {
        let id = new_book_id();
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_uppercase()));
        assert_eq!(&id[12..13], "4");
        assert_ne!(id, new_book_id());
        assert_eq!(native_key("u", "b", "pdf"), "u/reader/b/book/b.pdf");
        assert_eq!(native_path("u", "b", "epub"), "/storage/emulated/0/.ksync/u/reader/b/book/b.epub");
    }

    #[test]
    fn metadata_fields() {
        let d = metadata_doc("u1", "bk", "My Book.v2.epub", "epub", 1234, "abc", 99);
        let path = "/storage/emulated/0/.ksync/u1/reader/bk/book/bk.epub";
        let want = json!({
            "_id": "u1#bk", "uniqueId": "bk", "user": "u1", "dbId": "u1-READER_LIBRARY",
            "modeType": 4, "name": "My Book.v2.epub", "title": "My Book.v2", "type": "epub",
            "size": 1234, "fileOriginSize": 1234, "hashTag": "abc", "status": 0,
            "fetchSource": 0, "fileSyncStatus": 1, "userDataSyncStatus": 1, "readingStatus": 0,
            "nativeAbsolutePath": path, "idString": path, "location": path,
            "createdAt": 99, "updatedAt": 99, "lastModified": 99,
            "extraAttributes": "{}", "librebooxBook": "bk",
        });
        let (got, want) = (d.as_object().unwrap(), want.as_object().unwrap());
        assert_eq!(got.len(), want.len());
        for (k, v) in want {
            assert_eq!(&got[k], v, "field {k}");
        }
    }

    #[test]
    fn commit_and_message() {
        let (cid, c) = commit_doc("u1", "bk", 5);
        assert_eq!(cid.len(), 32);
        assert_eq!(cid, commit_doc("u1", "bk", 6).0);
        assert_ne!(cid, commit_doc("u1", "other", 5).0);
        assert_eq!(c["_id"], cid.as_str());
        assert_eq!(c["uniqueId"], cid.as_str());
        assert_eq!(c["documentUniqueId"], "bk");
        assert_eq!(c["dbId"], "u1-READER_LIBRARY");
        assert_eq!(c["commitType"], 4);
        assert_eq!(c["commitStatus"], 1);
        assert_eq!(c["recordType"], 1);
        assert_eq!(c["createdAt"], 5);
        assert_eq!(c["updatedAt"], 5);
        assert_eq!(c["librebooxBook"], "bk");

        let lang = json!("de");
        let (mid, m) = message_doc("u1", "bk", &lang, 7);
        assert_eq!(mid, message_doc("u1", "bk", &lang, 8).0);
        assert_eq!(m["_id"], mid.as_str());
        assert_eq!(m["uniqueId"], mid.as_str());
        assert_eq!(m["dbId"], "u1-MESSAGE");
        assert_eq!(m["msgType"], 6);
        assert_eq!(m["replicatorName"], "READER_LIBRARY");
        assert_eq!(m["clusterLang"], "de");
        assert_eq!(m["syncAt"], 7);
        assert_eq!(m["msgStatus"], 0);
        assert_eq!(m["createdAt"], 7);
        assert_eq!(m["updatedAt"], 7);
        assert_eq!(m["librebooxBook"], "bk");
        assert_eq!(mid.len(), 36);
    }

    #[test]
    fn removal_docs_same_shape_new_ids() {
        let lang = json!("de");
        let (cid, c) = removal_commit_doc("u1", "bk", 9);
        let digest = Sha256::digest(b"libreboox-library-remove:bk:9");
        assert_eq!(cid, hex::encode(digest)[..32]);
        assert_ne!(cid, commit_doc("u1", "bk", 9).0);
        assert_ne!(cid, removal_commit_doc("u1", "bk", 10).0);
        let (_, mut want) = commit_doc("u1", "bk", 9);
        want["_id"] = json!(cid);
        want["uniqueId"] = json!(cid);
        assert_eq!(c, want);
        let (mid, m) = removal_message_doc("u1", "bk", &lang, 9);
        assert_eq!(mid, Uuid::new_v5(&Uuid::NAMESPACE_OID, b"libreboox-library-remove:bk:9").to_string());
        let (_, mut want) = message_doc("u1", "bk", &lang, 9);
        want["_id"] = json!(mid);
        want["uniqueId"] = json!(mid);
        assert_eq!(m, want);
    }
}
