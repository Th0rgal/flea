//! Fast, lossless-first, atomic image editing (rotate left/right and crop).
//! - JPEG rotate: instant 2-byte EXIF orientation patch when APP1 EXIF orientation is present
//!   (100% lossless, preserves MakerNotes/ICC/DRI/preview), else lossless DCT `tjTransform`
//!   (or Q95 re-encode if non-MCU-aligned).
//! - JPEG crop: lossless DCT `tjTransform(TJXOPT_CROP)` for high-res photos (>= 1600px) with
//!   EXIF orientation reset to 1 and stale uncropped previews stripped; exact pixel crop + Q95
//!   `tjCompress2` for small JPEGs or fallback.
//! - PNG/WebP/BMP/TIFF: decoded, transformed, and saved atomically via sibling temp file + rename.
use crate::g2::media_preview::helper::dl::{symbols, Library};
use gpui::RenderImage;
use image::{metadata::Orientation, DynamicImage, ImageFormat, RgbaImage};
use std::{
    ffi::{c_int, c_uchar, c_ulong, c_void},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, LazyLock,
    },
    time::UNIX_EPOCH,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RotateDir {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CropRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct EditOutcome {
    pub path: PathBuf,
    pub new_dims: (u32, u32),
    pub size: u64,
    pub mtime: i64,
}

/// True for local raster image formats that can be safely rotated and cropped.
pub(crate) fn is_editable_raster(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "jpe" | "jfif" | "png" | "webp" | "bmp" | "tif" | "tiff"
            )
        })
}

/// Rotates an in-memory GPUI BGRA `RenderImage` 90 degrees for instant 1-frame UI feedback.
pub(crate) fn rotate_render_image(image: &RenderImage, dir: RotateDir) -> Option<Arc<RenderImage>> {
    let size = image.size(0);
    let w = size.width.0.max(0) as usize;
    let h = size.height.0.max(0) as usize;
    if w == 0 || h == 0 {
        return None;
    }
    let src = image.as_bytes(0)?;
    if src.len() < w * h * 4 {
        return None;
    }
    let dst_w = h;
    let dst_h = w;
    let mut dst = vec![0u8; dst_w * dst_h * 4];
    match dir {
        RotateDir::Right => {
            // (x, y) -> (h - 1 - y, x)
            for y in 0..h {
                let dx = h - 1 - y;
                let row_off = y * w * 4;
                for x in 0..w {
                    let s = row_off + x * 4;
                    let d = (x * dst_w + dx) * 4;
                    dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
                }
            }
        }
        RotateDir::Left => {
            // (x, y) -> (y, w - 1 - x)
            for y in 0..h {
                let row_off = y * w * 4;
                for x in 0..w {
                    let s = row_off + x * 4;
                    let dy = w - 1 - x;
                    let d = (dy * dst_w + y) * 4;
                    dst[d..d + 4].copy_from_slice(&src[s..s + 4]);
                }
            }
        }
    }
    let rgba = RgbaImage::from_raw(dst_w as u32, dst_h as u32, dst)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(rgba)])))
}

/// Crops an in-memory GPUI BGRA `RenderImage` using normalized [0..=1] bounds for instant 1-frame UI feedback.
pub(crate) fn crop_render_image(
    image: &RenderImage,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
) -> Option<Arc<RenderImage>> {
    let size = image.size(0);
    let w = size.width.0.max(0) as usize;
    let h = size.height.0.max(0) as usize;
    if w == 0 || h == 0 {
        return None;
    }
    let src = image.as_bytes(0)?;
    if src.len() < w * h * 4 {
        return None;
    }
    let x0 = ((left.clamp(0., 1.) * w as f32).round() as usize).min(w.saturating_sub(1));
    let y0 = ((top.clamp(0., 1.) * h as f32).round() as usize).min(h.saturating_sub(1));
    let x1 = ((right.clamp(0., 1.) * w as f32).round() as usize).clamp(x0 + 1, w);
    let y1 = ((bottom.clamp(0., 1.) * h as f32).round() as usize).clamp(y0 + 1, h);
    let cw = x1 - x0;
    let ch = y1 - y0;
    let mut dst = Vec::with_capacity(cw * ch * 4);
    for y in y0..y1 {
        let start = (y * w + x0) * 4;
        dst.extend_from_slice(&src[start..start + cw * 4]);
    }
    let rgba = RgbaImage::from_raw(cw as u32, ch as u32, dst)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(rgba)])))
}

/// Rotates an image file 90 degrees left (CCW) or right (CW) in place, atomically.
pub(crate) fn rotate_file(path: &Path, dir: RotateDir) -> Result<EditOutcome, String> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if super::turbo_jpeg::is_jpeg_name(name) {
        rotate_jpeg(path, dir)
    } else {
        rotate_generic(path, dir)
    }
}

