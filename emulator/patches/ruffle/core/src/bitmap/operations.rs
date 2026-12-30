use crate::avm2::bytearray::{ByteArrayError, ByteArrayStorage};
use crate::avm2::error::make_error_2006;
use crate::avm2::vector::VectorStorage;
use crate::avm2::{Activation, Error, Value as Avm2Value};
use crate::bitmap::bitmap_data::{
    BitmapData, BitmapDataDrawError, BitmapRawData, ChannelOptions, Color, IBitmapDrawable,
    LehmerRng, ThresholdOperation,
};
use crate::bitmap::cpu_draw::{self, RowBlend};
use crate::bitmap::cpu_filter;
use crate::bitmap::recipe::{NotedCopy, Placed};
use crate::bitmap::turbulence::{Noise, Turbulence};
use crate::context::{RenderContext, UpdateContext};
use crate::display_object::{RenderOptions, TDisplayObject};
use gc_arena::Mutation;
use ruffle_render::backend::{CpuTriangles, RenderBackend};
use ruffle_render::bitmap::{PixelRegion, PixelSnapping};
use ruffle_render::commands::{Command, CommandHandler, CommandList, RenderBlendMode};
use ruffle_render::filters::Filter;
use ruffle_render::matrix::Matrix;
use ruffle_render::quality::StageQuality;
use ruffle_render::transform::Transform;
use std::cell::{Ref, RefMut};
use swf::{BlendMode, ColorTransform, Fixed8, Rectangle, Twips};

/// AVM1 and AVM2 have a shared set of operations they can perform on BitmapDatas.
/// Instead of directly manipulating the BitmapData in each place, they should call
/// a shared method here which will do it.
///
/// This will allow us to be able to optimise the implementations and share the
/// same code between VMs.
#[expect(clippy::too_many_arguments)]
pub fn fill_rect<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    color: u32,
) {
    let mut rect = PixelRegion::for_region_i32(x, y, width, height);
    rect.clamp(target.width(), target.height());

    if rect.width() == 0 || rect.height() == 0 {
        return;
    }

    let is_full = rect.width() == target.width() && rect.height() == target.height();

    let target = if is_full {
        // If we're filling the whole region, we can discard the gpu data
        target.discard_gpu_pixels(mc).0
    } else {
        // If we're filling a partial region, finish any gpu->cpu sync
        target.sync(renderer)
    };
    let mut write = target.borrow_mut(mc);
    let color = Color::from(color).to_premultiplied_alpha(write.transparency());

    if is_full {
        write.fill(color);
    } else {
        for y in rect.y_min..rect.y_max {
            write.set_pixel32_row_raw(rect.x_min, rect.x_max, y, color);
        }
    }
    write.set_cpu_dirty(mc, rect);
}

pub fn set_pixel32<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    x: u32,
    y: u32,
    color: u32,
) {
    if x >= target.width() || y >= target.height() {
        return;
    }
    let target = target.sync(renderer);
    let mut write = target.borrow_mut(mc);
    let transparency = write.transparency();
    write.set_pixel32_raw(
        x,
        y,
        Color::from(color).to_premultiplied_alpha(transparency),
    );
    write.set_cpu_dirty(mc, PixelRegion::for_pixel(x, y));
}

pub fn get_pixel32(target: BitmapData, renderer: &mut dyn RenderBackend, x: u32, y: u32) -> u32 {
    if x >= target.width() || y >= target.height() {
        return 0;
    }
    let read = target.read_area(PixelRegion::for_pixel(x, y), renderer);
    if read.transparency() {
        read.get_pixel32_raw(x, y).to_un_multiplied_alpha().into()
    } else {
        read.get_pixel32_raw(x, y).into()
    }
}

pub fn set_pixel<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    x: u32,
    y: u32,
    color: Color,
) {
    if x >= target.width() || y >= target.height() {
        return;
    }
    let target = target.sync(renderer);
    let mut write = target.borrow_mut(mc);

    if write.transparency() {
        let current_alpha = write.get_pixel32_raw(x, y).alpha();
        let color = color.with_alpha(current_alpha).to_premultiplied_alpha(true);
        write.set_pixel32_raw(x, y, color);
    } else {
        write.set_pixel32_raw(x, y, color.with_alpha(0xFF));
    }
    write.set_cpu_dirty(mc, PixelRegion::for_pixel(x, y));
}

pub fn get_pixel(target: BitmapData, renderer: &mut dyn RenderBackend, x: u32, y: u32) -> u32 {
    if x >= target.width() || y >= target.height() {
        return 0;
    }
    let read = target.read_area(PixelRegion::for_pixel(x, y), renderer);
    read.get_pixel32_raw(x, y)
        .to_un_multiplied_alpha()
        .with_alpha(0x0)
        .into()
}
pub fn flood_fill<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    x: u32,
    y: u32,
    color: u32,
) -> bool {
    if x >= target.width() || y >= target.height() {
        return false;
    }
    let target = target.sync(renderer);
    let mut write = target.borrow_mut(mc);
    let expected_color = write.get_pixel32_raw(x, y);
    let replace_color = Color::from(color).to_premultiplied_alpha(write.transparency());

    if expected_color == replace_color {
        // If we try to replace X with X, we'll infinite loop
        return false;
    }

    let mut pending = vec![(x, y)];
    let mut dirty_region = PixelRegion::for_pixel(x, y);

    while !pending.is_empty() {
        if let Some((x, y)) = pending.pop() {
            let old_color = write.get_pixel32_raw(x, y);
            if old_color == expected_color {
                if x > 0 {
                    pending.push((x - 1, y));
                }
                if y > 0 {
                    pending.push((x, y - 1));
                }
                if x < write.width() - 1 {
                    pending.push((x + 1, y))
                }
                if y < write.height() - 1 {
                    pending.push((x, y + 1));
                }
                write.set_pixel32_raw(x, y, replace_color);
                dirty_region.encompass(x, y);
            }
        }
    }
    write.set_cpu_dirty(mc, dirty_region);
    true
}

pub fn noise<'gc>(
    mc: &Mutation<'gc>,
    target: BitmapData<'gc>,
    seed: i32,
    low: u8,
    high: u8,
    channel_options: ChannelOptions,
    gray_scale: bool,
) {
    let (target, _) = target.overwrite_cpu_pixels_from_gpu(mc);
    let mut write = target.borrow_mut(mc);
    let transparency = write.transparency();

    let true_seed = if seed <= 0 {
        (-seed + 1) as u32
    } else {
        seed as u32
    };

    let mut rng = LehmerRng::with_seed(true_seed);

    for y in 0..write.height() {
        for x in 0..write.width() {
            let pixel_color = if gray_scale {
                let gray = rng.random_range(low..high);
                let alpha = if transparency && channel_options.contains(ChannelOptions::ALPHA) {
                    rng.random_range(low..high)
                } else {
                    255
                };

                Color::rgba(gray, gray, gray, alpha)
            } else {
                let r = if channel_options.contains(ChannelOptions::RED) {
                    rng.random_range(low..high)
                } else {
                    0
                };

                let g = if channel_options.contains(ChannelOptions::GREEN) {
                    rng.random_range(low..high)
                } else {
                    0
                };

                let b = if channel_options.contains(ChannelOptions::BLUE) {
                    rng.random_range(low..high)
                } else {
                    0
                };

                let a = if transparency && channel_options.contains(ChannelOptions::ALPHA) {
                    rng.random_range(low..high)
                } else {
                    255
                };

                Color::rgba(r, g, b, a)
            };

            write.set_pixel32_raw(x, y, pixel_color.to_premultiplied_alpha(transparency));
        }
    }
    let region = PixelRegion::for_whole_size(write.width(), write.height());
    write.set_cpu_dirty(mc, region)
}

#[expect(clippy::too_many_arguments)]
pub fn perlin_noise<'gc>(
    mc: &Mutation<'gc>,
    target: BitmapData<'gc>,
    base: (f64, f64),
    num_octaves: usize,
    random_seed: i64,
    stitch: bool,
    fractal_noise: bool,
    channel_options: ChannelOptions,
    grayscale: bool,
    offsets: Vec<(f64, f64)>, // must contain `num_octaves` values
) {
    let (target, _) = target.overwrite_cpu_pixels_from_gpu(mc);
    let mut write = target.borrow_mut(mc);

    let turb = Turbulence::from_seed(random_seed);

    let base_freq = (
        if base.0 == 0.0 { 0.0 } else { 1.0 / base.0 },
        if base.1 == 0.0 { 0.0 } else { 1.0 / base.1 },
    );

    let (width, height) = (write.width(), write.height());
    let (freq, stitch_info) = if stitch {
        Turbulence::stitching(base_freq, (0.0, 0.0), (width as f64, height as f64))
    } else {
        (base_freq, None)
    };
    let offsets = &offsets[..num_octaves];
    let noise = Noise::new(&turb, width, freq, stitch_info, fractal_noise, offsets);
    let transparency = write.transparency();

    let fill_rows = |first_y: usize, pixels: &mut [Color]| {
        let width = width as usize;
        // In fractal_sum and turbulence "modes", -1 comes out as 0 because of
        // the saturating conversion to u8.
        let mut channels: [Vec<f64>; 4] = std::array::from_fn(|c| vec![if c == 3 { 1.0 } else { -1.0 }; width]);
        for (row, pixels) in pixels.chunks_exact_mut(width).enumerate() {
            let y = (first_y + row) as u32;
            // grayscale mode is different enough to warrant its own branch
            if grayscale {
                noise.row(0, y, &mut channels[0]);
                if channel_options.contains(ChannelOptions::ALPHA) {
                    noise.row(1, y, &mut channels[3]);
                }
            } else {
                // Flash seems to pass the `color_channel` parameter to `turbulence`
                // somewhat strangely. It's not always r=0, g=1, b=2, a=3; instead,
                // it skips incrementing the parameter after channels that are
                // not included in `channel_options`.
                let mut channel = 0;
                for (c, values) in channels.iter_mut().enumerate() {
                    // `c` is always in 0..4, so `1 << c` is never actually truncated here
                    if channel_options.contains(ChannelOptions::from_bits_truncate(1 << c)) {
                        noise.row(channel, y, values);
                        channel += 1;
                    }
                }
            }

            // This is precisely how Adobe Flash converts the -1..1 or 0..1 floats to u8.
            // Please don't touch, it was difficult to figure out the exact method. :)
            let convert = |noise: f64| {
                (if fractal_noise {
                    // Yes, the + 0.5 for correct (nearest) rounding is done before the division by 2.0,
                    // making it technically less correct (I think), but this is how it is!
                    ((noise * 255.0 + 255.0) + 0.5) / 2.0
                } else {
                    (noise * 255.0) + 0.5
                }) as u8
            };
            for (x, pixel) in pixels.iter_mut().enumerate() {
                let r = convert(channels[0][x]);
                let (g, b) = if grayscale {
                    (r, r)
                } else {
                    (convert(channels[1][x]), convert(channels[2][x]))
                };
                let a = if transparency { convert(channels[3][x]) } else { 255 };
                *pixel = Color::rgba(r, g, b, a);
            }
        }
    };

    // The Vita has three cores for us.
    const THREADS: usize = 3;
    let size = width as usize * height as usize;
    let pixels = &mut write.raw_pixels_mut()[..size];
    if size * num_octaves < 1 << 16 {
        fill_rows(0, pixels);
    } else {
        let rows = (height as usize).div_ceil(THREADS);
        std::thread::scope(|scope| {
            let mut parts = pixels.chunks_mut(rows * width as usize).enumerate();
            let own = parts.next();
            for (part, pixels) in parts {
                let pixels = std::sync::Mutex::new(pixels);
                let pixels = std::sync::Arc::new(pixels);
                let theirs = pixels.clone();
                let fill_rows = &fill_rows;
                let work = move || fill_rows(part * rows, &mut theirs.lock().unwrap());
                let thread = std::thread::Builder::new().stack_size(128 << 10);
                if thread.spawn_scoped(scope, work).is_err() {
                    fill_rows(part * rows, &mut pixels.lock().unwrap());
                }
            }
            if let Some((_, pixels)) = own {
                fill_rows(0, pixels);
            }
        });
    }
    let region = PixelRegion::for_whole_size(write.width(), write.height());
    write.set_cpu_dirty(mc, region)
}

