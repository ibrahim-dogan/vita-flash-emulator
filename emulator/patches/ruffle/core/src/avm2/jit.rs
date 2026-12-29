//! RuffleVita: a baseline JIT for AVM2 methods, for 32-bit ARM.
//!
//! The idea (compile a method on its second call, or its first if it has a
//! loop, keep the interpreter's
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
//! - `RUFFLEVITA_JIT_BODIES=0`: inline only the tiniest methods (see `body`).
//! - `RUFFLEVITA_JIT_WATCH=n`: calls to watch per call site before inlining (default 32).
//! - `RUFFLEVITA_JIT_AOT=1`: methods with AOT code keep it.
//! - `RUFFLEVITA_JIT_LOG=1`: log every method.

mod asm;
pub(crate) mod body;
mod codegen;
mod inline;
pub(crate) mod leaf;
mod rt;
mod types;

use crate::avm2::activation::Activation;
use crate::avm2::method::Method;
use crate::avm2::object::{script_object_jit_layout as object_layout, ArrayLayout, ArrayObject, ClassObject, Object, TObject, VectorLayout};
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
const SLOW_PER_SITE: u8 = 64;
const MAX_VERSIONS: u8 = 12;
/// How often to watch a method's calls again, and how many calls to let go by
/// before the first time (8 times as many before each further one).
const MORE_ROUNDS: u8 = 3;
const FIRST_PAUSE: u32 = 2000;
const GUESSING_VERSIONS: u8 = 3;
const MAX_OPS: usize = 6000;

struct Config {
    enabled: Option<bool>,
    threshold: usize,
    max: u32,
    mask: u32,
    leaves: bool,
    watch: u32,
    bodies: bool,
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
            bodies: var("RUFFLEVITA_JIT_BODIES") != Some(0),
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
            "JIT {} compiled, {} not, {} of {} KB, {} deopts{failure}",
            COMPILED.load(Ordering::Relaxed),
            REFUSED.load(Ordering::Relaxed),
            rt::code_size() / 1024,
            rt::code_room() / 1024,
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
    array_tag: u32,
    array: Option<ArrayLayout>,
    vector_tag: u32,
    vector: Option<VectorLayout>,
    class_object_tag: u32,
    /// In a class object: its class.
    class: u32,
    /// In a class.
    super_class: u32,
    attributes: u32,
    interface_bit: u32,
    /// The classes themselves.
    number_class: u32,
    int_class: u32,
    object_class: u32,
}

/// What went wrong with the guesses at one op.
#[derive(Clone, Copy, Default)]
struct Site {
    deopts: u8,
    /// 0: guess numbers are `Number`s; 1: guess they're `Integer`s;
    /// 2: don't guess (additions etc.: see `codegen::MODE_MIXED`).
    mode: u8,
    /// It's an addition etc., where `mode` 1 has a meaning.
    arithmetic: bool,
    /// How often its guess was wrong without spoiling anything.
    slow: u8,
    /// For a call: the receivers' vtable, as an index in `Avm2::jit_vtables`.
    vtable: Option<u32>,
}

/// What a call site was seen doing.
struct Seen {
    /// The receivers' vtable; 0 if they differ or the method isn't tiny.
    vtable: usize,
    calls: u32,
}

