//! Calls of tiny methods (`b2Math.b2Max`, `Vec2.Set`, getters...) without an
//! activation: setting one up costs many times what such a method does.
//!
//! A leaf method only reads and writes locals and slots, calculates with
//! numbers, jumps forwards and calls other leaf methods. Anything out of the
//! ordinary (a null, a string, a conversion...) gives up. Slot writes wait
//! until the end, so giving up leaves no trace and the call is simply made the
//! usual way.

use super::compiled;
use crate::avm2::class::Class;
use crate::avm2::method::Method;
use crate::avm2::object::{Object, TObject};
use crate::avm2::op::Op;
use crate::avm2::scope::ScopeChain;
use crate::avm2::value::Value;
use gc_arena::{Gc, Mutation};
use std::mem::MaybeUninit;

/// Locals and operands of a leaf method.
const FRAME: usize = 16;
const MAX_LEAF_OPS: usize = 40;
const MAX_WRITES: usize = 8;
const MAX_DEPTH: u32 = 3;
/// A leaf that gave up this often is called the usual way from then on.
pub const BUDGET: u8 = 32;

pub fn is_leaf(ops: &[Op<'_>], frame_size: usize) -> bool {
    ops.len() <= MAX_LEAF_OPS
        && frame_size <= FRAME
        && ops.iter().enumerate().all(|(ip, op)| match op {
            Op::Nop
            | Op::Debug { .. }
            | Op::DebugFile { .. }
            | Op::DebugLine { .. }
            | Op::GetLocal { .. }
            | Op::GetLocal2 { .. }
            | Op::GetLocalSlot { .. }
            | Op::GetSlot { .. }
            | Op::GetOuterScope { .. }
            | Op::SetSlotNoCoerce { .. }
            | Op::SetLocal { .. }
            | Op::StoreLocal { .. }
            | Op::SetLocalGetLocal { .. }
            | Op::PushDouble { .. }
            | Op::PushShort { .. }
            | Op::PushInt { .. }
            | Op::PushTrue
            | Op::PushFalse
            | Op::PushNull
            | Op::PushScope
            | Op::Pop
            | Op::Add
            | Op::Subtract
            | Op::Multiply
            | Op::Negate
            | Op::Equals
            | Op::CallMethod { .. }
            | Op::ReturnValue { .. } => true,
            Op::ReturnVoid { return_type } => return_type.is_none_or(|t| t.is_builtin_void()),
            Op::Jump { offset }
            | Op::IfTrue { offset }
            | Op::IfFalse { offset }
            | Op::IfLt { offset }
            | Op::IfNotLt { offset }
            | Op::IfLe { offset }
            | Op::IfNotLe { offset }
            | Op::IfGt { offset }
            | Op::IfNotGt { offset }
            | Op::IfGe { offset }
            | Op::IfNotGe { offset }
            | Op::IfEq { offset }
            | Op::IfNotEq { offset } => *offset > ip,
            _ => false,
        })
}

/// What a method that only fills slots of `this` puts into one of them.
#[derive(Clone, Copy)]
pub enum Source {
    /// An argument, coerced to the type of its parameter.
    Param(usize),
    Number(f64),
    Int(i32),
    Bool(bool),
    Null,
}

/// The slots of `this` that a method with `params` parameters fills, if that's
/// all it does, as most constructors of small objects do.
pub fn assignments(ops: &[Op<'_>], params: usize) -> Option<Box<[(u32, Source)]>> {
    if ops.len() > MAX_LEAF_OPS {
        return None;
    }
    let (mut stack, mut list) = (Vec::new(), Vec::new());
    for op in ops {
        match *op {
            Op::Nop | Op::Debug { .. } | Op::DebugFile { .. } | Op::DebugLine { .. } => {}
            Op::GetLocal { index } => stack.push(Source::Param(index as usize)),
            Op::GetLocal2 { first, second } => {
                stack.push(Source::Param(first as usize));
                stack.push(Source::Param(second as usize));
            }
            Op::PushDouble { value } => stack.push(Source::Number(value)),
            Op::PushShort { value } => stack.push(Source::Int(value.into())),
            Op::PushInt { value } => stack.push(Source::Int(value)),
            Op::PushTrue => stack.push(Source::Bool(true)),
            Op::PushFalse => stack.push(Source::Bool(false)),
            Op::PushNull => stack.push(Source::Null),
            // (Local 0 is `this`.)
            Op::PushScope | Op::Pop => {
                let Source::Param(0) = stack.pop()? else { return None };
            }
            Op::SetSlotNoCoerce { index } => {
                let value = match stack.pop()? {
                    Source::Param(local) if local == 0 || local > params => return None,
                    Source::Param(local) => Source::Param(local - 1),
                    value => value,
                };
                let Source::Param(0) = stack.pop()? else { return None };
                list.push((index, value));
            }
            Op::ReturnVoid { return_type } if return_type.is_none_or(|t| t.is_builtin_void()) => {
                // An argument that isn't used still has to be coerced, which may throw.
                let used = |i| list.iter().any(|&(_, source)| matches!(source, Source::Param(p) if p == i));
                return (0..params).all(used).then(|| list.into());
            }
            _ => return None,
        }
    }
    None
}

/// Runs a method made of `list` on its new `this`. `None`, with nothing done
/// that matters, if an argument needs a real conversion.
#[inline(always)]
pub fn assign<'gc>(
    mc: &Mutation<'gc>,
    list: &[(u32, Source)],
    method: Method<'gc>,
    this: Object<'gc>,
    arg: impl Fn(usize) -> Value<'gc>,
) -> Option<()> {
    let params = method.resolved_param_config();
    for &(slot, source) in list {
        let value = match source {
            Source::Param(i) => coerce(arg(i), params[i].param_type)?,
            Source::Number(value) => Value::Number(value),
            Source::Int(value) => value.into(),
            Source::Bool(value) => Value::Bool(value),
            Source::Null => Value::Null,
        };
        this.set_slot_no_coerce(slot, value, mc);
    }
    Some(())
}

/// Slot writes that haven't been made yet.
struct Writes<'gc> {
    len: usize,
    list: [MaybeUninit<(Object<'gc>, u32, Value<'gc>)>; MAX_WRITES],
}

