//! RuffleVita: games that paint their screen themselves clear a `BitmapData` in
//! each frame and copy dozens of others into it, often a whole background
//! first. On the CPU that's a few screens of pixels, and then the result has to
//! get to the GPU too.
//!
//! So where the GPU is faster, such copies are only noted, and done by the GPU
//! when the bitmap is shown. When the game wants to see or change the pixels
//! after all, the CPU goes through the same notes: nothing is read back. The
//! notes hold the sources' pixels as they were, so those may change meanwhile.

use super::bitmap_data::Color;
use ruffle_render::bitmap::{BitmapHandle, PixelRegion};
use ruffle_render::matrix::Matrix;
use swf::ColorTransform;
use std::sync::{Arc, OnceLock};

/// About what things take on the Vita, in nanoseconds: to lay a pixel over
/// another one, to give a pixel to the GPU, to have the GPU draw into a bitmap
/// at all, and for each piece of it.
const CPU_PIXEL: u64 = 17;
const UPLOAD_PIXEL: u64 = 16;
const GPU_PASS: u64 = 1_500_000;
const GPU_COPY: u64 = 40_000;

/// More copies than this are done on the CPU.
const MAX_COPIES: usize = 1000;

/// How often notes may turn out useless in a row, and for how many paintings
/// they aren't taken then.
const MAX_FAILURES: u8 = 3;
const REST: u8 = 60;

#[derive(Debug)]
pub struct NotedCopy {
    pub pixels: Arc<[Color]>,
    /// Of the source.
    pub width: u32,
    /// The source's texture, until it's drawn.
    pub handle: Option<BitmapHandle>,
    pub from: PixelRegion,
    /// As large as `from`, unless it's `placed`.
    pub to: PixelRegion,
    pub placed: Option<Placed>,
}

/// The whole source, drawn with a matrix. `to` is where that may be then.
#[derive(Debug, Clone, Copy)]
pub struct Placed {
    pub matrix: Matrix,
    pub color: ColorTransform,
    pub smooth: bool,
}

/// The copies into a bitmap since it was cleared.
#[derive(Debug, Default)]
pub struct Recipe {
    pub copies: Vec<NotedCopy>,
    /// The texture already shows them.
    pub drawn: bool,
    /// Copies are being noted, until something else happens to the bitmap.
    pub noting: bool,
    /// It was cleared, and only copied into since then.
    pub painting: bool,
    /// The notes had to be carried out on the CPU.
    failed: bool,
    /// Pixels and copies since it was cleared, whoever does them.
    area: u64,
    count: u64,
    /// Pixels of sources that weren't the same for a while.
    pub fresh: u64,
    failures: u8,
    rest: u8,
    /// Said in the log that the GPU does them.
    pub told: bool,
}

/// `RUFFLEVITA_COPIES`: 0 never notes copies, `test` always does.
fn setting() -> (bool, bool) {
    static SETTING: OnceLock<(bool, bool)> = OnceLock::new();
    *SETTING.get_or_init(|| {
        let value = std::env::var("RUFFLEVITA_COPIES").unwrap_or_default();
        (value != "0", value == "test")
    })
}

/// Development: whether copies are noted even if there's no use in it.
pub fn testing() -> bool {
    setting().1
}

impl Recipe {
    /// The bitmap is cleared or replaced as a whole.
    pub fn begin(&mut self, size: u64) {
        if self.failed {
            self.failures += 1;
            if self.failures >= MAX_FAILURES {
                self.failures = 0;
                self.rest = REST;
                self.told = false;
            }
        } else if self.noting {
            self.failures = 0;
        }
        let (enabled, testing) = setting();
        // Taking the last painting for an example.
        let cpu = self.area * CPU_PIXEL + size * UPLOAD_PIXEL;
        let gpu = GPU_PASS + self.count * GPU_COPY;
        self.noting = testing || enabled && self.count > 0 && self.rest == 0 && gpu + gpu / 4 < cpu;
        self.rest = self.rest.saturating_sub(1);
        self.copies.clear();
        self.painting = true;
        self.drawn = false;
        self.failed = false;
        (self.area, self.count, self.fresh) = (0, 0, 0);
    }

    pub fn count(&mut self, area: PixelRegion) {
        if self.painting {
            self.area += u64::from(area.width()) * u64::from(area.height());
            self.count += 1;
        }
    }

    pub fn is_full(&self) -> bool {
        self.copies.len() >= MAX_COPIES
    }

    /// Something else than copying happens to the bitmap.
    pub fn end(&mut self) {
        debug_assert!(self.copies.is_empty() || self.drawn);
        self.copies.clear();
        self.noting = false;
        self.painting = false;
    }

    /// The copies, for the CPU to do them.
    pub fn take(&mut self) -> Vec<NotedCopy> {
        self.failed = true;
        self.noting = false;
        std::mem::take(&mut self.copies)
    }
}
