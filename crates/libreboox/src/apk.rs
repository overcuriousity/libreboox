//! Reading an uploaded APK: package name and version from the binary `AndroidManifest.xml`, and the
//! signing certificate from the APK Signing Block (scheme v3, else v2).
//!
//! The file is untrusted: every length and offset is checked against the file or the buffer it
//! points into, and everything read into memory is capped. The signature itself is not verified;
//! Android does that when the APK is installed. Zip64 archives are refused (APKs do not use it).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use sha2::{Digest, Sha256};

/// What libreboox keeps about an uploaded APK.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApkInfo {
    pub package: String,
    pub version_code: i64,
    /// Empty when the manifest has none or refers to a resource for it.
    pub version_name: String,
    /// Lower-case hex SHA-256 of the first signer's first certificate (DER).
    pub cert_sha256: String,
    /// Lower-case hex SHA-256 of the whole file.
    pub sha256: String,
}

/// Why a file was refused. Never carries file content.
#[derive(Debug, thiserror::Error)]
pub enum ApkError {
    #[error("This file is not an APK.")]
    NotApk,
    #[error("This file has no AndroidManifest.xml, so it is not an APK.")]
    NoManifest,
    #[error("The APK's AndroidManifest.xml cannot be read.")]
    BadManifest,
    #[error("The APK is not signed with APK Signature Scheme v2 or v3.")]
    Unsigned,
    #[error("The APK's signature block cannot be read.")]
    BadSignature,
    #[error("The file could not be read.")]
    Io(#[from] std::io::Error),
}

const EOCD_SIG: u32 = 0x0605_4b50;
const CDH_SIG: u32 = 0x0201_4b50;
const LFH_SIG: u32 = 0x0403_4b50;
const EOCD_LEN: u64 = 22;
const MANIFEST: &[u8] = b"AndroidManifest.xml";
const SIG_BLOCK_MAGIC: &[u8; 16] = b"APK Sig Block 42";
const V2_ID: u32 = 0x7109_871a;
const V3_ID: u32 = 0xf053_68c0;

/// Caps on what is read into memory.
const MAX_CENTRAL_DIR: u64 = 32 * 1024 * 1024;
const MAX_MANIFEST: u64 = 4 * 1024 * 1024;
const MAX_SIGNER_BLOCK: u64 = 4 * 1024 * 1024;
const MAX_SIG_PAIRS: usize = 64;
const MAX_TEXT: usize = 256;

/// Inspects the APK at `path`, hashing the whole file as well.
pub fn inspect(path: &Path) -> Result<ApkInfo, ApkError> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    inspect_hashed(path, hex::encode(h.finalize()))
}

/// [`inspect`] for a file whose SHA-256 the caller computed while writing it.
pub fn inspect_hashed(path: &Path, sha256: String) -> Result<ApkInfo, ApkError> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let cd = central_directory(&mut f, len)?;
    let manifest = manifest_bytes(&mut f, &cd)?;
    let (package, version_code, version_name) = axml::manifest(&manifest).ok_or(ApkError::BadManifest)?;
    let cert = certificate(&mut f, cd.offset)?;
    Ok(ApkInfo { package, version_code, version_name, cert_sha256: hex::encode(Sha256::digest(&cert)), sha256 })
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at.checked_add(2)?)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

/// `len` bytes at `offset`; `None` when the range is not inside the file.
fn read_at(f: &mut File, offset: u64, len: u64) -> Result<Option<Vec<u8>>, ApkError> {
    let size = f.metadata()?.len();
    if offset.checked_add(len).is_none_or(|end| end > size) {
        return Ok(None);
    }
    let mut b = vec![0u8; usize::try_from(len).map_err(|_| ApkError::NotApk)?];
    f.seek(SeekFrom::Start(offset))?;
    f.read_exact(&mut b)?;
    Ok(Some(b))
}

struct CentralDir {
    offset: u64,
    bytes: Vec<u8>,
}

