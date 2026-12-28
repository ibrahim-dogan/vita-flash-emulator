//! Whole methods compiled into their callers.
//!
//! `inline.rs` handles bodies so small that a surprise can simply make the
//! call again. Here a body's ops are appended to the caller's (as "virtual"
//! ops, from `Gen::real_ops` on), with its locals moved to the end of the
//! caller's frame. They then compile like the caller's own ops: helpers find
//! operands and locals where they expect them, and a wrong guess hands the
//! rest of the body, then of the caller, to the interpreter (`rt::finish`).
//!
//! The caller's frame: its locals, its operands, `MORE_OPERANDS` for those of
//! inlined bodies, then up to `BODY_LOCALS` for their locals.

use super::codegen::*;
use super::types::{analyze, effect, State, Ty};
use super::Compiled;
use crate::avm2::aot::translate::Flow;
use crate::avm2::class::Class;
use crate::avm2::method::Method;
use crate::avm2::op::Op;
use crate::avm2::vtable::VTable;

pub const MORE_OPERANDS: usize = 32;
pub const BODY_LOCALS: usize = 48;
/// The longest body, not counting debug ops.
const MAX_BODY: usize = 64;
/// The most ops one method may take in: code memory is scarce.
const MAX_INLINED: usize = 600;
const MAX_DEPTH: usize = 4;

/// One inlined call.
pub struct Inlined<'gc> {
    /// Its body's ops are these virtual ops.
    pub first: usize,
    pub len: usize,
    /// The call: an op of the method itself, or of a body around this one.
    pub parent: usize,
    pub vtable: VTable<'gc>,
    pub index: u32,
    /// Where the body's locals are in the frame.
    pub map: Vec<u32>,
    /// How many operands are below the body's.
    pub base: usize,
    pub push_return_value: bool,
    /// The body's op that pushes `this` as a scope, if there is one.
    pub push_scope: Option<usize>,
}

impl<'gc> Inlined<'gc> {
    pub fn method(&self) -> Method<'gc> {
        self.vtable.get_full_method(self.index).expect("it was found before").method
    }
}

/// The inlined call that virtual op `ip` belongs to.
pub fn find<'a, 'gc>(inlined: &'a [Inlined<'gc>], ip: usize) -> Option<&'a Inlined<'gc>> {
    inlined.iter().find(|i| (i.first..i.first + i.len).contains(&ip))
}

