//! Fast JPEG decoding via system libturbojpeg (dlopen):
//! 1. Instant optimistic preview (<2ms) from embedded FPXR / MPF / EXIF JPEGs in the first 256 KiB,
//!    with automatic letterbox cropping and EXIF orientation.
//! 2. Parallel DRI-stripe + DCT-scaled full/Retina decoding (~50-70ms for a 40 MP Fuji JPEG)
//!    with dynamic work-stealing across CPU cores and automatic fallback to single-threaded decode.
use crate::g2::media_preview::helper::dl::{symbols, Library};
use flea::ui_logic_preview_core::pixels::{MAX_PICTURE_BYTES, MAX_SOURCE_PIXELS};
use gpui::RenderImage;
use image::{metadata::Orientation, DynamicImage, RgbaImage};
use std::{
    ffi::{c_int, c_uchar, c_ulong, c_void},
    io::{Read, Seek, SeekFrom},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, LazyLock,
    },
};

const TJPF_BGRA: c_int = 8;
const TJFLAG_FASTUPSAMPLE: c_int = 256;
const TJFLAG_FASTDCT: c_int = 2048;

/// Maximum header bytes read for instant metadata + embedded preview extraction.
const HEADER_READ_LIMIT: usize = 256 * 1024;
/// Maximum size of a secondary MPF preview image to fetch from a trailing offset.
const MAX_MPF_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
/// Minimum file size to bother with parallel DRI splitting.
const PARALLEL_MIN_BYTES: usize = 512 * 1024;

type InitDecompress = unsafe extern "C" fn() -> *mut c_void;
type Destroy = unsafe extern "C" fn(*mut c_void) -> c_int;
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

#[derive(Clone, Copy)]
struct TurboJpeg {
    init_decompress: InitDecompress,
    destroy: Destroy,
    decompress_header3: DecompressHeader3,
    decompress2: Decompress2,
}

struct Handle<'a>(&'a TurboJpeg, *mut c_void);
impl Drop for Handle<'_> {
    fn drop(&mut self) {
        if !self.1.is_null() {
            // SAFETY: handle was allocated by tjInitDecompress and is destroyed once here.
            unsafe {
                (self.0.destroy)(self.1);
            }
        }
    }
}

impl TurboJpeg {
    fn open() -> Option<Self> {
        let lib = Library::open("libturbojpeg.so.0")
            .or_else(|_| Library::open("libturbojpeg.so"))
            .ok()?;
        let api = (|| -> Result<Self, String> {
            Ok(symbols!(
                lib,
                TurboJpeg {
                    init_decompress: InitDecompress = "tjInitDecompress",
                    destroy: Destroy = "tjDestroy",
                    decompress_header3: DecompressHeader3 = "tjDecompressHeader3",
                    decompress2: Decompress2 = "tjDecompress2",
                }
            ))
        })()
        .ok()?;
        Some(api)
    }

    fn handle(&self) -> Option<Handle<'_>> {
        // SAFETY: tjInitDecompress takes no arguments and returns an owned handle or null.
        let ptr = unsafe { (self.init_decompress)() };
        if ptr.is_null() {
            None
        } else {
            Some(Handle(self, ptr))
        }
    }

    fn decode_bgra(&self, jpeg: &[u8], out_w: u32, out_h: u32, flags: c_int) -> Option<Vec<u8>> {
        let handle = self.handle()?;
        let len = (out_w as usize).checked_mul(out_h as usize)?.checked_mul(4)?;
        let mut out = vec![0u8; len];
        // SAFETY: `jpeg` and `out` are valid for the duration of tjDecompress2 with exact byte lengths.
        let rc = unsafe {
            (self.decompress2)(
                handle.1,
                jpeg.as_ptr(),
                jpeg.len() as c_ulong,
                out.as_mut_ptr(),
                out_w as c_int,
                0,
                out_h as c_int,
                TJPF_BGRA,
                flags,
            )
        };
        (rc == 0).then_some(out)
    }

    fn header(&self, jpeg: &[u8]) -> Option<(u32, u32)> {
        let handle = self.handle()?;
        let (mut w, mut h, mut subsamp, mut cs) = (0, 0, 0, 0);
        // SAFETY: `jpeg` is valid and all out pointers are writable stack locals.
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
        if rc == 0 && w > 0 && h > 0 {
            Some((w as u32, h as u32))
        } else {
            None
        }
    }
}

fn api() -> Option<&'static TurboJpeg> {
    static API: LazyLock<Option<TurboJpeg>> = LazyLock::new(TurboJpeg::open);
    API.as_ref()
}

