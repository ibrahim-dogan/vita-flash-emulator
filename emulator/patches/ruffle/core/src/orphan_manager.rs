//! Special handling for AVM2 orphan objects

use crate::context::UpdateContext;
use crate::display_object::{DisplayObject, DisplayObjectWeak, TDisplayObject};
use fnv::{FnvHashMap, FnvHashSet};
use gc_arena::{Collect, Mutation};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::OnceLock;

/// RuffleVita: whether frames pass over unchanged subtrees and orphans (see
/// `display_object::mark_lifecycle_dirty`). `RUFFLEVITA_NO_SKIP=1` turns it
/// off, to compare.
pub fn skip_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RUFFLEVITA_NO_SKIP").is_none())
}

/// Addresses in queuing order, each once.
#[derive(Default)]
struct AddrQueue(Vec<usize>, FnvHashSet<usize>);

impl AddrQueue {
    fn push(&mut self, addr: usize) {
        // Mostly the same tree again: each of its clips queues the top.
        if self.0.last() != Some(&addr) && self.1.insert(addr) {
            self.0.push(addr);
        }
    }

    fn take(&mut self) -> Vec<usize> {
        self.1.clear();
        std::mem::take(&mut self.0)
    }
}

thread_local! {
    // Addresses and not references, because marks happen without an
    // `UpdateContext`; `OrphanManager::resolve` turns them back into objects
    // through the weak references it keeps.
    static DIRTY: RefCell<AddrQueue> = RefCell::default();
    static ENTER: RefCell<AddrQueue> = RefCell::default();
}

/// Queues the top of an orphan tree for the next construct/frame-script pass.
pub fn queue_dirty(obj: DisplayObject<'_>) {
    DIRTY.with_borrow_mut(|q| q.push(obj.as_ptr() as usize));
}

/// Queues the top of an orphan tree for the next `enter_frame` pass.
pub fn queue_enter(obj: DisplayObject<'_>) {
    ENTER.with_borrow_mut(|q| q.push(obj.as_ptr() as usize));
}

pub fn take_dirty() -> Vec<usize> {
    DIRTY.with_borrow_mut(AddrQueue::take)
}

pub fn take_enter() -> Vec<usize> {
    ENTER.with_borrow_mut(AddrQueue::take)
}

/// The list of 'orphan' objects - these objects have no parent,
/// so we need to manually run their frames in `run_all_phases_avm2` to match
/// Flash's behavior. Clips are added to this list with `add_orphan_movie`.
/// and are removed automatically by `cleanup_dead_orphans`.
///
/// We store `DisplayObjectWeak`, since we don't want to keep these objects
/// alive if they would otherwise be garbage-collected. The movie will
/// stop ticking whenever garbage collection runs if there are no more
/// strong references around (this matches Flash's behavior).
#[derive(Collect)]
#[collect(no_drop)]
pub struct OrphanManager<'gc> {
    orphans: Rc<Vec<DisplayObjectWeak<'gc>>>,

    /// RuffleVita: the same orphans by address, with their list order.
    index: FnvHashMap<usize, (u64, DisplayObjectWeak<'gc>)>,
    next_seq: u64,

    /// An orphan that a RemoveObject tag made (the only kind a cleanup must
    /// remove before the next walk) was added since the last cleanup.
    needs_cleanup: bool,

    /// Set while a walk may pass over clean subtrees.
    skipping_clean: bool,
}

