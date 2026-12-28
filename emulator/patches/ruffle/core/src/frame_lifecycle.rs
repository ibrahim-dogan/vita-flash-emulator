//! Frame events management
//!
//! This module aids in keeping track of which frame execution phase we are in.
//!
//! For AVM2 code, display objects execute a series of discrete phases, and
//! each object is notified about the current frame phase in rendering order.
//! When objects are created, they are 'caught up' to the current frame phase
//! to ensure correct order of operations.
//!
//! AVM1 code (presumably, either on an AVM1 stage or within an `AVM1Movie`)
//! runs in one phase, with timeline operations executing with all phases
//! inline in the order that clips were originally created.

use crate::avm2_stub_method_context;
use crate::context::UpdateContext;
use crate::display_object::{
    mark_enter_needed, quiet_after_enter, skip_quiet_child, DisplayObject, MovieClip,
    TDisplayObject,
};
use crate::orphan_manager::{self, OrphanManager};
use crate::rv_prof::{zone, Zone};
use tracing::instrument;

/// Which phase of the frame we're currently in.
///
/// AVM2 frames exist in one of four phases: `Enter`, `Construct`,
/// `FrameScripts`, or `Exit`. An additional `Idle` phase covers rendering and
/// event processing.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub enum FramePhase {
    /// We're entering the next frame.
    ///
    /// When movie clips enter a new frame, they must do two things:
    ///
    ///  - Remove all children that should not exist on the next frame.
    ///  - Increment their current frame number.
    ///
    /// Once this phase ends, we fire `enterFrame` on the broadcast list.
    Enter,

    /// We're constructing children of existing display objects.
    ///
    /// All `PlaceObject` tags should execute at this time.
    ///
    /// Once we construct the frame, we fire `frameConstructed` on the
    /// broadcast list.
    Construct,

    /// We're running all queued frame scripts.
    ///
    /// Frame scripts are the AS3 equivalent of old-style `DoAction` tags. They
    /// are queued in the `Update` phase if the current timeline frame number
    /// differs from the prior frame's one.
    FrameScripts,

    /// We're finishing frame processing.
    ///
    /// When we exit a completed frame, we fire `exitFrame` on the broadcast
    /// list.
    Exit,

    /// We're not currently executing any frame code.
    ///
    /// At this point in time, event handlers are expected to run. No frame
    /// catch-up work should execute.
    #[default]
    Idle,
}

/// Run one frame according to AVM2 frame order.
/// NOTE: The `each_orphan_movie` calls are in really odd places,
/// but this is needed to match Flash Player's output. There may
/// still be lurking bugs, but the current code matches Flash's
/// output exactly for two complex test cases (see `avm2/orphan_movie*`)
#[instrument(level = "debug", skip_all)]
pub fn run_all_phases_avm2(context: &mut UpdateContext<'_>) {
    let stage = context.stage;

    if !stage.movie().is_action_script_3() {
        return;
    }

    *context.frame_phase = FramePhase::Enter;
    {
        let _zone = zone(Zone::EnterOrphans);
        enter_orphans(context);
    }
    {
        let _zone = zone(Zone::EnterStage);
        stage.enter_frame(context);
    }

    // RuffleVita: these walks pass over unchanged subtrees and orphans (see
    // `display_object::mark_lifecycle_dirty`), only around the walks: the
    // broadcasts in between run as before.
    let skip = orphan_manager::skip_enabled();

    *context.frame_phase = FramePhase::Construct;
    let was_skipping = context.orphan_manager.set_skipping_clean(skip);
    {
        let _zone = zone(Zone::Construct);
        construct_orphans(context, skip);
        stage.construct_frame(context);
    }
    context.orphan_manager.set_skipping_clean(was_skipping);
    stage.frame_constructed(context);

    *context.frame_phase = FramePhase::FrameScripts;
    let was_skipping = context.orphan_manager.set_skipping_clean(skip);
    {
        let _zone = zone(Zone::FrameScripts);
        run_orphan_frame_scripts(context, skip);
        stage.run_frame_scripts(context);
    }
    context.orphan_manager.set_skipping_clean(was_skipping);
    MovieClip::run_frame_script_cleanup(context);

    *context.frame_phase = FramePhase::Exit;
    stage.exit_frame(context);

    // We cannot easily remove dead `GcWeak` instances from the orphan list
    // inside `each_orphan_movie`, since the callback may modify the orphan list.
    // Instead, we do one cleanup at the end of the frame.
    // This performs special handling of clips which became orphaned as
    // a result of a RemoveObject tag - see `cleanup_dead_orphans` for details.
    {
        let _zone = zone(Zone::OrphanCleanup);
        context.orphan_manager.cleanup_dead_orphans(context.gc());
    }

    *context.frame_phase = FramePhase::Idle;
}