impl<'gc> Writes<'gc> {
    fn made(&self) -> impl DoubleEndedIterator<Item = &(Object<'gc>, u32, Value<'gc>)> {
        // SAFETY: the first `len` are initialized.
        self.list[..self.len].iter().map(|w| unsafe { w.assume_init_ref() })
    }

    #[inline(always)]
    fn read(&self, object: Object<'gc>, slot: u32) -> Value<'gc> {
        if self.len != 0 {
            let written = self.made().rev().find(|w| w.1 == slot && Gc::ptr_eq(w.0.gc_base(), object.gc_base()));
            if let Some(written) = written {
                return written.2;
            }
        }
        object.get_slot(slot)
    }

    #[inline(always)]
    fn write(&mut self, object: Object<'gc>, slot: u32, value: Value<'gc>) -> Option<()> {
        self.list.get_mut(self.len)?.write((object, slot, value));
        self.len += 1;
        Some(())
    }
}

#[inline(always)]
fn coerce<'gc>(value: Value<'gc>, class: Option<Class<'gc>>) -> Option<Value<'gc>> {
    let Some(class) = class else { return Some(value) };
    match value {
        Value::Number(_) if class.is_builtin_number() => Some(value),
        Value::Integer(_) if class.is_builtin_int() => Some(value),
        Value::Integer(n) if class.is_builtin_number() => Some(Value::Number(n.into())),
        Value::Bool(_) if class.is_builtin_boolean() => Some(value),
        Value::Object(o) if o.instance_class() == class => Some(value),
        _ => None,
    }
}

#[inline(always)]
fn number(value: Value<'_>) -> Option<f64> {
    match value {
        Value::Number(n) => Some(n),
        Value::Integer(n) => Some(n.into()),
        _ => None,
    }
}

/// Calls `method`, whose code is a leaf with `num_locals` locals, if nothing
/// unusual happens.
#[inline(always)]
pub fn call<'gc>(
    mc: &Mutation<'gc>,
    method: Method<'gc>,
    scope: impl Fn() -> ScopeChain<'gc>,
    num_locals: usize,
    receiver: Value<'gc>,
    arg: impl Fn(usize) -> Value<'gc>,
) -> Option<Value<'gc>> {
    let mut writes = Writes { len: 0, list: [const { MaybeUninit::uninit() }; MAX_WRITES] };
    let result = run(method, scope, num_locals, receiver, arg, &mut writes, 0)?;
    for (object, slot, value) in writes.made() {
        object.set_slot_no_coerce(*slot, *value, mc);
    }
    Some(result)
}

