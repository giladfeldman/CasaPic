//! What Save, Revert and every other step that writes a photo keep: the untouched original, the
//! photo that happens to have its name, and all that a photo file holds besides its picture.
//! Every picture is made here, in temporary folders.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use casapic_core::save::{ORIGINALS, backup_of, install, is_saved, revert, save};
use casapic_core::tags::{self, Labels, revert_keeping_labels};
use casapic_core::{dates, export, files, meta, paths, recipe, sidecar, thumbs};
use exif::{Context, Field, In, Rational, Tag, Value};

type Img = image::RgbImage;

/// Pictures that differ clearly from each other.
fn picture(kind: u8) -> Img {
    Img::from_fn(96, 64, |x, y| match kind {
        0 => image::Rgb([(x * 2) as u8, (y * 3) as u8, 90]),
        1 => image::Rgb([(255 - x * 2) as u8, 40, (y * 3) as u8]),
        _ => image::Rgb([if (x / 16 + y / 16) % 2 == 0 { 230 } else { 20 }; 3]),
    })
}

fn jpeg(kind: u8) -> Vec<u8> {
    thumbs::encode_jpeg(&picture(kind), 92).unwrap()
}

fn seg(marker: u8, payload: &[u8]) -> Vec<u8> {
    [&[0xFF, marker][..], &((payload.len() + 2) as u16).to_be_bytes(), payload].concat()
}

const XMP_SIG: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
const TAKEN: &str = "2015:06:30 18:15:00";

fn exif_block(orientation: u16) -> Vec<u8> {
    let f = |tag, value| Field { tag, ifd_num: In::PRIMARY, value };
    let r = |a, b, c| Value::Rational(vec![Rational { num: a, denom: 1 }, Rational { num: b, denom: 1 }, Rational { num: c, denom: 1 }]);
    let fields = [
        f(Tag::Make, Value::Ascii(vec![b"Camera1".to_vec()])),
        f(Tag::Orientation, Value::Short(vec![orientation])),
        f(Tag::DateTimeOriginal, Value::Ascii(vec![TAKEN.into()])),
        f(Tag::GPSLatitudeRef, Value::Ascii(vec![b"N".to_vec()])),
        f(Tag::GPSLatitude, r(47, 16, 9)),
    ];
    let mut w = exif::experimental::Writer::new();
    fields.iter().for_each(|x| w.push_field(x));
    let mut out = std::io::Cursor::new(Vec::new());
    w.write(&mut out, true).unwrap();
    out.into_inner()
}

fn xmp() -> String {
    "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description rdf:about=\"\" \
     xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\" xmlns:tiff=\"http://ns.adobe.com/tiff/1.0/\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
     xmp:Rating=\"4\" tiff:Orientation=\"6\"><dc:subject><rdf:Bag><rdf:li>inside</rdf:li></rdf:Bag></dc:subject></rdf:Description></rdf:RDF></x:xmpmeta>"
        .into()
}

/// A real RGB profile, as Windows ships it.
fn profile() -> Vec<u8> {
    let root = std::env::var("SystemRoot").unwrap();
    std::fs::read(Path::new(&root).join("System32/spool/drivers/color/sRGB Color Space Profile.icm")).unwrap()
}

fn iptc_byline() -> Vec<u8> {
    let iptc = [&[0x1C, 2, 80, 0, 4][..], b"Anna"].concat();
    let mut p = [b"Photoshop 3.0\08BIM\x04\x04\0\0", &(iptc.len() as u32).to_be_bytes()[..], &iptc].concat();
    p.push(0);
    p
}

/// A JPEG with camera data, XMP, IPTC, a colour profile in two parts and a comment.
fn rich_jpeg(kind: u8, orientation: u16) -> Vec<u8> {
    let j = jpeg(kind);
    let icc = profile();
    let (a, b) = icc.split_at(icc.len() / 2);
    [
        &j[..2],
        &seg(0xE1, &[b"Exif\0\0", &exif_block(orientation)[..]].concat()),
        &seg(0xE1, &[XMP_SIG, xmp().as_bytes()].concat()),
        &seg(0xED, &iptc_byline()),
        &seg(0xE2, &[b"ICC_PROFILE\0\x01\x02", a].concat()),
        &seg(0xE2, &[b"ICC_PROFILE\0\x02\x02", b].concat()),
        &seg(0xFE, b"a comment"),
        &j[2..],
    ]
    .concat()
}

fn crc32(b: &[u8]) -> u32 {
    !b.iter().fold(!0u32, |mut c, x| {
        c ^= *x as u32;
        (0..8).for_each(|_| c = if c & 1 == 1 { 0xEDB88320 ^ (c >> 1) } else { c >> 1 });
        c
    })
}

fn png(kind: u8, rich: bool) -> Vec<u8> {
    use image::ImageEncoder;
    let img = picture(kind);
    let mut out = Vec::new();
    let mut enc = image::codecs::png::PngEncoder::new(&mut out);
    if rich {
        enc.set_icc_profile(profile()).unwrap();
    }
    enc.write_image(img.as_raw(), img.width(), img.height(), image::ExtendedColorType::Rgb8).unwrap();
    if rich {
        let chunk = |name: &[u8], data: &[u8]| {
            let body = [name, data].concat();
            [&(data.len() as u32).to_be_bytes()[..], &body, &crc32(&body).to_be_bytes()].concat()
        };
        let at = out.windows(4).position(|w| w == b"IDAT").unwrap() - 4;
        let more = [chunk(b"eXIf", &exif_block(1)), chunk(b"iTXt", &[b"XML:com.adobe.xmp\0\0\0\0\0", xmp().as_bytes()].concat())].concat();
        out.splice(at..at, more);
    }
    out
}