#[expect(clippy::too_many_arguments)]
pub fn copy_channel<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    dest_point: (i32, i32),
    src_rect: (i32, i32, i32, i32),
    source_bitmap: BitmapData<'gc>,
    source_channel: i32,
    dest_channel: i32,
) {
    let (min_x, min_y) = dest_point;
    let (src_min_x, src_min_y, src_width, src_height) = src_rect;

    let channel_shift: Option<u32> = match source_channel {
        // red
        1 => Some(16),
        // green
        2 => Some(8),
        // blue
        4 => Some(0),
        // alpha
        8 => Some(24),
        _ => None,
    };
    let transparency = target.transparency();

    let mut source_region =
        PixelRegion::for_whole_size(source_bitmap.width(), source_bitmap.height());
    let mut dest_region = PixelRegion::for_whole_size(target.width(), target.height());
    dest_region.clamp_with_intersection(
        (min_x, min_y),
        (src_min_x, src_min_y),
        (src_width, src_height),
        &mut source_region,
    );

    if dest_region.width() == 0 || dest_region.height() == 0 {
        return;
    }

    let source = if source_bitmap.ptr_eq(target) {
        None
    } else {
        Some(source_bitmap.read_area(source_region, renderer))
    };

    let target = target.sync(renderer);
    let mut write = target.borrow_mut(mc);

    for y in 0..dest_region.height().min(source_region.height()) {
        for x in 0..dest_region.width().min(source_region.width()) {
            let dst_x = dest_region.x_min + x;
            let dst_y = dest_region.y_min + y;
            let src_x = source_region.x_min + x;
            let src_y = source_region.y_min + y;

            let original_color: u32 = write
                .get_pixel32_raw(dst_x, dst_y)
                .to_un_multiplied_alpha()
                .into();

            let source_color: u32 = if let Some(source) = &source {
                source
                    .get_pixel32_raw(src_x, src_y)
                    .to_un_multiplied_alpha()
                    .into()
            } else {
                write
                    .get_pixel32_raw(src_x, src_y)
                    .to_un_multiplied_alpha()
                    .into()
            };

            let source_part = if let Some(shift) = channel_shift {
                (source_color >> shift) & 0xFF
            } else {
                0
            };

            let result_color: u32 = match dest_channel {
                // red
                1 => (original_color & 0xFF00FFFF) | (source_part << 16),
                // green
                2 => (original_color & 0xFFFF00FF) | (source_part << 8),
                // blue
                4 => (original_color & 0xFFFFFF00) | source_part,
                // alpha
                8 => (original_color & 0x00FFFFFF) | (source_part << 24),
                _ => original_color,
            };

            write.set_pixel32_raw(
                dst_x,
                dst_y,
                Color::from(result_color).to_premultiplied_alpha(transparency),
            );
        }
    }

    write.set_cpu_dirty(mc, dest_region);
}

#[expect(clippy::too_many_arguments)]
pub fn color_transform<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    x_min: u32,
    y_min: u32,
    x_max: u32,
    y_max: u32,
    color_transform: &ColorTransform,
) {
    // Flash bug: applying a color transform with only an alpha multiplier > 1 has no effect.
    if color_transform.r_multiply == Fixed8::ONE
        && color_transform.g_multiply == Fixed8::ONE
        && color_transform.b_multiply == Fixed8::ONE
        && color_transform.a_multiply >= Fixed8::ONE
        && color_transform.r_add == 0
        && color_transform.g_add == 0
        && color_transform.b_add == 0
        && color_transform.a_add == 0
    {
        return;
    }

    // Clamp both min and max coordinates to target size to enforce invariants
    let x_min = x_min.min(target.width());
    let y_min = y_min.min(target.height());
    let x_max = x_max.min(target.width());
    let y_max = y_max.min(target.height());

    if x_max == 0 || y_max == 0 || x_min == x_max || y_min == y_max {
        return;
    }

    let target = target.sync(renderer);
    let mut write = target.borrow_mut(mc);
    let transparency = write.transparency();

    // RuffleVita: row by row, and a pixel like the one before it isn't worked
    // out again (un-premultiplying is slow on the Vita, and bitmaps are mostly
    // runs of one colour).
    let transform = |color: Color| {
        let color = color_transform * swf::Color::from(color.to_un_multiplied_alpha());
        Color::from(color).to_premultiplied_alpha(transparency)
    };
    let stride = write.width() as usize;
    let pixels = write.raw_pixels_mut();
    let mut from = pixels[x_min as usize + y_min as usize * stride];
    let mut to = transform(from);
    for y in y_min as usize..y_max as usize {
        for pixel in &mut pixels[y * stride + x_min as usize..y * stride + x_max as usize] {
            if *pixel != from {
                from = *pixel;
                to = transform(from);
            }
            *pixel = to;
        }
    }
    write.set_cpu_dirty(
        mc,
        PixelRegion::encompassing_pixels((x_min, y_min), (x_max - 1, y_max - 1)),
    );
}

#[expect(clippy::too_many_arguments)]
pub fn threshold<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    source_bitmap: BitmapData<'gc>,
    src_rect: (i32, i32, i32, i32),
    dest_point: (i32, i32),
    operation: ThresholdOperation,
    threshold: u32,
    colour: u32,
    mask: u32,
    copy_source: bool,
) -> u32 {
    // Pre-compute the masked threshold
    let masked_threshold = threshold & mask;

    // Extract coords
    let (src_min_x, src_min_y, src_width, src_height) = src_rect;
    let (dest_min_x, dest_min_y) = dest_point;

    // The number of modified pixels
    // This doesn't seem to include pixels changed due to copy_source
    let mut modified_count = 0;
    let mut dirty_area: Option<PixelRegion> = None;

    let mut source_region =
        PixelRegion::for_whole_size(source_bitmap.width(), source_bitmap.height());
    let mut dest_region = PixelRegion::for_whole_size(target.width(), target.height());
    dest_region.clamp_with_intersection(
        (dest_min_x, dest_min_y),
        (src_min_x, src_min_y),
        (src_width, src_height),
        &mut source_region,
    );

    if dest_region.width() == 0 || dest_region.height() == 0 {
        return 0;
    }

    let source = if source_bitmap.ptr_eq(target) {
        None
    } else {
        Some(source_bitmap.read_area(source_region, renderer))
    };

    let target = target.sync(renderer);
    let mut write = target.borrow_mut(mc);

    // Check each pixel
    for y in 0..dest_region.height() {
        for x in 0..dest_region.width() {
            let dest_x = dest_region.x_min + x;
            let dest_y = dest_region.y_min + y;
            let src_x = source_region.x_min + x;
            let src_y = source_region.y_min + y;

            // Extract source colour
            let source_color = if let Some(source) = &source {
                source.get_pixel32_raw(src_x, src_y)
            } else {
                write.get_pixel32_raw(src_x, src_y)
            };

            // If the test, as defined by the operation pass then set to input colour
            if operation.matches(u32::from(source_color) & mask, masked_threshold) {
                modified_count += 1;
                // [NA] Spot the bug? We don't set the alpha to 0xFF for opaque BMDs. Yay flash.
                write.set_pixel32_raw(
                    dest_x,
                    dest_y,
                    Color::from(colour).to_premultiplied_alpha(true),
                );
            } else {
                // If the test fails, but copy_source is true then take the colour from the source
                if copy_source {
                    // [NA] Spot the bug? We don't set the alpha to 0xFF for opaque BMDs. Yay flash.
                    write.set_pixel32_raw(dest_x, dest_y, source_color);
                }
            }
            if let Some(dirty_area) = &mut dirty_area {
                dirty_area.encompass(dest_x, dest_y);
            } else {
                dirty_area = Some(PixelRegion::for_pixel(dest_x, dest_y));
            }
        }
    }

    if let Some(dirty_area) = dirty_area {
        write.set_cpu_dirty(mc, dirty_area);
    }

    modified_count
}

pub fn scroll<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    x: i32,
    y: i32,
) {
    let width = target.width() as i32;
    let height = target.height() as i32;

    if (x == 0 && y == 0) || x.abs() >= width || y.abs() >= height {
        return; // no-op
    }

    // since this is an "in-place copy", we have to iterate from bottom to top
    // when scrolling downwards - so if y is positive
    let reverse_y = y > 0;
    // and if only scrolling horizontally, we have to iterate from right to left
    // when scrolling right - so if x is positive
    let reverse_x = y == 0 && x > 0;

    // iteration ranges to use as source for the copy, from is inclusive, to is exclusive
    let y_from = if reverse_y { height - y - 1 } else { -y };
    let y_to = if reverse_y { -1 } else { height };
    let dy = if reverse_y { -1 } else { 1 };

    let x_from = if reverse_x {
        // we know x > 0
        width - x - 1
    } else {
        // x can be any sign
        (-x).max(0)
    };
    let x_to = if reverse_x { -1 } else { width.min(width - x) };
    let dx = if reverse_x { -1 } else { 1 };

    let target = target.sync(renderer);
    let mut write = target.borrow_mut(mc);

    let mut src_y = y_from;
    while src_y != y_to {
        let mut src_x = x_from;
        while src_x != x_to {
            let color = write.get_pixel32_raw(src_x as u32, src_y as u32);
            write.set_pixel32_raw((src_x + x) as u32, (src_y + y) as u32, color);
            src_x += dx;
        }
        src_y += dy;
    }

    let region = PixelRegion::for_whole_size(write.width(), write.height());
    write.set_cpu_dirty(mc, region)
}

