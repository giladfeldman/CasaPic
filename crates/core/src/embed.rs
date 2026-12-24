//! What a photo file holds besides its picture, carried into the new JPEG when Save, Save As
//! or Export writes the picture again: camera data (EXIF: date, camera, GPS), XMP, IPTC and
//! other Photoshop data, the colour profile, comments, and CasaPic's own tags and caption.
//!
//! What would be wrong in the new file is corrected or left out: the orientation (the picture is
//! upright now) and size, pictures of the unedited photo (previews, second pictures, the XMP
//! overflow part, which holds depth maps and source pictures), and signatures.

use std::path::Path;

use crate::tags::{self, PS_SIG, XMP_SIG};

const EXTENDED_XMP: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
const EXIF_SIG: &[u8] = b"Exif\0\0";
const ICC_SIG: &[u8] = b"ICC_PROFILE\0";
/// the most bytes one JPEG segment holds
const SEGMENT_MAX: usize = 0xFFFF - 2;

/// JPEG segments (marker, payload), in the order they go into the new file.
type Segments = Vec<(u8, Vec<u8>)>;

/// `jpeg` (a picture just encoded from the photo `src`, whose bytes are `file`) with
/// everything else the photo holds.
pub fn complete(src: &Path, file: &[u8], jpeg: &[u8]) -> Vec<u8> {
    let size = crate::meta::jpeg_size(jpeg).unwrap_or_default();
    let out = insert(jpeg, &collect(src, file, size));
    let folder = src.parent().unwrap_or(Path::new(""));
    let name = src.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let notes = crate::sidecar::notes_of(folder, &name);
    let inside = tags::read(&out);
    let mut want = tags::shown(&notes, file);
    if !is_jpeg(file) {
        // the notes beside the photo and what another program wrote into it: both are kept
        want = tags::union(want, &inside);
        if let Some(x) = foreign_xmp(file) {
            want = tags::union(want, &tags::in_xmp(&String::from_utf8_lossy(&x)));
        }
    }
    if inside == want {
        return out;
    }
    // text that does not fit stays where it is, in the notes beside the photo
    tags::write(&out, &want).unwrap_or(out)
}

pub fn is_jpeg(file: &[u8]) -> bool {
    file.starts_with(&[0xFF, 0xD8])
}

fn collect(src: &Path, file: &[u8], size: (u32, u32)) -> Segments {
    let mut out: Segments = Vec::new();
    if is_jpeg(file) {
        let segs = tags::walk(file, true).map(|s| s.0).unwrap_or_default();
        for (_, p) in segs.iter().filter(|(m, p)| *m == 0xE1 && p.starts_with(EXIF_SIG)) {
            let mut p = p.to_vec();
            upright(&mut p[EXIF_SIG.len()..]);
            resize(&mut p[EXIF_SIG.len()..], size);
            out.push((0xE1, p));
        }
        for (m, p) in segs {
            match m {
                0xE1 if p.starts_with(EXIF_SIG) || p.starts_with(EXTENDED_XMP) => {}
                0xE1 if p.starts_with(XMP_SIG) => out.push((m, upright_xmp(p))),
                0xED if p.starts_with(PS_SIG) => out.push((m, tags::without_previews(p))),
                // JFIF, profile and picture lists, signatures and Adobe's colour marker belong
                // to the old picture data
                0xE0 | 0xE2 | 0xEB | 0xEE => {}
                0xE1..=0xEF | 0xFE => out.push((m, p.to_vec())),
                _ => {}
            }
        }
    } else {
        if let Some(mut t) = foreign_exif(file) {
            resize(&mut t, size);
            out.push((0xE1, [EXIF_SIG, &t].concat()));
        }
        if let Some(x) = foreign_xmp(file) {
            let p = [XMP_SIG, &x].concat();
            if p.len() <= SEGMENT_MAX {
                out.push((0xE1, upright_xmp(&p)));
            }
        }
        out.extend(png_text(file).into_iter().map(|t| (0xFE, t.into_bytes())));
        let ps = tiff_bytes(file, 34377).or_else(|| {
            // IPTC in a field of its own
            let iptc = tiff_bytes(file, 33723).filter(|b| b.first() == Some(&0x1C))?;
            Some([b"8BIM\x04\x04\0\0", &(iptc.len() as u32).to_be_bytes()[..], &iptc, &[0][..iptc.len() & 1]].concat())
        });
        if let Some(ps) = ps {
            let ps = tags::without_previews(&[PS_SIG, &ps].concat());
            out.extend(tags::photoshop_segments(&ps[PS_SIG.len()..]).into_iter().map(|p| (0xED, p)));
        }
    }
    if let Some(icc) = crate::wic::color_profile(src).filter(|p| is_rgb_profile(p)) {
        let parts: Vec<&[u8]> = icc.chunks(SEGMENT_MAX - ICC_SIG.len() - 2).collect();
        if parts.len() <= 255 {
            for (i, part) in parts.iter().enumerate() {
                out.push((0xE2, [ICC_SIG, &[i as u8 + 1, parts.len() as u8], part].concat()));
            }
        }
    }
    out.retain(|(_, p)| p.len() <= SEGMENT_MAX);
    out
}

