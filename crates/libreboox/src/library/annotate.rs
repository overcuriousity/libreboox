//! Write-back: the tablet's strokes drawn into a book's PDF as ink annotations.
//!
//! Each stroke becomes one `/Annot` of `/Subtype /Ink` on its page (`/NM (libreboox:<id>)`, so a
//! reader can tell them apart and remove them), with an appearance stream drawn the way Alexandria's
//! `inkContent` does (`internal/boox/annotated_pdf.go`): round caps, a width that follows pressure,
//! the polyline split where the width changes, and a marker blended with `/BM /Darken`. Page
//! content streams and resources are never changed; the page dictionary only gains `/Annots`. The
//! result is an incremental update appended to the original's unchanged bytes ([`annotate_pdf`]).
//!
//! Pages are found as NeoReader names them (Alexandria's `docs/boox-reader-notes.md`): the page
//! reference `pdf-<obj>-<gen>` (or `pdf-invalid-<index>`), keyed by the Java `String.hashCode` of
//! `{"pageReferenceId":"<ref>"}`. Points are PDF units in the page as displayed: crop box, top-left
//! origin, y down.
//!
//! The PDF is parsed and written only in the child `libreboox annotate` ([`run_child`]), started by
//! [`annotate`] with the limits of `libreboox extract` (see [`crate::ai::extract`]).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};

use lopdf::{Dictionary, Document, IncrementalDocument, Object, ObjectId, Stream, StringFormat, dictionary};
use oc_kit::OcError;
use tokio::io::AsyncReadExt;

use crate::ai::extract::{self, Runner};
use crate::app::AppState;
use crate::boox::oss;
use crate::error::Error;
use crate::library::ink::{SHAPE_MARKER, Stroke, TinyPoint};

/// What [`annotate_pdf`] drew: pages that got annotations, strokes drawn, and strokes whose page
/// key names no page of this PDF.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AnnotateReport {
    pub pages: usize,
    pub strokes: usize,
    pub unplaced: usize,
}

/// A PDF that could not be read or written.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct AnnotateError(pub &'static str);

/// The one message [`annotate`] fails with.
pub const FAILED: &str = "could not draw on this PDF";
/// The child's exit code on failure.
const EXIT_FAILED: u8 = 2;
/// The most report bytes read from the child.
const REPORT_MAX: u64 = 4096;
/// The largest object number a PDF may use.
const OBJECT_MAX: u32 = 8_388_607;

/// Bytes a cross-reference stream may decode to beyond what its entries need (padding).
const XREF_SLACK: usize = 64 * 1024;
/// The ExtGState name the marker's appearance uses.
const MARKER_GS: &str = "LbxMarker";

/// NeoReader's page key for a page reference: the Java `String.hashCode` (UTF-16 code units, i32)
/// of `{"pageReferenceId":"<reference>"}`, in decimal.
pub fn page_key(reference: &str) -> String {
    format!("{{\"pageReferenceId\":\"{reference}\"}}")
        .encode_utf16()
        .fold(0i32, |h, u| h.wrapping_mul(31).wrapping_add(i32::from(u)))
        .to_string()
}

/// A page's crop box (media box when it has none) and rotation.
#[derive(Debug, Clone, Copy)]
struct Geometry {
    llx: f64,
    lly: f64,
    urx: f64,
    ury: f64,
    rotate: i64,
}

impl Geometry {
    /// A point as NeoReader stores it (displayed page, top-left origin, y down) in PDF space. With
    /// no rotation that is `(llx + x, ury - y)`; rotated pages follow Alexandria's form matrices.
    fn map(&self, p: TinyPoint) -> (f64, f64) {
        let (x, y) = (f64::from(p.x), f64::from(p.y));
        match self.rotate {
            90 => (self.llx + y, self.lly + x),
            180 => (self.urx - x, self.lly + y),
            270 => (self.urx - y, self.ury - x),
            _ => (self.llx + x, self.ury - y),
        }
    }
}

/// An attribute of the page or, when the page has none, of its nearest ancestor (`MediaBox`,
/// `CropBox` and `Rotate` are inheritable), dereferenced.
fn inherited<'a>(doc: &'a Document, page: &'a Dictionary, key: &[u8]) -> Option<&'a Object> {
    let mut d = page;
    for _ in 0..64 {
        if let Ok(o) = d.get(key) {
            return doc.dereference(o).ok().map(|(_, o)| o);
        }
        d = doc.get_dictionary(d.get(b"Parent").ok()?.as_reference().ok()?).ok()?;
    }
    None
}

fn number(doc: &Document, o: &Object) -> Option<f64> {
    doc.dereference(o).ok()?.1.as_float().ok().map(f64::from).filter(|v| v.is_finite())
}

/// A rectangle array, normalised to (llx, lly, urx, ury).
fn rectangle(doc: &Document, o: &Object) -> Option<[f64; 4]> {
    let a = o.as_array().ok()?;
    if a.len() != 4 {
        return None;
    }
    let v: Vec<f64> = a.iter().map(|n| number(doc, n)).collect::<Option<_>>()?;
    Some([v[0].min(v[2]), v[1].min(v[3]), v[0].max(v[2]), v[1].max(v[3])])
}

fn geometry(doc: &Document, page: ObjectId) -> Result<Geometry, AnnotateError> {
    let d = doc.get_dictionary(page).map_err(|_| AnnotateError("page is not a dictionary"))?;
    let rect = inherited(doc, d, b"CropBox")
        .and_then(|o| rectangle(doc, o))
        .or_else(|| inherited(doc, d, b"MediaBox").and_then(|o| rectangle(doc, o)))
        .ok_or(AnnotateError("page has no media box"))?;
    // `/Rotate` is an integer, but some writers give it as a real (`90.0`).
    let rotate = inherited(doc, d, b"Rotate")
        .and_then(|o| o.as_i64().ok().or_else(|| number(doc, o).map(|v| v.round() as i64)))
        .unwrap_or(0)
        .rem_euclid(360);
    Ok(Geometry { llx: rect[0], lly: rect[1], urx: rect[2], ury: rect[3], rotate })
}

/// A pen type's response to pressure (Alexandria's `penStyles`, from UltraBridge, Apache-2.0):
/// exponent, minimum and maximum width as fractions of the thickness.
fn pen_style(shape_type: i32) -> (f64, f64, f64) {
    match shape_type {
        2 => (0.8, 0.3, 0.7),
        3 => (0.6, 0.4, 1.0),
        4 => (0.4, 0.2, 1.2),
        5 => (0.3, 0.1, 1.5),
        15 => (0.9, 0.8, 1.2),
        21 => (0.3, 0.15, 1.6),
        22 => (0.5, 0.3, 1.0),
        47 => (1.0, 0.9, 1.1),
        60 | 61 => (0.35, 0.15, 1.4),
        _ => (0.5, 0.3, 1.0),
    }
}

/// Alexandria's `pressureToWidth`: pressure 0..4095 through the pen's curve, at least 0.5.
fn pressure_width(pressure: f64, thickness: f64, shape_type: i32) -> f64 {
    let (exp, min, max) = pen_style(shape_type);
    let curved = (pressure / 4095.0).clamp(0.0, 1.0).powf(exp);
    (min * thickness + curved * (max - min) * thickness).max(0.5)
}

/// Alexandria's `StrokeWidths`: each segment's width from its two points' mean pressure; one point
/// gets one width.
fn stroke_widths(s: &Stroke) -> Vec<f64> {
    let t = f64::from(s.thickness);
    if let [p] = s.points.as_slice() {
        return vec![pressure_width(f64::from(p.pressure), t, s.shape_type)];
    }
    s.points
        .windows(2)
        .map(|w| pressure_width((f64::from(w[0].pressure) + f64::from(w[1].pressure)) / 2.0, t, s.shape_type))
        .collect()
}

/// A number for a content stream: two decimals, no trailing zeros (Alexandria's `num`).
fn num(v: f64) -> String {
    if !v.is_finite() {
        return "0".into();
    }
    let r = (v * 100.0).round() / 100.0;
    if r == 0.0 { "0".into() } else { r.to_string() }
}

fn rgb(argb: i32) -> [f64; 3] {
    let c = argb as u32;
    [c >> 16 & 0xff, c >> 8 & 0xff, c & 0xff].map(|v| f64::from(v) / 255.0)
}

/// One stroke's appearance (Alexandria's `inkContent`): round caps and joins, its colour, and
/// polylines split only where the pressure width changes by 0.05 or more; points already in PDF
/// space.
fn ink_content(s: &Stroke, pts: &[(f64, f64)]) -> Vec<u8> {
    let mut b = String::from("1 J 1 j\nq ");
    if s.shape_type == SHAPE_MARKER {
        b.push_str(&format!("/{MARKER_GS} gs "));
    }
    let [r, g, bl] = rgb(s.color_argb);
    b.push_str(&format!("{} {} {} RG\n", num(r), num(g), num(bl)));
    let widths = stroke_widths(s);
    let pt = |i: usize| format!("{} {}", num(pts[i].0), num(pts[i].1));
    if pts.len() == 1 {
        b.push_str(&format!("{} w {} m {} l S\n", num(widths[0]), pt(0), pt(0)));
    } else {
        let mut i = 0;
        while i < widths.len() {
            let mut j = i;
            while j + 1 < widths.len() && (widths[j + 1] - widths[i]).abs() < 0.05 {
                j += 1;
            }
            b.push_str(&format!("{} w {} m", num(widths[i]), pt(i)));
            for k in i + 1..=j + 1 {
                b.push_str(&format!(" {} l", pt(k)));
            }
            b.push_str(" S\n");
            i = j + 1;
        }
    }
    b.push_str("Q\n");
    b.into_bytes()
}

fn reals(v: &[f64]) -> Object {
    Object::Array(v.iter().map(|&n| Object::Real(n as f32)).collect())
}

/// Adds one stroke's ink annotation (and its appearance) to `doc`; `None` for a stroke without points.
fn ink_annotation(doc: &mut Document, page: ObjectId, geo: &Geometry, s: &Stroke) -> Option<ObjectId> {
    if s.points.is_empty() {
        return None;
    }
    let pts: Vec<(f64, f64)> = s.points.iter().map(|p| geo.map(*p)).collect();
    let pad = f64::from(s.thickness).max(0.0);
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for &(x, y) in &pts {
        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
    }
    // Padded by the thickness, kept inside the crop box.
    let clamp = |v: f64, lo: f64, hi: f64| v.max(lo).min(hi);
    let rect = [
        clamp(x0 - pad, geo.llx, geo.urx),
        clamp(y0 - pad, geo.lly, geo.ury),
        clamp(x1 + pad, geo.llx, geo.urx),
        clamp(y1 + pad, geo.lly, geo.ury),
    ];
    let mut form = dictionary! { "Type" => "XObject", "Subtype" => "Form", "BBox" => reals(&rect) };
    if s.shape_type == SHAPE_MARKER {
        form.set(
            "Resources",
            dictionary! { "ExtGState" => dictionary! { MARKER_GS => dictionary! { "Type" => "ExtGState", "BM" => "Darken" } } },
        );
    }
    let ap = doc.add_object(Stream::new(form, ink_content(s, &pts)));
    let alpha = f64::from((s.color_argb as u32) >> 24) / 255.0;
    let ink: Vec<f64> = pts.iter().flat_map(|&(x, y)| [x, y]).collect();
    let annot = dictionary! {
        "Type" => "Annot",
        "Subtype" => "Ink",
        "NM" => Object::String(format!("libreboox:{}", s.id).into_bytes(), StringFormat::Literal),
        "Rect" => reals(&rect),
        "InkList" => vec![reals(&ink)],
        "C" => reals(&rgb(s.color_argb)),
        "CA" => Object::Real(alpha as f32),
        "BS" => dictionary! { "W" => Object::Real(s.thickness) },
        "F" => 4,
        "P" => page,
        "AP" => dictionary! { "N" => ap },
    };
    Some(doc.add_object(annot))
}

/// Whether an `/Annots` entry is one of the annotations about to be drawn (its `/NM` is one of
/// `names`): libreboox drew it before, from the same stroke.
fn redrawn(doc: &Document, entry: &Object, names: &HashSet<Vec<u8>>) -> bool {
    doc.dereference(entry)
        .ok()
        .and_then(|(_, o)| o.as_dict().ok())
        .and_then(|d| d.get(b"NM").ok())
        .and_then(|nm| doc.dereference(nm).ok())
        .and_then(|(_, nm)| nm.as_str().ok())
        .is_some_and(|nm| names.contains(nm))
}

/// The page dictionary to write back with its `/Annots` minus the annotations of strokes about to
/// be drawn again (`names`, so drawing onto an already annotated file cannot duplicate them; other
/// annotations, libreboox's from other strokes included, stay); `None` when `/Annots` is there
fn page_with_annots(doc: &Document, page: ObjectId, names: &HashSet<Vec<u8>>) -> Option<(Dictionary, Vec<Object>)> {
    let dict = doc.get_dictionary(page).ok()?.clone();
    let annots = match dict.get(b"Annots") {
        Err(_) => Vec::new(),
        Ok(o) => match doc.dereference(o) {
            Ok((_, Object::Array(a))) => a.iter().filter(|e| !redrawn(doc, e, names)).cloned().collect(),
            _ => return None,
        },
    };
    Some((dict, annots))
}

/// Draws `strokes` into the PDF at `original` and writes the result to `out`, in this process.
/// `original` must be libreboox's stored original of the book, never a file it wrote back: the
/// strokes are the book's whole ink, not an increment. (libreboox's own earlier annotations on a
/// page that gets strokes are replaced when they belong to the same strokes, so a mistake cannot
/// duplicate them; any other annotation stays.)
///
/// The result is an incremental update: the original's bytes unchanged, followed by the new
/// annotations and appearance streams, the changed page dictionaries, a cross-reference section
/// of the original's kind (table or stream) and a trailer pointing back to the original's. Object
/// streams, signatures and everything else of the original stay as they were. Only a file whose
/// `%PDF-` header is not at its first byte (the offsets of an update would not line up) is
/// rewritten whole instead (a signature does not survive that). A hybrid-reference file is read
/// with the objects of its hidden cross-reference streams ([`load_hidden`]); one whose stream
/// cannot be read is refused.
///
/// Strokes whose page key names no page are counted as unplaced, and so are the strokes of a page
/// whose `/Annots` is not an array; when nothing is drawn, `out` is a byte copy of the original.
/// Blocking; the server uses [`annotate`].
pub fn annotate_pdf(original: &Path, strokes: &[Stroke], out: &Path) -> Result<AnnotateReport, AnnotateError> {
    let file = std::fs::File::open(original).map_err(|_| AnnotateError("unreadable PDF"))?;
    annotate_file(file, strokes, out)
}