/// Crops an image file to `rect` (in upright source pixel coordinates), either in place or as a sibling copy.
pub(crate) fn crop_file(
    path: &Path,
    rect: CropRect,
    save_copy: bool,
) -> Result<EditOutcome, String> {
    if rect.w < 4 || rect.h < 4 {
        return Err("Crop selection is too small.".into());
    }
    let target = if save_copy {
        unique_copy_path(path)
    } else {
        path.to_path_buf()
    };
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if super::turbo_jpeg::is_jpeg_name(name) {
        crop_jpeg(path, &target, rect)
    } else {
        crop_generic(path, &target, rect)
    }
}

/// Composes an EXIF orientation (1..=8) with a 90° left or right rotation in the dihedral group D4.
pub(crate) fn compose_exif_orientation(cur: u16, dir: RotateDir) -> u16 {
    match dir {
        RotateDir::Right => match cur {
            1 => 6,
            6 => 3,
            3 => 8,
            8 => 1,
            2 => 7,
            7 => 4,
            4 => 5,
            5 => 2,
            _ => 6,
        },
        RotateDir::Left => match cur {
            1 => 8,
            8 => 3,
            3 => 6,
            6 => 1,
            2 => 5,
            5 => 4,
            4 => 7,
            7 => 2,
            _ => 8,
        },
    }
}

fn rotate_jpeg(path: &Path, dir: RotateDir) -> Result<EditOutcome, String> {
    let mut bytes = fs::read(path).map_err(|e| format!("Read failed: {e}"))?;
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err("Not a valid JPEG file.".into());
    }

    // Fast 100% lossless path: patch the existing 2-byte EXIF Orientation tag (0x0112) in-place.
    if let Some(tag) = locate_exif_orientation(&bytes) {
        let new_orient = compose_exif_orientation(tag.value, dir);
        let encoded = if tag.little_endian {
            new_orient.to_le_bytes()
        } else {
            new_orient.to_be_bytes()
        };
        bytes[tag.value_offset] = encoded[0];
        bytes[tag.value_offset + 1] = encoded[1];
        write_atomic(path, path, &bytes)?;
        let new_dims = super::turbo_jpeg::read_upright_dims(path).unwrap_or((0, 0));
        return outcome_for(path, new_dims);
    }

    // Fallback for JPEGs without EXIF orientation: lossless DCT tjTransform if MCU-aligned, else Q95 re-encode.
    let op = match dir {
        RotateDir::Right => TJXOP_ROT90,
        RotateDir::Left => TJXOP_ROT270,
    };
    if let Some(tj) = edit_api() {
        if let Some(out) = tj.transform(&bytes, op, TJXOPT_PERFECT, TjRegion::default()) {
            write_atomic(path, path, &out)?;
            let new_dims = super::turbo_jpeg::read_upright_dims(path).unwrap_or((0, 0));
            return outcome_for(path, new_dims);
        }
        // Non-MCU-aligned JPEG without EXIF: decode -> rotate -> Q95 compress.
        if let Some((w, h, subsamp)) = tj.header(&bytes) {
            if let Some(bgra) = tj.decode_bgra(&bytes, w, h) {
                let rgba = RgbaImage::from_raw(w, h, bgra).ok_or("Invalid image dimensions.")?;
                let rotated = match dir {
                    RotateDir::Right => DynamicImage::ImageRgba8(rgba).rotate90().into_rgba8(),
                    RotateDir::Left => DynamicImage::ImageRgba8(rgba).rotate270().into_rgba8(),
                };
                let (rw, rh) = rotated.dimensions();
                if let Some(out) = tj.compress_bgra(rotated.as_raw(), rw, rh, subsamp, 95) {
                    write_atomic(path, path, &out)?;
                    return outcome_for(path, (rw, rh));
                }
            }
        }
    }

    rotate_generic(path, dir)
}