pub fn palette_map<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    source_bitmap: BitmapData<'gc>,
    src_rect: (i32, i32, i32, i32),
    dest_point: (i32, i32),
    channel_arrays: ([u32; 256], [u32; 256], [u32; 256], [u32; 256]),
) {
    let (src_min_x, src_min_y, src_width, src_height) = src_rect;
    let (dest_min_x, dest_min_y) = dest_point;

    let mut source_region =
        PixelRegion::for_whole_size(source_bitmap.width(), source_bitmap.height());
    let mut dest_region = PixelRegion::for_whole_size(target.width(), target.height());
    dest_region.clamp_with_intersection(
        (dest_min_x, dest_min_y),
        (src_min_x, src_min_y),
        (src_width, src_height),
        &mut source_region,
    );

    if dest_region.width() == 0 || dest_region.height() == 0 {
        return;
    }

    let source = if source_bitmap.ptr_eq(target) {
        None
    } else {
        Some(source_bitmap.read_area(source_region, renderer))
    };

    let target = target.sync(renderer);
    let mut write = target.borrow_mut(mc);

    for y in 0..dest_region.height() {
        for x in 0..dest_region.width() {
            let dest_x = dest_region.x_min + x;
            let dest_y = dest_region.y_min + y;
            let src_x = source_region.x_min + x;
            let src_y = source_region.y_min + y;

            let source_color = if let Some(source) = &source {
                source
                    .get_pixel32_raw(src_x, src_y)
                    .to_un_multiplied_alpha()
            } else {
                write.get_pixel32_raw(src_x, src_y).to_un_multiplied_alpha()
            };

            let r = channel_arrays.0[source_color.red() as usize];
            let g = channel_arrays.1[source_color.green() as usize];
            let b = channel_arrays.2[source_color.blue() as usize];
            let a = channel_arrays.3[source_color.alpha() as usize];

            let sum = u32::wrapping_add(u32::wrapping_add(r, g), u32::wrapping_add(b, a));
            let mix_color = Color::from(sum).to_premultiplied_alpha(true);

            write.set_pixel32_raw(dest_x, dest_y, mix_color);
        }
    }

    write.set_cpu_dirty(mc, dest_region);
}

/// Compare two BitmapData objects.
/// Returns `None` if the bitmaps are equivalent.
pub fn compare<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    left: BitmapData<'gc>,
    right: BitmapData<'gc>,
) -> Option<BitmapData<'gc>> {
    // This function expects that the two bitmaps have the same dimensions.
    // TODO: Relax this assumption and return a special value instead?
    debug_assert_eq!(left.width(), right.width());
    debug_assert_eq!(left.height(), right.height());

    let left = left.sync(renderer).borrow();
    let right = right.sync(renderer).borrow();

    let mut different = false;
    let pixels = left
        .pixels()
        .iter()
        .zip(right.pixels())
        .map(|(bitmap_pixel, other_pixel)| {
            let bitmap_pixel = bitmap_pixel.to_un_multiplied_alpha();
            let other_pixel = other_pixel.to_un_multiplied_alpha();
            if bitmap_pixel == other_pixel {
                Color::rgba(0, 0, 0, 0)
            } else if bitmap_pixel.with_alpha(0) != other_pixel.with_alpha(0) {
                different = true;
                Color::rgba(
                    bitmap_pixel.red().wrapping_sub(other_pixel.red()),
                    bitmap_pixel.green().wrapping_sub(other_pixel.green()),
                    bitmap_pixel.blue().wrapping_sub(other_pixel.blue()),
                    0xff,
                )
            } else {
                different = true;
                let alpha = bitmap_pixel.alpha().wrapping_sub(other_pixel.alpha());
                Color::rgba(alpha, alpha, alpha, alpha)
            }
        })
        .collect();

    if different {
        Some(BitmapData::new_with_pixels(
            mc,
            left.width(),
            left.height(),
            true,
            pixels,
        ))
    } else {
        None
    }
}

pub fn hit_test_point(
    renderer: &mut dyn RenderBackend,
    target: BitmapData,
    alpha_threshold: u8,
    test_point: (i32, i32),
) -> bool {
    if target.is_point_in_bounds(test_point.0, test_point.1) {
        let x = test_point.0 as u32;
        let y = test_point.1 as u32;
        target
            .read_area(PixelRegion::for_pixel(x, y), renderer)
            .get_pixel32_raw(x, y)
            .alpha()
            // RuffleVita: 0 means 1 (ruffle#23870), or the empty space around
            // Super Smash Flash 2's platforms is solid.
            >= alpha_threshold.max(1)
    } else {
        false
    }
}

pub fn hit_test_rectangle(
    renderer: &mut dyn RenderBackend,
    target: BitmapData,
    alpha_threshold: u8,
    top_left: (i32, i32),
    size: (i32, i32),
) -> bool {
    let mut region = PixelRegion::for_region_i32(top_left.0, top_left.1, size.0, size.1);
    region.clamp(target.width(), target.height());
    let read = target.read_area(region, renderer);

    for y in region.y_min..region.y_max {
        for x in region.x_min..region.x_max {
            if read.get_pixel32_raw(x, y).alpha() >= alpha_threshold {
                return true;
            }
        }
    }
    false
}

pub fn hit_test_bitmapdata<'gc>(
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    self_point: (i32, i32),
    self_threshold: u8,
    test: BitmapData<'gc>,
    test_point: (i32, i32),
    test_threshold: u8,
) -> bool {
    let xd = test_point.0 - self_point.0;
    let yd = test_point.1 - self_point.1;
    let self_width = target.width() as i32;
    let self_height = target.height() as i32;
    let test_width = test.width() as i32;
    let test_height = test.height() as i32;
    let (self_x0, test_x0, width) = if xd < 0 {
        (
            0,
            (-xd) as u32,
            self_width.min(test_width + xd).max(0) as u32,
        )
    } else {
        (xd as u32, 0, test_width.min(self_width - xd).max(0) as u32)
    };
    let (self_y0, test_y0, height) = if yd < 0 {
        (
            0,
            (-yd) as u32,
            self_height.min(test_height + yd).max(0) as u32,
        )
    } else {
        (
            yd as u32,
            0,
            test_height.min(self_height - yd).max(0) as u32,
        )
    };

    let target = target.read_area(
        PixelRegion::for_region(self_x0, self_y0, width, height),
        renderer,
    );
    let test = test.read_area(
        PixelRegion::for_region(test_x0, test_y0, width, height),
        renderer,
    );

    for x in 0..width {
        for y in 0..height {
            let self_is_opaque =
                target.get_pixel32_raw(self_x0 + x, self_y0 + y).alpha() >= self_threshold;
            let test_is_opaque =
                test.get_pixel32_raw(test_x0 + x, test_y0 + y).alpha() >= test_threshold;
            if self_is_opaque && test_is_opaque {
                return true;
            }
        }
    }
    false
}

pub fn color_bounds_rect(
    renderer: &mut dyn RenderBackend,
    target: BitmapData,
    find_color: bool,
    mut mask: u32,
    mut color: u32,
) -> (u32, u32, u32, u32) {
    let mut min_x = target.width();
    let mut max_x = 0;
    let mut min_y = target.height();
    let mut max_y = 0;

    let target = target.sync(renderer).borrow();

    // We need to work in the same colorspace (premult) - but that means the color won't always match for opaque BMD
    // Let's just cheat it by pretending the alpha is part of the mask, that way it'll essentially ignore it (as it's always 0xFF)
    // For transparent ones, we kinda get this for free. If they specified alpha, they need to add alpha to the mask.
    // If they didn't specify alpha, it'll premult down to 0, and match everything (in FP too)
    if !target.transparency() {
        mask |= 0xFF000000;
    }
    color = Color::bgra_u32(color)
        .to_premultiplied_alpha(target.transparency())
        .to_bgra_u32();

    for x in 0..target.width() {
        for y in 0..target.height() {
            let pixel_raw: u32 = target.get_pixel32_raw(x, y).into();
            let color_matches = if find_color {
                (pixel_raw & mask) == color
            } else {
                (pixel_raw & mask) != color
            };

            if color_matches {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }

    // Flash treats a match of (0, 0) alone as none.
    if max_x > 0 || max_y > 0 {
        let x = min_x;
        let y = min_y;
        let w = max_x - min_x + 1;
        let h = max_y - min_y + 1;
        (x, y, w, h)
    } else {
        (0, 0, 0, 0)
    }
}

pub fn merge<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    source_bitmap: BitmapData<'gc>,
    src_rect: (i32, i32, i32, i32),
    dest_point: (i32, i32),
    rgba_mult: (i32, i32, i32, i32),
) {
    let (src_min_x, src_min_y, src_width, src_height) = src_rect;
    let (dest_min_x, dest_min_y) = dest_point;
    let transparency = target.transparency();

    let mut source_region =
        PixelRegion::for_whole_size(source_bitmap.width(), source_bitmap.height());
    let mut dest_region = PixelRegion::for_whole_size(target.width(), target.height());
    dest_region.clamp_with_intersection(
        (dest_min_x, dest_min_y),
        (src_min_x, src_min_y),
        (src_width, src_height),
        &mut source_region,
    );

    if dest_region.width() == 0 || dest_region.height() == 0 {
        return;
    }

    let source = if source_bitmap.ptr_eq(target) {
        None
    } else {
        Some(source_bitmap.read_area(source_region, renderer))
    };

    let target = target.sync(renderer);
    let mut write = target.borrow_mut(mc);

    for y in 0..dest_region.height() {
        for x in 0..dest_region.width() {
            let dest_x = dest_region.x_min + x;
            let dest_y = dest_region.y_min + y;
            let src_x = source_region.x_min + x;
            let src_y = source_region.y_min + y;

            let source_color = if let Some(source) = &source {
                source
                    .get_pixel32_raw(src_x, src_y)
                    .to_un_multiplied_alpha()
            } else {
                write.get_pixel32_raw(src_x, src_y).to_un_multiplied_alpha()
            };

            let dest_color = write
                .get_pixel32_raw(dest_x, dest_y)
                .to_un_multiplied_alpha();

            let red_mult = rgba_mult.0.clamp(0, 256) as u16;
            let green_mult = rgba_mult.1.clamp(0, 256) as u16;
            let blue_mult = rgba_mult.2.clamp(0, 256) as u16;
            let alpha_mult = rgba_mult.3.clamp(0, 256) as u16;

            let red = (source_color.red() as u16 * red_mult
                + dest_color.red() as u16 * (256 - red_mult))
                / 256;
            let green = (source_color.green() as u16 * green_mult
                + dest_color.green() as u16 * (256 - green_mult))
                / 256;
            let blue = (source_color.blue() as u16 * blue_mult
                + dest_color.blue() as u16 * (256 - blue_mult))
                / 256;
            let alpha = (source_color.alpha() as u16 * alpha_mult
                + dest_color.alpha() as u16 * (256 - alpha_mult))
                / 256;

            let mix_color = Color::rgba(red as u8, green as u8, blue as u8, alpha as u8);

            write.set_pixel32_raw(
                dest_x,
                dest_y,
                mix_color.to_premultiplied_alpha(transparency),
            );
        }
    }

    write.set_cpu_dirty(mc, dest_region);
}

pub fn copy_pixels<'gc>(
    context: &mut UpdateContext<'gc>,
    target: BitmapData<'gc>,
    source_bitmap: BitmapData<'gc>,
    src_rect: (i32, i32, i32, i32),
    dest_point: (i32, i32),
    merge_alpha: bool,
) {
    let (src_min_x, src_min_y, src_width, src_height) = src_rect;
    let (dest_min_x, dest_min_y) = dest_point;
    let transparency = target.transparency();
    let source_transparency = source_bitmap.transparency();

    let mut source_region =
        PixelRegion::for_whole_size(source_bitmap.width(), source_bitmap.height());
    let mut dest_region = PixelRegion::for_whole_size(target.width(), target.height());
    dest_region.clamp_with_intersection(
        (dest_min_x, dest_min_y),
        (src_min_x, src_min_y),
        (src_width, src_height),
        &mut source_region,
    );

    if dest_region.width() == 0 || dest_region.height() == 0 {
        return;
    }

    copy_on_cpu(
        context.gc(),
        context.renderer,
        source_bitmap,
        target,
        source_region,
        dest_region,
        (source_transparency && !transparency) || merge_alpha,
    );
}