/// [`annotate_pdf`] on an open file (or what of it `file` yields), read whole.
fn annotate_file(
    mut file: impl std::io::Read,
    strokes: &[Stroke],
    out: &Path,
) -> Result<AnnotateReport, AnnotateError> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|_| AnnotateError("unreadable PDF"))?;
    drop(file);
    // lopdf reads the bytes with every `/XRefStm` renamed, put back right after; `load_hidden` adds
    // what those streams list, and the update is written after the original bytes.
    let renamed = hide_xrefstm(&mut bytes)?;
    let loaded = Document::load_mem(&bytes);
    unhide(&mut bytes, &renamed);
    let doc = loaded.map_err(|_| AnnotateError("unreadable PDF"))?;
    if doc.is_encrypted() || doc.was_encrypted() {
        return Err(AnnotateError("encrypted PDF"));
    }
    // Object numbers continue after the trailer's `/Size`; PDF allows them up to OBJECT_MAX.
    let size = doc.trailer.get(b"Size").ok().and_then(|n| n.as_i64().ok()).unwrap_or(0);
    if size > i64::from(OBJECT_MAX) {
        return Err(AnnotateError("PDF object numbers exhausted"));
    }
    let (doc, xrefstm) = load_hidden(&bytes, doc)?;
    let positions: Vec<usize> = renamed.iter().map(|(p, _)| *p).collect();
    let doc = restore_renamed(&bytes, doc, &positions)?;
    let pages: Vec<ObjectId> = doc.get_pages().into_values().collect();
    if pages.is_empty() {
        return Err(AnnotateError("PDF has no pages"));
    }
    // NeoReader names a page by its object reference, or by its index without one.
    let mut names = HashSet::new();
    let mut by_key: HashMap<String, usize> = HashMap::new();
    for (i, (obj, generation)) in pages.iter().enumerate() {
        for name in [format!("pdf-{obj}-{generation}"), format!("pdf-invalid-{i}")] {
            if names.insert(name.clone()) {
                by_key.entry(page_key(&name)).or_insert(i);
            }
        }
    }
    let mut report = AnnotateReport::default();
    let mut on_page: BTreeMap<usize, Vec<&Stroke>> = BTreeMap::new();
    for s in strokes {
        match by_key.get(&s.page_key) {
            Some(&i) => on_page.entry(i).or_default().push(s),
            None => report.unplaced += 1,
        }
    }
    // Only what is new or changed goes into the update; object numbers continue after the
    // original's, and after its trailer's `/Size` when that is larger.
    let mut update = Document::new_from_prev(&doc);
    update.max_id = update.max_id.max(u32::try_from(size.saturating_sub(1)).unwrap_or(0));
    // Each stroke adds two objects (its annotation and appearance).
    let needed = u32::try_from(strokes.len()).ok().and_then(|n| n.checked_mul(2));
    if needed.and_then(|n| update.max_id.checked_add(n)).is_none_or(|last| last > OBJECT_MAX) {
        return Err(AnnotateError("PDF object numbers exhausted"));
    }
    for (i, list) in on_page {
        let page = pages[i];
        let geo = geometry(&doc, page)?;
        let names: HashSet<Vec<u8>> = list.iter().map(|s| format!("libreboox:{}", s.id).into_bytes()).collect();
        let Some((mut dict, mut annots)) = page_with_annots(&doc, page, &names) else {
            report.unplaced += list.len();
            continue;
        };
        let refs: Vec<ObjectId> = list.iter().filter_map(|s| ink_annotation(&mut update, page, &geo, s)).collect();
        if refs.is_empty() {
            continue;
        }
        report.pages += 1;
        report.strokes += refs.len();
        annots.extend(refs.into_iter().map(Object::Reference));
        dict.set("Annots", annots);
        update.objects.insert(page, Object::Dictionary(dict));
    }
    let written = if report.strokes == 0 {
        std::fs::write(out, &bytes)
    } else {
        // Objects lopdf read while renamed could hold a renamed byte (a `trailer` inside a
        // string): output with more renamed keys than the original had is refused.
        let had = bytes.windows(HIDDEN_KEY.len()).filter(|w| w == HIDDEN_KEY).count();
        save(bytes, doc, update, xrefstm, out).and_then(|()| match count_in_file(out, HIDDEN_KEY)? {
            n if n > had => Err(std::io::Error::other("renamed key in output")),
            _ => Ok(()),
        })
    };
    if written.is_err() {
        let _ = std::fs::remove_file(out);
        return Err(AnnotateError("cannot write the PDF"));
    }
    Ok(report)
}

/// A hybrid-reference file: a cross-reference table section whose trailer also names a
/// cross-reference stream (`/XRefStm`) listing more objects, often pages inside object streams.
/// lopdf 0.42 reads an `/XRefStm` only from the newest trailer and only when it has a `/Prev`, so
/// such objects may be unknown to it (an original hybrid file, libreboox's own update of one, or an
/// update by someone else that did not repeat `/XRefStm`).
///
/// This walks the `/Prev` chain in the raw bytes and reads every section itself: its table (in-use
/// entries) or cross-reference stream, and its `/XRefStm` stream (decoded here). The merged
/// cross-reference follows the sections' precedence: within a section its table wins over its
/// hidden stream, and a newer section wins over every older one. Wherever lopdf's table misses or
/// disagrees with it, lopdf's table takes the merged entry and the object is read again with
/// lopdf's own `Reader`, compressed objects included. Returns the newest `/XRefStm`, which the
/// update's trailer repeats. A file without any `/XRefStm` is left as lopdf read it; a section or
/// stream that cannot be read refuses the file.
fn load_hidden(bytes: &[u8], mut doc: Document) -> Result<(Document, Option<i64>), AnnotateError> {
    use lopdf::xref::XrefEntry;
    const REFUSED: AnnotateError = AnnotateError("unsupported cross-reference form");
    // lopdf counts offsets from the `%PDF-` header.
    let buf = &bytes[bytes.windows(5).position(|w| w == b"%PDF-").unwrap_or(0)..];
    // Every section, newest first: its offset, whether it is a table, and its `/XRefStm`.
    let mut sections = Vec::new();
    let mut seen = HashSet::new();
    // The chain lopdf read, from where lopdf starts it.
    if xref_start(buf) != Some(doc.xref_start) {
        return Err(REFUSED);
    }
    let mut at = Some(i64::try_from(doc.xref_start).map_err(|_| REFUSED)?);
    while let Some(offset) = at {
        // A chain that loops (or is absurdly long) is broken: refused.
        if !seen.insert(offset) || seen.len() > 10_000 {
            return Err(REFUSED);
        }
        let offset = usize::try_from(offset).map_err(|_| REFUSED)?;
        let (table, dict) = section_dict(buf, offset).ok_or(REFUSED)?;
        sections.push((offset, table, dict.get(b"XRefStm".as_slice()).and_then(|e| e.value)));
        at = dict.get(b"Prev".as_slice()).and_then(|e| e.value);
    }
    let Some(newest) = sections.iter().find_map(|s| s.2) else {
        return Ok((doc, None));
    };
    // The merged cross-reference: within a section its table wins over its hidden stream, and a
    // newer section wins over every older one.
    let mut merged: BTreeMap<u32, XrefEntry> = BTreeMap::new();
    for (offset, table, stream) in sections {
        let mut own: BTreeMap<u32, XrefEntry> = BTreeMap::new();
        let listed = if table { table_entries(buf, offset) } else { xref_stream_entries(buf, offset) };
        own.extend(listed.ok_or(REFUSED)?);
        if let Some(x) = stream {
            let x = usize::try_from(x).map_err(|_| REFUSED)?;
            for (id, e) in xref_stream_entries(buf, x).ok_or(REFUSED)? {
                own.entry(id).or_insert(e);
            }
        }
        for (id, e) in own {
            merged.entry(id).or_insert(e);
        }
    }
    // Where lopdf's table misses or disagrees, it takes the merged entry and the object is read
    // again from there.
    let mut changed = Vec::new();
    for (id, e) in merged {
        if doc.reference_table.get(id).is_some_and(|old| same(old, &e)) {
            continue;
        }
        let generation = if let XrefEntry::Normal { generation, .. } = e { generation } else { 0 };
        doc.reference_table.insert(id, e);
        changed.push((id, generation));
    }
    let mut reader = lopdf::Reader {
        buffer: buf,
        document: doc,
        encryption_state: None,
        raw_objects: BTreeMap::new(),
        password: None,
        strict: false,
    };
    for id in changed {
        let stale: Vec<ObjectId> =
            reader.document.objects.range((id.0, 0)..=(id.0, u16::MAX)).map(|(k, _)| *k).collect();
        for k in stale {
            reader.document.objects.remove(&k);
        }
        let obj = reader.get_object(id, &mut HashSet::new()).map_err(|_| REFUSED)?;
        reader.document.objects.insert(id, obj);
    }
    let mut doc = reader.document;
    doc.max_id = doc.max_id.max(doc.reference_table.max_id());
    Ok((doc, Some(newest)))
}

fn same(a: &lopdf::xref::XrefEntry, b: &lopdf::xref::XrefEntry) -> bool {
    use lopdf::xref::XrefEntry::{Compressed, Normal};
    match (a, b) {
        (Normal { offset: o1, generation: g1 }, Normal { offset: o2, generation: g2 }) => o1 == o2 && g1 == g2,
        (Compressed { container: c1, index: i1 }, Compressed { container: c2, index: i2 }) => c1 == c2 && i1 == i2,
        _ => false,
    }
}

/// The in-use (`n`) entries of the cross-reference table at `at`; free entries define nothing.
fn table_entries(buf: &[u8], at: usize) -> Option<Vec<(u32, lopdf::xref::XrefEntry)>> {
    let rest = buf.get(at..)?;
    let rest = &rest[rest.iter().position(|c| !c.is_ascii_whitespace())?..];
    let body = rest.strip_prefix(b"xref")?;
    let end = body.windows(7).position(|w| w == b"trailer")?;
    let text = std::str::from_utf8(&body[..end]).ok()?;
    let mut t = text.split_ascii_whitespace();
    let mut out = Vec::new();
    while let Some(start) = t.next() {
        let (start, count): (u32, u32) = (start.parse().ok()?, t.next()?.parse().ok()?);
        for k in 0..count {
            let (offset, generation, kind) = (t.next()?, t.next()?, t.next()?);
            if kind == "n" {
                let entry = lopdf::xref::XrefEntry::Normal {
                    offset: offset.parse().ok()?,
                    generation: generation.parse().ok()?,
                };
                out.push((start.checked_add(k)?, entry));
            }
        }
    }
    Some(out)
}

/// A dictionary's top-level keys (decoded): each key's value when it is a plain integer, and where
/// every occurrence of the key's `/` is. A key given twice takes its last value, as lopdf does.
type DictInts = HashMap<Vec<u8>, DictKey>;

/// One key of [`DictInts`].
#[derive(Debug, Default)]
struct DictKey {
    /// The last occurrence's value, when a plain integer.
    value: Option<i64>,
    /// Every occurrence's `/`, in order.
    at: Vec<usize>,
}

/// The cross-reference section at `at`: whether it is a table, and the integer entries of its
/// dictionary (the `trailer` after a table, or the cross-reference stream's dictionary), each with
/// where its key's `/` is in `buf`.
fn section_dict(buf: &[u8], at: usize) -> Option<(bool, DictInts)> {
    let start = at + buf.get(at..)?.iter().position(|c| !c.is_ascii_whitespace())?;
    let rest = &buf[start..];
    let table = rest.starts_with(b"xref");
    let from = if table {
        rest.windows(7).position(|w| w == b"trailer")? + 7
    } else {
        rest.windows(3).position(|w| w == b"obj")? + 3
    };
    let (_, dict) = parse_dict(&rest[..rest.len().min(from + DICT_WINDOW)], from, 0)?;
    Some((
        table,
        dict.into_iter()
            .map(|(k, e)| (k, DictKey { value: e.value, at: e.at.into_iter().map(|p| start + p).collect() }))
            .collect(),
    ))
}

/// Renames, in `bytes` itself, the `/XRefStm` of every `trailer` dictionary in the file to
/// `/XRefSt_` (same length, so no offset moves) for lopdf to load them: lopdf then never decodes a
/// hidden stream itself (strictly, unbounded); [`load_hidden`] reads them once [`unhide`] has put
/// the original bytes back. Returns the renamed positions, ascending; on an error nothing stays
/// renamed. Every
/// `trailer` keyword counts, whatever chain is followed; [`save`] refuses output that would carry
/// a renamed byte.
fn hide_xrefstm(bytes: &mut [u8]) -> Result<Vec<(usize, Vec<u8>)>, AnnotateError> {
    let mut renamed = Vec::new();
    for pos in xrefstm_keys(bytes)? {
        // The whole key, however spelled (`/XRefSt#6d` is `/XRefStm`), becomes `/XRefSt_` and
        // underscores to its length.
        let end = name(bytes, pos + 1).0;
        renamed.push((pos, bytes[pos..end].to_vec()));
        bytes[pos..pos + HIDDEN_KEY.len()].copy_from_slice(HIDDEN_KEY);
        bytes[pos + HIDDEN_KEY.len()..end].fill(b'_');
    }
    Ok(renamed)
}

/// Puts back the exact bytes [`hide_xrefstm`] renamed.
fn unhide(bytes: &mut [u8], renamed: &[(usize, Vec<u8>)]) {
    for (pos, original) in renamed {
        bytes[*pos..*pos + original.len()].copy_from_slice(original);
    }
}

/// A name's end and its decoded bytes, read as lopdf reads it from `i` (after the `/`): regular
/// characters, `#` and two hex digits for one byte; a `#` without them ends it.
fn name(b: &[u8], mut i: usize) -> (usize, Vec<u8>) {
    let mut out = Vec::new();
    while let Some(&c) = b.get(i) {
        if c == b'#' {
            let hex = b
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok())
                .filter(|h| h.bytes().all(|d| d.is_ascii_hexdigit()));
            let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) else { break };
            out.push(v);
            i += 3;
        } else if is_regular(c) {
            out.push(c);
            i += 1;
        } else {
            break;
        }
    }
    (i, out)
}

/// Where the `/XRefStm` keys [`hide_xrefstm`] renames are, ascending (read-only: nothing to undo
/// on an error).
fn xrefstm_keys(bytes: &[u8]) -> Result<Vec<usize>, AnnotateError> {
    let mut renamed = BTreeSet::new();
    // Every `trailer` dictionary, each read within DICT_WINDOW bytes; the scan goes on from the
    // furthest byte read, so no byte is read twice (a `trailer` inside an unclosed dictionary is
    // skipped with it; the chain below catches one lopdf would read).
    let mut from = 0;
    while let Some(found) = bytes[from..].windows(7).position(|w| w == b"trailer") {
        let at = from + found + 7;
        let window = &bytes[..bytes.len().min(at + DICT_WINDOW)];
        let mut reach = at;
        if let Some((end, dict)) = parse_dict_reach(window, at, 0, &mut reach) {
            if let Some(key) = dict.get(b"XRefStm".as_slice()) {
                renamed.extend(&key.at);
            }
            reach = reach.max(end);
        }
        from = reach.max(at);
    }
    // The chain lopdf reads, from where lopdf starts it: each section's dictionary must be read,
    // and its `/XRefStm` (a table's trailer, or a cross-reference stream's dictionary) is renamed.
    let head = bytes.windows(5).position(|w| w == b"%PDF-").unwrap_or(0);
    let buf = &bytes[head..];
    let mut at = xref_start(buf);
    let mut seen = HashSet::new();
    while let Some(offset) = at {
        if !seen.insert(offset) || seen.len() > 10_000 {
            return Err(UNSUPPORTED_XREF);
        }
        let (_, dict) = section_dict(buf, offset).ok_or(UNSUPPORTED_XREF)?;
        if let Some(key) = dict.get(b"XRefStm".as_slice()) {
            renamed.extend(key.at.iter().map(|p| head + p));
        }
        at = dict.get(b"Prev".as_slice()).and_then(|e| e.value).and_then(|v| usize::try_from(v).ok());
    }
    Ok(renamed.into_iter().collect())
}

