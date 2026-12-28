//! RuffleVita: a baseline JIT for AVM2 methods, for 32-bit ARM.
//!
//! The idea (compile a method on its second call, keep the interpreter's
//! semantics by calling its own op handlers for everything without a fast
//! path) follows FlashNX's AArch64 JIT (MIT, github.com/Jonathan8520/FlashNX);
//! the code is written for ARMv7 and this fork's op stream.
//!
//! It replaces AOT-compiled code (`crate::avm2::aot`): see `replaces_aot`.
//!
//! Environment:
//! - `RUFFLEVITA_JIT=0` / `1`: overrides the app's setting (`set_enabled`).
//! - `RUFFLEVITA_JIT_THRESHOLD=n`: compile on the n-th call (default 2).
//! - `RUFFLEVITA_JIT_MAX=n`: compile only the first n methods (to find the
//!   one that's compiled wrongly).
//! - `RUFFLEVITA_JIT_MASK=bits`: which groups of fast paths to use.
//! - `RUFFLEVITA_JIT_LEAVES=0`: call tiny methods the usual way (see `leaf`).
//! - `RUFFLEVITA_JIT_WATCH=n`: calls to watch per call site before inlining (default 32).
//! - `RUFFLEVITA_JIT_AOT=1`: methods with AOT code keep it.
//! - `RUFFLEVITA_JIT_LOG=1`: log every method.

mod asm;
mod codegen;
mod inline;
pub(crate) mod leaf;
mod rt;
mod types;

use crate::avm2::activation::Activation;
use crate::avm2::method::Method;
use crate::avm2::object::{script_object_jit_layout as object_layout, Object, TObject};
use crate::avm2::op::Op;
use crate::avm2::value::Value;
use crate::avm2::Error;
use gc_arena::Gc;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::OnceLock;
use types::{State, Ty};

/// `Method::jit_state` below this is a call count.
const NEVER: usize = 0xFF;
/// Deopts at one op before the method is compiled anew without the guess.
const DEOPTS_PER_SITE: u8 = 2;
const MAX_VERSIONS: u8 = 12;
const GUESSING_VERSIONS: u8 = 3;
const MAX_OPS: usize = 6000;

struct Config {
    enabled: Option<bool>,
    threshold: usize,
    max: u32,
    mask: u32,
    leaves: bool,
    watch: u32,
    log: bool,
}

fn config() -> &'static Config {
    static CONFIG: OnceLock<Config> = OnceLock::new();
    CONFIG.get_or_init(|| {
        let var = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u32>().ok());
        Config {
            enabled: var("RUFFLEVITA_JIT").map(|v| v != 0),
            threshold: var("RUFFLEVITA_JIT_THRESHOLD").unwrap_or(2).clamp(1, 200) as usize,
            max: var("RUFFLEVITA_JIT_MAX").unwrap_or(u32::MAX),
            mask: var("RUFFLEVITA_JIT_MASK").unwrap_or(u32::MAX),
            leaves: var("RUFFLEVITA_JIT_LEAVES") != Some(0),
            watch: var("RUFFLEVITA_JIT_WATCH").unwrap_or(32),
            log: var("RUFFLEVITA_JIT_LOG").is_some_and(|v| v != 0),
        }
    })
}

static APP_ENABLED: AtomicBool = AtomicBool::new(false);
static COMPILED: AtomicU32 = AtomicU32::new(0);
static REFUSED: AtomicU32 = AtomicU32::new(0);
static DEOPTS: AtomicU32 = AtomicU32::new(0);

/// What the compiler has done since the app started, for the log; `None` when
/// it's off.
pub fn summary() -> Option<String> {
    enabled().then(|| {
        let failure = rt::failure().map(|(call, code)| format!(", {call} {code:#x}")).unwrap_or_default();
        format!(
            "JIT {} compiled, {} not, {} KB, {} deopts{failure}",
            COMPILED.load(Ordering::Relaxed),
            REFUSED.load(Ordering::Relaxed),
            rt::code_size() / 1024,
            DEOPTS.load(Ordering::Relaxed),
        )
    })
}