/// RuffleVita: `(c / (a / 255.0)).round() as u8` for every alpha `a` (high
/// byte) and channel `c` (low byte), as `copy_pixels_with_alpha_source`
/// used to work it out per pixel.
fn unmultiply_table() -> &'static [u8; 65536] {
    static TABLE: std::sync::OnceLock<Box<[u8; 65536]>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = Box::new([0u8; 65536]);
        for alpha in 0..256 {
            let a = alpha as f64 / 255.0;
            for c in 0..256 {
                table[alpha << 8 | c] = (c as f64 / a).round() as u8;
            }
        }
        table
    })
}

#[expect(clippy::too_many_arguments)]
pub fn copy_pixels_with_alpha_source<'gc>(
    context: &mut UpdateContext<'gc>,
    target: BitmapData<'gc>,
    source_bitmap: BitmapData<'gc>,
    src_rect: (i32, i32, i32, i32),
    dest_point: (i32, i32),
    alpha_bitmap: BitmapData<'gc>,
    alpha_point: (i32, i32),
    merge_alpha: bool,
) {
    if source_bitmap.ptr_eq(alpha_bitmap)
        && alpha_point.0 == src_rect.0
        && alpha_point.1 == src_rect.1
    {
        copy_pixels(
            context,
            target,
            source_bitmap,
            src_rect,
            dest_point,
            merge_alpha,
        );
        return;
    }

    let (src_min_x, src_min_y, src_width, src_height) = src_rect;
    let (dest_min_x, dest_min_y) = dest_point;
    let transparency = target.transparency();
    let source_transparency = source_bitmap.transparency();
    let alpha_transparency = alpha_bitmap.transparency();

    let mut source_region =
        PixelRegion::for_region_i32(src_min_x, src_min_y, src_width, src_height);
    source_region.clamp(source_bitmap.width(), source_bitmap.height());
    let source_bitmap = if source_bitmap.ptr_eq(target) {
        None
    } else {
        Some(source_bitmap.read_area(source_region, context.renderer))
    };

    let mut alpha_region =
        PixelRegion::for_region_i32(alpha_point.0, alpha_point.1, src_width, src_height);
    alpha_region.clamp(alpha_bitmap.width(), alpha_bitmap.height());
    let alpha_bitmap = if alpha_bitmap.ptr_eq(target) {
        None
    } else {
        Some(alpha_bitmap.read_area(alpha_region, context.renderer))
    };

    let target = target.sync(context.renderer);
    let mut write = target.borrow_mut(context.gc());

    // RuffleVita: the usual case, three different bitmaps, row by row with
    // the bounds worked out once (same sums as the general loop below).
    if let (Some(source), Some(alpha)) = (&source_bitmap, &alpha_bitmap) {
        // Where `start + i` stays inside `0..len`, for every i in `range`.
        let fit = |range: (i64, i64), start: i64, len: u32| (range.0.max(-start), range.1.min(len as i64 - start));
        let mut xs = (0i64, src_width as i64);
        let mut ys = (0i64, src_height as i64);
        xs = fit(xs, dest_min_x as i64, write.width());
        ys = fit(ys, dest_min_y as i64, write.height());
        xs = fit(xs, src_min_x as i64, source.width());
        ys = fit(ys, src_min_y as i64, source.height());
        if alpha_transparency {
            xs = fit(xs, alpha_point.0 as i64, alpha.width());
            ys = fit(ys, alpha_point.1 as i64, alpha.height());
        }
        let (source_width, alpha_width, dest_width) =
            (source.width() as i64, alpha.width() as i64, write.width() as i64);
        let source_pixels = source.pixels_or_fill();
        let alpha_pixels = alpha.pixels_or_fill();
        let dest_pixels = write.raw_pixels_mut();
        for y in ys.0..ys.1 {
            for x in xs.0..xs.1 {
                let source_color = match source_pixels {
                    Ok(p) => p[((src_min_y as i64 + y) * source_width + src_min_x as i64 + x) as usize],
                    Err(fill) => fill,
                };
                let final_alpha = if alpha_transparency {
                    let a = match alpha_pixels {
                        Ok(p) => p[((alpha_point.1 as i64 + y) * alpha_width + alpha_point.0 as i64 + x) as usize],
                        Err(fill) => fill,
                    }
                    .alpha();
                    if source_transparency {
                        ((a as u16 * source_color.alpha() as u16) >> 8) as u8
                    } else {
                        a
                    }
                } else if source_transparency {
                    source_color.alpha()
                } else {
                    255
                };
                let unmultiply = &unmultiply_table()[(source_color.alpha() as usize) << 8..][..256];
                let intermediate_color = Color::rgba(
                    unmultiply[source_color.red() as usize],
                    unmultiply[source_color.green() as usize],
                    unmultiply[source_color.blue() as usize],
                    source_color.alpha(),
                )
                .with_alpha(final_alpha)
                .to_premultiplied_alpha(true);
                let dest = &mut dest_pixels[((dest_min_y as i64 + y) * dest_width + dest_min_x as i64 + x) as usize];
                *dest = if merge_alpha || !transparency {
                    dest.blend_over(&intermediate_color)
                } else {
                    intermediate_color
                };
            }
        }
        let mut dirty_region = PixelRegion::encompassing_pixels_i32(
            ((dest_min_x), (dest_min_y)),
            ((dest_min_x + src_width), (dest_min_y + src_height)),
        );
        dirty_region.clamp(write.width(), write.height());
        write.set_cpu_dirty(context.gc(), dirty_region);
        return;
    }

    for src_y in src_min_y..(src_min_y + src_height) {
        for src_x in src_min_x..(src_min_x + src_width) {
            let dest_x = src_x - src_min_x + dest_min_x;
            let dest_y = src_y - src_min_y + dest_min_y;

            if !write.is_point_in_bounds(dest_x, dest_y) {
                continue;
            }

            let source_color = if let Some(source_bitmap) = &source_bitmap {
                if !source_bitmap.is_point_in_bounds(src_x, src_y) {
                    continue;
                }
                source_bitmap.get_pixel32_raw(src_x as u32, src_y as u32)
            } else {
                if !write.is_point_in_bounds(src_x, src_y) {
                    continue;
                }
                write.get_pixel32_raw(src_x as u32, src_y as u32)
            };

            let mut dest_color = write.get_pixel32_raw(dest_x as u32, dest_y as u32);

            let alpha_x = src_x - src_min_x + alpha_point.0;
            let alpha_y = src_y - src_min_y + alpha_point.1;

            let final_alpha = if alpha_transparency {
                let a = if let Some(alpha_bitmap) = &alpha_bitmap {
                    if !alpha_bitmap.is_point_in_bounds(alpha_x, alpha_y) {
                        continue;
                    }
                    alpha_bitmap
                        .get_pixel32_raw(alpha_x as u32, alpha_y as u32)
                        .alpha()
                } else {
                    if !write.is_point_in_bounds(alpha_x, alpha_y) {
                        continue;
                    }
                    write
                        .get_pixel32_raw(alpha_x as u32, alpha_y as u32)
                        .alpha()
                };

                if source_transparency {
                    ((a as u16 * source_color.alpha() as u16) >> 8) as u8
                } else {
                    a
                }
            } else if source_transparency {
                source_color.alpha()
            } else {
                255
            };

            // RuffleVita: the same sums as before, looked up (three float
            // divisions and roundings per pixel are slow on the Vita).
            let unmultiply = &unmultiply_table()[(source_color.alpha() as usize) << 8..][..256];
            let r = unmultiply[source_color.red() as usize];
            let g = unmultiply[source_color.green() as usize];
            let b = unmultiply[source_color.blue() as usize];
            let intermediate_color = Color::rgba(r, g, b, source_color.alpha())
                .with_alpha(final_alpha)
                .to_premultiplied_alpha(true);

            // there are some interesting conditions in the following
            // lines, these are a result of comparing the output in
            // many parameter combinations with that of Adobe's player,
            // and finding patterns in the differences.
            dest_color = if merge_alpha || !transparency {
                dest_color.blend_over(&intermediate_color)
            } else {
                intermediate_color
            };

            write.set_pixel32_raw(dest_x as u32, dest_y as u32, dest_color);
        }
    }
    let mut dirty_region = PixelRegion::encompassing_pixels_i32(
        ((dest_min_x), (dest_min_y)),
        ((dest_min_x + src_width), (dest_min_y + src_height)),
    );
    dirty_region.clamp(write.width(), write.height());
    write.set_cpu_dirty(context.gc(), dirty_region);
}

/// RuffleVita: the pixels of `region`.
fn read_picture<'gc>(
    context: &mut UpdateContext<'gc>,
    bitmap: BitmapData<'gc>,
    region: PixelRegion,
) -> cpu_filter::Picture {
    let (width, height) = (region.width() as usize, region.height() as usize);
    let mut pixels = Vec::with_capacity(width * height);
    if width * height > 0 {
        let read = bitmap.read_area(region, context.renderer);
        for y in region.y_min..region.y_max {
            pixels.extend((region.x_min..region.x_max).map(|x| {
                let c = read.get_pixel32_raw(x, y);
                [c.red(), c.green(), c.blue(), c.alpha()]
            }));
        }
    }
    cpu_filter::Picture { width, height, pixels }
}

