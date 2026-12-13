//! NeoReader's shape archives: zip files holding a `ShapeInfoProtoList` in the reader's own
//! numbering (`ReaderShapeDocProto`), not the Notes one. Decoded by field number with a small
//! hand-written wire reader, as Alexandria does with `protowire` (`booxpage/reader.go`).

use std::collections::HashMap;
use std::io::{Cursor, Read};

use super::{InkError, PEN_TYPES, SHAPE_MARKER};

/// One archive entry at most (inflated).
const ENTRY_MAX: u64 = 16 << 20;
/// All entries of one page's archives together (inflated).
const DECODED_MAX: usize = 128 << 20;
/// Distinct strokes on one page.
const SHAPES_MAX: usize = 50_000;
/// Nested groups skipped in an unknown field.
const DEPTH_MAX: usize = 64;

/// One record of a stroke as NeoReader stored it. `status` 0 (absent) is live.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawShape {
    pub unique_id: String,
    pub sub_page: String,
    pub revision_id: String,
    /// `pdf-<obj>-<gen>` from the position JSON (field 33, else 31); may be empty.
    pub page_reference: String,
    pub page_key: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// ARGB.
    pub color: i32,
    /// Page units.
    pub thickness: f32,
    pub shape_type: i32,
    pub status: i32,
}

impl RawShape {
    /// A pen stroke (Alexandria's `scribbleTypes`); erasers, text and shapes are not.
    pub fn pen(&self) -> bool {
        PEN_TYPES.contains(&self.shape_type)
    }

    /// A highlighter stroke, which the firmware blends with darken.
    pub fn marker(&self) -> bool {
        self.shape_type == SHAPE_MARKER
    }
}

/// Merges one page's shape archives the way NeoReader does: the newest `updatedAt` per uniqueId
/// wins (a later record wins a tie). Removed strokes are kept so callers can tell them from missing
/// ones. The result is in drawing order: created, then uniqueId.
pub fn decode_shapes(archives: &[Vec<u8>]) -> Result<Vec<RawShape>, InkError> {
    let mut winners: HashMap<String, RawShape> = HashMap::new();
    let mut decoded = 0usize;
    for raw in archives {
        if !raw.is_empty() && raw.iter().all(|b| *b == 0) {
            continue; // a zeroed pen session; the rest of the page is still good
        }
        let mut z =
            zip::ZipArchive::new(Cursor::new(raw.as_slice())).map_err(|_| InkError("invalid reader shape archive"))?;
        for i in 0..z.len() {
            let f = z.by_index(i).map_err(|_| InkError("unreadable reader shape archive"))?;
            if f.is_dir() {
                continue;
            }
            let mut b = Vec::new();
            f.take(ENTRY_MAX + 1).read_to_end(&mut b).map_err(|_| InkError("unreadable reader shape archive"))?;
            if b.len() as u64 > ENTRY_MAX {
                return Err(InkError("unreadable reader shape archive"));
            }
            decoded += b.len();
            if decoded > DECODED_MAX {
                return Err(InkError("expanded reader shapes exceed the limit"));
            }
            for s in shape_list(&b)? {
                if s.unique_id.is_empty() {
                    return Err(InkError("reader shape identity missing"));
                }
                match winners.get(&s.unique_id) {
                    None if winners.len() >= SHAPES_MAX => {
                        return Err(InkError("page exceeds the reader shape limit"));
                    }
                    Some(old) if s.updated_at < old.updated_at => {}
                    _ => {
                        winners.insert(s.unique_id.clone(), s);
                    }
                }
            }
        }
    }
    let mut out: Vec<RawShape> = winners.into_values().collect();
    out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.unique_id.cmp(&b.unique_id)));
    Ok(out)
}

/// A `ShapeInfoProtoList`: every field 1 is a shape; other fields are skipped.
fn shape_list(mut b: &[u8]) -> Result<Vec<RawShape>, InkError> {
    const BAD: InkError = InkError("invalid reader shape list");
    let mut out = Vec::new();
    while !b.is_empty() {
        let (num, wire) = tag(&mut b).ok_or(BAD)?;
        if num == 1 && wire == LEN {
            out.push(shape(len_bytes(&mut b).ok_or(BAD)?)?);
        } else {
            skip(&mut b, num, wire, 0).ok_or(BAD)?;
        }
    }
    Ok(out)
}

