//! The tablet's handwriting on books (write-back). NeoReader keeps a book's ink beside the book,
//! never inside it: `<uid>/reader/<book>/shape/<pageKey>#<rev>#<ms>.zip` archives of
//! `ReaderShapeDocProto` shapes and `point/<pageKey>#<revisionId>#points` files in Notes' V1 point
//! format, with the page keys listed in the book's modeType 7 reading record
//! (`readerNotePageNameMap`). Ported from Alexandria's `booxpage/reader.go`, `point.go` and
//! `boox/reader_notes.go`; see its `docs/boox-reader-notes.md`.

pub mod load;
pub mod point;
pub mod shape;

pub use load::{Ink, InkListing, Stroke, decode_ink, ink_signature, load_ink, sync_note_maps};
pub use point::{TinyPoint, parse_point_file};
pub use shape::{RawShape, decode_shapes};

/// The firmware's pen shape types (Alexandria's `scribbleTypes`): only these are drawn.
pub const PEN_TYPES: [i32; 10] = [2, 3, 4, 5, 15, 21, 22, 47, 60, 61];
/// The marker pen (`MarkerScribbleShape`), blended with darken.
pub const SHAPE_MARKER: i32 = 15;

/// A shape archive or point file that cannot be read, or one over a limit.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct InkError(pub &'static str);

impl From<InkError> for crate::error::Error {
    fn from(e: InkError) -> Self {
        oc_kit::OcError::internal(e).into()
    }
}

/// A synthetic encoder for tests: shape lists, archives and point files built from scratch (the
/// repository is public; no real handwriting goes into fixtures).
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod testenc {
    use std::io::Write;

    pub fn varint(out: &mut Vec<u8>, mut v: u64) {
        while v >= 0x80 {
            out.push((v as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    pub fn tag(out: &mut Vec<u8>, num: u64, wire: u64) {
        varint(out, num << 3 | wire);
    }

    pub fn bytes(out: &mut Vec<u8>, num: u64, b: &[u8]) {
        tag(out, num, 2);
        varint(out, b.len() as u64);
        out.extend_from_slice(b);
    }

    /// One shape as NeoReader writes it (`ReaderShapeDocProto.ShapeInfoProto`).
    #[derive(Clone)]
    pub struct S {
        pub id: String,
        pub created: i64,
        pub updated: i64,
        pub sub_page: String,
        pub color: i32,
        pub thickness: f32,
        pub shape_type: i32,
        pub rev: String,
        pub status: Option<i32>,
        pub pos: Option<String>,
        pub pos_v2: Option<String>,
        pub page_key: String,
    }

    impl S {
        pub fn new(id: &str, page_key: &str, sub_page: &str, rev: &str) -> Self {
            Self {
                id: id.into(),
                created: 1000,
                updated: 1000,
                sub_page: sub_page.into(),
                color: -16_777_216,
                thickness: 2.5,
                shape_type: 2,
                rev: rev.into(),
                status: None,
                pos: None,
                pos_v2: None,
                page_key: page_key.into(),
            }
        }

        pub fn encode(&self) -> Vec<u8> {
            let mut o = Vec::new();
            bytes(&mut o, 1, self.id.as_bytes());
            bytes(&mut o, 2, b"ignored doc id");
            tag(&mut o, 3, 0);
            varint(&mut o, self.created as u64);
            tag(&mut o, 4, 0);
            varint(&mut o, self.updated as u64);
            bytes(&mut o, 5, self.sub_page.as_bytes());
            tag(&mut o, 9, 0);
            varint(&mut o, i64::from(self.color) as u64);
            tag(&mut o, 12, 5);
            o.extend_from_slice(&self.thickness.to_le_bytes());
            tag(&mut o, 13, 1); // an unknown fixed64, skipped
            o.extend_from_slice(&7u64.to_le_bytes());
            tag(&mut o, 15, 0);
            varint(&mut o, i64::from(self.shape_type) as u64);
            bytes(&mut o, 25, self.rev.as_bytes());
            if let Some(s) = self.status {
                tag(&mut o, 27, 0);
                varint(&mut o, i64::from(s) as u64);
            }
            if let Some(p) = &self.pos_v2 {
                bytes(&mut o, 31, p.as_bytes());
            }
            if let Some(p) = &self.pos {
                bytes(&mut o, 33, p.as_bytes());
            }
            bytes(&mut o, 34, self.page_key.as_bytes());
            o
        }
    }

    /// A `ShapeInfoProtoList`: each shape as field 1.
    pub fn list(shapes: &[S]) -> Vec<u8> {
        let mut o = Vec::new();
        tag(&mut o, 2, 0); // an unknown varint before the list, skipped
        varint(&mut o, 3);
        for s in shapes {
            bytes(&mut o, 1, &s.encode());
        }
        o
    }

    /// A zip archive with one entry per item.
    pub fn zip(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let o = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (i, e) in entries.iter().enumerate() {
            z.start_file(format!("shape{i}.pb"), o).unwrap();
            z.write_all(e).unwrap();
        }
        z.finish().unwrap().into_inner()
    }

    /// A V1 point file: a 76-byte header, one block per shape (4 attribute bytes, then 16 bytes
    /// per point: x, y as f32, size, pressure as i16, time as u32, big-endian), the xref table
    /// (36-byte id, offset, length) and the xref offset.
    /// x, y and pressure.
    pub type Points = Vec<(f32, f32, i16)>;

    pub fn point_file(shapes: &[(&str, Points)]) -> Vec<u8> {
        let mut o = vec![0u8; 76];
        let mut xref = Vec::new();
        for (id, points) in shapes {
            let offset = o.len() as u32;
            o.extend_from_slice(&[0, 1, 0, 2]);
            for (i, (x, y, p)) in points.iter().enumerate() {
                o.extend_from_slice(&x.to_be_bytes());
                o.extend_from_slice(&y.to_be_bytes());
                o.extend_from_slice(&3i16.to_be_bytes());
                o.extend_from_slice(&p.to_be_bytes());
                o.extend_from_slice(&(i as u32 * 10).to_be_bytes());
            }
            let mut name = id.as_bytes().to_vec();
            name.resize(36, 0);
            xref.extend_from_slice(&name);
            xref.extend_from_slice(&offset.to_be_bytes());
            xref.extend_from_slice(&(o.len() as u32 - offset).to_be_bytes());
        }
        let xref_off = o.len() as u32;
        o.extend_from_slice(&xref);
        o.extend_from_slice(&xref_off.to_be_bytes());
        o
    }
}