fn central_directory(f: &mut File, len: u64) -> Result<CentralDir, ApkError> {
    if len < EOCD_LEN {
        return Err(ApkError::NotApk);
    }
    let tail_len = len.min(EOCD_LEN + u64::from(u16::MAX));
    let tail = read_at(f, len - tail_len, tail_len)?.ok_or(ApkError::NotApk)?;
    // The record whose comment runs exactly to the end of the file, searched from the end.
    let at = (0..=tail.len() - EOCD_LEN as usize)
        .rev()
        .find(|&i| {
            u32_at(&tail, i) == Some(EOCD_SIG)
                && u16_at(&tail, i + 20).is_some_and(|c| i + EOCD_LEN as usize + usize::from(c) == tail.len())
        })
        .ok_or(ApkError::NotApk)?;
    let eocd = &tail[at..];
    let (disk, cd_disk) = (u16_at(eocd, 4), u16_at(eocd, 6));
    let entries = u16_at(eocd, 10).ok_or(ApkError::NotApk)?;
    let size = u64::from(u32_at(eocd, 12).ok_or(ApkError::NotApk)?);
    let offset = u64::from(u32_at(eocd, 16).ok_or(ApkError::NotApk)?);
    let eocd_offset = len - tail_len + at as u64;
    if disk != Some(0) || cd_disk != Some(0) || entries == u16::MAX || offset == u64::from(u32::MAX) {
        return Err(ApkError::NotApk);
    }
    if size > MAX_CENTRAL_DIR || offset.checked_add(size).is_none_or(|end| end > eocd_offset) {
        return Err(ApkError::NotApk);
    }
    let bytes = read_at(f, offset, size)?.ok_or(ApkError::NotApk)?;
    Ok(CentralDir { offset, bytes })
}

/// The uncompressed `AndroidManifest.xml`.
fn manifest_bytes(f: &mut File, cd: &CentralDir) -> Result<Vec<u8>, ApkError> {
    let b = &cd.bytes;
    let mut at = 0usize;
    let entry = loop {
        if at + 46 > b.len() {
            return Err(ApkError::NoManifest);
        }
        if u32_at(b, at) != Some(CDH_SIG) {
            return Err(ApkError::NotApk);
        }
        let field = |o: usize| u16_at(b, at + o).map(usize::from).ok_or(ApkError::NotApk);
        let (name_len, extra_len, comment_len) = (field(28)?, field(30)?, field(32)?);
        let name = b.get(at + 46..at + 46 + name_len).ok_or(ApkError::NotApk)?;
        if name == MANIFEST {
            break at;
        }
        at += 46 + name_len + extra_len + comment_len;
    };
    let method = u16_at(b, entry + 10).ok_or(ApkError::NotApk)?;
    let flags = u16_at(b, entry + 8).ok_or(ApkError::NotApk)?;
    let comp = u64::from(u32_at(b, entry + 20).ok_or(ApkError::NotApk)?);
    let uncomp = u64::from(u32_at(b, entry + 24).ok_or(ApkError::NotApk)?);
    let local = u64::from(u32_at(b, entry + 42).ok_or(ApkError::NotApk)?);
    if flags & 1 != 0 || uncomp > MAX_MANIFEST || comp > MAX_MANIFEST {
        return Err(ApkError::BadManifest);
    }
    let lfh = read_at(f, local, 30)?.ok_or(ApkError::NotApk)?;
    if u32_at(&lfh, 0) != Some(LFH_SIG) {
        return Err(ApkError::NotApk);
    }
    let skip = 30 + u64::from(u16_at(&lfh, 26).unwrap_or(0)) + u64::from(u16_at(&lfh, 28).unwrap_or(0));
    let start = local + skip;
    if start.checked_add(comp).is_none_or(|end| end > cd.offset) {
        return Err(ApkError::NotApk);
    }
    let data = read_at(f, start, comp)?.ok_or(ApkError::NotApk)?;
    match method {
        0 if comp == uncomp => Ok(data),
        8 => {
            let mut out = Vec::new();
            flate2::read::DeflateDecoder::new(data.as_slice())
                .take(MAX_MANIFEST + 1)
                .read_to_end(&mut out)
                .map_err(|_| ApkError::BadManifest)?;
            if out.len() as u64 != uncomp {
                return Err(ApkError::BadManifest);
            }
            Ok(out)
        }
        _ => Err(ApkError::BadManifest),
    }
}

