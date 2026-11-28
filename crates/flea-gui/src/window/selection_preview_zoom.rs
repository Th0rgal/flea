//! Smooth touchpad pinch-to-zoom, Ctrl+scroll zoom, double-click zoom, and pan for SelectionPreview images.
use super::*;
use gpui::{
    div, prelude::*, px, CursorStyle, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    PinchEvent, Pixels, Point, ScrollDelta, ScrollWheelEvent, SharedString, TouchPhase, Window,
};
use std::{cell::Cell, time::Duration};

pub(crate) const ZOOM_MIN: f32 = 1.0;
pub(crate) const ZOOM_MAX: f32 = 8.0;
const DOUBLE_CLICK_ZOOM: f32 = 2.5;
const DOUBLE_CLICK_MS: u64 = 320;
const DOUBLE_CLICK_DIST: f32 = 8.0;
/// Cap zoomed refinement edge so 40 MP Fuji JPEGs hit fast 1/2 DCT (~60ms) without excessive memory.
pub(crate) const ZOOM_REFINE_MAX_EDGE: u32 = 3864;

pub(crate) struct State {
    pub scale: f32,
    pub pan: (f32, f32),
    pub pinching: bool,
    pinch_start_scale: Option<f32>,
    pinch_cum_delta: f32,
    pan_drag: Option<(Point<Pixels>, (f32, f32))>,
    last_click: Option<(Instant, Point<Pixels>)>,
    /// Unzoomed (1.0x) fitted logical size, recorded each render for exact pan clamping.
    pub base_size: Cell<(f32, f32)>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            scale: ZOOM_MIN,
            pan: (0., 0.),
            pinching: false,
            pinch_start_scale: None,
            pinch_cum_delta: 0.,
            pan_drag: None,
            last_click: None,
            base_size: Cell::new((0., 0.)),
        }
    }
}

impl State {
    pub(crate) fn reset(&mut self) {
        self.scale = ZOOM_MIN;
        self.pan = (0., 0.);
        self.pinching = false;
        self.pinch_start_scale = None;
        self.pinch_cum_delta = 0.;
        self.pan_drag = None;
        self.last_click = None;
    }

    pub(crate) fn is_zoomed(&self) -> bool {
        self.scale > ZOOM_MIN + 0.01
    }

    pub(crate) fn is_dragging(&self) -> bool {
        self.pan_drag.is_some()
    }

    pub(crate) fn clamp_pan(&mut self, frame_w: f32, frame_h: f32) {
        if !self.is_zoomed() {
            self.scale = ZOOM_MIN;
            self.pan = (0., 0.);
            return;
        }
        let (base_w, base_h) = self.base_size.get();
        let vis_w = (frame_w - 2.).max(1.);
        let vis_h = (frame_h - 2.).max(1.);
        let max_x = ((base_w * self.scale - vis_w) * 0.5).max(0.);
        let max_y = ((base_h * self.scale - vis_h) * 0.5).max(0.);
        self.pan.0 = self.pan.0.clamp(-max_x, max_x);
        self.pan.1 = self.pan.1.clamp(-max_y, max_y);
    }

    /// Zooms to `next_scale` while keeping the image point under `(rel_x, rel_y)` (offset from frame center) fixed.
    pub(crate) fn zoom_at(
        &mut self,
        next_scale: f32,
        rel_x: f32,
        rel_y: f32,
        frame_w: f32,
        frame_h: f32,
    ) {
        let old = self.scale.max(ZOOM_MIN);
        let next = next_scale.clamp(ZOOM_MIN, ZOOM_MAX);
        if next <= ZOOM_MIN + 0.005 {
            self.scale = ZOOM_MIN;
            self.pan = (0., 0.);
            return;
        }
        let ix = (rel_x - self.pan.0) / old;
        let iy = (rel_y - self.pan.1) / old;
        self.scale = next;
        self.pan.0 = rel_x - ix * next;
        self.pan.1 = rel_y - iy * next;
        self.clamp_pan(frame_w, frame_h);
    }
}