/// True when `name` has a JPEG filename extension.
pub(crate) fn is_jpeg_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "jpe" | "jfif"
            )
        })
}

/// Instant header dimensions + optional decoded embedded preview (Stage 0).
pub(crate) struct FastPreview {
    /// Upright display dimensions (after EXIF orientation).
    pub upright: (u32, u32),
    /// Decoded, aspect-cropped, EXIF-oriented embedded preview image, when present.
    pub image: Option<Arc<RenderImage>>,
}

/// Reads only the JPEG header (first 256 KiB) to obtain upright dimensions (after EXIF orientation)
/// without decoding any embedded preview.
pub(crate) fn read_upright_dims(path: &Path) -> Option<(u32, u32)> {
    let mut file = flea::backend::regfile::open_regular(path)?;
    let file_len = file.metadata().ok()?.len();
    if file_len < 4 || file_len > MAX_PICTURE_BYTES {
        return None;
    }
    let to_read = (file_len as usize).min(HEADER_READ_LIMIT);
    let mut head = vec![0u8; to_read];
    let mut filled = 0;
    while filled < to_read {
        match file.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    head.truncate(filled);
    if head.len() < 4 || head[0] != 0xFF || head[1] != 0xD8 {
        return None;
    }
    let parsed = parse_header_and_embeds(&head, file_len);
    let (src_w, src_h) = parsed.main_dims?;
    let orient = parsed.orientation;
    Some(if orient.to_exif() >= 5 {
        (src_h, src_w)
    } else {
        (src_w, src_h)
    })
}

/// Reads only the JPEG header (first 256 KiB, plus optional MPF preview slice) to produce
/// upright dimensions and an instant optimistic preview image in ~1-2 ms.
pub(crate) fn read_header_and_preview(path: &Path) -> Option<FastPreview> {
    let mut file = flea::backend::regfile::open_regular(path)?;
    let file_len = file.metadata().ok()?.len();
    if file_len < 4 || file_len > MAX_PICTURE_BYTES {
        return None;
    }
    let to_read = (file_len as usize).min(HEADER_READ_LIMIT);
    let mut head = vec![0u8; to_read];
    let mut filled = 0;
    while filled < to_read {
        match file.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    head.truncate(filled);
    if head.len() < 4 || head[0] != 0xFF || head[1] != 0xD8 {
        return None;
    }

    let parsed = parse_header_and_embeds(&head, file_len);
    let (src_w, src_h) = parsed.main_dims?;
    let orient = parsed.orientation;
    let upright = if orient.to_exif() >= 5 {
        (src_h, src_w)
    } else {
        (src_w, src_h)
    };

    let image = api().and_then(|tj| {
        // Check if an MPF secondary image exists and is larger than any header-embedded JPEG.
        let mut best_bytes: Option<Vec<u8>> = None;
        let mut best_area: u64 = 0;
        let mut best_dims: (u32, u32) = (0, 0);

        for (start, end) in parsed.header_embeds {
            let slice = &head[start..end];
            if let Some((ew, eh)) = tj.header(slice) {
                let area = u64::from(ew) * u64::from(eh);
                if area > best_area && area <= 4_000_000 {
                    best_area = area;
                    best_dims = (ew, eh);
                    best_bytes = Some(slice.to_vec());
                }
            }
        }

        if let Some((mpf_off, mpf_len)) = parsed.mpf_preview {
            if mpf_len > 0
                && mpf_len <= MAX_MPF_PREVIEW_BYTES as u64
                && mpf_off.saturating_add(mpf_len) <= file_len
                && file.seek(SeekFrom::Start(mpf_off)).is_ok()
            {
                let mut mpf_buf = vec![0u8; mpf_len as usize];
                if file.read_exact(&mut mpf_buf).is_ok() {
                    if let Some((ew, eh)) = tj.header(&mpf_buf) {
                        let area = u64::from(ew) * u64::from(eh);
                        if area > best_area && area <= 4_000_000 {
                            best_dims = (ew, eh);
                            best_bytes = Some(mpf_buf);
                        }
                    }
                }
            }
        }

        let bytes = best_bytes?;
        let (ew, eh) = best_dims;
        let bgra = tj.decode_bgra(&bytes, ew, eh, TJFLAG_FASTDCT | TJFLAG_FASTUPSAMPLE)?;
        let mut img = RgbaImage::from_raw(ew, eh, bgra)?;
        img = crop_letterbox_to_aspect(img, src_w, src_h);
        let mut dynamic = DynamicImage::ImageRgba8(img);
        dynamic.apply_orientation(orient);
        Some(Arc::new(RenderImage::new(vec![image::Frame::new(
            dynamic.into_rgba8(),
        )])))
    });

    Some(FastPreview { upright, image })
}

/// Decodes a JPEG scaled to `target` physical pixels using libturbojpeg DCT scaling
/// and multi-core DRI stripe parallelism when restart markers are present.
pub(crate) fn decode_scaled(
    path: &Path,
    target: (u32, u32),
    current: &dyn Fn() -> bool,
    max_threads: usize,
) -> Result<Arc<RenderImage>, ()> {
    let tj = api().ok_or(())?;
    if !current() || target.0 == 0 || target.1 == 0 {
        return Err(());
    }
    let mut file = flea::backend::regfile::open_regular(path).ok_or(())?;
    let file_len = file.metadata().map_err(|_| ())?.len();
    if file_len < 4 || file_len > MAX_PICTURE_BYTES {
        return Err(());
    }
    let mut data = Vec::with_capacity(file_len as usize);
    file.read_to_end(&mut data).map_err(|_| ())?;
    if !current() {
        return Err(());
    }
    decode_scaled_bytes(tj, &data, target, current, max_threads)
}

fn decode_scaled_bytes(
    tj: &TurboJpeg,
    data: &[u8],
    target: (u32, u32),
    current: &dyn Fn() -> bool,
    max_threads: usize,
) -> Result<Arc<RenderImage>, ()> {
    let (src_w, src_h) = tj.header(data).ok_or(())?;
    if u64::from(src_w) * u64::from(src_h) > MAX_SOURCE_PIXELS {
        return Err(());
    }
    let orient = parse_header_and_embeds(&data[..data.len().min(HEADER_READ_LIMIT)], data.len() as u64).orientation;
    let stored = match orient.to_exif() {
        5..=8 => (target.1, target.0),
        _ => target,
    };
    let stored = super::photo_frames::within_source((src_w, src_h), stored);

    // Choose the largest DCT downscale factor (1/8, 1/4, 1/2, 1/1) that still covers `stored`.
    let denom = [8u32, 4, 2, 1]
        .into_iter()
        .find(|&d| src_w.div_ceil(d) >= stored.0 && src_h.div_ceil(d) >= stored.1)
        .unwrap_or(1);

    let dec_w = src_w.div_ceil(denom);
    let dec_h = src_h.div_ceil(denom);
    let flags = TJFLAG_FASTDCT | TJFLAG_FASTUPSAMPLE;

    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(max_threads.max(1));

    let bgra = if data.len() >= PARALLEL_MIN_BYTES && threads >= 2 {
        decode_dri_parallel(tj, data, denom as usize, threads, flags, current)
            .or_else(|| {
                if !current() {
                    return None;
                }
                tj.decode_bgra(data, dec_w, dec_h, flags)
            })
            .ok_or(())?
    } else {
        tj.decode_bgra(data, dec_w, dec_h, flags).ok_or(())?
    };

    if !current() {
        return Err(());
    }

    // Exact resize from the already-small DCT-scaled BGRA image to `stored`.
    let pixels = if (dec_w, dec_h) == stored {
        RgbaImage::from_raw(dec_w, dec_h, bgra).ok_or(())?
    } else if stored.0 <= dec_w && stored.1 <= dec_h {
        let reduced = super::resize::reduce::<4>(&bgra, (dec_w, dec_h), stored, [0, 1, 2, 3]);
        RgbaImage::from_raw(stored.0, stored.1, reduced).ok_or(())?
    } else {
        let src_img = RgbaImage::from_raw(dec_w, dec_h, bgra).ok_or(())?;
        image::imageops::resize(
            &src_img,
            stored.0,
            stored.1,
            image::imageops::FilterType::CatmullRom,
        )
    };

    let mut upright = DynamicImage::ImageRgba8(pixels);
    upright.apply_orientation(orient);
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(
        upright.into_rgba8(),
    )])))
}

