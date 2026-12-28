use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::sync::{Arc, Weak};

use crate::backend::audio::SoundHandle;
use crate::binary_data::BinaryData;
use crate::bitmap::bitmap_data::BitmapData;
use crate::display_object::{
    Avm1Button, Avm2Button, BitmapClass, EditText, Graphic, MorphShape, MovieClip, Text, Video,
};
use crate::font::Font;
use crate::tag_utils::SwfSlice;
use gc_arena::barrier::unlock;
use gc_arena::lock::Lock;
use gc_arena::{Collect, Gc, Mutation};
use ruffle_render::backend::RenderBackend;
use ruffle_render::bitmap::{Bitmap as RenderBitmap, BitmapFormat, BitmapHandle, BitmapSize};
use ruffle_render::error::Error as RenderError;
use swf::DefineBitsLossless;

#[derive(Copy, Clone, Collect, Debug)]
#[collect(no_drop)]
pub enum Character<'gc> {
    EditText(EditText<'gc>),
    Graphic(Graphic<'gc>),
    MovieClip(MovieClip<'gc>),
    Bitmap(Gc<'gc, BitmapCharacter<'gc>>),
    Avm1Button(Avm1Button<'gc>),
    Avm2Button(Avm2Button<'gc>),
    Font(Font<'gc>),
    MorphShape(MorphShape<'gc>),
    Text(Text<'gc>),
    Sound(#[collect(require_static)] SoundHandle),
    Video(Video<'gc>),
    BinaryData(Gc<'gc, BinaryData>),
}

#[derive(Collect, Debug)]
#[collect(no_drop)]
pub struct BitmapCharacter<'gc> {
    #[collect(require_static)]
    compressed: CompressedBitmap,
    /// A lazily constructed GPU handle, used when performing fills with this bitmap
    #[collect(require_static)]
    handle: OnceCell<BitmapHandle>,
    /// RuffleVita: the decoded pixels, while some BitmapData made from this
    /// symbol still shares them (see `BitmapRawData::shared`).
    #[collect(require_static)]
    shared_pixels: RefCell<Option<Weak<[crate::bitmap::bitmap_data::Color]>>>,
    /// RuffleVita: whether the image format has an alpha channel; set by
    /// `shared_pixels`.
    #[collect(require_static)]
    has_alpha: Cell<bool>,
    /// The bitmap class set by `SymbolClass` - this is used when we instantaite
    /// a `Bitmap` displayobject.
    avm2_class: Lock<BitmapClass<'gc>>,
}

impl<'gc> BitmapCharacter<'gc> {
    pub fn new(compressed: CompressedBitmap) -> Self {
        Self {
            compressed,
            handle: OnceCell::default(),
            shared_pixels: RefCell::new(None),
            has_alpha: Cell::new(true),
            avm2_class: Lock::new(BitmapClass::NoSubclass),
        }
    }

    pub fn compressed(&self) -> &CompressedBitmap {
        &self.compressed
    }

    /// RuffleVita: the decoded pixels for a new BitmapData, decoded once and
    /// shared by every BitmapData made from this symbol until it writes to them.
    pub fn shared_pixels(&self) -> Result<Arc<[crate::bitmap::bitmap_data::Color]>, RenderError> {
        if let Some(pixels) = self.shared_pixels.borrow().as_ref().and_then(Weak::upgrade) {
            return Ok(pixels);
        }
        let bitmap = self.compressed.decode()?;
        let pixels: Arc<[_]> = bitmap.as_colors().map(crate::bitmap::bitmap_data::Color::from).collect();
        self.has_alpha.set(bitmap.format() != BitmapFormat::Rgb);
        *self.shared_pixels.borrow_mut() = Some(Arc::downgrade(&pixels));
        Ok(pixels)
    }

    /// RuffleVita: a BitmapData for a new instance of this symbol, sharing its
    /// pixels (see `shared_pixels`). `transparency` is taken from the image's
    /// format unless given. An image that can't be decoded (or doesn't fit in
    /// memory) comes out transparent.
    pub fn new_bitmap_data(
        &self,
        mc: &Mutation<'gc>,
        transparency: Option<bool>,
    ) -> BitmapData<'gc> {
        let size = self.compressed.size();
        let (width, height) = (u32::from(size.width), u32::from(size.height));
        match self.shared_pixels() {
            Ok(pixels) if pixels.len() == width as usize * height as usize => {
                let transparency = transparency.unwrap_or_else(|| self.has_alpha.get());
                BitmapData::new_with_shared_pixels(mc, width, height, transparency, pixels)
            }
            Ok(_) => {
                tracing::error!("Decoded bitmap doesn't match its size {width}x{height}");
                BitmapData::new(mc, width, height, true, 0)
            }
            Err(e) => {
                tracing::error!("Failed to decode bitmap ({width}x{height}): {e:?}");
                BitmapData::new(mc, width, height, true, 0)
            }
        }
    }

    pub fn avm2_class(&self) -> BitmapClass<'gc> {
        self.avm2_class.get()
    }

    pub fn set_avm2_class(this: Gc<'gc, Self>, bitmap_class: BitmapClass<'gc>, mc: &Mutation<'gc>) {
        unlock!(Gc::write(mc, this), Self, avm2_class).set(bitmap_class);
    }

    pub fn bitmap_handle(
        &self,
        backend: &mut dyn RenderBackend,
    ) -> Result<BitmapHandle, RenderError> {
        // FIXME - use `OnceCell::get_or_try_init` when stabilized.
        if let Some(handle) = self.handle.get() {
            return Ok(handle.clone());
        }
        let decoded = self.compressed.decode()?;
        let new_handle = backend.register_bitmap(decoded)?;
        // FIXME - do we ever want to release this handle, to avoid taking up GPU memory?
        self.handle.set(new_handle.clone()).unwrap();
        Ok(new_handle)
    }
}

/// Holds a bitmap from an SWF tag, plus the decoded width/height.
/// We avoid decompressing the image until it's actually needed - some pathological SWFS
/// like 'House' have thousands of highly-compressed (mostly empty) bitmaps, which can
/// take over 10GB of ram if we decompress them all during preloading.
#[derive(Clone, Debug)]
pub enum CompressedBitmap {
    Jpeg {
        data: BitmapBytes,
        /// RuffleVita: the movie's JPEGTables, for a DefineBits tag. They go in
        /// front of `data` when decoding, instead of into a copy per image.
        tables: Option<Arc<[u8]>>,
        alpha: Option<BitmapBytes>,
        width: u16,
        height: u16,
    },
    /// RuffleVita: `DefineBitsLossless`, with its data as `BitmapBytes`.
    Lossless {
        version: u8,
        id: swf::CharacterId,
        format: swf::BitmapFormat,
        width: u16,
        height: u16,
        data: BitmapBytes,
    },
}

/// RuffleVita: the compressed bytes of a bitmap tag. The movie stays in memory
/// as long as its library does, so a tag inside it is referenced, not copied.
#[derive(Clone, Debug)]
pub enum BitmapBytes {
    Owned(Vec<u8>),
    Movie(SwfSlice),
}

impl BitmapBytes {
    /// References `data` inside `swf`'s movie when it lies there, else copies it.
    pub fn from_movie(swf: &SwfSlice, data: &[u8]) -> Self {
        let slice = swf.to_unbounded_subslice(data);
        if !data.is_empty()
            && slice.len() == data.len()
            && slice.end <= slice.movie.data().len()
        {
            Self::Movie(slice)
        } else {
            Self::Owned(data.to_vec())
        }
    }
}

impl std::ops::Deref for BitmapBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Owned(data) => data,
            Self::Movie(slice) => slice.data(),
        }
    }
}

impl CompressedBitmap {
    pub fn size(&self) -> BitmapSize {
        match self {
            CompressedBitmap::Jpeg { width, height, .. } => BitmapSize {
                width: *width,
                height: *height,
            },
            CompressedBitmap::Lossless { width, height, .. } => BitmapSize {
                width: *width,
                height: *height,
            },
        }
    }
    pub fn decode(&self) -> Result<RenderBitmap<'static>, RenderError> {
        match self {
            CompressedBitmap::Jpeg {
                data,
                tables,
                alpha,
                width: _,
                height: _,
            } => {
                let data = ruffle_render::utils::glue_tables_to_jpeg(data, tables.as_deref());
                ruffle_render::utils::decode_define_bits_jpeg(&data, alpha.as_deref())
            }
            CompressedBitmap::Lossless {
                version,
                id,
                format,
                width,
                height,
                data,
            } => ruffle_render::utils::decode_define_bits_lossless(&DefineBitsLossless {
                version: *version,
                id: *id,
                format: *format,
                width: *width,
                height: *height,
                data: Cow::Borrowed(data),
            }),
        }
    }
}