/// RuffleVita: replaces `dest_region` by the filtered `source_region`.
/// `map` is the bitmap of a displacement map filter.
fn filter_on_cpu<'gc>(
    context: &mut UpdateContext<'gc>,
    target: BitmapData<'gc>,
    source: BitmapData<'gc>,
    source_region: PixelRegion,
    dest_region: PixelRegion,
    filter: &Filter,
    map: Option<BitmapData<'gc>>,
) {
    let (width, height) = (dest_region.width() as usize, dest_region.height() as usize);
    let picture = if let (Filter::DisplacementMapFilter(filter), Some(map)) = (filter, map) {
        let whole = |bitmap: BitmapData<'gc>| PixelRegion::for_whole_size(bitmap.width(), bitmap.height());
        let from = (source_region.x_min as usize, source_region.y_min as usize);
        let source = read_picture(context, source, whole(source));
        let map = read_picture(context, map, whole(map));
        cpu_filter::displace(&source, &map, filter, from, (width, height))
    } else {
        let mut picture = read_picture(context, source, source_region);
        cpu_filter::apply(&mut picture, filter);
        picture
    };

    let mut write = target.sync(context.renderer).borrow_mut(context.gc());
    let transparency = write.transparency();
    for (y, row) in (dest_region.y_min..).zip(picture.pixels.chunks_exact(width)) {
        for (x, &[r, g, b, a]) in (dest_region.x_min..).zip(row) {
            write.set_pixel32_raw(x, y, Color::rgba(r, g, b, if transparency { a } else { 255 }));
        }
    }
    write.set_cpu_dirty(context.gc(), dest_region);
}

pub fn apply_filter<'gc>(
    context: &mut UpdateContext<'gc>,
    target: BitmapData<'gc>,
    source: BitmapData<'gc>,
    source_point: (u32, u32),
    source_size: (u32, u32),
    dest_point: (u32, u32),
    filter: Filter,
    map: Option<BitmapData<'gc>>,
) {
    // Prevent creating 0x0 textures.
    // FIXME: this is not correct.
    // Currently at minimum, applyFilter(blur) is bugged in that
    // it doesn't include the blur's dimensions (see calculate_dest_rect).
    // In other words, blur with 0x0 source rect is not supposed to be a noop.
    // Once it is fixed, this check should be removed or replaced by
    // "if after including size adjustment the size is still 0, return".
    if source_size.0 == 0 || source_size.1 == 0 {
        return;
    }

    if !context.renderer.is_filter_supported(&filter) {
        let mut source_region = PixelRegion::for_whole_size(source.width(), source.height());
        let mut dest_region = PixelRegion::for_whole_size(target.width(), target.height());
        dest_region.clamp_with_intersection(
            (dest_point.0 as i32, dest_point.1 as i32),
            (source_point.0 as i32, source_point.1 as i32),
            (source_size.0 as i32, source_size.1 as i32),
            &mut source_region,
        );

        if dest_region.width() == 0 || dest_region.height() == 0 {
            return;
        }

        if cpu_filter::supports(&filter) || map.is_some() {
            filter_on_cpu(context, target, source, source_region, dest_region, &filter, map);
            return;
        }

        // Until we support these filters, treat this like a copy
        copy_on_cpu(
            context.gc(),
            context.renderer,
            source,
            target,
            source_region,
            dest_region,
            false,
        );
        return;
    }

    let source_handle = source.bitmap_handle(context.gc(), context.renderer);
    target.take_back_texture(context.gc());
    let (target, _) = target.overwrite_cpu_pixels_from_gpu(context.gc());
    let mut write = target.borrow_mut(context.gc());
    let dest = write.bitmap_handle(context.renderer);

    let sync_handle = context.renderer.apply_filter(
        source_handle,
        source_point,
        source_size,
        dest,
        dest_point,
        filter,
    );
    let region = PixelRegion::for_whole_size(write.width(), write.height());
    match sync_handle {
        Some(sync_handle) => write.set_gpu_dirty(context.gc(), sync_handle, region),
        None => {
            tracing::warn!("BitmapData.apply_filter: Renderer not yet implemented")
        }
    }
}

/// RuffleVita: sets each pixel of `dest_region` to `pixel(dest, source)`,
/// or to the source pixel with no `pixel`, row by row (then a `memcpy`).
/// Was a bounds-checked lookup of both bitmaps' buffers per pixel, the bulk
/// of a blitting game's frame.
fn copy_rows<'gc, F: Fn(Color, Color) -> Color>(
    source: &BitmapRawData<'gc>,
    dest: &mut BitmapRawData<'gc>,
    source_region: PixelRegion,
    dest_region: PixelRegion,
    pixel: Option<F>,
) {
    let (width, height) = (dest_region.width() as usize, dest_region.height() as usize);
    let source_width = source.width() as usize;
    let dest_width = dest.width() as usize;
    let source_pixels = source.pixels_or_fill();
    let dest_pixels = dest.raw_pixels_mut();
    for y in 0..height {
        let d = (dest_region.y_min as usize + y) * dest_width + dest_region.x_min as usize;
        let dest_row = &mut dest_pixels[d..d + width];
        match source_pixels {
            Ok(source_pixels) => {
                let s = (source_region.y_min as usize + y) * source_width + source_region.x_min as usize;
                let source_row = &source_pixels[s..s + width];
                match &pixel {
                    None => dest_row.copy_from_slice(source_row),
                    Some(pixel) => {
                        for (d, &s) in dest_row.iter_mut().zip(source_row) {
                            *d = pixel(*d, s);
                        }
                    }
                }
            }
            Err(fill) => match &pixel {
                None => dest_row.fill(fill),
                Some(pixel) => {
                    for d in dest_row.iter_mut() {
                        *d = pixel(*d, fill);
                    }
                }
            },
        }
    }
}

fn copy_on_cpu<'gc>(
    context: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    source: BitmapData<'gc>,
    dest: BitmapData<'gc>,
    source_region: PixelRegion,
    dest_region: PixelRegion,
    mut blend: bool,
) {
    if !source.transparency() {
        // We don't need to blend if we're copying an opaque texture, the alpha would be 255 anyway
        blend = false;
    }
    if !blend && source.ptr_eq(dest) && source_region == dest_region {
        // Copying the same area of self to self, noop
        return;
    }

    if !source.ptr_eq(dest) && dest.note_copy(context, renderer, source, source_region, dest_region, blend, None) {
        return;
    }

    if source.ptr_eq(dest) {
        let dest = dest.sync(renderer);
        let mut write = dest.borrow_mut(context);

        for y in 0..dest_region.height() {
            for x in 0..dest_region.width() {
                let mut color =
                    write.get_pixel32_raw(source_region.x_min + x, source_region.y_min + y);
                if blend {
                    color = write
                        .get_pixel32_raw(dest_region.x_min + x, dest_region.y_min + y)
                        .blend_over(&color);
                }
                write.set_pixel32_raw(dest_region.x_min + x, dest_region.y_min + y, color);
            }
        }

        write.set_cpu_dirty(context, dest_region);
    } else {
        let dest = dest.sync(renderer);
        let mut dest_write = dest.borrow_mut(context);
        let source_read = source.read_area(source_region, renderer);

        // RuffleVita: the first copy after clearing a screen is often its
        // whole background.
        let plain = if blend {
            dest_write.transparency() && dest_write.is_cleared()
        } else {
            (dest_write.transparency() || !source_read.transparency()) && !dest_write.has_own_pixels()
        };
        if plain && dest_region == PixelRegion::for_whole_size(dest_write.width(), dest_write.height()) {
            if let Ok(pixels) = source_read.pixels_or_fill() {
                dest_write.replace_pixels(pixels, source_read.width() as usize, source_region);
                dest_write.set_cpu_dirty(context, dest_region);
                return;
            }
        }

        if !blend && (dest_write.transparency() || !source_read.transparency()) {
            // Copying (not blending) anything to a transparent texture,
            // or copying an opaque texture to an opaque texture,
            // means we can skip alpha premultiplication

            if dest_region == source_region
                && dest_region.width() == dest_write.width()
                && dest_region.height() == dest_write.height()
                && dest_region.width() == source_read.width()
                && dest_region.height() == source_read.height()
            {
                // Copying an entire texture that's the same size and type? Just replace the whole thing
                dest_write
                    .raw_pixels_mut()
                    .copy_from_slice(source_read.raw_pixels());
            } else {
                // RuffleVita: whole rows at a time, not a pixel lookup each.
                copy_rows(&source_read, &mut dest_write, source_region, dest_region, None::<fn(Color, Color) -> Color>);
            }
        } else {
            // Copying (not blending) a transparent texture to an opaque texture,
            // or blending anything to anything

            let opaque = !dest_write.transparency();
            if blend {
                if let Ok(pixels) = source_read.pixels_or_fill() {
                    // RuffleVita: with whole runs of pixels at a time.
                    let source_width = source_read.width() as usize;
                    let dest_width = dest_write.width() as usize;
                    let width = dest_region.width() as usize;
                    let from = Color::slice_as_raw(pixels);
                    let to = Color::slice_as_raw_mut(dest_write.raw_pixels_mut());
                    let occupied = source_read.occupied();
                    for y in 0..dest_region.height() as usize {
                        let row = source_region.y_min as usize + y;
                        let s = row * source_width + source_region.x_min as usize;
                        let d = (dest_region.y_min as usize + y) * dest_width + dest_region.x_min as usize;
                        let Some(occupied) = &occupied else {
                            cpu_draw::over_row(&mut to[d..d + width], &from[s..s + width], opaque);
                            continue;
                        };
                        let left = source_region.x_min as usize;
                        occupied.runs(row, left, left + width, |a, b| {
                            let (a, b) = (a - left, b - left);
                            cpu_draw::over_row(&mut to[d + a..d + b], &from[s + a..s + b], opaque);
                        });
                    }
                    dest_write.set_cpu_dirty(context, dest_region);
                    return;
                }
            }
            copy_rows(&source_read, &mut dest_write, source_region, dest_region, Some(|d: Color, s: Color| {
                let mut color = if blend { d.blend_over(&s) } else { s };
                if opaque {
                    color = color.with_alpha(255);
                }
                color
            }));
        }

        dest_write.set_cpu_dirty(context, dest_region);
    }
}

fn blend_and_transform<'gc>(
    context: &mut UpdateContext<'gc>,
    source: BitmapData<'gc>,
    dest: BitmapData<'gc>,
    source_region: PixelRegion,
    dest_region: PixelRegion,
    transform: &ColorTransform,
) {
    if source.ptr_eq(dest) {
        let dest = dest.sync(context.renderer);
        let mut write = dest.borrow_mut(context.gc());

        for y in 0..dest_region.height() {
            for x in 0..dest_region.width() {
                let mut color =
                    write.get_pixel32_raw(source_region.x_min + x, source_region.y_min + y);
                color = Color::from(transform * swf::Color::from(color.to_un_multiplied_alpha()))
                    .to_premultiplied_alpha(true);
                color = write
                    .get_pixel32_raw(dest_region.x_min + x, dest_region.y_min + y)
                    .blend_over(&color);
                if !write.transparency() {
                    color = color.with_alpha(255);
                }
                write.set_pixel32_raw(dest_region.x_min + x, dest_region.y_min + y, color);
            }
        }

        write.set_cpu_dirty(context.gc(), dest_region);
    } else {
        let dest = dest.sync(context.renderer);
        let mut dest_write = dest.borrow_mut(context.gc());
        let source_read = source.read_area(source_region, context.renderer);
        let opaque = !dest_write.transparency();

        for y in 0..dest_region.height() {
            for x in 0..dest_region.width() {
                let mut color =
                    source_read.get_pixel32_raw(source_region.x_min + x, source_region.y_min + y);
                color = Color::from(transform * swf::Color::from(color.to_un_multiplied_alpha()))
                    .to_premultiplied_alpha(true);
                color = dest_write
                    .get_pixel32_raw(dest_region.x_min + x, dest_region.y_min + y)
                    .blend_over(&color);
                if opaque {
                    color = color.with_alpha(255);
                }
                dest_write.set_pixel32_raw(dest_region.x_min + x, dest_region.y_min + y, color);
            }
        }

        dest_write.set_cpu_dirty(context.gc(), dest_region);
    }
}