/// The DER of the first signer's first certificate: from the v3 block if there is one, else v2.
fn certificate(f: &mut File, cd_offset: u64) -> Result<Vec<u8>, ApkError> {
    if cd_offset < 32 {
        return Err(ApkError::Unsigned);
    }
    let footer = read_at(f, cd_offset - 24, 24)?.ok_or(ApkError::Unsigned)?;
    if &footer[8..] != SIG_BLOCK_MAGIC {
        return Err(ApkError::Unsigned);
    }
    // The size counts everything after the leading size field, footer included.
    let size = u64_at(&footer, 0).ok_or(ApkError::BadSignature)?;
    let start = size.checked_add(8).and_then(|t| cd_offset.checked_sub(t)).ok_or(ApkError::BadSignature)?;
    if size < 24 {
        return Err(ApkError::BadSignature);
    }
    let lead = read_at(f, start, 8)?.ok_or(ApkError::BadSignature)?;
    if u64_at(&lead, 0) != Some(size) {
        return Err(ApkError::BadSignature);
    }
    let (mut at, end) = (start + 8, cd_offset - 24);
    let (mut v2, mut v3) = (None, None);
    for _ in 0..MAX_SIG_PAIRS {
        if at == end {
            break;
        }
        let head = read_at(f, at, 12)?.filter(|_| at + 12 <= end).ok_or(ApkError::BadSignature)?;
        let len = u64_at(&head, 0).ok_or(ApkError::BadSignature)?;
        let id = u32_at(&head, 8).ok_or(ApkError::BadSignature)?;
        let next = at.checked_add(8).and_then(|a| a.checked_add(len)).filter(|&n| len >= 4 && n <= end);
        let next = next.ok_or(ApkError::BadSignature)?;
        let value = (at + 12, len - 4);
        match id {
            V2_ID => v2 = Some(value),
            V3_ID => v3 = Some(value),
            _ => {}
        }
        at = next;
    }
    let (offset, len) = v3.or(v2).ok_or(ApkError::Unsigned)?;
    if len > MAX_SIGNER_BLOCK {
        return Err(ApkError::BadSignature);
    }
    let value = read_at(f, offset, len)?.ok_or(ApkError::BadSignature)?;
    first_certificate(&value).map(<[u8]>::to_vec).ok_or(ApkError::BadSignature)
}

/// One length-prefixed (`u32` little-endian) item at the start of `b`, and what follows it.
fn prefixed(b: &[u8]) -> Option<(&[u8], &[u8])> {
    let len = usize::try_from(u32_at(b, 0)?).ok()?;
    let item = b.get(4..4usize.checked_add(len)?)?;
    Some((item, &b[4 + len..]))
}

/// signers → first signer → signed data → (digests, certificates) → first certificate. v2 and v3
/// signers start the same way.
fn first_certificate(value: &[u8]) -> Option<&[u8]> {
    let (signers, _) = prefixed(value)?;
    let (signer, _) = prefixed(signers)?;
    let (signed_data, _) = prefixed(signer)?;
    let (_digests, rest) = prefixed(signed_data)?;
    let (certs, _) = prefixed(rest)?;
    let (cert, _) = prefixed(certs)?;
    (!cert.is_empty()).then_some(cert)
}

/// Android's binary XML, just enough to read the `<manifest>` element's attributes.
mod axml {
    use super::{MAX_TEXT, u16_at, u32_at};

    const RES_XML: u16 = 0x0003;
    const STRING_POOL: u16 = 0x0001;
    const RESOURCE_MAP: u16 = 0x0180;
    const START_ELEMENT: u16 = 0x0102;
    const UTF8_FLAG: u32 = 1 << 8;
    const NONE: u32 = u32::MAX;
    const ATTR_VERSION_CODE: u32 = 0x0101_021b;
    const ATTR_VERSION_NAME: u32 = 0x0101_021c;
    const TYPE_STRING: u8 = 0x03;
    const TYPE_INT_DEC: u8 = 0x10;
    const TYPE_INT_HEX: u8 = 0x11;
    /// Longest string read from the pool: UTF-16 units, or bytes in a UTF-8 pool (1 KiB).
    const MAX_STRING: usize = 1024;