/// An uncompressed TIFF with camera data and XMP beside the picture's own fields.
fn tiff(kind: u8) -> Vec<u8> {
    let img = picture(kind);
    let f = |tag, value| Field { tag, ifd_num: In::PRIMARY, value };
    let short = |n: u16, v: &[u16]| f(Tag(Context::Tiff, n), Value::Short(v.to_vec()));
    let fields = [
        short(256, &[96]),
        short(257, &[64]),
        short(258, &[8, 8, 8]),
        short(259, &[1]),
        short(262, &[2]),
        short(277, &[3]),
        short(278, &[64]),
        f(Tag(Context::Tiff, 700), Value::Byte(xmp().into_bytes())),
        f(Tag(Context::Tiff, 33723), Value::Undefined(b"\x1C\x02\x50\0\x04Anna".to_vec(), 0)),
        f(Tag::Make, Value::Ascii(vec![b"Camera1".to_vec()])),
        f(Tag::DateTimeOriginal, Value::Ascii(vec![TAKEN.into()])),
        f(Tag::GPSLatitudeRef, Value::Ascii(vec![b"N".to_vec()])),
    ];
    let strips: [&[u8]; 1] = [img.as_raw()];
    let mut w = exif::experimental::Writer::new();
    fields.iter().for_each(|x| w.push_field(x));
    w.set_strips(&strips, In::PRIMARY);
    let mut out = std::io::Cursor::new(Vec::new());
    w.write(&mut out, true).unwrap();
    out.into_inner()
}

/// A one-pixel WebP with camera data and XMP.
fn webp() -> Vec<u8> {
    let vp8 = [
        0x30u8, 0x01, 0x00, 0x9d, 0x01, 0x2a, 0x01, 0x00, 0x01, 0x00, 0x0e, 0xc0, 0xfe, 0x25, 0xa4, 0x00, 0x03, 0x70, 0x00, 0x00, 0x00, 0x00,
    ];
    let chunk = |name: &[u8], data: &[u8]| {
        let mut c = [name, &(data.len() as u32).to_le_bytes()[..], data].concat();
        if data.len() % 2 == 1 {
            c.push(0);
        }
        c
    };
    let body = [
        b"WEBP".to_vec(),
        chunk(b"VP8X", &[0x0C, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
        chunk(b"VP8 ", &vp8),
        chunk(b"EXIF", &exif_block(1)),
        chunk(b"XMP ", xmp().as_bytes()),
    ]
    .concat();
    [b"RIFF", &(body.len() as u32).to_le_bytes()[..], &body].concat()
}

struct Dir(tempfile::TempDir);

impl Dir {
    fn new() -> Dir {
        Dir(tempfile::tempdir().unwrap())
    }
    fn path(&self) -> &Path {
        self.0.path()
    }
    fn put(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.path().join(name), bytes).unwrap();
    }
    fn get(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.path().join(name)).unwrap()
    }
    /// how many files below the originals folder hold exactly these bytes
    fn kept(&self, bytes: &[u8]) -> usize {
        fn all(d: &Path, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
                if e.path().is_dir() { all(&e.path(), out) } else { out.push(e.path()) }
            }
        }
        let mut v = Vec::new();
        all(&self.path().join(ORIGINALS), &mut v);
        v.iter().filter(|p| std::fs::read(p).unwrap() == bytes).count()
    }
    fn no_leftovers(&self) {
        let names: Vec<String> = std::fs::read_dir(self.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into()).collect();
        assert!(!names.iter().any(|n| n.contains(".casapic-")), "{names:?}");
    }
}

fn bw() -> Vec<recipe::Op> {
    recipe::parse("bw=1;")
}

fn labels(tags: &[&str], caption: &str) -> Labels {
    Labels { tags: tags.iter().map(|t| t.to_string()).collect(), caption: caption.into() }
}

fn exif_of(bytes: &[u8]) -> exif::Exif {
    exif::Reader::new().read_from_container(&mut std::io::Cursor::new(bytes)).expect("camera data")
}

fn assert_camera_data(bytes: &[u8]) {
    let m = meta::from_bytes(bytes);
    assert_eq!(m.taken, dates::parse(TAKEN.as_bytes()), "date");
    assert_eq!(m.camera.as_deref(), Some("Camera1"), "camera");
    assert_eq!(m.orientation, 1, "upright");
    assert!(exif_of(bytes).get_field(Tag::GPSLatitudeRef, In::PRIMARY).is_some(), "GPS");
}

fn has(bytes: &[u8], what: &[u8]) -> bool {
    bytes.windows(what.len()).any(|w| w == what)
}

fn icc_of(jpeg: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 2;
    while jpeg[i + 1] != 0xDA {
        let len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
        if let Some(p) = jpeg[i + 4..i + 2 + len].strip_prefix(b"ICC_PROFILE\0") {
            out.extend_from_slice(&p[2..]);
        }
        i += 2 + len;
    }
    out
}

// ---------- tags and captions ----------

#[test]
fn save_keeps_tags_and_caption_and_revert_does_too() {
    let d = Dir::new();
    let with = tags::write(&jpeg(0), &labels(&["beach", "Zürich"], "At the lake")).unwrap();
    d.put("a.jpg", &with);
    save(d.path(), "a.jpg", 1, &bw()).unwrap();
    assert_eq!(tags::of_file(d.path(), "a.jpg").unwrap(), labels(&["beach", "Zürich"], "At the lake"));
    assert!(revert_keeping_labels(d.path(), "a.jpg").unwrap());
    assert_eq!(d.get("a.jpg"), with, "the original, byte for byte");
    assert!(!is_saved(d.path(), "a.jpg"));
}

#[test]
fn tags_given_between_the_original_and_save_survive_both() {
    let d = Dir::new();
    d.put("a.jpg", &jpeg(0));
    tags::change(d.path(), "a.jpg", |l| *l = labels(&["sea"], "Waves")).unwrap();
    save(d.path(), "a.jpg", 1, &bw()).unwrap();
    assert_eq!(tags::of_file(d.path(), "a.jpg").unwrap(), labels(&["sea"], "Waves"));
    assert!(revert_keeping_labels(d.path(), "a.jpg").unwrap());
    assert_eq!(tags::of_file(d.path(), "a.jpg").unwrap(), labels(&["sea"], "Waves"));
    assert_eq!(std::fs::read(backup_of(d.path(), "a.jpg")).unwrap(), jpeg(0), "the untouched original stays kept");
    // tags taken away after Save stay away
    save(d.path(), "a.jpg", 1, &bw()).unwrap();
    tags::change(d.path(), "a.jpg", |l| *l = labels(&[], "")).unwrap();
    assert!(revert_keeping_labels(d.path(), "a.jpg").unwrap());
    assert_eq!(d.get("a.jpg"), jpeg(0));
}