/// Field numbers from `ReaderShapeDocProto.ShapeInfoProto`.
fn shape(mut b: &[u8]) -> Result<RawShape, InkError> {
    const BAD: InkError = InkError("invalid reader shape");
    let mut s = RawShape::default();
    let (mut v2, mut v3) = (String::new(), String::new());
    while !b.is_empty() {
        let (num, wire) = tag(&mut b).ok_or(BAD)?;
        let (mut u, mut text) = (0u64, String::new());
        match wire {
            VARINT => u = varint(&mut b).ok_or(BAD)?,
            I32 => u = u64::from(u32::from_le_bytes(take::<4>(&mut b).ok_or(BAD)?)),
            LEN => text = String::from_utf8_lossy(len_bytes(&mut b).ok_or(BAD)?).into_owned(),
            _ => skip(&mut b, num, wire, 0).ok_or(BAD)?,
        }
        // Truncations as Go's int32(u) and int64(u).
        #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
        match num {
            1 => s.unique_id = text,
            3 => s.created_at = u as i64,
            4 => s.updated_at = u as i64,
            5 => s.sub_page = text,
            9 => s.color = u as i32,
            12 if wire == I32 => s.thickness = f32::from_bits(u as u32),
            15 => s.shape_type = u as i32,
            25 => s.revision_id = text,
            27 => s.status = u as i32,
            31 => v2 = text,
            33 => v3 = text,
            34 => s.page_key = text,
            _ => {}
        }
    }
    #[derive(serde::Deserialize)]
    struct Position {
        #[serde(rename = "pageReferenceId", default)]
        page_reference_id: String,
    }
    for position in [v3, v2] {
        if let Ok(p) = serde_json::from_str::<Position>(&position)
            && !p.page_reference_id.is_empty()
        {
            s.page_reference = p.page_reference_id;
            break;
        }
    }
    Ok(s)
}

const VARINT: u64 = 0;
const I64: u64 = 1;
const LEN: u64 = 2;
const SGROUP: u64 = 3;
const EGROUP: u64 = 4;
const I32: u64 = 5;

/// A base-128 varint of at most 10 bytes (the tenth carries one bit).
fn varint(b: &mut &[u8]) -> Option<u64> {
    let mut v = 0u64;
    for i in 0..10 {
        let (&byte, rest) = b.split_first()?;
        *b = rest;
        if i == 9 && byte > 1 {
            return None;
        }
        v |= u64::from(byte & 0x7f) << (7 * i);
        if byte < 0x80 {
            return Some(v);
        }
    }
    None
}

/// Field number and wire type; number 0 and numbers above 2^29 - 1 are invalid.
fn tag(b: &mut &[u8]) -> Option<(u64, u64)> {
    let t = varint(b)?;
    let num = t >> 3;
    (1..=(1 << 29) - 1).contains(&num).then_some((num, t & 7))
}

fn take<const N: usize>(b: &mut &[u8]) -> Option<[u8; N]> {
    let (head, rest) = b.split_first_chunk::<N>()?;
    *b = rest;
    Some(*head)
}

fn len_bytes<'a>(b: &mut &'a [u8]) -> Option<&'a [u8]> {
    let n = usize::try_from(varint(b)?).ok()?;
    if n > b.len() {
        return None;
    }
    let (v, rest) = b.split_at(n);
    *b = rest;
    Some(v)
}