    struct Strings<'a> {
        chunk: &'a [u8],
        count: usize,
        offsets: usize,
        start: usize,
        utf8: bool,
    }

    impl<'a> Strings<'a> {
        fn new(chunk: &'a [u8]) -> Option<Self> {
            let header = usize::from(u16_at(chunk, 2)?);
            let count = usize::try_from(u32_at(chunk, 8)?).ok()?;
            let flags = u32_at(chunk, 16)?;
            let start = usize::try_from(u32_at(chunk, 20)?).ok()?;
            if count > chunk.len() / 4 || header.checked_add(count * 4)? > chunk.len() {
                return None;
            }
            Some(Self { chunk, count, offsets: header, start, utf8: flags & UTF8_FLAG != 0 })
        }

        fn get(&self, i: u32) -> Option<String> {
            let i = usize::try_from(i).ok().filter(|&i| i < self.count)?;
            let off = usize::try_from(u32_at(self.chunk, self.offsets + i * 4)?).ok()?;
            let b = self.chunk.get(self.start.checked_add(off)?..)?;
            if self.utf8 {
                // Length in UTF-16 units, then in bytes; each one or two bytes.
                let len8 = |b: &[u8], at: usize| -> Option<(usize, usize)> {
                    let first = *b.get(at)?;
                    if first & 0x80 == 0 {
                        Some((usize::from(first), 1))
                    } else {
                        Some(((usize::from(first & 0x7f) << 8) | usize::from(*b.get(at + 1)?), 2))
                    }
                };
                let (units, n1) = len8(b, 0)?;
                let (bytes, n2) = len8(b, n1)?;
                if units > MAX_STRING || bytes > MAX_STRING {
                    return None;
                }
                let s = b.get(n1 + n2..n1 + n2 + bytes)?;
                Some(String::from_utf8_lossy(s).into_owned())
            } else {
                let first = usize::from(u16_at(b, 0)?);
                let (units, skip): (usize, usize) = if first & 0x8000 == 0 {
                    (first, 2)
                } else {
                    (((first & 0x7fff) << 16) | usize::from(u16_at(b, 2)?), 4)
                };
                if units > MAX_STRING {
                    return None;
                }
                let raw = b.get(skip..skip.checked_add(units.checked_mul(2)?)?)?;
                let units: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
                Some(String::from_utf16_lossy(&units))
            }
        }
    }

    /// `(package, versionCode, versionName)` of the first element, which must be `<manifest>`.
    pub(super) fn manifest(b: &[u8]) -> Option<(String, i64, String)> {
        if u16_at(b, 0)? != RES_XML {
            return None;
        }
        let total = usize::try_from(u32_at(b, 4)?).ok().filter(|&t| t <= b.len())?;
        let b = &b[..total];
        let mut at = usize::from(u16_at(b, 2)?);
        let (mut strings, mut ids): (Option<Strings<'_>>, &[u8]) = (None, &[]);
        while at + 8 <= b.len() {
            let kind = u16_at(b, at)?;
            let header = usize::from(u16_at(b, at + 2)?);
            let size = usize::try_from(u32_at(b, at + 4)?).ok()?;
            if size < 8 || header > size {
                return None;
            }
            let chunk = b.get(at..at.checked_add(size)?)?;
            match kind {
                STRING_POOL if strings.is_none() => strings = Some(Strings::new(chunk)?),
                RESOURCE_MAP => ids = &chunk[header..],
                START_ELEMENT => return element(chunk, header, strings.as_ref()?, ids),
                _ => {}
            }
            at += size;
        }
        None
    }

    fn element(chunk: &[u8], header: usize, strings: &Strings<'_>, ids: &[u8]) -> Option<(String, i64, String)> {
        let ext = chunk.get(header..)?;
        if strings.get(u32_at(ext, 4)?)? != "manifest" {
            return None;
        }
        let first = usize::from(u16_at(ext, 8)?);
        let size = usize::from(u16_at(ext, 10)?);
        let count = usize::from(u16_at(ext, 12)?);
        if size < 20 {
            return None;
        }
        let (mut package, mut code, mut name) = (None, None, None);
        for i in 0..count {
            let a = ext.get(first.checked_add(i * size)?..)?;
            let (ns, key, raw) = (u32_at(a, 0)?, u32_at(a, 4)?, u32_at(a, 8)?);
            let (kind, data) = (*a.get(15)?, u32_at(a, 16)?);
            let id = usize::try_from(key).ok().and_then(|k| u32_at(ids, k.checked_mul(4)?));
            let label = strings.get(key).unwrap_or_default();
            let text =
                || if raw != NONE { strings.get(raw) } else { (kind == TYPE_STRING).then(|| strings.get(data))? };
            if id == Some(ATTR_VERSION_CODE) || (id.is_none() && label == "versionCode") {
                code = match kind {
                    TYPE_INT_DEC | TYPE_INT_HEX => Some(i64::from(data)),
                    _ => text().and_then(|s| s.parse::<u32>().ok()).map(i64::from),
                };
            } else if id == Some(ATTR_VERSION_NAME) || (id.is_none() && label == "versionName") {
                name = text();
            } else if ns == NONE && label == "package" {
                package = text();
            }
        }
        let package = package.filter(|p| valid_package(p))?;
        let name = name.unwrap_or_default();
        if name.chars().count() > MAX_TEXT || name.chars().any(char::is_control) {
            return None;
        }
        Some((package, code?, name))
    }

    /// Android's rule: dot-separated segments of `[A-Za-z][A-Za-z0-9_]*`, at least two.
    fn valid_package(p: &str) -> bool {
        p.len() <= MAX_TEXT
            && p.split('.').count() >= 2
            && p.split('.').all(|s| {
                s.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                    && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            })
    }

    #[cfg(test)]
    #[allow(clippy::unwrap_used)]
    mod tests {
        use super::*;

        /// A string pool chunk holding one string whose data is `data` (length prefix included).
        fn pool(utf8: bool, data: &[u8]) -> Vec<u8> {
            let mut c = Vec::new();
            c.extend(0x0001u16.to_le_bytes()); // STRING_POOL
            c.extend(28u16.to_le_bytes()); // header size
            c.extend(u32::try_from(32 + data.len()).unwrap().to_le_bytes());
            c.extend(1u32.to_le_bytes()); // one string
            c.extend(0u32.to_le_bytes()); // no styles
            c.extend((if utf8 { UTF8_FLAG } else { 0 }).to_le_bytes());
            c.extend(32u32.to_le_bytes()); // strings start
            c.extend(0u32.to_le_bytes()); // styles start
            c.extend(0u32.to_le_bytes()); // offset of string 0
            c.extend(data);
            c
        }

        fn utf16(units: usize) -> Vec<u8> {
            let mut d = Vec::new();
            if units < 0x8000 {
                d.extend(u16::try_from(units).unwrap().to_le_bytes());
            } else {
                d.extend((0x8000 | u16::try_from(units >> 16).unwrap()).to_le_bytes());
                d.extend(u16::try_from(units & 0xffff).unwrap().to_le_bytes());
            }
            d.extend("a".repeat(units).encode_utf16().flat_map(u16::to_le_bytes));
            d.extend([0, 0]);
            d
        }

        fn utf8(bytes: usize) -> Vec<u8> {
            let len = |n: usize| -> Vec<u8> {
                if n < 0x80 {
                    vec![u8::try_from(n).unwrap()]
                } else {
                    vec![0x80 | u8::try_from(n >> 8).unwrap(), u8::try_from(n & 0xff).unwrap()]
                }
            };
            let mut d = len(bytes);
            d.extend(len(bytes));
            d.extend("a".repeat(bytes).bytes());
            d.push(0);
            d
        }

        #[test]
        fn strings_over_one_kib_are_refused_before_decoding() {
            for (utf8_pool, data, want) in [
                (false, utf16(MAX_STRING), Some(MAX_STRING)),
                (false, utf16(MAX_STRING + 1), None),
                (false, utf16(0x8000 + 5), None),
                (true, utf8(MAX_STRING), Some(MAX_STRING)),
                (true, utf8(MAX_STRING + 1), None),
            ] {
                let chunk = pool(utf8_pool, &data);
                let s = Strings::new(&chunk).unwrap();
                assert_eq!(s.get(0).map(|t| t.len()), want, "utf8={utf8_pool} len={}", data.len());
            }
            // A long-form UTF-16 length that claims far more than the chunk holds: refused, not read.
            let mut d = Vec::new();
            d.extend(0xffffu16.to_le_bytes());
            d.extend(0xffffu16.to_le_bytes());
            let chunk = pool(false, &d);
            assert_eq!(Strings::new(&chunk).unwrap().get(0), None);
        }
    }
}