/// How far after `trailer` (or a cross-reference stream's `obj`) its dictionary is looked for.
const DICT_WINDOW: usize = 64 * 1024;

/// A cross-reference form libreboox does not read.
const UNSUPPORTED_XREF: AnnotateError = AnnotateError("unsupported cross-reference form");

/// `doc` with every object whose bytes hold a position [`hide_xrefstm`] renamed (a `trailer`
/// look-alike inside an object, e.g. in a string) read again from the original `bytes`, and with
/// it every object stored in it when it is an object stream: nothing lopdf read while renamed
/// reaches the output. An object's bytes run from its offset to the next object's.
fn restore_renamed(bytes: &[u8], doc: Document, renamed: &[usize]) -> Result<Document, AnnotateError> {
    use lopdf::xref::XrefEntry;
    if renamed.is_empty() {
        return Ok(doc);
    }
    let head = bytes.windows(5).position(|w| w == b"%PDF-").unwrap_or(0);
    let buf = &bytes[head..];
    let mut by_offset: Vec<(u32, ObjectId)> = Vec::new();
    for (id, e) in &doc.reference_table.entries {
        if let XrefEntry::Normal { offset, generation } = e {
            by_offset.push((*offset, (*id, *generation)));
        }
    }
    by_offset.sort_unstable();
    let mut hit = BTreeSet::new();
    for p in renamed.iter().filter_map(|p| p.checked_sub(head)) {
        let p = u32::try_from(p).unwrap_or(u32::MAX);
        if let Some(i) = by_offset.partition_point(|(o, _)| *o <= p).checked_sub(1) {
            hit.insert(by_offset[i].1);
        }
    }
    let mut ids: BTreeSet<ObjectId> = hit.iter().copied().collect();
    for (id, e) in &doc.reference_table.entries {
        if let XrefEntry::Compressed { container, .. } = e
            && hit.iter().any(|h| h.0 == *container)
        {
            ids.insert((*id, 0));
        }
    }
    let mut reader = lopdf::Reader {
        buffer: buf,
        document: doc,
        encryption_state: None,
        raw_objects: BTreeMap::new(),
        password: None,
        strict: false,
    };
    for id in ids {
        if reader.document.objects.contains_key(&id) {
            let obj = reader.get_object(id, &mut HashSet::new()).map_err(|_| AnnotateError("unreadable PDF"))?;
            reader.document.objects.insert(id, obj);
        }
    }
    Ok(reader.document)
}

/// Where the newest cross-reference section starts, found as lopdf finds it: the last `%%EOF` in
/// the final 512 bytes (past byte 25), the last `startxref` in the 25 bytes before it, and the
/// number after it. `buf` starts at `%PDF-`.
fn xref_start(buf: &[u8]) -> Option<usize> {
    let seek = buf.len() - buf.len().min(512);
    let eof = seek + buf[seek..].windows(5).rposition(|w| w == b"%%EOF")?;
    if eof <= 25 {
        return None;
    }
    let sx = eof - 25 + buf[eof - 25..eof].windows(9).rposition(|w| w == b"startxref")?;
    let digits = skip_space(buf, sx + 9);
    let end = digits + buf[digits..].iter().take_while(|c| c.is_ascii_digit()).count();
    std::str::from_utf8(&buf[digits..end]).ok()?.parse().ok()
}

/// How often `pat` occurs in the file at `path`, read in pieces.
fn count_in_file(path: &Path, pat: &[u8]) -> std::io::Result<usize> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; 1 << 20];
    let (mut kept, mut count) = (0, 0);
    loop {
        let n = file.read(&mut buf[kept..])?;
        if n == 0 {
            return Ok(count);
        }
        let filled = kept + n;
        count += buf[..filled].windows(pat.len()).filter(|w| *w == pat).count();
        // Keep the last `pat.len() - 1` bytes: a match across pieces, never counted twice.
        kept = (pat.len() - 1).min(filled);
        buf.copy_within(filled - kept..filled, 0);
    }
}

/// What [`hide_xrefstm`] renames `/XRefStm` to, for lopdf only.
const HIDDEN_KEY: &[u8; 8] = b"/XRefSt_";

/// PDF whitespace and delimiters.
fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n' | b'\x0c' | 0)
}