/// Skips one field's value (as `protowire.ConsumeFieldValue`), groups included.
fn skip(b: &mut &[u8], num: u64, wire: u64, depth: usize) -> Option<()> {
    match wire {
        VARINT => varint(b).map(drop),
        I64 => take::<8>(b).map(drop),
        LEN => len_bytes(b).map(drop),
        I32 => take::<4>(b).map(drop),
        SGROUP if depth < DEPTH_MAX => loop {
            let (n, w) = tag(b)?;
            if w == EGROUP {
                return (n == num).then_some(());
            }
            skip(b, n, w, depth + 1)?;
        },
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::super::testenc::{S, list, zip};
    use super::*;

    #[test]
    fn shapes_newest_wins_and_status() {
        let mut a1 = S::new("a", "100", "sp", "r1");
        a1.updated = 10;
        let mut a2 = a1.clone();
        a2.updated = 20;
        a2.thickness = 9.0;
        let mut a_old = a1.clone();
        a_old.updated = 5;
        a_old.thickness = 1.0;
        let mut b = S::new("b", "100", "sp", "r1");
        b.created = 500;
        let mut b_removed = b.clone();
        b_removed.updated = 2000;
        b_removed.status = Some(1);
        // Two archives; the newer record of "a" sits in the first, an older one in the second.
        let first = zip(&[list(&[a1, a2]), list(&[b])]);
        let second = zip(&[list(&[a_old, b_removed])]);
        let zeroed = vec![0u8; 64];
        let out = decode_shapes(&[first, zeroed, second]).unwrap();
        assert_eq!(out.len(), 2);
        // Drawing order: "b" was created first.
        assert_eq!(out[0].unique_id, "b");
        assert_eq!(out[0].status, 1);
        assert_eq!(out[0].updated_at, 2000);
        assert_eq!(out[1].unique_id, "a");
        assert_eq!(out[1].status, 0);
        assert_eq!(out[1].updated_at, 20);
        assert!((out[1].thickness - 9.0).abs() < f32::EPSILON);
    }

    #[test]
    fn shape_fields_decoded() {
        let mut s = S::new("u-1", "-12345", "sub-0", "rev-7");
        s.color = -40_605; // 0xFFFF6163, a sign-extended varint
        s.thickness = 3.75;
        s.shape_type = 15;
        s.created = 1_700_000_000_123;
        s.updated = 1_700_000_000_456;
        s.pos = Some(r#"{"pageReferenceId":"pdf-12-0"}"#.into());
        s.pos_v2 = Some(r#"{"pageReferenceId":"pdf-99-0"}"#.into());
        let out = decode_shapes(&[zip(&[list(&[s])])]).unwrap();
        let r = &out[0];
        assert_eq!(r.unique_id, "u-1");
        assert_eq!(r.page_key, "-12345");
        assert_eq!(r.sub_page, "sub-0");
        assert_eq!(r.revision_id, "rev-7");
        assert_eq!(r.color, -40_605);
        assert_eq!(r.color as u32, 0xFFFF_6163);
        assert!((r.thickness - 3.75).abs() < f32::EPSILON);
        assert_eq!(r.shape_type, 15);
        assert!(r.pen() && r.marker());
        assert_eq!(r.created_at, 1_700_000_000_123);
        assert_eq!(r.updated_at, 1_700_000_000_456);
        assert_eq!(r.status, 0);
        assert_eq!(r.page_reference, "pdf-12-0");

        // Without field 33 the older position (31) is used; an eraser is not a pen.
        let mut t = S::new("u-2", "1", "s", "r");
        t.pos_v2 = Some(r#"{"pageReferenceId":"pdf-99-0"}"#.into());
        t.shape_type = 7;
        let out = decode_shapes(&[zip(&[list(&[t])])]).unwrap();
        assert_eq!(out[0].page_reference, "pdf-99-0");
        assert!(!out[0].pen());
    }

    /// An archive written as a stream (sizes and CRC in a data descriptor after the data) whose
    /// descriptor is not where or what it should be: the central directory is what counts.
    #[test]
    fn misplaced_data_descriptor_read() {
        use std::io::Write;
        let entry = list(&[S::new("a", "100", "sp", "r1")]);
        let mut z = zip::ZipWriter::new_stream(Vec::new());
        let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        z.start_file("shape0.pb", o).unwrap();
        z.write_all(&entry).unwrap();
        let mut bytes = z.finish().unwrap().into_inner();
        assert_eq!(bytes[6] & 0x08, 0x08, "a data descriptor follows the entry");
        let at = bytes.windows(4).position(|w| w == b"PK\x07\x08").expect("descriptor signature");
        // The descriptor's CRC and sizes are wrong: as if it had been written somewhere else.
        bytes[at + 4..at + 16].fill(0xA5);
        let out = decode_shapes(&[bytes]).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].unique_id, "a");
    }

    #[test]
    fn broken_input_is_refused() {
        assert!(decode_shapes(&[b"not a zip".to_vec()]).is_err());
        // A truncated shape.
        let mut l = list(&[S::new("a", "1", "s", "r")]);
        l.truncate(l.len() - 3);
        assert!(decode_shapes(&[zip(&[l])]).is_err());
        // A shape without an id.
        let s = S::new("", "1", "s", "r");
        assert!(decode_shapes(&[zip(&[list(&[s])])]).is_err());
    }
}
