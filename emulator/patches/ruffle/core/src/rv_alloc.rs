//! RuffleVita: a pool for small allocations in front of the C library's.
//!
//! AS3 games make and drop thousands of small objects per frame, and newlib's
//! `malloc` takes a lock and searches its bins for each. Here the thread that
//! runs the game (see `adopt_current_thread`) keeps a list of free blocks per
//! size and needs no lock. Other threads use `malloc`; blocks of the pool that
//! they free are handed back through a list of their own.
//!
//! Pages stay with their size once they've been given out, until `trim` finds
//! the segment they're from empty.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering};

const MAX_SMALL: usize = 512;
const CLASSES: usize = MAX_SMALL / 8 + 1;
const PAGE: usize = 16 * 1024;
/// Words of a bitmap of all pages of the 32-bit address space.
const MAP: usize = usize::MAX / PAGE / 32 + 1;
/// How much is taken from `malloc` at once.
const SEGMENT: usize = 256 * 1024;
/// `trim` knows the first so many segments: all that fit in the Vita's heap.
const MAX_SEGMENTS: usize = 1024;
const SEGMENT_PAGES: usize = SEGMENT / PAGE;

/// A free block starts with the address of the next one.
struct Block {
    next: *mut Block,
}

struct Owned {
    free: [*mut Block; CLASSES],
    /// Unused pages of the newest segment.
    pages: *mut u8,
    pages_end: *mut u8,
    /// What `malloc` returned for each segment.
    segments: [usize; MAX_SEGMENTS],
    segment_count: usize,
}

pub struct Pool {
    /// The thread pointer of the thread that owns `owned`; 0: none yet.
    owner: AtomicUsize,
    owned: UnsafeCell<Owned>,
    /// Blocks freed by other threads. Their second word is their size class.
    returned: AtomicPtr<Block>,
    /// One bit for each `PAGE` of the address space: is it the pool's?
    map: [AtomicU32; MAP],
}

// SAFETY: only the owner thread uses `owned`.
unsafe impl Sync for Pool {}

#[inline(always)]
fn thread_pointer() -> usize {
    let tp: usize;
    // SAFETY: only reads the register that holds the thread's TLS address.
    unsafe { std::arch::asm!("mrc p15, 0, {}, c13, c0, 3", out(reg) tp, options(nomem, nostack, preserves_flags)) };
    tp
}

impl Pool {
    pub const fn new() -> Self {
        Self {
            owner: AtomicUsize::new(0),
            owned: UnsafeCell::new(Owned {
                free: [null_mut(); CLASSES],
                pages: null_mut(),
                pages_end: null_mut(),
                segments: [0; MAX_SEGMENTS],
                segment_count: 0,
            }),
            returned: AtomicPtr::new(null_mut()),
            map: [const { AtomicU32::new(0) }; MAP],
        }
    }

    /// Makes the pool the calling thread's. Only the first call counts.
    pub fn adopt_current_thread(&self) {
        let _ = self.owner.compare_exchange(0, thread_pointer(), Ordering::Relaxed, Ordering::Relaxed);
    }

    #[inline(always)]
    fn is_owner(&self) -> bool {
        self.owner.load(Ordering::Relaxed) == thread_pointer()
    }

    #[inline(always)]
    fn contains(&self, ptr: *mut u8) -> bool {
        let page = ptr as usize / PAGE;
        self.map[page / 32].load(Ordering::Relaxed) >> (page % 32) & 1 != 0
    }

    /// Puts the blocks that other threads freed into the lists.
    unsafe fn take_returned(&self, owned: &mut Owned) {
        unsafe {
            let mut block = self.returned.swap(null_mut(), Ordering::Acquire);
            while !block.is_null() {
                let next = (*block).next;
                let class = *block.cast::<usize>().add(1);
                (*block).next = owned.free[class];
                owned.free[class] = block;
                block = next;
            }
        }
    }

    /// Gives the segments in which nothing is in use back to `malloc`: call it
    /// when a game has ended. Otherwise they stay all over the heap, and the
    /// next game's movie, one block of tens of megabytes, finds no place.
    /// Returns how many bytes that were.
    pub fn trim(&self) -> usize {
        if !self.is_owner() {
            return 0;
        }
        // SAFETY: this is the owner thread, and nothing below allocates from
        // the pool. A segment is given back only if all blocks of all pages
        // that were cut from it are in the lists, from which they're removed.
        unsafe {
            let owned = &mut *self.owned.get();
            self.take_returned(owned);
            let count = owned.segment_count;
            owned.segments[..count].sort_unstable();
            // Free blocks per page of each segment.
            let layout = Layout::from_size_align_unchecked((count * SEGMENT_PAGES * 2).max(8), 8);
            let counts = System.alloc_zeroed(layout).cast::<u16>();
            if counts.is_null() {
                return 0;
            }
            let first_page = |start: usize| (start + PAGE - 1) & !(PAGE - 1);
            let mut empty = [0u16; MAX_SEGMENTS];
            let segment_of = |segments: &[usize], address: usize| -> Option<usize> {
                let i = segments.partition_point(|s| *s <= address).checked_sub(1)?;
                (address < segments[i] + SEGMENT).then_some(i)
            };
            for class in 1..CLASSES {
                let per_page = PAGE / (class * 8);
                let mut block = owned.free[class];
                while !block.is_null() {
                    if let Some(i) = segment_of(&owned.segments[..count], block as usize) {
                        let page = (block as usize - first_page(owned.segments[i])) / PAGE;
                        let n = counts.add(i * SEGMENT_PAGES + page);
                        *n += 1;
                        if usize::from(*n) == per_page {
                            empty[i] += 1;
                        }
                    }
                    block = (*block).next;
                }
            }
            System.dealloc(counts.cast(), layout);

            // From here on: 1 for the segments to give back, 0 for the others.
            for (i, pages) in empty[..count].iter_mut().enumerate() {
                let first = first_page(owned.segments[i]);
                let end = (owned.segments[i] + SEGMENT) & !(PAGE - 1);
                let newest = owned.pages_end as usize == end;
                let cut = if newest { owned.pages as usize } else { end };
                let all_free = usize::from(*pages) == (cut - first) / PAGE;
                *pages = u16::from(all_free);
                if all_free {
                    for page in first / PAGE..cut / PAGE {
                        self.map[page / 32].fetch_and(!(1 << (page % 32)), Ordering::Relaxed);
                    }
                    if newest {
                        owned.pages = null_mut();
                        owned.pages_end = null_mut();
                    }
                }
            }
            for class in 1..CLASSES {
                let mut kept = null_mut();
                let mut block = owned.free[class];
                while !block.is_null() {
                    let next = (*block).next;
                    let goes = segment_of(&owned.segments[..count], block as usize)
                        .is_some_and(|i| empty[i] != 0);
                    if !goes {
                        (*block).next = kept;
                        kept = block;
                    }
                    block = next;
                }
                owned.free[class] = kept;
            }
            let mut left = 0;
            for i in 0..count {
                let start = owned.segments[i];
                if empty[i] != 0 {
                    System.dealloc(start as *mut u8, Layout::from_size_align_unchecked(SEGMENT, 8));
                } else {
                    owned.segments[left] = start;
                    left += 1;
                }
            }
            owned.segment_count = left;
            (count - left) * SEGMENT
        }
    }

