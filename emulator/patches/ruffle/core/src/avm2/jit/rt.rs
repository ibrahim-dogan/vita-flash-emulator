//! RuffleVita: executable memory, and what JIT-compiled code calls.
//!
//! Every helper has the same shape, `(ctx, op index) -> status`, with integer
//! arguments only. Compiled code has written the interpreter's frame and
//! stack pointer before it calls one. Status 0 means go on; anything else is
//! returned to `execute`, which finds the outcome in the context.

use super::Compiled;
use crate::avm2::activation::Activation;
use crate::avm2::method::Method;
use crate::avm2::op::Op;
use crate::avm2::value::Value;
use crate::avm2::Error;
use std::any::Any;
use std::mem::MaybeUninit;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Mutex;

/// What compiled code and its helpers share during one call. The first
/// fields are read and written by compiled code (see the offsets).
#[repr(C)]
pub struct Ctx<'gc> {
    pub ret: MaybeUninit<Value<'gc>>,
    pub timeout_counter: *mut u32,
    pub act: *mut Activation<'gc, 'gc>,
    pub ops: *const Op<'gc>,
    pub method: Method<'gc>,
    pub compiled: *const Compiled,
    pub result: Option<Result<Value<'gc>, Error<'gc>>>,
    pub panic: Option<Box<dyn Any + Send>>,
}

pub const CTX_RET: u32 = 0;
pub const CTX_TIMEOUT: u32 = std::mem::offset_of!(Ctx<'static>, timeout_counter) as u32;

/// The outcome of the method is in `Ctx::result`.
pub const STATUS_RESULT: u32 = 1;
/// A helper panicked; the payload is in `Ctx::panic`.
pub const STATUS_PANIC: u32 = 2;

pub type Helper = unsafe extern "C" fn(*mut Ctx<'static>, u32) -> u32;

/// Runs `f` without letting a panic unwind through compiled code.
#[inline(always)]
unsafe fn guarded<'gc>(ctx: *mut Ctx<'gc>, f: impl FnOnce(&mut Ctx<'gc>, &mut Activation<'gc, 'gc>) -> u32) -> u32 {
    let run = || unsafe {
        let ctx = &mut *ctx;
        let act = &mut *ctx.act;
        f(ctx, act)
    };
    match catch_unwind(AssertUnwindSafe(run)) {
        Ok(status) => status,
        Err(payload) => {
            unsafe { (*ctx).panic = Some(payload) };
            STATUS_PANIC
        }
    }
}

/// An op threw: the rest of the method, if it catches the error, runs in the
/// interpreter.
#[cold]
#[inline(never)]
fn threw<'gc>(ctx: &mut Ctx<'gc>, act: &mut Activation<'gc, 'gc>, ip: u32, error: Error<'gc>) -> u32 {
    let ip = unsafe { (*ctx.compiled).real_ip(ip as usize) };
    ctx.result = Some(match act.jit_handle_err(ctx.method, ip, error) {
        Ok(target) => act.run_actions_from(ctx.method, target),
        Err(error) => Err(error),
    });
    STATUS_RESULT
}

macro_rules! op_helper {
    ($name:ident, |$act:ident, $method:ident, $op:ident| $run:expr) => {
        pub unsafe extern "C" fn $name<'gc>(ctx: *mut Ctx<'gc>, ip: u32) -> u32 {
            unsafe {
                guarded(ctx, |ctx, $act| {
                    let $op = &*ctx.ops.add(ip as usize);
                    let $method = ctx.method;
                    match $run {
                        Ok(()) => 0,
                        Err(error) => threw(ctx, $act, ip, error),
                    }
                })
            }
        }
    };
}

op_helper!(h_step, |act, method, op| act.jit_step(method, op));