impl SelectionPreview {
    pub(crate) fn can_zoom_image(&self) -> bool {
        let Some(frame) = self.presented() else {
            return false;
        };
        !self.loading()
            && !frame.manual
            && frame.kind == Kind::Image
            && frame.image.is_some()
            && !self.edit.is_cropping()
    }

    fn frame_center_and_size(&self) -> Option<(f32, f32, f32, f32)> {
        let bounds = (*self.frame_rect.borrow())?;
        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        if w <= 2. || h <= 2. {
            return None;
        }
        let cx = f32::from(bounds.origin.x) + w * 0.5;
        let cy = f32::from(bounds.origin.y) + h * 0.5;
        Some((cx, cy, w, h))
    }

    pub(crate) fn reset_zoom(&mut self, cx: &mut Context<Self>) {
        if self.zoom.is_zoomed() || self.zoom.pinching {
            self.zoom.reset();
            cx.notify();
        }
    }

    pub(crate) fn step_zoom(&mut self, factor: f32, cx: &mut Context<Self>) {
        if !self.can_zoom_image() {
            return;
        }
        let (w, h) = self
            .frame_center_and_size()
            .map_or((self.width, self.height), |(_, _, w, h)| (w, h));
        let next = (self.zoom.scale * factor).clamp(ZOOM_MIN, ZOOM_MAX);
        self.zoom.zoom_at(next, 0., 0., w, h);
        cx.notify();
    }