/// The key in `Compiled::sites` for op `ip`: the same one however many bodies
/// come before it.
pub fn site_key(inlined: &[Inlined<'_>], ip: usize) -> u32 {
    match find(inlined, ip) {
        None => ip as u32,
        Some(i) => site_key(inlined, i.parent).wrapping_mul(1_000_003).wrapping_add((ip - i.first) as u32) | 1 << 31,
    }
}

/// `op` with its locals and branch targets moved; `None` if it can't be in an
/// inlined body.
fn moved<'gc>(op: &Op<'gc>, local: &dyn Fn(u32) -> u32, first: usize) -> Option<Op<'gc>> {
    macro_rules! branches {
        ($($name:ident)*) => {
            match *op {
                $(Op::$name { offset } => return Some(Op::$name { offset: offset + first }),)*
                _ => {}
            }
        };
    }
    branches!(Jump IfTrue IfFalse IfLt IfNotLt IfLe IfNotLe IfGt IfNotGt IfGe IfNotGe IfEq IfNotEq IfStrictEq IfNotStrictEq);
    Some(match *op {
        Op::Nop | Op::Debug { .. } | Op::DebugFile { .. } | Op::DebugLine { .. } => Op::Nop,
        // Compiled specially.
        Op::GetOuterScope { .. } | Op::ReturnVoid { .. } => Op::Nop,
        Op::ReturnValue { return_type } => returned(return_type)?,
        // Its only scope is `this` (see `push_scope`).
        Op::PushScope => Op::Pop,
        Op::GetScopeObject { index: 0 } => Op::GetLocal { index: local(0) },
        Op::GetLocal { index } => Op::GetLocal { index: local(index) },
        Op::GetLocal2 { first, second } => Op::GetLocal2 { first: local(first), second: local(second) },
        Op::GetLocalSlot { index, slot } => Op::GetLocalSlot { index: local(index), slot },
        Op::SetLocal { index } => Op::SetLocal { index: local(index) },
        Op::StoreLocal { index } => Op::StoreLocal { index: local(index) },
        Op::SetLocalGetLocal { set, get } => Op::SetLocalGetLocal { set: local(set), get: local(get) },
        Op::Kill { index } => Op::Kill { index: local(index) },
        Op::IncLocal { index } => Op::IncLocal { index: local(index) },
        Op::DecLocal { index } => Op::DecLocal { index: local(index) },
        Op::IncLocalI { index } => Op::IncLocalI { index: local(index) },
        Op::DecLocalI { index } => Op::DecLocalI { index: local(index) },
        Op::PushDouble { .. } | Op::PushShort { .. } | Op::PushInt { .. } | Op::PushUint { .. } | Op::PushTrue | Op::PushFalse
        | Op::PushNull | Op::PushUndefined | Op::PushString { .. } | Op::Pop | Op::Dup | Op::Swap | Op::GetScriptGlobals { .. }
        | Op::GetSlot { .. } | Op::SetSlot { .. } | Op::SetSlotNoCoerce { .. } | Op::Add | Op::Subtract | Op::Multiply | Op::Divide
        | Op::Modulo | Op::Negate | Op::Increment | Op::Decrement | Op::AddI | Op::SubtractI | Op::MultiplyI | Op::IncrementI
        | Op::DecrementI | Op::NegateI | Op::BitAnd | Op::BitOr | Op::BitXor | Op::BitNot | Op::LShift | Op::RShift | Op::URShift
        | Op::LessThan | Op::LessEquals | Op::GreaterThan | Op::GreaterEquals | Op::Equals | Op::StrictEquals | Op::Not
        | Op::CoerceA | Op::CoerceB | Op::CoerceD | Op::CoerceI | Op::CoerceU | Op::Coerce { .. } | Op::IsTypeLate
        | Op::AsTypeLate | Op::IsType { .. } | Op::AsType { .. } | Op::CallMethod { .. } | Op::CallNative { .. }
        | Op::ConstructSlot { .. } | Op::Throw => *op,
        _ => return None,
    })
}

/// The op that turns a returned value into a `return_type`.
fn returned<'gc>(return_type: Option<Class<'gc>>) -> Option<Op<'gc>> {
    Some(match return_type {
        None => Op::Nop,
        Some(c) if c.is_builtin_number() => Op::CoerceD,
        Some(c) if c.is_builtin_int() => Op::CoerceI,
        Some(c) if c.is_builtin_uint() => Op::CoerceU,
        Some(c) if c.is_builtin_boolean() => Op::CoerceB,
        Some(c) if c.is_builtin_void() => return None,
        Some(class) => Op::Coerce { class },
    })
}

fn writes_local(op: &Op<'_>, k: u32) -> bool {
    match *op {
        Op::SetLocal { index } | Op::StoreLocal { index } | Op::Kill { index } | Op::IncLocal { index } | Op::DecLocal { index }
        | Op::IncLocalI { index } | Op::DecLocalI { index } => index == k,
        Op::SetLocalGetLocal { set, .. } => set == k,
        _ => false,
    }
}