/// An op that found other numbers than it was compiled for.
pub unsafe extern "C" fn h_wrong_guess<'gc>(ctx: *mut Ctx<'gc>, ip: u32) -> u32 {
    unsafe {
        guarded(ctx, |ctx, act| {
            let op = &*ctx.ops.add(ip as usize);
            (*ctx.compiled).note_slow(ip, op);
            let result = match op {
                Op::Add => act.jit_add(op),
                _ => act.jit_step(ctx.method, op),
            };
            match result {
                Ok(()) => 0,
                Err(error) => threw(ctx, act, ip, error),
            }
        })
    }
}
pub unsafe extern "C" fn h_call_method<'gc>(ctx: *mut Ctx<'gc>, ip: u32) -> u32 {
    unsafe {
        guarded(ctx, |ctx, act| {
            let op = &*ctx.ops.add(ip as usize);
            let compiled = &*ctx.compiled;
            if compiled.watching.get() != 0 && (ip as usize) < compiled.real_ops {
                act.jit_watch_call(compiled, ip, op);
            } else if compiled.pause.get() != 0 {
                compiled.pause.set(compiled.pause.get() - 1);
                if compiled.pause.get() == 0 {
                    super::watch_again(compiled);
                }
            }
            match act.jit_call_method_op(op) {
                Ok(()) => 0,
                Err(error) => threw(ctx, act, ip, error),
            }
        })
    }
}
op_helper!(h_call_native, |act, _method, op| act.jit_call_native(op));
op_helper!(h_call_property, |act, _method, op| act.jit_call_property(op));
op_helper!(h_call_prop_void, |act, _method, op| act.jit_call_prop_void(op));
op_helper!(h_get_property_static, |act, _method, op| act.jit_get_property_static(op));
op_helper!(h_set_property_static, |act, _method, op| act.jit_set_property_static(op));
op_helper!(h_coerce, |act, _method, op| act.jit_coerce(op));
op_helper!(h_construct_slot, |act, _method, op| act.jit_construct_slot(op));
op_helper!(h_construct, |act, _method, op| act.jit_construct(op));
op_helper!(h_construct_super, |act, _method, op| act.jit_construct_super(op));
op_helper!(h_get_slot, |act, _method, op| act.jit_get_slot(op));
op_helper!(h_set_slot, |act, _method, op| act.jit_set_slot(op));
op_helper!(h_set_slot_no_coerce, |act, _method, op| act.jit_set_slot_no_coerce(op));
op_helper!(h_get_outer_scope, |act, _method, op| act.jit_get_outer_scope(op));
op_helper!(h_get_scope_object, |act, _method, op| act.jit_get_scope_object(op));
op_helper!(h_push_string, |act, _method, op| act.jit_push_string(op));
op_helper!(h_new_array, |act, _method, op| act.jit_new_array(op));
op_helper!(h_is_type, |act, _method, op| act.jit_is_type(op));
op_helper!(h_as_type, |act, _method, op| act.jit_as_type(op));
op_helper!(h_push_scope, |act, _method, op| act.jit_push_scope(op));
op_helper!(h_equals, |act, _method, op| act.jit_equals(op));
op_helper!(h_add, |act, _method, op| act.jit_add(op));
op_helper!(h_get_property_fast, |act, _method, op| {
    let name = act.pop_stack();
    let object = act.pop_stack();
    crate::avm2::aot::rt::get_property_fast(act, op, object, name).map(|value| act.push_stack(value))
});
op_helper!(h_set_property_fast, |act, _method, op| {
    let value = act.pop_stack();
    let name = act.pop_stack();
    let object = act.pop_stack();
    crate::avm2::aot::rt::set_property_fast(act, op, object, name, value)
});

/// The helper that runs `op`.
pub fn helper_for(op: &Op<'_>) -> usize {
    macro_rules! pick {
        ($f:ident) => {
            $f as unsafe extern "C" fn(*mut Ctx<'static>, u32) -> u32
        };
    }
    let f: Helper = match op {
        Op::CallMethod { .. } => pick!(h_call_method),
        Op::CallNative { .. } => pick!(h_call_native),
        Op::CallProperty { .. } => pick!(h_call_property),
        Op::CallPropVoid { .. } => pick!(h_call_prop_void),
        Op::GetPropertyStatic { .. } => pick!(h_get_property_static),
        Op::SetPropertyStatic { .. } => pick!(h_set_property_static),
        // Lazy namespaces take more operands; `aot::rt` only handles a name.
        Op::GetPropertyFast { multiname } if !multiname.has_lazy_ns() => pick!(h_get_property_fast),
        Op::SetPropertyFast { multiname } if !multiname.has_lazy_ns() => pick!(h_set_property_fast),
        Op::Coerce { .. } => pick!(h_coerce),
        Op::ConstructSlot { .. } => pick!(h_construct_slot),
        Op::Construct { .. } => pick!(h_construct),
        Op::ConstructSuper { .. } => pick!(h_construct_super),
        Op::GetSlot { .. } => pick!(h_get_slot),
        Op::SetSlot { .. } => pick!(h_set_slot),
        Op::SetSlotNoCoerce { .. } => pick!(h_set_slot_no_coerce),
        Op::GetOuterScope { .. } => pick!(h_get_outer_scope),
        Op::GetScopeObject { .. } => pick!(h_get_scope_object),
        Op::PushString { .. } => pick!(h_push_string),
        Op::NewArray { .. } => pick!(h_new_array),
        Op::IsType { .. } => pick!(h_is_type),
        Op::AsType { .. } => pick!(h_as_type),
        Op::PushScope => pick!(h_push_scope),
        Op::Equals => pick!(h_equals),
        Op::Add => pick!(h_add),
        _ => pick!(h_step),
    };
    f as usize
}

/// A conditional branch: 0 = not taken, 1 = taken, else 1 + status.
pub unsafe extern "C" fn h_branch<'gc>(ctx: *mut Ctx<'gc>, ip: u32) -> u32 {
    let status = unsafe {
        guarded(ctx, |ctx, act| match act.jit_branch(&*ctx.ops.add(ip as usize)) {
            Ok(taken) => u32::from(taken),
            Err(error) => threw(ctx, act, ip, error) + 1,
        })
    };
    // A panic's status comes straight from `guarded`.
    if status == STATUS_PANIC && unsafe { (*ctx).panic.is_some() } {
        return STATUS_PANIC + 1;
    }
    status
}