fn crop_jpeg(src_path: &Path, dst_path: &Path, rect: CropRect) -> Result<EditOutcome, String> {
    let bytes = fs::read(src_path).map_err(|e| format!("Read failed: {e}"))?;
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err("Not a valid JPEG file.".into());
    }
    let orient_val = locate_exif_orientation(&bytes).map_or(1, |t| t.value);
    let upright = super::turbo_jpeg::read_upright_dims(src_path)
        .ok_or_else(|| "Could not read JPEG dimensions.".to_string())?;
    let clamped = clamp_crop(rect, upright);

    if let Some(tj) = edit_api() {
        // High-res camera JPEGs (>= 1600px): lossless DCT crop via tjTransform (preserves camera EXIF/ICC,
        // resets orientation to 1, strips stale uncropped embedded previews).
        if upright.0 >= 1600 && upright.1 >= 1600 {
            if let Some((_, _, subsamp)) = tj.header(&bytes) {
                let op = exif_to_tjxop(orient_val);
                let (mcu_w, mcu_h) = dest_mcu_size(subsamp, orient_val);
                let snap_x = (clamped.x / mcu_w) * mcu_w;
                let snap_y = (clamped.y / mcu_h) * mcu_h;
                let max_w = upright.0.saturating_sub(snap_x);
                let max_h = upright.1.saturating_sub(snap_y);
                let snap_w = (clamped.w + (clamped.x - snap_x)).clamp(mcu_w.min(max_w), max_w);
                let snap_h = (clamped.h + (clamped.y - snap_y)).clamp(mcu_h.min(max_h), max_h);
                if snap_w >= 8 && snap_h >= 8 {
                    let region = TjRegion {
                        x: snap_x as c_int,
                        y: snap_y as c_int,
                        w: snap_w as c_int,
                        h: snap_h as c_int,
                    };
                    if let Some(mut out) =
                        tj.transform(&bytes, op, TJXOPT_CROP | TJXOPT_TRIM, region)
                    {
                        clean_post_crop_jpeg(&mut out);
                        write_atomic(src_path, dst_path, &out)?;
                        let new_dims =
                            super::turbo_jpeg::read_upright_dims(dst_path).unwrap_or((snap_w, snap_h));
                        return outcome_for(dst_path, new_dims);
                    }
                }
            }
        }

        // Exact pixel crop (for smaller JPEGs < 1600px, or fallback if tjTransform fails).
        if let Some((w, h, subsamp)) = tj.header(&bytes) {
            if let Some(bgra) = tj.decode_bgra(&bytes, w, h) {
                let mut dyn_img = DynamicImage::ImageRgba8(
                    RgbaImage::from_raw(w, h, bgra).ok_or("Invalid JPEG pixel buffer.")?,
                );
                if let Some(orient) = Orientation::from_exif(orient_val as u8) {
                    dyn_img.apply_orientation(orient);
                }
                let cropped = dyn_img
                    .crop_imm(clamped.x, clamped.y, clamped.w, clamped.h)
                    .into_rgba8();
                let (cw, ch) = cropped.dimensions();
                let out_subsamp = if (0..=4).contains(&subsamp) {
                    subsamp
                } else {
                    TJSAMP_420
                };
                if let Some(out) = tj.compress_bgra(cropped.as_raw(), cw, ch, out_subsamp, 95) {
                    write_atomic(src_path, dst_path, &out)?;
                    return outcome_for(dst_path, (cw, ch));
                }
            }
        }
    }

    crop_generic(src_path, dst_path, clamped)
}

fn rotate_generic(path: &Path, dir: RotateDir) -> Result<EditOutcome, String> {
    let format = format_for_path(path)?;
    let img = image::open(path).map_err(|e| format!("Decode failed: {e}"))?;
    let rotated = match dir {
        RotateDir::Right => img.rotate90(),
        RotateDir::Left => img.rotate270(),
    };
    let dims = (rotated.width(), rotated.height());
    save_dynamic_atomic(path, path, &rotated, format)?;
    outcome_for(path, dims)
}

fn crop_generic(src_path: &Path, dst_path: &Path, rect: CropRect) -> Result<EditOutcome, String> {
    let format = format_for_path(src_path)?;
    let img = image::open(src_path).map_err(|e| format!("Decode failed: {e}"))?;
    let clamped = clamp_crop(rect, (img.width(), img.height()));
    let cropped = img.crop_imm(clamped.x, clamped.y, clamped.w, clamped.h);
    let dims = (cropped.width(), cropped.height());
    save_dynamic_atomic(src_path, dst_path, &cropped, format)?;
    outcome_for(dst_path, dims)
}

fn format_for_path(path: &Path) -> Result<ImageFormat, String> {
    ImageFormat::from_path(path).map_err(|e| format!("Unsupported image format: {e}"))
}

fn clamp_crop(rect: CropRect, dims: (u32, u32)) -> CropRect {
    let x = rect.x.min(dims.0.saturating_sub(1));
    let y = rect.y.min(dims.1.saturating_sub(1));
    let w = rect.w.clamp(1, dims.0.saturating_sub(x).max(1));
    let h = rect.h.clamp(1, dims.1.saturating_sub(y).max(1));
    CropRect { x, y, w, h }
}

fn save_dynamic_atomic(
    perm_source: &Path,
    dst_path: &Path,
    img: &DynamicImage,
    format: ImageFormat,
) -> Result<(), String> {
    let mut buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut buf, format)
        .map_err(|e| format!("Encode failed: {e}"))?;
    write_atomic(perm_source, dst_path, buf.get_ref())
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn write_atomic(perm_source: &Path, dst_path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = dst_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".flea-edit-{}-{seq}.tmp", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        if let Ok(meta) = fs::metadata(perm_source) {
            let _ = fs::set_permissions(&tmp, meta.permissions());
        }
        fs::rename(&tmp, dst_path)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("Save failed: {err}"));
    }
    Ok(())
}

