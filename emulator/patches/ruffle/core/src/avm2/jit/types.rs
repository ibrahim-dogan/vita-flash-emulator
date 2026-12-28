//! RuffleVita: what the JIT knows about the values in a method before it
//! runs: a forward dataflow over the optimized op stream.

use crate::avm2::aot::translate::{effect as aot_effect, Flow};
use crate::avm2::op::Op;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ty {
    Any,
    /// `Value::Number` or `Value::Integer`.
    Numeric,
    /// `Value::Number`.
    Num,
    /// An i32: `Value::Integer`, or a `Value::Number` if it needs over 29 bits.
    Int,
    /// `Value::Integer`.
    Small,
    Bool,
    /// `Value::Object`.
    Obj,
}

impl Ty {
    pub fn is_int(self) -> bool {
        matches!(self, Ty::Int | Ty::Small)
    }
    pub fn is_numeric(self) -> bool {
        matches!(self, Ty::Numeric | Ty::Num | Ty::Int | Ty::Small)
    }
    /// Could turn out to be a number.
    pub fn may_be_number(self) -> bool {
        self == Ty::Any || self.is_numeric()
    }
}

fn join(a: Ty, b: Ty) -> Ty {
    if a == b {
        a
    } else if a.is_int() && b.is_int() {
        Ty::Int
    } else if a.is_numeric() && b.is_numeric() {
        Ty::Numeric
    } else {
        Ty::Any
    }
}

pub fn fits_small(v: i32) -> bool {
    (-(1 << 28)..(1 << 28)).contains(&v)
}