#[test]
fn photos_that_are_not_jpeg_keep_tags_and_caption_through_save_and_revert() {
    for (name, bytes) in [("p.png", png(0, false)), ("p.tif", tiff(0))] {
        let d = Dir::new();
        d.put(name, &bytes);
        tags::change(d.path(), name, |l| *l = labels(&["beach", "sea"], "Lake")).unwrap();
        save(d.path(), name, 1, &bw()).unwrap();
        let l = tags::of_file(d.path(), name).unwrap();
        assert!(["beach", "sea"].iter().all(|t| l.tags.iter().any(|x| x == t)) && l.caption == "Lake", "{name}: {l:?}");
        // a change after Save is what counts
        tags::change(d.path(), name, |l| l.tags.retain(|t| t != "sea")).unwrap();
        assert!(!tags::of_file(d.path(), name).unwrap().tags.contains(&"sea".to_string()), "{name}");
        assert!(revert_keeping_labels(d.path(), name).unwrap());
        assert_eq!(d.get(name), bytes, "{name}: byte for byte");
        let l = tags::of_file(d.path(), name).unwrap();
        assert!(l.tags.contains(&"beach".to_string()) && !l.tags.contains(&"sea".to_string()) && l.caption == "Lake", "{name}: {l:?}");
    }
}

// ---------- everything else in the file ----------

#[test]
fn save_keeps_camera_data_of_a_jpeg() {
    let d = Dir::new();
    d.put("a.jpg", &rich_jpeg(0, 6));
    save(d.path(), "a.jpg", 6, &bw()).unwrap();
    assert_camera_data(&d.get("a.jpg"));
}

#[test]
fn save_keeps_xmp_iptc_and_comments_of_a_jpeg() {
    let d = Dir::new();
    d.put("a.jpg", &rich_jpeg(0, 6));
    save(d.path(), "a.jpg", 6, &bw()).unwrap();
    let f = d.get("a.jpg");
    assert!(has(&f, b"xmp:Rating=\"4\""), "XMP");
    assert!(has(&f, b"tiff:Orientation=\"1\""), "upright in the XMP too");
    assert!(has(&f, b"\x1C\x02\x50\x00\x04Anna"), "IPTC");
    assert!(has(&f, b"a comment"));
}

#[test]
fn save_keeps_the_colour_profile() {
    for (name, bytes) in [("a.jpg", rich_jpeg(0, 1)), ("a.png", png(0, true))] {
        let d = Dir::new();
        d.put(name, &bytes);
        save(d.path(), name, 1, &bw()).unwrap();
        assert!(icc_of(&d.get(name)) == profile(), "{name}");
    }
}

#[test]
fn save_keeps_camera_data_and_xmp_of_png_tiff_and_webp() {
    for (name, bytes) in [("a.png", png(0, true)), ("a.tif", tiff(0)), ("a.webp", webp())] {
        let d = Dir::new();
        d.put(name, &bytes);
        save(d.path(), name, 1, &bw()).unwrap_or_else(|e| panic!("{name}: {e:#}"));
        let f = d.get(name);
        assert_camera_data(&f);
        assert!(has(&f, b"xmp:Rating=\"4\""), "{name}: XMP");
        assert_eq!(tags::read(&f).tags, ["inside"], "{name}");
        assert!(revert_keeping_labels(d.path(), name).unwrap());
        assert_eq!(d.get(name), bytes, "{name}: byte for byte");
    }
}

#[test]
fn an_export_keeps_all_of_it_too() {
    let d = Dir::new();
    d.put("a.jpg", &rich_jpeg(0, 6));
    let opt = export::ExportOptions { max_edge: Some(48), quality: 85 };
    let f = std::fs::read(export::export(&d.path().join("a.jpg"), 6, &bw(), &d.path().join("out"), &opt).unwrap()).unwrap();
    assert_camera_data(&f);
    assert!(has(&f, b"xmp:Rating=\"4\"") && icc_of(&f) == profile());
    assert_eq!(tags::read(&f).tags, ["inside"]);
}

#[test]
fn a_tag_keeps_photoshop_data_that_spans_two_segments() {
    let d = Dir::new();
    let big = vec![7u8; 90_000];
    let data = [b"8BIM\x07\xD0\0\0", &(big.len() as u32).to_be_bytes()[..], &big].concat();
    let j = jpeg(0);
    let parts: Vec<Vec<u8>> = data.chunks(60_000).map(|c| seg(0xED, &[b"Photoshop 3.0\0", c].concat())).collect();
    d.put("a.jpg", &[&j[..2], &parts.concat(), &j[2..]].concat());
    tags::change(d.path(), "a.jpg", |l| l.tags.push("x".into())).unwrap();
    let f = d.get("a.jpg");
    assert_eq!(tags::read(&f).tags, ["x"]);
    assert!(f.iter().filter(|b| **b == 7).count() >= big.len());
}

#[test]
fn a_photo_without_a_camera_date_keeps_its_file_date() {
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_300_000_000);
    let set = |p: &Path| std::fs::File::options().write(true).open(p).unwrap().set_modified(old).unwrap();
    let date = |p: &Path| std::fs::metadata(p).unwrap().modified().unwrap();
    for name in ["a.jpg", "a.png"] {
        let d = Dir::new();
        d.put(name, &if name == "a.jpg" { jpeg(0) } else { png(0, false) });
        let p = d.path().join(name);
        set(&p);
        save(d.path(), name, 1, &bw()).unwrap();
        assert!(date(&p).duration_since(old).unwrap() <= Duration::from_secs(1), "{name}: Save");
        tags::change(d.path(), name, |l| l.tags.push("x".into())).unwrap();
        assert!(date(&p).duration_since(old).unwrap() <= Duration::from_secs(2), "{name}: tag");
        revert_keeping_labels(d.path(), name).unwrap();
        assert!(date(&p).duration_since(old).unwrap() <= Duration::from_secs(1), "{name}: Revert");
    }
}

// ---------- another photo under the same name ----------

/// `a.jpg` was saved, then another photo took its name.
fn name_taken_over() -> Dir {
    let d = Dir::new();
    d.put("a.jpg", &jpeg(0));
    save(d.path(), "a.jpg", 1, &bw()).unwrap();
    d.put("a.jpg", &jpeg(1));
    d
}

