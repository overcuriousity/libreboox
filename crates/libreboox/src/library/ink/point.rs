//! Notes' V1 point files (`point/<pageKey>#<revisionId>#points`), one per drawing session. Port of
//! Alexandria's `booxpage/point.go` (itself selectively ported from UltraBridge, Apache-2.0).
//!
//! Layout, big-endian: a 76-byte header; per shape a block of 4 attribute bytes and 16 bytes per
//! point (x, y as f32; size, pressure as i16; time as u32); then the xref table, 44 bytes per shape
//! (36-byte id, NUL-padded; block offset; block length); then the xref table's offset (u32).

use std::collections::HashMap;

use super::InkError;

const HEADER: usize = 76;
const XREF_ENTRY: usize = 44;
const POINT: usize = 16;
const ATTRS: usize = 4;
/// Coordinates beyond this are corrupt.
const COORD_MAX: f32 = 1e7;

/// One sample of a stroke: page units, and the pen's raw pressure.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TinyPoint {
    pub x: f32,
    pub y: f32,
    pub pressure: f32,
}

/// Each shape's points, by shape uniqueId.
pub fn parse_point_file(bytes: &[u8]) -> Result<HashMap<String, Vec<TinyPoint>>, InkError> {
    if bytes.len() < HEADER + 4 {
        return Err(InkError("point file too short"));
    }
    let end = bytes.len() - 4;
    let xref_off = usize::try_from(be32(&bytes[end..])).unwrap_or(usize::MAX);
    if xref_off < HEADER || xref_off >= end {
        return Err(InkError("invalid point file xref offset"));
    }
    let xref = &bytes[xref_off..end];
    if !xref.len().is_multiple_of(XREF_ENTRY) {
        return Err(InkError("unsupported point file format version"));
    }
    let mut out = HashMap::with_capacity(xref.len() / XREF_ENTRY);
    for entry in xref.as_chunks::<XREF_ENTRY>().0 {
        let id = String::from_utf8_lossy(&entry[..36]).trim_end_matches(['\0', ' ']).to_owned();
        let offset = usize::try_from(be32(&entry[36..40])).unwrap_or(usize::MAX);
        let length = usize::try_from(be32(&entry[40..44])).unwrap_or(usize::MAX);
        if offset < HEADER
            || length < ATTRS
            || offset > xref_off
            || length > xref_off - offset
            || !(length - ATTRS).is_multiple_of(POINT)
        {
            return Err(InkError("point data block out of range"));
        }
        let mut points = Vec::with_capacity((length - ATTRS) / POINT);
        for rec in bytes[offset + ATTRS..offset + length].as_chunks::<POINT>().0 {
            let x = f32::from_bits(be32(&rec[0..4]));
            let y = f32::from_bits(be32(&rec[4..8]));
            if !x.is_finite() || !y.is_finite() || x.abs() > COORD_MAX || y.abs() > COORD_MAX {
                return Err(InkError("invalid point coordinate"));
            }
            let pressure = f32::from(i16::from_be_bytes([rec[10], rec[11]]));
            points.push(TinyPoint { x, y, pressure });
        }
        out.insert(id, points);
    }
    Ok(out)
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::super::testenc::point_file;
    use super::*;

    #[test]
    fn point_file_roundtrip() {
        let a = vec![(1.5, 2.25, 100), (3.0, 4.0, 2047)];
        let b = vec![(10.0, 20.0, 0)];
        let raw = point_file(&[("shape-a", a), ("0123456789abcdef0123456789abcdef0123", b), ("empty", vec![])]);
        let out = parse_point_file(&raw).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(
            out["shape-a"],
            vec![TinyPoint { x: 1.5, y: 2.25, pressure: 100.0 }, TinyPoint { x: 3.0, y: 4.0, pressure: 2047.0 }]
        );
        // A full 36-byte id has no padding.
        assert_eq!(out["0123456789abcdef0123456789abcdef0123"], vec![TinyPoint { x: 10.0, y: 20.0, pressure: 0.0 }]);
        assert!(out["empty"].is_empty());
    }

    #[test]
    fn broken_point_files_are_refused() {
        assert!(parse_point_file(&[0u8; 20]).is_err());
        let mut raw = point_file(&[("a", vec![(1.0, 1.0, 1)])]);
        // The xref offset points past the end.
        let n = raw.len();
        raw[n - 4..].copy_from_slice(&(n as u32).to_be_bytes());
        assert!(parse_point_file(&raw).is_err());
        // A coordinate that is not a number.
        let raw = point_file(&[("a", vec![(f32::NAN, 1.0, 1)])]);
        assert!(parse_point_file(&raw).is_err());
        let raw = point_file(&[("a", vec![(1.0, 2e7, 1)])]);
        assert!(parse_point_file(&raw).is_err());
    }
}