fn outcome_for(path: &Path, new_dims: (u32, u32)) -> Result<EditOutcome, String> {
    let meta = fs::metadata(path).map_err(|e| format!("Stat failed: {e}"))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64);
    Ok(EditOutcome {
        path: path.to_path_buf(),
        new_dims,
        size: meta.len(),
        mtime,
    })
}

/// Generates a non-colliding sibling path: `photo.jpg` -> `photo-crop.jpg`, `photo-crop-2.jpg`, ...
pub(crate) fn unique_copy_path(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image");
    let ext = path.extension().and_then(|e| e.to_str());
    for idx in 1u32..1000 {
        let candidate_name = match (idx, ext) {
            (1, Some(e)) => format!("{stem}-crop.{e}"),
            (1, None) => format!("{stem}-crop"),
            (n, Some(e)) => format!("{stem}-crop-{n}.{e}"),
            (n, None) => format!("{stem}-crop-{n}"),
        };
        let candidate = parent.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{stem}-crop-copy.jpg"))
}

// --- EXIF orientation locator and post-crop JPEG header sanitizer ---

struct ExifOrientationTag {
    value_offset: usize,
    little_endian: bool,
    value: u16,
}

/// Finds the exact file offset of the 2-byte IFD0 Orientation tag (`0x0112`) inside APP1 Exif.
fn locate_exif_orientation(bytes: &[u8]) -> Option<ExifOrientationTag> {
    let len = bytes.len().min(256 * 1024);
    if len < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    while pos + 4 <= len {
        while pos < len && bytes[pos] != 0xFF {
            pos += 1;
        }
        while pos < len && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= len {
            break;
        }
        let marker = bytes[pos];
        pos += 1;
        if marker == 0xDA || marker == 0xD9 {
            break;
        }
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if pos + 2 > len {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > bytes.len() {
            break;
        }
        let payload_start = pos + 2;
        let payload = &bytes[payload_start..pos + seg_len];
        if marker == 0xE1 && payload.len() >= 14 && &payload[0..6] == b"Exif\0\0" {
            let tiff_start = payload_start + 6;
            let tiff = &payload[6..];
            if let Some(tag) = locate_tiff_orientation(tiff, tiff_start) {
                return Some(tag);
            }
        }
        pos += seg_len;
    }
    None
}

fn locate_tiff_orientation(tiff: &[u8], tiff_file_offset: usize) -> Option<ExifOrientationTag> {
    if tiff.len() < 8 {
        return None;
    }
    let little_endian = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |off: usize| -> Option<u16> {
        let s = tiff.get(off..off + 2)?;
        Some(if little_endian {
            u16::from_le_bytes([s[0], s[1]])
        } else {
            u16::from_be_bytes([s[0], s[1]])
        })
    };
    let u32_at = |off: usize| -> Option<u32> {
        let s = tiff.get(off..off + 4)?;
        Some(if little_endian {
            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
        } else {
            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
        })
    };
    if u16_at(2)? != 42 {
        return None;
    }
    let ifd = u32_at(4)? as usize;
    let count = u16_at(ifd)? as usize;
    for i in 0..count.min(256) {
        let entry = ifd.checked_add(2)?.checked_add(i.checked_mul(12)?)?;
        if entry + 12 > tiff.len() {
            break;
        }
        if u16_at(entry)? == 0x0112 && u16_at(entry + 2)? == 3 && u32_at(entry + 4)? == 1 {
            let value = u16_at(entry + 8)?;
            if (1..=8).contains(&value) {
                return Some(ExifOrientationTag {
                    value_offset: tiff_file_offset + entry + 8,
                    little_endian,
                    value,
                });
            }
        }
    }
    None
}

/// After a lossless `tjTransform` crop (which baked EXIF orientation into the DCT blocks):
/// 1. Resets EXIF `0x0112` orientation to `1` (Normal) so viewers never double-rotate.
/// 2. Zeroes the EXIF IFD1 pointer and strips stale APP2 `FPXR\0`/`MPF\0` embedded previews
///    so Flea and other viewers never display the old uncropped preview, while keeping all camera EXIF/ICC.
fn clean_post_crop_jpeg(bytes: &mut Vec<u8>) {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return;
    }
    if let Some(tag) = locate_exif_orientation(bytes) {
        let one = if tag.little_endian {
            1u16.to_le_bytes()
        } else {
            1u16.to_be_bytes()
        };
        bytes[tag.value_offset] = one[0];
        bytes[tag.value_offset + 1] = one[1];
    }

    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&bytes[0..2]);
    let mut pos = 2usize;
    while pos + 2 <= bytes.len() {
        if bytes[pos] != 0xFF {
            out.extend_from_slice(&bytes[pos..]);
            break;
        }
        let seg_start = pos;
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            out.extend_from_slice(&bytes[seg_start..]);
            break;
        }
        let marker = bytes[pos];
        pos += 1;
        if marker == 0xDA || marker == 0xD9 {
            out.extend_from_slice(&bytes[seg_start..]);
            break;
        }
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            out.extend_from_slice(&bytes[seg_start..pos]);
            continue;
        }
        if pos + 2 > bytes.len() {
            out.extend_from_slice(&bytes[seg_start..]);
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        let seg_end = pos.saturating_add(seg_len);
        if seg_len < 2 || seg_end > bytes.len() {
            out.extend_from_slice(&bytes[seg_start..]);
            break;
        }
        let payload = &bytes[pos + 2..seg_end];
        // Drop stale uncropped Fuji FPXR or MPF preview segments in APP2.
        let drop_segment = marker == 0xE2
            && (payload.starts_with(b"FPXR\0") || payload.starts_with(b"MPF\0"));
        if !drop_segment {
            let mut seg = bytes[seg_start..seg_end].to_vec();
            // In APP1 Exif, also clear IFD1 thumbnail pointer so stale EXIF thumbnails aren't shown.
            if marker == 0xE1 && payload.len() >= 14 && payload.starts_with(b"Exif\0\0") {
                let tiff_off = (pos + 2 - seg_start) + 6;
                clear_exif_ifd1(&mut seg[tiff_off..]);
            }
            out.extend_from_slice(&seg);
        }
        pos = seg_end;
    }
    *bytes = out;
}