fn is_regular(c: u8) -> bool {
    !is_space(c) && !matches!(c, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

/// Skips whitespace and comments.
fn skip_space(b: &[u8], mut i: usize) -> usize {
    while i < b.len() {
        if is_space(b[i]) {
            i += 1;
        } else if b[i] == b'%' {
            while b.get(i).is_some_and(|c| !matches!(c, b'\r' | b'\n')) {
                i += 1;
            }
        } else {
            break;
        }
    }
    i
}

/// The end of the run of regular characters at `i`.
fn regular_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && is_regular(b[i]) {
        i += 1;
    }
    i
}

/// The dictionary starting at `i` (after whitespace), read as PDF tokens: where it ends, and its
/// top-level entries whose value is a plain integer (not a reference). Strings, hex strings,
/// comments, arrays and nested dictionaries are skipped whole.
fn parse_dict(b: &[u8], i: usize, depth: usize) -> Option<(usize, DictInts)> {
    parse_dict_reach(b, i, depth, &mut 0)
}

/// [`parse_dict`], also noting in `reach` the furthest byte it looked at (the end of `b` when it
/// ran out of input).
fn parse_dict_reach(b: &[u8], i: usize, depth: usize, reach: &mut usize) -> Option<(usize, DictInts)> {
    let mut i = skip_space(b, i);
    *reach = (*reach).max(i);
    if depth > 32 || !b.get(i..)?.starts_with(b"<<") {
        return None;
    }
    i += 2;
    let mut out = HashMap::new();
    loop {
        i = skip_space(b, i);
        *reach = (*reach).max(i);
        if b.get(i..)?.starts_with(b">>") {
            return Some((i + 2, out));
        }
        if *b.get(i)? != b'/' {
            return None;
        }
        let (end, key) = name(b, i + 1);
        let (next, int) = parse_value(b, end, depth, reach)?;
        let entry: &mut DictKey = out.entry(key).or_default();
        entry.value = int;
        entry.at.push(i);
        i = next;
    }
}

/// One value at `i`: where it ends, and the number when it is a plain integer; `reach` as in
/// [`parse_dict_reach`].
fn parse_value(b: &[u8], i: usize, depth: usize, reach: &mut usize) -> Option<(usize, Option<i64>)> {
    let i = skip_space(b, i);
    *reach = (*reach).max(i);
    let Some(&c) = b.get(i) else {
        *reach = b.len();
        return None;
    };
    let found = match c {
        b'<' if b.get(i + 1) == Some(&b'<') => return parse_dict_reach(b, i, depth + 1, reach).map(|(e, _)| (e, None)),
        b'<' => b[i..].iter().position(|c| *c == b'>').map(|k| (i + k + 1, None)),
        b'(' => {
            let (mut j, mut nest) = (i, 0usize);
            loop {
                let Some(&d) = b.get(j) else { break None };
                match d {
                    b'\\' => j += 1,
                    b'(' => nest += 1,
                    b')' => {
                        nest -= 1;
                        if nest == 0 {
                            break Some((j + 1, None));
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
        }
        b'[' => {
            if depth > 32 {
                return None;
            }
            let mut j = i + 1;
            loop {
                j = skip_space(b, j);
                *reach = (*reach).max(j);
                match b.get(j) {
                    None => break None,
                    Some(b']') => break Some((j + 1, None)),
                    Some(_) => j = parse_value(b, j, depth + 1, reach)?.0,
                }
            }
        }
        b'/' => Some((name(b, i + 1).0, None)),
        _ if is_regular(c) => {
            let end = regular_end(b, i);
            *reach = (*reach).max(end);
            let word = std::str::from_utf8(&b[i..end]).ok()?;
            let Ok(n) = word.parse::<i64>() else {
                return Some((end, None)); // a real, true, false or null
            };
            // `<n> <g> R` is a reference, not an integer.
            let j = skip_space(b, end);
            let g_end = regular_end(b, j);
            *reach = (*reach).max(g_end);
            if g_end > j && b[j..g_end].iter().all(u8::is_ascii_digit) {
                let k = skip_space(b, g_end);
                *reach = (*reach).max(k);
                if b.get(k) == Some(&b'R') && b.get(k + 1).is_none_or(|c| !is_regular(*c)) {
                    return Some((k + 1, None));
                }
            }
            Some((end, Some(n)))
        }
        _ => return None,
    };
    // Not closed before the end of `b`: every byte was looked at.
    *reach = (*reach).max(found.map_or(b.len(), |(e, _)| e));
    found
}

/// A cross-reference stream's decoded bytes, at most `cap` of them, decoded here and never by lopdf
/// (whose decoders are unbounded). Only no filter or a single `/FlateDecode` is read; the inflate
/// is bounded (a stream that is not zlib is retried as raw deflate after its two header bytes,
/// bounded too, as lopdf would), then a TIFF (2) or PNG (10 to 15) predictor with one 8-bit colour
/// and `/Columns` equal to `row` is undone for the `rows` rows the entries need (bytes after them
/// are ignored). Anything else is refused.
fn xref_stream_content(stream: &Stream, cap: usize, row: usize, rows: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let filter = match stream.dict.get(b"Filter") {
        Err(_) => None,
        Ok(Object::Name(n)) => Some(n.as_slice()),
        Ok(Object::Array(a)) => match a.as_slice() {
            [Object::Name(n)] => Some(n.as_slice()),
            _ => return None,
        },
        Ok(_) => return None,
    };
    match filter {
        None => return (stream.content.len() <= cap).then(|| stream.content.clone()),
        Some(b"FlateDecode") => {}
        Some(_) => return None,
    }
    let input = stream.content.as_slice();
    let limit = u64::try_from(cap).ok()?.saturating_add(1);
    let mut data = Vec::new();
    if flate2::read::ZlibDecoder::new(input).take(limit).read_to_end(&mut data).is_err()
        && data.is_empty()
        && input.len() > 2
    {
        let _ = flate2::read::DeflateDecoder::new(&input[2..]).take(limit).read_to_end(&mut data);
    }
    if data.len() > cap {
        return None;
    }
    let parms = match stream.dict.get(b"DecodeParms") {
        Err(_) | Ok(Object::Null) => return Some(data),
        Ok(Object::Dictionary(d)) => d,
        Ok(Object::Array(a)) => match a.as_slice() {
            [Object::Dictionary(d)] => d,
            [Object::Null] => return Some(data),
            _ => return None,
        },
        Ok(_) => return None,
    };
    let int = |key: &[u8], default: i64| match parms.get(key) {
        Err(_) => Some(default),
        Ok(o) => o.as_i64().ok(),
    };
    if int(b"Colors", 1)? != 1 || int(b"BitsPerComponent", 8)? != 8 {
        return None;
    }
    let predictor = int(b"Predictor", 1)?;
    if predictor != 1 && usize::try_from(int(b"Columns", 1)?).ok()? != row {
        return None;
    }
    match predictor {
        1 => Some(data),
        2 => {
            for r in data.chunks_exact_mut(row.max(1)).take(rows) {
                for i in 1..r.len() {
                    r[i] = r[i].wrapping_add(r[i - 1]);
                }
            }
            Some(data)
        }
        10..=15 => png_unpredict(&data, row, rows),
        _ => None,
    }
}

/// The first `rows` PNG-predicted rows of `row` bytes (each led by its filter type, one byte per
/// pixel) decoded; bytes after them are ignored.
fn png_unpredict(data: &[u8], row: usize, rows: usize) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(data.len());
    let mut prev = vec![0u8; row];
    for chunk in data.chunks_exact(row + 1).take(rows) {
        let (kind, line) = chunk.split_first()?;
        let mut cur = vec![0u8; row];
        for i in 0..row {
            let (x, up) = (line[i], prev[i]);
            let left = if i == 0 { 0 } else { cur[i - 1] };
            let corner = if i == 0 { 0 } else { prev[i - 1] };
            cur[i] = x.wrapping_add(match kind {
                0 => 0,
                1 => left,
                2 => up,
                3 => u8::try_from((u16::from(left) + u16::from(up)) / 2).ok()?,
                4 => {
                    let p = i16::from(left) + i16::from(up) - i16::from(corner);
                    let (pa, pb, pc) =
                        ((p - i16::from(left)).abs(), (p - i16::from(up)).abs(), (p - i16::from(corner)).abs());
                    if pa <= pb && pa <= pc {
                        left
                    } else if pb <= pc {
                        up
                    } else {
                        corner
                    }
                }
                _ => return None,
            });
        }
        out.extend_from_slice(&cur);
        prev = cur;
    }
    Some(out)
}

/// The entries of the cross-reference stream object at `at`.
fn xref_stream_entries(buf: &[u8], at: usize) -> Option<Vec<(u32, lopdf::xref::XrefEntry)>> {
    use lopdf::xref::XrefEntry;
    // "<n> <g> obj": the object's number and generation.
    let near = buf.get(at..)?;
    let near = &near[..near.len().min(64)];
    let head = std::str::from_utf8(&near[..near.windows(3).position(|w| w == b"obj")?]).ok()?;
    let mut words = head.split_whitespace();
    let (n, g): (u32, u16) = (words.next()?.parse().ok()?, words.next()?.parse().ok()?);
    let mut doc = Document::new();
    doc.reference_table.insert(n, XrefEntry::Normal { offset: u32::try_from(at).ok()?, generation: g });
    let reader = lopdf::Reader {
        buffer: buf,
        document: doc,
        encryption_state: None,
        raw_objects: BTreeMap::new(),
        password: None,
        strict: false,
    };
    let obj = reader.get_object((n, g), &mut HashSet::new()).ok()?;
    let stream = obj.as_stream().ok()?;
    if stream.dict.get(b"Type").and_then(Object::as_name).ok() != Some(b"XRef".as_slice()) {
        return None;
    }
    let ints = |key: &[u8]| -> Option<Vec<i64>> {
        stream.dict.get(key).ok()?.as_array().ok()?.iter().map(|o| o.as_i64().ok()).collect()
    };
    let w: Vec<usize> = ints(b"W")?.into_iter().map(|v| usize::try_from(v).ok()).collect::<Option<_>>()?;
    if w.len() != 3 || w.iter().any(|v| *v > 8) {
        return None;
    }
    let size = stream.dict.get(b"Size").and_then(Object::as_i64).ok()?;
    let index = ints(b"Index").unwrap_or_else(|| vec![0, size]);
    // No more objects than a PDF may have, and no more bytes than those entries need (one more per
    // row for a PNG predictor) plus `XREF_SLACK` for padding: checked before and while inflating.
    // Bytes after the entries are ignored; too few refuse the stream.
    let (mut count, mut highest) = (0i64, 0i64);
    for pair in index.chunks(2) {
        let [start, n] = pair else { return None };
        if *start < 0 || *n < 0 {
            return None;
        }
        count = count.checked_add(*n)?;
        highest = highest.max(start.checked_add(*n)?.saturating_sub(1));
    }
    if count > i64::from(OBJECT_MAX) || highest > i64::from(OBJECT_MAX) {
        return None;
    }
    let row = w.iter().sum::<usize>();
    let cap = usize::try_from(count).ok()?.checked_mul(row + 1)?.checked_add(XREF_SLACK)?;
    let content = xref_stream_content(stream, cap, row, usize::try_from(count).ok()?)?;
    let field = |b: &[u8]| b.iter().fold(0u64, |v, c| v << 8 | u64::from(*c));
    let mut rows = content.chunks_exact(row.max(1));
    let mut out = Vec::new();
    for pair in index.chunks(2) {
        let [start, count] = pair else { return None };
        for k in 0..*count {
            let r = rows.next()?;
            let (a, rest) = r.split_at(w[0]);
            let (b, c) = rest.split_at(w[1]);
            let kind = if w[0] == 0 { 1 } else { field(a) };
            let id = u32::try_from(start + k).ok()?;
            let entry = match kind {
                1 => XrefEntry::Normal {
                    offset: u32::try_from(field(b)).ok()?,
                    generation: u16::try_from(field(c)).ok()?,
                },
                2 => XrefEntry::Compressed {
                    container: u32::try_from(field(b)).ok()?,
                    index: u16::try_from(field(c)).ok()?,
                },
                _ => continue,
            };
            out.push((id, entry));
        }
    }
    Some(out)
}

/// Writes `update` after the original's `bytes` as an incremental update, or (header not at the
/// first byte) the whole document with the update merged in.
fn save(
    bytes: Vec<u8>,
    mut doc: Document,
    mut update: Document,
    xrefstm: Option<i64>,
    out: &Path,
) -> std::io::Result<()> {
    let mut file = std::io::BufWriter::new(std::fs::File::create(out)?);
    if !bytes.starts_with(b"%PDF-") {
        doc.max_id = update.max_id;
        doc.objects.append(&mut update.objects);
        // Written whole, every object in one new table: the old stream offset means nothing.
        doc.trailer.remove(b"XRefStm");
        doc.trailer.remove(&HIDDEN_KEY[1..]);
        doc.save_to(&mut file).map_err(std::io::Error::other)?;
        return file.flush();
    }
    // A fresh trailer: the document's catalog, info and file id, and the previous section.
    let mut trailer = Dictionary::new();
    for key in [b"Root".as_slice(), b"Info", b"ID"] {
        if let Ok(v) = doc.trailer.get(key) {
            trailer.set(key, v.clone());
        }
    }
    // The newest `/XRefStm` of a hybrid file is repeated, so readers (libreboox included) still
    // find the objects only it lists.
    if let Some(x) = xrefstm {
        trailer.set("XRefStm", x);
    }
    trailer.set("Prev", Object::Integer(i64::try_from(doc.xref_start).map_err(std::io::Error::other)?));
    update.trailer = trailer;
    let mut inc = IncrementalDocument::create_from(bytes, doc);
    inc.new_document = update;
    inc.save_to(&mut file).map_err(std::io::Error::other)?;
    file.flush()
}

/// Draws `strokes` onto the PDF at `original` in the child `libreboox annotate` (limited like
/// `libreboox extract`, run by the book-text [`Runner`]); the result is a new file in `blobs/tmp/`
/// (see [`oss::tmp_path`]) the caller moves or removes. The child's output counts only when it
/// exits 0; any failure is [`FAILED`], and leaves no file behind.
pub async fn annotate(st: &AppState, original: &Path, strokes: &[Stroke]) -> Result<(PathBuf, AnnotateReport), Error> {
    let json = serde_json::to_vec(strokes).map_err(OcError::internal)?;
    let strokes_path = oss::tmp_path(st);
    let out = oss::tmp_path(st);
    let result = match tokio::fs::write(&strokes_path, json).await {
        Ok(()) => child(&st.ai.books().extract, original, &strokes_path, &out).await,
        Err(_) => None,
    };
    let _ = tokio::fs::remove_file(&strokes_path).await;
    match result {
        Some(report) => Ok((out, report)),
        None => {
            let _ = tokio::fs::remove_file(&out).await;
            Err(OcError::Unprocessable(FAILED.into()).into())
        }
    }
}

async fn child(runner: &Runner, original: &Path, strokes: &Path, out: &Path) -> Option<AnnotateReport> {
    let exe = match &runner.exe {
        Some(e) => e.clone(),
        None => std::env::current_exe().ok()?,
    };
    let mut child = tokio::process::Command::new(exe)
        .arg("annotate")
        .arg(original)
        .arg(strokes)
        .arg(out)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let run = async {
        let mut buf = Vec::new();
        (&mut stdout).take(REPORT_MAX).read_to_end(&mut buf).await?;
        Ok::<_, std::io::Error>((buf, child.wait().await?))
    };
    let done = tokio::time::timeout(runner.limit, run).await;
    if let Ok(Ok((buf, status))) = &done
        && status.success()
    {
        return serde_json::from_slice(buf).ok();
    }
    // Timed out, or its output could not be read: killed and reaped before the caller removes `out`,
    // so the child cannot write it afterwards.
    let _ = child.kill().await;
    None
}

/// The `annotate` child's address space for an input of `size` bytes: [`extract::CHILD_MEMORY`]
/// (1 GiB) plus twice the input (the bytes held, and lopdf's copy of its streams).
fn child_memory(size: u64) -> u64 {
    extract::CHILD_MEMORY.saturating_add(size.saturating_mul(2))
}

/// The hidden `libreboox annotate <input> <strokes.json> <out>` subcommand: limits itself as
/// `libreboox extract` does but to [`child_memory`] of address space, draws the strokes and prints the [`AnnotateReport`] as JSON. Exit 0
/// on success, 2 on any failure (`out` removed). No logger is installed and nothing else is written.
pub fn run_child(input: &Path, strokes: &Path, out: &Path) -> ExitCode {
    // The input is held whole and lopdf copies its streams: the limit grows with the input's size,
    // taken from the open file before the limit is set; no more than that size of the same file
    // is read.
    let Ok((file, size)) = std::fs::File::open(input).and_then(|f| f.metadata().map(|m| (f, m.len()))) else {
        return ExitCode::from(EXIT_FAILED);
    };
    if !extract::limit_child_to(child_memory(size)) {
        return ExitCode::from(EXIT_FAILED);
    }
    let work = move || -> Option<AnnotateReport> {
        let strokes: Vec<Stroke> = serde_json::from_slice(&std::fs::read(strokes).ok()?).ok()?;
        // The parser may panic on a broken file; a panic is a failure.
        let input = std::io::Read::take(file, size);
        std::panic::catch_unwind(move || annotate_file(input, &strokes, out)).ok()?.ok()
    };
    let printed = work().and_then(|report| {
        let json = serde_json::to_vec(&report).ok()?;
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&json).and_then(|()| stdout.flush()).ok()
    });
    match printed {
        Some(()) => ExitCode::SUCCESS,
        None => {
            let _ = std::fs::remove_file(out);
            ExitCode::from(EXIT_FAILED)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::float_cmp)]
mod tests {
    use lopdf::{Document, Object, ObjectId, Stream, dictionary};

    use super::*;
    use crate::library::ink::TinyPoint;

    /// The synthetic book: 3 pages under a media box of 600 x 800. Page 2 has the crop box
    /// [50 100 550 700]; pages 1 and 3 share one resources dictionary.
    struct Book {
        dir: tempfile::TempDir,
        pages: Vec<ObjectId>,
        shared_res: ObjectId,
    }

    impl Book {
        fn path(&self) -> PathBuf {
            self.dir.path().join("in.pdf")
        }
        fn out(&self) -> PathBuf {
            self.dir.path().join("out.pdf")
        }
        fn key(&self, page: usize) -> String {
            let (o, g) = self.pages[page - 1];
            page_key(&format!("pdf-{o}-{g}"))
        }
    }

    fn book() -> Book {
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let shared_res = doc.add_object(dictionary! { "Font" => dictionary! { "F1" => font } });
        let own_res = doc.add_object(dictionary! { "Font" => dictionary! { "F1" => font } });
        let mut pages = Vec::new();
        for n in 1..=3 {
            let content = doc.add_object(Stream::new(
                dictionary! {},
                format!("BT /F1 12 Tf 72 720 Td (Page {n}) Tj ET").into_bytes(),
            ));
            let mut page = dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "Contents" => content,
                "Resources" => if n == 2 { own_res } else { shared_res },
            };
            if n == 2 {
                page.set("CropBox", vec![50.into(), 100.into(), 550.into(), 700.into()]);
            }
            pages.push(doc.add_object(page));
        }
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => pages.iter().map(|p| Object::Reference(*p)).collect::<Vec<_>>(),
                "Count" => 3,
                "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
            }),
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog);
        let dir = tempfile::tempdir().unwrap();
        doc.save(dir.path().join("in.pdf")).unwrap();
        Book { dir, pages, shared_res }
    }

    fn stroke(id: &str, page_key: &str, shape_type: i32, points: &[(f32, f32, f32)]) -> Stroke {
        Stroke {
            id: id.into(),
            page_key: page_key.into(),
            color_argb: 0x80FF_0000_u32 as i32,
            thickness: 3.0,
            shape_type,
            points: points.iter().map(|&(x, y, pressure)| TinyPoint { x, y, pressure }).collect(),
        }
    }

    fn annots(doc: &Document, page: ObjectId) -> Vec<Dictionary> {
        let d = doc.get_dictionary(page).unwrap();
        let Ok(a) = d.get(b"Annots") else { return Vec::new() };
        let (_, a) = doc.dereference(a).unwrap();
        a.as_array().unwrap().iter().map(|o| doc.dereference(o).unwrap().1.as_dict().unwrap().clone()).collect()
    }

    fn nums(o: &Object) -> Vec<f32> {
        o.as_array().unwrap().iter().map(|n| n.as_float().unwrap()).collect()
    }

    fn ap(doc: &Document, annot: &Dictionary) -> Stream {
        let n = annot.get(b"AP").unwrap().as_dict().unwrap().get(b"N").unwrap();
        doc.dereference(n).unwrap().1.as_stream().unwrap().clone()
    }

    use lopdf::Dictionary;

    /// Java's `String.hashCode` over UTF-16 code units, written out here independently.
    fn java_hash(s: &str) -> i32 {
        s.encode_utf16().fold(0i32, |h, u| h.wrapping_mul(31).wrapping_add(i32::from(u)))
    }

    #[test]
    fn java_hashcode_page_key() {
        for (r, want) in [("pdf-4-0", "-1915999907"), ("pdf-12-0", "652196564"), ("pdf-invalid-0", "1183143264")] {
            assert_eq!(page_key(r), want, "{r}");
            assert_eq!(page_key(r), java_hash(&format!("{{\"pageReferenceId\":\"{r}\"}}")).to_string());
        }
    }

    #[test]
    fn ink_annotation_fields() {
        let b = book();
        let k = b.key(1);
        let s = [
            stroke("s1", &k, 2, &[(10.0, 20.0, 1000.0), (30.0, 40.0, 3000.0), (50.0, 45.0, 3000.0)]),
            stroke("s2", &k, 3, &[(100.0, 100.0, 2000.0)]),
        ];
        let r = annotate_pdf(&b.path(), &s, &b.out()).unwrap();
        assert_eq!(r, AnnotateReport { pages: 1, strokes: 2, unplaced: 0 });
        let doc = Document::load(b.out()).unwrap();
        let a = annots(&doc, b.pages[0]);
        assert_eq!(a.len(), 2);
        for (annot, want) in a.iter().zip(["s1", "s2"]) {
            assert_eq!(annot.get(b"Type").unwrap().as_name().unwrap(), b"Annot");
            assert_eq!(annot.get(b"Subtype").unwrap().as_name().unwrap(), b"Ink");
            assert_eq!(annot.get(b"NM").unwrap().as_str().unwrap(), format!("libreboox:{want}").as_bytes());
            assert_eq!(nums(annot.get(b"C").unwrap()), [1.0, 0.0, 0.0]);
            assert!((annot.get(b"CA").unwrap().as_float().unwrap() - 128.0 / 255.0).abs() < 0.01);
            assert_eq!(annot.get(b"F").unwrap().as_i64().unwrap(), 4);
            let bs = annot.get(b"BS").unwrap().as_dict().unwrap();
            assert_eq!(bs.get(b"W").unwrap().as_float().unwrap(), 3.0);
            let rect = nums(annot.get(b"Rect").unwrap());
            assert!(rect[0] >= 0.0 && rect[1] >= 0.0 && rect[2] <= 600.0 && rect[3] <= 800.0, "{rect:?}");
            assert!(rect[0] <= rect[2] && rect[1] <= rect[3]);
            let ink = annot.get(b"InkList").unwrap().as_array().unwrap();
            assert_eq!(ink.len(), 1);
            let form = ap(&doc, annot);
            assert_eq!(form.dict.get(b"Subtype").unwrap().as_name().unwrap(), b"Form");
            assert_eq!(nums(form.dict.get(b"BBox").unwrap()), rect);
            let body = String::from_utf8(form.content.clone()).unwrap();
            assert!(body.starts_with("1 J 1 j\n"), "{body}");
            assert!(body.contains(" RG\n") && body.contains(" S\n"), "{body}");
        }
        // s1 on a page with no crop box: (10, 20) is (10, 780) in PDF space, padded by 3.
        assert_eq!(
            nums(a[0].get(b"InkList").unwrap().as_array().unwrap().first().unwrap()),
            [10.0, 780.0, 30.0, 760.0, 50.0, 755.0]
        );
        assert_eq!(nums(a[0].get(b"Rect").unwrap()), [7.0, 752.0, 53.0, 783.0]);
        // A pressure change splits the polyline: two widths, two strokes.
        let body = String::from_utf8(ap(&doc, &a[0]).content).unwrap();
        assert_eq!(body.matches(" w ").count(), 2, "{body}");
        assert_eq!(body.matches(" S\n").count(), 2, "{body}");
        // One point is a dot: m and l at the same place.
        let body = String::from_utf8(ap(&doc, &a[1]).content).unwrap();
        assert!(body.contains("100 700 m 100 700 l S"), "{body}");
    }

    #[test]
    fn offset_cropbox_mapping() {
        let b = book();
        let s = [stroke("c", &b.key(2), 2, &[(0.0, 0.0, 2000.0), (10.0, 20.0, 2000.0)])];
        annotate_pdf(&b.path(), &s, &b.out()).unwrap();
        let doc = Document::load(b.out()).unwrap();
        let a = annots(&doc, b.pages[1]);
        assert_eq!(
            nums(a[0].get(b"InkList").unwrap().as_array().unwrap().first().unwrap()),
            [50.0, 700.0, 60.0, 680.0]
        );
        let rect = nums(a[0].get(b"Rect").unwrap());
        // Padded by 3 but kept inside the crop box.
        assert_eq!(rect, [50.0, 677.0, 63.0, 700.0]);
    }

    #[test]
    fn marker_has_darken_blend() {
        let b = book();
        let k = b.key(1);
        let s = [
            stroke("m", &k, 15, &[(10.0, 10.0, 2000.0), (90.0, 10.0, 2000.0)]),
            stroke("p", &k, 2, &[(10.0, 50.0, 2000.0)]),
        ];
        annotate_pdf(&b.path(), &s, &b.out()).unwrap();
        let doc = Document::load(b.out()).unwrap();
        let a = annots(&doc, b.pages[0]);
        let darken = |annot: &Dictionary| {
            let form = ap(&doc, annot);
            let Ok(res) = form.dict.get(b"Resources") else { return false };
            let gs = doc.dereference(res).unwrap().1.as_dict().unwrap().get(b"ExtGState").unwrap();
            let gs = doc.dereference(gs).unwrap().1.as_dict().unwrap();
            let body = String::from_utf8(form.content).unwrap();
            gs.iter().any(|(name, g)| {
                let g = doc.dereference(g).unwrap().1.as_dict().unwrap();
                g.get(b"BM").and_then(Object::as_name).ok() == Some(b"Darken".as_slice())
                    && body.contains(&format!("/{} gs", String::from_utf8_lossy(name)))
            })
        };
        assert!(darken(&a[0]));
        assert!(!darken(&a[1]));
    }

    #[test]
    fn other_pages_untouched() {
        let b = book();
        let s = [stroke("x", &b.key(2), 2, &[(5.0, 5.0, 2000.0), (25.0, 25.0, 2000.0)])];
        annotate_pdf(&b.path(), &s, &b.out()).unwrap();
        let before = Document::load(b.path()).unwrap();
        let after = Document::load(b.out()).unwrap();
        for (i, p) in b.pages.iter().enumerate() {
            assert_eq!(after.get_page_content(*p).unwrap(), before.get_page_content(*p).unwrap(), "page {}", i + 1);
            let res = |d: &Document| d.get_dictionary(*p).unwrap().get(b"Resources").unwrap().clone();
            assert_eq!(res(&after), res(&before));
        }
        assert_eq!(after.get_object(b.shared_res).unwrap(), before.get_object(b.shared_res).unwrap());
        assert_eq!(after.get_dictionary(b.pages[0]).unwrap(), before.get_dictionary(b.pages[0]).unwrap());
        assert_eq!(after.get_dictionary(b.pages[2]).unwrap(), before.get_dictionary(b.pages[2]).unwrap());
        assert_eq!(annots(&after, b.pages[1]).len(), 1);
    }

    #[test]
    fn unplaced_counted() {
        let b = book();
        let s = [stroke("a", "123", 2, &[(1.0, 1.0, 1.0)]), stroke("b", &b.key(3), 2, &[(1.0, 1.0, 1.0)])];
        let r = annotate_pdf(&b.path(), &s, &b.out()).unwrap();
        assert_eq!(r, AnnotateReport { pages: 1, strokes: 1, unplaced: 1 });
        // The fallback name `pdf-invalid-<index>` places a stroke too.
        let s = [stroke("c", &page_key("pdf-invalid-1"), 2, &[(1.0, 1.0, 1.0)])];
        let r = annotate_pdf(&b.path(), &s, &b.out()).unwrap();
        assert_eq!(r, AnnotateReport { pages: 1, strokes: 1, unplaced: 0 });
        let doc = Document::load(b.out()).unwrap();
        assert_eq!(annots(&doc, b.pages[1]).len(), 1);
    }

    #[test]
    fn no_strokes_is_identity_content() {
        let b = book();
        let r = annotate_pdf(&b.path(), &[], &b.out()).unwrap();
        assert_eq!(r, AnnotateReport::default());
        assert_eq!(std::fs::read(b.out()).unwrap(), std::fs::read(b.path()).unwrap());
    }

    #[test]
    fn garbage_is_an_error() {
        let b = book();
        std::fs::write(b.path(), b"%PDF-1.7\nnot really a pdf").unwrap();
        assert!(annotate_pdf(&b.path(), &[], &b.out()).is_err());
        assert!(!b.out().exists());
    }

    /// A one-page document in memory (a saved `90.0` would read back as an integer).
    fn rotated(rotate: Object) -> (Document, ObjectId) {
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages_id, "Rotate" => rotate,
            "CropBox" => vec![50.into(), 100.into(), 550.into(), 700.into()],
        });
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1,
                "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
            }),
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog);
        (doc, page)
    }

    #[test]
    fn geometry_map_per_rotation() {
        let g = |rotate| Geometry { llx: 50.0, lly: 100.0, urx: 550.0, ury: 700.0, rotate };
        let p = |x, y| TinyPoint { x, y, pressure: 0.0 };
        for (rotate, origin, point) in [
            (0, (50.0, 700.0), (60.0, 680.0)),
            (90, (50.0, 100.0), (70.0, 110.0)),
            (180, (550.0, 100.0), (540.0, 120.0)),
            (270, (550.0, 700.0), (530.0, 690.0)),
        ] {
            assert_eq!(g(rotate).map(p(0.0, 0.0)), origin, "rotate {rotate}");
            assert_eq!(g(rotate).map(p(10.0, 20.0)), point, "rotate {rotate}");
        }
    }

    #[test]
    fn rotate_read_as_integer_or_real() {
        for (rotate, want) in [(Object::Integer(90), 90), (Object::Real(90.0), 90), (Object::Real(-90.0), 270)] {
            let (doc, page) = rotated(rotate);
            let g = geometry(&doc, page).unwrap();
            assert_eq!(g.rotate, want);
            assert_eq!((g.llx, g.lly, g.urx, g.ury), (50.0, 100.0, 550.0, 700.0));
        }
    }

    /// The original's bytes are a prefix of the result, the update holds little more than the
    /// annotations, and a reader sees them.
    #[test]
    fn incremental_update_keeps_original_bytes() {
        let b = book();
        // A classic cross-reference table (lopdf writes a stream by default).
        let mut doc = Document::load(b.path()).unwrap();
        doc.reference_table.cross_reference_type = lopdf::xref::XrefType::CrossReferenceTable;
        doc.save(b.path()).unwrap();
        let s = [stroke("i1", &b.key(1), 2, &[(10.0, 20.0, 2000.0), (30.0, 40.0, 2000.0)])];
        let r = annotate_pdf(&b.path(), &s, &b.out()).unwrap();
        assert_eq!(r.strokes, 1);
        let (before, after) = (std::fs::read(b.path()).unwrap(), std::fs::read(b.out()).unwrap());
        assert!(after.starts_with(&before), "the original is a byte-identical prefix");
        let grown = after.len() - before.len();
        assert!(grown < 2048, "grew by {grown} bytes");
        let doc = Document::load(b.out()).unwrap();
        assert_eq!(annots(&doc, b.pages[0]).len(), 1);
        assert_eq!(doc.get_pages().len(), 3);
        let tail = String::from_utf8_lossy(&after[before.len()..]).into_owned();
        assert!(tail.contains("/Prev") && tail.contains("\nxref\n") && tail.contains("trailer"), "{tail}");
    }

    /// A PDF whose objects (pages included) sit in object streams, with a cross-reference stream.
    #[test]
    fn incremental_update_of_xref_stream_pdf() {
        let b = book();
        let mut doc = Document::load(b.path()).unwrap();
        let mut packed = Vec::new();
        let opts = lopdf::SaveOptions::builder().use_object_streams(true).use_xref_streams(true).build();
        doc.save_with_options(&mut packed, opts).unwrap();
        assert!(String::from_utf8_lossy(&packed).contains("/ObjStm"), "pages packed in an object stream");
        std::fs::write(b.path(), &packed).unwrap();
        let s = [
            stroke("x1", &b.key(2), 2, &[(5.0, 5.0, 2000.0), (25.0, 25.0, 2000.0)]),
            stroke("x2", &b.key(3), 15, &[(5.0, 5.0, 2000.0), (25.0, 25.0, 2000.0)]),
        ];
        let r = annotate_pdf(&b.path(), &s, &b.out()).unwrap();
        assert_eq!(r, AnnotateReport { pages: 2, strokes: 2, unplaced: 0 });
        let after = std::fs::read(b.out()).unwrap();
        assert!(after.starts_with(&packed));
        assert!(after.len() - packed.len() < 4096, "grew by {}", after.len() - packed.len());
        assert!(String::from_utf8_lossy(&after[packed.len()..]).contains("/XRef"), "an xref stream follows one");
        let before = Document::load_mem(&packed).unwrap();
        let doc = Document::load_mem(&after).unwrap();
        assert!(annots(&doc, b.pages[0]).is_empty());
        assert_eq!(annots(&doc, b.pages[1]).len(), 1);
        assert_eq!(annots(&doc, b.pages[2]).len(), 1);
        for p in &b.pages {
            assert_eq!(doc.get_page_content(*p).unwrap(), before.get_page_content(*p).unwrap());
        }
    }

    /// Bytes before the `%PDF-` header: the file is rewritten whole, and still read.
    #[test]
    fn leading_bytes_rewritten_whole() {
        let b = book();
        let mut bytes = b"junk before the header\n".to_vec();
        bytes.extend(std::fs::read(b.path()).unwrap());
        std::fs::write(b.path(), &bytes).unwrap();
        let s = [stroke("j1", &b.key(1), 2, &[(1.0, 1.0, 1.0)])];
        assert_eq!(annotate_pdf(&b.path(), &s, &b.out()).unwrap().strokes, 1);
        let after = std::fs::read(b.out()).unwrap();
        assert!(after.starts_with(b"%PDF-"));
        assert_eq!(annots(&Document::load_mem(&after).unwrap(), b.pages[0]).len(), 1);
    }

    /// The page of an original that already carries a libreboox annotation (a file libreboox once
    /// wrote, added again as a book): the old annotation stays; drawing the same strokes again
    /// does not duplicate the new ones.
    #[test]
    fn earlier_libreboox_annotation_in_original_kept() {
        let b = book();
        let k = b.key(1);
        annotate_pdf(&b.path(), &[stroke("old", &k, 2, &[(1.0, 1.0, 1.0)])], &b.out()).unwrap();
        std::fs::rename(b.out(), b.path()).unwrap();
        let s = [stroke("new", &k, 2, &[(5.0, 5.0, 1.0)])];
        annotate_pdf(&b.path(), &s, &b.out()).unwrap();
        let again = b.dir.path().join("again.pdf");
        annotate_pdf(&b.out(), &s, &again).unwrap();
        for f in [b.out(), again] {
            let doc = Document::load(&f).unwrap();
            let names: Vec<Vec<u8>> =
                annots(&doc, b.pages[0]).iter().map(|a| a.get(b"NM").unwrap().as_str().unwrap().to_vec()).collect();
            assert_eq!(names, [b"libreboox:old".to_vec(), b"libreboox:new".to_vec()], "{f:?}");
        }
    }

    /// A trailer `/Size` past PDF's object number limit (8 388 607), whether it would wrap the
    /// numbering or only pass the limit: refused, nothing written.
    #[test]
    fn oversized_trailer_size_refused() {
        for size in ["4294967296", "50000000"] {
            let b = book();
            let mut doc = Document::load(b.path()).unwrap();
            doc.reference_table.cross_reference_type = lopdf::xref::XrefType::CrossReferenceTable;
            let mut bytes = Vec::new();
            doc.save_to(&mut bytes).unwrap();
            let at = bytes.windows(6).rposition(|w| w == b"/Size ").unwrap() + 6;
            let end = at + bytes[at..].iter().position(|c| !c.is_ascii_digit()).unwrap();
            bytes.splice(at..end, size.bytes());
            std::fs::write(b.path(), &bytes).unwrap();
            let s = [stroke("z1", &b.key(1), 2, &[(1.0, 1.0, 1.0)])];
            assert!(annotate_pdf(&b.path(), &s, &b.out()).is_err(), "/Size {size}");
            assert!(!b.out().exists(), "/Size {size}");
        }
    }

    /// A trailer whose `/Size` is larger than the objects lopdf found: new objects are numbered
    /// after it, and the update's `/Size` is at least the original's.
    #[test]
    fn update_numbers_after_original_size() {
        let b = book();
        let mut doc = Document::load(b.path()).unwrap();
        doc.reference_table.cross_reference_type = lopdf::xref::XrefType::CrossReferenceTable;
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        let at = bytes.windows(6).rposition(|w| w == b"/Size ").unwrap() + 6;
        let end = at + bytes[at..].iter().position(|c| !c.is_ascii_digit()).unwrap();
        assert_eq!(end - at, 2, "a two-digit size");
        bytes[at..end].copy_from_slice(b"90");
        std::fs::write(b.path(), &bytes).unwrap();
        let s = [stroke("n1", &b.key(1), 2, &[(1.0, 1.0, 1.0)])];
        annotate_pdf(&b.path(), &s, &b.out()).unwrap();
        let after = Document::load(b.out()).unwrap();
        let a = after.get_dictionary(b.pages[0]).unwrap().get(b"Annots").unwrap().as_array().unwrap();
        assert!(a[0].as_reference().unwrap().0 >= 90, "{a:?}");
        let tail = String::from_utf8_lossy(&std::fs::read(b.out()).unwrap()[bytes.len()..]).into_owned();
        let size: u32 =
            tail.rsplit("/Size ").next().unwrap().split(|c: char| !c.is_ascii_digit()).next().unwrap().parse().unwrap();
        assert!(size > 90, "{tail}");
    }

    /// A hybrid file whose `/XRefStm` points at no cross-reference stream: refused, never written
    /// with colliding object numbers or lost objects.
    #[test]
    fn hybrid_unreadable_xrefstm_refused() {
        let b = book();
        let mut doc = Document::load(b.path()).unwrap();
        doc.reference_table.cross_reference_type = lopdf::xref::XrefType::CrossReferenceTable;
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        let at = bytes.windows(10).rposition(|w| w == b"trailer\n<<").unwrap() + 10;
        bytes.splice(at..at, b"/XRefStm 0".iter().copied());
        std::fs::write(b.path(), &bytes).unwrap();
        assert!(Document::load(b.path()).unwrap().trailer.has(b"XRefStm"), "the test file is hybrid");
        let s = [stroke("h1", &b.key(1), 2, &[(1.0, 1.0, 1.0)])];
        assert!(annotate_pdf(&b.path(), &s, &b.out()).is_err());
        assert!(!b.out().exists());
    }

    /// A hybrid-reference file (classic table plus `/XRefStm`, no `/Prev`) whose second page and
    /// its object stream are listed only in the hidden cross-reference stream.
    fn hybrid() -> Vec<u8> {
        hybrid_with(Xs::Plain)
    }

    /// The hidden cross-reference stream of [`hybrid_with`].
    #[derive(PartialEq)]
    enum Xs {
        Plain,
        /// Flate-compressed, with 100 free entries more.
        Deflate,
        /// Three entries declared, but it inflates to 200 000 bytes more.
        Bomb,
        /// One free entry more, numbered past the highest object number a PDF may have.
        HugeIndex,
        /// 1 000 bytes of trailing padding after the entries, plain or Flate-compressed.
        Padded(bool),
        /// Not a zlib stream: two bad header bytes, then raw deflate of 1 MiB.
        RawBomb,
        /// Flate inside ASCII85: a filter chain.
        Chain,
        /// Flate with a predictor: `(predictor, colors, padded)`, padded with 1 000 bytes of 0xA5
        /// after the predicted rows.
        Predicted(i64, i64, bool),
    }

    /// [`hybrid`] with another hidden cross-reference stream.
    fn hybrid_with(mode: Xs) -> Vec<u8> {
        let mut o = b"%PDF-1.5\n%\xe2\xe3\xcf\xd3\n".to_vec();
        let mut at = std::collections::BTreeMap::new();
        let obj = |o: &mut Vec<u8>, at: &mut BTreeMap<u32, usize>, n: u32, body: &[u8]| {
            at.insert(n, o.len());
            o.extend_from_slice(format!("{n} 0 obj\n").as_bytes());
            o.extend_from_slice(body);
            o.extend_from_slice(b"\nendobj\n");
        };
        obj(&mut o, &mut at, 1, b"<</Type/Catalog/Pages 2 0 R>>");
        obj(&mut o, &mut at, 2, b"<</Type/Pages/Kids[3 0 R 4 0 R]/Count 2/MediaBox[0 0 600 800]>>");
        obj(&mut o, &mut at, 3, b"<</Type/Page/Parent 2 0 R/Resources<<>>>>");
        let page = b"<</Type/Page/Parent 2 0 R/Resources<<>>>>";
        let header = b"4 0 ";
        let mut objstm =
            format!("<</Type/ObjStm/N 1/First {}/Length {}>>stream\n", header.len(), header.len() + page.len())
                .into_bytes();
        objstm.extend_from_slice(header);
        objstm.extend_from_slice(page);
        objstm.extend_from_slice(b"\nendstream");
        obj(&mut o, &mut at, 5, &objstm);
        // Entries [1 4 2]: object 4 in object stream 5 at index 0; objects 5 and 6 at their offsets.
        let mut entries = vec![2u8];
        entries.extend(5u32.to_be_bytes());
        entries.extend(0u16.to_be_bytes());
        entries.push(1);
        entries.extend(u32::try_from(at[&5]).unwrap().to_be_bytes());
        entries.extend(0u16.to_be_bytes());
        entries.push(1);
        entries.extend(u32::try_from(o.len()).unwrap().to_be_bytes());
        entries.extend(0u16.to_be_bytes());
        // Compressed: 100 free entries more (objects 7 to 106), so deflating pays.
        let deflate = |entries: Vec<u8>| {
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            std::io::Write::write_all(&mut z, &entries).unwrap();
            z.finish().unwrap()
        };
        let (size, filter, index) = match mode {
            Xs::Plain => (7, "", "4 3"),
            Xs::Deflate => {
                entries.extend([0u8; 700]);
                entries = deflate(entries);
                (107, "/Filter/FlateDecode", "4 3 7 100")
            }
            Xs::Bomb => {
                entries.extend(vec![0u8; 200_000]);
                entries = deflate(entries);
                (7, "/Filter/FlateDecode", "4 3")
            }
            Xs::Padded(deflated) => {
                entries.extend([0xA5u8; 1000]);
                if deflated {
                    entries = deflate(entries);
                    (7, "/Filter/FlateDecode", "4 3")
                } else {
                    (7, "", "4 3")
                }
            }
            Xs::RawBomb => {
                let mut raw = flate2::write::DeflateEncoder::new(vec![0u8, 0], flate2::Compression::fast());
                std::io::Write::write_all(&mut raw, &vec![0u8; 1 << 20]).unwrap();
                entries = raw.finish().unwrap();
                (7, "/Filter/FlateDecode", "4 3")
            }
            Xs::Chain => {
                entries = ascii85(&deflate(entries));
                (7, "/Filter[/ASCII85Decode/FlateDecode]", "4 3")
            }
            Xs::Predicted(predictor, colors, padded) => {
                let rows: Vec<&[u8]> = entries.chunks(7).collect();
                let mut coded = Vec::new();
                for (k, r) in rows.iter().enumerate() {
                    if predictor == 2 {
                        coded.push(r[0]);
                        coded.extend(r.windows(2).map(|w| w[1].wrapping_sub(w[0])));
                    } else {
                        // PNG Up: each byte minus the one above it.
                        coded.push(2);
                        coded.extend(
                            r.iter().enumerate().map(|(i, c)| c.wrapping_sub(if k == 0 { 0 } else { rows[k - 1][i] })),
                        );
                    }
                }
                if padded {
                    coded.extend([0xA5u8; 1000]);
                }
                entries = deflate(coded);
                let parms =
                    format!("/Filter/FlateDecode/DecodeParms<</Predictor {predictor}/Columns 7/Colors {colors}>>");
                (7, Box::leak(parms.into_boxed_str()) as &str, "4 3")
            }
            Xs::HugeIndex => {
                entries.extend([0u8; 7]);
                (7, "", "4 3 8388608 1")
            }
        };
        let mut xs =
            format!("<</Type/XRef/Size {size}/W[1 4 2]/Index[{index}]{filter}/Length {}>>stream\n", entries.len())
                .into_bytes();
        xs.extend_from_slice(&entries);
        xs.extend_from_slice(b"\nendstream");
        obj(&mut o, &mut at, 6, &xs);
        let xref = o.len();
        o.extend_from_slice(b"xref\n0 4\n0000000000 65535 f\r\n");
        for n in 1..=3 {
            o.extend_from_slice(format!("{:010} 00000 n\r\n", at[&n]).as_bytes());
        }
        o.extend_from_slice(
            format!("trailer\n<</Size {size}/Root 1 0 R/XRefStm {}>>\nstartxref\n{xref}\n%%EOF\n", at[&6]).as_bytes(),
        );
        o
    }

    /// The page listed only in the hidden cross-reference stream is found and annotated, as an
    /// incremental update after the original's bytes.
    #[test]
    fn hybrid_file_annotated() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
        let bytes = hybrid();
        std::fs::write(&input, &bytes).unwrap();
        let s = [stroke("h1", &page_key("pdf-4-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
        let r = annotate_pdf(&input, &s, &out).unwrap();
        assert_eq!(r, AnnotateReport { pages: 1, strokes: 1, unplaced: 0 });
        let after = std::fs::read(&out).unwrap();
        assert!(after.starts_with(&bytes), "the original is a prefix");
        let doc = Document::load_mem(&after).unwrap();
        let a = annots(&doc, (4, 0));
        assert_eq!(a.len(), 1);
        // Numbered after the trailer's /Size 7, so nothing collides with the hidden objects.
        let refs = doc.get_dictionary((4, 0)).unwrap().get(b"Annots").unwrap().as_array().unwrap().clone();
        assert!(refs[0].as_reference().unwrap().0 >= 7);
        // qpdf, where installed, finds nothing wrong with either file.
        for f in [&input, &out] {
            if let Ok(q) = std::process::Command::new("qpdf").arg("--check").arg(f).output() {
                let text = format!("{}{}", String::from_utf8_lossy(&q.stdout), String::from_utf8_lossy(&q.stderr));
                assert!(q.status.success(), "qpdf {f:?}: {text}");
            }
        }
    }

    /// libreboox's own output of a hybrid file is still read whole: after page 1 (object 3) was
    /// annotated, the page listed only in the hidden stream (object 4) is still found.
    #[test]
    fn hybrid_output_annotated_again() {
        let dir = tempfile::tempdir().unwrap();
        let (input, first, second) = (dir.path().join("in.pdf"), dir.path().join("1.pdf"), dir.path().join("2.pdf"));
        std::fs::write(&input, hybrid()).unwrap();
        let on = |page: &str, id: &str| stroke(id, &page_key(page), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)]);
        annotate_pdf(&input, &[on("pdf-3-0", "a")], &first).unwrap();
        let r = annotate_pdf(&first, &[on("pdf-3-0", "a"), on("pdf-4-0", "b")], &second).unwrap();
        assert_eq!(r, AnnotateReport { pages: 2, strokes: 2, unplaced: 0 });
        let bytes = std::fs::read(&second).unwrap();
        assert!(bytes.starts_with(&std::fs::read(&first).unwrap()));
        let doc = Document::load_mem(&bytes).unwrap();
        assert_eq!(annots(&doc, (3, 0)).len(), 1);
        assert_eq!(annots(&doc, (4, 0)).len(), 1);
        if let Ok(q) = std::process::Command::new("qpdf").arg("--check").arg(&second).output() {
            let text = format!("{}{}", String::from_utf8_lossy(&q.stdout), String::from_utf8_lossy(&q.stderr));
            assert!(q.status.success(), "qpdf: {text}");
        }
    }

    fn qpdf_clean(f: &Path) {
        if let Ok(q) = std::process::Command::new("qpdf").arg("--check").arg(f).output() {
            let text = format!("{}{}", String::from_utf8_lossy(&q.stdout), String::from_utf8_lossy(&q.stderr));
            assert!(q.status.success(), "qpdf {f:?}: {text}");
        }
    }

    /// An object defined in an older section's table and redefined only in a newer section's
    /// hidden stream: the newer definition counts.
    #[test]
    fn hybrid_newer_hidden_definition_wins() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
        let mut bytes = hybrid();
        let prev = {
            let at = bytes.windows(9).rposition(|w| w == b"startxref").unwrap() + 10;
            std::str::from_utf8(&bytes[at..]).unwrap().split_whitespace().next().unwrap().to_owned()
        };
        // The update: page 1 (object 3) again, inside object stream 9, listed only in stream 10.
        let page = b"<</Type/Page/Parent 2 0 R/Resources<<>>/LbxNewer true>>";
        let head = b"3 0 ";
        let objstm = bytes.len();
        bytes.extend_from_slice(
            format!("9 0 obj\n<</Type/ObjStm/N 1/First {}/Length {}>>stream\n", head.len(), head.len() + page.len())
                .as_bytes(),
        );
        bytes.extend_from_slice(head);
        bytes.extend_from_slice(page);
        bytes.extend_from_slice(b"\nendstream\nendobj\n");
        let xs = bytes.len();
        let mut e = vec![2u8];
        e.extend(9u32.to_be_bytes());
        e.extend(0u16.to_be_bytes());
        for off in [objstm, xs] {
            e.push(1);
            e.extend(u32::try_from(off).unwrap().to_be_bytes());
            e.extend(0u16.to_be_bytes());
        }
        bytes.extend_from_slice(
            format!("10 0 obj\n<</Type/XRef/Size 11/W[1 4 2]/Index[3 1 9 2]/Length {}>>stream\n", e.len()).as_bytes(),
        );
        bytes.extend_from_slice(&e);
        bytes.extend_from_slice(b"\nendstream\nendobj\n");
        let xref = bytes.len();
        bytes.extend_from_slice(b"xref\n0 1\n0000000000 65535 f\r\n");
        bytes.extend_from_slice(
            format!("trailer\n<</Size 11/Root 1 0 R/Prev {prev}/XRefStm {xs}>>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
        );
        std::fs::write(&input, &bytes).unwrap();
        qpdf_clean(&input);
        let s = [stroke("n", &page_key("pdf-3-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
        assert_eq!(annotate_pdf(&input, &s, &out).unwrap().unplaced, 0);
        qpdf_clean(&out);
        let doc = Document::load(&out).unwrap();
        let p = doc.get_dictionary((3, 0)).unwrap();
        assert!(p.has(b"LbxNewer"), "the newer definition was written back: {p:?}");
        assert_eq!(annots(&doc, (3, 0)).len(), 1);
    }

    /// A hidden stream that inflates past what its entries need, or that declares more objects
    /// than a PDF may have, is refused (quickly: the inflate stops at the cap).
    #[test]
    fn hybrid_oversized_xrefstm_refused() {
        for mode in [Xs::Bomb, Xs::HugeIndex] {
            let dir = tempfile::tempdir().unwrap();
            let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
            std::fs::write(&input, hybrid_with(mode)).unwrap();
            let s = [stroke("b", &page_key("pdf-3-0"), 2, &[(1.0, 1.0, 1.0)])];
            assert!(annotate_pdf(&input, &s, &out).is_err());
            assert!(!out.exists());
        }
    }

    /// ASCII85 of `data`, with its `~>` end marker.
    fn ascii85(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for group in data.chunks(4) {
            let mut b = [0u8; 4];
            b[..group.len()].copy_from_slice(group);
            let mut v = u32::from_be_bytes(b);
            let mut c = [0u8; 5];
            for slot in c.iter_mut().rev() {
                *slot = u8::try_from(v % 85).unwrap() + b'!';
                v /= 85;
            }
            out.extend_from_slice(&c[..group.len() + 1]);
        }
        out.extend_from_slice(b"~>");
        out
    }

    /// A hidden stream is decoded only by libreboox, bounded: a raw-deflate bomb behind a bad zlib
    /// header, a filter chain, or a predictor with more than one colour is refused.
    #[test]
    fn hybrid_xrefstm_filters_refused() {
        for mode in [Xs::RawBomb, Xs::Chain, Xs::Predicted(12, 3, false)] {
            let dir = tempfile::tempdir().unwrap();
            let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
            std::fs::write(&input, hybrid_with(mode)).unwrap();
            let s = [stroke("f", &page_key("pdf-3-0"), 2, &[(1.0, 1.0, 1.0)])];
            let started = std::time::Instant::now();
            assert!(annotate_pdf(&input, &s, &out).is_err());
            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            assert!(!out.exists());
        }
    }

    /// PNG (Up, as predictor 12) and TIFF (2) predictors on a hidden stream are decoded; bytes
    /// after the predicted rows are ignored.
    #[test]
    fn hybrid_predicted_xrefstm_read() {
        for (predictor, padded) in [(12, false), (2, false), (12, true), (2, true)] {
            let dir = tempfile::tempdir().unwrap();
            let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
            std::fs::write(&input, hybrid_with(Xs::Predicted(predictor, 1, padded))).unwrap();
            if !padded {
                // qpdf, stricter, warns about the padding.
                qpdf_clean(&input);
            }
            let s = [stroke("p", &page_key("pdf-4-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
            assert_eq!(annotate_pdf(&input, &s, &out).unwrap().unplaced, 0, "predictor {predictor} padded {padded}");
            if padded {
                // lopdf cannot reload this output (it reads the padded stream strictly): page 4,
                // rewritten in the update, carries the annotation.
                let bytes = std::fs::read(&out).unwrap();
                let update = &bytes[std::fs::metadata(&input).unwrap().len() as usize..];
                assert!(update.windows(8).any(|w| w == b"4 0 obj\n"));
                assert!(update.windows(11).any(|w| w == b"libreboox:p"));
            } else {
                assert_eq!(annots(&Document::load(&out).unwrap(), (4, 0)).len(), 1);
            }
        }
    }

    /// Our output over a padded, predicted hidden stream (which lopdf cannot decode) is annotated
    /// again, and so is a third party's update repeating its `/XRefStm`; each output starts with
    /// its input's exact bytes.
    #[test]
    fn padded_predicted_output_annotated_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = |n: &str| dir.path().join(n);
        let original = hybrid_with(Xs::Predicted(12, 1, true));
        std::fs::write(path("a.pdf"), &original).unwrap();
        let page4 = |id: &str| [stroke(id, &page_key("pdf-4-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
        assert_eq!(annotate_pdf(&path("a.pdf"), &page4("p"), &path("b.pdf")).unwrap().unplaced, 0);
        assert_eq!(annotate_pdf(&path("b.pdf"), &page4("q"), &path("c.pdf")).unwrap().unplaced, 0);
        let (b, c) = (std::fs::read(path("b.pdf")).unwrap(), std::fs::read(path("c.pdf")).unwrap());
        assert!(b.starts_with(&original) && c.starts_with(&b));
        // Loaded as libreboox loads it, page 4 carries both strokes.
        let mut c = c;
        let hidden = hide_xrefstm(&mut c).unwrap();
        let doc = Document::load_mem(&c).unwrap();
        unhide(&mut c, &hidden);
        let (doc, _) = load_hidden(&c, doc).unwrap();
        let names: Vec<_> =
            annots(&doc, (4, 0)).iter().map(|a| a.get(b"NM").unwrap().as_str().unwrap().to_vec()).collect();
        assert_eq!(names, [b"libreboox:p".to_vec(), b"libreboox:q".to_vec()]);

        // A third party's empty update over the original, with `/Prev` and `/XRefStm`.
        let mut third = original.clone();
        let num = |key: &[u8]| -> usize {
            let at = original.windows(key.len()).rposition(|w| w == key).unwrap() + key.len();
            let digits: Vec<u8> = original[at..]
                .iter()
                .copied()
                .skip_while(u8::is_ascii_whitespace)
                .take_while(u8::is_ascii_digit)
                .collect();
            std::str::from_utf8(&digits).unwrap().parse().unwrap()
        };
        let (prev, xrefstm) = (num(b"startxref"), num(b"/XRefStm"));
        let xref = third.len();
        third.extend_from_slice(
            format!("xref\n0 1\n0000000000 65535 f\r\ntrailer\n<</Size 7/Root 1 0 R/Prev {prev}/XRefStm {xrefstm}>>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
        );
        std::fs::write(path("t.pdf"), &third).unwrap();
        assert_eq!(annotate_pdf(&path("t.pdf"), &page4("r"), &path("u.pdf")).unwrap().unplaced, 0);
        assert!(std::fs::read(path("u.pdf")).unwrap().starts_with(&third));
        for out in [&b, &c, &std::fs::read(path("u.pdf")).unwrap()] {
            assert!(!out.windows(7).any(|w| w == b"XRefSt_"), "renamed key written");
        }
    }

    /// A zlib stream of `mib` MiB of zeros, built from one repeated sync-flushed block (cheap to
    /// build however large); its checksum is wrong, which lopdf ignores.
    fn zero_bomb(mib: usize) -> Vec<u8> {
        use std::io::Write as _;
        let mut d = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
        d.write_all(&vec![0u8; 1 << 20]).unwrap();
        d.flush().unwrap();
        let first = d.get_ref().len();
        d.write_all(&vec![0u8; 1 << 20]).unwrap();
        d.flush().unwrap();
        let block = d.get_ref()[first..].to_vec();
        let mut z = vec![0x78, 0xDA];
        z.extend_from_slice(&d.get_ref()[..first]);
        for _ in 1..mib {
            z.extend_from_slice(&block);
        }
        z.extend_from_slice(&[0x01, 0x00, 0x00, 0xFF, 0xFF, 0, 0, 0, 0]);
        z
    }

    /// `base` with a third party's update appended (`/Prev` and `/XRefStm`; the hidden stream is
    /// `stream`, else the base's own), then bytes after `%%EOF` that hold a bogus `startxref`.
    fn update_with_tail(base: &[u8], stream: Option<Vec<u8>>) -> Vec<u8> {
        let num = |key: &[u8]| -> usize {
            let at = base.windows(key.len()).rposition(|w| w == key).unwrap() + key.len();
            let digits: Vec<u8> =
                base[at..].iter().copied().skip_while(u8::is_ascii_whitespace).take_while(u8::is_ascii_digit).collect();
            std::str::from_utf8(&digits).unwrap().parse().unwrap()
        };
        let (prev, mut xrefstm) = (num(b"startxref"), num(b"/XRefStm"));
        let mut out = base.to_vec();
        let mut size = 7;
        if let Some(content) = stream {
            xrefstm = out.len();
            size = 9;
            out.extend_from_slice(
                format!(
                    "8 0 obj\n<</Type/XRef/Size 9/W[1 4 2]/Index[8 1]/Filter/FlateDecode/Length {}>>stream\n",
                    content.len()
                )
                .as_bytes(),
            );
            out.extend_from_slice(&content);
            out.extend_from_slice(b"\nendstream\nendobj\n");
        }
        let xref = out.len();
        out.extend_from_slice(
            format!(
                "xref\n0 1\n0000000000 65535 f\r\ntrailer\n<</Size {size}/Root 1 0 R/Prev {prev}/XRefStm {xrefstm}>>\nstartxref\n{xref}\n%%EOF\njunk startxref\n1\n"
            )
            .as_bytes(),
        );
        out
    }

    /// The chain starts where lopdf's does (the `startxref` just before the last `%%EOF`), and
    /// every trailer's `/XRefStm` is hidden from lopdf: junk holding a `startxref` after `%%EOF`
    /// changes neither. A bomb behind it is refused fast; a padded predicted stream is read.
    #[test]
    fn tail_junk_after_eof() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
        std::fs::write(&input, update_with_tail(&hybrid(), Some(zero_bomb(512)))).unwrap();
        let s = [stroke("j", &page_key("pdf-4-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
        let started = std::time::Instant::now();
        assert!(annotate_pdf(&input, &s, &out).is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "took {:?}", started.elapsed());
        assert!(!out.exists());

        let benign = update_with_tail(&hybrid_with(Xs::Predicted(12, 1, true)), None);
        std::fs::write(&input, &benign).unwrap();
        assert_eq!(annotate_pdf(&input, &s, &out).unwrap().unplaced, 0);
        assert!(std::fs::read(&out).unwrap().starts_with(&benign));
    }

    /// A page holding a string that looks like a trailer with `/XRefStm` is annotated, read from
    /// the original bytes: its string unchanged, no renamed key written.
    #[test]
    fn renamed_key_never_written() {
        let b = book();
        let mut doc = Document::load(b.path()).unwrap();
        let page = doc.get_dictionary_mut(b.pages[0]).unwrap();
        page.set("LbxNote", Object::string_literal("trailer<</XRefStm 5>>"));
        doc.reference_table.cross_reference_type = lopdf::xref::XrefType::CrossReferenceTable;
        doc.save(b.path()).unwrap();
        let original = std::fs::read(b.path()).unwrap();
        let s = [stroke("k", &b.key(1), 2, &[(1.0, 1.0, 1.0)])];
        assert_eq!(annotate_pdf(&b.path(), &s, &b.out()).unwrap().unplaced, 0);
        let out = std::fs::read(b.out()).unwrap();
        assert!(out.starts_with(&original));
        let update = &out[original.len()..];
        assert!(!update.windows(7).any(|w| w == b"XRefSt_"), "renamed key written");
        assert!(update.windows(23).any(|w| w == b"(trailer<</XRefStm 5>>)"), "string changed");
        let doc = Document::load(b.out()).unwrap();
        assert_eq!(annots(&doc, b.pages[0]).len(), 1);
    }

    /// `junk` inserted just before the last cross-reference table: only `startxref` moves.
    fn junk_before_table(bytes: &mut Vec<u8>, junk: Vec<u8>) {
        let at = bytes.windows(6).rposition(|w| w == b"\nxref\n").unwrap() + 1;
        let shift = junk.len();
        bytes.splice(at..at, junk);
        let sx = bytes.windows(10).rposition(|w| w == b"startxref\n").unwrap() + 10;
        let end = sx + bytes[sx..].iter().take_while(|c| c.is_ascii_digit()).count();
        bytes.splice(sx..end, (at + shift).to_string().into_bytes());
    }

    /// 200 000 complete `trailer<</XRefStm 1>>` look-alikes (in a comment) are each renamed and
    /// restored in linear time (about 0.6 s in a debug build; quadratic, it took 90 s).
    #[test]
    fn many_renamed_trailers_fast() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
        let mut bytes = hybrid_with(Xs::Predicted(12, 1, true));
        let mut junk = b"%".to_vec();
        junk.extend(b"trailer<</XRefStm 1>>".repeat(200_000));
        junk.push(b'\n');
        junk_before_table(&mut bytes, junk);
        std::fs::write(&input, &bytes).unwrap();
        let s = [stroke("m", &page_key("pdf-4-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
        let started = std::time::Instant::now();
        let r = annotate_pdf(&input, &s, &out);
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "took {:?}", started.elapsed());
        assert_eq!(r.unwrap().unplaced, 0);
        let written = std::fs::read(&out).unwrap();
        assert!(written.starts_with(&bytes));
        assert!(!written[bytes.len()..].windows(7).any(|w| w == b"XRefSt_"));
    }

    /// A comment holding `trailer<</A(` over and over (each dictionary unclosed) is scanned in
    /// linear time, the real trailer after it still hidden from lopdf.
    #[test]
    fn many_unclosed_trailers_fast() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
        let mut bytes = hybrid_with(Xs::Predicted(12, 1, true));
        let mut junk = b"%".to_vec();
        junk.extend(b"trailer<</A(".repeat(250_000));
        junk.push(b'\n');
        junk_before_table(&mut bytes, junk);
        std::fs::write(&input, &bytes).unwrap();
        let s = [stroke("u", &page_key("pdf-4-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
        let started = std::time::Instant::now();
        let r = annotate_pdf(&input, &s, &out);
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "took {:?}", started.elapsed());
        assert_eq!(r.unwrap().unplaced, 0);
    }

    /// A third party's update written as a cross-reference stream whose dictionary has `/Prev`
    /// and `/XRefStm` (lopdf reads that too) over a padded, predicted hidden stream: annotated.
    #[test]
    fn stream_section_xrefstm_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
        let base = hybrid_with(Xs::Predicted(12, 1, true));
        let num = |key: &[u8]| -> usize {
            let at = base.windows(key.len()).rposition(|w| w == key).unwrap() + key.len();
            let d: Vec<u8> =
                base[at..].iter().copied().skip_while(u8::is_ascii_whitespace).take_while(u8::is_ascii_digit).collect();
            std::str::from_utf8(&d).unwrap().parse().unwrap()
        };
        let (prev, xrefstm) = (num(b"startxref"), num(b"/XRefStm"));
        let mut bytes = base.clone();
        let at = bytes.len();
        let mut entry = vec![1u8];
        entry.extend(u32::try_from(at).unwrap().to_be_bytes());
        entry.extend(0u16.to_be_bytes());
        bytes.extend_from_slice(
            format!("9 0 obj\n<</Type/XRef/Size 10/W[1 4 2]/Index[9 1]/Root 1 0 R/Prev {prev}/XRefStm {xrefstm}/Length 7>>stream\n").as_bytes(),
        );
        bytes.extend_from_slice(&entry);
        bytes.extend_from_slice(format!("\nendstream\nendobj\nstartxref\n{at}\n%%EOF\n").as_bytes());
        std::fs::write(&input, &bytes).unwrap();
        let s = [stroke("x", &page_key("pdf-4-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
        assert_eq!(annotate_pdf(&input, &s, &out).unwrap().unplaced, 0);
        let written = std::fs::read(&out).unwrap();
        assert!(written.starts_with(&bytes));
        assert!(!written.windows(7).any(|w| w == b"XRefSt_"));
    }

    /// A trailer on the chain whose dictionary does not close within 64 KiB is refused, never
    /// left for lopdf to read with its `/XRefStm`.
    #[test]
    fn oversized_trailer_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
        let mut bytes = hybrid();
        let at = bytes.windows(10).rposition(|w| w == b"trailer\n<<").unwrap() + 10;
        let mut big = b"/LbxBig (".to_vec();
        big.extend(vec![b'a'; 70_000]);
        big.extend(b")");
        bytes.splice(at..at, big);
        std::fs::write(&input, &bytes).unwrap();
        let s = [stroke("o", &page_key("pdf-4-0"), 2, &[(1.0, 1.0, 1.0)])];
        assert!(annotate_pdf(&input, &s, &out).is_err());
        assert!(!out.exists());
    }

    /// `bytes` with the last `/XRefStm` key spelled `/XRefSt#6d` (lopdf decodes `#xx`); only bytes
    /// after it move, so it must be in the newest section.
    fn escaped_xrefstm(mut bytes: Vec<u8>) -> Vec<u8> {
        let at = bytes.windows(8).rposition(|w| w == b"/XRefStm").unwrap();
        bytes.splice(at..at + 8, b"/XRefSt#6d".iter().copied());
        bytes
    }

    /// `base` with a third party's update as a cross-reference stream (object 9) whose dictionary
    /// names a hidden stream with `/XRefSt#6d`: `bomb`, written as object 8, else the base's own.
    fn stream_update_escaped(base: &[u8], bomb: Option<Vec<u8>>) -> Vec<u8> {
        stream_update(base, bomb, "/XRefSt#6d")
    }

    /// [`stream_update_escaped`] with the key spelled `key`.
    fn stream_update(base: &[u8], bomb: Option<Vec<u8>>, key: &str) -> Vec<u8> {
        let num = |key: &[u8]| -> usize {
            let at = base.windows(key.len()).rposition(|w| w == key).unwrap() + key.len();
            let d: Vec<u8> =
                base[at..].iter().copied().skip_while(u8::is_ascii_whitespace).take_while(u8::is_ascii_digit).collect();
            std::str::from_utf8(&d).unwrap().parse().unwrap()
        };
        let (prev, mut xrefstm) = (num(b"startxref"), num(b"/XRefStm"));
        let mut bytes = base.to_vec();
        if let Some(content) = bomb {
            xrefstm = bytes.len();
            bytes.extend_from_slice(
                format!(
                    "8 0 obj\n<</Type/XRef/Size 9/W[1 4 2]/Index[8 1]/Filter/FlateDecode/Length {}>>stream\n",
                    content.len()
                )
                .as_bytes(),
            );
            bytes.extend_from_slice(&content);
            bytes.extend_from_slice(b"\nendstream\nendobj\n");
        }
        let at = bytes.len();
        let mut entry = vec![1u8];
        entry.extend(u32::try_from(at).unwrap().to_be_bytes());
        entry.extend(0u16.to_be_bytes());
        bytes.extend_from_slice(
            format!("9 0 obj\n<</Type/XRef/Size 10/W[1 4 2]/Index[9 1]/Root 1 0 R/Prev {prev}{key} {xrefstm}/Length 7>>stream\n")
                .as_bytes(),
        );
        bytes.extend_from_slice(&entry);
        bytes.extend_from_slice(format!("\nendstream\nendobj\nstartxref\n{at}\n%%EOF\n").as_bytes());
        bytes
    }

    /// `/XRefSt#6d` is `/XRefStm` (as lopdf reads it), in a table trailer and in a cross-reference
    /// stream's dictionary: a bomb behind it is refused fast, a padded stream is read.
    #[test]
    fn escaped_xrefstm_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
        let s = [stroke("e", &page_key("pdf-4-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
        let bombs = [
            escaped_xrefstm(update_with_tail(&hybrid(), Some(zero_bomb(512)))),
            stream_update_escaped(&hybrid(), Some(zero_bomb(512))),
        ];
        for (k, bytes) in bombs.into_iter().enumerate() {
            std::fs::write(&input, &bytes).unwrap();
            let started = std::time::Instant::now();
            assert!(annotate_pdf(&input, &s, &out).is_err(), "bomb {k}");
            assert!(started.elapsed() < std::time::Duration::from_secs(1), "bomb {k} took {:?}", started.elapsed());
            assert!(!out.exists());
        }
        let padded = [
            escaped_xrefstm(hybrid_with(Xs::Predicted(12, 1, true))),
            stream_update_escaped(&hybrid_with(Xs::Predicted(12, 1, true)), None),
        ];
        for (k, bytes) in padded.into_iter().enumerate() {
            std::fs::write(&input, &bytes).unwrap();
            assert_eq!(annotate_pdf(&input, &s, &out).unwrap().unplaced, 0, "padded {k}");
            let written = std::fs::read(&out).unwrap();
            assert!(written.starts_with(&bytes), "padded {k}");
            assert!(!written[bytes.len()..].windows(7).any(|w| w == b"XRefSt_"), "padded {k}");
        }
    }

    /// `bytes` with a second key `first` (e.g. `/XRefStm` or `/XRefSt#6d`) carrying the same value
    /// put just before the last `/XRefStm` key.
    fn duplicate_xrefstm(mut bytes: Vec<u8>, first: &str) -> Vec<u8> {
        let at = bytes.windows(8).rposition(|w| w == b"/XRefStm").unwrap();
        let v: Vec<u8> = bytes[at + 8..]
            .iter()
            .copied()
            .skip_while(u8::is_ascii_whitespace)
            .take_while(u8::is_ascii_digit)
            .collect();
        let dup = format!("{first} {}", String::from_utf8(v).unwrap());
        bytes.splice(at..at, dup.into_bytes());
        bytes
    }

    /// Every `/XRefStm` key of a dictionary is hidden, not only the one whose value counts: two
    /// plain keys, or a plain then an escaped one, or an escaped then a plain one, in a table
    /// trailer and in a cross-reference stream's dictionary.
    #[test]
    fn duplicate_xrefstm_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
        let s = [stroke("d", &page_key("pdf-4-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
        let make = |form: &str, bomb: bool| {
            let base = if bomb { hybrid() } else { hybrid_with(Xs::Predicted(12, 1, true)) };
            match (form, bomb) {
                ("table", true) => update_with_tail(&base, Some(zero_bomb(512))),
                ("table", false) => update_with_tail(&base, None),
                (_, true) => stream_update(&base, Some(zero_bomb(512)), "/XRefStm"),
                (_, false) => stream_update(&base, None, "/XRefStm"),
            }
        };
        for form in ["table", "stream"] {
            for bomb in [true, false] {
                let cases = [
                    ("plain+plain", duplicate_xrefstm(make(form, bomb), "/XRefStm")),
                    ("plain+escaped", escaped_xrefstm(duplicate_xrefstm(make(form, bomb), "/XRefStm"))),
                    ("escaped+plain", duplicate_xrefstm(make(form, bomb), "/XRefSt#6d")),
                ];
                for (case, bytes) in cases {
                    let what = format!("{form} {case} bomb={bomb}");
                    let _ = std::fs::remove_file(&out);
                    std::fs::write(&input, &bytes).unwrap();
                    let started = std::time::Instant::now();
                    let r = annotate_pdf(&input, &s, &out);
                    assert!(
                        started.elapsed() < std::time::Duration::from_secs(1),
                        "{what} took {:?}",
                        started.elapsed()
                    );
                    if bomb {
                        assert!(r.is_err(), "{what}");
                        assert!(!out.exists(), "{what}");
                    } else {
                        assert_eq!(r.unwrap().unplaced, 0, "{what}");
                        let written = std::fs::read(&out).unwrap();
                        assert!(written.starts_with(&bytes), "{what}");
                        assert!(!written[bytes.len()..].windows(7).any(|w| w == b"XRefSt_"), "{what}");
                    }
                }
            }
        }
    }

    /// `/Pre#76` is `/Prev`: the chain goes on through it to the section naming the hidden stream.
    #[test]
    fn escaped_prev_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
        let base = hybrid();
        let prev = {
            let at = base.windows(9).rposition(|w| w == b"startxref").unwrap() + 10;
            let d: Vec<u8> = base[at..].iter().copied().take_while(u8::is_ascii_digit).collect();
            String::from_utf8(d).unwrap()
        };
        let mut bytes = base.clone();
        let xref = bytes.len();
        bytes.extend_from_slice(
            format!("xref\n0 1\n0000000000 65535 f\r\ntrailer\n<</Size 7/Root 1 0 R/Pre#76 {prev}>>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
        );
        std::fs::write(&input, &bytes).unwrap();
        let s = [stroke("v", &page_key("pdf-4-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
        assert_eq!(annotate_pdf(&input, &s, &out).unwrap().unplaced, 0);
        assert!(std::fs::read(&out).unwrap().starts_with(&bytes));
    }

    /// The child's address space: 1 GiB plus twice the input's size.
    #[test]
    fn child_memory_grows_with_input() {
        const GIB: u64 = 1 << 30;
        assert_eq!(child_memory(0), GIB);
        assert_eq!(child_memory(511 << 20), GIB + (1022 << 20));
        assert_eq!(child_memory(u64::MAX), u64::MAX);
    }

    /// Trailing bytes after a hidden stream's entries are ignored, plain or compressed.
    #[test]
    fn hybrid_padded_xrefstm_read() {
        for deflated in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
            std::fs::write(&input, hybrid_with(Xs::Padded(deflated))).unwrap();
            let s = [stroke("p", &page_key("pdf-4-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
            assert_eq!(annotate_pdf(&input, &s, &out).unwrap().unplaced, 0, "deflated {deflated}");
            let doc = Document::load(&out).unwrap();
            assert_eq!(annots(&doc, (4, 0)).len(), 1);
        }
    }

    /// A `/Prev` chain that loops (here: onto itself) refuses the file.
    #[test]
    fn prev_cycle_refused() {
        let b = book();
        let mut doc = Document::load(b.path()).unwrap();
        doc.reference_table.cross_reference_type = lopdf::xref::XrefType::CrossReferenceTable;
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        let xref = bytes.windows(6).rposition(|w| w == b"\nxref\n").unwrap() + 1;
        let at = bytes.windows(9).rposition(|w| w == b"trailer\n<").unwrap() + 8;
        let at = at + bytes[at..].windows(2).position(|w| w == b"<<").unwrap() + 2;
        bytes.splice(at..at, format!("/Prev {xref}").bytes());
        std::fs::write(b.path(), &bytes).unwrap();
        let s = [stroke("c", &b.key(1), 2, &[(1.0, 1.0, 1.0)])];
        assert!(annotate_pdf(&b.path(), &s, &b.out()).is_err());
        assert!(!b.out().exists());
    }

    /// Keys are read as PDF tokens: `/Prev` and `/XRefStm` inside a string, a hex string or a
    /// comment, or as a nested dictionary's key, are not the trailer's.
    #[test]
    fn trailer_keys_read_as_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
        let mut bytes = hybrid();
        let at = bytes.windows(10).rposition(|w| w == b"trailer\n<<").unwrap() + 10;
        let decoys = "/LbxNote (a /Prev 5 (nested) \\) /XRefStm 9)/LbxHex <2F50726576>/LbxDict<</Prev 7>>%/Prev 3\n";
        bytes.splice(at..at, decoys.bytes());
        std::fs::write(&input, &bytes).unwrap();
        qpdf_clean(&input);
        let s = [stroke("t", &page_key("pdf-4-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
        assert_eq!(annotate_pdf(&input, &s, &out).unwrap().unplaced, 0);
        qpdf_clean(&out);
    }

    /// A compressed hidden cross-reference stream is read too.
    #[test]
    fn hybrid_deflated_xrefstm() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
        let bytes = hybrid_with(Xs::Deflate);
        assert!(bytes.windows(12).any(|w| w == b"/FlateDecode"));
        std::fs::write(&input, &bytes).unwrap();
        qpdf_clean(&input);
        let s = [stroke("z", &page_key("pdf-4-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
        assert_eq!(annotate_pdf(&input, &s, &out).unwrap().unplaced, 0);
        qpdf_clean(&out);
    }

    /// Three generations of libreboox's output of a hybrid file: twice on the visible page, then on
    /// the page listed only in the original's hidden stream, which is still found.
    #[test]
    fn hybrid_three_generations() {
        let dir = tempfile::tempdir().unwrap();
        let gens: Vec<PathBuf> = (0..4).map(|i| dir.path().join(format!("{i}.pdf"))).collect();
        std::fs::write(&gens[0], hybrid()).unwrap();
        let on = |page: &str, id: &str| stroke(id, &page_key(page), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)]);
        let rounds = [
            vec![on("pdf-3-0", "a")],
            vec![on("pdf-3-0", "a"), on("pdf-3-0", "b")],
            vec![on("pdf-3-0", "a"), on("pdf-3-0", "b"), on("pdf-4-0", "c")],
        ];
        for (i, strokes) in rounds.iter().enumerate() {
            let r = annotate_pdf(&gens[i], strokes, &gens[i + 1]).unwrap();
            assert_eq!(r.unplaced, 0, "generation {}", i + 1);
            assert!(std::fs::read(&gens[i + 1]).unwrap().starts_with(&std::fs::read(&gens[i]).unwrap()));
            qpdf_clean(&gens[i + 1]);
        }
        let doc = Document::load(&gens[3]).unwrap();
        assert_eq!(annots(&doc, (3, 0)).len(), 2);
        assert_eq!(annots(&doc, (4, 0)).len(), 1);
    }

    /// A hybrid file someone else updated without repeating `/XRefStm`: the older trailer's stream
    /// still makes the hidden page known.
    #[test]
    fn hybrid_older_trailer_xrefstm() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
        let mut bytes = hybrid();
        let prev = {
            let at = bytes.windows(9).rposition(|w| w == b"startxref").unwrap() + 10;
            std::str::from_utf8(&bytes[at..]).unwrap().split_whitespace().next().unwrap().to_owned()
        };
        // Their update: an Info dictionary, a table and a trailer without /XRefStm.
        let info = bytes.len();
        bytes.extend_from_slice(b"7 0 obj\n<</Producer(someone else)>>\nendobj\n");
        let xref = bytes.len();
        bytes.extend_from_slice(format!("xref\n7 1\n{info:010} 00000 n\r\n").as_bytes());
        bytes.extend_from_slice(
            format!("trailer\n<</Size 8/Root 1 0 R/Info 7 0 R/Prev {prev}>>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
        );
        std::fs::write(&input, &bytes).unwrap();
        qpdf_clean(&input);
        let s = [stroke("h", &page_key("pdf-4-0"), 2, &[(10.0, 10.0, 2000.0), (20.0, 20.0, 2000.0)])];
        let r = annotate_pdf(&input, &s, &out).unwrap();
        assert_eq!(r, AnnotateReport { pages: 1, strokes: 1, unplaced: 0 });
        assert!(std::fs::read(&out).unwrap().starts_with(&bytes));
        qpdf_clean(&out);
        assert_eq!(annots(&Document::load(&out).unwrap(), (4, 0)).len(), 1);
    }

    /// A hybrid file with bytes before its header is rewritten whole, hidden objects included,
    /// without the stale `/XRefStm`.
    #[test]
    fn hybrid_with_leading_bytes_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let (input, out) = (dir.path().join("in.pdf"), dir.path().join("out.pdf"));
        let mut bytes = b"junk\n".to_vec();
        bytes.extend(hybrid());
        std::fs::write(&input, &bytes).unwrap();
        let s = [stroke("j", &page_key("pdf-4-0"), 2, &[(1.0, 1.0, 1.0)])];
        assert_eq!(annotate_pdf(&input, &s, &out).unwrap().strokes, 1);
        assert!(!std::fs::read(&out).unwrap().windows(7).any(|w| w == b"XRefSt_"), "renamed key written");
        let doc = Document::load(&out).unwrap();
        assert!(!doc.trailer.has(b"XRefStm"));
        assert_eq!(annots(&doc, (4, 0)).len(), 1);
        assert_eq!(doc.get_pages().len(), 2);
    }

    /// Drawn again onto a file that already has libreboox's annotations: no duplicates.
    #[test]
    fn reannotation_replaces_own_annotations() {
        let b = book();
        let k = b.key(1);
        let s = [stroke("r1", &k, 2, &[(1.0, 1.0, 1.0)]), stroke("r2", &k, 2, &[(9.0, 9.0, 1.0)])];
        annotate_pdf(&b.path(), &s, &b.out()).unwrap();
        let again = b.dir.path().join("again.pdf");
        annotate_pdf(&b.out(), &s, &again).unwrap();
        let doc = Document::load(&again).unwrap();
        let names: Vec<Vec<u8>> =
            annots(&doc, b.pages[0]).iter().map(|a| a.get(b"NM").unwrap().as_str().unwrap().to_vec()).collect();
        assert_eq!(names, [b"libreboox:r1".to_vec(), b"libreboox:r2".to_vec()]);
    }

    /// A page whose `/Annots` is not an array is left alone; its strokes count as unplaced.
    #[test]
    fn broken_annots_page_refused() {
        let b = book();
        let mut doc = Document::load(b.path()).unwrap();
        doc.get_dictionary_mut(b.pages[0]).unwrap().set("Annots", 5);
        doc.save(b.path()).unwrap();
        let s = [stroke("b1", &b.key(1), 2, &[(1.0, 1.0, 1.0)]), stroke("b2", &b.key(2), 2, &[(1.0, 1.0, 1.0)])];
        let r = annotate_pdf(&b.path(), &s, &b.out()).unwrap();
        assert_eq!(r, AnnotateReport { pages: 1, strokes: 1, unplaced: 1 });
        let doc = Document::load(b.out()).unwrap();
        assert_eq!(doc.get_dictionary(b.pages[0]).unwrap().get(b"Annots").unwrap().as_i64().unwrap(), 5);
    }
}