struct DriInfo {
    width: u16,
    height: u16,
    dri: u16,
    mcu_w: u16,
    mcu_h: u16,
    sos_data_offset: usize,
    minimal_header: Vec<u8>,
    sof_height_offset: usize,
}

fn parse_dri_info(data: &[u8]) -> Option<DriInfo> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    let mut dri = 0u16;
    let mut width = 0u16;
    let mut height = 0u16;
    let mut mcu_w = 8u16;
    let mut mcu_h = 8u16;
    let mut minimal_header = Vec::with_capacity(1024);
    minimal_header.extend_from_slice(&[0xFF, 0xD8]);
    let mut sof_height_offset = 0usize;

    while pos + 4 <= data.len() {
        if data[pos] != 0xFF {
            return None;
        }
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= data.len() {
            return None;
        }
        let marker = data[pos];
        pos += 1;
        if marker == 0xD9 || marker == 0x00 {
            return None;
        }
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if pos + 2 > data.len() {
            return None;
        }
        let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        if len < 2 || pos + len > data.len() {
            return None;
        }
        // Preserve tables, SOF0, DRI, SOS, Adobe APP14 (color space) in minimal stripe header.
        if matches!(marker, 0xDB | 0xC4 | 0xDD | 0xC0 | 0xDA | 0xEE) {
            if marker == 0xC0 {
                sof_height_offset = minimal_header.len() + 5;
            }
            minimal_header.push(0xFF);
            minimal_header.push(marker);
            minimal_header.extend_from_slice(&data[pos..pos + len]);
        }
        match marker {
            0xDD if len == 4 => {
                dri = u16::from_be_bytes([data[pos + 2], data[pos + 3]]);
            }
            0xC0 => {
                if len < 8 {
                    return None;
                }
                height = u16::from_be_bytes([data[pos + 3], data[pos + 4]]);
                width = u16::from_be_bytes([data[pos + 5], data[pos + 6]]);
                let ncomp = data[pos + 7] as usize;
                if len < 8 + ncomp * 3 {
                    return None;
                }
                let mut max_h = 1u16;
                let mut max_v = 1u16;
                for c in 0..ncomp {
                    let hv = data[pos + 8 + c * 3 + 1];
                    max_h = max_h.max((hv >> 4) as u16);
                    max_v = max_v.max((hv & 0xF) as u16);
                }
                mcu_w = max_h * 8;
                mcu_h = max_v * 8;
            }
            // Progressive or non-baseline: use single-threaded turbojpeg.
            0xC1..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => return None,
            0xDA => {
                let sos_data_offset = pos + len;
                if sof_height_offset == 0 || width == 0 || height == 0 || dri == 0 {
                    return None;
                }
                return Some(DriInfo {
                    width,
                    height,
                    dri,
                    mcu_w,
                    mcu_h,
                    sos_data_offset,
                    minimal_header,
                    sof_height_offset,
                });
            }
            _ => {}
        }
        pos += len;
    }
    None
}

