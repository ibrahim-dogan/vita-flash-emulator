//! RuffleVita: lets a GPU read-back land straight in a `BitmapData`'s pixel
//! buffer. Ruffle's renderer API hands the pixels over in a buffer of its
//! own, which the core then copies: for a 27 MB bitmap that meant 55 MB at
//! once, too much for the Vita. The core offers its buffer here around
//! `resolve_sync_handle`, and a renderer that knows about it fills it and
//! passes an empty slice on instead.

use std::cell::Cell;

thread_local! {
    static DESTINATION: Cell<Option<(*mut u8, usize)>> = const { Cell::new(None) };
    static FILLED: Cell<bool> = const { Cell::new(false) };
}

/// Runs `f` with `len` bytes at `dest` on offer, and says whether the
/// renderer filled them.
///
/// # Safety
/// The bytes must stay valid, and nothing else may touch them, until `f`
/// returns, unless the renderer didn't take them (then `f` may).
pub unsafe fn offer<R>(dest: *mut u8, len: usize, f: impl FnOnce() -> R) -> (R, bool) {
    DESTINATION.with(|d| d.set(Some((dest, len))));
    FILLED.with(|f| f.set(false));
    let result = f();
    DESTINATION.with(|d| d.set(None));
    (result, FILLED.with(Cell::take))
}

/// For the renderer: fills the offered buffer if there is one of exactly
/// `len` bytes. Returns whether it did.
pub fn fill(len: usize, write: impl FnOnce(&mut [u8])) -> bool {
    let Some((ptr, offered)) = DESTINATION.with(Cell::take) else {
        return false;
    };
    if offered != len {
        return false;
    }
    // SAFETY: `offer`'s caller keeps these bytes valid and untouched while
    // the pointer is stored, and `take` above means it's handed out once.
    let dest = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
    write(dest);
    FILLED.with(|f| f.set(true));
    true
}