#[test]
fn revert_never_puts_an_original_over_another_photo() {
    for keep_labels in [false, true] {
        let d = name_taken_over();
        assert!(!is_saved(d.path(), "a.jpg"), "nothing to revert for this photo");
        let r = if keep_labels { revert_keeping_labels(d.path(), "a.jpg") } else { revert(d.path(), "a.jpg") };
        assert!(r.is_err());
        assert_eq!(d.get("a.jpg"), jpeg(1));
        assert_eq!(d.kept(&jpeg(0)), 1);
    }
}

#[test]
fn every_change_of_another_photo_keeps_its_own_original() {
    type Change = fn(&Path);
    let changes: [(&str, Change); 4] = [
        ("save", |d| save(d, "a.jpg", 1, &bw()).unwrap()),
        ("tag", |d| assert!(tags::change(d, "a.jpg", |l| l.tags.push("x".into())).unwrap())),
        ("date", |d| assert!(dates::adjust(d, "a.jpg", dates::Change::Set(1_000_000_000), 0).unwrap())),
        ("install", |d| assert!(install(d, "a.jpg", &jpeg(2)).unwrap())),
    ];
    for (what, change) in changes {
        let d = name_taken_over();
        change(d.path());
        assert_eq!((d.kept(&jpeg(1)), d.kept(&jpeg(0))), (1, 1), "{what}: both originals are kept");
        assert!(is_saved(d.path(), "a.jpg"), "{what}");
        assert!(revert(d.path(), "a.jpg").unwrap(), "{what}");
        assert_eq!(d.get("a.jpg"), jpeg(1), "{what}: its own original comes back");
        assert_eq!(d.kept(&jpeg(0)), 1, "{what}");
    }
}

#[test]
fn an_original_of_another_photo_does_not_travel() {
    let d = name_taken_over();
    let to = d.path().join("to");
    std::fs::create_dir(&to).unwrap();
    assert_eq!(files::transfer_photo(d.path(), "a.jpg", &to, true).unwrap(), "a.jpg");
    assert!(!backup_of(&to, "a.jpg").exists(), "copy");
    assert_eq!(files::rename_photo(d.path(), "a.jpg", "b.jpg").unwrap(), "b.jpg");
    assert!(!backup_of(d.path(), "b.jpg").exists(), "rename");
    assert_eq!(d.kept(&jpeg(0)), 1);
    assert_eq!(d.get("b.jpg"), jpeg(1));
}

#[test]
fn a_photo_takes_its_original_along_and_revert_works_there() {
    let d = Dir::new();
    d.put("a.jpg", &jpeg(0));
    save(d.path(), "a.jpg", 1, &bw()).unwrap();
    let to = d.path().join("to");
    std::fs::create_dir(&to).unwrap();
    files::transfer_photo(d.path(), "a.jpg", &to, true).unwrap();
    files::rename_photo(d.path(), "a.jpg", "b.jpg").unwrap();
    files::rename_photo(d.path(), "b.jpg", "B.jpg").unwrap();
    for (dir, name) in [(to.as_path(), "a.jpg"), (d.path(), "B.jpg")] {
        assert!(is_saved(dir, name));
        assert!(revert(dir, name).unwrap());
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), jpeg(0));
    }
}

#[test]
fn notes_of_an_absent_photo_are_kept_when_another_takes_its_name() {
    let d = Dir::new();
    let to = d.path().join("to");
    std::fs::create_dir(&to).unwrap();
    d.put("a.jpg", &jpeg(0));
    sidecar::update(&to, "a.jpg", |e| e.set("caption", "Away")).unwrap();
    files::transfer_photo(d.path(), "a.jpg", &to, false).unwrap();
    let ini = || std::fs::read_to_string(sidecar::path_for(&to)).unwrap();
    assert!(ini().contains("caption=Away"));
    assert_eq!(sidecar::read(&to).get("a.jpg"), None, "and they are not the new photo's");
    // a new file made by CasaPic
    sidecar::update(&to, "new.jpg", |e| e.filters = "sepia=1;".into()).unwrap();
    paths::write_unused(&to, "new", "jpg", &jpeg(1)).unwrap();
    assert_eq!(sidecar::read(&to).get("new.jpg"), None);
    assert!(ini().contains("filters=sepia=1;"));
}

// ---------- changes by other programs ----------

#[test]
fn text_changed_by_another_program_does_not_lose_the_original() {
    let d = Dir::new();
    d.put("a.jpg", &jpeg(0));
    save(d.path(), "a.jpg", 1, &bw()).unwrap();
    // another program writes a comment; the picture is the same
    let f = d.get("a.jpg");
    let theirs = [&f[..2], &seg(0xFE, b"rated"), &f[2..]].concat();
    d.put("a.jpg", &theirs);
    assert!(is_saved(d.path(), "a.jpg"));
    assert!(revert(d.path(), "a.jpg").unwrap());
    assert_eq!(d.get("a.jpg"), jpeg(0));
    assert_eq!(d.kept(&theirs), 1, "what the other program wrote is kept");
}

#[test]
fn a_photo_damaged_after_save_can_still_go_back() {
    let d = Dir::new();
    d.put("a.jpg", &jpeg(0));
    save(d.path(), "a.jpg", 1, &bw()).unwrap();
    let f = d.get("a.jpg");
    d.put("a.jpg", &f[..f.len() / 2]);
    assert!(is_saved(d.path(), "a.jpg"));
    assert!(revert_keeping_labels(d.path(), "a.jpg").unwrap());
    assert_eq!(d.get("a.jpg"), jpeg(0));
}

// ---------- originals kept by 0.1.0 and 0.1.1 ----------

/// What those versions left after a Save: the original under the photo's name, its recipe in
/// the notes, and a photo without tags.
fn old_store(original: &[u8], recipes: &[&str]) -> Dir {
    use casapic_core::render::{self, Img as Work};
    let d = Dir::new();
    let store = d.path().join(ORIGINALS);
    std::fs::create_dir(&store).unwrap();
    std::fs::write(store.join("a.jpg"), original).unwrap();
    let mut now = original.to_vec();
    for r in recipes {
        let img = image::load_from_memory(&now).unwrap().to_rgb8();
        let out = render::apply_scaled(&Work::from_rgb8(&img), &recipe::parse(r), 1.0).to_rgb8();
        now = thumbs::encode_jpeg(&out, 95).unwrap();
    }
    d.put("a.jpg", &now);
    sidecar::update(&store, "a.jpg", |e| e.filters = recipes.concat()).unwrap();
    d
}

