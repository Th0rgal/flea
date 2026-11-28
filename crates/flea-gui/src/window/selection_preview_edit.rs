//! Minimal inline image editing for SelectionPreview: rotate left/right and interactive crop.
use super::*;
use crate::g2::quick_look_overlay::image_edit::{self, CropRect, RotateDir};
use gpui::{
    canvas, div, prelude::*, px, Bounds, CursorStyle, Hsla, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, SharedString, TransformationMatrix, Window,
};
use std::time::Duration;

const SVG_ROTATE_LEFT: (&str, &[u8]) = (
    "flea-edit:rotate-ccw",
    br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" stroke-linejoin="miter"><path d="M3 12a9 9 0 1 0 3-6.7L3 8"/><path d="M3 3v5h5"/></svg>"#,
);
const SVG_ROTATE_RIGHT: (&str, &[u8]) = (
    "flea-edit:rotate-cw",
    br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" stroke-linejoin="miter"><path d="M21 12a9 9 0 1 1-3-6.7L21 8"/><path d="M21 3v5h-5"/></svg>"#,
);
const SVG_CROP: (&str, &[u8]) = (
    "flea-edit:crop",
    br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="square" stroke-linejoin="miter"><path d="M6 2v14a2 2 0 0 0 2 2h14"/><path d="M18 22V8a2 2 0 0 0-2-2H2"/></svg>"#,
);

const MIN_NORM_SPAN: f32 = 0.03;
const NOTICE_DURATION: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Aspect {
    Free,
    R3_2,
    R16_9,
    R1_1,
    R4_5,
}

impl Aspect {
    const ALL: [Self; 5] = [Self::Free, Self::R3_2, Self::R16_9, Self::R1_1, Self::R4_5];