    pub(super) fn zoom_on_pinch(
        &mut self,
        event: &PinchEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_zoom_image() {
            return;
        }
        let (cx_pos, cy_pos, fw, fh) = self
            .frame_center_and_size()
            .unwrap_or((self.width * 0.5, self.height * 0.5, self.width, self.height));
        let rel_x = f32::from(event.position.x) - cx_pos;
        let rel_y = f32::from(event.position.y) - cy_pos;

        match event.phase {
            TouchPhase::Started => {
                self.zoom.pinching = true;
                self.zoom.pinch_start_scale = Some(self.zoom.scale);
                self.zoom.pinch_cum_delta = 0.;
            }
            TouchPhase::Moved => {
                self.zoom.pinching = true;
                let next = if let Some(start) = self.zoom.pinch_start_scale {
                    self.zoom.pinch_cum_delta += event.delta;
                    let mult = (1.0 + self.zoom.pinch_cum_delta).max(0.1);
                    start * mult
                } else {
                    self.zoom.scale * (1.0 + event.delta).clamp(0.5, 2.0)
                };
                self.zoom.zoom_at(next, rel_x, rel_y, fw, fh);
            }
            TouchPhase::Ended | TouchPhase::Cancelled => {
                self.zoom.pinching = false;
                self.zoom.pinch_start_scale = None;
                self.zoom.pinch_cum_delta = 0.;
                self.zoom.clamp_pan(fw, fh);
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn zoom_on_scroll(
        &mut self,
        event: &ScrollWheelEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_zoom_image() {
            return;
        }
        let (dx, dy) = match event.delta {
            ScrollDelta::Pixels(p) => (f32::from(p.x), f32::from(p.y)),
            ScrollDelta::Lines(p) => (p.x * 24., p.y * 24.),
        };
        let Some((cx_pos, cy_pos, fw, fh)) = self.frame_center_and_size() else {
            return;
        };

        if event.modifiers.control || event.modifiers.platform {
            // Ctrl/Cmd + scroll wheel or two-finger scroll zooms smoothly toward the pointer.
            let factor = (dy * 0.0045).exp().clamp(0.5, 2.0);
            let rel_x = f32::from(event.position.x) - cx_pos;
            let rel_y = f32::from(event.position.y) - cy_pos;
            self.zoom
                .zoom_at(self.zoom.scale * factor, rel_x, rel_y, fw, fh);
            cx.stop_propagation();
            cx.notify();
        } else if self.zoom.is_zoomed() {
            // Plain two-finger touchpad scroll pans the zoomed image.
            self.zoom.pan.0 += dx;
            self.zoom.pan.1 += dy;
            self.zoom.clamp_pan(fw, fh);
            cx.stop_propagation();
            cx.notify();
        }
    }

    pub(super) fn zoom_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button != MouseButton::Left || !self.can_zoom_image() {
            return;
        }
        let now = Instant::now();
        let is_double = self.zoom.last_click.is_some_and(|(at, prev)| {
            now.saturating_duration_since(at) <= Duration::from_millis(DOUBLE_CLICK_MS)
                && (f32::from(event.position.x) - f32::from(prev.x)).hypot(
                    f32::from(event.position.y) - f32::from(prev.y),
                ) <= DOUBLE_CLICK_DIST
        });
        if is_double {
            self.zoom.last_click = None;
            if let Some((cx_pos, cy_pos, fw, fh)) = self.frame_center_and_size() {
                let rel_x = f32::from(event.position.x) - cx_pos;
                let rel_y = f32::from(event.position.y) - cy_pos;
                if self.zoom.is_zoomed() {
                    self.zoom.reset();
                } else {
                    self.zoom.zoom_at(DOUBLE_CLICK_ZOOM, rel_x, rel_y, fw, fh);
                }
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }
        self.zoom.last_click = Some((now, event.position));
        if self.zoom.is_zoomed() {
            self.zoom.pan_drag = Some((event.position, self.zoom.pan));
            cx.stop_propagation();
            cx.notify();
        }
    }

    pub(super) fn zoom_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((origin, start_pan)) = self.zoom.pan_drag else {
            return;
        };
        let dx = f32::from(event.position.x) - f32::from(origin.x);
        let dy = f32::from(event.position.y) - f32::from(origin.y);
        self.zoom.pan = (start_pan.0 + dx, start_pan.1 + dy);
        if let Some((_, _, fw, fh)) = self.frame_center_and_size() {
            self.zoom.clamp_pan(fw, fh);
        }
        cx.notify();
    }

    pub(super) fn zoom_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.zoom.pan_drag.take().is_some() {
            cx.notify();
        }
    }

    /// Quiet clickable zoom badge (e.g. `2.4×`), shown only when zoomed in; clicking resets to 1.0×.
    pub(super) fn render_zoom_pill(
        &self,
        roles: &crate::list::Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !self.zoom.is_zoomed() || self.edit.is_cropping() {
            return None;
        }
        let label = format!("{:.1}×", self.zoom.scale);
        Some(
            div()
                .id("image-zoom-reset")
                .debug_selector(|| "image-zoom-pill".into())
                .px(px(5.))
                .h(px(18.))
                .mr(px(4.))
                .flex()
                .items_center()
                .rounded(px(self.corner.min(3.)))
                .bg(roles.foreground.opacity(0.08))
                .hover(|s| s.bg(roles.foreground.opacity(0.14)))
                .cursor(CursorStyle::PointingHand)
                .text_size(self.face.caption)
                .text_color(roles.metadata)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.reset_zoom(cx);
                    }),
                )
                .child(SharedString::from(label))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_at_keeps_pointer_anchor_and_clamps_pan() {
        let mut z = State::default();
        z.base_size.set((800., 600.));
        // Zoom 2x anchored 100px right of center in a 1000x700 frame.
        z.zoom_at(2.0, 100., 0., 1000., 700.);
        assert_eq!(z.scale, 2.0);
        // ix = 100, new_pan_x = 100 - 100*2 = -100, within max_x = (1600 - 998)/2 = 301.
        assert!((z.pan.0 - (-100.)).abs() < 0.01);
        assert_eq!(z.pan.1, 0.);

        // Panning way past edge clamps cleanly.
        z.pan = (9999., -9999.);
        z.clamp_pan(1000., 700.);
        assert!((z.pan.0 - 301.).abs() < 0.5);
        assert!((z.pan.1 - (-251.)).abs() < 0.5);

        // Zooming back to 1.0 resets pan to exact origin.
        z.zoom_at(1.0, 100., 0., 1000., 700.);
        assert_eq!(z.scale, 1.0);
        assert_eq!(z.pan, (0., 0.));
    }
}