/// Applies `transform` to premultiplied pixels.
fn recolor_pixels(pixels: &mut [u32], transform: &ColorTransform) {
    let fade = ColorTransform { a_multiply: transform.a_multiply, ..Default::default() };
    let alpha = transform.a_multiply.to_f32() * 256.0;
    if *transform == fade && (0.0..=256.0).contains(&alpha) {
        // Only more transparent.
        let alpha = alpha as u32;
        for p in pixels {
            const LANES: u32 = 0x00ff_00ff;
            let (rb, ga) = ((*p & LANES) * alpha + 0x0080_0080, ((*p >> 8) & LANES) * alpha + 0x0080_0080);
            *p = ((rb >> 8) & LANES) | (ga & !LANES);
        }
        return;
    }
    // Neighbours are often the same.
    let mut last = (0, 0);
    let mut known = false;
    for p in pixels {
        if !known || last.0 != *p {
            let [r, g, b, a] = p.to_le_bytes();
            let color = swf::Color::from(Color::rgba(r, g, b, a).to_un_multiplied_alpha());
            let color = Color::from(transform * color).to_premultiplied_alpha(true);
            last = (*p, u32::from_le_bytes([color.red(), color.green(), color.blue(), color.alpha()]));
            known = true;
        }
        *p = last.1;
    }
}

/// RuffleVita: `draw` for a small scaled or rotated bitmap, for targets that
/// the game also changes on the CPU. `false` if it's better left to the GPU.
fn draw_bitmap_on_cpu<'gc>(
    context: &mut UpdateContext<'gc>,
    target: BitmapData<'gc>,
    source: BitmapData<'gc>,
    transform: &Transform,
    region: PixelRegion,
    smoothing: bool,
) -> bool {
    /// About what the CPU draws in the time a buffer takes to the GPU and back.
    const MAX_PIXELS: u32 = 40_000;

    let recolor = transform.color_transform != ColorTransform::default();
    // The rows of `source` that are needed, with one more for smoothing.
    let matrix = &transform.matrix;
    let rows = if matrix.b == 0.0 && matrix.d != 0.0 {
        let row = |y: u32| (f64::from(y) - matrix.ty.to_pixels()) / f64::from(matrix.d);
        let (a, b) = (row(region.y_min), row(region.y_max));
        let limit = |v: f64| v.clamp(0.0, source.height().into()) as usize;
        limit(a.min(b).floor() - 1.0)..limit(a.max(b).ceil() + 1.0)
    } else {
        0..source.height() as usize
    };
    if region.width() * region.height() > MAX_PIXELS
        || (recolor && source.width() as usize * rows.len() > MAX_PIXELS as usize)
        || target.ptr_eq(source)
        || source.disposed()
        || !source.can_read(PixelRegion::for_whole_size(source.width(), source.height()))
        || !target.ready_for_cpu(context.renderer)
    {
        return false;
    }

    let mut write = target.sync(context.renderer).borrow_mut(context.gc());
    let read = source.read_area(PixelRegion::for_whole_size(source.width(), source.height()), context.renderer);
    let Ok(pixels) = read.pixels_or_fill() else { return false };
    let mut pixels = Color::slice_as_raw(pixels);
    let mut recolored = vec![];
    if recolor {
        recolored.extend_from_slice(pixels);
        let width = read.width() as usize;
        recolor_pixels(&mut recolored[rows.start * width..rows.end * width], &transform.color_transform);
        pixels = &recolored;
    }
    let picture = cpu_draw::Source {
        pixels,
        width: read.width() as usize,
        height: read.height() as usize,
    };
    let affine = affine(matrix);
    let (width, opaque) = (write.width() as usize, !write.transparency());
    let area = (
        region.x_min as usize,
        region.y_min as usize,
        region.x_max as usize,
        region.y_max as usize,
    );
    let dest = Color::slice_as_raw_mut(write.raw_pixels_mut());
    if !cpu_draw::draw(dest, width, area, &picture, affine, smoothing, opaque) {
        return false;
    }
    write.add_cpu_draw();
    write.set_cpu_dirty(context.gc(), region);
    true
}

/// RuffleVita: draws the source of a noted copy.
pub(super) fn place_on_cpu(target: &mut BitmapRawData<'_>, copy: &NotedCopy, placed: &Placed) {
    let mut pixels = Color::slice_as_raw(&copy.pixels);
    let mut recolored;
    if placed.color != ColorTransform::default() {
        recolored = pixels.to_vec();
        recolor_pixels(&mut recolored, &placed.color);
        pixels = &recolored;
    }
    let width = copy.width as usize;
    let picture = cpu_draw::Source { pixels, width, height: pixels.len() / width };
    let area = (copy.to.x_min as usize, copy.to.y_min as usize, copy.to.x_max as usize, copy.to.y_max as usize);
    let (width, opaque) = (target.width() as usize, !target.transparency());
    let dest = Color::slice_as_raw_mut(target.raw_pixels_mut());
    cpu_draw::draw(dest, width, area, &picture, affine(&placed.matrix), placed.smooth, opaque);
}

fn affine(matrix: &Matrix) -> cpu_draw::Affine {
    cpu_draw::Affine {
        a: matrix.a.into(),
        b: matrix.b.into(),
        c: matrix.c.into(),
        d: matrix.d.into(),
        tx: matrix.tx.to_pixels(),
        ty: matrix.ty.to_pixels(),
    }
}

/// RuffleVita: `draw` of an unscaled bitmap with a blend mode.
fn blend_bitmap_on_cpu<'gc>(
    context: &mut UpdateContext<'gc>,
    target: BitmapData<'gc>,
    source: BitmapData<'gc>,
    source_region: PixelRegion,
    dest_region: PixelRegion,
    blend: RowBlend,
) {
    let mut write = target.sync(context.renderer).borrow_mut(context.gc());
    let read = source.read_area(source_region, context.renderer);
    let (from_width, to_width) = (read.width() as usize, write.width() as usize);
    let (width, opaque) = (dest_region.width() as usize, !write.transparency());
    let from = Color::slice_as_raw(read.raw_pixels());
    let to = Color::slice_as_raw_mut(write.raw_pixels_mut());
    for y in 0..dest_region.height() as usize {
        let s = (source_region.y_min as usize + y) * from_width + source_region.x_min as usize;
        let d = (dest_region.y_min as usize + y) * to_width + dest_region.x_min as usize;
        cpu_draw::blend_row(&mut to[d..d + width], &from[s..s + width], blend, opaque);
    }
    write.add_cpu_draw();
    write.set_cpu_dirty(context.gc(), dest_region);
}

/// RuffleVita: a part of a drawing that the CPU can do.
enum CpuStep {
    Shapes(CpuTriangles),
    /// Drawn on their own first. Without a mode: a layer.
    Blend(Vec<CpuStep>, Option<RowBlend>),
}

impl CpuStep {
    /// `false` if `commands` have anything else than shapes in them.
    fn collect(renderer: &dyn RenderBackend, commands: &[Command], steps: &mut Vec<CpuStep>) -> bool {
        for command in commands {
            match command {
                Command::RenderShape { shape, transform } => {
                    if !matches!(steps.last(), Some(CpuStep::Shapes(_))) {
                        steps.push(CpuStep::Shapes(CpuTriangles::default()));
                    }
                    let Some(CpuStep::Shapes(triangles)) = steps.last_mut() else { return false };
                    if !renderer.rv_cpu_triangles(shape, transform, triangles) {
                        return false;
                    }
                }
                Command::Blend(commands, RenderBlendMode::Builtin(mode)) => {
                    let mut inner = vec![];
                    if !Self::collect(renderer, &commands.commands, &mut inner) {
                        return false;
                    }
                    steps.push(CpuStep::Blend(inner, RowBlend::new(*mode)));
                }
                _ => return false,
            }
        }
        true
    }

    fn move_by(&mut self, dx: f32, dy: f32) {
        match self {
            CpuStep::Shapes(shapes) => {
                for [x, y] in shapes.triangles.iter_mut().flat_map(|t| &mut t.corners) {
                    *x += dx;
                    *y += dy;
                }
                for gradient in &mut shapes.gradients {
                    for m in gradient.matrix.as_chunks_mut::<3>().0 {
                        m[2] -= m[0] * dx + m[1] * dy;
                    }
                }
            }
            CpuStep::Blend(steps, _) => steps.iter_mut().for_each(|s| s.move_by(dx, dy)),
        }
    }

    /// `area` is `[x0, y0, x1, y1]`.
    fn draw(self, dest: &mut [u32], width: usize, area: [usize; 4], smooth: bool, opaque: bool) {
        match self {
            CpuStep::Shapes(mut shapes) => {
                if smooth {
                    cpu_draw::fill_triangles_smooth(dest, width, area.into(), &mut shapes, opaque);
                } else {
                    cpu_draw::fill_triangles(dest, width, area.into(), &shapes, opaque);
                }
            }
            CpuStep::Blend(steps, blend) => {
                let [x0, y0, x1, y1] = area;
                let (w, h) = (x1 - x0, y1 - y0);
                if w == 0 {
                    return;
                }
                let mut layer = vec![0u32; w * h];
                for mut step in steps {
                    step.move_by(-(x0 as f32), -(y0 as f32));
                    step.draw(&mut layer, w, [0, 0, w, h], smooth, false);
                }
                for (y, row) in layer.chunks_exact(w).enumerate() {
                    let to = &mut dest[(y0 + y) * width + x0..][..w];
                    match blend {
                        Some(blend) => cpu_draw::blend_row(to, row, blend, opaque),
                        None => cpu_draw::over_row(to, row, opaque),
                    }
                }
            }
        }
    }
}

