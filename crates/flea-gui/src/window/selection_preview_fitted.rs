//! The column preview's poster or still, fitted inside the frame's border.
use super::{render::FRAME_BORDER, Frame, Kind};
use crate::g2::media_preview::{player::MediaPlayer, surface, view::Picture};
use flea::i18n::I18n;
use flea::ui_logic_media_preview::player::{Media, Status};
use flea::ui_logic_preview_core::{pixels::is_vector_name, thumbs};
use gpui::{div, img, prelude::*, px, RenderImage};
use std::sync::Arc;

/// The poster or still fits inside the border; vectors fill the room and rasters keep their pixel limit.
#[allow(clippy::too_many_arguments)]
pub(super) fn fitted(
    frame: &Frame,
    width: f32,
    height: f32,
    device: f32,
    zoom_scale: f32,
    zoom_pan: (f32, f32),
    base_size: Option<&std::cell::Cell<(f32, f32)>>,
    image_bounds: Option<std::rc::Rc<std::cell::RefCell<Option<gpui::Bounds<gpui::Pixels>>>>>,
    crop_overlay: impl FnOnce(f32, f32) -> Option<gpui::Div>,
) -> Option<gpui::Div> {
    frame.image.clone().map(|image| {
        let size = image.size(0);
        let (logical_w, logical_h) = drawn(
            frame,
            (size.width.0 as f64, size.height.0 as f64),
            width,
            height,
            device,
        );
        if let Some(slot) = base_size {
            slot.set((logical_w, logical_h));
        }
        let zoomed = zoom_scale > 1.005;
        let draw_w = if zoomed {
            (logical_w * zoom_scale).round()
        } else {
            logical_w
        };
        let draw_h = if zoomed {
            (logical_h * zoom_scale).round()
        } else {
            logical_h
        };
        let overlay = (!zoomed).then(|| crop_overlay(logical_w, logical_h)).flatten();
        let probe = image_bounds.map(|slot| {
            gpui::canvas(
                |bounds, _, _| bounds,
                move |_, bounds, _, _| *slot.borrow_mut() = Some(bounds),
            )
            .absolute()
            .inset_0()
        });
        let box_el = div()
            .relative()
            .w(px(draw_w))
            .h(px(draw_h))
            .flex_none()
            .child(
                img(image)
                    .debug_selector(|| "column-preview-image".into())
                    .size_full()
                    .object_fit(gpui::ObjectFit::Fill),
            )
            .children(probe)
            .children(overlay);
        if zoomed {
            let (inner_w, inner_h) = inner_room(width, height);
            let left = ((inner_w - draw_w) * 0.5 + zoom_pan.0).round();
            let top = ((inner_h - draw_h) * 0.5 + zoom_pan.1).round();
            div()
                .debug_selector(|| "column-preview-picture".into())
                .relative()
                .size_full()
                .overflow_hidden()
                .child(box_el.absolute().left(px(left)).top(px(top)))
        } else {
            div()
                .debug_selector(|| "column-preview-picture".into())
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(box_el)
        }
    })
}

fn inner_room(width: f32, height: f32) -> (f32, f32) {
    (
        (width - 2. * FRAME_BORDER).max(1.),
        (height - 2. * FRAME_BORDER).max(1.),
    )
}

/// The logical size a still of `w`x`h` pixels draws at in a frame of `width`x`height`, border included.
pub(super) fn drawn(
    frame: &Frame,
    (w, h): (f64, f64),
    width: f32,
    height: f32,
    device: f32,
) -> (f32, f32) {
    let original = frame
        .facts
        .as_ref()
        .filter(|m| m.w > 0 && m.h > 0)
        .map(|m| {
            if m.orient >= 5 {
                (m.h as f64, m.w as f64)
            } else {
                (m.w as f64, m.h as f64)
            }
        })
        .or_else(|| {
            frame
                .header_dims
                .map(|(w, h)| (f64::from(w), f64::from(h)))
        })
        .unwrap_or((0., 0.));
    let vector = is_vector_name(&frame.subject.row.name);
    // A raster never draws past one source pixel per device pixel.
    let limit = thumbs::preview_limit(
        frame.kind == Kind::Video,
        vector,
        w,
        h,
        original.0,
        original.1,
    ) / f64::from(device);
    let (inner_w, inner_h) = inner_room(width, height);
    let fit = thumbs::fit_scale(inner_w as f64, inner_h as f64, w, h, limit);
    let scale = f64::from(fit as f32);
    match crate::preview_quality::fitted_pixels(w, h, fit, limit, device.into()) {
        Some(own) => crate::preview_quality::own_size(own, device.into()),
        None => crate::preview_quality::logical_size(
            (w * scale).round(),
            (h * scale).round(),
            device.into(),
        ),
    }
}

/// cols-preview-video.html draws no play mark over the frame; the strip under it carries play.
pub(crate) fn column_picture(picture: Picture) -> Picture {
    match picture {
        Picture::Video { frame, .. } => Picture::Video {
            frame,
            poster: false,
        },
        other => other,
    }
}

/// A video frame's picture: the still before Play and again once the clip has ended, as v0.3.12 returns to its film-strip poster.
pub(crate) fn column_media(
    player: Option<&MediaPlayer>,
    still: Option<Arc<RenderImage>>,
    catalog: &I18n,
) -> Picture {
    let ended = |player: &MediaPlayer| {
        player.state.has_video
            && player.state.media == Media::Ended
            && player.status() != Status::Failed
    };
    column_picture(match player {
        Some(player) if still.is_none() || !ended(player) => {
            surface::picture(player, &surface::Facts::default(), catalog)
        }
        _ => Picture::Video {
            frame: still,
            poster: true,
        },
    })
}
