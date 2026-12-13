//! Write-back: the tablet's strokes drawn into a book's PDF as ink annotations.
//!
//! Each stroke becomes one `/Annot` of `/Subtype /Ink` on its page (`/NM (libreboox:<id>)`, so a
//! reader can tell them apart and remove them), with an appearance stream drawn the way Alexandria's
//! `inkContent` does (`internal/boox/annotated_pdf.go`): round caps, a width that follows pressure,
//! the polyline split where the width changes, and a marker blended with `/BM /Darken`. Page
//! content streams and resources are never changed; the page dictionary only gains `/Annots`.
//!
//! Pages are found as NeoReader names them (Alexandria's `docs/boox-reader-notes.md`): the page
//! reference `pdf-<obj>-<gen>` (or `pdf-invalid-<index>`), keyed by the Java `String.hashCode` of
//! `{"pageReferenceId":"<ref>"}`. Points are PDF units in the page as displayed: crop box, top-left
//! origin, y down.
//!
//! The PDF is parsed and written only in the child `libreboox annotate` ([`run_child`]), started by
//! [`annotate`] with the limits of `libreboox extract` (see [`crate::ai::extract`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};

use lopdf::{Dictionary, Document, Object, ObjectId, Stream, StringFormat, dictionary};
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
    let rotate = inherited(doc, d, b"Rotate").and_then(|o| o.as_i64().ok()).unwrap_or(0).rem_euclid(360);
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

/// Appends `refs` to the page's `/Annots`. An indirect array is copied into the page, never changed
/// in place (another page might share it).
fn add_annots(doc: &mut Document, page: ObjectId, refs: Vec<ObjectId>) -> Result<(), AnnotateError> {
    let existing = doc.get_dictionary(page).ok().and_then(|d| d.get(b"Annots").ok()).cloned();
    let mut annots = match existing {
        Some(o) => match doc.dereference(&o) {
            Ok((_, Object::Array(a))) => a.clone(),
            _ => Vec::new(),
        },
        None => Vec::new(),
    };
    annots.extend(refs.into_iter().map(Object::Reference));
    doc.get_dictionary_mut(page).map_err(|_| AnnotateError("page is not a dictionary"))?.set("Annots", annots);
    Ok(())
}

/// Draws `strokes` into the PDF at `original` and writes the result to `out`, in this process.
/// Strokes whose page key names no page are counted as unplaced; when nothing is drawn, `out` is a
/// byte copy of the original. Blocking; the server uses [`annotate`].
pub fn annotate_pdf(original: &Path, strokes: &[Stroke], out: &Path) -> Result<AnnotateReport, AnnotateError> {
    let mut doc = Document::load(original).map_err(|_| AnnotateError("unreadable PDF"))?;
    if doc.is_encrypted() || doc.was_encrypted() {
        return Err(AnnotateError("encrypted PDF"));
    }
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
    for (i, list) in on_page {
        let page = pages[i];
        let geo = geometry(&doc, page)?;
        let refs: Vec<ObjectId> = list.iter().filter_map(|s| ink_annotation(&mut doc, page, &geo, s)).collect();
        if refs.is_empty() {
            continue;
        }
        report.pages += 1;
        report.strokes += refs.len();
        add_annots(&mut doc, page, refs)?;
    }
    let written = if report.strokes == 0 {
        std::fs::copy(original, out).map(|_| ()).map_err(|_| AnnotateError("cannot write the PDF"))
    } else {
        doc.save(out).map(|_| ()).map_err(|_| AnnotateError("cannot write the PDF"))
    };
    if written.is_err() {
        let _ = std::fs::remove_file(out);
    }
    written.map(|()| report)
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
    match tokio::time::timeout(runner.limit, run).await {
        Ok(Ok((buf, status))) if status.success() => serde_json::from_slice(&buf).ok(),
        Ok(_) => None,
        Err(_) => {
            let _ = child.kill().await;
            None
        }
    }
}

/// The hidden `libreboox annotate <input> <strokes.json> <out>` subcommand: limits itself as
/// `libreboox extract` does, draws the strokes and prints the [`AnnotateReport`] as JSON. Exit 0
/// on success, 2 on any failure (`out` removed). No logger is installed and nothing else is written.
pub fn run_child(input: &Path, strokes: &Path, out: &Path) -> ExitCode {
    if !extract::limit_child() {
        return ExitCode::from(EXIT_FAILED);
    }
    let work = || -> Option<AnnotateReport> {
        let strokes: Vec<Stroke> = serde_json::from_slice(&std::fs::read(strokes).ok()?).ok()?;
        // The parser may panic on a broken file; a panic is a failure.
        std::panic::catch_unwind(|| annotate_pdf(input, &strokes, out)).ok()?.ok()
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
}