fn find_restart_offsets_parallel(scan: &[u8], threads: usize) -> (Vec<(usize, u8)>, usize) {
    let chunk_size = scan.len().div_ceil(threads).max(4096);
    let mut partials: Vec<(Vec<(usize, u8)>, Option<usize>)> = Vec::with_capacity(threads);
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        let mut start = 0usize;
        while start < scan.len() {
            let end = (start + chunk_size).min(scan.len());
            handles.push(scope.spawn(move || {
                let mut found = Vec::with_capacity(12_000);
                let mut eoi = None;
                let mut i = start;
                while i < end {
                    let Some(rel) = scan[i..end].iter().position(|&b| b == 0xFF) else {
                        break;
                    };
                    i += rel;
                    if i + 1 >= scan.len() {
                        break;
                    }
                    let next = scan[i + 1];
                    if next == 0x00 {
                        i += 2;
                    } else if (0xD0..=0xD7).contains(&next) {
                        found.push((i + 2, next));
                        i += 2;
                    } else if next == 0xD9 {
                        eoi = Some(i);
                        break;
                    } else if next == 0xFF {
                        i += 1;
                    } else {
                        i += 2;
                    }
                }
                (found, eoi)
            }));
            start = end;
        }
        for handle in handles {
            if let Ok(part) = handle.join() {
                partials.push(part);
            }
        }
    });
    let total: usize = partials.iter().map(|p| p.0.len()).sum();
    let mut offsets = Vec::with_capacity(total);
    let mut eoi = scan.len();
    for (part, part_eoi) in partials {
        offsets.extend_from_slice(&part);
        if let Some(e) = part_eoi {
            eoi = e;
            break;
        }
    }
    (offsets, eoi)
}

