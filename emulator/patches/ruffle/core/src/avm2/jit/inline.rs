//! Tiny methods compiled into their callers.
//!
//! A call site learns which class's method it calls (see `rt::learn`). If
//! that method is tiny, its body replaces the call, behind a check that the
//! receiver's vtable is still that one. The method's locals are the call's
//! receiver and arguments, which are where they were on the operand stack.
//!
//! Anything unexpected goes to the call's slow path, which makes the whole
//! call again in the usual way. So a body may only write slots if doing it all
//! once more gives the same result: see `Effects`.

use super::asm::{Cond, Dp, LR};
use super::codegen::*;
use super::types::Ty;
use crate::avm2::class::Class;
use crate::avm2::op::Op;
use crate::avm2::vtable::VTable;

const MAX_DEPTH: u32 = 2;

/// What an inlined body did to slots, in order.
#[derive(Default)]
struct Effects {
    reads: Vec<u32>,
    /// The slot, and whether the value was just read from the same slot (of
    /// another object, usually).
    writes: Vec<(u32, bool)>,
    /// Whether anything that may give up came after a write.
    more_after_write: bool,
}

impl Effects {
    /// Whether giving up halfway and making the call again is harmless.
    fn repeatable(&self) -> bool {
        self.writes.len() <= 1 && !self.more_after_write
            || self.writes.iter().all(|&(slot, copied)| {
                self.writes.iter().filter(|w| w.0 == slot).count() == 1
                    && self.reads.iter().filter(|r| **r == slot).count() == usize::from(copied)
            })
    }
}