    fn label(self) -> &'static str {
        match self {
            Self::Free => "Free",
            Self::R3_2 => "3:2",
            Self::R16_9 => "16:9",
            Self::R1_1 => "1:1",
            Self::R4_5 => "4:5",
        }
    }

    fn ratio(self) -> Option<f32> {
        match self {
            Self::Free => None,
            Self::R3_2 => Some(3. / 2.),
            Self::R16_9 => Some(16. / 9.),
            Self::R1_1 => Some(1.),
            Self::R4_5 => Some(4. / 5.),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Handle {
    Move {
        offset_x: f32,
        offset_y: f32,
        w: f32,
        h: f32,
    },
    NW,
    N,
    NE,
    E,
    SE,
    S,
    SW,
    W,
    New {
        anchor_x: f32,
        anchor_y: f32,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct CropSession {
    /// Normalized [0.0..=1.0] bounds in upright image coordinates.
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub aspect: Aspect,
    drag: Option<Handle>,
}

impl CropSession {
    fn initial() -> Self {
        Self {
            left: 0.1,
            top: 0.1,
            right: 0.9,
            bottom: 0.9,
            aspect: Aspect::Free,
            drag: None,
        }
    }

    fn to_pixels(&self, dims: (u32, u32)) -> CropRect {
        let (sw, sh) = (dims.0.max(1) as f32, dims.1.max(1) as f32);
        let x = (self.left.clamp(0., 1.) * sw).round() as u32;
        let y = (self.top.clamp(0., 1.) * sh).round() as u32;
        let x2 = (self.right.clamp(0., 1.) * sw).round() as u32;
        let y2 = (self.bottom.clamp(0., 1.) * sh).round() as u32;
        let x = x.min(dims.0.saturating_sub(1));
        let y = y.min(dims.1.saturating_sub(1));
        let w = x2.saturating_sub(x).clamp(4.min(dims.0), dims.0.saturating_sub(x).max(1));
        let h = y2.saturating_sub(y).clamp(4.min(dims.1), dims.1.saturating_sub(y).max(1));
        CropRect { x, y, w, h }
    }

    fn apply_aspect(&mut self, img_aspect: f32) {
        let Some(target) = self.aspect.ratio() else {
            return;
        };
        if img_aspect <= 0. {
            return;
        }
        // In normalized coordinates, norm_w / norm_h = target / img_aspect.
        let norm_ratio = target / img_aspect;
        let cx = (self.left + self.right) * 0.5;
        let cy = (self.top + self.bottom) * 0.5;
        let mut w = (self.right - self.left).max(MIN_NORM_SPAN);
        let mut h = (self.bottom - self.top).max(MIN_NORM_SPAN);
        if w / h > norm_ratio {
            w = h * norm_ratio;
        } else {
            h = w / norm_ratio;
        }
        if w > 1. {
            w = 1.;
            h = (w / norm_ratio).min(1.);
        }
        if h > 1. {
            h = 1.;
            w = (h * norm_ratio).min(1.);
        }
        let half_w = w * 0.5;
        let half_h = h * 0.5;
        let cx = cx.clamp(half_w, 1. - half_w);
        let cy = cy.clamp(half_h, 1. - half_h);
        self.left = (cx - half_w).clamp(0., 1.);
        self.right = (cx + half_w).clamp(0., 1.);
        self.top = (cy - half_h).clamp(0., 1.);
        self.bottom = (cy + half_h).clamp(0., 1.);
    }
}

#[derive(Default)]
pub(crate) struct State {
    pub busy: bool,
    pub notice: Option<(String, bool, Instant)>,
    pub crop: Option<CropSession>,
    pub image_bounds: Rc<RefCell<Option<Bounds<Pixels>>>>,
    task: Option<Task<()>>,
}

impl State {
    pub(crate) fn reset(&mut self) {
        self.crop = None;
        self.busy = false;
        self.task = None;
        self.notice = None;
    }

    pub(crate) fn is_cropping(&self) -> bool {
        self.crop.is_some()
    }
}

fn edit_icon(svg: (&'static str, &'static [u8]), size: f32, ink: Hsla) -> impl IntoElement {
    let (key, data) = svg;
    canvas(
        |_, _, _| {},
        move |bounds, _, window, cx| {
            let _ = window.paint_svg(
                bounds,
                SharedString::from(key),
                Some(data),
                TransformationMatrix::unit(),
                ink,
                cx,
            );
        },
    )
    .size(px(size))
    .flex_none()
}

impl SelectionPreview {
    /// True when the currently presented frame is a local writable raster image ready to edit.
    pub(crate) fn can_edit_image(&self) -> bool {
        let Some(frame) = self.presented() else {
            return false;
        };
        !self.loading()
            && !frame.manual
            && !frame.remote
            && frame.kind == Kind::Image
            && frame.image.is_some()
            && image_edit::is_editable_raster(&frame.subject.row.name)
    }

    pub(crate) fn is_cropping(&self) -> bool {
        self.edit.is_cropping()
    }

    /// Best-known upright pixel dimensions of the presented image.
    pub(crate) fn image_upright_dims(&self) -> Option<(u32, u32)> {
        let frame = self.presented()?;
        if let Some((w, h)) = frame.header_dims.filter(|&(w, h)| w > 0 && h > 0) {
            return Some((w, h));
        }
        if let Some(facts) = frame.facts.as_ref().filter(|f| f.w > 0 && f.h > 0) {
            let (w, h) = (facts.w as u32, facts.h as u32);
            return Some(if facts.orient >= 5 { (h, w) } else { (w, h) });
        }
        frame.image.as_ref().map(|img| {
            let sz = img.size(0);
            (sz.width.0.max(1) as u32, sz.height.0.max(1) as u32)
        })
    }

    pub(crate) fn toggle_crop(&mut self, cx: &mut Context<Self>) {
        if !self.can_edit_image() || self.edit.busy {
            return;
        }
        if self.edit.crop.is_some() {
            self.edit.crop = None;
        } else {
            self.zoom.reset();
            self.edit.crop = Some(CropSession::initial());
            self.edit.notice = None;
        }
        cx.notify();
    }

    pub(crate) fn cancel_crop(&mut self, cx: &mut Context<Self>) -> bool {
        if self.edit.crop.take().is_some() {
            cx.notify();
            true
        } else {
            false
        }
    }

    pub(crate) fn set_crop_aspect(&mut self, aspect: Aspect, cx: &mut Context<Self>) {
        let img_aspect = self
            .image_upright_dims()
            .map_or(1., |(w, h)| w as f32 / h.max(1) as f32);
        if let Some(crop) = &mut self.edit.crop {
            crop.aspect = if crop.aspect == aspect {
                Aspect::Free
            } else {
                aspect
            };
            crop.apply_aspect(img_aspect);
            cx.notify();
        }
    }

    pub(crate) fn rotate_image(
        &mut self,
        dir: RotateDir,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_edit_image() || self.edit.busy {
            return;
        }
        self.edit.crop = None;
        let Some(frame) = self.drawn.as_mut() else {
            return;
        };
        let path_str = frame.subject.path();
        let path = std::path::PathBuf::from(&path_str);
        let generation = frame.generation;

        // Optimistic instant 1-frame rotation in RAM while the atomic file write completes in the background.
        if let Some(current_img) = frame.image.as_ref() {
            if let Some(rotated) = image_edit::rotate_render_image(current_img, dir) {
                if let Some(old) = frame.image.replace(rotated) {
                    window.defer(cx, move |window, cx| cx.drop_image(old, Some(window)));
                }
            }
        }
        if let Some((w, h)) = frame.header_dims {
            frame.header_dims = Some((h, w));
        }
        if let Some(facts) = frame.facts.as_mut() {
            facts.orient = image_edit::compose_exif_orientation(facts.orient.max(1) as u16, dir) as u32;
        }
        frame.quality.cancel();
        self.edit.busy = true;
        self.edit.notice = None;
        cx.notify();

        let bg = cx.background_executor().spawn(async move {
            image_edit::rotate_file(&path, dir)
        });
        self.edit.task = Some(cx.spawn(async move |this, cx| {
            let result = bg.await;
            let _ = this.update(cx, |view, cx| {
                view.edit.busy = false;
                view.edit.task = None;
                match result {
                    Ok(outcome) => {
                        crate::preview_quality::reuse::evict(&outcome.path);
                        if let Some(frame) = view
                            .drawn
                            .as_mut()
                            .filter(|f| f.generation == generation)
                        {
                            frame.subject.row.size = outcome.size;
                            frame.subject.row.mtime = outcome.mtime;
                            if outcome.new_dims.0 > 0 && outcome.new_dims.1 > 0 {
                                frame.header_dims = Some(outcome.new_dims);
                            }
                            frame.quality.cancel();
                            frame.quality.basis = Default::default();
                            frame.fast_preview = true;
                            view.outbox.borrow_mut().push(format!(
                                r#"{{"c":"meta","row":{},"token":{generation},"text":false,"media":false,"archive":false}}"#,
                                frame.subject.index
                            ));
                        }
                        view.edit.notice = Some(("Rotated".into(), false, Instant::now()));
                    }
                    Err(err) => {
                        view.edit.notice = Some((err, true, Instant::now()));
                    }
                }
                cx.notify();
            });
        }));
    }

    pub(crate) fn commit_crop(
        &mut self,
        save_copy: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.edit.busy {
            return;
        }
        let Some(crop) = self.edit.crop.clone() else {
            return;
        };
        let Some(dims) = self.image_upright_dims() else {
            return;
        };
        let rect = crop.to_pixels(dims);
        let Some(frame) = self.drawn.as_mut() else {
            return;
        };
        let path = std::path::PathBuf::from(frame.subject.path());
        let generation = frame.generation;
        if !save_copy {
            if let Some(current_img) = frame.image.as_ref() {
                if let Some(optimistic) = image_edit::crop_render_image(
                    current_img,
                    crop.left,
                    crop.top,
                    crop.right,
                    crop.bottom,
                ) {
                    if let Some(old) = frame.image.replace(optimistic) {
                        window.defer(cx, move |window, cx| cx.drop_image(old, Some(window)));
                    }
                }
            }
            frame.header_dims = Some((rect.w, rect.h));
            frame.quality.cancel();
            frame.quality.basis = Default::default();
        }

        self.edit.busy = true;
        self.edit.notice = Some(("Saving…".into(), false, Instant::now()));
        cx.notify();

        let bg = cx.background_executor().spawn(async move {
            image_edit::crop_file(&path, rect, save_copy)
        });
        self.edit.task = Some(cx.spawn(async move |this, cx| {
            let result = bg.await;
            let _ = this.update(cx, |view, cx| {
                view.edit.busy = false;
                view.edit.task = None;
                match result {
                    Ok(outcome) => {
                        view.edit.crop = None;
                        crate::preview_quality::reuse::evict(&outcome.path);
                        if save_copy {
                            let label = outcome
                                .path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .map(|n| format!("Saved {n}"))
                                .unwrap_or_else(|| "Saved copy".into());
                            view.edit.notice = Some((label, false, Instant::now()));
                        } else {
                            if let Some(frame) = view
                                .drawn
                                .as_mut()
                                .filter(|f| f.generation == generation)
                            {
                                frame.subject.row.size = outcome.size;
                                frame.subject.row.mtime = outcome.mtime;
                                frame.header_dims = Some(outcome.new_dims);
                                if let Some(facts) = frame.facts.as_mut() {
                                    facts.w = outcome.new_dims.0;
                                    facts.h = outcome.new_dims.1;
                                    facts.orient = 1;
                                }
                                frame.quality.cancel();
                                frame.quality.basis = Default::default();
                                frame.fast_preview = true;
                                view.outbox.borrow_mut().push(format!(
                                    r#"{{"c":"meta","row":{},"token":{generation},"text":false,"media":false,"archive":false}}"#,
                                    frame.subject.index
                                ));
                            }
                            view.edit.notice = Some((
                                format!("Cropped {} × {}", outcome.new_dims.0, outcome.new_dims.1),
                                false,
                                Instant::now(),
                            ));
                        }
                    }
                    Err(err) => {
                        view.edit.notice = Some((err, true, Instant::now()));
                    }
                }
                cx.notify();
            });
        }));
    }

    fn point_to_norm(&self, pos: Point<Pixels>) -> Option<(f32, f32, Bounds<Pixels>)> {
        let bounds = (*self.edit.image_bounds.borrow())?;
        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        if w <= 1. || h <= 1. {
            return None;
        }
        let nx = ((f32::from(pos.x) - f32::from(bounds.origin.x)) / w).clamp(0., 1.);
        let ny = ((f32::from(pos.y) - f32::from(bounds.origin.y)) / h).clamp(0., 1.);
        Some((nx, ny, bounds))
    }

    pub(super) fn crop_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button != MouseButton::Left || self.edit.busy {
            return;
        }
        let Some((nx, ny, bounds)) = self.point_to_norm(event.position) else {
            return;
        };
        let Some(crop) = &mut self.edit.crop else {
            return;
        };
        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        let px_x = (f32::from(event.position.x) - f32::from(bounds.origin.x)).clamp(0., w);
        let px_y = (f32::from(event.position.y) - f32::from(bounds.origin.y)).clamp(0., h);
        let l = crop.left * w;
        let t = crop.top * h;
        let r = crop.right * w;
        let b = crop.bottom * h;

        const CORNER: f32 = 14.;
        const EDGE: f32 = 10.;
        let near = |a: f32, c: f32, tol: f32| (a - c).abs() <= tol;
        let handle = if near(px_x, l, CORNER) && near(px_y, t, CORNER) {
            Handle::NW
        } else if near(px_x, r, CORNER) && near(px_y, t, CORNER) {
            Handle::NE
        } else if near(px_x, r, CORNER) && near(px_y, b, CORNER) {
            Handle::SE
        } else if near(px_x, l, CORNER) && near(px_y, b, CORNER) {
            Handle::SW
        } else if near(px_y, t, EDGE) && px_x >= l && px_x <= r {
            Handle::N
        } else if near(px_y, b, EDGE) && px_x >= l && px_x <= r {
            Handle::S
        } else if near(px_x, l, EDGE) && px_y >= t && px_y <= b {
            Handle::W
        } else if near(px_x, r, EDGE) && px_y >= t && px_y <= b {
            Handle::E
        } else if px_x >= l && px_x <= r && px_y >= t && px_y <= b {
            Handle::Move {
                offset_x: nx - crop.left,
                offset_y: ny - crop.top,
                w: crop.right - crop.left,
                h: crop.bottom - crop.top,
            }
        } else {
            crop.left = nx;
            crop.right = (nx + MIN_NORM_SPAN).min(1.);
            crop.top = ny;
            crop.bottom = (ny + MIN_NORM_SPAN).min(1.);
            Handle::New {
                anchor_x: nx,
                anchor_y: ny,
            }
        };
        crop.drag = Some(handle);
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn crop_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.edit.crop.as_ref().and_then(|c| c.drag).is_none() {
            return;
        }
        let img_aspect = self
            .image_upright_dims()
            .map_or(1., |(w, h)| w as f32 / h.max(1) as f32);
        let Some((nx, ny, _)) = self.point_to_norm(event.position) else {
            return;
        };
        let Some(crop) = &mut self.edit.crop else {
            return;
        };
        let Some(drag) = crop.drag else {
            return;
        };
        let norm_ratio = crop.aspect.ratio().map(|r| r / img_aspect.max(0.01));

        match drag {
            Handle::Move {
                offset_x,
                offset_y,
                w,
                h,
            } => {
                let left = (nx - offset_x).clamp(0., 1. - w);
                let top = (ny - offset_y).clamp(0., 1. - h);
                crop.left = left;
                crop.right = left + w;
                crop.top = top;
                crop.bottom = top + h;
            }
            Handle::New { anchor_x, anchor_y } => {
                let (mut l, mut r) = if nx >= anchor_x {
                    (anchor_x, nx)
                } else {
                    (nx, anchor_x)
                };
                let (mut t, mut b) = if ny >= anchor_y {
                    (anchor_y, ny)
                } else {
                    (ny, anchor_y)
                };
                if r - l < MIN_NORM_SPAN {
                    r = (l + MIN_NORM_SPAN).min(1.);
                    l = (r - MIN_NORM_SPAN).max(0.);
                }
                if b - t < MIN_NORM_SPAN {
                    b = (t + MIN_NORM_SPAN).min(1.);
                    t = (b - MIN_NORM_SPAN).max(0.);
                }
                if let Some(nr) = norm_ratio {
                    let w = r - l;
                    let h = (w / nr).clamp(MIN_NORM_SPAN, 1.);
                    if ny >= anchor_y {
                        b = (anchor_y + h).min(1.);
                        let adj_w = (b - anchor_y) * nr;
                        if nx >= anchor_x {
                            r = (anchor_x + adj_w).min(1.);
                        } else {
                            l = (anchor_x - adj_w).max(0.);
                        }
                    } else {
                        t = (anchor_y - h).max(0.);
                        let adj_w = (anchor_y - t) * nr;
                        if nx >= anchor_x {
                            r = (anchor_x + adj_w).min(1.);
                        } else {
                            l = (anchor_x - adj_w).max(0.);
                        }
                    }
                }
                crop.left = l;
                crop.right = r;
                crop.top = t;
                crop.bottom = b;
            }
            Handle::NW => {
                crop.left = nx.clamp(0., crop.right - MIN_NORM_SPAN);
                crop.top = ny.clamp(0., crop.bottom - MIN_NORM_SPAN);
                if let Some(nr) = norm_ratio {
                    let w = crop.right - crop.left;
                    let h = (w / nr).clamp(MIN_NORM_SPAN, crop.bottom);
                    crop.top = crop.bottom - h;
                    crop.left = (crop.right - h * nr).max(0.);
                }
            }
            Handle::NE => {
                crop.right = nx.clamp(crop.left + MIN_NORM_SPAN, 1.);
                crop.top = ny.clamp(0., crop.bottom - MIN_NORM_SPAN);
                if let Some(nr) = norm_ratio {
                    let w = crop.right - crop.left;
                    let h = (w / nr).clamp(MIN_NORM_SPAN, crop.bottom);
                    crop.top = crop.bottom - h;
                    crop.right = (crop.left + h * nr).min(1.);
                }
            }
            Handle::SE => {
                crop.right = nx.clamp(crop.left + MIN_NORM_SPAN, 1.);
                crop.bottom = ny.clamp(crop.top + MIN_NORM_SPAN, 1.);
                if let Some(nr) = norm_ratio {
                    let w = crop.right - crop.left;
                    let h = (w / nr).clamp(MIN_NORM_SPAN, 1. - crop.top);
                    crop.bottom = crop.top + h;
                    crop.right = (crop.left + h * nr).min(1.);
                }
            }
            Handle::SW => {
                crop.left = nx.clamp(0., crop.right - MIN_NORM_SPAN);
                crop.bottom = ny.clamp(crop.top + MIN_NORM_SPAN, 1.);
                if let Some(nr) = norm_ratio {
                    let w = crop.right - crop.left;
                    let h = (w / nr).clamp(MIN_NORM_SPAN, 1. - crop.top);
                    crop.bottom = crop.top + h;
                    crop.left = (crop.right - h * nr).max(0.);
                }
            }
            Handle::N => {
                crop.top = ny.clamp(0., crop.bottom - MIN_NORM_SPAN);
                if let Some(nr) = norm_ratio {
                    let h = crop.bottom - crop.top;
                    let w = (h * nr).min(1.);
                    let cx = (crop.left + crop.right) * 0.5;
                    let cx = cx.clamp(w * 0.5, 1. - w * 0.5);
                    crop.left = cx - w * 0.5;
                    crop.right = cx + w * 0.5;
                }
            }
            Handle::S => {
                crop.bottom = ny.clamp(crop.top + MIN_NORM_SPAN, 1.);
                if let Some(nr) = norm_ratio {
                    let h = crop.bottom - crop.top;
                    let w = (h * nr).min(1.);
                    let cx = (crop.left + crop.right) * 0.5;
                    let cx = cx.clamp(w * 0.5, 1. - w * 0.5);
                    crop.left = cx - w * 0.5;
                    crop.right = cx + w * 0.5;
                }
            }
            Handle::W => {
                crop.left = nx.clamp(0., crop.right - MIN_NORM_SPAN);
                if let Some(nr) = norm_ratio {
                    let w = crop.right - crop.left;
                    let h = (w / nr).min(1.);
                    let cy = (crop.top + crop.bottom) * 0.5;
                    let cy = cy.clamp(h * 0.5, 1. - h * 0.5);
                    crop.top = cy - h * 0.5;
                    crop.bottom = cy + h * 0.5;
                }
            }
            Handle::E => {
                crop.right = nx.clamp(crop.left + MIN_NORM_SPAN, 1.);
                if let Some(nr) = norm_ratio {
                    let w = crop.right - crop.left;
                    let h = (w / nr).min(1.);
                    let cy = (crop.top + crop.bottom) * 0.5;
                    let cy = cy.clamp(h * 0.5, 1. - h * 0.5);
                    crop.top = cy - h * 0.5;
                    crop.bottom = cy + h * 0.5;
                }
            }
        }
        cx.notify();
    }

    pub(super) fn crop_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(crop) = &mut self.edit.crop {
            if crop.drag.take().is_some() {
                cx.notify();
            }
        }
    }

    /// Renders the dimmed outer scrim + bright crop rectangle + rule-of-thirds + corner brackets
    /// directly inside the exact `logical_w x logical_h` image box.
    pub(super) fn render_crop_overlay(
        &self,
        logical_w: f32,
        logical_h: f32,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        let crop = self.edit.crop.as_ref()?;
        let l = (crop.left * logical_w).round();
        let t = (crop.top * logical_h).round();
        let r = (crop.right * logical_w).round();
        let b = (crop.bottom * logical_h).round();
        let cw = (r - l).max(1.);
        let ch = (b - t).max(1.);

        let scrim = gpui::hsla(0., 0., 0., 0.54);
        let border = gpui::hsla(0., 0., 1., 0.92);
        let third = gpui::hsla(0., 0., 1., 0.24);
        let arm = 12f32.min(cw * 0.35).min(ch * 0.35).max(4.);
        let thick = 2.;

        let overlay = div()
            .debug_selector(|| "image-crop-overlay".into())
            .absolute()
            .inset_0()
            .cursor(if crop.drag.is_some() {
                CursorStyle::ClosedHand
            } else {
                CursorStyle::Crosshair
            })
            .on_mouse_down(MouseButton::Left, cx.listener(Self::crop_mouse_down))
            // 4 outer scrim strips so the cropped region remains 100% clear and un-tinted.
            .child(div().absolute().top_0().left_0().right_0().h(px(t)).bg(scrim))
            .child(
                div()
                    .absolute()
                    .top(px(b))
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .bg(scrim),
            )
            .child(
                div()
                    .absolute()
                    .top(px(t))
                    .left_0()
                    .w(px(l))
                    .h(px(ch))
                    .bg(scrim),
            )
            .child(
                div()
                    .absolute()
                    .top(px(t))
                    .left(px(r))
                    .right_0()
                    .h(px(ch))
                    .bg(scrim),
            )
            // Selection frame + subtle rule-of-thirds + 4 corner L-brackets.
            .child(
                div()
                    .debug_selector(|| "image-crop-box".into())
                    .absolute()
                    .left(px(l))
                    .top(px(t))
                    .w(px(cw))
                    .h(px(ch))
                    .border_1()
                    .border_color(border)
                    // Rule of thirds vertical hairlines
                    .child(
                        div()
                            .absolute()
                            .left(px((cw / 3.).round()))
                            .top_0()
                            .bottom_0()
                            .w(px(1.))
                            .bg(third),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px((cw * 2. / 3.).round()))
                            .top_0()
                            .bottom_0()
                            .w(px(1.))
                            .bg(third),
                    )
                    // Rule of thirds horizontal hairlines
                    .child(
                        div()
                            .absolute()
                            .top(px((ch / 3.).round()))
                            .left_0()
                            .right_0()
                            .h(px(1.))
                            .bg(third),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px((ch * 2. / 3.).round()))
                            .left_0()
                            .right_0()
                            .h(px(1.))
                            .bg(third),
                    )
                    // Corner brackets (NW, NE, SW, SE)
                    .child(div().absolute().top(px(-1.)).left(px(-1.)).w(px(arm)).h(px(thick)).bg(border))
                    .child(div().absolute().top(px(-1.)).left(px(-1.)).w(px(thick)).h(px(arm)).bg(border))
                    .child(div().absolute().top(px(-1.)).right(px(-1.)).w(px(arm)).h(px(thick)).bg(border))
                    .child(div().absolute().top(px(-1.)).right(px(-1.)).w(px(thick)).h(px(arm)).bg(border))
                    .child(div().absolute().bottom(px(-1.)).left(px(-1.)).w(px(arm)).h(px(thick)).bg(border))
                    .child(div().absolute().bottom(px(-1.)).left(px(-1.)).w(px(thick)).h(px(arm)).bg(border))
                    .child(div().absolute().bottom(px(-1.)).right(px(-1.)).w(px(arm)).h(px(thick)).bg(border))
                    .child(div().absolute().bottom(px(-1.)).right(px(-1.)).w(px(thick)).h(px(arm)).bg(border)),
            );

        Some(overlay)
    }

    /// Minimal inline monochrome edit actions on the right of the filename row: Rotate Left, Rotate Right, Crop.
    pub(super) fn render_edit_actions(
        &self,
        roles: &crate::list::Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        if !self.can_edit_image() || self.edit.is_cropping() {
            return None;
        }
        let icon_size = 15.;
        let rest_ink = roles.muted_frame;
        let active_ink = roles.foreground;
        let busy = self.edit.busy;

        let mut bar = div()
            .debug_selector(|| "image-edit-actions".into())
            .flex()
            .flex_none()
            .items_center()
            .gap(px(4.))
            .children(self.render_zoom_pill(roles, cx));

        if let Some((msg, is_err, at)) = &self.edit.notice {
            if at.elapsed() < NOTICE_DURATION || busy {
                bar = bar.child(
                    div()
                        .mr(px(4.))
                        .text_size(self.face.caption)
                        .text_color(if *is_err { roles.foreground } else { roles.metadata })
                        .child(SharedString::from(msg.clone())),
                );
            }
        }

        let make_btn = |id: &'static str,
                        svg: (&'static str, &'static [u8]),
                        on_press: Box<dyn Fn(&mut SelectionPreview, &MouseDownEvent, &mut Window, &mut Context<Self>)>| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .w(px(22.))
                .h(px(20.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(self.corner.min(3.)))
                .cursor(if busy {
                    CursorStyle::Arrow
                } else {
                    CursorStyle::PointingHand
                })
                .opacity(if busy { 0.45 } else { 1. })
                .hover(|s| s.bg(active_ink.opacity(0.08)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev, window, cx| {
                        cx.stop_propagation();
                        on_press(this, ev, window, cx);
                    }),
                )
                .child(edit_icon(svg, icon_size, rest_ink))
        };

        bar = bar
            .child(make_btn(
                "image-edit-rotate-left",
                SVG_ROTATE_LEFT,
                Box::new(|this, _, window, cx| this.rotate_image(RotateDir::Left, window, cx)),
            ))
            .child(make_btn(
                "image-edit-rotate-right",
                SVG_ROTATE_RIGHT,
                Box::new(|this, _, window, cx| this.rotate_image(RotateDir::Right, window, cx)),
            ))
            .child(make_btn(
                "image-edit-crop",
                SVG_CROP,
                Box::new(|this, _, _, cx| this.toggle_crop(cx)),
            ));

        Some(bar)
    }

    /// Minimal inline crop control bar (replaces the filename row while cropping, zero extra height).
    pub(super) fn render_crop_bar(
        &self,
        roles: &crate::list::Palette,
        name_row: f32,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let dims = self.image_upright_dims().unwrap_or((0, 0));
        let crop = self.edit.crop.as_ref();
        let rect = crop.map(|c| c.to_pixels(dims));
        let active_aspect = crop.map_or(Aspect::Free, |c| c.aspect);
        let busy = self.edit.busy;

        let dim_label = match rect {
            Some(r) if dims.0 > 0 => format!("{} × {}", r.w, r.h),
            _ => "Crop".into(),
        };

        let mut left_group = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .min_w_0()
            .overflow_hidden()
            .child(
                div()
                    .debug_selector(|| "image-crop-dims".into())
                    .text_size(self.face.caption)
                    .text_color(roles.metadata)
                    .whitespace_nowrap()
                    .child(SharedString::from(dim_label)),
            );

        for aspect in Aspect::ALL {
            let selected = active_aspect == aspect;
            left_group = left_group.child(
                div()
                    .id(SharedString::from(format!("crop-aspect-{}", aspect.label())))
                    .px(px(5.))
                    .h(px(18.))
                    .flex()
                    .items_center()
                    .rounded(px(self.corner.min(3.)))
                    .cursor(CursorStyle::PointingHand)
                    .text_size(self.face.caption)
                    .text_color(if selected {
                        roles.foreground
                    } else {
                        roles.muted_frame
                    })
                    .bg(if selected {
                        roles.foreground.opacity(0.10)
                    } else {
                        gpui::transparent_black()
                    })
                    .hover(|s| s.bg(roles.foreground.opacity(0.08)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.set_crop_aspect(aspect, cx);
                        }),
                    )
                    .child(aspect.label()),
            );
        }

        let action_btn = |id: &'static str,
                          label: &'static str,
                          primary: bool,
                          on_press: Box<dyn Fn(&mut SelectionPreview, &mut Window, &mut Context<Self>)>| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .px(px(7.))
                .h(px(19.))
                .flex()
                .items_center()
                .rounded(px(self.corner.min(3.)))
                .border_1()
                .border_color(if primary {
                    roles.foreground.opacity(0.35)
                } else {
                    roles.muted_frame.opacity(0.35)
                })
                .bg(if primary {
                    roles.foreground.opacity(0.10)
                } else {
                    gpui::transparent_black()
                })
                .text_size(self.face.caption)
                .text_color(if primary {
                    roles.foreground
                } else {
                    roles.metadata
                })
                .cursor(if busy {
                    CursorStyle::Arrow
                } else {
                    CursorStyle::PointingHand
                })
                .opacity(if busy { 0.45 } else { 1. })
                .hover(|s| s.bg(roles.foreground.opacity(0.14)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        on_press(this, window, cx);
                    }),
                )
                .child(label)
        };

        let right_group = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(5.))
            .child(action_btn(
                "image-crop-save",
                if busy { "Saving…" } else { "Save" },
                true,
                Box::new(|this, window, cx| this.commit_crop(false, window, cx)),
            ))
            .child(action_btn(
                "image-crop-copy",
                "Copy",
                false,
                Box::new(|this, window, cx| this.commit_crop(true, window, cx)),
            ))
            .child(action_btn(
                "image-crop-cancel",
                "Cancel",
                false,
                Box::new(|this, _, cx| {
                    this.cancel_crop(cx);
                }),
            ));

        div()
            .debug_selector(|| "column-preview-name".into())
            .w_full()
            .flex_none()
            .h(px(name_row))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(left_group)
            .child(right_group)
    }
}