impl<'gc> OrphanManager<'gc> {
    fn orphans_mut(&mut self) -> &mut Vec<DisplayObjectWeak<'gc>> {
        Rc::make_mut(&mut self.orphans)
    }

    /// Adds a `MovieClip` to the orphan list. In AVM2, movies advance their
    /// frames even when they are not on a display list. Unfortunately,
    /// multiple SWFS rely on this behavior, so we need to match Flash's
    /// behavior. This should not be called manually - `movie_clip` will
    /// call it when necessary.
    pub fn add_orphan_obj(&mut self, dobj: DisplayObject<'gc>) {
        // Note: comparing pointers is correct because GcWeak keeps its allocation alive,
        // so the pointers can't overlap by accident.
        let addr = dobj.as_ptr() as usize;
        if !self.index.contains_key(&addr) {
            self.index.insert(addr, (self.next_seq, dobj.downgrade()));
            self.next_seq += 1;
            self.orphans_mut().push(dobj.downgrade());
        }
        if !dobj.placed_by_avm2_script() {
            self.needs_cleanup = true;
        }
        // A new (or returning) orphan is visited at least once.
        dobj.base().set_lifecycle_dirty(true);
        dobj.base().set_enter_quiet(false);
        queue_dirty(dobj);
        queue_enter(dobj);
    }

    pub fn skipping_clean(&self) -> bool {
        self.skipping_clean
    }

    /// Returns the previous state, for a nested goto to restore.
    pub fn set_skipping_clean(&mut self, on: bool) -> bool {
        std::mem::replace(&mut self.skipping_clean, on)
    }

    pub fn needs_cleanup(&self) -> bool {
        self.needs_cleanup
    }

    /// The queued addresses that are listed, valid orphans, in list order.
    pub fn resolve(
        &self,
        mc: &Mutation<'gc>,
        addrs: &[usize],
    ) -> Vec<(u64, DisplayObject<'gc>)> {
        let mut out: Vec<_> = addrs
            .iter()
            .filter_map(|a| self.index.get(a))
            .filter_map(|(seq, weak)| valid_orphan(*weak, mc).map(|d| (*seq, d)))
            .collect();
        out.sort_unstable_by_key(|e| e.0);
        out
    }

    /// Runs `f` on every dirty orphan in list order. One that becomes dirty
    /// meanwhile is taken in if it comes later in the list, and left queued
    /// otherwise, as walking the list would have done. Returns those visited.
    pub fn each_dirty_orphan(
        context: &mut UpdateContext<'gc>,
        mut f: impl FnMut(DisplayObject<'gc>, &mut UpdateContext<'gc>),
    ) -> Vec<DisplayObject<'gc>> {
        let resolve = |context: &UpdateContext<'gc>, addrs: &[usize]| {
            let mut found = context.orphan_manager.resolve(context.gc(), addrs);
            found.retain(|(_, d)| d.base().lifecycle_dirty());
            found
        };
        // The list walk takes a snapshot: orphans added from here on wait.
        let end = context.orphan_manager.next_seq;
        let mut pending = resolve(context, &take_dirty());
        let mut done = Vec::with_capacity(pending.len());
        let mut late = Vec::new();
        let mut i = 0;
        while let Some(&(seq, orphan)) = pending.get(i) {
            i += 1;
            // It may have gained a parent since the queue was read.
            if orphan.parent().is_some() {
                continue;
            }
            f(orphan, context);
            done.push(orphan);
            let fresh = take_dirty();
            if fresh.is_empty() {
                continue;
            }
            for (s, o) in resolve(context, &fresh) {
                if s <= seq || s >= end {
                    late.push(o);
                } else if let Err(at) = pending[i..].binary_search_by_key(&s, |e| e.0) {
                    pending.insert(i + at, (s, o));
                }
            }
        }
        for o in late {
            queue_dirty(o);
        }
        done
    }

    pub fn each_orphan_obj(
        context: &mut UpdateContext<'gc>,
        mut f: impl FnMut(DisplayObject<'gc>, &mut UpdateContext<'gc>),
    ) {
        // Clone the Rc before iterating over it. Any modifications must go through
        // `Rc::make_mut` in `orphan_objects_mut`, which will leave this `Rc` unmodified.
        // This ensures that any orphan additions/removals done by `f` will not affect
        // the iteration in this method.
        let orphan_objs: Rc<_> = context.orphan_manager.orphans.clone();

        for orphan in orphan_objs.iter() {
            if let Some(dobj) = valid_orphan(*orphan, context.gc()) {
                f(dobj, context);
            }
        }
    }

    /// Called at the end of `run_all_phases_avm2` - removes any movies
    /// that have been garbage collected, or are no longer orphans
    /// (they've since acquired a parent).
    pub fn cleanup_dead_orphans(&mut self, mc: &Mutation<'gc>) {
        self.needs_cleanup = false;
        let index = &mut self.index;
        Rc::make_mut(&mut self.orphans).retain(|d| {
            let keep = if let Some(dobj) = valid_orphan(*d, mc) {
                // All clips that become orphaned (have their parent removed, or start out with no parent)
                // get added to the orphan list. However, there's a distinction between clips
                // that are removed from a RemoveObject tag, and clips that are removed from ActionScript.
                //
                // Clips removed from a RemoveObject tag only stay on the orphan list until the end
                // of the frame - this lets them run a framescript (with 'this.parent == null')
                // before they're removed. After that, they're removed from the orphan list,
                // and will not be run in any way.
                //
                // Clips removed from ActionScript stay on the orphan list, and will be run
                // indefinitely (if there are no remaining strong references, they will eventually
                // be garbage collected).
                //
                // To detect this, we check 'placed_by_avm2_script'. This flag get set to 'true'
                // for objects constructed from ActionScript, and for objects moved around
                // in the timeline (add/remove child, swap depths) by ActionScript. A
                // RemoveObject tag will only affect objects instantiated by the timeline,
                // which have not been moved in the displaylist by ActionScript. Therefore,
                // any orphan we see that has 'placed_by_avm2_script()' should stay on the orphan
                // list, because it was not removed by a RemoveObject tag.
                dobj.placed_by_avm2_script()
            } else {
                false
            };
            if !keep {
                index.remove(&(d.as_ptr() as usize));
            }
            keep
        });
    }
}

impl<'gc> Default for OrphanManager<'gc> {
    fn default() -> Self {
        Self {
            orphans: Rc::new(Vec::new()),
            index: Default::default(),
            next_seq: 0,
            needs_cleanup: false,
            skipping_clean: false,
        }
    }
}

/// If the provided `DisplayObjectWeak` should have frames run, returns
/// Some(clip) with an upgraded `MovieClip`.
/// If this returns `None`, the entry should be removed from the orphan list.
fn valid_orphan<'gc>(
    dobj: DisplayObjectWeak<'gc>,
    mc: &Mutation<'gc>,
) -> Option<DisplayObject<'gc>> {
    if let Some(dobj) = dobj.upgrade(mc) {
        if dobj.parent().is_none() {
            return Some(dobj);
        }
    }
    None
}