/// `h_branch`, like `h_wrong_guess`.
pub unsafe extern "C" fn h_wrong_branch<'gc>(ctx: *mut Ctx<'gc>, ip: u32) -> u32 {
    unsafe {
        guarded(ctx, |ctx, _| {
            (*ctx.compiled).note_slow(ip, &*ctx.ops.add(ip as usize));
            0
        });
        h_branch(ctx, ip)
    }
}

/// A backward branch, when the counter says the time should be checked.
pub unsafe extern "C" fn h_timeout<'gc>(ctx: *mut Ctx<'gc>, _ip: u32) -> u32 {
    unsafe {
        guarded(ctx, |ctx, act| match act.aot_timeout_check() {
            Ok(()) => 0,
            Err(error) => {
                ctx.result = Some(Err(error));
                STATUS_RESULT
            }
        })
    }
}

/// `ReturnValue` with a type to coerce to: leaves the value in `Ctx::ret`.
pub unsafe extern "C" fn h_return_value<'gc>(ctx: *mut Ctx<'gc>, ip: u32) -> u32 {
    unsafe {
        guarded(ctx, |ctx, act| match act.jit_return_value(&*ctx.ops.add(ip as usize)) {
            Ok(value) => {
                ctx.ret.write(value);
                0
            }
            Err(error) => threw(ctx, act, ip, error),
        })
    }
}

/// `LookupSwitch`: the address of the code for the chosen case.
pub unsafe extern "C" fn h_lookup_switch<'gc>(ctx: *mut Ctx<'gc>, ip: u32) -> usize {
    unsafe {
        let ctx = &mut *ctx;
        let target = (*ctx.act).jit_lookup_switch(&*ctx.ops.add(ip as usize));
        (*ctx.compiled).op_addresses[target] as usize
    }
}

/// Op `ip` ran, but left something the compiled code after it doesn't expect:
/// the interpreter finishes the method.
pub unsafe extern "C" fn h_deopt<'gc>(ctx: *mut Ctx<'gc>, ip: u32) -> u32 {
    unsafe {
        guarded(ctx, |ctx, act| {
            (*ctx.compiled).note_deopt(ip, &*ctx.ops.add(ip as usize));
            finish(ctx, act, ip as usize)
        })
    }
}

/// Interprets what's left of the method after op `ip`, starting with the
/// inlined bodies that the op is in.
#[cold]
#[inline(never)]
fn finish<'gc>(ctx: &mut Ctx<'gc>, act: &mut Activation<'gc, 'gc>, mut ip: usize) -> u32 {
    let compiled = unsafe { &*ctx.compiled };
    while let Some(i) = super::body::find(&compiled.inlined, ip) {
        // SAFETY: only the lifetime differs (see `Compiled::inlined`).
        let i = unsafe { std::mem::transmute::<&super::body::Inlined<'static>, &super::body::Inlined<'gc>>(i) };
        if let Err(error) = act.jit_finish_inlined(i, ip - i.first) {
            return threw(ctx, act, i.parent as u32, error);
        }
        ip = i.parent;
    }
    ctx.result = Some(act.run_actions_from(ctx.method, ip + 1));
    STATUS_RESULT
}

// --- Executable memory -----------------------------------------------------

/// Room for code; `MIN_ARENA_SIZE` if there's no block that big, and in tests.
/// The Vita seems to give an app only one. Code that was replaced makes room
/// (see `Compiled::retire`). When it's full, methods keep the code they have or
/// stay interpreted.
#[cfg_attr(not(target_os = "vita"), allow(dead_code))]
const ARENA_SIZE: usize = 8 << 20;
const MIN_ARENA_SIZE: usize = 4 << 20;
const MAX_ARENAS: usize = 1;