#[test]
fn an_old_store_still_reverts_and_brings_the_tags_back() {
    let original = tags::write(&jpeg(0), &labels(&["beach"], "Lake")).unwrap();
    for recipes in [&["bw=1;"][..], &["bw=1;", "sepia=1;"]] {
        let d = old_store(&original, recipes);
        let edited = d.get("a.jpg");
        assert!(is_saved(d.path(), "a.jpg"));
        assert!(revert_keeping_labels(d.path(), "a.jpg").unwrap());
        assert_eq!(d.get("a.jpg"), original, "{recipes:?}");
        assert_eq!(d.kept(&edited), 1, "without proof, the replaced photo is kept");
    }
}

#[test]
fn an_old_store_is_carried_on_by_save_tags_and_move() {
    let original = tags::write(&jpeg(0), &labels(&["beach"], "Lake")).unwrap();
    let d = old_store(&original, &["bw=1;"]);
    tags::change(d.path(), "a.jpg", |l| l.tags.push("sea".into())).unwrap();
    save(d.path(), "a.jpg", 1, &recipe::parse("sepia=1;")).unwrap();
    assert_eq!(std::fs::read(backup_of(d.path(), "a.jpg")).unwrap(), original);
    files::rename_photo(d.path(), "a.jpg", "b.jpg").unwrap();
    assert!(revert_keeping_labels(d.path(), "b.jpg").unwrap());
    let l = tags::of_file(d.path(), "b.jpg").unwrap();
    assert_eq!((l.tags.contains(&"beach".into()), l.tags.contains(&"sea".into()), l.caption.as_str()), (true, true, "Lake"));
}

#[test]
fn an_old_store_with_only_a_tag_reverts() {
    let d = Dir::new();
    d.put("a.jpg", &tags::write(&jpeg(0), &labels(&["x"], "")).unwrap());
    std::fs::create_dir(d.path().join(ORIGINALS)).unwrap();
    std::fs::write(backup_of(d.path(), "a.jpg"), jpeg(0)).unwrap();
    assert!(is_saved(d.path(), "a.jpg"));
    assert!(revert_keeping_labels(d.path(), "a.jpg").unwrap());
    assert_eq!(tags::of_file(d.path(), "a.jpg").unwrap().tags, ["x"]);
}

#[test]
fn an_old_original_of_another_photo_is_recognised() {
    for recipes in [&["bw=1;"][..], &[]] {
        let d = old_store(&jpeg(0), recipes);
        d.put("a.jpg", &jpeg(1));
        assert!(!is_saved(d.path(), "a.jpg"));
        assert!(revert(d.path(), "a.jpg").is_err());
        assert_eq!(d.get("a.jpg"), jpeg(1));
        save(d.path(), "a.jpg", 1, &bw()).unwrap();
        assert_eq!((d.kept(&jpeg(1)), d.kept(&jpeg(0))), (1, 1));
        assert!(revert(d.path(), "a.jpg").unwrap());
        assert_eq!(d.get("a.jpg"), jpeg(1));
    }
}

// ---------- failures half way ----------

fn hold(p: &Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().read(true).share_mode(1).open(p).unwrap() // others may read, not replace
}

#[test]
fn save_that_cannot_write_the_notes_changes_nothing_and_says_so() {
    let d = Dir::new();
    d.put("a.jpg", &jpeg(0));
    sidecar::update(d.path(), "a.jpg", |e| e.filters = "bw=1;".into()).unwrap();
    let held = hold(&sidecar::path_for(d.path()));
    assert!(save(d.path(), "a.jpg", 1, &bw()).is_err());
    drop(held);
    assert_eq!(d.get("a.jpg"), jpeg(0));
    assert_eq!(sidecar::read(d.path())["a.jpg"].filters, "bw=1;");
    assert!(!d.path().join(ORIGINALS).exists());
    d.no_leftovers();
}

#[test]
fn a_photo_that_cannot_be_replaced_stays_as_it_is() {
    for taken_over in [false, true] {
        let d = if taken_over { name_taken_over() } else { Dir::new() };
        d.put("a.jpg", &jpeg(1));
        let held = hold(&d.path().join("a.jpg"));
        assert!(save(d.path(), "a.jpg", 1, &bw()).is_err());
        drop(held);
        assert_eq!(d.get("a.jpg"), jpeg(1));
        assert_eq!(d.kept(&jpeg(0)), taken_over as usize);
        assert_eq!(backup_of(d.path(), "a.jpg").exists(), taken_over);
        assert!(!is_saved(d.path(), "a.jpg"));
        d.no_leftovers();
    }
}

#[test]
fn a_stop_between_the_steps_leaves_a_state_that_goes_on() {
    // the original has its second name, the photo is not replaced yet
    let d = Dir::new();
    d.put("a.jpg", &jpeg(0));
    std::fs::create_dir(d.path().join(ORIGINALS)).unwrap();
    std::fs::hard_link(d.path().join("a.jpg"), backup_of(d.path(), "a.jpg")).unwrap();
    save(d.path(), "a.jpg", 1, &bw()).unwrap();
    assert_eq!(std::fs::read(backup_of(d.path(), "a.jpg")).unwrap(), jpeg(0));
    assert!(revert(d.path(), "a.jpg").unwrap());
    assert_eq!(d.get("a.jpg"), jpeg(0));
    // 0.1.1 moved the original first: the photo itself can be missing
    let d = old_store(&jpeg(0), &["bw=1;"]);
    std::fs::remove_file(d.path().join("a.jpg")).unwrap();
    assert!(revert(d.path(), "a.jpg").unwrap());
    assert_eq!(d.get("a.jpg"), jpeg(0));
}