    /// `alloc` when the list of `class` is empty.
    #[cold]
    #[inline(never)]
    unsafe fn refill(&self, class: usize) -> *mut u8 {
        unsafe {
            let owned = &mut *self.owned.get();
            self.take_returned(owned);
            if owned.free[class].is_null() {
                if owned.pages == owned.pages_end {
                    let start = System.alloc(Layout::from_size_align_unchecked(SEGMENT, 8));
                    if start.is_null() {
                        return null_mut();
                    }
                    if owned.segment_count < MAX_SEGMENTS {
                        owned.segments[owned.segment_count] = start as usize;
                        owned.segment_count += 1;
                    }
                    let end = (start as usize + SEGMENT) & !(PAGE - 1);
                    owned.pages = ((start as usize + PAGE - 1) & !(PAGE - 1)) as *mut u8;
                    owned.pages_end = end as *mut u8;
                }
                let page = owned.pages;
                owned.pages = page.add(PAGE);
                let index = page as usize / PAGE;
                self.map[index / 32].fetch_or(1 << (index % 32), Ordering::Relaxed);
                let size = class * 8;
                let mut list = null_mut();
                for i in (0..PAGE / size).rev() {
                    let block = page.add(i * size).cast::<Block>();
                    (*block).next = list;
                    list = block;
                }
                owned.free[class] = list;
            }
            let block = owned.free[class];
            owned.free[class] = (*block).next;
            block.cast()
        }
    }

    #[cold]
    #[inline(never)]
    unsafe fn give_back(&self, ptr: *mut u8, class: usize) {
        unsafe {
            let block = ptr.cast::<Block>();
            *block.cast::<usize>().add(1) = class;
            let mut head = self.returned.load(Ordering::Relaxed);
            loop {
                (*block).next = head;
                match self.returned.compare_exchange_weak(head, block, Ordering::Release, Ordering::Relaxed) {
                    Ok(_) => return,
                    Err(now) => head = now,
                }
            }
        }
    }
}

#[inline(always)]
fn class_of(layout: Layout) -> Option<usize> {
    (layout.size() <= MAX_SMALL && layout.align() <= 8).then_some(layout.size().div_ceil(8))
}

// SAFETY: a block is in at most one list, or in use; `contains` tells the
// pool's blocks from `malloc`'s.
unsafe impl GlobalAlloc for Pool {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe {
            if let Some(class) = class_of(layout) {
                if self.is_owner() {
                    let free = &mut (*self.owned.get()).free[class];
                    let block = *free;
                    if !block.is_null() {
                        *free = (*block).next;
                        return block.cast();
                    }
                    let block = self.refill(class);
                    if !block.is_null() {
                        return block;
                    }
                }
            }
            System.alloc(layout)
        }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe {
            if let Some(class) = class_of(layout) {
                if self.contains(ptr) {
                    if self.is_owner() {
                        let free = &mut (*self.owned.get()).free[class];
                        let block = ptr.cast::<Block>();
                        (*block).next = *free;
                        *free = block;
                    } else {
                        self.give_back(ptr, class);
                    }
                    return;
                }
            }
            System.dealloc(ptr, layout)
        }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe {
            if class_of(layout).is_none() {
                return System.alloc_zeroed(layout);
            }
            let ptr = self.alloc(layout);
            if !ptr.is_null() {
                ptr.write_bytes(0, layout.size());
            }
            ptr
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        unsafe {
            let new_layout = Layout::from_size_align_unchecked(new_size, layout.align());
            let (old, new) = (class_of(layout), class_of(new_layout));
            let pooled = old.is_some() && self.contains(ptr);
            if pooled && old == new {
                return ptr;
            }
            if !pooled && (new.is_none() || !self.is_owner()) {
                return System.realloc(ptr, layout, new_size);
            }
            let new_ptr = self.alloc(new_layout);
            if !new_ptr.is_null() {
                new_ptr.copy_from_nonoverlapping(ptr, layout.size().min(new_size));
                self.dealloc(ptr, layout);
            }
            new_ptr
        }
    }
}
