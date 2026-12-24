//! Export Picture to Folder: writes an edited copy; the original is only read.
//!
//! The copy keeps what else the photo holds: camera data, tags, caption, colour profile
//! (`embed.rs`).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::recipe::Op;
use crate::render::{self, Img};

#[derive(Debug, Clone)]
pub struct ExportOptions {
    /// long edge in pixels; None = original size
    pub max_edge: Option<u32>,
    /// JPEG quality 1–100
    pub quality: u8,
}

/// Exports `src` with `ops` applied into `dest_dir`, never overwriting: returns the new path.
pub fn export(src: &Path, orientation: i64, ops: &[Op], dest_dir: &Path, opt: &ExportOptions) -> Result<PathBuf> {
    std::fs::create_dir_all(dest_dir)?;
    let jpeg = render_jpeg(src, orientation, ops, opt)?;
    let stem = src.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "photo".into());
    crate::paths::write_unused(dest_dir, &stem, "jpg", &jpeg)
}

/// `src` with `ops` applied, upright, encoded as JPEG with everything else the photo holds.
pub fn render_jpeg(src: &Path, orientation: i64, ops: &[Op], opt: &ExportOptions) -> Result<Vec<u8>> {
    let file = std::fs::read(src).with_context(|| format!("read {}", src.display()))?;
    Ok(crate::embed::complete(src, &file, &render_picture(src, orientation, ops, opt)?))
}

/// The picture alone, for showing and printing.
pub fn render_picture(src: &Path, orientation: i64, ops: &[Op], opt: &ExportOptions) -> Result<Vec<u8>> {
    let (w0, h0) = crate::wic::dimensions(src)?;
    // upright size, then size after the recipe
    let (uw, uh) = if orientation >= 5 { (h0 as f32, w0 as f32) } else { (w0 as f32, h0 as f32) };
    let (fw, fh) = render::output_size(uw, uh, ops);
    let decode_edge = match opt.max_edge {
        Some(m) if fw.max(fh) > m as f32 => {
            let scale = m as f32 / fw.max(fh);
            Some(((w0.max(h0) as f32) * scale).ceil() as u32 + 2)
        }
        _ => None,
    };
    let base = crate::wic::orient(crate::wic::decode(src, decode_edge)?, orientation);
    let scale = base.width().max(base.height()) as f32 / w0.max(h0).max(1) as f32;
    let mut out = render::apply_scaled(&Img::from_rgb8(&base), ops, scale.min(1.0)).to_rgb8();
    if let Some(m) = opt.max_edge
        && out.width().max(out.height()) > m {
            let (tw, th) = crate::wic::fit(out.width(), out.height(), m);
            out = image::imageops::resize(&out, tw, th, image::imageops::FilterType::CatmullRom);
        }
    crate::thumbs::encode_jpeg(&out, opt.quality.clamp(1, 100))
}