impl<'gc> Gen<'_, 'gc> {
    /// Compiles the method called by the current `CallMethod` in its place.
    pub(super) fn inline_call(&mut self, index: u32, num_args: u32, push_return_value: bool) -> bool {
        let receiver = self.stack[self.stack.len() - 1 - num_args as usize];
        let Some(vtable) = self.callee_at(self.ip, receiver) else { return false };
        if self.site_mode(self.ip) > 1 {
            return false;
        }
        let asm = self.asm.mark();
        let ools = self.ools.len();
        let before = self.snapshot();
        let used = self.used.clone();

        // The slow path finds all operands in the frame, whatever happens to
        // the registers here.
        self.materialise_all();
        let in_frame = self.snapshot();
        let pre = std::mem::replace(&mut self.pre, in_frame);
        self.inlining = true;
        let base = self.stack.len() - 1 - num_args as usize;
        let mut effects = Effects::default();
        self.check_vtable(base, vtable);
        let result = self.inline_body(vtable, index, base, 0, &mut effects);
        self.inlining = false;

        match result {
            Some(result) if effects.repeatable() && self.asm.failed.is_none() => {
                self.stack.truncate(base);
                if push_return_value {
                    self.place(result);
                    if matches!(self.stack[base].kind, Kind::Const(_)) {
                        // Only for this method: the slow path may call another one.
                        self.materialise(base);
                    }
                    if self.site_mode(self.ip) == 1 {
                        // The type was guessed wrongly before.
                        self.materialise(base);
                        self.stack[base].ty = Ty::Any;
                    }
                }
                true
            }
            _ => {
                self.asm.rewind(asm);
                self.ools.truncate(ools);
                self.stack = before.stack;
                self.types = before.types;
                self.cache = before.cache;
                self.used = used;
                self.pre = pre;
                self.slow = None;
                self.pins_f = 0;
                self.pins_i = 0;
                self.inline_method(vtable, index, num_args, push_return_value)
            }
        }
    }

    pub(super) fn check_vtable(&mut self, receiver: usize, vtable: VTable<'gc>) {
        let slow = self.slow();
        let e = self.stack[receiver];
        let (base, off) = self.mem_of(e).expect("operands are in the frame");
        if e.ty != Ty::Obj {
            self.cmp_tag(base, off, TAG_OBJECT);
            self.asm.b(Cond::Ne, slow);
        }
        self.asm.ldr(0, base, off + 8);
        self.asm.ldr(0, 0, self.layout.vtable);
        self.asm.mov_imm(LR, gc_word(&vtable));
        self.asm.dp(Dp::Cmp, 0, 0, LR);
        self.asm.b(Cond::Ne, slow);
        self.stack[receiver].ty = Ty::Obj;
    }

    /// Pushes the result of a body whose operands are gone.
    pub(super) fn place(&mut self, e: Ent) {
        let home = self.home(self.stack.len());
        match e.kind {
            // It's in the part of the frame that's now free.
            Kind::Home(_) | Kind::Ref(FRAME, _) => {
                self.store_frame(e, home, false);
                self.push(Kind::Home(home), e.ty);
            }
            _ => self.stack.push(e),
        }
    }

    /// Local `k` of the body whose receiver is operand `base`.
    fn body_local(&self, base: usize, k: u32) -> Ent {
        let e = self.stack[base + k as usize];
        match e.kind {
            Kind::Home(home) => Ent { kind: Kind::Ref(FRAME, home * 16), ty: e.ty },
            _ => e,
        }
    }

    /// `e` as a parameter or result of type `class`, if that takes no
    /// more than a check.
    pub(super) fn typed(&mut self, e: Ent, class: Option<Class<'gc>>) -> Option<Ent> {
        let Some(class) = class else { return Some(e) };
        if class.is_builtin_number() {
            if e.ty == Ty::Num {
                return Some(e);
            }
            if !may_be_number(e) {
                return None;
            }
            let d = self.to_f64(e, false);
            return Some(Ent { kind: Kind::F(d), ty: Ty::Num });
        }
        if class.is_builtin_int() {
            return e.ty.is_int().then_some(e);
        }
        if class.is_builtin_boolean() {
            return (e.ty == Ty::Bool).then_some(e);
        }
        if class.is_builtin_uint() || class.is_builtin_void() || !is_object_like(e) || matches!(e.kind, Kind::Const(_)) {
            return None;
        }
        let slow = self.slow();
        let (base, off) = self.mem_of(e)?;
        if e.ty != Ty::Obj {
            self.cmp_tag(base, off, TAG_OBJECT);
            self.asm.b(Cond::Ne, slow);
        }
        self.asm.ldr(0, base, off + 8);
        self.asm.ldr(0, 0, self.layout.instance_class);
        self.asm.mov_imm(LR, gc_word(&class));
        self.asm.dp(Dp::Cmp, 0, 0, LR);
        self.asm.b(Cond::Ne, slow);
        Some(Ent { ty: Ty::Obj, ..e })
    }

    /// Compiles method `index` of `vtable`, whose receiver and arguments are
    /// the operands from `base` on. Returns its result.
    fn inline_body(&mut self, vtable: VTable<'gc>, index: u32, base: usize, depth: u32, effects: &mut Effects) -> Option<Ent> {
        let callee = vtable.get_full_method(index)?;
        let method = callee.method;
        // Compiled means that it's bytecode, verified and resolved.
        if !super::compiled(method).is_some_and(|c| c.tiny) {
            return None;
        }
        let params = method.resolved_param_config();
        if depth > MAX_DEPTH || base + 1 + params.len() != self.stack.len() {
            return None;
        }
        let ops: &[Op<'gc>] = &method.get_verified_info().parsed_code;
        for (i, param) in params.iter().enumerate() {
            self.reserve();
            let e = self.stack[base + 1 + i];
            self.stack[base + 1 + i] = self.typed(e, param.param_type)?;
        }
        if let Some(result) = self.either(ops, base) {
            return result;
        }

        let num_locals = params.len() as u32 + 1;
        let known = |k: u32| (k < num_locals).then_some(k);
        let mut last_read = None;
        for op in ops {
            let room = if self.types.len() > self.num_locals { self.room } else { base + 40 };
            if self.stack.len() + 2 > room {
                return None; // The frame's end, or see `ROOM_AFTER_FRAME`.
            }
            self.reserve();
            let read = last_read.take();
            effects.more_after_write |= !effects.writes.is_empty()
                && !matches!(op, Op::ReturnVoid { .. } | Op::Nop | Op::Debug { .. } | Op::DebugFile { .. } | Op::DebugLine { .. });
            match *op {
                Op::GetLocal { index } => {
                    let e = self.body_local(base, known(index)?);
                    self.stack.push(e);
                }
                Op::GetLocal2 { first, second } => {
                    for k in [first, second] {
                        let e = self.body_local(base, known(k)?);
                        self.stack.push(e);
                    }
                }
                Op::GetLocalSlot { index, slot } => {
                    let e = self.body_local(base, known(index)?);
                    if !is_object_like(e) {
                        return None;
                    }
                    self.get_slot(e, slot);
                    effects.reads.push(slot);
                    last_read = Some(slot);
                }
                Op::GetSlot { index } => {
                    let e = self.pop();
                    if !is_object_like(e) {
                        return None;
                    }
                    self.get_slot(e, index);
                    effects.reads.push(index);
                    last_read = Some(index);
                }
                Op::GetOuterScope { index } => {
                    let words = value_words(callee.scope().get_unchecked(index).values());
                    if words[0] != TAG_OBJECT {
                        return None;
                    }
                    self.push(Kind::Const([TAG_OBJECT, words[1], words[2], 0]), Ty::Obj);
                }
                Op::SetSlotNoCoerce { index } => {
                    if !is_object_like(self.stack[self.stack.len() - 2]) || !self.set_slot(index) {
                        return None;
                    }
                    effects.writes.push((index, read == Some(index)));
                }
                // Only for ops that aren't supported here.
                Op::PushScope => {
                    let e = self.pop();
                    if e.ty != Ty::Obj {
                        return None;
                    }
                }
                Op::CallMethod { index, num_args, push_return_value } => {
                    let receiver = self.stack.len().checked_sub(1 + num_args as usize)?;
                    if self.stack[receiver].kind != self.body_local(base, 0).kind {
                        return None;
                    }
                    let result = self.inline_body(vtable, index, receiver, depth + 1, effects)?;
                    self.stack.truncate(receiver);
                    if push_return_value {
                        self.place(result);
                    }
                }
                Op::ReturnValue { return_type } => {
                    let e = self.pop();
                    return self.typed(e, return_type);
                }
                Op::ReturnVoid { return_type } => {
                    return return_type
                        .is_none_or(|t| t.is_builtin_void())
                        .then_some(Ent { kind: Kind::Const([TAG_UNDEFINED, 0, 0, 0]), ty: Ty::Any });
                }
                Op::Nop
                | Op::Debug { .. }
                | Op::DebugFile { .. }
                | Op::DebugLine { .. }
                | Op::PushDouble { .. }
                | Op::PushShort { .. }
                | Op::PushInt { .. }
                | Op::PushTrue
                | Op::PushFalse
                | Op::PushNull
                | Op::GetScriptGlobals { .. }
                | Op::Add
                | Op::Subtract
                | Op::Multiply
                | Op::Negate => {
                    if !self.inline(op) {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        None
    }

    /// `return a > b ? a : b;` and the like. `None`: it's something else;
    /// `Some(None)`: it can't be inlined.
    fn either(&mut self, ops: &[Op<'gc>], base: usize) -> Option<Option<Ent>> {
        let [Op::GetLocal2 { first, second }, test, Op::GetLocal { index: x }, Op::Jump { offset: 5 }, Op::GetLocal { index: y }, Op::ReturnValue { return_type }] =
            ops
        else {
            return None;
        };
        // The conditions are false for NaN; `then` is the value if they hold.
        let (cond, then, other) = match test {
            Op::IfNotGt { offset: 4 } => (Cond::Gt, x, y),
            Op::IfNotLt { offset: 4 } => (Cond::Mi, x, y),
            Op::IfNotGe { offset: 4 } => (Cond::Ge, x, y),
            Op::IfNotLe { offset: 4 } => (Cond::Ls, x, y),
            Op::IfGt { offset: 4 } => (Cond::Gt, y, x),
            Op::IfLt { offset: 4 } => (Cond::Mi, y, x),
            Op::IfGe { offset: 4 } => (Cond::Ge, y, x),
            Op::IfLe { offset: 4 } => (Cond::Ls, y, x),
            _ => return None,
        };
        if first == second || ![first, second].contains(&then) || ![first, second].contains(&other) {
            return None;
        }
        self.reserve();
        let (a, b) = (self.body_local(base, *first), self.body_local(base, *second));
        // Without a guess the result's type isn't known.
        if self.site_mode(self.ip) != 0 && (a.ty != Ty::Num || b.ty != Ty::Num) || !may_be_number(a) || !may_be_number(b) {
            return Some(None);
        }
        if a.ty.is_int() != b.ty.is_int() || a.ty.is_int() {
            return Some(None);
        }
        let (da, db) = (self.to_f64(a, a.ty != Ty::Num), self.to_f64(b, b.ty != Ty::Num));
        let d = self.alloc_f();
        let pick = |k| if k == first { da } else { db };
        let done = self.asm.label();
        self.asm.vcmp(da, db);
        self.asm.vmrs();
        self.asm.vmov(d, pick(then));
        self.asm.b(cond, done);
        self.asm.vmov(d, pick(other));
        self.asm.bind(done);
        Some(self.typed(Ent { kind: Kind::F(d), ty: Ty::Num }, *return_type))
    }
}