/// Set by the app from its settings; off unless it says so.
pub fn set_enabled(enabled: bool) {
    APP_ENABLED.store(enabled, Ordering::Relaxed);
}

fn enabled() -> bool {
    config().enabled.unwrap_or_else(|| APP_ENABLED.load(Ordering::Relaxed))
}

/// Whether `method` is better left to the JIT than run as AOT code, which knows
/// less about the values it meets (3D Taxi Racing on the Vita: 165 against
/// 225 ms a frame). `RUFFLEVITA_JIT_AOT=1` keeps the AOT code.
pub fn replaces_aot(method: Method<'_>) -> bool {
    static KEEP: OnceLock<bool> = OnceLock::new();
    enabled()
        && method.jit_state().get() != NEVER
        && method.get_verified_info().parsed_code.len() <= MAX_OPS
        && !*KEEP.get_or_init(|| std::env::var_os("RUFFLEVITA_JIT_AOT").is_some())
}

/// Byte offsets from the pointer in an object `Value`, and `Object` tags.
struct Layout {
    slots: u32,
    vtable: u32,
    instance_class: u32,
    xml_tag: u32,
    xml_list_tag: u32,
    script_tag: u32,
}

/// What went wrong with the guesses at one op.
#[derive(Clone, Copy, Default)]
struct Site {
    deopts: u8,
    /// 0: guess numbers are `Number`s; 1: guess they're `Integer`s;
    /// 2: don't guess (additions etc.: see `codegen::MODE_MIXED`).
    mode: u8,
    /// For a call: the receivers' vtable, as an index in `Avm2::jit_vtables`.
    vtable: Option<u32>,
}

/// What a call site was seen doing.
struct Seen {
    /// The receivers' vtable; 0 if they differ or the method isn't tiny.
    vtable: usize,
    calls: u32,
}

/// A method's compiled code. Never freed (activations may still be in it).
pub struct Compiled {
    entry: unsafe extern "C" fn(*mut rt::Ctx<'static>, *mut Value<'static>, *mut usize) -> u32,
    /// The address of each op's code, for `LookupSwitch`; else empty.
    op_addresses: Box<[u32]>,
    sites: RefCell<HashMap<u32, Site>>,
    stale: Cell<bool>,
    /// It couldn't be compiled anew: keep this code, deopts and all.
    last: Cell<bool>,
    version: u8,
    /// It's to be replaced because of what `watch` saw.
    learned: Cell<bool>,
    /// How many more calls to watch (see `watch`).
    watching: Cell<u32>,
    seen: RefCell<HashMap<u32, Seen>>,
    /// Whether it may be worth inlining.
    tiny: bool,
    pub(crate) num_locals: usize,
    pub(crate) frame_size: usize,
    /// If a call needs nothing but its declared arguments, as many as these.
    pub(crate) fast_params: Option<usize>,
    /// How often it may still give up as a leaf method (see `leaf`); 0: it isn't one.
    pub(crate) leaf: Cell<u8>,
}