fn clear_exif_ifd1(tiff: &mut [u8]) {
    if tiff.len() < 8 {
        return;
    }
    let little = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return,
    };
    let u16_at = |off: usize| -> Option<u16> {
        let s = tiff.get(off..off + 2)?;
        Some(if little {
            u16::from_le_bytes([s[0], s[1]])
        } else {
            u16::from_be_bytes([s[0], s[1]])
        })
    };
    let u32_at = |off: usize| -> Option<u32> {
        let s = tiff.get(off..off + 4)?;
        Some(if little {
            u32::from_le_bytes([s[0], s[1], s[2], s[3]])
        } else {
            u32::from_be_bytes([s[0], s[1], s[2], s[3]])
        })
    };
    if u16_at(2) != Some(42) {
        return;
    }
    let Some(ifd0) = u32_at(4).map(|v| v as usize) else {
        return;
    };
    let Some(count) = u16_at(ifd0).map(|v| v as usize) else {
        return;
    };
    let Some(next_ptr_off) = ifd0.checked_add(2).and_then(|v| v.checked_add(count * 12)) else {
        return;
    };
    if next_ptr_off + 4 <= tiff.len() {
        tiff[next_ptr_off..next_ptr_off + 4].fill(0);
    }
}

// --- libturbojpeg transform & compress FFI ---

const TJPF_BGRA: c_int = 8;
const TJSAMP_420: c_int = 2;

const TJXOP_NONE: c_int = 0;
const TJXOP_HFLIP: c_int = 1;
const TJXOP_VFLIP: c_int = 2;
const TJXOP_TRANSPOSE: c_int = 3;
const TJXOP_TRANSVERSE: c_int = 4;
const TJXOP_ROT90: c_int = 5;
const TJXOP_ROT180: c_int = 6;
const TJXOP_ROT270: c_int = 7;

const TJXOPT_PERFECT: c_int = 1 << 0;
const TJXOPT_TRIM: c_int = 1 << 1;
const TJXOPT_CROP: c_int = 1 << 2;

fn exif_to_tjxop(exif: u16) -> c_int {
    match exif {
        2 => TJXOP_HFLIP,
        3 => TJXOP_ROT180,
        4 => TJXOP_VFLIP,
        5 => TJXOP_TRANSPOSE,
        6 => TJXOP_ROT90,
        7 => TJXOP_TRANSVERSE,
        8 => TJXOP_ROT270,
        _ => TJXOP_NONE,
    }
}