#[test]
fn the_photo_is_never_missing_while_it_is_replaced() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let d = Dir::new();
    let (stop, missing) = (AtomicBool::new(false), AtomicUsize::new(0));
    let p = d.path().join("a.jpg");
    d.put("a.jpg", b"0");
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                if std::fs::symlink_metadata(&p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
                    missing.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        for i in 0..150 {
            assert!(install(d.path(), "a.jpg", format!("new {i}").as_bytes()).unwrap());
            assert!(revert(d.path(), "a.jpg").unwrap());
        }
        stop.store(true, Ordering::Relaxed);
    });
    assert_eq!(missing.into_inner(), 0);
}

#[test]
fn two_first_changes_at_once_keep_the_true_original() {
    for round in 0..40 {
        let d = Dir::new();
        d.put("a.jpg", &jpeg(0));
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            for i in 0..2u8 {
                let (d, start) = (&d, &start);
                s.spawn(move || {
                    start.wait();
                    install(d.path(), "a.jpg", &[b'n', i]).unwrap();
                });
            }
        });
        assert_eq!(std::fs::read(backup_of(d.path(), "a.jpg")).unwrap(), jpeg(0), "round {round}");
    }
}

#[test]
fn notes_after_a_byte_order_mark_survive_a_change() {
    let d = Dir::new();
    std::fs::write(sidecar::path_for(d.path()), "\u{feff}[a.jpg]\r\nstar=yes\r\n").unwrap();
    sidecar::update(d.path(), "b.jpg", |e| e.star = true).unwrap();
    assert!(sidecar::read(d.path())["a.jpg"].star);
}

// ---------- found in review ----------

#[test]
fn a_photo_renamed_by_capitals_outside_casapic_keeps_its_original() {
    let d = Dir::new();
    d.put("a.jpg", &jpeg(0));
    save(d.path(), "a.jpg", 1, &bw()).unwrap();
    std::fs::rename(d.path().join("a.jpg"), d.path().join("A.jpg")).unwrap();
    assert!(is_saved(d.path(), "A.jpg"));
    save(d.path(), "A.jpg", 1, &recipe::parse("sepia=1;")).unwrap();
    assert!(revert(d.path(), "A.jpg").unwrap());
    assert_eq!(d.get("A.jpg"), jpeg(0));
    assert!(!d.path().join(ORIGINALS).exists());
}

#[test]
fn a_save_that_cannot_move_the_other_original_keeps_its_notes() {
    let d = name_taken_over();
    let edited = {
        let e = Dir::new();
        e.put("a.jpg", &jpeg(0));
        save(e.path(), "a.jpg", 1, &bw()).unwrap();
        e.get("a.jpg")
    };
    let held = hold(&backup_of(d.path(), "a.jpg"));
    assert!(save(d.path(), "a.jpg", 1, &bw()).is_err());
    drop(held);
    assert_eq!(d.get("a.jpg"), jpeg(1));
    // the first photo comes back, and its original is still known as its own
    d.put("a.jpg", &edited);
    assert!(is_saved(d.path(), "a.jpg") && revert(d.path(), "a.jpg").unwrap());
    assert_eq!(d.get("a.jpg"), jpeg(0));
}

#[test]
fn a_damaged_original_never_replaces_the_photo() {
    let d = Dir::new();
    d.put("a.jpg", &jpeg(0));
    save(d.path(), "a.jpg", 1, &bw()).unwrap();
    let edited = d.get("a.jpg");
    std::fs::write(backup_of(d.path(), "a.jpg"), &jpeg(0)[..900]).unwrap();
    assert!(revert(d.path(), "a.jpg").is_err());
    assert!(revert_keeping_labels(d.path(), "a.jpg").is_err());
    assert_eq!(d.get("a.jpg"), edited);
}

#[test]
fn a_changed_original_that_still_opens_does_not_cost_the_photo() {
    for keep_labels in [false, true] {
        let d = Dir::new();
        d.put("a.jpg", &jpeg(0));
        save(d.path(), "a.jpg", 1, &bw()).unwrap();
        let edited = d.get("a.jpg");
        std::fs::write(backup_of(d.path(), "a.jpg"), jpeg(2)).unwrap();
        let done = if keep_labels { revert_keeping_labels(d.path(), "a.jpg") } else { revert(d.path(), "a.jpg") };
        assert!(done.unwrap());
        assert_eq!(d.kept(&edited), 1, "the photo is kept");
    }
}

#[test]
fn an_old_original_without_an_end_marker_still_reverts() {
    let j = jpeg(0);
    let d = old_store(&j, &["bw=1;"]);
    let cut = &j[..j.len() - 2];
    std::fs::write(backup_of(d.path(), "a.jpg"), cut).unwrap();
    assert!(is_saved(d.path(), "a.jpg") && revert(d.path(), "a.jpg").unwrap());
    assert_eq!(d.get("a.jpg"), cut);
}

#[test]
fn notes_are_found_after_a_rename_by_capitals_outside_casapic() {
    let set = || {
        let d = Dir::new();
        d.put("a.png", &png(0, false));
        tags::change(d.path(), "a.png", |l| *l = labels(&["beach"], "Lake")).unwrap();
        std::fs::rename(d.path().join("a.png"), d.path().join("A.png")).unwrap();
        d
    };
    let want = labels(&["beach"], "Lake");
    let d = set();
    assert_eq!(tags::of_file(d.path(), "A.png").unwrap(), want);
    save(d.path(), "A.png", 1, &bw()).unwrap();
    assert_eq!(tags::read(&d.get("A.png")), want);
    // and the list of photos shows them
    let d = set();
    let db = casapic_core::db::Db::open_in_memory().unwrap();
    casapic_core::scan::scan_folder(&db, d.path(), &d.path().to_string_lossy()).unwrap();
    let shown = db.photos(db.folders().unwrap()[0].id).unwrap();
    assert_eq!((shown[0].name.as_str(), &shown[0].tags), ("A.png", &want.tags));
    sidecar::update(d.path(), "A.png", |e| e.star = true).unwrap();
    assert_eq!(sidecar::read(d.path()).len(), 1);
    let d = set();
    files::rename_photo(d.path(), "A.png", "b.png").unwrap();
    assert_eq!(tags::of_file(d.path(), "b.png").unwrap(), want);
    let d = set();
    casapic_core::save::write_as(&d.path().join("A.png"), &jpeg(1)).unwrap();
    assert!(tags::of_file(d.path(), "A.png").unwrap().tags.is_empty(), "another picture starts without them");
}

