# Ruffle core, patched for the Vita

A copy of Ruffle's `ruffle_core`, `ruffle_common` and `ruffle_render` crates at commit
[`563854a8911e`](https://github.com/ruffle-rs/ruffle/tree/563854a8911eda672b1836fb374063162879035d),
the same commit every other Ruffle crate is pinned to in `../../Cargo.toml`.
`[patch]` in that file swaps these in for the git versions. Only the Cargo
manifests (git dependencies instead of workspace paths) and the files below
differ from upstream; every change is marked with a `RuffleVita:` comment.

Ruffle is licensed under MIT or Apache-2.0; see `LICENSE.md`.

## Changes

**Faster AVM1 (ActionScript 1/2).** Found profiling A Koopa's Revenge 2,
which went from about 3 to about 12 FPS on the Vita.

- `core/src/display_object/container.rs`: containers index their children by
  name once they have at least 16 and are searched repeatedly. AVM1 looks up
  a child by name on every property access that misses the object itself
  (`_x`, prototype methods, ...), and this was a linear scan.
- `core/src/display_object.rs`, `core/src/display_object/movie_clip.rs`,
  `core/src/avm1/object_reference.rs`, `core/src/avm1.rs`: each movie clip
  keeps the last `MovieClipReference` made to it and reuses it until any
  rename, reparent or level change, instead of building the clip's path
  string every time it is used as a value.
- `core/src/avm1/property_map.rs`, `core/common/src/avm_string/`: property
  names hash with a single multiply per character, and `AvmString`s memoize
  that hash, which was recomputed for every object on the prototype chain.

**Less memory for bitmaps.**

- `core/src/bitmap/bitmap_data.rs`: a `BitmapData`'s CPU pixel buffer is only
  allocated when ActionScript reads or writes pixels. Until then the bitmap is
  a single fill colour, and a transparent one starts as an empty GPU texture.
  Games that draw huge bitmaps on the GPU (Happy Wheels creates about 180 MB
  of them) no longer keep a second copy in RAM.
- `core/src/bitmap/bitmap_data.rs`, `core/common/src/rv_readback.rs`: a
  bitmap of 8 MB or more read back from the GPU lands straight in its pixel
  buffer, instead of in a second buffer that is then copied (27 MB less at
  once for Papa Louie 3's level).

**Faster `copyPixels`.**

- `core/src/bitmap/operations.rs`: `copy_on_cpu` copies whole rows (a
  `memcpy` without blending) instead of looking both bitmaps' buffers up per
  pixel, and `copy_pixels_with_alpha_source` works out its bounds once and
  takes un-premultiplication from a table of the same float sums. Papa
  Louie 3's level frame: 136 → 46 M instructions, pixels unchanged.

**Less memory for classes.**

- `core/src/avm2/vtable.rs`, `property_map.rs`, `property.rs`, `class.rs`:
  a vtable's name map (every inherited property, tens of KB for a
  `MovieClip` subclass) is shared with the superclass' vtable, or with the
  class definition's vtable, when it is the same map, instead of each class
  and each class object holding its own copy. Flipline's games have over
  2,000 symbol classes; Papa Louie 3 needs 58 MB less on the desktop.

**`drawTriangles` without Lyon, textured (from FlashNX, after
ruffle#24254).**

- `core/src/drawing.rs`, `core/src/avm2/globals/flash/display/graphics.rs`,
  `render/src/shape_utils.rs`, `render/src/tessellator.rs`: the triangles go
  to the renderer as triangles (`DrawPath::Triangles`) instead of as closed
  paths that Lyon cuts back into triangles, and `uvtData`, which upstream
  ignores, maps the bitmap. 3D Taxi Racing draws its road, car and sky right.
- `render/src/tessellator.rs`: a fill that is one convex polygon of 3 or 4
  corners is fanned without Lyon.

**Faster `BitmapData.colorTransform`.**

- `core/src/bitmap/operations.rs`: row by row, and a pixel equal to the one
  before it reuses its result.

**AS3 JIT, 32-bit ARM only (docs/JIT.md).**

- `core/src/avm2/jit.rs`, `core/src/avm2/jit/`: the compiler. `activation.rs`,
  `function.rs`, `method.rs`, `stack.rs`, `value.rs`, `object/script_object.rs`,
  `script.rs`, `aot.rs`, `aot/translate.rs`: what it needs from the interpreter.

**Small-object pool.**

- `core/src/rv_alloc.rs` (new), `core/src/lib.rs`: the Vita's global allocator.

**Memory (after FlashNX).**

- `core/src/character.rs`, `library.rs`, `display_object/movie_clip.rs`,
  `display_object/bitmap.rs`: bitmap tags reference the movie's bytes, and
  instances share the decoded pixels until written.
- `core/src/avm2/dynamic_map.rs`, `object/script_object.rs`,
  `property_map.rs`, `regexp.rs`: tables allocated on first use, one inline
  namespace per name, compiled patterns shared.

**ByteArray lengths on 32-bit.**

- `core/src/avm2/bytearray.rs`, `globals/flash/utils/byte_array.rs`: a write
  past 4 GB or past the free memory is an error the movie can catch. The check
  overflowed on 32-bit and the player panicked.

## Updating

Copy `core/`, `core/common/` and `render/` (`Cargo.toml` and `src/` only) from the new Ruffle commit, re-apply the
changes above (search upstream for the functions named here), point the
`rev` in `../../Cargo.toml`, `../../ruffle_render_glow/Cargo.toml` and these
manifests at the new commit, and restore the git dependencies in the
manifests.