fn dest_mcu_size(subsamp: c_int, exif_orient: u16) -> (u32, u32) {
    // From turbojpeg.h tjMCUWidth / tjMCUHeight for TJSAMP_444..TJSAMP_24.
    let (w, h) = match subsamp {
        0 => (8, 8),   // 4:4:4
        1 => (16, 8),  // 4:2:2
        2 => (16, 16), // 4:2:0
        3 => (8, 8),   // GRAY
        4 => (8, 16),  // 4:4:0
        5 => (32, 8),  // 4:1:1
        6 => (8, 32),  // 4:4:1
        7 => (32, 16), // 4:1:0
        8 => (16, 32), // 2:4
        _ => (16, 16),
    };
    if exif_orient >= 5 {
        (h, w)
    } else {
        (w, h)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TjRegion {
    x: c_int,
    y: c_int,
    w: c_int,
    h: c_int,
}

#[repr(C)]
struct TjTransform {
    r: TjRegion,
    op: c_int,
    options: c_int,
    data: *mut c_void,
    custom_filter: *const c_void,
}

type InitHandle = unsafe extern "C" fn() -> *mut c_void;
type Destroy = unsafe extern "C" fn(*mut c_void) -> c_int;
type FreeBuf = unsafe extern "C" fn(*mut c_uchar);
type DecompressHeader3 = unsafe extern "C" fn(
    *mut c_void,
    *const c_uchar,
    c_ulong,
    *mut c_int,
    *mut c_int,
    *mut c_int,
    *mut c_int,
) -> c_int;
type Decompress2 = unsafe extern "C" fn(
    *mut c_void,
    *const c_uchar,
    c_ulong,
    *mut c_uchar,
    c_int,
    c_int,
    c_int,
    c_int,
    c_int,
) -> c_int;
type Compress2 = unsafe extern "C" fn(
    *mut c_void,
    *const c_uchar,
    c_int,
    c_int,
    c_int,
    c_int,
    *mut *mut c_uchar,
    *mut c_ulong,
    c_int,
    c_int,
    c_int,
) -> c_int;
type Transform = unsafe extern "C" fn(
    *mut c_void,
    *const c_uchar,
    c_ulong,
    c_int,
    *mut *mut c_uchar,
    *mut c_ulong,
    *mut TjTransform,
    c_int,
) -> c_int;

#[derive(Clone, Copy)]
struct TurboEditApi {
    init_decompress: InitHandle,
    init_compress: InitHandle,
    init_transform: InitHandle,
    destroy: Destroy,
    free_buf: FreeBuf,
    decompress_header3: DecompressHeader3,
    decompress2: Decompress2,
    compress2: Compress2,
    transform: Transform,
}

struct OwnedHandle<'a>(&'a TurboEditApi, *mut c_void);
impl Drop for OwnedHandle<'_> {
    fn drop(&mut self) {
        if !self.1.is_null() {
            // SAFETY: handle allocated by tjInit* and destroyed once here.
            unsafe {
                (self.0.destroy)(self.1);
            }
        }
    }
}

impl TurboEditApi {
    fn open() -> Option<Self> {
        let lib = Library::open("libturbojpeg.so.0")
            .or_else(|_| Library::open("libturbojpeg.so"))
            .ok()?;
        (|| -> Result<Self, String> {
            Ok(symbols!(
                lib,
                TurboEditApi {
                    init_decompress: InitHandle = "tjInitDecompress",
                    init_compress: InitHandle = "tjInitCompress",
                    init_transform: InitHandle = "tjInitTransform",
                    destroy: Destroy = "tjDestroy",
                    free_buf: FreeBuf = "tjFree",
                    decompress_header3: DecompressHeader3 = "tjDecompressHeader3",
                    decompress2: Decompress2 = "tjDecompress2",
                    compress2: Compress2 = "tjCompress2",
                    transform: Transform = "tjTransform",
                }
            ))
        })()
        .ok()
    }

    fn header(&self, jpeg: &[u8]) -> Option<(u32, u32, c_int)> {
        // SAFETY: tjInitDecompress returns an owned handle or null.
        let ptr = unsafe { (self.init_decompress)() };
        if ptr.is_null() {
            return None;
        }
        let handle = OwnedHandle(self, ptr);
        let (mut w, mut h, mut subsamp, mut cs) = (0, 0, 0, 0);
        // SAFETY: valid slice and writable stack locals.
        let rc = unsafe {
            (self.decompress_header3)(
                handle.1,
                jpeg.as_ptr(),
                jpeg.len() as c_ulong,
                &mut w,
                &mut h,
                &mut subsamp,
                &mut cs,
            )
        };
        (rc == 0 && w > 0 && h > 0).then_some((w as u32, h as u32, subsamp))
    }

    fn decode_bgra(&self, jpeg: &[u8], w: u32, h: u32) -> Option<Vec<u8>> {
        // SAFETY: tjInitDecompress returns an owned handle or null.
        let ptr = unsafe { (self.init_decompress)() };
        if ptr.is_null() {
            return None;
        }
        let handle = OwnedHandle(self, ptr);
        let len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        let mut out = vec![0u8; len];
        // SAFETY: valid buffers with exact byte sizes.
        let rc = unsafe {
            (self.decompress2)(
                handle.1,
                jpeg.as_ptr(),
                jpeg.len() as c_ulong,
                out.as_mut_ptr(),
                w as c_int,
                0,
                h as c_int,
                TJPF_BGRA,
                0,
            )
        };
        (rc == 0).then_some(out)
    }