/// `enter_frame` on the orphans. Quiet ones have nothing to do in it, so only
/// those queued as possibly not quiet are visited, in list order.
fn enter_orphans(context: &mut UpdateContext<'_>) {
    let queued = orphan_manager::take_enter();
    if !orphan_manager::skip_enabled() {
        OrphanManager::each_orphan_obj(context, |orphan, context| {
            orphan.enter_frame(context);
        });
        return;
    }

    for (_, orphan) in context.orphan_manager.resolve(context.gc(), &queued) {
        // One that gained a parent meanwhile belongs to the stage's walk.
        if orphan.parent().is_some() || skip_quiet_child(orphan) {
            continue;
        }
        orphan.enter_frame(context);
        if !quiet_after_enter(orphan) {
            orphan_manager::queue_enter(orphan);
        }
    }
}

fn construct_orphans(context: &mut UpdateContext<'_>, skip: bool) {
    if skip {
        let done = OrphanManager::each_dirty_orphan(context, |orphan, context| {
            orphan.construct_frame(context);
        });
        // Constructing doesn't clean them: the frame-script pass needs them.
        for orphan in done {
            orphan_manager::queue_dirty(orphan);
        }
    } else {
        OrphanManager::each_orphan_obj(context, |orphan, context| {
            orphan.construct_frame(context);
        });
    }
}

fn run_orphan_frame_scripts(context: &mut UpdateContext<'_>, skip: bool) {
    if skip {
        OrphanManager::each_dirty_orphan(context, |orphan, context| {
            orphan.run_frame_scripts(context);
        });
    } else {
        OrphanManager::each_orphan_obj(context, |orphan, context| {
            orphan.run_frame_scripts(context);
        });
    }
}

/// Like `run_all_phases_avm2`, but specialized for the "nested frame" triggered
/// by a goto. This is different enough to not be worth combining into a single
/// method with extra parameters.
///
/// During a goto, we run frame construction, framescripts, and frame exits for the *entire stage*.
/// This even extends to orphans - for example, calling `gotoAndStop` on an orphan will
/// cause frame construction to get run for the *current frame* of other objects on the timeline
/// (even if the goto was called from an enterFrame event handler).
pub fn run_inner_goto_frame<'gc>(
    context: &mut UpdateContext<'gc>,
    removed_frame_scripts: &[DisplayObject<'gc>],
    initial_clip: MovieClip<'gc>,
) {
    if initial_clip.swf_version() <= 9 && initial_clip.movie().is_action_script_3() {
        avm2_stub_method_context!(
            context,
            "flash.display.MovieClip",
            "goto",
            "with SWF 9 movie"
        );

        // We skip the next `enter_frame` call, so that we will still run the framescripts
        // queued for our target frame.
        initial_clip.base().set_skip_next_enter_frame(true);
        mark_enter_needed(initial_clip.into());

        return;
    }

    let stage = context.stage;
    let old_phase = *context.frame_phase;

    // When performing goto, frame scripts behave the same as when entering a new frame
    // so no separate cleanup is performed on ones registered during frame script phase
    context.frame_script_cleanup_queue.clear();

    // Note - we do *not* call `enter_frame` or dispatch an `enterFrame` event

    let skip = orphan_manager::skip_enabled();

    *context.frame_phase = FramePhase::Construct;
    let was_skipping = context.orphan_manager.set_skipping_clean(skip);
    construct_orphans(context, skip);
    stage.construct_frame(context);
    context.orphan_manager.set_skipping_clean(was_skipping);
    stage.frame_constructed(context);

    *context.frame_phase = FramePhase::FrameScripts;
    let was_skipping = context.orphan_manager.set_skipping_clean(skip);
    stage.run_frame_scripts(context);
    run_orphan_frame_scripts(context, skip);
    context.orphan_manager.set_skipping_clean(was_skipping);

    for child in removed_frame_scripts {
        child.run_frame_scripts(context);
    }

    *context.frame_phase = FramePhase::Exit;
    stage.exit_frame(context);

    // We cannot easily remove dead `GcWeak` instances from the orphan list
    // inside `each_orphan_movie`, since the callback may modify the orphan list.
    // Instead, we do one cleanup at the end of the frame.
    // This performs special handling of clips which became orphaned as
    // a result of a RemoveObject tag - see `cleanup_dead_orphans` for details.
    // RuffleVita: only if there is such a clip; every walk passes over dead and
    // re-parented entries anyway, and they go at the end of the frame.
    if !skip || context.orphan_manager.needs_cleanup() {
        context.orphan_manager.cleanup_dead_orphans(context.gc());
    }

    *context.frame_phase = old_phase;
}

/// Run all previously-executed frame phases on a newly-constructed display
/// object.
///
/// This is a no-op on AVM1, which has it's own catch-up logic.
pub fn catchup_display_object_to_frame<'gc>(
    context: &mut UpdateContext<'gc>,
    dobj: DisplayObject<'gc>,
) {
    if !dobj.movie().is_action_script_3() {
        return;
    }

    match *context.frame_phase {
        FramePhase::Enter => {
            dobj.enter_frame(context);
        }
        FramePhase::Construct | FramePhase::FrameScripts | FramePhase::Exit | FramePhase::Idle => {
            dobj.enter_frame(context);
            dobj.construct_frame(context);
        }
    }
}