/// The current compiled code of `method`, if it has any.
#[inline(always)]
pub(crate) fn compiled(method: Method<'_>) -> Option<&'static Compiled> {
    let state = method.jit_state().get();
    if state <= NEVER {
        return None;
    }
    // SAFETY: only `warm_up` stores addresses, of leaked `Compiled`s.
    let compiled = unsafe { &*(state as *const Compiled) };
    (!compiled.stale.get()).then_some(compiled)
}

impl Compiled {
    fn note_deopt(&self, ip: u32) {
        DEOPTS.fetch_add(1, Ordering::Relaxed);
        let mut sites = self.sites.borrow_mut();
        let site = sites.entry(ip).or_default();
        site.deopts = site.deopts.saturating_add(1);
        if site.deopts >= DEOPTS_PER_SITE && self.version < MAX_VERSIONS && !self.last.get() {
            self.stale.set(true);
        }
    }
}

/// Notes which method call site `ip` of `compiled` is about to call. Once
/// enough calls were seen, sites that always call the same tiny method get it
/// inlined.
#[cold]
#[inline(never)]
pub(crate) fn watch<'gc>(act: &mut Activation<'_, 'gc>, compiled: &Compiled, ip: u32, receiver: Value<'gc>, index: u32) {
    let vtable = match receiver {
        Value::Object(object) => Some(object.vtable()),
        _ => None,
    };
    let tiny = vtable.is_some_and(|v| v.get_full_method(index).and_then(|m| self::compiled(m.method)).is_some_and(|c| c.tiny));
    let mut seen = compiled.seen.borrow_mut();
    let address = vtable.map_or(0, |v| codegen::gc_word(&v) as usize);
    let site = seen.entry(ip).or_insert(Seen { vtable: address, calls: 0 });
    if site.vtable != address {
        site.vtable = 0;
    }
    if tiny {
        site.calls += 1;
        // Kept alive from here on, so that the address stays this vtable's.
        let vtables = &mut act.context.avm2.jit_vtables;
        if let Some(vtable) = vtable.filter(|_| site.calls == 1) {
            if !vtables.iter().any(|v| codegen::gc_word(v) as usize == address) {
                vtables.push(vtable);
            }
        }
    }
    compiled.watching.set(compiled.watching.get() - 1);
    if compiled.watching.get() != 0 || compiled.last.get() || compiled.stale.get() {
        return;
    }
    let mut sites = compiled.sites.borrow_mut();
    let vtables = &mut act.context.avm2.jit_vtables;
    let mut learned = false;
    for (ip, seen) in seen.drain() {
        if seen.vtable != 0 && seen.calls >= config().watch.div_ceil(8) {
            if let Some(i) = vtables.iter().position(|v| codegen::gc_word(v) as usize == seen.vtable) {
                sites.entry(ip).or_default().vtable = Some(i as u32);
                learned = true;
            }
        }
    }
    if learned {
        compiled.learned.set(true);
        compiled.stale.set(true);
    }
}

/// Runs a verified bytecode method whose activation is set up.
#[inline]
pub fn run<'gc>(act: &mut Activation<'_, 'gc>, method: Method<'gc>) -> Result<Value<'gc>, Error<'gc>> {
    let state = method.jit_state().get();
    if state > NEVER {
        // SAFETY: only `compile` stores addresses, of leaked `Compiled`s.
        let compiled = unsafe { &*(state as *const Compiled) };
        if !compiled.stale.get() {
            return execute(act, method, compiled);
        }
    } else if state == NEVER {
        return act.run_actions(method);
    }
    warm_up(act, method, state)
}

#[cold]
#[inline(never)]
fn warm_up<'gc>(act: &mut Activation<'_, 'gc>, method: Method<'gc>, state: usize) -> Result<Value<'gc>, Error<'gc>> {
    let old = (state > NEVER).then(|| unsafe { &*(state as *const Compiled) });
    if !enabled() || method.is_interpreted() {
        method.jit_state().set(NEVER);
        return act.run_actions(method);
    }
    if old.is_none() && state + 1 < config().threshold {
        method.jit_state().set(state + 1);
        return act.run_actions(method);
    }
    let name = || crate::avm2::aot::method_name(method);
    if COMPILED.load(Ordering::Relaxed) >= config().max {
        method.jit_state().set(NEVER);
        return act.run_actions(method);
    }
    match compile(act, method, old) {
        Ok(compiled) => {
            let n = COMPILED.fetch_add(1, Ordering::Relaxed) + 1;
            if config().log {
                eprintln!("JIT: {n} {} v{}", name(), compiled.version);
            }
            let compiled: &'static Compiled = Box::leak(Box::new(compiled));
            method.jit_state().set(std::ptr::from_ref(compiled) as usize);
            execute(act, method, compiled)
        }
        Err(why) => {
            REFUSED.fetch_add(1, Ordering::Relaxed);
            if config().log {
                eprintln!("JIT: {} not compiled: {why}", name());
            }
            if let Some(old) = old {
                // Its hottest path still works.
                old.stale.set(false);
                old.last.set(true);
                return execute(act, method, old);
            }
            method.jit_state().set(NEVER);
            // From the next call on, its AOT code if there is any.
            method.set_aot_slot(0);
            act.run_actions(method)
        }
    }
}