/// RuffleVita: runs `commands` on the CPU if they are only shapes with colours
/// and gradients, blended in any way. A game that changes the bitmap on the CPU as well, or prepares its
/// sprites like this, has it sent to the GPU and read back otherwise. `false` (with nothing done) for others.
fn draw_shapes_on_cpu<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    commands: &CommandList,
    region: PixelRegion,
    blend: Option<RowBlend>,
    smooth: bool,
) -> bool {
    /// As in `draw_bitmap_on_cpu`; filling is faster than a transformed bitmap.
    const MAX_PIXELS: u32 = 120_000;
    const MAX_SMOOTH_PIXELS: u32 = 40_000;

    if region.width() * region.height() > MAX_PIXELS {
        return false;
    }
    let mut commands = commands.commands.as_slice();
    let mut area = [region.x_min, region.y_min, region.x_max, region.y_max].map(|v| v as usize);
    // Rectangles as masks around everything: `clipRect`, and that of a text field.
    while let [
        Command::PushMask,
        Command::DrawRect { matrix: m, .. },
        Command::ActivateMask,
        inner @ ..,
        Command::DeactivateMask,
        Command::DrawRect { .. },
        Command::PopMask,
    ] = commands
    {
        // (Two masks side by side leave their commands in the middle, which
        // aren't shapes.)
        if m.b != 0.0 || m.c != 0.0 {
            return false;
        }
        commands = inner;
        // The pixels whose middle is inside.
        let first = |v: f64| (v - 0.5).ceil().max(0.0) as usize;
        let ends = |from: f64, size: f32| (first(from.min(from + f64::from(size))), first(from.max(from + f64::from(size))));
        let (x, y) = (ends(m.tx.to_pixels(), m.a), ends(m.ty.to_pixels(), m.d));
        area[2] = area[2].min(x.1);
        area[3] = area[3].min(y.1);
        area[0] = area[0].max(x.0).min(area[2]);
        area[1] = area[1].max(y.0).min(area[3]);
    }
    let mut steps = vec![];
    if !CpuStep::collect(renderer, commands, &mut steps) {
        return false;
    }
    if blend.is_some() {
        steps = vec![CpuStep::Blend(steps, blend)];
    }
    if !target.ready_for_cpu(renderer) {
        return false;
    }
    // A bitmap that is painted once is worth soft edges.
    let smooth = smooth
        && (!target.has_texture() || target.in_burst())
        && region.width() * region.height() <= MAX_SMOOTH_PIXELS;

    let mut write = target.sync(renderer).borrow_mut(mc);
    let (width, opaque) = (write.width() as usize, !write.transparency());
    let dest = Color::slice_as_raw_mut(write.raw_pixels_mut());
    for step in steps {
        step.draw(dest, width, area, smooth, opaque);
    }
    write.add_cpu_draw();
    write.set_cpu_dirty(mc, region);
    true
}

#[expect(clippy::too_many_arguments)]
pub fn draw<'gc>(
    context: &mut UpdateContext<'gc>,
    target: BitmapData<'gc>,
    mut source: IBitmapDrawable<'gc>,
    transform: Transform,
    smoothing: bool,
    blend_mode: BlendMode,
    clip_rect: Option<Rectangle<Twips>>,
    quality: StageQuality,
) -> Result<(), BitmapDataDrawError> {
    // Calculate the maximum potential area that this draw call will affect
    let mut bounds = transform.matrix * source.bounds();
    if let IBitmapDrawable::DisplayObject(object) = &source {
        // RuffleVita: filters reach further.
        if context.renderer.rv_filter_limit().is_some() {
            let filtered = object.render_bounds_with_transform(&transform.matrix, true, &Matrix::IDENTITY);
            bounds = bounds.union(&filtered);
        }
    }
    let mut dirty_region = PixelRegion::from(bounds);
    dirty_region.clamp(target.width(), target.height());
    if dirty_region.width() == 0 || dirty_region.height() == 0 {
        return Ok(());
    }

    // This can be a simple and efficient blit as long as:
    // - We are using a bitmapdata as a source
    // - We aren't using impactful blend modes
    // - We don't have a scale component of the transform matrix
    // RuffleVita: or a `Bitmap`, or a sprite with nothing else.
    let bitmap = match &source {
        // This seems to do nothing in Flash, regardless of the pixel contents
        // of the source BitmapData. Note - this is different from drawing a 'Bitmap'
        // with the same underlying 'BitmapData'
        IBitmapDrawable::BitmapData(_) if blend_mode == BlendMode::Alpha || blend_mode == BlendMode::Erase => {
            return Ok(());
        }
        IBitmapDrawable::BitmapData(source) => Some((*source, transform.clone(), smoothing)),
        IBitmapDrawable::DisplayObject(object) => {
            crate::display_object::only_bitmap(*object, &transform).filter(|(source, transform, _)| {
                // Copying rounds positions down, which isn't right for these.
                let m = &transform.matrix;
                let whole = |v: Twips| v.get() % Twips::TWIPS_PER_PIXEL == 0;
                !source.disposed() && (m.a != 1.0 || m.d != 1.0 || (whole(m.tx) && whole(m.ty)))
            })
        }
    };
    if let Some((source, transform, smoothing)) = &bitmap {
        if dirty_region.width() * dirty_region.height() <= 40_000
            && !source.ptr_eq(target)
            && (!target.has_texture() || target.in_burst())
            && target.can_read(PixelRegion::for_whole_size(target.width(), target.height()))
        {
            source.cut_piece(context.gc(), context.renderer);
        }
        let blend_on_cpu =
            RowBlend::new(blend_mode).filter(|_| transform.color_transform == ColorTransform::default());
        if (blend_mode == BlendMode::Normal || blend_mode == BlendMode::Layer || blend_on_cpu.is_some())
            && transform.matrix.a == 1.0
            && transform.matrix.b == 0.0
            && transform.matrix.c == 0.0
            && transform.matrix.d == 1.0
        {
            let mut source_region = PixelRegion::for_whole_size(source.width(), source.height());
            let mut dest_region = PixelRegion::for_whole_size(target.width(), target.height());
            let tx = transform.matrix.tx.to_pixels().floor() as i32;
            let ty = transform.matrix.ty.to_pixels().floor() as i32;

            let (cx, cy, cw, ch) = if let Some(clip_rect) = &clip_rect {
                (
                    clip_rect.x_min.to_pixels().floor() as i32,
                    clip_rect.y_min.to_pixels().floor() as i32,
                    clip_rect.width().to_pixels().ceil() as i32,
                    clip_rect.height().to_pixels().ceil() as i32,
                )
            } else {
                (0, 0, target.width() as i32, target.height() as i32)
            };

            dest_region.clamp_with_intersection(
                (cx, cy),
                (cx - tx, cy - ty),
                (cw, ch),
                &mut source_region,
            );

            let source_is_cpu = source.can_read(source_region);
            let dest_is_cpu =
                target.can_read(PixelRegion::for_whole_size(target.width(), target.height()));

            // Now that we know which area of pixels is going to change...
            // If that area exists on the CPU, perform the equivalent operation locally to avoid potential future readbacks
            // Otherwise, continue as normal and do a full GPU draw
            // (blend_and_transform and copy_on_cpu are 100% identical to a GPU draw under the conditions checked above)
            if let Some(blend) = blend_on_cpu {
                if source_is_cpu && !target.ptr_eq(*source) && target.ready_for_cpu(context.renderer) {
                    blend_bitmap_on_cpu(context, target, *source, source_region, dest_region, blend);
                    return Ok(());
                }
            } else if source_is_cpu && dest_is_cpu {
                if transform.color_transform != ColorTransform::default() {
                    blend_and_transform(
                        context,
                        *source,
                        target,
                        source_region,
                        dest_region,
                        &transform.color_transform,
                    );
                } else {
                    copy_on_cpu(
                        context.gc(),
                        context.renderer,
                        *source,
                        target,
                        source_region,
                        dest_region,
                        source.transparency(), // If transparent source, blend the pixels. Otherwise they'll be 0xFF alpha and nothing to blend.
                    );
                }
                return Ok(());
            }
        }

        if blend_mode == BlendMode::Normal && clip_rect.is_none() && !source.ptr_eq(target) && !source.disposed() {
            let placed = Placed { matrix: transform.matrix, color: transform.color_transform, smooth: *smoothing };
            let whole = PixelRegion::for_whole_size(source.width(), source.height());
            if target.note_copy(context.gc(), context.renderer, *source, whole, dirty_region, true, Some(placed)) {
                return Ok(());
            }
        }

        if blend_mode == BlendMode::Normal
            && clip_rect.is_none()
            && draw_bitmap_on_cpu(context, target, *source, transform, dirty_region, *smoothing)
        {
            return Ok(());
        }
    }

    let mut transform_stack = ruffle_render::transform::TransformStack::new();
    transform_stack.push(&transform);

    let mut cache_draws = vec![];
    let mut render_context = RenderContext {
        renderer: context.renderer,
        commands: CommandList::new(),
        cache_draws: &mut cache_draws,
        gc_context: context.gc_context,
        library: context.library,
        transform_stack: &mut transform_stack,
        is_offscreen: true,
        use_bitmap_cache: false,
        stage: context.stage,
    };

    // Make the screen opacity match the opacity of this bitmap

    let clip_mat = clip_rect.map(|clip_rect| {
        // Note - we do *not* apply the matrix to the clip rect,
        // to match Flash's behavior.
        let clip_mat = Matrix {
            a: (clip_rect.x_max - clip_rect.x_min).to_pixels() as f32,
            b: 0.0,
            c: 0.0,
            d: (clip_rect.y_max - clip_rect.y_min).to_pixels() as f32,
            tx: clip_rect.x_min,
            ty: clip_rect.y_min,
        };

        render_context.commands.push_mask();
        // The color doesn't matter, as this is a mask.
        render_context
            .commands
            .draw_rect(swf::Color::BLACK, clip_mat);
        render_context.commands.activate_mask();

        clip_mat
    });

    match &mut source {
        IBitmapDrawable::BitmapData(data) => {
            data.render(smoothing, &mut render_context, PixelSnapping::Never);
        }
        IBitmapDrawable::DisplayObject(object) => {
            let options = RenderOptions {
                apply_transform: false,
                ..Default::default()
            };
            object.render_with_options(&mut render_context, options);
        }
    }

    if let Some(clip_mat) = clip_mat {
        // Draw the rectangle again after deactivating the mask,
        // to reset the stencil buffer.
        render_context.commands.deactivate_mask();
        render_context
            .commands
            .draw_rect(swf::Color::BLACK, clip_mat);
        render_context.commands.pop_mask();
    }

    let row_blend = RowBlend::new(blend_mode);
    if (blend_mode == BlendMode::Normal || row_blend.is_some())
        && render_context.cache_draws.is_empty()
        && draw_shapes_on_cpu(render_context.gc_context, render_context.renderer, target, &render_context.commands, dirty_region, row_blend, quality != StageQuality::Low)
    {
        return Ok(());
    }

    target.take_back_texture(render_context.gc());
    let handle = target.bitmap_handle(render_context.gc(), render_context.renderer);

    let commands = if blend_mode == BlendMode::Normal {
        render_context.commands
    } else {
        let mut commands = CommandList::new();
        commands.blend(
            render_context.commands,
            RenderBlendMode::Builtin(blend_mode),
        );
        commands
    };

    let (target, include_dirty_area) = target.overwrite_cpu_pixels_from_gpu(context.gc());
    let mut write = target.borrow_mut(context.gc());
    // If we have another dirty area to preserve, expand this to include it
    let drawn_region = dirty_region;
    if let Some(old) = include_dirty_area {
        dirty_region.union(old);
    }

    // RuffleVita: the pictures of filtered objects, drawn below.
    if !cache_draws.is_empty() {
        context.renderer.rv_render_cache_entries(cache_draws);
    }
    let image = context
        .renderer
        .rv_render_offscreen(handle, commands, quality, drawn_region, dirty_region);

    match image {
        Some(sync_handle) => {
            write.set_gpu_dirty(context.gc(), sync_handle, dirty_region);
            Ok(())
        }
        None => Err(BitmapDataDrawError::Unimplemented),
    }
}

