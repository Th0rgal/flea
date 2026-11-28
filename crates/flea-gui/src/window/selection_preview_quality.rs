//! Replace a column's first thumbnail in place with pixels for the actual device rect.
use super::*;
use flea::ui_logic_preview_core::{pixels::is_vector_name, thumbs};
use gpui::Window;

impl SelectionPreview {
    pub(super) fn full_quality(&self, cx: &gpui::App) -> bool {
        self.drawn
            .as_ref()
            .is_some_and(|frame| match &frame.mounted {
                Mounted::Pdf(pdf) => crate::preview_quality::pdf_ready(&pdf.read(cx).surface),
                Mounted::Media(Some(player)) => {
                    crate::preview_quality::media_ready(player.read(cx))
                }
                _ => !matches!(frame.kind, Kind::Image | Kind::Video) || frame.quality.ready,
            })
    }

    pub(super) fn refine_picture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Keep active touchpad pinch gestures locked to 60/120fps GPU scaling; refine once settled.
        if self.zoom.pinching {
            return;
        }
        let zoom_scale = if self.zoom.is_zoomed() {
            self.zoom.scale
        } else {
            1.0
        };
        let Some(frame) = self.drawn.as_ref() else {
            return;
        };
        let fact_rows = if self.full_facts || (frame.kind == Kind::Image && !self.focused_layout) {
            4
        } else {
            1
        };
        let (width, height) = self.frame_size(frame.kind, fact_rows);
        let Some(frame) = self.drawn.as_mut().filter(|frame| !frame.manual) else {
            return;
        };
        if !matches!(frame.kind, Kind::Image | Kind::Video) {
            return;
        }
        if let Mounted::Media(Some(player)) = &frame.mounted {
            let (w, h) = crate::preview_quality::physical(
                f64::from((width - 2.).max(1.)),
                f64::from((height - 2.).max(1.)),
                f64::from(window.scale_factor()),
            );
            player.update(cx, |player, _| player.resize(w, h));
            return;
        }
        let Some(image) = &frame.image else {
            return;
        };
        let seed = (frame.kind == Kind::Video).then(|| image.clone());
        let basis = frame.quality.basis.of(image);
        let Some(mut size) = refine_size(frame, (width, height), window.scale_factor()) else {
            return;
        };
        if frame.kind == Kind::Image && zoom_scale > 1.01 {
            size = zoomed_refine_size(frame, size, zoom_scale);
        }
        let version = (frame.subject.row.size, frame.subject.row.mtime);
        if let Some(Ok(image)) = frame.quality.poll_with_seed(
            frame.subject.path().into(),
            size,
            version,
            seed,
            window,
            cx,
        ) {
            frame.fast_preview = false;
            if frame
                .image
                .as_ref()
                .is_none_or(|old| !Arc::ptr_eq(old, &image))
            {
                frame.quality.basis.made(&image, basis);
                if let Some(old) = frame.image.replace(image) {
                    window.defer(cx, move |window, cx| cx.drop_image(old, Some(window)));
                }
                cx.notify();
            }
        }
    }

    /// A pending local JPEG asks for its sharp pixels at the meta reply (or fast header read), so they can land before any thumbnail.
    pub(super) fn early_picture(
        frame: &mut Frame,
        room: (f32, f32),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if (frame.image.is_some() && !frame.fast_preview) || header_size(frame).is_none() {
            return;
        }
        let version = (frame.subject.row.size, frame.subject.row.mtime);
        let path: std::path::PathBuf = frame.subject.path().into();
        let target = refine_size(frame, room, window.scale_factor());
        // Going back to a file draws its kept picture at once, when that picture still matches the room as drawn.
        let kept = crate::preview_quality::reuse::kept(&path, version)
            .map(|(size, _)| size)
            .filter(|&size| {
                target.map_or_else(
                    || drawn_size(frame, size, room, window.scale_factor()) == size,
                    |want| want == size,
                )
            });
        let Some(size) = kept.or(target) else {
            return;
        };
        if let Some(Ok(image)) = frame.quality.poll(path, size, version, window, cx) {
            frame.fast_preview = false;
            if let Some(old) = frame.image.replace(image) {
                window.defer(cx, move |window, cx| cx.drop_image(old, Some(window)));
            }
        }
    }
}