/// `run` for a call made by a leaf.
#[inline(never)]
fn nested<'gc>(
    receiver: Value<'gc>,
    index: u32,
    args: &[MaybeUninit<Value<'gc>>],
    writes: &mut Writes<'gc>,
    depth: u32,
) -> Option<Value<'gc>> {
    let Value::Object(object) = receiver else { return None };
    if depth >= MAX_DEPTH || object.get_bound_method(index).is_some() {
        return None;
    }
    let callee = object.vtable().get_full_method(index)?;
    let code = compiled(callee.method)?;
    if code.leaf.get() == 0 || code.fast_params != Some(args.len()) {
        return None;
    }
    // SAFETY: the caller pushed all of its arguments.
    let arg = |i: usize| unsafe { args[i].assume_init() };
    run(callee.method, || callee.scope(), code.num_locals, receiver, arg, writes, depth + 1)
}

#[inline(always)]
fn run<'gc>(
    method: Method<'gc>,
    scope: impl Fn() -> ScopeChain<'gc>,
    num_locals: usize,
    receiver: Value<'gc>,
    arg: impl Fn(usize) -> Value<'gc>,
    writes: &mut Writes<'gc>,
    depth: u32,
) -> Option<Value<'gc>> {
    let ops = method.get_verified_info().parsed_code.as_slice();
    let mut frame: [MaybeUninit<Value<'gc>>; FRAME] = [const { MaybeUninit::uninit() }; FRAME];
    let mut sp = 1;
    frame[0].write(receiver);
    for (i, param) in method.resolved_param_config().iter().enumerate() {
        frame[sp % FRAME].write(coerce(arg(i), param.param_type)?);
        sp += 1;
    }
    while sp < num_locals {
        frame[sp % FRAME].write(Value::Undefined);
        sp += 1;
    }

    // `is_leaf` checked that everything fits in the frame.
    macro_rules! push {
        ($value:expr) => {{
            let value = $value;
            frame[sp % FRAME].write(value);
            sp += 1;
        }};
    }
    // SAFETY (of both): the code is verified, so it only reads operands that
    // it pushed, and all locals were set above.
    macro_rules! pop {
        () => {{
            sp -= 1;
            unsafe { frame[sp % FRAME].assume_init() }
        }};
    }
    macro_rules! local {
        ($index:expr) => {
            unsafe { frame[$index as usize % FRAME].assume_init() }
        };
    }
    macro_rules! slot {
        ($object:expr, $slot:expr) => {{
            let Value::Object(object) = $object else { return None };
            writes.read(object, $slot)
        }};
    }
    macro_rules! arithmetic {
        ($op:tt, $int:ident) => {{
            let (b, a) = (pop!(), pop!());
            push!(match (a, b) {
                (Value::Number(a), Value::Number(b)) => Value::Number(a $op b),
                (Value::Integer(a), Value::Integer(b)) => a.$int(b)?.into(),
                _ => Value::Number(number(a)? $op number(b)?),
            });
        }};
    }

    let mut ip = 0;
    macro_rules! compare {
        ($op:tt, $jump_if:expr, $offset:expr) => {{
            let (b, a) = (pop!(), pop!());
            let holds = match (a, b) {
                (Value::Integer(a), Value::Integer(b)) => a $op b,
                _ => number(a)? $op number(b)?,
            };
            if holds == $jump_if {
                ip = $offset;
            }
        }};
    }
    loop {
        let op = &ops[ip];
        ip += 1;
        match *op {
            Op::Nop | Op::Debug { .. } | Op::DebugFile { .. } | Op::DebugLine { .. } => {}
            Op::GetLocal { index } => push!(local!(index)),
            Op::GetLocal2 { first, second } => {
                push!(local!(first));
                push!(local!(second));
            }
            Op::GetLocalSlot { index, slot } => push!(slot!(local!(index), slot)),
            Op::GetSlot { index } => push!(slot!(pop!(), index)),
            Op::GetOuterScope { index } => push!(scope().get_unchecked(index).values()),
            Op::SetSlotNoCoerce { index } => {
                let value = pop!();
                let Value::Object(object) = pop!() else { return None };
                writes.write(object, index, value)?;
            }
            Op::SetLocal { index } => {
                let value = pop!();
                frame[index as usize % FRAME].write(value);
            }
            Op::StoreLocal { index } => {
                let value = pop!();
                sp += 1;
                frame[index as usize % FRAME].write(value);
            }
            Op::SetLocalGetLocal { set, get } => {
                let value = pop!();
                frame[set as usize % FRAME].write(value);
                push!(local!(get));
            }
            Op::PushDouble { value } => push!(Value::Number(value)),
            Op::PushShort { value } => push!(value.into()),
            Op::PushInt { value } => push!(value.into()),
            Op::PushTrue => push!(Value::Bool(true)),
            Op::PushFalse => push!(Value::Bool(false)),
            Op::PushNull => push!(Value::Null),
            // The scope is only for ops that no leaf has.
            Op::PushScope => {
                let Value::Object(_) = pop!() else { return None };
            }
            Op::Pop => sp -= 1,
            Op::Add => arithmetic!(+, checked_add),
            Op::Subtract => arithmetic!(-, checked_sub),
            Op::Multiply => arithmetic!(*, checked_mul),
            Op::Negate => push!(Value::Number(-number(pop!())?)),
            Op::Equals => {
                let (b, a) = (pop!(), pop!());
                push!(Value::Bool(number(a)? == number(b)?));
            }
            Op::Jump { offset } => ip = offset,
            Op::IfTrue { offset } | Op::IfFalse { offset } => {
                let Value::Bool(value) = pop!() else { return None };
                if value == matches!(op, Op::IfTrue { .. }) {
                    ip = offset;
                }
            }
            Op::IfLt { offset } => compare!(<, true, offset),
            Op::IfNotLt { offset } => compare!(<, false, offset),
            Op::IfLe { offset } => compare!(<=, true, offset),
            Op::IfNotLe { offset } => compare!(<=, false, offset),
            Op::IfGt { offset } => compare!(>, true, offset),
            Op::IfNotGt { offset } => compare!(>, false, offset),
            Op::IfGe { offset } => compare!(>=, true, offset),
            Op::IfNotGe { offset } => compare!(>=, false, offset),
            Op::IfEq { offset } => compare!(==, true, offset),
            Op::IfNotEq { offset } => compare!(==, false, offset),
            Op::CallMethod { index, num_args, push_return_value } => {
                let first = sp - num_args as usize;
                let result = nested(local!(first - 1), index, &frame[first..sp], writes, depth)?;
                sp = first - 1;
                if push_return_value {
                    push!(result);
                }
            }
            Op::ReturnValue { return_type } => return coerce(pop!(), return_type),
            Op::ReturnVoid { .. } => return Some(Value::Undefined),
            _ => return None,
        }
    }
}