pub fn get_vector<'gc>(
    target: BitmapData,
    renderer: &mut dyn RenderBackend,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Vec<Avm2Value<'gc>> {
    let mut region = PixelRegion::for_region_i32(x, y, width, height);
    region.clamp(target.width(), target.height());

    let mut result = Vec::with_capacity((region.width() * region.height()) as usize);

    let read = target.read_area(region, renderer);

    for y in region.y_min..region.y_max {
        for x in region.x_min..region.x_max {
            let color = read.get_pixel32_raw(x, y);
            let color = u32::from(color.to_un_multiplied_alpha());
            result.push(color.into());
        }
    }

    result
}

pub fn set_vector<'gc>(
    activation: &mut Activation<'_, 'gc>,
    target: BitmapData<'gc>,
    x_min: u32,
    y_min: u32,
    x_max: u32,
    y_max: u32,
    vector: &VectorStorage<'gc>,
) -> Result<(), Error<'gc>> {
    // If the vector doesn't contain enough data, no change happens and error immediately.
    let width = (x_max - x_min) as usize;
    let height = (y_max - y_min) as usize;
    if vector.length() < width * height {
        return Err(make_error_2006(activation));
    }

    let region = PixelRegion::for_region(x_min, y_min, width as u32, height as u32);

    let bitmap_data = target.sync(activation.context.renderer);
    let mut bitmap_data = bitmap_data.borrow_mut(activation.gc());
    let transparency = bitmap_data.transparency();
    let mut iter = vector.iter();
    bitmap_data.set_cpu_dirty(activation.gc(), region);
    for y in region.y_min..region.y_max {
        for x in region.x_min..region.x_max {
            let color = iter
                .next()
                .expect("BitmapData.setVector: Expected element")
                .as_u32();

            bitmap_data.set_pixel32_raw(
                x,
                y,
                Color::from(color).to_premultiplied_alpha(transparency),
            );
        }
    }
    Ok(())
}

pub fn get_pixels_as_byte_array<'gc>(
    activation: &mut Activation<'_, 'gc>,
    target: BitmapData,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    result: &mut ByteArrayStorage,
) -> Result<(), Error<'gc>> {
    let mut region = PixelRegion::for_region_i32(x, y, width, height);
    region.clamp(target.width(), target.height());

    let read = target.read_area(region, activation.context.renderer);
    for y in region.y_min..region.y_max {
        for x in region.x_min..region.x_max {
            let color = read.get_pixel32_raw(x, y);
            result
                .write_unsigned_int(color.to_un_multiplied_alpha().into())
                .map_err(|e| e.to_avm(activation))?;
        }
    }

    Ok(())
}

#[expect(clippy::too_many_arguments)]
pub fn set_pixels_from_byte_array<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    bytearray: &mut ByteArrayStorage,
) -> Result<(), ByteArrayError> {
    let mut region = PixelRegion::for_region_i32(x, y, width, height);
    region.clamp(target.width(), target.height());
    let transparency = target.transparency();

    let target = if region.width() == target.width() && region.height() == target.height() {
        // If we're filling the whole region, we can discard the gpu data
        target.overwrite_cpu_pixels_from_gpu(mc).0
    } else {
        // If we're filling a partial region, finish any gpu->cpu sync
        target.sync(renderer)
    };
    let mut write = target.borrow_mut(mc);

    if region.width() > 0 && region.height() > 0 {
        for y in region.y_min..region.y_max {
            for x in region.x_min..region.x_max {
                // Copy data from bytearray until EOFError or finished
                let color = bytearray.read_unsigned_int()?;
                write.set_pixel32_raw(
                    x,
                    y,
                    Color::from(color).to_premultiplied_alpha(transparency),
                );
            }
        }

        write.set_cpu_dirty(mc, region)
    }

    Ok(())
}

#[expect(clippy::too_many_arguments)]
pub fn pixel_dissolve<'gc>(
    mc: &Mutation<'gc>,
    renderer: &mut dyn RenderBackend,
    target: BitmapData<'gc>,
    source_bitmap: BitmapData<'gc>,
    src_rect: (i32, i32, i32, i32),
    dest_point: (i32, i32),
    random_seed: i32,
    num_pixels: i32,
    fill_color: u32,
) -> i32 {
    /// Returns at least 2. Always returns an even number.
    fn get_feistel_block_size(sequence_length: u32) -> u32 {
        let sequence_length = sequence_length.max(2);

        // For the given sequence length, figure out the number of bits required to
        // represent all indices for the sequence. After that, round up to
        // the nearest even number of bits.
        // For instance, for a sequence of length 9, 4 bits are required,
        // and 4 is even, so the result is 4.
        // For a sequence of length 8, 3 bits are required, but 3 is not
        // even, so round up to 4.

        let mut bit_number: u32 = 0;
        let mut num = sequence_length - 1;

        while num > 0 {
            num /= 2;
            bit_number += 1;
        }

        bit_number + (bit_number % 2)
    }

    /// Meant to be a bijective function that takes a raw index and gives the corresponding
    /// Feistel index.
    ///
    /// # Arguments
    ///
    /// * `raw_permutation_index` - Must obey '0 <= permutation_raw_index < permutation_length`.
    /// * `feistel_block_size` - See `get_feistel_block_size()`.
    fn pixel_dissolve_raw_to_feistel_index(
        raw_permutation_index: u32,
        feistel_block_size: u32,
    ) -> u32 {
        // Discussion on Feistel networks:
        // https://github.com/ruffle-rs/ruffle/issues/10962

        // For the simple balanced variant of a Feistel network, an even number of
        // bits for the block size is required (unbalanced Feistel networks
        // also exists, but are presumably more complex).

        // Applying a single round of Feistel.

        let feistel_halfpiece_size = feistel_block_size / 2;

        let halfpiece1 = raw_permutation_index >> feistel_halfpiece_size;
        let halfpiece2 = raw_permutation_index & ((1 << feistel_halfpiece_size) - 1);

        // Apply some function to make the output appear more random.
        // TODO: It would be good to test and improve this heuristic function for creating
        //   random-looking output. One possibility is some decent but fast PRNG. The function can
        //   also take `feistel_block_size` as an argument.
        // This specific function was gotten by trial-and-error on what might make the output look
        // random.
        fn f(num: u32) -> u32 {
            num * num + 1
        }
        let result_before_xor = (f(halfpiece2)) % (1 << feistel_halfpiece_size);

        let new_halfpiece1 = halfpiece2;
        let new_halfpiece2 = halfpiece1 ^ result_before_xor;

        (new_halfpiece2 << feistel_halfpiece_size) | new_halfpiece1
    }

    fn write_pixel(
        write: &mut RefMut<'_, BitmapRawData>,
        different_source_than_target: &Option<Ref<'_, BitmapRawData>>,
        fill_color: u32,
        transparency: bool,
        base_point: (u32, u32),
        read_offset: (u32, u32),
        write_offset: (u32, u32),
    ) {
        let read_point = (read_offset.0 + base_point.0, read_offset.1 + base_point.1);
        let write_point = (write_offset.0 + base_point.0, write_offset.1 + base_point.1);

        match different_source_than_target {
            None => {
                write.set_pixel32_raw(
                    write_point.0,
                    write_point.1,
                    Color::from(fill_color).to_premultiplied_alpha(transparency),
                );
            }
            Some(different_source) => {
                write.set_pixel32_raw(
                    write_point.0,
                    write_point.1,
                    different_source.get_pixel32_raw(read_point.0, read_point.1),
                );
            }
        }
    }

    // Apparently,
    // "numPixels:int (default = 0) — The default is 1/30 of the source area (width x height). "
    // is wrong.

    // Extract points and areas.

    let (src_min_x, src_min_y, src_width, src_height) = src_rect;

    let src_width = src_width.max(0);
    let src_height = src_height.max(0);

    if src_width == 0 || src_height == 0 {
        return 0;
    }

    let (dest_min_x, dest_min_y) = dest_point;

    let transparency = target.transparency();

    let mut source_region =
        PixelRegion::for_whole_size(source_bitmap.width(), source_bitmap.height());
    let mut dest_region = PixelRegion::for_whole_size(target.width(), target.height());
    dest_region.clamp_with_intersection(
        (dest_min_x, dest_min_y),
        (src_min_x, src_min_y),
        (src_width, src_height),
        &mut source_region,
    );

    if dest_region.width() == 0 || dest_region.height() == 0 {
        return 0;
    }

    let write_offset = (dest_region.x_min, dest_region.y_min);
    let read_offset = (source_region.x_min, source_region.y_min);

    let different_source_than_target = if source_bitmap.ptr_eq(target) {
        None
    } else {
        Some(source_bitmap.read_area(source_region, renderer))
    };

    let final_pixel_sequence_length = dest_region.width() * dest_region.height();

    let num_pixels = num_pixels.min(final_pixel_sequence_length as i32);

    let target = target.sync(renderer);
    let mut write = target.borrow_mut(mc);

    // For compliance with the official Flash Player, we always write the pixel at (0, 0).
    write_pixel(
        &mut write,
        &different_source_than_target,
        fill_color,
        transparency,
        (0, 0),
        read_offset,
        write_offset,
    );

    let feistel_block_size: u32 = get_feistel_block_size(final_pixel_sequence_length);
    let permutation_length = 1 << feistel_block_size;
    // Raw permutation index.
    let mut raw_perm_index = (random_seed % (permutation_length as i32)) as u32;

    for _ in 0..num_pixels {
        // Feistel permutation index.
        let mut feistel_perm_index = 0;

        // Safety mechanism, in case there is a bug in the implementation.
        let mut loop_counter = 0;

        // Find a valid index to write to.
        // Since the pixel at (0, 0) is always written, we always skip `feistel_perm_index == 0`.
        while (feistel_perm_index == 0 || feistel_perm_index >= final_pixel_sequence_length)
            && final_pixel_sequence_length != 1
        {
            raw_perm_index = (raw_perm_index + 1) % permutation_length;

            feistel_perm_index =
                pixel_dissolve_raw_to_feistel_index(raw_perm_index, feistel_block_size);

            loop_counter += 1;

            if loop_counter > permutation_length + 2 {
                // Should never occur, but inserted as a safety mechanism, and the worst possible
                // issue from this is lack of writing all pixels as well as potentially
                // poorer performance.
                break;
            }
        }

        let base_point = (
            feistel_perm_index % dest_region.width(),
            feistel_perm_index / dest_region.width(),
        );

        write_pixel(
            &mut write,
            &different_source_than_target,
            fill_color,
            transparency,
            base_point,
            read_offset,
            write_offset,
        );
    }

    write.set_cpu_dirty(mc, dest_region);

    raw_perm_index as i32
}