#[test]
fn a_saved_photo_does_not_announce_a_video_or_map_it_lacks() {
    let x = xmp()
        .replace("xmp:Rating", "GCamera:MotionPhoto=\"1\" GCamera:MicroVideoOffset='77' hdrgm:Version=\"1.0\" xmp:Rating")
        .replace("<dc:subject>", "<Container:Directory><rdf:Seq><rdf:li>VIDEO</rdf:li></rdf:Seq></Container:Directory><hdrgm:GainMapMax>3</hdrgm:GainMapMax><GCamera:MotionPhotoVersion/><dc:subject>");
    let j = jpeg(0);
    let d = Dir::new();
    d.put("a.jpg", &[&j[..2], &seg(0xE1, &[XMP_SIG, x.as_bytes()].concat()), &j[2..]].concat());
    save(d.path(), "a.jpg", 1, &bw()).unwrap();
    let out = d.get("a.jpg");
    for what in [&b"MotionPhoto"[..], b"MicroVideo", b"hdrgm", b"VIDEO", b"Directory"] {
        assert!(!has(&out, what), "{}", String::from_utf8_lossy(what));
    }
    assert!(has(&out, b"xmp:Rating=\"4\""));
    assert_eq!(tags::read(&out).tags, ["inside"]);
}

#[test]
fn a_stop_while_an_old_photo_is_saved_again_leaves_it_known() {
    let d = old_store(&jpeg(0), &["bw=1;"]);
    let before = d.get("a.jpg");
    save(d.path(), "a.jpg", 1, &recipe::parse("sepia=1;")).unwrap();
    let ini = std::fs::read_to_string(sidecar::path_for(&d.path().join(ORIGINALS))).unwrap();
    assert!(!ini.contains(','), "after the change only the present state is on record: {ini}");
    // while it runs, both are: stop it at its last step and look
    let d = old_store(&jpeg(0), &["bw=1;"]);
    let held = hold(&d.path().join("a.jpg"));
    let store = sidecar::path_for(&d.path().join(ORIGINALS));
    let seen = std::thread::scope(|s| {
        let t = s.spawn(|| save(d.path(), "a.jpg", 1, &recipe::parse("sepia=1;")));
        let mut seen = false;
        while !t.is_finished() {
            seen |= std::fs::read_to_string(&store).is_ok_and(|i| i.lines().any(|l| l.starts_with("saved=") && l.contains(',')));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(t.join().unwrap().is_err());
        seen
    });
    drop(held);
    assert!(seen);
    assert_eq!(d.get("a.jpg"), before);
    assert!(revert(d.path(), "a.jpg").unwrap());
}

#[test]
fn a_write_protected_photo_is_saved_and_reverted() {
    let d = Dir::new();
    d.put("a.jpg", &jpeg(0));
    let p = d.path().join("a.jpg");
    let protect = |on| {
        let mut x = std::fs::metadata(&p).unwrap().permissions();
        x.set_readonly(on);
        std::fs::set_permissions(&p, x).unwrap();
    };
    protect(true);
    save(d.path(), "a.jpg", 1, &bw()).unwrap();
    tags::change(d.path(), "a.jpg", |l| l.tags.push("x".into())).unwrap();
    assert!(revert(d.path(), "a.jpg").unwrap());
    assert_eq!(d.get("a.jpg"), jpeg(0));
    protect(false);
}

#[test]
fn pictures_of_the_unedited_photo_do_not_stay_in_the_file() {
    // a preview as the second directory, one in the XMP, and the XMP overflow part
    let small = thumbs::encode_jpeg(&Img::from_pixel(8, 8, image::Rgb([1, 2, 3])), 80).unwrap();
    let mut t = exif_block(1);
    let ifd1 = t.len() as u32;
    let entry = |tag: u16, v: u32| [&tag.to_le_bytes()[..], &4u16.to_le_bytes(), &1u32.to_le_bytes(), &v.to_le_bytes()].concat();
    let n = u16::from_le_bytes([t[8], t[9]]) as usize;
    t[10 + n * 12..14 + n * 12].copy_from_slice(&ifd1.to_le_bytes());
    let body = [&2u16.to_le_bytes()[..], &entry(0x0201, ifd1 + 30), &entry(0x0202, small.len() as u32), &[0; 4], &small].concat();
    t.extend(body);
    let x = xmp().replace("<dc:subject>", "<xmp:Thumbnails>PREVIEW</xmp:Thumbnails><dc:subject>").replace("xmp:Rating", "xmpNote:HasExtendedXMP=\"0123\" xmp:Rating");
    let j = jpeg(0);
    let f = [
        &j[..2],
        &seg(0xE1, &[b"Exif\0\0", &t[..]].concat()),
        &seg(0xE1, &[XMP_SIG, x.as_bytes()].concat()),
        &seg(0xE1, b"http://ns.adobe.com/xmp/extension/\0OVERFLOW"),
        &j[2..],
    ]
    .concat();
    assert_eq!(meta::from_bytes(&f).preview.as_deref(), Some(&small[..]), "the test photo has a preview");
    let d = Dir::new();
    d.put("a.jpg", &f);
    save(d.path(), "a.jpg", 1, &bw()).unwrap();
    let out = d.get("a.jpg");
    for what in [&small[..], b"PREVIEW", b"OVERFLOW", b"HasExtendedXMP"] {
        assert!(!has(&out, what));
    }
    assert_camera_data(&out);
    assert!(has(&out, b"xmp:Rating=\"4\""));
    assert_eq!(tags::read(&out).tags, ["inside"]);
}

#[test]
fn camera_data_without_a_closing_link_is_not_overwritten() {
    // one directory with one text, which stands where the link should be
    let t = [b"II*\0\x08\0\0\0\x01\0\x0F\x01\x02\0\x0B\0\0\0".as_slice(), &22u32.to_le_bytes(), b"CasaPicLab\0"].concat();
    let j = jpeg(0);
    let d = Dir::new();
    d.put("a.jpg", &[&j[..2], &seg(0xE1, &[b"Exif\0\0", &t[..]].concat()), &j[2..]].concat());
    save(d.path(), "a.jpg", 1, &bw()).unwrap();
    assert!(has(&d.get("a.jpg"), b"CasaPicLab"));
}

#[test]
fn text_of_png_and_iptc_of_tiff_photos_is_kept() {
    let p = png(0, false);
    let body = b"tEXtAuthor\0Ann\xE9";
    let chunk = [&(body.len() as u32 - 4).to_be_bytes()[..], body, &crc32(body).to_be_bytes()].concat();
    let d = Dir::new();
    d.put("a.png", &[&p[..33], &chunk, &p[33..]].concat());
    save(d.path(), "a.png", 1, &bw()).unwrap();
    assert!(has(&d.get("a.png"), "Author: Anné".as_bytes()));
    d.put("a.tif", &tiff(0));
    save(d.path(), "a.tif", 1, &bw()).unwrap();
    assert!(has(&d.get("a.tif"), b"\x1C\x02\x50\x00\x04Anna"));
}

#[test]
fn the_noted_picture_size_is_the_new_one() {
    let f = |tag, v| Field { tag, ifd_num: In::PRIMARY, value: Value::Long(vec![v]) };
    let fields = [f(Tag::PixelXDimension, 96), f(Tag::PixelYDimension, 64)];
    let mut w = exif::experimental::Writer::new();
    fields.iter().for_each(|x| w.push_field(x));
    let mut t = std::io::Cursor::new(Vec::new());
    w.write(&mut t, false).unwrap();
    let j = jpeg(0);
    let d = Dir::new();
    d.put("a.jpg", &[&j[..2], &seg(0xE1, &[b"Exif\0\0", &t.into_inner()[..]].concat()), &j[2..]].concat());
    let opt = export::ExportOptions { max_edge: Some(48), quality: 85 };
    let out = std::fs::read(export::export(&d.path().join("a.jpg"), 1, &bw(), &d.path().join("out"), &opt).unwrap()).unwrap();
    let ex = exif_of(&out);
    let v = |t| ex.get_field(t, In::PRIMARY).unwrap().value.get_uint(0);
    assert_eq!((v(Tag::PixelXDimension), v(Tag::PixelYDimension)), (Some(48), Some(32)));
}

/// Run by hand to carry a store made by one version of CasaPic over to another: with
/// `CASAPIC_STORE_MAKE` = an empty folder it fills it, with `CASAPIC_STORE_CHECK` it reverts it.
#[test]
#[ignore = "needs a folder made by an earlier version"]
fn a_store_made_by_an_earlier_version() {
    let original = tags::write(&jpeg(0), &labels(&["beach"], "Lake")).unwrap();
    if let Some(dir) = std::env::var_os("CASAPIC_STORE_MAKE").map(PathBuf::from) {
        for n in ["once.jpg", "twice.jpg", "taken.jpg"] {
            std::fs::write(dir.join(n), &original).unwrap();
            save(&dir, n, 1, &bw()).unwrap();
        }
        save(&dir, "twice.jpg", 1, &recipe::parse("sepia=1;")).unwrap();
        std::fs::write(dir.join("taken.jpg"), jpeg(1)).unwrap();
        std::fs::write(dir.join("p.png"), png(0, false)).unwrap();
        tags::change(&dir, "p.png", |l| *l = labels(&["beach"], "Lake")).unwrap();
        save(&dir, "p.png", 1, &bw()).unwrap();
        return;
    }
    let dir = PathBuf::from(std::env::var_os("CASAPIC_STORE_CHECK").expect("a folder"));
    for n in ["once.jpg", "twice.jpg"] {
        assert!(is_saved(&dir, n) && revert_keeping_labels(&dir, n).unwrap());
        assert_eq!(std::fs::read(dir.join(n)).unwrap(), original, "{n}");
    }
    assert!(revert_keeping_labels(&dir, "taken.jpg").is_err());
    assert_eq!(std::fs::read(dir.join("taken.jpg")).unwrap(), jpeg(1));
    assert!(revert_keeping_labels(&dir, "p.png").unwrap());
    assert_eq!(std::fs::read(dir.join("p.png")).unwrap(), png(0, false));
    assert_eq!(tags::of_file(&dir, "p.png").unwrap(), labels(&["beach"], "Lake"));
}

/// The picture as a HEIC file, written by the Windows HEIC extension.
fn heic(path: &Path) {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::*;
    use windows::core::HSTRING;
    let img = picture(0);
    let (w, h) = img.dimensions();
    let bgr: Vec<u8> = img.pixels().flat_map(|p| [p[2], p[1], p[0]]).collect();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let fac: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).unwrap();
        let stream = fac.CreateStream().unwrap();
        stream.InitializeFromFilename(&HSTRING::from(path), 0x4000_0000).unwrap();
        let enc = fac.CreateEncoder(&GUID_ContainerFormatHeif, std::ptr::null()).expect("the HEIC extension");
        enc.Initialize(&stream, WICBitmapEncoderNoCache).unwrap();
        let mut frame = None;
        enc.CreateNewFrame(&mut frame, std::ptr::null_mut()).unwrap();
        let frame = frame.unwrap();
        frame.Initialize(None).unwrap();
        frame.SetSize(w, h).unwrap();
        let bmp = fac.CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat24bppBGR, w * 3, &bgr).unwrap();
        frame.WriteSource(&bmp, std::ptr::null()).unwrap();
        frame.Commit().unwrap();
        enc.Commit().unwrap();
    }
}

#[test]
#[ignore = "needs the HEIC and HEVC extensions of Windows"]
fn a_heic_photo_goes_through_save_and_revert() {
    let d = Dir::new();
    heic(&d.path().join("a.heic"));
    let original = d.get("a.heic");
    tags::change(d.path(), "a.heic", |l| *l = labels(&["beach"], "Lake")).unwrap();
    save(d.path(), "a.heic", 1, &bw()).unwrap();
    assert_eq!(tags::of_file(d.path(), "a.heic").unwrap(), labels(&["beach"], "Lake"));
    assert!(revert_keeping_labels(d.path(), "a.heic").unwrap());
    assert_eq!(d.get("a.heic"), original);
    assert_eq!(tags::of_file(d.path(), "a.heic").unwrap(), labels(&["beach"], "Lake"));
}