/// The system call that last failed, and its answer, for the log.
static FAILURE: Mutex<Option<(&'static str, i32)>> = Mutex::new(None);

pub fn failure() -> Option<(&'static str, i32)> {
    *FAILURE.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(target_os = "vita")]
fn failed(call: &'static str, code: i32) {
    *FAILURE.lock().unwrap_or_else(|e| e.into_inner()) = Some((call, code));
}

struct Arena {
    base: usize,
    size: usize,
    /// Up to here it was used at least once.
    used: usize,
    /// Address and size of what's free again below that, by address.
    free: Vec<(usize, usize)>,
    #[cfg(target_os = "vita")]
    block: i32,
}

struct Arenas {
    blocks: Vec<Arena>,
    /// The system had no further block.
    full: bool,
}

static ARENAS: Mutex<Arenas> = Mutex::new(Arenas { blocks: Vec::new(), full: false });

/// Bytes of code installed so far.
pub fn code_size() -> usize {
    ARENAS.lock().unwrap_or_else(|e| e.into_inner()).blocks.iter().map(|a| a.used - a.free.iter().map(|f| f.1).sum::<usize>()).sum()
}

/// Makes the room of `words` words of code at `address` available again.
///
/// # Safety
/// `install` returned the address, and nothing runs that code any more.
pub unsafe fn free(address: usize, words: usize) {
    let size = (words * 4).next_multiple_of(32);
    let mut arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
    let Some(arena) = arenas.blocks.iter_mut().find(|a| (a.base..a.base + a.size).contains(&address)) else { return };
    // In tests, whoever still runs it is to notice: undefined instructions.
    #[cfg(not(target_os = "vita"))]
    unsafe {
        sys::write(arena, address, &vec![0xE7F0_00F0; words]);
    }
    let i = arena.free.partition_point(|f| f.0 < address);
    arena.free.insert(i, (address, size));
    // Joins it with its neighbours.
    if i + 1 < arena.free.len() && address + size == arena.free[i + 1].0 {
        arena.free[i].1 += arena.free.remove(i + 1).1;
    }
    if i > 0 && arena.free[i - 1].0 + arena.free[i - 1].1 == address {
        arena.free[i - 1].1 += arena.free.remove(i).1;
    }
}

/// Whether `install` has room for `size` bytes.
pub fn fits(size: usize) -> bool {
    let size = size.next_multiple_of(32);
    ARENAS.lock().unwrap_or_else(|e| e.into_inner()).blocks.iter().any(|a| a.used + size <= a.size || a.free.iter().any(|f| f.1 >= size))
}

/// The stretch of at least `size` bytes with the least code in it, if all that
/// isn't free there is `movable` (address and size, by address).
pub fn cheapest_place(size: usize, movable: impl Iterator<Item = (usize, usize)>) -> Option<(usize, usize)> {
    let size = size.next_multiple_of(32);
    let arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
    // (address, size, what it costs)
    let mut parts: Vec<_> = movable.map(|(a, s)| (a, s, s)).collect();
    parts.extend(arenas.blocks.iter().flat_map(|a| a.free.iter().map(|f| (f.0, f.1, 0))));
    parts.sort_unstable();
    let mut best: Option<(usize, usize, usize)> = None;
    let (mut first, mut cost) = (0, 0);
    for i in 0..parts.len() {
        if i > 0 && parts[i - 1].0 + parts[i - 1].1 != parts[i].0 {
            (first, cost) = (i, 0);
        }
        cost += parts[i].2;
        let end = parts[i].0 + parts[i].1;
        // As short as it can be.
        while end - parts[first].0 - parts[first].1 >= size {
            cost -= parts[first].2;
            first += 1;
        }
        if end - parts[first].0 >= size && best.is_none_or(|b| cost < b.2) {
            best = Some((parts[first].0, end, cost));
        }
    }
    best.map(|b| (b.0, b.1))
}

/// How much room for code there is in all; 0 before the first method.
pub fn code_room() -> usize {
    ARENAS.lock().unwrap_or_else(|e| e.into_inner()).blocks.iter().map(|a| a.size).sum()
}

/// Copies `code` to executable memory and returns its address.
pub fn install(code: &[u32]) -> Option<usize> {
    let mut arenas = ARENAS.lock().unwrap_or_else(|e| e.into_inner());
    let size = std::mem::size_of_val(code).next_multiple_of(32);
    if size > ARENA_SIZE {
        return None;
    }
    for arena in &mut arenas.blocks {
        // The smallest hole that's big enough.
        let Some(i) = (0..arena.free.len()).filter(|&i| arena.free[i].1 >= size).min_by_key(|&i| arena.free[i].1) else { continue };
        let address = arena.free[i].0;
        if !unsafe { sys::write(arena, address, code) } {
            return None;
        }
        arena.free[i] = (address + size, arena.free[i].1 - size);
        arena.free.retain(|f| f.1 > 0);
        return Some(address);
    }
    if arenas.blocks.last().is_none_or(|a| a.used + size > a.size) {
        if arenas.full || arenas.blocks.len() == MAX_ARENAS {
            return None;
        }
        match sys::allocate() {
            Some(arena) => arenas.blocks.push(arena),
            None => {
                arenas.full = true;
                return None;
            }
        }
    }
    let arena = arenas.blocks.last_mut().filter(|a| a.used + size <= a.size)?;
    let address = arena.base + arena.used;
    if !unsafe { sys::write(arena, address, code) } {
        return None;
    }
    arena.used += size;
    Some(address)
}

#[cfg(target_os = "vita")]
mod sys {
    use super::{failed, Arena, ARENA_SIZE, MIN_ARENA_SIZE};
    use std::ffi::{c_char, c_int, c_void};

    unsafe extern "C" {
        fn sceKernelAllocMemBlockForVM(name: *const c_char, size: u32) -> c_int;
        fn sceKernelGetMemBlockBase(uid: c_int, base: *mut *mut c_void) -> c_int;
        fn sceKernelOpenVMDomain() -> c_int;
        fn sceKernelCloseVMDomain() -> c_int;
        fn sceKernelSyncVMDomain(uid: c_int, data: *mut c_void, size: u32) -> c_int;
    }

    pub fn allocate() -> Option<Arena> {
        unsafe {
            // Nothing in between: after failures at 7, 6 and 5 MB, a Vita
            // didn't give 4 MB either.
            let mut size = ARENA_SIZE;
            let mut block = sceKernelAllocMemBlockForVM(c"rufflevita_jit".as_ptr(), size as u32);
            if block < 0 {
                failed("sceKernelAllocMemBlockForVM", block);
                size = MIN_ARENA_SIZE;
                block = sceKernelAllocMemBlockForVM(c"rufflevita_jit".as_ptr(), size as u32);
            }
            if block < 0 {
                failed("sceKernelAllocMemBlockForVM", block);
                return None;
            }
            let mut base = std::ptr::null_mut();
            let r = sceKernelGetMemBlockBase(block, &mut base);
            if r < 0 {
                failed("sceKernelGetMemBlockBase", r);
                return None;
            }
            Some(Arena { base: base as usize, size, used: 0, free: vec![], block })
        }
    }

    pub unsafe fn write(arena: &Arena, address: usize, code: &[u32]) -> bool {
        unsafe {
            let r = sceKernelOpenVMDomain();
            if r < 0 {
                failed("sceKernelOpenVMDomain", r);
                return false;
            }
            std::ptr::copy_nonoverlapping(code.as_ptr(), address as *mut u32, code.len());
            sceKernelCloseVMDomain();
            let size = std::mem::size_of_val(code).next_multiple_of(32) as u32;
            let r = sceKernelSyncVMDomain(arena.block, address as *mut c_void, size);
            if r < 0 {
                failed("sceKernelSyncVMDomain", r);
            }
            r >= 0
        }
    }
}

#[cfg(not(target_os = "vita"))]
mod sys {
    use super::{Arena, MIN_ARENA_SIZE};
    use std::ffi::{c_int, c_void};

    unsafe extern "C" {
        fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: isize) -> *mut c_void;
        fn __clear_cache(start: *mut c_void, end: *mut c_void);
    }

    pub fn allocate() -> Option<Arena> {
        let size = crate::avm2::jit::config().room.unwrap_or(MIN_ARENA_SIZE);
        // PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANONYMOUS
        let base = unsafe { mmap(std::ptr::null_mut(), size, 7, 0x22, -1, 0) };
        (base as isize != -1).then_some(Arena { base: base as usize, size, used: 0, free: vec![] })
    }

    pub unsafe fn write(_arena: &Arena, address: usize, code: &[u32]) -> bool {
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), address as *mut u32, code.len());
            __clear_cache(address as *mut c_void, (address + std::mem::size_of_val(code)) as *mut c_void);
        }
        true
    }
}