pub(crate) fn execute<'gc>(act: &mut Activation<'_, 'gc>, method: Method<'gc>, compiled: &Compiled) -> Result<Value<'gc>, Error<'gc>> {
    act.aot_timeout_check()?;
    let (frame, sp) = act.jit_frame();
    let mut ctx = rt::Ctx {
        ret: MaybeUninit::uninit(),
        timeout_counter: act.jit_timeout_counter(),
        act: std::ptr::from_mut(act).cast(),
        ops: method.get_verified_info().parsed_code.as_ptr(),
        method,
        compiled,
        result: None,
        panic: None,
    };
    // SAFETY: the code was generated for this method, and the frame has room
    // for all of its locals and operands.
    let status = unsafe { (compiled.entry)((&raw mut ctx).cast(), frame.cast(), sp) };
    match status {
        0 => Ok(unsafe { ctx.ret.assume_init() }),
        rt::STATUS_PANIC => std::panic::resume_unwind(ctx.panic.take().expect("a panic leaves its payload")),
        _ => ctx.result.take().expect("a nonzero status leaves a result"),
    }
}

/// Finds out how values and objects are laid out, and checks that it's what
/// the generated code assumes.
fn layout(act: &mut Activation<'_, '_>) -> Result<Layout, String> {
    use codegen::*;
    let class = act.avm2().classes().object;
    let object: Object<'_> = class.into();
    let words = value_words(object.into());
    let base = Gc::as_ptr(object.gc_base()) as usize as u32;
    let header = base.wrapping_sub(words[2]);
    let slice: Box<[Value<'_>]> = vec![Value::Null; 3].into();
    let slice_words: [u32; 2] = unsafe { std::mem::transmute_copy(&slice) };
    let number = value_words(Value::Number(1.5));
    let ok = size_of::<Value<'_>>() == 16
        && value_words(Value::Undefined)[0] == TAG_UNDEFINED
        && value_words(Value::Null)[0] == TAG_NULL
        && value_words(Value::Bool(true))[..2] == [TAG_BOOL, 1]
        && number[0] == TAG_NUMBER
        && f64::from_bits(u64::from(number[3]) << 32 | u64::from(number[2])) == 1.5
        && value_words(Value::Integer(-7))[..2] == [TAG_INTEGER, -7i32 as u32]
        && words[0] == TAG_OBJECT
        && slice_words == [slice.as_ptr() as usize as u32, 3]
        && header < 256;
    if !ok {
        return Err("unexpected value layout".into());
    }
    Ok(Layout {
        slots: header + object_layout::SLOTS as u32,
        vtable: header + object_layout::VTABLE as u32,
        instance_class: header + object_layout::INSTANCE_CLASS as u32,
        xml_tag: object_layout::XML_TAG,
        xml_list_tag: object_layout::XML_LIST_TAG,
        script_tag: object_layout::SCRIPT_TAG,
    })
}

fn compile<'gc>(act: &mut Activation<'_, 'gc>, method: Method<'gc>, old: Option<&Compiled>) -> Result<Compiled, String> {
    let ops: &[Op<'gc>] = &method.get_verified_info().parsed_code;
    let body = method.body().ok_or("no body")?;
    let (num_locals, max_stack) = (body.num_locals as usize, body.max_stack as usize);
    if ops.is_empty() || ops.len() > MAX_OPS || num_locals + max_stack > 2000 {
        return Err("too big".into());
    }

    let mut sites = old.map(|c| c.sites.borrow().clone()).unwrap_or_default();
    // One deopt is enough here: compiling once for every wrong guess of a big
    // method fills the arena.
    let patient = old.is_none_or(|c| c.version < 2);
    let arithmetic = |ip: usize| matches!(ops[ip], Op::Add | Op::Subtract | Op::Multiply);
    for (ip, site) in &mut sites {
        if site.deopts > 0 {
            site.mode = match arithmetic(*ip as usize) {
                true if patient => (site.mode + 1).min(codegen::MODE_HELPER),
                true => (site.mode + 1).clamp(codegen::MODE_MIXED, codegen::MODE_HELPER),
                false => (site.mode + 1).clamp(2, codegen::MODE_HELPER),
            };
            site.deopts = 0;
        }
    }

    let mut entry = State { stack: vec![], locals: vec![Ty::Any; num_locals] };
    for (local, param) in entry.locals[1..].iter_mut().zip(method.resolved_param_config()) {
        *local = match param.param_type {
            Some(c) if c.is_builtin_number() => Ty::Num,
            Some(c) if c.is_builtin_int() => Ty::Int,
            Some(c) if c.is_builtin_uint() => Ty::Numeric,
            Some(c) if c.is_builtin_boolean() => Ty::Bool,
            _ => Ty::Any,
        };
    }
    let states = types::analyze(ops, entry, max_stack)?;
    let layout = layout(act)?;
    // A method whose numbers keep being of the wrong kind, somewhere else each
    // time, stops guessing about them.
    let mixed = old.is_some_and(|c| c.version >= GUESSING_VERSIONS);
    let modes = |ip: usize| {
        let mode = sites.get(&(ip as u32)).map_or(0, |s: &Site| s.mode);
        match mixed {
            true if arithmetic(ip) => mode.max(codegen::MODE_MIXED),
            true if matches!(ops[ip], Op::CallMethod { .. }) => mode,
            true => mode.max(1),
            false => mode,
        }
    };
    let vtables: HashMap<usize, _> = sites
        .iter()
        .filter_map(|(ip, s)| Some((*ip as usize, act.context.avm2.jit_vtables[s.vtable? as usize])))
        .collect();
    let callees = |ip: usize| vtables.get(&ip).copied();
    let output = codegen::Gen::compile(ops, num_locals, &states, &layout, &modes, &callees, &mut |t| act.jit_return_void(t), config().mask)?;
    let address = rt::install(&output.code).ok_or("no executable memory left")?;
    if std::env::var_os("RUFFLEVITA_JIT_DUMP").is_some() {
        eprintln!("JIT: {} at {address:#x}", crate::avm2::aot::method_name(method));
        for (i, op) in ops.iter().enumerate() {
            eprintln!("  {i} @{} {op:?} {:?}", output.op_offsets[i], states[i].as_ref().map(|s| &s.locals));
        }
        for (i, word) in output.code.iter().enumerate() {
            eprintln!("JITCODE {i} {word:08x}");
        }
    }
    // `b2World.Step` goes through `exec`, which may cap its iterations.
    let calls = ops.iter().filter(|op| matches!(op, Op::CallMethod { .. })).count() as u32;
    let simple = !method.is_variadic() && !method.is_box2d_step();
    let has_switch = ops.iter().any(|op| matches!(op, Op::LookupSwitch(_)));
    Ok(Compiled {
        // SAFETY: `install` copied complete A32 code there (the address is even: ARM state).
        entry: unsafe { std::mem::transmute::<usize, unsafe extern "C" fn(*mut rt::Ctx<'static>, *mut Value<'static>, *mut usize) -> u32>(address) },
        op_addresses: if has_switch { output.op_offsets.iter().map(|o| address as u32 + o * 4).collect() } else { Box::default() },
        sites: RefCell::new(sites),
        stale: Cell::new(false),
        last: Cell::new(false),
        // Learning about calls isn't a wrong guess.
        version: old.map_or(1, |c| c.version + u8::from(!c.learned.get())),
        learned: Cell::new(false),
        num_locals,
        frame_size: num_locals + max_stack,
        fast_params: simple.then(|| method.resolved_param_config().len()),
        watching: Cell::new(old.map_or(calls * config().watch, |c| c.watching.get())),
        seen: RefCell::default(),
        tiny: simple && leaf::is_leaf(ops, num_locals + max_stack),
        leaf: Cell::new(if simple && config().leaves && leaf::is_leaf(ops, num_locals + max_stack) { leaf::BUDGET } else { 0 }),
    })
}