/// A local image's upright size from the fast header read, an in-place edit, or the meta reply.
fn header_size(frame: &Frame) -> Option<(f64, f64)> {
    if frame.kind != Kind::Image || frame.manual || frame.remote {
        return None;
    }
    if let Some((w, h)) = frame.header_dims.filter(|&(w, h)| w > 0 && h > 0) {
        return Some((f64::from(w), f64::from(h)));
    }
    let jpeg = crate::g2::quick_look_overlay::turbo_jpeg::is_jpeg_name(&frame.subject.row.name);
    if !jpeg {
        return None;
    }
    let facts = frame
        .facts
        .as_ref()
        .filter(|facts| facts.w > 0 && facts.h > 0)?;
    let (w, h) = (f64::from(facts.w), f64::from(facts.h));
    Some(if facts.orient >= 5 { (h, w) } else { (w, h) })
}

/// The device size a frame refines to. A local JPEG fits its header size until a thumbnail is drawn; a drawn
/// thumbnail, or a picture refined from one, keeps its own geometry, so the sharp pixels replace it in place.
fn refine_size(frame: &Frame, room: (f32, f32), scale: f32) -> Option<(u32, u32)> {
    let header = header_size(frame).map(|(w, h)| fitted((w, h), 1., room, scale));
    let own = frame.quality.ready
        && frame.quality.requested.as_ref().map(|request| request.size) == header;
    if let Some(size) = header.filter(|_| frame.image.is_none() || frame.fast_preview || own) {
        return Some(size);
    }
    let drawn = frame.quality.basis.of(frame.image.as_ref()?);
    Some(drawn_size(frame, drawn, room, scale))
}

/// The device size a picture of `drawn` pixels refines to in this room, never past its source's own size.
fn drawn_size(frame: &Frame, drawn: (u32, u32), room: (f32, f32), scale: f32) -> (u32, u32) {
    let (w, h) = (f64::from(drawn.0), f64::from(drawn.1));
    let source = frame
        .facts
        .as_ref()
        .filter(|meta| meta.w > 0 && meta.h > 0)
        .map(|meta| {
            if meta.orient >= 5 {
                (meta.h as f64, meta.w as f64)
            } else {
                (meta.w as f64, meta.h as f64)
            }
        })
        .or_else(|| {
            frame
                .header_dims
                .map(|(w, h)| (f64::from(w), f64::from(h)))
        })
        .unwrap_or((0., 0.));
    let limit = thumbs::preview_limit(
        frame.kind == Kind::Video,
        is_vector_name(&frame.subject.row.name),
        w,
        h,
        source.0,
        source.1,
    );
    fitted((w, h), limit, room, scale)
}

fn fitted((w, h): (f64, f64), limit: f64, (width, height): (f32, f32), scale: f32) -> (u32, u32) {
    let limit = limit / f64::from(scale);
    let fit = thumbs::fit_scale(
        (width - 2.).max(1.) as f64,
        (height - 2.).max(1.) as f64,
        w,
        h,
        limit,
    );
    crate::preview_quality::fitted_pixels(w, h, fit, limit, scale.into()).unwrap_or_else(|| {
        crate::preview_quality::physical((w * fit).round(), (h * fit).round(), scale.into())
    })
}

/// Scales the requested refinement pixels when zoomed in, capped to source dimensions and `ZOOM_REFINE_MAX_EDGE`.
fn zoomed_refine_size(frame: &Frame, base: (u32, u32), zoom: f32) -> (u32, u32) {
    let mut w = (base.0 as f32 * zoom).round() as u32;
    let mut h = (base.1 as f32 * zoom).round() as u32;
    let max_edge = super::zoom::ZOOM_REFINE_MAX_EDGE;
    let longest = w.max(h);
    if longest > max_edge {
        let s = max_edge as f32 / longest as f32;
        w = (w as f32 * s).round().max(1.) as u32;
        h = (h as f32 * s).round().max(1.) as u32;
    }
    if let Some((sw, sh)) = header_size(frame) {
        let (sw, sh) = (sw.round() as u32, sh.round() as u32);
        if sw > 0 && sh > 0 && (w > sw || h > sh) {
            let s = (sw as f32 / w.max(1) as f32).min(sh as f32 / h.max(1) as f32);
            w = (w as f32 * s).round().max(1.) as u32;
            h = (h as f32 * s).round().max(1.) as u32;
        }
    }
    (w.max(base.0), h.max(base.1))
}