    fn compress_bgra(
        &self,
        bgra: &[u8],
        w: u32,
        h: u32,
        subsamp: c_int,
        quality: c_int,
    ) -> Option<Vec<u8>> {
        // SAFETY: tjInitCompress returns an owned handle or null.
        let ptr = unsafe { (self.init_compress)() };
        if ptr.is_null() {
            return None;
        }
        let handle = OwnedHandle(self, ptr);
        let mut dst_buf: *mut c_uchar = std::ptr::null_mut();
        let mut dst_size: c_ulong = 0;
        let use_subsamp = if (0..=4).contains(&subsamp) {
            subsamp
        } else {
            TJSAMP_420
        };
        // SAFETY: valid BGRA input buffer; tjCompress2 allocates dst_buf which we free via tjFree.
        let rc = unsafe {
            (self.compress2)(
                handle.1,
                bgra.as_ptr(),
                w as c_int,
                0,
                h as c_int,
                TJPF_BGRA,
                &mut dst_buf,
                &mut dst_size,
                use_subsamp,
                quality,
                0,
            )
        };
        if rc != 0 || dst_buf.is_null() || dst_size == 0 {
            if !dst_buf.is_null() {
                // SAFETY: allocated by libturbojpeg.
                unsafe { (self.free_buf)(dst_buf) };
            }
            return None;
        }
        // SAFETY: dst_buf is valid for dst_size bytes until tjFree.
        let result = unsafe { std::slice::from_raw_parts(dst_buf, dst_size as usize) }.to_vec();
        // SAFETY: allocated by libturbojpeg.
        unsafe { (self.free_buf)(dst_buf) };
        Some(result)
    }

    fn transform(
        &self,
        jpeg: &[u8],
        op: c_int,
        options: c_int,
        region: TjRegion,
    ) -> Option<Vec<u8>> {
        // SAFETY: tjInitTransform returns an owned handle or null.
        let ptr = unsafe { (self.init_transform)() };
        if ptr.is_null() {
            return None;
        }
        let handle = OwnedHandle(self, ptr);
        let mut dst_buf: *mut c_uchar = std::ptr::null_mut();
        let mut dst_size: c_ulong = 0;
        let mut xform = TjTransform {
            r: region,
            op,
            options,
            data: std::ptr::null_mut(),
            custom_filter: std::ptr::null(),
        };
        // SAFETY: valid input slice and single TjTransform; output buffer freed via tjFree.
        let rc = unsafe {
            (self.transform)(
                handle.1,
                jpeg.as_ptr(),
                jpeg.len() as c_ulong,
                1,
                &mut dst_buf,
                &mut dst_size,
                &mut xform,
                0,
            )
        };
        if rc != 0 || dst_buf.is_null() || dst_size == 0 {
            if !dst_buf.is_null() {
                // SAFETY: allocated by libturbojpeg.
                unsafe { (self.free_buf)(dst_buf) };
            }
            return None;
        }
        // SAFETY: dst_buf is valid for dst_size bytes until tjFree.
        let result = unsafe { std::slice::from_raw_parts(dst_buf, dst_size as usize) }.to_vec();
        // SAFETY: allocated by libturbojpeg.
        unsafe { (self.free_buf)(dst_buf) };
        Some(result)
    }
}