/// A method's compiled code. This is never freed, but the machine code is once
/// it was replaced and no activation is in it.
pub struct Compiled {
    entry: unsafe extern "C" fn(*mut rt::Ctx<'static>, *mut Value<'static>, *mut usize) -> u32,
    /// The address of each op's code, for `LookupSwitch`; else empty.
    op_addresses: Box<[u32]>,
    /// Words of machine code; 0 once it's gone.
    code_len: Cell<usize>,
    /// How many activations are in it.
    active: Cell<u32>,
    sites: RefCell<HashMap<u32, Site>>,
    stale: Cell<bool>,
    /// It couldn't be compiled anew: keep this code, deopts and all.
    last: Cell<bool>,
    version: u8,
    /// It's to be replaced because of what `watch` saw.
    learned: Cell<bool>,
    /// How many more calls to watch (see `watch`).
    watching: Cell<u32>,
    /// Once it watched: how many more calls to make until it watches again.
    pause: Cell<u32>,
    /// How often it watched.
    rounds: Cell<u8>,
    /// The method's own `CallMethod`s.
    calls: u32,
    seen: RefCell<HashMap<u32, Seen>>,
    /// Whether it may be worth inlining.
    tiny: bool,
    /// Whether `body` may inline it.
    inlinable: bool,
    /// The method's ops and those of inlined bodies, if there are any: what
    /// its code's op indices refer to.
    ops: Option<Box<[Op<'static>]>>,
    pub(crate) real_ops: usize,
    pub(crate) inlined: Box<[body::Inlined<'static>]>,
    pub(crate) num_locals: usize,
    pub(crate) frame_size: usize,
    /// If a call needs nothing but its declared arguments, as many as these.
    pub(crate) fast_params: Option<usize>,
    /// How often it may still give up as a leaf method (see `leaf`); 0: it isn't one.
    pub(crate) leaf: Cell<u8>,
    /// The slots it fills, if it does nothing else (see `leaf::assignments`).
    pub(crate) assignments: Option<Box<[(u32, leaf::Source)]>>,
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

/// Like `compiled`, even if the code is about to be replaced.
fn any_compiled(method: Method<'_>) -> Option<&'static Compiled> {
    let state = method.jit_state().get();
    // SAFETY: as in `compiled`.
    (state > NEVER).then(|| unsafe { &*(state as *const Compiled) })
}

thread_local! {
    /// Replaced code that activations were still in.
    static RETIRED: RefCell<Vec<&'static Compiled>> = const { RefCell::new(Vec::new()) };
}

impl Compiled {
    /// `self` was replaced: frees its machine code, and what was retired
    /// before, as soon as nothing runs it.
    fn retire(&'static self) {
        RETIRED.with_borrow_mut(|retired| {
            retired.push(self);
            retired.retain(|c| {
                if c.active.get() == 0 {
                    // SAFETY: `execute` counts who is in it, and refuses it from now on.
                    unsafe { rt::free(c.entry as usize, c.code_len.replace(0)) };
                }
                c.code_len.get() != 0
            });
        });
    }

    /// The method's own op that `ip` is, or is inlined in.
    pub(crate) fn real_ip(&self, mut ip: usize) -> usize {
        while let Some(i) = body::find(&self.inlined, ip) {
            ip = i.parent;
        }
        ip
    }

    fn note_deopt(&self, ip: u32, op: &Op<'_>) {
        DEOPTS.fetch_add(1, Ordering::Relaxed);
        let mut sites = self.sites.borrow_mut();
        let site = sites.entry(body::site_key(&self.inlined, ip as usize)).or_default();
        site.arithmetic = matches!(op, Op::Add | Op::Subtract | Op::Multiply);
        site.deopts = site.deopts.saturating_add(1);
        if site.deopts >= DEOPTS_PER_SITE && self.version < MAX_VERSIONS && !self.last.get() {
            self.stale.set(true);
        }
    }
}

impl Compiled {
    /// Op `ip` guessed wrongly, though what follows it doesn't mind. Being
    /// slow each time isn't worth it, so it's compiled without the guess.
    fn note_slow(&self, ip: u32, op: &Op<'_>) {
        if self.stale.get() || self.last.get() || self.version >= MAX_VERSIONS {
            return;
        }
        let mut sites = self.sites.borrow_mut();
        let site = sites.entry(body::site_key(&self.inlined, ip as usize)).or_default();
        site.slow += 1;
        if site.slow >= SLOW_PER_SITE {
            site.slow = 0;
            site.arithmetic = matches!(op, Op::Add | Op::Subtract | Op::Multiply);
            site.deopts = site.deopts.max(1);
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
    let tiny = vtable.is_some_and(|v| v.get_full_method(index).and_then(|m| self::compiled(m.method)).is_some_and(|c| c.tiny || c.inlinable));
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
    if compiled.watching.get() != 0 {
        return;
    }
    // Some of its code may only get busy later (when bodies touch, say). If
    // it still makes many calls that weren't inlined, look again.
    let rounds = compiled.rounds.get();
    compiled.rounds.set(rounds + 1);
    compiled.pause.set(if rounds < MORE_ROUNDS { FIRST_PAUSE << (rounds * 3) } else { 0 });
    if compiled.last.get() || compiled.stale.get() {
        return;
    }
    let mut sites = compiled.sites.borrow_mut();
    let vtables = &mut act.context.avm2.jit_vtables;
    let mut learned = false;
    for (ip, seen) in seen.drain() {
        if seen.vtable != 0 && seen.calls >= config().watch.div_ceil(8) {
            if let Some(i) = vtables.iter().position(|v| codegen::gc_word(v) as usize == seen.vtable) {
                let site = sites.entry(ip).or_default();
                learned |= site.vtable != Some(i as u32);
                site.vtable = Some(i as u32);
            }
        }
    }
    if learned {
        compiled.learned.set(true);
        compiled.stale.set(true);
    }
}

/// Watches the calls of `compiled` once more.
#[cold]
#[inline(never)]
fn watch_again(compiled: &Compiled) {
    compiled.watching.set(compiled.calls * config().watch);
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

/// Methods with a loop are compiled right away: many a game decodes its data in
/// a method that's called once, and only ever leaves it seconds later.
fn has_loop(method: Method<'_>) -> bool {
    let ops = &method.get_verified_info().parsed_code;
    ops.iter().enumerate().any(|(ip, op)| {
        op.clone().branch_offset_mut().is_some_and(|target| *target <= ip)
    })
}

#[cold]
#[inline(never)]
fn warm_up<'gc>(act: &mut Activation<'_, 'gc>, method: Method<'gc>, state: usize) -> Result<Value<'gc>, Error<'gc>> {
    let old = (state > NEVER).then(|| unsafe { &*(state as *const Compiled) });
    if !enabled() || method.is_interpreted() {
        method.jit_state().set(NEVER);
        return act.run_actions(method);
    }
    if old.is_none() && state + 1 < config().threshold && !has_loop(method) {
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
                if !compiled.inlined.is_empty() {
                    eprintln!("JIT: {n} took in {} bodies, {} ops; {} KB", compiled.inlined.len(), compiled.ops.as_ref().map_or(0, |o| o.len() - compiled.real_ops), rt::code_size() / 1024);
                }
            }
            let compiled: &'static Compiled = Box::leak(Box::new(compiled));
            method.jit_state().set(std::ptr::from_ref(compiled) as usize);
            if let Some(old) = old {
                old.retire();
            }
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
    // Its code may have been replaced since the caller looked, by what
    // converting the arguments ran.
    if compiled.code_len.get() == 0 || !act.jit_grow_frame(compiled.frame_size) {
        return act.run_actions(method);
    }
    let (frame, sp) = act.jit_frame();
    let mut ctx = rt::Ctx {
        ret: MaybeUninit::uninit(),
        timeout_counter: act.jit_timeout_counter(),
        act: std::ptr::from_mut(act).cast(),
        ops: match &compiled.ops {
            // SAFETY: the ops' pointers are kept alive by the methods they're from.
            Some(ops) => ops.as_ptr().cast(),
            None => method.get_verified_info().parsed_code.as_ptr(),
        },
        method,
        compiled,
        result: None,
        panic: None,
    };
    // SAFETY: the code was generated for this method, and the frame has room
    // for all of its locals and operands.
    // Panics don't unwind through it (see `rt::guarded`).
    compiled.active.set(compiled.active.get() + 1);
    let status = unsafe { (compiled.entry)((&raw mut ctx).cast(), frame.cast(), sp) };
    compiled.active.set(compiled.active.get() - 1);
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
    static LISTS: std::sync::OnceLock<(u32, Option<ArrayLayout>, u32, Option<VectorLayout>)> = std::sync::OnceLock::new();
    let (array_tag, array, vector_tag, vector) = *LISTS.get_or_init(|| {
        let object: Object<'_> = ArrayObject::empty(act).into();
        let (vector, vectors) = VectorLayout::find(act);
        let vector: Object<'_> = vector.into();
        let arrays = ArrayLayout::find(act);
        if config().log {
            eprintln!("JIT: {arrays:?} {vectors:?}");
        }
        (value_words(object.into())[1], arrays, value_words(vector.into())[1], vectors)
    });
    let defs = act.avm2().class_defs();
    let (super_class, attributes, interface_bit) = crate::avm2::class::Class::JIT_LAYOUT;
    Ok(Layout {
        slots: header + object_layout::SLOTS as u32,
        vtable: header + object_layout::VTABLE as u32,
        instance_class: header + object_layout::INSTANCE_CLASS as u32,
        xml_tag: object_layout::XML_TAG,
        xml_list_tag: object_layout::XML_LIST_TAG,
        script_tag: object_layout::SCRIPT_TAG,
        array_tag,
        array: array.map(|a| ArrayLayout { tag: header + a.tag, elements: header + a.elements, len: header + a.len }),
        vector_tag,
        vector: vector.map(|v| VectorLayout {
            elements: header + v.elements,
            len: header + v.len,
            value_type: header + v.value_type,
        }),
        class_object_tag: words[1],
        class: header + ClassObject::CLASS_OFFSET as u32,
        super_class: header + super_class as u32,
        attributes: header + attributes as u32,
        interface_bit,
        number_class: gc_word(&defs.number),
        int_class: gc_word(&defs.int),
        object_class: gc_word(&defs.object),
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
    for site in sites.values_mut() {
        if site.deopts > 0 {
            site.mode = match site.arithmetic {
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
    let modes = |key: u32| {
        let mode = sites.get(&key).map_or(0, |s: &Site| s.mode);
        let ip = key as usize;
        if ip >= ops.len() {
            return mode; // In an inlined body.
        }
        match mixed {
            true if arithmetic(ip) => mode.max(codegen::MODE_MIXED),
            true if matches!(ops[ip], Op::CallMethod { .. }) => mode,
            true => mode.max(1),
            false => mode,
        }
    };
    let vtables = act.context.avm2.jit_vtables.clone();
    // What's left of the code memory is for methods that have no code yet.
    let roomy = rt::code_size() <= rt::code_room() / 4 * 3;
    let callees = |ip: usize| sites.get(&(ip as u32)).filter(|_| roomy).and_then(|s| s.vtable).map(|i| vtables[i as usize]);
    let domain = act.jit_domain();
    let output = codegen::Gen::compile(ops, num_locals, max_stack, &states, &layout, &modes, &vtables, domain, &callees, &mut |t| act.jit_return_void(t), config().mask)?;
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
        code_len: Cell::new(output.code.len()),
        active: Cell::new(0),
        sites: RefCell::new(sites),
        stale: Cell::new(false),
        last: Cell::new(false),
        // Learning about calls isn't a wrong guess.
        version: old.map_or(1, |c| c.version + u8::from(!c.learned.get())),
        learned: Cell::new(false),
        num_locals,
        frame_size: output.frame_size.max(num_locals + max_stack),
        inlinable: simple && config().bodies && method.get_verified_info().exceptions.is_empty() && body::fits(ops),
        // SAFETY: only lifetimes change; see `execute`.
        ops: (!output.ops.is_empty()).then(|| unsafe { std::mem::transmute::<Box<[Op<'gc>]>, Box<[Op<'static>]>>(output.ops.into()) }),
        real_ops: ops.len(),
        inlined: unsafe { std::mem::transmute::<Box<[body::Inlined<'gc>]>, Box<[body::Inlined<'static>]>>(output.inlined.into()) },
        fast_params: simple.then(|| method.resolved_param_config().len()),
        watching: Cell::new(old.map_or(calls * config().watch, |c| c.watching.get())),
        pause: Cell::new(old.map_or(0, |c| c.pause.get())),
        rounds: Cell::new(old.map_or(0, |c| c.rounds.get())),
        calls,
        seen: RefCell::default(),
        tiny: simple && leaf::is_leaf(ops, num_locals + max_stack),
        leaf: Cell::new(if simple && config().leaves && leaf::is_leaf(ops, num_locals + max_stack) { leaf::BUDGET } else { 0 }),
        assignments: if simple && config().leaves { leaf::assignments(ops, method.resolved_param_config().len()) } else { None },
    })
}
