//! Low-priority lookahead prefetch for adjacent local images so stepping through photos is instant.
use super::reuse;
use crate::g2::quick_look_overlay::turbo_jpeg;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Condvar, LazyLock, Mutex,
    },
    time::Duration,
};

/// Count of active foreground user decodes; prefetch pauses while non-zero so it never competes.
static FOREGROUND_ACTIVE: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct ForegroundGuard;
impl ForegroundGuard {
    pub fn enter() -> Self {
        FOREGROUND_ACTIVE.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for ForegroundGuard {
    fn drop(&mut self) {
        FOREGROUND_ACTIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Item {
    pub path: PathBuf,
    pub version: (u64, i64),
    pub room: (f32, f32),
    pub scale: f32,
}

struct Queue {
    generation: u64,
    items: Vec<Item>,
    last: Vec<Item>,
}

static STATE: LazyLock<(Mutex<Queue>, Condvar)> = LazyLock::new(|| {
    let pair = (
        Mutex::new(Queue {
            generation: 0,
            items: Vec::new(),
            last: Vec::new(),
        }),
        Condvar::new(),
    );
    let _ = std::thread::Builder::new()
        .name("flea-img-prefetch".into())
        .spawn(worker_loop);
    pair
});

static LATEST_GEN: AtomicU64 = AtomicU64::new(0);

/// Replaces the prefetch queue with the current cursor's neighbors (`+1, -1, +2, -2`).
/// Identical consecutive schedules are ignored so repaints never cancel in-flight prefetch.
pub(crate) fn schedule(items: Vec<Item>) {
    if items.is_empty() {
        return;
    }
    let (lock, cv) = &*STATE;
    if let Ok(mut q) = lock.lock() {
        if q.last == items {
            return;
        }
        let gen = LATEST_GEN.fetch_add(1, Ordering::AcqRel) + 1;
        q.generation = gen;
        q.last = items.clone();
        q.items = items;
        cv.notify_one();
    }
}

fn worker_loop() {
    let (lock, cv) = &*STATE;
    loop {
        let (gen, item) = {
            let mut q = match lock.lock() {
                Ok(q) => q,
                Err(_) => return,
            };
            while q.items.is_empty() {
                q = match cv.wait(q) {
                    Ok(q) => q,
                    Err(_) => return,
                };
            }
            (q.generation, q.items.remove(0))
        };

        // Yield while any foreground user decode is active.
        while FOREGROUND_ACTIVE.load(Ordering::Acquire) > 0 {
            if LATEST_GEN.load(Ordering::Acquire) != gen {
                break;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        if LATEST_GEN.load(Ordering::Acquire) != gen {
            continue;
        }
        if item.room.0 <= 2. || item.room.1 <= 2. || item.scale <= 0. {
            continue;
        }
        let Some((uw_px, uh_px)) = turbo_jpeg::read_upright_dims(&item.path) else {
            continue;
        };
        let (uw, uh) = (f64::from(uw_px), f64::from(uh_px));
        if uw <= 0. || uh <= 0. {
            continue;
        }
        let limit = 1. / f64::from(item.scale);
        let fit = flea::ui_logic_preview_core::thumbs::fit_scale(
            f64::from((item.room.0 - 2.).max(1.)),
            f64::from((item.room.1 - 2.).max(1.)),
            uw,
            uh,
            limit,
        );
        let size = super::fitted_pixels(uw, uh, fit, limit, f64::from(item.scale))
            .unwrap_or_else(|| {
                super::physical((uw * fit).round(), (uh * fit).round(), f64::from(item.scale))
            });
        if size.0 == 0 || size.1 == 0 {
            continue;
        }
        if reuse::kept(&item.path, item.version).is_some_and(|(kept_size, _)| kept_size == size) {
            continue;
        }
        let identity = reuse::file_identity(&item.path);
        let current = || {
            LATEST_GEN.load(Ordering::Acquire) == gen
                && FOREGROUND_ACTIVE.load(Ordering::Acquire) == 0
        };
        // Use at most 4 threads in background prefetch so UI/foreground stays completely responsive.
        if let Ok(image) = turbo_jpeg::decode_scaled(&item.path, size, &current, 4) {
            if LATEST_GEN.load(Ordering::Acquire) == gen {
                reuse::keep(&item.path, item.version, size, &image, identity);
            }
        }
    }
}