/// Whether a method with these ops may be inlined.
pub fn fits(ops: &[Op<'_>]) -> bool {
    let nop = |op: &&Op<'_>| !matches!(op, Op::Nop | Op::Debug { .. } | Op::DebugFile { .. } | Op::DebugLine { .. });
    let scopes = ops.iter().filter(|op| matches!(op, Op::PushScope)).count();
    let this_first = {
        let mut start = ops.iter().filter(nop);
        matches!((start.next(), start.next()), (Some(Op::GetLocal { index: 0 }), Some(Op::PushScope)))
    };
    ops.iter().filter(nop).count() <= MAX_BODY
        && ops.iter().all(|op| moved(op, &|k| k, 0).is_some())
        && (scopes == 0 && !ops.iter().any(|op| matches!(op, Op::GetScopeObject { .. }))
            || scopes == 1 && this_first && !ops.iter().any(|op| writes_local(op, 0)))
}

/// What to go back to if a body turns out not to compile.
struct Mark {
    asm: (usize, usize, Option<&'static str>),
    ools: usize,
    state: Snapshot,
    used: Vec<u32>,
    pre: Snapshot,
    ops: usize,
    inlined: usize,
    next_local: usize,
    ip: usize,
}

impl<'gc> Gen<'_, 'gc> {
    /// What's known about op `ip`'s guesses, from this method and, in an
    /// inlined body, from that method's own code.
    pub(super) fn site_mode(&self, ip: usize) -> u8 {
        let Some(i) = find(&self.inlined, ip) else { return (self.modes)(ip as u32) };
        let theirs = super::any_compiled(i.method())
            .and_then(|c| c.sites.borrow().get(&((ip - i.first) as u32)).map(|s| s.mode))
            .unwrap_or(0);
        theirs.max((self.modes)(site_key(&self.inlined, ip)))
    }

    /// The vtable that the receivers of the call `ip` are expected to have.
    pub(super) fn callee_at(&self, ip: usize, receiver: Ent) -> Option<VTable<'gc>> {
        let Some(i) = find(&self.inlined, ip) else { return (self.callees)(ip) };
        let method = i.method();
        if receiver.kind == Kind::Local(i.map[0]) && !method.get_verified_info().parsed_code.iter().any(|op| writes_local(op, 0)) {
            return Some(i.vtable);
        }
        let site = super::any_compiled(method)?.sites.borrow().get(&((ip - i.first) as u32))?.vtable?;
        self.vtables.get(site as usize).copied()
    }

    /// Compiles the called method in place of the current `CallMethod`. If it
    /// can't, returns false and has changed nothing.
    pub(super) fn inline_method(&mut self, vtable: VTable<'gc>, index: u32, num_args: u32, push_return_value: bool) -> bool {
        let mark = Mark {
            asm: self.asm.mark(),
            ools: self.ools.len(),
            state: self.snapshot(),
            used: self.used.clone(),
            pre: self.pre.clone(),
            ops: self.ops.len(),
            inlined: self.inlined.len(),
            next_local: self.next_local,
            ip: self.ip,
        };
        let done = self.try_inline(vtable, index, num_args as usize, push_return_value);
        self.ip = mark.ip;
        self.next_local = mark.next_local;
        if done.is_some() && self.asm.failed.is_none() {
            return true;
        }
        self.asm.rewind(mark.asm);
        self.ools.truncate(mark.ools);
        self.stack = mark.state.stack;
        self.types = mark.state.types;
        self.cache = mark.state.cache;
        self.used = mark.used;
        self.pre = mark.pre;
        self.ops.truncate(mark.ops);
        self.op_labels.truncate(mark.ops);
        self.inlined.truncate(mark.inlined);
        self.slow = None;
        self.pins_f = 0;
        self.pins_i = 0;
        false
    }

    fn try_inline(&mut self, vtable: VTable<'gc>, index: u32, num_args: usize, push_return_value: bool) -> Option<()> {
        let callee = vtable.get_full_method(index)?;
        let method = callee.method;
        let compiled: &Compiled = super::any_compiled(method)?;
        let params = method.resolved_param_config();
        let body = method.body()?;
        let base = self.stack.len() - 1 - num_args;
        let (num_locals, max_stack) = (body.num_locals as usize, body.max_stack as usize);
        let ops: &[Op<'gc>] = &method.get_verified_info().parsed_code;
        let first = self.ops.len();
        if !compiled.inlinable
            || self.types.len() == self.num_locals
            || params.len() != num_args
            || base + max_stack + 2 > self.room
            || first - self.real_ops + ops.len() > MAX_INLINED
        {
            return None;
        }
        let (mut ip, mut depth) = (self.ip, 1);
        while let Some(i) = find(&self.inlined, ip) {
            depth += 1;
            ip = i.parent;
            if depth > MAX_DEPTH || i.method() == method {
                return None;
            }
        }

        // Until the arguments are checked, the slow path makes the whole call.
        let arguments = self.stack.clone();
        self.materialise_all();
        self.pre = self.snapshot();
        self.check_vtable(base, vtable);
        for (i, param) in params.iter().enumerate() {
            self.reserve();
            let e = self.stack[base + 1 + i];
            self.stack[base + 1 + i] = self.parameter(e, param.param_type)?;
        }

        let first_local = self.next_local;
        let mut map = vec![];
        for k in 0..num_locals {
            self.reserve();
            let argument = (k <= num_args).then(|| self.stack[base + k]);
            if let (Some(Ent { kind: Kind::Home(_), ty }), Some(Ent { kind: Kind::Local(j), .. })) = (argument, arguments.get(base + k).copied()) {
                if k <= num_args && !ops.iter().any(|op| writes_local(op, k as u32)) {
                    // The caller's local can serve as the body's.
                    if self.types[j as usize] == Ty::Any {
                        self.types[j as usize] = ty;
                    }
                    map.push(j);
                    continue;
                }
            }
            let local = self.next_local;
            if local >= self.types.len() {
                return None;
            }
            self.next_local += 1;
            self.last_local = self.last_local.max(self.next_local);
            self.set_local(local as u32, argument.unwrap_or(Ent { kind: Kind::Const([TAG_UNDEFINED, 0, 0, 0]), ty: Ty::Any }));
            map.push(local as u32);
        }
        self.stack.truncate(base);

        let call = self.ip;
        let call_slow = self.slow.take();
        let call_pre = self.pre.clone();
        let result = self.body(Inlined {
            first,
            len: ops.len(),
            parent: call,
            vtable,
            index,
            map,
            base,
            push_return_value,
            push_scope: ops.iter().position(|op| matches!(op, Op::PushScope)),
        }, ops, max_stack)?;
        self.ip = call;
        self.slow = call_slow;
        self.pre = call_pre;

        if push_return_value {
            if matches!(result.kind, Kind::Local(l) if l as usize >= first_local) {
                self.stack[base] = self.cached(result);
                if matches!(self.stack[base].kind, Kind::Local(_)) {
                    self.materialise(base);
                }
            }
            // A constant is only right for this method, not for one that the
            // slow path may call.
            if matches!(self.stack[base].kind, Kind::Const(_)) {
                self.materialise(base);
            }
            if self.site_mode(call) == 1 {
                // The type was guessed wrongly before.
                self.materialise(base);
                self.stack[base].ty = Ty::Any;
            }
        }
        for l in first_local..self.next_local {
            self.types[l] = Ty::Any;
            self.cache[l] = Cache::None;
        }
        Some(())
    }

    /// `e` as a parameter of type `class`; other values than the usual ones
    /// take the slow path.
    fn parameter(&mut self, e: Ent, class: Option<Class<'gc>>) -> Option<Ent> {
        let checked = match class {
            Some(c) if c.is_builtin_int() => (Ty::Small, TAG_INTEGER),
            Some(c) if c.is_builtin_boolean() => (Ty::Bool, TAG_BOOL),
            _ => return self.typed(e, class),
        };
        if e.ty != Ty::Any || matches!(e.kind, Kind::Const(_)) {
            return self.typed(e, class);
        }
        let slow = self.slow();
        let (base, off) = self.mem_of(e)?;
        self.cmp_tag(base, off, checked.1);
        self.asm.b(super::asm::Cond::Ne, slow);
        Some(Ent { ty: checked.0, ..e })
    }

    /// Compiles the body `i`. Returns the result, which is operand `i.base`
    /// if the call wants it.
    fn body(&mut self, i: Inlined<'gc>, ops: &[Op<'gc>], max_stack: usize) -> Option<Ent> {
        let (first, base, push) = (i.first, i.base, i.push_return_value);
        let map = i.map.clone();
        let outer = i.vtable.get_full_method(i.index)?.scope();
        let entry_types = self.types.clone();
        let entry = State { stack: vec![], locals: map.iter().map(|l| self.types[*l as usize]).collect() };
        let states = analyze(ops, entry, max_stack).ok()?;
        let mut is_target = vec![false; ops.len()];
        for (op, _) in ops.iter().zip(&states).filter(|(_, s)| s.is_some()) {
            for t in effect(op).ok()?.3 {
                is_target[t] = true;
            }
        }
        for op in ops {
            if let Op::CallNative { method, .. } = op {
                // Others may ask who called them.
                if crate::avm2::aot::known_native(*method).is_none() && outer.domain() != self.domain {
                    return None;
                }
            }
            self.ops.push(moved(op, &|k| map[k as usize], first)?);
            let label = self.asm.label();
            self.op_labels.push(label);
        }
        self.inlined.push(i);

        let end = self.asm.label();
        let last = states.iter().rposition(Option::is_some)?;
        // The type of what returns that branched to `end` left there.
        let mut branched: Option<Ty> = None;
        let mut falls_through = true;
        let mut returned_last = false;
        for (n, op) in ops.iter().enumerate() {
            let Some(state) = &states[n] else {
                falls_through = false;
                continue;
            };
            self.ip = first + n;
            if is_target[n] || !falls_through {
                if falls_through {
                    self.pins_f = 0;
                    self.pins_i = 0;
                    self.materialise_all();
                }
                self.types.clone_from(&entry_types);
                for (l, ty) in map.iter().zip(&state.locals) {
                    self.types[*l as usize] = *ty;
                }
                self.cache.fill(Cache::None);
                self.stack.truncate(base);
                for ty in &state.stack {
                    let home = self.home(self.stack.len());
                    self.push(Kind::Home(home), *ty);
                }
            }
            let label = self.op_labels[first + n];
            self.asm.bind(label);
            let moved = self.ops[first + n];
            match *op {
                Op::GetOuterScope { index } => {
                    let words = value_words(outer.get_unchecked(index).values());
                    if words[0] != TAG_OBJECT {
                        return None;
                    }
                    self.push(Kind::Const([TAG_OBJECT, words[1], words[2], 0]), Ty::Obj);
                }
                Op::ReturnVoid { return_type } => {
                    let words = value_words((self.void_value)(return_type));
                    self.push(Kind::Const(words), Ty::Any);
                }
                _ => self.op(&moved, &effect(&moved).ok()?).ok()?,
            }
            if matches!(op, Op::ReturnVoid { .. } | Op::ReturnValue { .. }) {
                self.pins_f = 0;
                self.pins_i = 0;
                let result = self.pop();
                self.stack.truncate(base);
                if push {
                    self.place(result);
                }
                returned_last = n == last;
                if !returned_last || branched.is_some() {
                    if push {
                        self.materialise(base);
                    }
                    let ty = result.ty;
                    branched = Some(branched.map_or(ty, |t| if t == ty { t } else { Ty::Any }));
                    if !returned_last {
                        self.asm.b(super::asm::Cond::Al, end);
                    }
                }
                falls_through = false;
            } else {
                falls_through = matches!(effect(op).ok()?.2, Flow::Next | Flow::Branch);
                let depth = states.get(n + 1).and_then(Option::as_ref).map_or(0, |s| s.stack.len());
                if falls_through && self.stack.len() != base + depth {
                    return None;
                }
            }
        }
        if let Some(ty) = branched {
            self.asm.bind(end);
            self.types = entry_types;
            self.cache.fill(Cache::None);
            self.stack.truncate(base);
            if push {
                let home = self.home(base);
                self.push(Kind::Home(home), ty);
            }
        } else if !returned_last {
            return None; // It never returns.
        }
        Some(if push { self.stack[base] } else { Ent { kind: Kind::Const([TAG_UNDEFINED, 0, 0, 0]), ty: Ty::Any } })
    }
}