/// The pixels are written as RGB, so only an RGB profile describes them (a grey or CMYK
/// photo's own profile does not).
fn is_rgb_profile(p: &[u8]) -> bool {
    p.len() >= 128 && &p[16..20] == b"RGB " && &p[36..40] == b"acsp"
}

/// Puts the segments at the start of a JPEG. A file with EXIF starts with it, without JFIF.
fn insert(jpeg: &[u8], segs: &Segments) -> Vec<u8> {
    let mut at = 2;
    let mut out = vec![0xFF, 0xD8];
    if jpeg.len() > 6 && jpeg[2] == 0xFF && jpeg[3] == 0xE0 {
        at += 2 + u16::from_be_bytes([jpeg[4], jpeg[5]]) as usize;
        if !segs.iter().any(|(_, p)| p.starts_with(EXIF_SIG)) {
            out.extend_from_slice(&jpeg[2..at]);
        }
    }
    for (m, p) in segs {
        out.extend_from_slice(&[0xFF, *m]);
        out.extend_from_slice(&((p.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(p);
    }
    out.extend_from_slice(&jpeg[at..]);
    out
}

/// In a TIFF/EXIF block: set Orientation (0x0112) to 1 and cut the link to IFD1, whose
/// preview would show the unedited picture.
fn upright(t: &mut [u8]) -> Option<()> {
    let le = match t.get(0..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let rd16 = |b: &[u8], o: usize| -> Option<u16> {
        let x = [*b.get(o)?, *b.get(o + 1)?];
        Some(if le { u16::from_le_bytes(x) } else { u16::from_be_bytes(x) })
    };
    let rd32 = |b: &[u8], o: usize| -> Option<u32> {
        let x = [*b.get(o)?, *b.get(o + 1)?, *b.get(o + 2)?, *b.get(o + 3)?];
        Some(if le { u32::from_le_bytes(x) } else { u32::from_be_bytes(x) })
    };
    let ifd0 = rd32(t, 4)? as usize;
    let n = rd16(t, ifd0)? as usize;
    for k in 0..n {
        let e = ifd0 + 2 + k * 12;
        if rd16(t, e)? == 0x0112 {
            let one = if le { 1u16.to_le_bytes() } else { 1u16.to_be_bytes() };
            t.get_mut(e + 8..e + 10)?.copy_from_slice(&one);
        }
    }
    let next = ifd0 + 2 + n * 12;
    // some programs leave the link out, and a value stands in its place
    let is_value = (0..n).any(|k| {
        let e = ifd0 + 2 + k * 12;
        let (Some(kind), Some(count), Some(at)) = (rd16(t, e + 2), rd32(t, e + 4), rd32(t, e + 8)) else { return false };
        let len = count as usize * [0, 1, 1, 2, 4, 8, 1, 1, 2, 4, 8, 4, 8].get(kind as usize).copied().unwrap_or(0);
        let (at, len) = (at as usize, if matches!(rd16(t, e), Some(0x8769 | 0x8825)) { 6 } else { len });
        len > 4 && at < next + 4 && at + len > next
    });
    if is_value {
        return Some(());
    }
    // the preview itself goes, not only the link to it
    if let Some(ifd1) = rd32(t, next).map(|x| x as usize).filter(|x| *x > 0) {
        let (mut at, mut len) = (None, None);
        for k in 0..rd16(t, ifd1).unwrap_or(0) as usize {
            let e = ifd1 + 2 + k * 12;
            match rd16(t, e) {
                Some(0x0201) => at = rd32(t, e + 8),
                Some(0x0202) => len = rd32(t, e + 8),
                _ => {}
            }
        }
        if let (Some(at), Some(len)) = (at, len)
            && let Some(preview) = t.get_mut(at as usize..(at as usize).saturating_add(len as usize))
            && preview.starts_with(&[0xFF, 0xD8])
        {
            preview.fill(0);
        }
    }
    t.get_mut(next..next + 4)?.copy_from_slice(&[0, 0, 0, 0]);
    Some(())
}

/// Sets the picture size noted in the camera data (PixelXDimension, PixelYDimension) to the
/// new picture's, where it is noted.
fn resize(t: &mut [u8], (w, h): (u32, u32)) -> Option<()> {
    let le = t.starts_with(b"II");
    let rd = |t: &[u8], o: usize, n: usize| -> Option<usize> {
        let b = t.get(o..o.checked_add(n)?)?;
        Some(b.iter().enumerate().fold(0, |a, (i, x)| a | (*x as usize) << (8 * if le { i } else { n - 1 - i })))
    };
    let ifd0 = rd(t, 4, 4)?;
    let exif = (0..rd(t, ifd0, 2)?).map(|k| ifd0 + 2 + k * 12).find(|e| rd(t, *e, 2) == Some(0x8769))?;
    let exif = rd(t, exif + 8, 4)?;
    for k in 0..rd(t, exif, 2)? {
        let e = exif + 2 + k * 12;
        let v = match rd(t, e, 2)? {
            0xA002 => w,
            0xA003 => h,
            _ => continue,
        };
        let bytes = match (rd(t, e + 2, 2)?, le) {
            (3, true) => (v as u16).to_le_bytes().to_vec(),
            (3, false) => (v as u16).to_be_bytes().to_vec(),
            (4, true) => v.to_le_bytes().to_vec(),
            (4, false) => v.to_be_bytes().to_vec(),
            _ => continue,
        };
        t.get_mut(e + 8..e + 8 + bytes.len())?.copy_from_slice(&bytes);
    }
    Some(())
}

/// XMP can repeat the orientation; the digit is changed in place. Previews in it go, and the
/// pointer to the overflow part, which is left out.
fn upright_xmp(p: &[u8]) -> Vec<u8> {
    let mut p = p.to_vec();
    for (open, close) in [
        (&b"<xmp:Thumbnails>"[..], &b"</xmp:Thumbnails>"[..]),
        (b"<xap:Thumbnails>", b"</xap:Thumbnails>"),
        (b"xmpNote:HasExtendedXMP=\"", b"\""),
        (b"<xmpNote:HasExtendedXMP>", b"</xmpNote:HasExtendedXMP>"),
    ] {
        let find = |p: &[u8], from: usize, what: &[u8]| p[from..].windows(what.len()).position(|w| w == what).map(|i| from + i);
        if let Some(a) = find(&p, 0, open)
            && let Some(b) = find(&p, a + open.len(), close)
        {
            p.drain(a..b + close.len());
        }
    }
    without_absent_parts(&mut p);
    for key in [&b"tiff:Orientation=\""[..], b"tiff:Orientation='", b"<tiff:Orientation>"] {
        let hits: Vec<usize> = p.windows(key.len()).enumerate().filter(|(_, w)| *w == key).map(|(i, _)| i + key.len()).collect();
        for at in hits {
            if p.get(at).is_some_and(|d| (b'2'..=b'8').contains(d)) && p.get(at + 1).is_some_and(|c| matches!(c, b'"' | b'\'' | b'<')) {
                p[at] = b'1';
            }
        }
    }
    p
}

/// Takes out of XMP what announces a second part of the file that Save leaves out: the video of
/// a motion photo, the brightness map of an HDR photo. The new file would claim to hold them.
fn without_absent_parts(p: &mut Vec<u8>) {
    let find = |p: &[u8], from: usize, what: &[u8]| {
        p.get(from..)?.windows(what.len()).position(|w| w == what).map(|i| from + i)
    };
    for name in ["GCamera:MotionPhoto", "GCamera:MicroVideo", "Camera:MotionPhoto", "Camera:MicroVideo", "hdrgm:", "Container:Directory", "GContainer:Directory"] {
        // as a value inside a tag: name="..."
        let mut from = 0;
        while let Some(at) = find(p, from, name.as_bytes()) {
            from = at + name.len();
            let word = p[at..].iter().position(|c| !(c.is_ascii_alphanumeric() || matches!(c, b':' | b'_' | b'-' | b'.'))).unwrap_or(0);
            let (after, quote) = (p.get(at + word).copied(), p.get(at + word + 1).copied());
            let Some(before) = at.checked_sub(1).map(|b| p[b]) else { continue };
            if before.is_ascii_whitespace() && after == Some(b'=') && matches!(quote, Some(b'"' | b'\'')) {
                let Some(end) = find(p, at + word + 2, &[quote.unwrap_or(b'"')]) else { break };
                p.drain(at..end + 1);
                from = at;
            } else if before == b'<' {
                // as an element of its own
                let Some(open) = find(p, at, b">") else { break };
                let close = [b"</", &p[at..at + word], b">"].concat();
                let end = if p[open - 1] == b'/' { open + 1 } else {
                    let Some(e) = find(p, open, &close) else { break };
                    e + close.len()
                };
                p.drain(at - 1..end);
                from = at - 1;
            }
        }
    }
}

// ---------- photos that are not JPEG ----------

fn exif_of(file: &[u8]) -> Option<exif::Exif> {
    exif::Reader::new()
        .continue_on_error(true)
        .read_from_container(&mut std::io::Cursor::new(file))
        .or_else(|e| e.distill_partial_result(|_| ()))
        .ok()
}

fn is_tiff(file: &[u8]) -> bool {
    file.starts_with(b"II*\0") || file.starts_with(b"MM\0*")
}

/// The camera data of a PNG, TIFF, WebP or HEIC photo as a block for a JPEG.
fn foreign_exif(file: &[u8]) -> Option<Vec<u8>> {
    let ex = exif_of(file)?;
    let mut block = if is_tiff(file) { rebuilt(&ex, true)? } else { ex.buf().to_vec() };
    if EXIF_SIG.len() + block.len() > SEGMENT_MAX {
        block = rebuilt(&ex, false)?;
    }
    upright(&mut block);
    Some(block)
}

/// The fields that describe the photo, in a block of their own: in a TIFF file they stand among
/// those that describe how its picture is stored. `all` = with the camera maker's private data.
fn rebuilt(ex: &exif::Exif, all: bool) -> Option<Vec<u8>> {
    const DESCRIBE: [u16; 17] =
        [270, 271, 272, 274, 282, 283, 296, 305, 306, 315, 316, 18246, 18249, 33432, 40091, 40092, 40094];
    let mut w = exif::experimental::Writer::new();
    let mut seen = std::collections::HashSet::new();
    for f in ex.fields() {
        let exif::Tag(context, number) = f.tag;
        let wanted = f.ifd_num == exif::In::PRIMARY
            && !matches!(f.value, exif::Value::Unknown(..))
            && match context {
                exif::Context::Tiff => DESCRIBE.contains(&number) || number == 40093 || number == 40095,
                _ => all || f.tag != exif::Tag::MakerNote,
            };
        if wanted && seen.insert(f.tag) {
            w.push_field(f);
        }
    }
    if seen.is_empty() {
        return None;
    }
    let mut out = std::io::Cursor::new(Vec::new());
    w.write(&mut out, ex.little_endian()).ok()?;
    Some(out.into_inner())
}

/// The bytes of one field of a TIFF photo's first directory.
fn tiff_bytes(file: &[u8], number: u16) -> Option<Vec<u8>> {
    if !is_tiff(file) {
        return None;
    }
    let ex = exif_of(file)?;
    match &ex.get_field(exif::Tag(exif::Context::Tiff, number), exif::In::PRIMARY)?.value {
        exif::Value::Byte(b) => Some(b.clone()),
        exif::Value::Undefined(b, _) => Some(b.clone()),
        // some programs store bytes in groups of four
        exif::Value::Long(v) => Some(v.iter().flat_map(|x| if ex.little_endian() { x.to_le_bytes() } else { x.to_be_bytes() }).collect()),
        _ => None,
    }
}

/// The text lines of a PNG photo (title, author, description), as "name: text".
fn png_text(file: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    if !file.starts_with(b"\x89PNG\r\n\x1a\n") {
        return out;
    }
    let latin = |b: &[u8]| b.iter().map(|c| *c as char).collect::<String>();
    let mut i = 8;
    while let Some(h) = file.get(i..i + 8) {
        let len = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as usize;
        let Some(data) = file.get(i + 8..(i + 8).saturating_add(len)) else { break };
        let mut parts = data.splitn(2, |b| *b == 0);
        let (key, rest) = (latin(parts.next().unwrap_or_default()), parts.next().unwrap_or_default());
        let text = match &h[4..8] {
            b"tEXt" => Some(latin(rest)),
            // two bytes "not compressed", language, translated name, text
            b"iTXt" if rest.starts_with(&[0, 0]) => rest[2..].splitn(3, |b| *b == 0).nth(2).map(|t| String::from_utf8_lossy(t).to_string()),
            _ => None,
        };
        if let Some(t) = text.filter(|_| !key.starts_with("XML:") && !key.starts_with("Raw profile")) {
            out.push(format!("{key}: {t}"));
        }
        i += 12 + len;
    }
    out
}

/// The XMP packet of a PNG, WebP, TIFF or HEIC photo.
fn foreign_xmp(file: &[u8]) -> Option<Vec<u8>> {
    if file.starts_with(b"\x89PNG\r\n\x1a\n") {
        let mut i = 8;
        while let Some(h) = file.get(i..i + 8) {
            let len = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as usize;
            let data = file.get(i + 8..(i + 8).checked_add(len)?)?;
            // keyword, two bytes "not compressed", language, translated keyword, text
            if &h[4..8] == b"iTXt" && let Some(rest) = data.strip_prefix(b"XML:com.adobe.xmp\0\0\0") {
                let mut parts = rest.splitn(3, |b| *b == 0);
                return parts.nth(2).map(<[u8]>::to_vec);
            }
            i += 12 + len;
        }
        None
    } else if file.starts_with(b"RIFF") && file.get(8..12) == Some(b"WEBP") {
        let mut i = 12;
        while let Some(h) = file.get(i..i + 8) {
            let len = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
            let data = file.get(i + 8..(i + 8).checked_add(len)?)?;
            if &h[..4] == b"XMP " {
                return Some(data.to_vec());
            }
            i += 8 + len + (len & 1);
        }
        None
    } else if file.get(4..8) == Some(b"ftyp") {
        // stored as plain text in one piece
        let find = |from: usize, what: &[u8]| file[from..].windows(what.len()).position(|w| w == what).map(|p| from + p);
        let a = find(0, b"<x:xmpmeta")?;
        let b = find(a, b"</x:xmpmeta>")?;
        Some(file[a..b + b"</x:xmpmeta>".len()].to_vec())
    } else {
        tiff_bytes(file, 700)
    }
}