fn int_const(v: i32) -> Ty {
    if fits_small(v) {
        Ty::Small
    } else {
        Ty::Num
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct State {
    pub stack: Vec<Ty>,
    pub locals: Vec<Ty>,
}

pub type Effect = (usize, usize, Flow, Vec<usize>);

/// (pops, pushes, flow, branch targets), or why the op isn't supported.
pub fn effect(op: &Op<'_>) -> Result<Effect, String> {
    let next = |pops, pushes| Ok((pops, pushes, Flow::Next, vec![]));
    match op {
        Op::HasNext2 { .. } | Op::NewActivation { .. } | Op::FindDef { .. } => next(0, 1),
        Op::HasNext | Op::NextName | Op::NextValue => next(2, 1),
        Op::NewClass { .. } | Op::CheckFilter | Op::EscXAttr | Op::EscXElem => next(1, 1),
        Op::Li8 | Op::Li16 | Op::Li32 | Op::Lf32 | Op::Lf64 | Op::Sxi1 | Op::Sxi8 | Op::Sxi16 => next(1, 1),
        Op::Si8 | Op::Si16 | Op::Si32 | Op::Sf32 | Op::Sf64 => next(2, 0),
        Op::Debug { .. } | Op::DebugFile { .. } | Op::DebugLine { .. } | Op::Bkpt | Op::BkptLine { .. } | Op::Timestamp => next(0, 0),
        op => aot_effect(op),
    }
}

/// The types after `op`. Only what every path through the op guarantees,
/// the interpreter's included.
pub fn transfer(op: &Op<'_>, input: &State, effect: &Effect) -> State {
    let (pops, pushes, _, _) = effect;
    let mut out = input.clone();
    let args = out.stack.split_off(out.stack.len() - pops);
    let local = |k: u32| input.locals[k as usize];
    let arith = |args: &[Ty], other: Ty| {
        if args.contains(&Ty::Num) && args.iter().all(|t| t.is_numeric()) {
            Ty::Num
        } else if args == [Ty::Small, Ty::Small] {
            Ty::Int
        } else if args.iter().all(|t| t.is_numeric()) {
            Ty::Numeric
        } else {
            other
        }
    };
    let result = match *op {
        Op::GetLocal { index } => local(index),
        Op::GetLocal2 { first, second } => {
            out.stack.push(local(first));
            local(second)
        }
        Op::SetLocal { index } => {
            out.locals[index as usize] = args[0];
            return out;
        }
        Op::StoreLocal { index } => {
            out.locals[index as usize] = args[0];
            args[0]
        }
        Op::SetLocalGetLocal { set, get } => {
            out.locals[set as usize] = args[0];
            out.locals[get as usize]
        }
        Op::Kill { index } => {
            out.locals[index as usize] = Ty::Any;
            return out;
        }
        Op::IncLocal { index } | Op::DecLocal { index } => {
            out.locals[index as usize] = Ty::Num;
            return out;
        }
        Op::IncLocalI { index } | Op::DecLocalI { index } => {
            out.locals[index as usize] = Ty::Int;
            return out;
        }
        Op::HasNext2 { object_register, index_register } => {
            out.locals[object_register as usize] = Ty::Any;
            out.locals[index_register as usize] = Ty::Any;
            Ty::Any
        }
        Op::Dup => {
            out.stack.push(args[0]);
            args[0]
        }
        Op::Swap => {
            out.stack.push(args[1]);
            args[0]
        }
        Op::PushDouble { .. } => Ty::Num,
        Op::PushShort { .. } => Ty::Small,
        Op::PushInt { value } => int_const(value),
        Op::PushUint { value } => {
            if value < 1 << 28 {
                Ty::Small
            } else {
                Ty::Num
            }
        }
        Op::PushTrue | Op::PushFalse => Ty::Bool,
        Op::Add => arith(&args, Ty::Any),
        Op::Subtract | Op::Multiply => {
            // One Number makes the result a Number, whatever the other is.
            if args.contains(&Ty::Num) {
                Ty::Num
            } else {
                arith(&args, Ty::Numeric)
            }
        }
        Op::Divide | Op::Modulo | Op::Negate | Op::Increment | Op::Decrement | Op::CoerceD | Op::CoerceDSwapPop => Ty::Num,
        Op::AddI | Op::SubtractI | Op::MultiplyI | Op::NegateI | Op::IncrementI | Op::DecrementI | Op::BitAnd | Op::BitOr
        | Op::BitXor | Op::BitNot | Op::LShift | Op::RShift | Op::CoerceI | Op::CoerceISwapPop => Ty::Int,
        Op::URShift | Op::CoerceU | Op::CoerceUSwapPop => Ty::Numeric,
        Op::CoerceA => return input.clone(),
        Op::CoerceB | Op::Not | Op::Equals | Op::StrictEquals | Op::LessThan | Op::LessEquals | Op::GreaterThan
        | Op::GreaterEquals | Op::IsType { .. } | Op::IsTypeLate | Op::In | Op::InstanceOf => Ty::Bool,
        _ => Ty::Any,
    };
    if *pushes > 0 {
        out.stack.push(result);
    }
    out
}

/// The state at every reachable op.
pub fn analyze(ops: &[Op<'_>], entry: State, max_stack: usize) -> Result<Vec<Option<State>>, String> {
    let mut states: Vec<Option<State>> = vec![None; ops.len()];
    states[0] = Some(entry);
    let mut work = vec![0usize];
    while let Some(i) = work.pop() {
        let input = states[i].clone().expect("queued ops have a state");
        let effect = effect(&ops[i])?;
        if input.stack.len() < effect.0 {
            return Err(format!("stack underflow at op {i}"));
        }
        let out = transfer(&ops[i], &input, &effect);
        if out.stack.len() > max_stack {
            return Err(format!("stack overflow at op {i}"));
        }
        let mut next = effect.3;
        if matches!(effect.2, Flow::Next | Flow::Branch) {
            next.push(i + 1);
        }
        for t in next {
            if t >= ops.len() {
                return Err(format!("control reaches past the end at op {i}"));
            }
            let merged = match &states[t] {
                None => out.clone(),
                Some(old) => {
                    if old.stack.len() != out.stack.len() {
                        return Err(format!("stack depth {} vs {} at op {t}", old.stack.len(), out.stack.len()));
                    }
                    State {
                        stack: old.stack.iter().zip(&out.stack).map(|(a, b)| join(*a, *b)).collect(),
                        locals: old.locals.iter().zip(&out.locals).map(|(a, b)| join(*a, *b)).collect(),
                    }
                }
            };
            if states[t].as_ref() != Some(&merged) {
                states[t] = Some(merged);
                work.push(t);
            }
        }
    }
    Ok(states)
}