fn decode_dri_parallel(
    tj: &TurboJpeg,
    data: &[u8],
    denom: usize,
    threads: usize,
    flags: c_int,
    current: &dyn Fn() -> bool,
) -> Option<Vec<u8>> {
    let info = parse_dri_info(data)?;
    let scan = &data[info.sos_data_offset..];
    let (rst_offsets, eoi) = find_restart_offsets_parallel(scan, threads);
    if !current() || rst_offsets.is_empty() {
        return None;
    }

    let mcus_per_row = (info.width as usize).div_ceil(info.mcu_w as usize);
    let mcu_rows = (info.height as usize).div_ceil(info.mcu_h as usize);
    let dri = info.dri as usize;

    // Every stripe boundary must align to:
    // 1) an exact MCU row,
    // 2) a multiple of 8 restart markers (starts right after RST7 so next is RST0),
    // 3) an exact scaled output row (pixel_y0 % denom == 0).
    let mut row_step = 1usize;
    while (row_step * mcus_per_row) % (dri * 8) != 0
        || (row_step * info.mcu_h as usize) % denom != 0
    {
        row_step += 1;
        if row_step >= mcu_rows {
            return None;
        }
    }
    let rst_per_step = (row_step * mcus_per_row) / dri;
    let steps_total = mcu_rows / row_step;
    if steps_total < 2 {
        return None;
    }

    let out_w = (info.width as usize).div_ceil(denom);
    let out_h = (info.height as usize).div_ceil(denom);
    let mut out = vec![0u8; out_w.checked_mul(out_h)?.checked_mul(4)?];

    // Use 2x as many stripes as threads with atomic work-stealing so heterogeneous
    // P-cores / E-cores (Apple M2) finish simultaneously with zero straggler tail.
    let stripe_count = (threads * 2).min(steps_total);
    let mut jobs: Vec<(&mut [u8], usize, usize, usize, usize)> = Vec::with_capacity(stripe_count);
    let mut remaining: &mut [u8] = &mut out;

    for t in 0..stripe_count {
        let s0 = (t * steps_total) / stripe_count;
        let s1 = ((t + 1) * steps_total) / stripe_count;
        let start_mcu_row = s0 * row_step;
        let end_mcu_row = if t + 1 == stripe_count {
            mcu_rows
        } else {
            s1 * row_step
        };
        let scan_start = if s0 == 0 {
            0
        } else {
            let &(off, marker) = rst_offsets.get(s0 * rst_per_step - 1)?;
            if marker != 0xD7 {
                return None;
            }
            off
        };
        let scan_end = if t + 1 == stripe_count {
            eoi
        } else {
            let &(off, marker) = rst_offsets.get(s1 * rst_per_step - 1)?;
            if marker != 0xD7 || off < 2 {
                return None;
            }
            off - 2
        };
        if scan_end <= scan_start || scan_end > scan.len() {
            return None;
        }
        let pixel_y0 = start_mcu_row * info.mcu_h as usize;
        let pixel_y1 = (end_mcu_row * info.mcu_h as usize).min(info.height as usize);
        let stripe_src_h = pixel_y1.checked_sub(pixel_y0)?;
        if stripe_src_h == 0 || stripe_src_h > u16::MAX as usize {
            return None;
        }
        let stripe_out_h = stripe_src_h.div_ceil(denom);
        let byte_len = stripe_out_h.checked_mul(out_w)?.checked_mul(4)?;
        if byte_len > remaining.len() {
            return None;
        }
        let (chunk, rest) = remaining.split_at_mut(byte_len);
        remaining = rest;
        jobs.push((chunk, stripe_src_h, stripe_out_h, scan_start, scan_end));
    }

    // Wrap disjoint mutable slices in Sync-safe raw pointers for dynamic work-stealing.
    struct WorkItem {
        ptr: usize,
        stripe_src_h: usize,
        stripe_out_h: usize,
        scan_start: usize,
        scan_end: usize,
    }
    let items: Vec<WorkItem> = jobs
        .iter_mut()
        .map(|(chunk, src_h, out_h, s0, s1)| WorkItem {
            ptr: chunk.as_mut_ptr() as usize,
            stripe_src_h: *src_h,
            stripe_out_h: *out_h,
            scan_start: *s0,
            scan_end: *s1,
        })
        .collect();

    let next_job = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let header = &info.minimal_header;
    let sof_height_offset = info.sof_height_offset;

    std::thread::scope(|scope| {
        for _ in 0..threads.min(items.len()) {
            scope.spawn(|| {
                let Some(handle) = tj.handle() else {
                    failed.store(true, Ordering::Relaxed);
                    return;
                };
                let mut scratch = Vec::new();
                loop {
                    if failed.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next_job.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(idx) else {
                        break;
                    };
                    let slice_len = item.scan_end - item.scan_start;
                    scratch.clear();
                    scratch.reserve(header.len() + slice_len + 2);
                    scratch.extend_from_slice(header);
                    let h_bytes = (item.stripe_src_h as u16).to_be_bytes();
                    scratch[sof_height_offset] = h_bytes[0];
                    scratch[sof_height_offset + 1] = h_bytes[1];
                    scratch.extend_from_slice(&scan[item.scan_start..item.scan_end]);
                    scratch.extend_from_slice(&[0xFF, 0xD9]);
                    // SAFETY: each WorkItem owns a disjoint sub-slice of `out` sized exactly
                    // `stripe_out_h * out_w * 4` bytes, and `jobs` lives past `scope`.
                    let rc = unsafe {
                        (tj.decompress2)(
                            handle.1,
                            scratch.as_ptr(),
                            scratch.len() as c_ulong,
                            item.ptr as *mut u8,
                            out_w as c_int,
                            0,
                            item.stripe_out_h as c_int,
                            TJPF_BGRA,
                            flags,
                        )
                    };
                    if rc != 0 {
                        failed.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            });
        }
    });

    drop(jobs);
    if failed.load(Ordering::Relaxed) || !current() {
        return None;
    }
    Some(out)
}

struct ParsedHeader {
    main_dims: Option<(u32, u32)>,
    orientation: Orientation,
    header_embeds: Vec<(usize, usize)>,
    mpf_preview: Option<(u64, u64)>,
}

fn parse_header_and_embeds(head: &[u8], file_len: u64) -> ParsedHeader {
    let mut out = ParsedHeader {
        main_dims: None,
        orientation: Orientation::NoTransforms,
        header_embeds: Vec::new(),
        mpf_preview: None,
    };
    let mut pos = 2usize;
    while pos + 4 <= head.len() {
        if head[pos] != 0xFF {
            break;
        }
        while pos < head.len() && head[pos] == 0xFF {
            pos += 1;
        }
        if pos >= head.len() {
            break;
        }
        let marker = head[pos];
        pos += 1;
        if marker == 0xD9 || marker == 0xDA || marker == 0x00 {
            break;
        }
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if pos + 2 > head.len() {
            break;
        }
        let len = u16::from_be_bytes([head[pos], head[pos + 1]]) as usize;
        if len < 2 || pos + len > head.len() {
            break;
        }
        let payload_start = pos + 2;
        let payload_end = pos + len;
        let payload = &head[payload_start..payload_end];
        match marker {
            0xC0..=0xC3 => {
                if payload.len() >= 5 {
                    let h = u16::from_be_bytes([payload[1], payload[2]]) as u32;
                    let w = u16::from_be_bytes([payload[3], payload[4]]) as u32;
                    if w > 0 && h > 0 {
                        out.main_dims = Some((w, h));
                    }
                }
            }
            0xE1 => {
                if payload.starts_with(b"Exif\0\0") {
                    if let Some(o) = parse_tiff_orientation(&payload[6..]) {
                        out.orientation = o;
                    }
                    if let Some((rel_s, rel_e)) = find_embedded_jpeg(payload) {
                        out.header_embeds
                            .push((payload_start + rel_s, payload_start + rel_e));
                    }
                }
            }
            0xE2 => {
                if payload.starts_with(b"MPF\0") {
                    let mpf_tiff_base = (payload_start + 4) as u64;
                    if let Some(preview) = parse_mpf_preview(&payload[4..], mpf_tiff_base, file_len)
                    {
                        out.mpf_preview = Some(preview);
                    }
                } else if let Some((rel_s, rel_e)) = find_embedded_jpeg(payload) {
                    out.header_embeds
                        .push((payload_start + rel_s, payload_start + rel_e));
                }
            }
            _ => {}
        }
        pos += len;
    }
    out
}

fn find_embedded_jpeg(payload: &[u8]) -> Option<(usize, usize)> {
    let start = payload.windows(3).position(|w| w == [0xFF, 0xD8, 0xFF])?;
    // Find the last EOI after start inside this APP segment.
    let end_rel = payload[start + 3..]
        .windows(2)
        .rposition(|w| w == [0xFF, 0xD9])?;
    let end = start + 3 + end_rel + 2;
    (end > start + 64).then_some((start, end))
}

fn parse_tiff_orientation(tiff: &[u8]) -> Option<Orientation> {
    if tiff.len() < 8 {
        return None;
    }
    let le = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |off: usize| -> Option<u16> {
        let bytes = tiff.get(off..off + 2)?;
        Some(if le {
            u16::from_le_bytes([bytes[0], bytes[1]])
        } else {
            u16::from_be_bytes([bytes[0], bytes[1]])
        })
    };
    let u32_at = |off: usize| -> Option<u32> {
        let bytes = tiff.get(off..off + 4)?;
        Some(if le {
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        } else {
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        })
    };
    if u16_at(2)? != 42 {
        return None;
    }
    let ifd = u32_at(4)? as usize;
    let count = u16_at(ifd)? as usize;
    for i in 0..count.min(256) {
        let entry = ifd + 2 + i * 12;
        if u16_at(entry)? == 0x0112 {
            let val = u16_at(entry + 8)?;
            return Orientation::from_exif(val as u8);
        }
    }
    None
}

fn parse_mpf_preview(tiff: &[u8], tiff_base: u64, file_len: u64) -> Option<(u64, u64)> {
    if tiff.len() < 8 {
        return None;
    }
    let le = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |off: usize| -> Option<u16> {
        let bytes = tiff.get(off..off + 2)?;
        Some(if le {
            u16::from_le_bytes([bytes[0], bytes[1]])
        } else {
            u16::from_be_bytes([bytes[0], bytes[1]])
        })
    };
    let u32_at = |off: usize| -> Option<u32> {
        let bytes = tiff.get(off..off + 4)?;
        Some(if le {
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        } else {
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        })
    };
    if u16_at(2)? != 42 {
        return None;
    }
    let ifd = u32_at(4)? as usize;
    let count = u16_at(ifd)? as usize;
    let mut num_images = 0usize;
    let mut entries_off = 0usize;
    for i in 0..count.min(64) {
        let entry = ifd + 2 + i * 12;
        match u16_at(entry)? {
            0xB001 => num_images = u32_at(entry + 8)? as usize,
            0xB002 => entries_off = u32_at(entry + 8)? as usize,
            _ => {}
        }
    }
    if num_images < 2 || entries_off == 0 {
        return None;
    }
    let mut best: Option<(u64, u64)> = None;
    for i in 1..num_images.min(8) {
        let off = entries_off + i * 16;
        let size = u32_at(off + 4)? as u64;
        let rel_offset = u32_at(off + 8)? as u64;
        if rel_offset == 0 || size < 1024 || size > MAX_MPF_PREVIEW_BYTES as u64 {
            continue;
        }
        let abs_offset = tiff_base.checked_add(rel_offset)?;
        if abs_offset.checked_add(size)? <= file_len
            && best.is_none_or(|(_, best_size)| size > best_size)
        {
            best = Some((abs_offset, size));
        }
    }
    best
}

/// Crops pure-black letterbox bars from a 4:3 embedded preview (such as Fuji's 640x480 FPXR)
/// so it matches the main image's exact aspect ratio (e.g. 3:2 -> 640x426) with zero layout jump.
fn crop_letterbox_to_aspect(img: RgbaImage, src_w: u32, src_h: u32) -> RgbaImage {
    let (ew, eh) = img.dimensions();
    if ew == 0 || eh == 0 || src_w == 0 || src_h == 0 {
        return img;
    }
    let src_ratio = f64::from(src_w) / f64::from(src_h);
    let emb_ratio = f64::from(ew) / f64::from(eh);
    if (src_ratio - emb_ratio).abs() < 0.03 {
        return img;
    }
    let raw = img.as_raw();
    if src_ratio > emb_ratio {
        // Main image is wider than embedded preview -> check for black top/bottom bars.
        let target_h = ((f64::from(ew) / src_ratio).round() as u32).clamp(1, eh);
        let pad = (eh - target_h) / 2;
        if pad < 2 {
            return img;
        }
        let row_dark = |y: u32| -> bool {
            let start = y as usize * ew as usize * 4;
            let row = &raw[start..start + ew as usize * 4];
            let sum: u64 = row
                .chunks_exact(4)
                .map(|p| u64::from(p[0]) + u64::from(p[1]) + u64::from(p[2]))
                .sum();
            sum < u64::from(ew) * 3 * 16
        };
        if row_dark(0) && row_dark(pad.saturating_sub(2)) && row_dark(eh - 1) {
            let mut cropped = Vec::with_capacity(ew as usize * target_h as usize * 4);
            let row_bytes = ew as usize * 4;
            for y in pad..(pad + target_h) {
                let start = y as usize * row_bytes;
                cropped.extend_from_slice(&raw[start..start + row_bytes]);
            }
            if let Some(out) = RgbaImage::from_raw(ew, target_h, cropped) {
                return out;
            }
        }
    } else {
        // Main image is taller than embedded preview -> check for black left/right bars.
        let target_w = ((f64::from(eh) * src_ratio).round() as u32).clamp(1, ew);
        let pad = (ew - target_w) / 2;
        if pad < 2 {
            return img;
        }
        let col_dark = |x: u32| -> bool {
            let mut sum = 0u64;
            for y in 0..eh {
                let off = (y as usize * ew as usize + x as usize) * 4;
                sum += u64::from(raw[off]) + u64::from(raw[off + 1]) + u64::from(raw[off + 2]);
            }
            sum < u64::from(eh) * 3 * 16
        };
        if col_dark(0) && col_dark(pad.saturating_sub(2)) && col_dark(ew - 1) {
            let mut cropped = Vec::with_capacity(target_w as usize * eh as usize * 4);
            for y in 0..eh {
                let start = (y as usize * ew as usize + pad as usize) * 4;
                cropped.extend_from_slice(&raw[start..start + target_w as usize * 4]);
            }
            if let Some(out) = RgbaImage::from_raw(target_w, eh, cropped) {
                return out;
            }
        }
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterbox_crop_removes_black_bars_to_match_3_2() {
        let mut img = RgbaImage::from_pixel(640, 480, image::Rgba([180, 120, 60, 255]));
        // 26px black letterbox bars top and bottom, matching Fuji 640x480 FPXR for a 7728x5152 (3:2) image.
        for y in 0..26 {
            for x in 0..640 {
                img.put_pixel(x, y, image::Rgba([0, 0, 0, 255]));
                img.put_pixel(x, 479 - y, image::Rgba([0, 0, 0, 255]));
            }
        }
        let cropped = crop_letterbox_to_aspect(img, 7728, 5152);
        assert_eq!(cropped.dimensions(), (640, 427));
        assert_eq!(cropped.get_pixel(320, 0), &image::Rgba([180, 120, 60, 255]));
        assert_eq!(
            cropped.get_pixel(320, 426),
            &image::Rgba([180, 120, 60, 255])
        );
    }

    #[test]
    fn letterbox_crop_preserves_image_without_black_bars() {
        let img = RgbaImage::from_pixel(640, 480, image::Rgba([90, 90, 90, 255]));
        let out = crop_letterbox_to_aspect(img, 7728, 5152);
        assert_eq!(out.dimensions(), (640, 480));
    }

    #[test]
    fn exif_orientation_parses_little_and_big_endian() {
        // Minimal II TIFF header with 1 IFD entry: tag 0x0112, type SHORT (3), count 1, value 6 (Rotate90).
        let mut tiff_le = b"II".to_vec();
        tiff_le.extend_from_slice(&42u16.to_le_bytes());
        tiff_le.extend_from_slice(&8u32.to_le_bytes());
        tiff_le.extend_from_slice(&1u16.to_le_bytes());
        tiff_le.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff_le.extend_from_slice(&3u16.to_le_bytes());
        tiff_le.extend_from_slice(&1u32.to_le_bytes());
        tiff_le.extend_from_slice(&6u16.to_le_bytes());
        tiff_le.extend_from_slice(&0u16.to_le_bytes());
        assert_eq!(parse_tiff_orientation(&tiff_le), Some(Orientation::Rotate90));

        // Big-endian MM with value 8 (Rotate270).
        let mut tiff_be = b"MM".to_vec();
        tiff_be.extend_from_slice(&42u16.to_be_bytes());
        tiff_be.extend_from_slice(&8u32.to_be_bytes());
        tiff_be.extend_from_slice(&1u16.to_be_bytes());
        tiff_be.extend_from_slice(&0x0112u16.to_be_bytes());
        tiff_be.extend_from_slice(&3u16.to_be_bytes());
        tiff_be.extend_from_slice(&1u32.to_be_bytes());
        tiff_be.extend_from_slice(&8u16.to_be_bytes());
        tiff_be.extend_from_slice(&0u16.to_be_bytes());
        assert_eq!(
            parse_tiff_orientation(&tiff_be),
            Some(Orientation::Rotate270)
        );
    }

    #[test]
    fn decode_scaled_and_header_work_on_generated_jpeg() {
        let dir = std::env::temp_dir().join(format!("flea-turbo-jpeg-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("sample.jpg");
        let mut src = image::RgbImage::new(320, 200);
        for (x, y, px) in src.enumerate_pixels_mut() {
            *px = image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]);
        }
        src.save(&path).expect("write test jpeg");

        assert_eq!(read_upright_dims(&path), Some((320, 200)));
        let fast = read_header_and_preview(&path).expect("header");
        assert_eq!(fast.upright, (320, 200));

        if api().is_some() {
            let decoded =
                decode_scaled(&path, (160, 100), &|| true, 4).expect("libturbojpeg decode");
            let size = decoded.size(0);
            assert_eq!((size.width.0, size.height.0), (160, 100));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