fn edit_api() -> Option<&'static TurboEditApi> {
    static API: LazyLock<Option<TurboEditApi>> = LazyLock::new(TurboEditApi::open);
    API.as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "flea-image-edit-{tag}-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    /// Injects a minimal APP1 Exif segment with IFD0 Orientation `orient` into a valid JPEG.
    fn inject_exif_orientation(jpeg: &[u8], orient: u16) -> Vec<u8> {
        let mut app1 = b"Exif\0\0II".to_vec();
        app1.extend_from_slice(&42u16.to_le_bytes());
        app1.extend_from_slice(&8u32.to_le_bytes());
        app1.extend_from_slice(&1u16.to_le_bytes());
        app1.extend_from_slice(&0x0112u16.to_le_bytes());
        app1.extend_from_slice(&3u16.to_le_bytes());
        app1.extend_from_slice(&1u32.to_le_bytes());
        app1.extend_from_slice(&orient.to_le_bytes());
        app1.extend_from_slice(&0u16.to_le_bytes());
        app1.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0

        let mut out = Vec::with_capacity(jpeg.len() + app1.len() + 4);
        out.extend_from_slice(&jpeg[0..2]); // SOI
        out.push(0xFF);
        out.push(0xE1);
        out.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(&app1);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[test]
    fn exif_orientation_d4_group_identities_hold() {
        for o in 1u16..=8 {
            let mut r = o;
            let mut l = o;
            for _ in 0..4 {
                r = compose_exif_orientation(r, RotateDir::Right);
                l = compose_exif_orientation(l, RotateDir::Left);
            }
            assert_eq!(r, o, "4 right rotations restore orientation {o}");
            assert_eq!(l, o, "4 left rotations restore orientation {o}");
            assert_eq!(
                compose_exif_orientation(compose_exif_orientation(o, RotateDir::Right), RotateDir::Left),
                o,
                "right then left restores orientation {o}"
            );
        }
    }

    #[test]
    fn rotate_jpeg_with_exif_is_lossless_and_roundtrips_exactly() {
        let dir = temp_dir("exif-rot");
        let path = dir.join("camera.jpg");
        image::RgbImage::from_pixel(160, 96, image::Rgb([120, 80, 200]))
            .save(&path)
            .unwrap();
        let orig = inject_exif_orientation(&fs::read(&path).unwrap(), 1);
        fs::write(&path, &orig).unwrap();

        let out = rotate_file(&path, RotateDir::Right).unwrap();
        assert_eq!(out.new_dims, (96, 160));
        assert_eq!(locate_exif_orientation(&fs::read(&path).unwrap()).unwrap().value, 6);

        let out2 = rotate_file(&path, RotateDir::Left).unwrap();
        assert_eq!(out2.new_dims, (160, 96));
        assert_eq!(fs::read(&path).unwrap(), orig, "EXIF rotate is 100% lossless");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_and_crop_jpeg_without_exif_and_save_copy() {
        let dir = temp_dir("plain-jpg");
        let path = dir.join("photo.jpg");
        image::RgbImage::from_fn(320, 192, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
        })
        .save(&path)
        .unwrap();

        let rot = rotate_file(&path, RotateDir::Right).unwrap();
        assert_eq!(rot.new_dims, (192, 320));

        // Save Copy leaves original untouched and creates photo-crop.jpg.
        let copy = crop_file(
            &path,
            CropRect {
                x: 20,
                y: 40,
                w: 100,
                h: 120,
            },
            true,
        )
        .unwrap();
        assert_eq!(copy.path, dir.join("photo-crop.jpg"));
        assert_eq!(copy.new_dims, (100, 120));
        assert_eq!(super::super::turbo_jpeg::read_upright_dims(&path), Some((192, 320)));

        // In-place crop updates original.
        let in_place = crop_file(
            &path,
            CropRect {
                x: 10,
                y: 10,
                w: 80,
                h: 60,
            },
            false,
        )
        .unwrap();
        assert_eq!(in_place.path, path);
        assert_eq!(in_place.new_dims, (80, 60));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lossless_high_res_jpeg_crop_bakes_exif_and_resets_orientation() {
        if edit_api().is_none() {
            return;
        }
        let dir = temp_dir("hires-crop");
        let path = dir.join("big.jpg");
        // 1920x1600 with EXIF orientation 6 (Rotate90 -> upright 1600x1920).
        image::RgbImage::from_pixel(1920, 1600, image::Rgb([40, 160, 90]))
            .save(&path)
            .unwrap();
        let with_exif = inject_exif_orientation(&fs::read(&path).unwrap(), 6);
        fs::write(&path, &with_exif).unwrap();
        assert_eq!(super::super::turbo_jpeg::read_upright_dims(&path), Some((1600, 1920)));

        let out = crop_file(
            &path,
            CropRect {
                x: 160,
                y: 160,
                w: 800,
                h: 640,
            },
            false,
        )
        .unwrap();
        assert_eq!(out.new_dims, (800, 640));
        assert_eq!(
            locate_exif_orientation(&fs::read(&path).unwrap()).map(|t| t.value),
            Some(1),
            "EXIF orientation is reset to Normal (1) after baking into DCT crop"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_and_crop_png_work_atomically() {
        let dir = temp_dir("png-edit");
        let path = dir.join("ui.png");
        image::RgbaImage::from_pixel(120, 80, image::Rgba([10, 20, 30, 255]))
            .save(&path)
            .unwrap();

        let rot = rotate_file(&path, RotateDir::Left).unwrap();
        assert_eq!(rot.new_dims, (80, 120));

        let cropped = crop_file(
            &path,
            CropRect {
                x: 10,
                y: 20,
                w: 40,
                h: 50,
            },
            false,
        )
        .unwrap();
        assert_eq!(cropped.new_dims, (40, 50));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_render_image_swaps_dimensions_and_pixels() {
        let mut rgba = RgbaImage::new(2, 3);
        rgba.put_pixel(0, 0, image::Rgba([1, 2, 3, 255]));
        rgba.put_pixel(1, 2, image::Rgba([4, 5, 6, 255]));
        let img = RenderImage::new(vec![image::Frame::new(rgba)]);

        let right = rotate_render_image(&img, RotateDir::Right).unwrap();
        assert_eq!((right.size(0).width.0, right.size(0).height.0), (3, 2));
        // (0, 0) -> (h - 1 - 0, 0) = (2, 0)
        let bytes = right.as_bytes(0).unwrap();
        assert_eq!(&bytes[2 * 4..3 * 4], &[1, 2, 3, 255]);
        // (1, 2) -> (0, 1)
        assert_eq!(&bytes[3 * 4..4 * 4], &[4, 5, 6, 255]);
    }
}
