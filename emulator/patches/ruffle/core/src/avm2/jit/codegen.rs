//! RuffleVita: turns a method's op stream into ARMv7 code.
//!
//! Compiled code runs on the interpreter's own frame: local `k` is at
//! `frame + 16 * k`, operand `i` at `frame + 16 * (locals + i)`. Locals are
//! always up to date in memory (registers only cache them). Operands are kept
//! as descriptions (`Kind`: a constant, a register, a reference to a local or
//! an object's slot) and written to the frame only when something needs them
//! there: a helper call, a branch, a join.
//!
//! Every op either has an inline fast path or runs in the interpreter's own
//! handler (`rt::h_step` and friends). When a fast path's guess about a type
//! is wrong, its slow path writes the operands to the frame, runs the op in
//! the interpreter, and comes back; if the op left something the code after
//! it can't work with, the interpreter finishes the method (`rt::h_deopt`).
//!
//! Registers: r4 = `Ctx`, r5 = frame, r6 = the interpreter's stack pointer
//! cell; r7, r8, r10, r11, r1-r3 and d8-d31 hold values; r0, r12 (addresses),
//! lr and d0-d7 are scratch.

use super::asm::{imm12, Asm, Cond, DReg, Dp, Label, Reg, Shift, LR, PC};
use super::body::{Inlined, BODY_LOCALS, MORE_OPERANDS};
use super::rt;
use super::types::{effect, transfer, State, Ty};
use super::Layout;
use crate::avm2::aot::translate::Flow;
use crate::avm2::class::Class;
use crate::avm2::op::Op;
use crate::avm2::value::Value;
use crate::avm2::domain::Domain;
use crate::avm2::vtable::VTable;

const CTX: Reg = 4;
pub(super) const FRAME: Reg = 5;
const SP_CELL: Reg = 6;
const ADDR: Reg = 12;
const INT_POOL: [Reg; 7] = [7, 8, 10, 11, 1, 2, 3];

/// `Site::mode` of an addition etc. that met both integers and others.
pub const MODE_MIXED: u8 = 2;
/// The mode in which any op is left to the interpreter's code.
pub const MODE_HELPER: u8 = 3;

pub const TAG_UNDEFINED: u32 = 0;
pub const TAG_NULL: u32 = 1;
pub const TAG_BOOL: u32 = 2;
pub const TAG_NUMBER: u32 = 3;
pub const TAG_INTEGER: u32 = 4;
pub const TAG_STRING: u32 = 5;
pub const TAG_OBJECT: u32 = 6;

fn survives_calls_f(d: DReg) -> bool {
    (8..16).contains(&d)
}
fn survives_calls_i(r: Reg) -> bool {
    r >= 7
}

/// Where an operand's value is.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Kind {
    /// In the frame, at this index (always the operand's own place).
    Home(u32),
    /// The same as this local.
    Local(u32),
    /// A `Value` in memory: base register and offset.
    Ref(Reg, u32),
    F(DReg),
    /// An i32, or a bool as 0 or 1.
    I(Reg),
    /// The four words of a `Value`.
    Const([u32; 4]),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) struct Ent {
    pub(super) kind: Kind,
    pub(super) ty: Ty,
}

/// What a register knows about a local.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Cache {
    None,
    F(DReg),
    I(Reg),
    /// The local is an object; the register points to its slots, of which
    /// there are at least this many.
    Slots(Reg, u32),
}

/// The state slow paths return to, or start from.
#[derive(Clone)]
pub(super) struct Snapshot {
    pub(super) stack: Vec<Ent>,
    pub(super) types: Vec<Ty>,
    pub(super) cache: Vec<Cache>,
}

/// Code placed after the method's main path.
pub(super) enum Ool {
    /// Run op `ip` in the interpreter, from state `pre`, and go on at `back`
    /// in state `post`.
    Slow { label: Label, back: Label, ip: usize, pre: Snapshot, post: Snapshot, pops: usize, taken: Option<Label> },
    /// Store the int in `r`, which needs over 29 bits, as a Number.
    BoxInt { label: Label, back: Label, r: Reg, base: Reg, off: u32 },
    /// `r` = the Int at `base + off`, which is a Number.
    LoadInt { label: Label, back: Label, r: Reg, base: Reg, off: u32 },
    /// `d` = the value at `base + off`: an Integer (tag in r0), or go to `slow`.
    IntToF { label: Label, back: Label, d: DReg, base: Reg, off: u32, slow: Option<Label> },
    /// `r` = ToInt32 of the Number at `base + off` (tag in r0), or go to `slow`.
    ToInt { label: Label, back: Label, r: Reg, base: Reg, off: u32, slow: Label },
    /// lr = truthiness of a value that's neither undefined, null nor a bool.
    Truthy { label: Label, back: Label, base: Reg, off: u32, slow: Label },
    /// `object == null`: false (flags as for a tag above null), but XML objects go to `slow`.
    NullObject { label: Label, back: Label, base: Reg, off: u32, slow: Label },
    /// A taken branch backwards.
    Loop { label: Label, target: Label },
}

pub struct Gen<'a, 'gc> {
    pub asm: Asm,
    /// The method's ops, then those of inlined bodies (see `body`).
    pub(super) ops: Vec<Op<'gc>>,
    pub(super) real_ops: usize,
    pub(super) inlined: Vec<Inlined<'gc>>,
    /// The next frame index for a local of an inlined body.
    pub(super) next_local: usize,
    /// Where the locals of inlined bodies end at most; 0 if there are none.
    pub(super) last_local: usize,
    /// How many operands the frame has room for.
    pub(super) room: usize,
    /// `Avm2::jit_vtables`.
    pub(super) vtables: &'a [VTable<'gc>],
    /// The method's application domain.
    pub(super) domain: Domain<'gc>,
    pub(super) num_locals: usize,
    pub(super) states: &'a [Option<State>],
    pub(super) layout: &'a Layout,
    /// What earlier versions of the code learned about each op (see `Site`).
    pub(super) modes: &'a dyn Fn(u32) -> u8,
    /// The vtable of a `CallMethod`'s receivers, if its method may be inlined.
    pub(super) callees: &'a dyn Fn(usize) -> Option<VTable<'gc>>,
    /// `ip` is a call whose method is being compiled in its place.
    pub(super) inlining: bool,
    /// `ReturnVoid`'s value for a return type.
    pub(super) void_value: &'a mut dyn FnMut(Option<Class<'gc>>) -> Value<'gc>,

    pub(super) op_labels: Vec<Label>,
    pub(super) exit: Label,
    pub(super) exit_minus_1: Label,
    pub(super) ools: Vec<Ool>,
    /// Which optimizations are on (`RUFFLEVITA_JIT_MASK`).
    pub(super) mask: u32,

    pub(super) stack: Vec<Ent>,
    pub(super) types: Vec<Ty>,
    pub(super) cache: Vec<Cache>,
    /// When each cached local was last used, for eviction.
    pub(super) used: Vec<u32>,
    pub(super) clock: u32,
    /// Registers the current op still needs.
    pub(super) pins_f: u32,
    pub(super) pins_i: u32,
    pub(super) max_saved_f: DReg,
    pub(super) has_calls: bool,
    /// See `first_scope_is_this`.
    pub(super) this_scope: bool,

    pub(super) ip: usize,
    pub(super) slow: Option<Label>,
    pub(super) pre: Snapshot,
}

pub const MASK_ARITH: u32 = 1;
pub const MASK_BRANCH: u32 = 2;
pub const MASK_SLOTS: u32 = 4;
pub const MASK_INT: u32 = 8;
pub const MASK_MISC: u32 = 16;
pub const MASK_INLINE: u32 = 32;

pub struct Output<'gc> {
    pub code: Vec<u32>,
    /// Code offset (in words) of every op that is a branch target.
    pub op_offsets: Vec<u32>,
    /// The ops including those of inlined bodies, if there are any.
    pub ops: Vec<Op<'gc>>,
    pub inlined: Vec<Inlined<'gc>>,
    /// How many values the frame needs room for.
    pub frame_size: usize,
}

impl<'a, 'gc> Gen<'a, 'gc> {
    pub fn compile(
        ops: &'a [Op<'gc>],
        num_locals: usize,
        max_stack: usize,
        states: &'a [Option<State>],
        layout: &'a Layout,
        modes: &'a dyn Fn(u32) -> u8,
        vtables: &'a [VTable<'gc>],
        domain: Domain<'gc>,
        callees: &'a dyn Fn(usize) -> Option<VTable<'gc>>,
        void_value: &'a mut dyn FnMut(Option<Class<'gc>>) -> Value<'gc>,
        mask: u32,
    ) -> Result<Output<'gc>, String> {
        let mut asm = Asm::default();
        let op_labels = ops.iter().map(|_| asm.label()).collect();
        let exit = asm.label();
        let exit_minus_1 = asm.label();
        let empty = Snapshot { stack: vec![], types: vec![], cache: vec![] };
        // Only a method that may take in others needs to track more than its locals.
        let inlines = (0..ops.len()).any(|ip| callees(ip).is_some());
        let first_local = num_locals + max_stack + MORE_OPERANDS;
        let extent = if inlines { first_local + BODY_LOCALS } else { num_locals };
        let gen_ = Gen {
            asm,
            ops: ops.to_vec(),
            real_ops: ops.len(),
            inlined: vec![],
            next_local: first_local,
            last_local: 0,
            room: if inlines { max_stack + MORE_OPERANDS } else { max_stack },
            vtables,
            domain,
            num_locals,
            states,
            layout,
            modes,
            callees,
            inlining: false,
            void_value,
            op_labels,
            exit,
            exit_minus_1,
            ools: vec![],
            mask,
            stack: vec![],
            types: vec![Ty::Any; extent],
            cache: vec![Cache::None; extent],
            used: vec![0; extent],
            clock: 0,
            pins_f: 0,
            pins_i: 0,
            max_saved_f: 7,
            has_calls: false,
            this_scope: false,
            ip: 0,
            slow: None,
            pre: empty,
        };
        gen_.run()
    }

    fn run(mut self) -> Result<Output<'gc>, String> {
        let mut is_target = vec![false; self.ops.len()];
        for (i, op) in self.ops.iter().enumerate() {
            if self.states[i].is_some() {
                for t in effect(op)?.3 {
                    is_target[t] = true;
                }
                self.has_calls |= matches!(
                    op,
                    Op::CallMethod { .. } | Op::CallProperty { .. } | Op::CallPropVoid { .. } | Op::GetPropertyFast { .. }
                        | Op::SetPropertyFast { .. } | Op::GetPropertyStatic { .. } | Op::SetPropertyStatic { .. }
                        | Op::CallNative { .. } | Op::Construct { .. } | Op::ConstructProp { .. } | Op::ConstructSlot { .. }
                );
            }
        }

        self.this_scope = self.first_scope_is_this(&is_target);

        self.asm.push(&[4, 5, 6, 7, 8, 10, 11, LR]);
        let vpush_at = self.asm.code.len();
        self.asm.emit(Asm::NOP);
        self.asm.mov(CTX, 0);
        self.asm.mov(FRAME, 1);
        self.asm.mov(SP_CELL, 2);

        let mut falls_through = false;
        for i in 0..self.real_ops {
            let Some(state) = &self.states[i] else {
                falls_through = false;
                continue;
            };
            self.ip = i;
            if is_target[i] || !falls_through {
                if falls_through {
                    self.pins_f = 0;
                    self.pins_i = 0;
                    self.materialise_all();
                }
                let extent = self.types.len();
                self.types.clone_from(&state.locals);
                self.types.resize(extent, Ty::Any);
                self.cache.fill(Cache::None);
                self.stack = state
                    .stack
                    .iter()
                    .enumerate()
                    .map(|(k, ty)| Ent { kind: Kind::Home((self.num_locals + k) as u32), ty: *ty })
                    .collect();
            }
            let label = self.op_labels[i];
            self.asm.bind(label);
            let op = &self.ops[i].clone();
            let effect = effect(op)?;
            self.op(op, &effect)?;
            falls_through = matches!(effect.2, Flow::Next | Flow::Branch);
            if falls_through && self.stack.len() != self.states[i + 1].as_ref().map_or(0, |s| s.stack.len()) {
                return Err(format!("JIT: depth after op {i} ({op:?}) is {}", self.stack.len()));
            }
        }

        let mut next = 0;
        while next < self.ools.len() {
            let ool = std::mem::replace(&mut self.ools[next], Ool::Loop { label: self.exit, target: self.exit });
            next += 1;
            self.ool(ool);
        }
        self.ools.clear();

        self.asm.bind(self.exit_minus_1);
        self.asm.dp_imm(Dp::Sub, 0, 0, 1);
        self.asm.bind(self.exit);
        if self.max_saved_f >= 8 {
            let count = u32::from(self.max_saved_f - 7);
            self.asm.code[vpush_at] = Asm::vpush(8, count);
            self.asm.emit(Asm::vpop(8, count));
        }
        self.asm.pop(&[4, 5, 6, 7, 8, 10, 11, PC]);

        // Unreachable ops have no code; nothing branches to them.
        let op_offsets = self.op_labels.iter().map(|l| self.asm.offset(*l).unwrap_or(0)).collect();
        self.asm.finish();
        match self.asm.failed {
            Some(why) => Err(why.to_owned()),
            None => Ok(Output {
                code: self.asm.code,
                op_offsets,
                ops: if self.inlined.is_empty() { vec![] } else { self.ops },
                frame_size: self.last_local.max(match self.inlined.is_empty() {
                    true => 0,
                    false => self.num_locals + self.room,
                }),
                inlined: self.inlined,
            }),
        }
    }

    /// Whether the method starts with `getlocal0, pushscope`, keeps that scope
    /// and never assigns local 0, so that both are the same value throughout.
    fn first_scope_is_this(&self, is_target: &[bool]) -> bool {
        let ops = || self.ops.iter().enumerate().filter(|(i, _)| self.states[*i].is_some());
        let mut start = ops().filter(|(_, op)| {
            !matches!(op, Op::Nop | Op::Debug { .. } | Op::DebugFile { .. } | Op::DebugLine { .. })
        });
        if !matches!(start.next(), Some((_, Op::GetLocal { index: 0 }))) {
            return false;
        }
        let Some((push, Op::PushScope)) = start.next() else { return false };
        !is_target[..=push].contains(&true)
            && ops().all(|(_, op)| {
                !matches!(
                    op,
                    Op::PopScope
                        | Op::SetLocal { index: 0 }
                        | Op::StoreLocal { index: 0 }
                        | Op::SetLocalGetLocal { set: 0, .. }
                        | Op::Kill { index: 0 }
                        | Op::IncLocal { index: 0 }
                        | Op::DecLocal { index: 0 }
                        | Op::IncLocalI { index: 0 }
                        | Op::DecLocalI { index: 0 }
                        | Op::HasNext2 { .. }
                )
            })
    }

    // --- Registers -----------------------------------------------------------

    fn stack_regs(&self) -> (u32, u32) {
        let (mut f, mut i) = (0, 0);
        for e in &self.stack {
            match e.kind {
                Kind::F(d) => f |= 1 << d,
                Kind::I(r) | Kind::Ref(r, _) => i |= 1 << r,
                _ => {}
            }
        }
        (f, i)
    }

    fn cache_regs(&self) -> (u32, u32) {
        let (mut f, mut i) = (0, 0);
        for c in &self.cache {
            match c {
                Cache::F(d) => f |= 1 << d,
                Cache::I(r) | Cache::Slots(r, _) => i |= 1 << r,
                Cache::None => {}
            }
        }
        (f, i)
    }

    fn free_f(&self) -> u32 {
        !(self.stack_regs().0 | self.cache_regs().0 | self.pins_f) & 0xFFFF_FF00
    }

    fn free_i(&self) -> u32 {
        let pool = INT_POOL.iter().fold(0, |m, r| m | 1u32 << r);
        !(self.stack_regs().1 | self.cache_regs().1 | self.pins_i) & pool
    }

    pub(super) fn alloc_f(&mut self) -> DReg {
        let free = self.free_f();
        let order: [std::ops::Range<u8>; 2] = if self.has_calls { [8..16, 16..32] } else { [16..32, 8..16] };
        let Some(d) = order.into_iter().flatten().find(|d| free >> d & 1 == 1) else {
            self.asm.fail("out of double registers");
            return 8;
        };
        if survives_calls_f(d) {
            self.max_saved_f = self.max_saved_f.max(d);
        }
        self.pins_f |= 1 << d;
        d
    }

    fn alloc_i(&mut self) -> Reg {
        let free = self.free_i();
        let Some(&r) = INT_POOL.iter().find(|r| free >> **r & 1 == 1) else {
            self.asm.fail("out of integer registers");
            return 7;
        };
        self.pins_i |= 1 << r;
        r
    }

    fn pin(&mut self, e: Ent) {
        match e.kind {
            Kind::F(d) => self.pins_f |= 1 << d,
            Kind::I(r) | Kind::Ref(r, _) => self.pins_i |= 1 << r,
            _ => {}
        }
    }

    fn touch(&mut self, local: u32) {
        self.clock += 1;
        self.used[local as usize] = self.clock;
    }

    /// Makes sure an op finds registers for its operands and result. Done
    /// before the op's slow path state is recorded, so nothing is evicted or
    /// spilled in the middle of an op.
    pub(super) fn reserve(&mut self) {
        self.pins_f = 0;
        self.pins_i = 0;
        while self.free_f().count_ones() < 4 {
            if !self.evict(false) && !self.spill(false) {
                break;
            }
        }
        while self.free_i().count_ones() < 3 {
            if !self.evict(true) && !self.spill(true) {
                break;
            }
        }
    }

    /// Forgets the cached local used longest ago whose register isn't also an operand.
    fn evict(&mut self, int: bool) -> bool {
        let (sf, si) = self.stack_regs();
        let victim = (0..self.cache.len())
            .filter(|&k| match self.cache[k] {
                Cache::F(d) => !int && sf >> d & 1 == 0,
                Cache::I(r) | Cache::Slots(r, _) => int && si >> r & 1 == 0,
                Cache::None => false,
            })
            .min_by_key(|&k| self.used[k]);
        if let Some(k) = victim {
            self.cache[k] = Cache::None;
        }
        victim.is_some()
    }

    /// Writes the deepest operand held in a register to the frame.
    fn spill(&mut self, int: bool) -> bool {
        let found = self.stack.iter().position(|e| match e.kind {
            Kind::F(_) => !int,
            Kind::I(_) | Kind::Ref(..) => int,
            _ => false,
        });
        if let Some(i) = found {
            self.materialise(i);
            self.pins_f = 0;
            self.pins_i = 0;
        }
        found.is_some()
    }

    /// A helper was called: only the callee-saved registers are intact.
    fn clobber(&mut self) {
        for c in &mut self.cache {
            let lost = match *c {
                Cache::F(d) => !survives_calls_f(d),
                Cache::I(r) | Cache::Slots(r, _) => !survives_calls_i(r),
                Cache::None => false,
            };
            if lost {
                *c = Cache::None;
            }
        }
    }

    // --- Memory --------------------------------------------------------------

    /// An address whose words are all in reach of vldr/vstr. May use r12.
    fn reach(&mut self, base: Reg, off: u32) -> (Reg, u32) {
        if off <= 1008 {
            (base, off)
        } else {
            self.asm.dp_imm(Dp::Add, ADDR, base, off & !0x3FF);
            (ADDR, off & 0x3FF)
        }
    }

    fn frame_addr(&mut self, index: u32) -> (Reg, u32) {
        self.reach(FRAME, index * 16)
    }

    pub(super) fn mem_of(&mut self, e: Ent) -> Option<(Reg, u32)> {
        match e.kind {
            Kind::Home(i) | Kind::Local(i) => Some(self.frame_addr(i)),
            Kind::Ref(r, off) => Some(self.reach(r, off)),
            _ => None,
        }
    }

    fn store_tag(&mut self, tag: u32, base: Reg, off: u32) {
        self.asm.dp_imm(Dp::Mov, 0, 0, tag);
        self.asm.str(0, base, off);
    }

    /// Writes `e` as a `Value` to `base + off`. `tagged`: the right tag is there.
    /// Uses r0, d0, d1 (and lr nowhere, so callers may keep something in it).
    fn store(&mut self, e: Ent, base: Reg, off: u32, tagged: bool) {
        match e.kind {
            Kind::F(d) => {
                if !tagged {
                    self.store_tag(TAG_NUMBER, base, off);
                }
                self.asm.vstr(d, base, off + 8);
            }
            Kind::I(r) => match e.ty {
                Ty::Bool => {
                    self.store_tag(TAG_BOOL, base, off);
                    self.asm.str(r, base, off + 4);
                }
                Ty::Small => {
                    if !tagged {
                        self.store_tag(TAG_INTEGER, base, off);
                    }
                    self.asm.str(r, base, off + 4);
                }
                _ => {
                    let (label, back) = (self.asm.label(), self.asm.label());
                    self.asm.dp_imm(Dp::Add, 0, r, 1 << 28);
                    self.asm.dp_imm(Dp::Cmp, 0, 0, 1 << 29);
                    self.asm.b(Cond::Hs, label);
                    self.store_tag(TAG_INTEGER, base, off);
                    self.asm.str(r, base, off + 4);
                    self.asm.bind(back);
                    self.ools.push(Ool::BoxInt { label, back, r, base, off });
                }
            },
            Kind::Const(words) => {
                let used = match words[0] {
                    TAG_UNDEFINED | TAG_NULL => &[0][..],
                    TAG_NUMBER => &[0, 2, 3][..],
                    TAG_OBJECT => &[0, 1, 2][..],
                    _ => &[0, 1][..],
                };
                let mut last = None;
                for &i in used {
                    if last != Some(words[i]) {
                        self.asm.mov_imm(0, words[i]);
                        last = Some(words[i]);
                    }
                    self.asm.str(0, base, off + 4 * i as u32);
                }
            }
            Kind::Home(_) | Kind::Local(_) | Kind::Ref(..) => unreachable!("in memory already"),
        }
    }

    /// `e`, with a register in place of memory if one holds the value.
    pub(super) fn cached(&self, e: Ent) -> Ent {
        if let Kind::Local(k) = e.kind {
            match self.cache[k as usize] {
                Cache::F(d) if e.ty == Ty::Num => return Ent { kind: Kind::F(d), ty: e.ty },
                Cache::I(r) if e.ty.is_int() || e.ty == Ty::Bool => return Ent { kind: Kind::I(r), ty: e.ty },
                _ => {}
            }
        }
        e
    }

    /// Writes `e` to frame index `index`.
    pub(super) fn store_frame(&mut self, e: Ent, index: u32, tagged: bool) {
        let e = self.cached(e);
        if let Some((base, off)) = self.mem_of(e) {
            self.asm.vldr(0, base, off);
            self.asm.vldr(1, base, off + 8);
            let (base, off) = self.frame_addr(index);
            self.asm.vstr(0, base, off);
            self.asm.vstr(1, base, off + 8);
        } else {
            let (base, off) = self.frame_addr(index);
            self.store(e, base, off, tagged);
        }
    }

    pub(super) fn home(&self, i: usize) -> u32 {
        (self.num_locals + i) as u32
    }

    /// Writes operand `i` to its place in the frame.
    pub(super) fn materialise(&mut self, i: usize) {
        let e = self.stack[i];
        let home = self.home(i);
        if e.kind != Kind::Home(home) {
            // The slow path may still store it from its register.
            self.pin(e);
            self.store_frame(e, home, false);
            self.stack[i].kind = Kind::Home(home);
        }
    }

    pub(super) fn materialise_all(&mut self) {
        for i in 0..self.stack.len() {
            self.materialise(i);
        }
    }

    // --- Loading operands ----------------------------------------------------

    pub(super) fn slow(&mut self) -> Label {
        *self.slow.get_or_insert_with(|| self.asm.label())
    }

    fn const_f(&mut self, value: f64) -> DReg {
        let d = self.alloc_f();
        self.load_const_f(d, value);
        d
    }

    fn load_const_f(&mut self, d: DReg, value: f64) {
        let bits = value.to_bits();
        if bits == 0 {
            // vmov.i32 d, #0
            self.asm.emit(0xF280_0010 | (u32::from(d) >> 4 & 1) << 22 | u32::from(d & 15) << 12);
        } else if !self.asm.vmov_imm(d, value) {
            self.asm.mov_imm(0, bits as u32);
            self.asm.mov_imm(LR, (bits >> 32) as u32);
            self.asm.vmov_d_rr(d, 0, LR);
        }
    }

    pub(super) fn cmp_tag(&mut self, base: Reg, off: u32, tag: u32) {
        self.asm.ldr(0, base, off);
        self.asm.dp_imm(Dp::Cmp, 0, 0, tag);
    }

    /// A number as a double. `strict`: guess that a value of unknown type is
    /// a `Number`, and remember it if the guess is about a local.
    pub(super) fn to_f64(&mut self, e: Ent, strict: bool) -> DReg {
        let e = self.cached(e);
        self.pin(e);
        match e.kind {
            Kind::F(d) => return d,
            Kind::Const(w) => {
                let value = match w[0] {
                    TAG_INTEGER => f64::from(w[1] as i32),
                    _ => f64::from_bits(u64::from(w[3]) << 32 | u64::from(w[2])),
                };
                return self.const_f(value);
            }
            _ => {}
        }
        if e.ty.is_int() {
            let r = self.to_int(e);
            let d = self.alloc_f();
            self.asm.vmov_s_r(0, r);
            self.asm.vcvt_f64_s32(d, 0);
            return d;
        }
        let d = self.alloc_f();
        let (base, off) = self.mem_of(e).expect("only typed values are in registers");
        match e.ty {
            Ty::Num => self.asm.vldr(d, base, off + 8),
            Ty::Any if strict => {
                let slow = self.slow();
                self.cmp_tag(base, off, TAG_NUMBER);
                self.asm.b(Cond::Ne, slow);
                self.asm.vldr(d, base, off + 8);
            }
            _ => {
                let slow = (e.ty != Ty::Numeric).then(|| self.slow());
                let (label, back) = (self.asm.label(), self.asm.label());
                self.cmp_tag(base, off, TAG_NUMBER);
                self.asm.vldr(d, base, off + 8);
                self.asm.b(Cond::Ne, label);
                self.asm.bind(back);
                self.ools.push(Ool::IntToF { label, back, d, base, off, slow });
                return d;
            }
        }
        if let Kind::Local(k) = e.kind {
            self.types[k as usize] = Ty::Num;
            self.cache[k as usize] = Cache::F(d);
            self.touch(k);
        }
        d
    }

    /// The i32 of an `Int` or `Small`.
    fn to_int(&mut self, e: Ent) -> Reg {
        let e = self.cached(e);
        self.pin(e);
        match e.kind {
            Kind::I(r) => return r,
            Kind::Const(w) => {
                let r = self.alloc_i();
                self.asm.mov_imm(r, w[1]);
                return r;
            }
            _ => {}
        }
        let r = self.alloc_i();
        let (base, off) = self.mem_of(e).expect("ints are in registers or memory");
        self.load_int(r, base, off, e.ty);
        if let Kind::Local(k) = e.kind {
            self.cache[k as usize] = Cache::I(r);
            self.touch(k);
        }
        r
    }

    fn load_int(&mut self, r: Reg, base: Reg, off: u32, ty: Ty) {
        if ty == Ty::Small {
            self.asm.ldr(r, base, off + 4);
        } else {
            let (label, back) = (self.asm.label(), self.asm.label());
            self.cmp_tag(base, off, TAG_INTEGER);
            self.asm.ldr(r, base, off + 4);
            self.asm.b(Cond::Ne, label);
            self.asm.bind(back);
            self.ools.push(Ool::LoadInt { label, back, r, base, off });
        }
    }

    fn to_bool(&mut self, e: Ent) -> Reg {
        let e = self.cached(e);
        self.pin(e);
        match e.kind {
            Kind::I(r) => r,
            Kind::Const(w) => {
                let r = self.alloc_i();
                self.asm.mov_imm(r, w[1]);
                r
            }
            _ => {
                let r = self.alloc_i();
                let (base, off) = self.mem_of(e).expect("bools are in registers or memory");
                self.asm.ldrb(r, base, off + 4);
                if let Kind::Local(k) = e.kind {
                    self.cache[k as usize] = Cache::I(r);
                    self.touch(k);
                }
                r
            }
        }
    }

    /// Guesses that `e` is a `Value::Integer`.
    fn to_small(&mut self, e: Ent) -> Reg {
        match e.ty {
            Ty::Small => self.to_int(e),
            Ty::Int => {
                let r = self.to_int(e);
                self.check_small(r);
                r
            }
            _ => {
                let slow = self.slow();
                self.pin(e);
                let (base, off) = self.mem_of(e).expect("only typed values are in registers");
                self.cmp_tag(base, off, TAG_INTEGER);
                self.asm.b(Cond::Ne, slow);
                let r = self.alloc_i();
                self.asm.ldr(r, base, off + 4);
                if let Kind::Local(k) = e.kind {
                    self.types[k as usize] = Ty::Small;
                    self.cache[k as usize] = Cache::I(r);
                    self.touch(k);
                }
                r
            }
        }
    }

    fn check_small(&mut self, r: Reg) {
        let slow = self.slow();
        self.asm.dp_imm(Dp::Add, 0, r, 1 << 28);
        self.asm.dp_imm(Dp::Cmp, 0, 0, 1 << 29);
        self.asm.b(Cond::Hs, slow);
    }

    /// `r` = ToInt32(d), or `slow` if the conversion saturated.
    fn trunc(&mut self, r: Reg, d: DReg, slow: Label) {
        self.asm.vcvt_s32_f64(0, d);
        self.asm.vmov_r_s(r, 0);
        // i32::MIN and i32::MAX become 1 and 0.
        self.asm.dp_imm(Dp::Add, 0, r, 0x8000_0000);
        self.asm.dp_imm(Dp::Add, 0, 0, 1);
        self.asm.dp_imm(Dp::Cmp, 0, 0, 1);
        self.asm.b(Cond::Ls, slow);
    }

    /// ToInt32 of anything that may be a number or a bool.
    fn to_i32(&mut self, e: Ent) -> Reg {
        match e.ty {
            Ty::Int | Ty::Small => self.to_int(e),
            Ty::Bool => self.to_bool(e),
            Ty::Num => {
                let slow = self.slow();
                let d = self.to_f64(e, false);
                let r = self.alloc_i();
                self.trunc(r, d, slow);
                r
            }
            _ => {
                let slow = self.slow();
                self.pin(e);
                let r = self.alloc_i();
                let (base, off) = self.mem_of(e).expect("only typed values are in registers");
                let (label, back) = (self.asm.label(), self.asm.label());
                self.cmp_tag(base, off, TAG_INTEGER);
                self.asm.ldr(r, base, off + 4);
                self.asm.b(Cond::Ne, label);
                self.asm.bind(back);
                self.ools.push(Ool::ToInt { label, back, r, base, off, slow });
                r
            }
        }
    }

    // --- Ops -----------------------------------------------------------------

    pub(super) fn push(&mut self, kind: Kind, ty: Ty) {
        self.stack.push(Ent { kind, ty });
    }

    pub(super) fn pop(&mut self) -> Ent {
        let e = self.stack.pop().expect("analyzed code doesn't underflow");
        self.pin(e);
        e
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        Snapshot { stack: self.stack.clone(), types: self.types.clone(), cache: self.cache.clone() }
    }

    fn call(&mut self, helper: usize, ip: usize) {
        self.asm.mov(0, CTX);
        self.asm.mov_imm(1, ip as u32);
        self.asm.mov_imm(ADDR, helper as u32);
        self.asm.blx(ADDR);
    }

    /// Writes the interpreter's stack pointer for `depth` operands.
    fn set_sp(&mut self, depth: usize) {
        self.asm.mov_imm(0, (self.num_locals + depth) as u32);
        self.asm.str(0, SP_CELL, 0);
    }

    /// Runs the current op in the interpreter's handler.
    fn helper(&mut self, op: &Op<'gc>, effect: &super::types::Effect) {
        self.materialise_all();
        self.set_sp(self.stack.len());
        self.call(rt::helper_for(op), self.ip);
        self.asm.dp_imm(Dp::Cmp, 0, 0, 0);
        self.asm.b(Cond::Ne, self.exit);
        self.clobber();
        let input = State { stack: self.stack.iter().map(|e| e.ty).collect(), locals: self.types.clone() };
        let out = transfer(op, &input, effect);
        for (k, ty) in out.locals.iter().enumerate() {
            let changed = matches!(*op, Op::IncLocal { index } | Op::DecLocal { index } | Op::IncLocalI { index }
                | Op::DecLocalI { index } | Op::SetLocal { index } | Op::StoreLocal { index } | Op::Kill { index } if index as usize == k)
                || matches!(*op, Op::HasNext2 { object_register, index_register } if object_register as usize == k || index_register as usize == k)
                || matches!(*op, Op::SetLocalGetLocal { set, .. } if set as usize == k);
            if changed {
                self.cache[k] = Cache::None;
                self.types[k] = *ty;
            }
        }
        self.stack.truncate(self.stack.len() - effect.0);
        for ty in &out.stack[self.stack.len()..] {
            let home = self.home(self.stack.len());
            self.push(Kind::Home(home), *ty);
        }
    }

    pub(super) fn op(&mut self, op: &Op<'gc>, effect: &super::types::Effect) -> Result<(), String> {
        self.reserve();
        self.slow = None;
        self.pre = self.snapshot();
        let taken = match effect.2 {
            Flow::Branch => Some(self.branch_target(effect.3[0])),
            _ => None,
        };
        // Its fast path keeps ending in deopts.
        let give_up = self.mode() >= MODE_HELPER && matches!(effect.2, Flow::Next | Flow::Branch);
        let inline = match op {
            _ if give_up => false,
            _ if taken.is_some() => self.branch(op, taken.expect("checked")),
            _ => self.inline(op),
        };
        if !inline {
            debug_assert!(self.slow.is_none());
            match effect.2 {
                Flow::Next => self.helper(op, effect),
                Flow::Branch => self.helper_branch(taken.expect("branches have targets"), effect.0),
                _ => return Err(format!("JIT: no code for {op:?}")),
            }
        } else if let Some(label) = self.slow {
            let back = self.asm.label();
            self.asm.bind(back);
            let post = self.snapshot();
            let pre = std::mem::replace(&mut self.pre, post.clone());
            self.ools.push(Ool::Slow { label, back, ip: self.ip, pre, post, pops: effect.0, taken });
        }
        Ok(())
    }

    /// Where a taken branch to op `target` goes: backward ones count towards
    /// the script timeout first.
    fn branch_target(&mut self, target: usize) -> Label {
        let target_label = self.op_labels[target];
        if target > self.ip {
            return target_label;
        }
        let label = self.asm.label();
        self.ools.push(Ool::Loop { label, target: target_label });
        label
    }

    /// Counts towards the script timeout, then goes to `target`.
    fn timeout_and_branch(&mut self, target: Label) {
        self.asm.ldr(0, CTX, rt::CTX_TIMEOUT);
        self.asm.ldr(LR, 0, 0);
        self.asm.dp_imm(Dp::Add, LR, LR, 1);
        self.asm.str(LR, 0, 0);
        // A little under the interpreter's 10000, so that it's an immediate.
        self.asm.dp_imm(Dp::Cmp, 0, LR, 0x2700);
        self.asm.b(Cond::Lo, target);
        self.call(rt::h_timeout as unsafe extern "C" fn(_, _) -> _ as usize, 0);
        self.asm.dp_imm(Dp::Cmp, 0, 0, 0);
        self.asm.b(Cond::Eq, target);
        self.asm.b(Cond::Al, self.exit);
    }

    fn mode(&self) -> u8 {
        match self.site_mode(self.ip) {
            1 if self.inlining => MODE_MIXED,
            mode => mode,
        }
    }

    /// Whether to guess that `e` is a `Number` in an op that turns any number
    /// into one. Worth it for a local (the guess holds until it's assigned);
    /// anything else is just converted.
    fn strict(&self, e: Ent) -> bool {
        self.mode() == 0 && matches!(e.kind, Kind::Local(_))
    }

    fn on(&self, bit: u32) -> bool {
        self.mask & bit != 0
    }

    /// Emits the current op inline. Returns false, having changed nothing, if
    /// there's no fast path for it.
    pub(super) fn inline(&mut self, op: &Op<'gc>) -> bool {
        let top = |s: &Self, n: usize| s.stack[s.stack.len() - 1 - n];
        match *op {
            Op::GetScopeObject { index: 0 } if self.this_scope && self.on(MASK_MISC) => self.get_local(0),
            Op::Nop | Op::CoerceA | Op::Bkpt | Op::BkptLine { .. } | Op::Timestamp | Op::DebugLine { .. } | Op::DebugFile { .. }
                | Op::Debug { .. } => {}
            Op::PushDouble { value } => self.push(number_const(value), Ty::Num),
            Op::PushShort { value } => self.push(Kind::Const([TAG_INTEGER, i32::from(value) as u32, 0, 0]), Ty::Small),
            Op::PushInt { value } if super::types::fits_small(value) => {
                self.push(Kind::Const([TAG_INTEGER, value as u32, 0, 0]), Ty::Small)
            }
            Op::PushInt { value } => self.push(number_const(f64::from(value)), Ty::Num),
            Op::PushUint { value } if value < 1 << 28 => self.push(Kind::Const([TAG_INTEGER, value, 0, 0]), Ty::Small),
            Op::PushUint { value } => self.push(number_const(f64::from(value)), Ty::Num),
            Op::PushTrue => self.push(Kind::Const([TAG_BOOL, 1, 0, 0]), Ty::Bool),
            Op::PushFalse => self.push(Kind::Const([TAG_BOOL, 0, 0, 0]), Ty::Bool),
            Op::PushNull => self.push(Kind::Const([TAG_NULL, 0, 0, 0]), Ty::Any),
            Op::PushUndefined => self.push(Kind::Const([TAG_UNDEFINED, 0, 0, 0]), Ty::Any),
            Op::PushString { string } => {
                let words = value_words(string.into());
                self.push(Kind::Const([TAG_STRING, words[1], 0, 0]), Ty::Any);
            }
            Op::GetScriptGlobals { script } if self.on(MASK_MISC) => {
                // Set once, and kept alive by the script the op refers to.
                let Some(globals) = script.initialized_globals() else { return false };
                let words = value_words(globals.into());
                self.push(Kind::Const([TAG_OBJECT, words[1], words[2], 0]), Ty::Obj);
            }
            Op::CallMethod { index, num_args, push_return_value } if self.on(MASK_INLINE) => {
                return self.inline_call(index, num_args, push_return_value)
            }
            Op::Pop => {
                self.pop();
            }
            Op::Dup => self.dup(),
            Op::Swap => self.swap(),
            Op::GetLocal { index } => self.get_local(index),
            Op::GetLocal2 { first, second } => {
                self.get_local(first);
                self.get_local(second);
            }
            Op::SetLocal { index } => {
                let e = self.pop();
                self.set_local(index, e);
            }
            Op::StoreLocal { index } => {
                let e = self.pop();
                self.set_local(index, e);
                self.get_local(index);
            }
            Op::SetLocalGetLocal { set, get } => {
                let e = self.pop();
                self.set_local(set, e);
                self.get_local(get);
            }
            Op::Kill { index } => self.set_local(index, Ent { kind: Kind::Const([TAG_UNDEFINED, 0, 0, 0]), ty: Ty::Any }),

            Op::GetLocalSlot { index, slot } => {
                if !self.on(MASK_SLOTS) || self.mode() >= 2 || !matches!(self.types[index as usize], Ty::Any | Ty::Obj) {
                    return false;
                }
                let e = Ent { kind: Kind::Local(index), ty: self.types[index as usize] };
                self.get_slot(e, slot);
            }
            Op::GetPropertyFast { multiname } if !multiname.has_lazy_ns() && self.on(MASK_MISC) => return self.get_element(),
            Op::SetPropertyFast { multiname } if !multiname.has_lazy_ns() && self.on(MASK_MISC) => return self.set_element(),
            Op::IsTypeLate if self.on(MASK_MISC) => return self.is_type_late(),
            Op::GetSlot { index } => {
                if !self.on(MASK_SLOTS) || self.mode() >= 2 || !is_object_like(top(self, 0)) {
                    return false;
                }
                let e = self.pop();
                self.get_slot(e, index);
            }
            Op::SetSlotNoCoerce { index } => {
                if !self.on(MASK_SLOTS) || self.mode() >= 2 || !is_object_like(top(self, 1)) {
                    return false;
                }
                return self.set_slot(index);
            }

            Op::Add | Op::Subtract | Op::Multiply => {
                if !self.on(MASK_ARITH) || !self.arith(op) {
                    return false;
                }
            }
            Op::Divide => {
                if !self.on(MASK_ARITH) || !may_be_number(top(self, 0)) || !may_be_number(top(self, 1)) {
                    return false;
                }
                let (b, a) = (self.pop(), self.pop());
                let (a, b) = (self.to_f64(a, self.strict(a)), self.to_f64(b, self.strict(b)));
                let d = self.alloc_f();
                self.asm.vdiv(d, a, b);
                self.push(Kind::F(d), Ty::Num);
            }
            Op::Negate | Op::Increment | Op::Decrement => {
                if !self.on(MASK_ARITH) || !may_be_number(top(self, 0)) {
                    return false;
                }
                let a = self.pop();
                let a = self.to_f64(a, self.strict(a));
                let d = self.step(op, a);
                self.push(Kind::F(d), Ty::Num);
            }
            Op::IncLocal { index } | Op::DecLocal { index } => {
                let e = Ent { kind: Kind::Local(index), ty: self.types[index as usize] };
                if !self.on(MASK_ARITH) || !may_be_number(e) {
                    return false;
                }
                let a = self.to_f64(e, false);
                let d = self.step(if matches!(op, Op::IncLocal { .. }) { &Op::Increment } else { &Op::Decrement }, a);
                self.set_local(index, Ent { kind: Kind::F(d), ty: Ty::Num });
            }
            Op::CoerceD => {
                if !self.on(MASK_ARITH) || !may_be_number(top(self, 0)) {
                    return false;
                }
                if top(self, 0).ty != Ty::Num {
                    let a = self.pop();
                    let d = self.to_f64(a, self.strict(a));
                    self.push(Kind::F(d), Ty::Num);
                }
            }
            Op::CoerceDSwapPop => {
                if !self.on(MASK_ARITH) || !may_be_number(top(self, 0)) {
                    return false;
                }
                let a = self.pop();
                self.pop();
                let d = self.to_f64(a, self.strict(a));
                self.push(Kind::F(d), Ty::Num);
            }

            Op::CoerceI => {
                if !self.on(MASK_INT) || !self.int_operand(top(self, 0)) {
                    return false;
                }
                if !top(self, 0).ty.is_int() {
                    let a = self.pop();
                    let r = self.to_i32(a);
                    self.push(Kind::I(r), Ty::Int);
                }
            }
            Op::CoerceISwapPop => {
                if !self.on(MASK_INT) || !self.int_operand(top(self, 0)) {
                    return false;
                }
                let a = self.pop();
                self.pop();
                let r = self.to_i32(a);
                self.push(Kind::I(r), if a.ty == Ty::Small { Ty::Small } else { Ty::Int });
            }
            Op::CoerceU => {
                if !self.on(MASK_INT) || self.mode() >= 2 || !self.int_operand(top(self, 0)) {
                    return false;
                }
                let a = self.pop();
                let r = self.to_i32(a);
                let slow = self.slow();
                self.asm.dp_imm(Dp::Cmp, 0, r, 0);
                self.asm.b(Cond::Lt, slow);
                self.push(Kind::I(r), Ty::Int);
            }
            Op::AddI | Op::SubtractI | Op::MultiplyI | Op::BitAnd | Op::BitOr | Op::BitXor | Op::LShift | Op::RShift | Op::URShift => {
                if !self.on(MASK_INT) || !self.int_operand(top(self, 0)) || !self.int_operand(top(self, 1)) {
                    return false;
                }
                if matches!(op, Op::URShift) && self.mode() >= 2 {
                    return false;
                }
                self.int_binop(op);
            }
            Op::IncrementI | Op::DecrementI | Op::NegateI | Op::BitNot => {
                if !self.on(MASK_INT) || !self.int_operand(top(self, 0)) {
                    return false;
                }
                let a = self.pop();
                let a = self.to_i32(a);
                let r = self.alloc_i();
                match op {
                    Op::IncrementI => self.asm.dp_imm(Dp::Add, r, a, 1),
                    Op::DecrementI => self.asm.dp_imm(Dp::Sub, r, a, 1),
                    Op::NegateI => self.asm.dp_imm(Dp::Rsb, r, a, 0),
                    _ => self.asm.dp(Dp::Mvn, r, 0, a),
                }
                self.push(Kind::I(r), Ty::Int);
            }
            Op::IncLocalI { index } | Op::DecLocalI { index } => {
                let e = Ent { kind: Kind::Local(index), ty: self.types[index as usize] };
                if !self.on(MASK_INT) || !self.int_operand(e) {
                    return false;
                }
                let a = self.to_i32(e);
                let r = self.alloc_i();
                self.asm.dp_imm(if matches!(op, Op::IncLocalI { .. }) { Dp::Add } else { Dp::Sub }, r, a, 1);
                self.set_local(index, Ent { kind: Kind::I(r), ty: Ty::Int });
            }

            Op::LessThan | Op::LessEquals | Op::GreaterThan | Op::GreaterEquals | Op::Equals | Op::StrictEquals => {
                let cmp = match op {
                    Op::LessThan => Cmp::Lt,
                    Op::LessEquals => Cmp::Le,
                    Op::GreaterThan => Cmp::Gt,
                    Op::GreaterEquals => Cmp::Ge,
                    Op::Equals => Cmp::Eq,
                    _ => Cmp::StrictEq,
                };
                if !self.can_compare(cmp) {
                    return false;
                }
                let cond = self.compare(cmp);
                self.push_flags(cond);
            }
            Op::Not | Op::CoerceB => {
                if !self.on(MASK_BRANCH) || matches!(top(self, 0).kind, Kind::Const(_)) {
                    return false;
                }
                if matches!(op, Op::CoerceB) && top(self, 0).ty == Ty::Bool {
                    return true;
                }
                let e = self.pop();
                self.truthy(e);
                self.push_flags(if matches!(op, Op::Not) { Cond::Eq } else { Cond::Ne });
            }

            Op::Coerce { class } => {
                let e = top(self, 0);
                if !self.on(MASK_MISC) || !is_object_like(e) || matches!(e.kind, Kind::Const(_)) {
                    return false;
                }
                self.pop();
                self.coerce(e, class);
            }
            Op::CallNative { method, num_args: 1, push_return_value: true } if self.on(MASK_MISC) => {
                let kind = match crate::avm2::aot::known_native(method) {
                    Some("Math.sqrt") => true,
                    Some("Math.abs") => false,
                    _ => return false,
                };
                if self.mode() >= 2 || !may_be_number(top(self, 0)) || !is_object_like(top(self, 1)) {
                    return false;
                }
                let (a, receiver) = (self.pop(), self.pop());
                if receiver.ty != Ty::Obj {
                    let slow = self.slow();
                    let (base, off) = self.mem_of(receiver).expect("untyped values are in memory");
                    self.cmp_tag(base, off, TAG_OBJECT);
                    self.asm.b(Cond::Ne, slow);
                }
                let a = self.to_f64(a, false);
                let d = self.alloc_f();
                if kind {
                    self.asm.vsqrt(d, a);
                } else {
                    self.asm.vabs(d, a);
                }
                self.push(Kind::F(d), Ty::Num);
            }

            // --- Control flow ---
            Op::Jump { offset } | Op::PopJump { offset } => {
                if matches!(op, Op::PopJump { .. }) {
                    self.pop();
                }
                self.materialise_all();
                let target = self.op_labels[offset];
                if offset > self.ip {
                    self.asm.b(Cond::Al, target);
                } else {
                    self.timeout_and_branch(target);
                }
            }
            Op::LookupSwitch(_) => {
                self.materialise_all();
                self.set_sp(self.stack.len());
                let go = self.asm.label();
                self.timeout_and_branch(go);
                self.asm.bind(go);
                self.call(rt::h_lookup_switch as unsafe extern "C" fn(_, _) -> _ as usize, self.ip);
                self.asm.bx(0);
            }
            Op::ReturnVoid { return_type } => {
                let words = value_words((self.void_value)(return_type));
                self.store(Ent { kind: Kind::Const(words), ty: Ty::Any }, CTX, rt::CTX_RET, false);
                self.asm.mov_imm(0, 0);
                self.asm.b(Cond::Al, self.exit);
            }
            Op::ReturnValue { return_type } => self.return_value(return_type),
            Op::Throw => {
                self.materialise_all();
                self.set_sp(self.stack.len());
                // Always throws, so the status is never 0.
                self.call(rt::helper_for(op), self.ip);
                self.asm.b(Cond::Al, self.exit);
            }
            _ => return false,
        }
        true
    }

    fn return_value(&mut self, return_type: Option<Class<'gc>>) {
        let e = *self.stack.last().expect("analyzed code doesn't underflow");
        let as_is = return_type.is_none_or(|class| {
            class.is_builtin_number() && e.ty == Ty::Num
                || class.is_builtin_int() && e.ty.is_int()
                || class.is_builtin_boolean() && e.ty == Ty::Bool
        });
        if as_is {
            let e = self.cached(e);
            if let Some((base, off)) = self.mem_of(e) {
                self.asm.vldr(0, base, off);
                self.asm.vldr(1, base, off + 8);
                self.asm.vstr(0, CTX, rt::CTX_RET);
                self.asm.vstr(1, CTX, rt::CTX_RET + 8);
            } else {
                self.store(e, CTX, rt::CTX_RET, false);
            }
            self.asm.mov_imm(0, 0);
        } else {
            self.materialise_all();
            self.set_sp(self.stack.len());
            self.call(rt::h_return_value as unsafe extern "C" fn(_, _) -> _ as usize, self.ip);
        }
        self.asm.b(Cond::Al, self.exit);
    }

    fn get_local(&mut self, k: u32) {
        self.touch(k);
        self.push(Kind::Local(k), self.types[k as usize]);
    }

    pub(super) fn set_local(&mut self, k: u32, mut e: Ent) {
        if e.kind == Kind::Local(k) {
            return;
        }
        for i in 0..self.stack.len() {
            if self.stack[i].kind == Kind::Local(k) {
                self.materialise(i);
            }
        }
        // Worth having in a register: it's a number, and somebody wants it.
        if e.ty == Ty::Num && !matches!(e.kind, Kind::Const(_)) {
            e.kind = Kind::F(self.to_f64(e, false));
        }
        let e = self.cached(e);
        let tagged = e.ty == self.types[k as usize] && matches!(e.ty, Ty::Num | Ty::Small);
        self.store_frame(e, k, tagged);
        self.cache[k as usize] = match e.kind {
            Kind::F(d) => Cache::F(d),
            Kind::I(r) => Cache::I(r),
            Kind::Local(j) if e.ty == Ty::Obj => self.cache[j as usize],
            _ => Cache::None,
        };
        self.types[k as usize] = e.ty;
        self.touch(k);
    }

    fn dup(&mut self) {
        let e = *self.stack.last().expect("analyzed code doesn't underflow");
        if let Kind::Home(_) = e.kind {
            if e.ty == Ty::Num {
                let d = self.to_f64(e, false);
                self.stack.last_mut().expect("checked").kind = Kind::F(d);
                self.push(Kind::F(d), Ty::Num);
            } else {
                let home = self.home(self.stack.len());
                self.store_frame(e, home, false);
                self.push(Kind::Home(home), e.ty);
            }
        } else {
            self.stack.push(e);
        }
    }

    fn swap(&mut self) {
        let n = self.stack.len();
        if matches!(self.stack[n - 1].kind, Kind::Home(_)) || matches!(self.stack[n - 2].kind, Kind::Home(_)) {
            self.materialise(n - 2);
            self.materialise(n - 1);
            let (below, top) = (self.home(n - 2), self.home(n - 1));
            let (base, off) = self.frame_addr(below);
            self.asm.vldr(0, base, off);
            self.asm.vldr(1, base, off + 8);
            let (base, off) = self.frame_addr(top);
            self.asm.vldr(2, base, off);
            self.asm.vldr(3, base, off + 8);
            self.asm.vstr(0, base, off);
            self.asm.vstr(1, base, off + 8);
            let (base, off) = self.frame_addr(below);
            self.asm.vstr(2, base, off);
            self.asm.vstr(3, base, off + 8);
            let ty = self.stack[n - 1].ty;
            self.stack[n - 1].ty = self.stack[n - 2].ty;
            self.stack[n - 2].ty = ty;
        } else {
            self.stack.swap(n - 1, n - 2);
        }
    }

    // --- Slots ---

    /// The register pointing to the slots of `e`, checked to have slot `slot`.
    fn slots_of(&mut self, e: Ent, slot: u32) -> Reg {
        if let Kind::Local(k) = e.kind {
            self.touch(k);
            if let Cache::Slots(r, len) = self.cache[k as usize] {
                if slot < len {
                    self.pins_i |= 1 << r;
                    return r;
                }
            }
        }
        let slow = self.slow();
        if let Kind::Const(w) = e.kind {
            self.asm.mov_imm(0, w[2]);
        } else {
            let (base, off) = self.mem_of(e).expect("objects are in memory");
            if e.ty != Ty::Obj {
                self.cmp_tag(base, off, TAG_OBJECT);
                self.asm.b(Cond::Ne, slow);
            }
            self.asm.ldr(0, base, off + 8);
        }
        let r = self.alloc_i();
        self.asm.ldr(LR, 0, self.layout.slots + 4);
        self.asm.ldr(r, 0, self.layout.slots);
        if imm12(slot).is_some() {
            self.asm.dp_imm(Dp::Cmp, 0, LR, slot);
        } else {
            self.asm.mov_imm(0, slot);
            self.asm.dp(Dp::Cmp, 0, LR, 0);
        }
        self.asm.b(Cond::Ls, slow);
        if let Kind::Local(k) = e.kind {
            self.types[k as usize] = Ty::Obj;
            self.cache[k as usize] = Cache::Slots(r, slot + 1);
        }
        r
    }

    pub(super) fn get_slot(&mut self, e: Ent, slot: u32) {
        let r = self.slots_of(e, slot);
        self.push(Kind::Ref(r, slot * 16), Ty::Any);
    }

    /// The number `e` as an array index, or anything over `i32::MAX` if it's
    /// negative.
    fn to_index(&mut self, e: Ent) -> Reg {
        if e.ty.is_int() {
            return self.to_int(e);
        }
        let slow = self.slow();
        let (r, ok) = (self.alloc_i(), self.asm.label());
        let d = if e.ty == Ty::Num {
            self.to_f64(e, false)
        } else {
            let (base, off) = self.mem_of(e).expect("untyped values are in memory");
            self.cmp_tag(base, off, TAG_INTEGER);
            self.asm.ldr(r, base, off + 4);
            self.asm.b(Cond::Eq, ok);
            self.asm.dp_imm(Dp::Cmp, 0, 0, TAG_NUMBER);
            self.asm.b(Cond::Ne, slow);
            self.asm.vldr(0, base, off + 8);
            0
        };
        self.asm.vcvt_s32_f64(2, d);
        self.asm.vcvt_f64_s32(2, 2);
        self.asm.vcmp(d, 2);
        self.asm.vmrs();
        self.asm.b(Cond::Ne, slow);
        self.asm.vcvt_s32_f64(2, d);
        self.asm.vmov_r_s(r, 2);
        self.asm.bind(ok);
        r
    }

    /// `vector[index] = number` in a `Vector.<Number>` or `Vector.<int>`;
    /// everything else is left to the helper.
    fn set_element(&mut self) -> bool {
        let Some(vector) = self.layout.vector else { return false };
        let [.., object, index, value] = self.stack[..] else { return false };
        let in_memory = |e: Ent| !matches!(e.kind, Kind::Const(_));
        let number = |e: Ent| e.ty.is_numeric() || e.ty == Ty::Any && in_memory(e);
        if self.mode() == MODE_HELPER || !is_object_like(object) || !in_memory(object) || !number(index) || !number(value) {
            return false;
        }
        // Operands may refer to the element that's about to change.
        for i in 0..self.stack.len() - 3 {
            if matches!(self.stack[i].kind, Kind::Ref(..)) {
                self.materialise(i);
            }
        }
        for _ in 0..3 {
            self.pop();
        }
        let (index, value) = (self.cached(index), self.cached(value));
        self.pin(index);
        self.pin(value);
        let slow = self.slow();
        let d = self.to_f64(value, false);
        let i = self.to_index(index);
        self.pins_i |= 1 << i;
        let r = self.alloc_i();
        let (base, off) = self.mem_of(object).expect("objects are in memory");
        if object.ty != Ty::Obj {
            self.cmp_tag(base, off, TAG_OBJECT);
            self.asm.b(Cond::Ne, slow);
        }
        self.cmp_tag(base, off + 4, self.layout.vector_tag);
        self.asm.b(Cond::Ne, slow);
        self.asm.ldr(0, base, off + 8);
        self.asm.ldr(LR, 0, vector.len);
        self.asm.dp(Dp::Cmp, 0, i, LR);
        self.asm.b(Cond::Hs, slow);
        self.asm.ldr(r, 0, vector.elements);
        self.asm.ldr(LR, 0, vector.value_type);
        self.asm.add_lsl(r, r, i, 4);
        self.asm.mov_imm(0, self.layout.number_class);
        self.asm.dp(Dp::Cmp, 0, LR, 0);
        let (not_number, done) = (self.asm.label(), self.asm.label());
        self.asm.b(Cond::Ne, not_number);
        self.store(Ent { kind: Kind::F(d), ty: Ty::Num }, r, 0, false);
        self.asm.b(Cond::Al, done);

        self.asm.bind(not_number);
        self.asm.mov_imm(0, self.layout.int_class);
        self.asm.dp(Dp::Cmp, 0, LR, 0);
        self.asm.b(Cond::Ne, slow);
        self.asm.vcvt_s32_f64(0, d);
        self.asm.vcvt_f64_s32(1, 0);
        self.asm.vcmp(d, 1);
        self.asm.vmrs();
        self.asm.b(Cond::Ne, slow);
        self.asm.vmov_r_s(LR, 0);
        self.asm.dp_imm(Dp::Add, 0, LR, 1 << 28);
        self.asm.dp_imm(Dp::Cmp, 0, 0, 1 << 29);
        self.asm.b(Cond::Hs, slow);
        self.store(Ent { kind: Kind::I(LR), ty: Ty::Small }, r, 0, false);
        self.asm.bind(done);
        true
    }

    /// `value is type`, unless `type` is an interface.
    fn is_type_late(&mut self) -> bool {
        let [.., value, class] = self.stack[..] else { return false };
        let fits = |e: Ent| is_object_like(e) && !matches!(e.kind, Kind::Const(_));
        if self.mode() == MODE_HELPER || !fits(value) || !fits(class) {
            return false;
        }
        self.pop();
        self.pop();
        let slow = self.slow();
        let r = self.alloc_i();
        for e in [value, class] {
            if e.ty != Ty::Obj {
                let (base, off) = self.mem_of(e).expect("objects are in memory");
                self.cmp_tag(base, off, TAG_OBJECT);
                self.asm.b(Cond::Ne, slow);
            }
        }
        let (base, off) = self.mem_of(class).expect("objects are in memory");
        self.cmp_tag(base, off + 4, self.layout.class_object_tag);
        self.asm.b(Cond::Ne, slow);
        self.asm.ldr(LR, base, off + 8);
        self.asm.ldr(LR, LR, self.layout.class);
        let (base, off) = self.mem_of(value).expect("objects are in memory");
        self.asm.ldr(0, base, off + 8);
        self.asm.ldr(0, 0, self.layout.instance_class);

        let (next, yes, done) = (self.asm.label(), self.asm.label(), self.asm.label());
        self.asm.bind(next);
        self.asm.dp(Dp::Cmp, 0, 0, LR);
        self.asm.b(Cond::Eq, yes);
        self.asm.ldr(0, 0, self.layout.super_class);
        self.asm.dp_imm(Dp::Cmp, 0, 0, 0);
        self.asm.b(Cond::Ne, next);

        // Interfaces aren't among the superclasses, and any object is an `Object`.
        self.asm.ldrb(0, LR, self.layout.attributes);
        self.asm.dp_imm(Dp::Tst, 0, 0, self.layout.interface_bit);
        self.asm.b(Cond::Ne, slow);
        self.asm.mov_imm(0, self.layout.object_class);
        self.asm.dp(Dp::Cmp, 0, 0, LR);
        self.asm.b(Cond::Eq, slow);
        self.asm.dp_imm(Dp::Mov, r, 0, 0);
        self.asm.b(Cond::Al, done);
        self.asm.bind(yes);
        self.asm.dp_imm(Dp::Mov, r, 0, 1);
        self.asm.bind(done);
        self.push(Kind::I(r), Ty::Bool);
        true
    }

    /// `array[index]` of a dense array or a vector; everything else is left to
    /// the helper.
    fn get_element(&mut self) -> bool {
        let (Some(array), Some(vector)) = (self.layout.array, self.layout.vector) else { return false };
        let [.., object, index] = self.stack[..] else { return false };
        let is_index = index.ty.is_numeric() || index.ty == Ty::Any;
        if self.mode() == MODE_HELPER
            || !is_object_like(object)
            || matches!(object.kind, Kind::Const(_))
            || !is_index
            || index.ty == Ty::Any && matches!(index.kind, Kind::Const(_))
        {
            return false;
        }
        self.pop();
        self.pop();
        let index = self.cached(index);
        self.pin(index);
        let slow = self.slow();
        let i = self.to_index(index);
        self.pins_i |= 1 << i;
        let r = self.alloc_i();
        let (base, off) = self.mem_of(object).expect("objects are in memory");
        if object.ty != Ty::Obj {
            self.cmp_tag(base, off, TAG_OBJECT);
            self.asm.b(Cond::Ne, slow);
        }
        let (is_vector, found) = (self.asm.label(), self.asm.label());
        self.cmp_tag(base, off + 4, self.layout.array_tag);
        self.asm.b(Cond::Ne, is_vector);
        self.asm.ldr(0, base, off + 8);
        self.asm.ldr(LR, 0, array.tag);
        self.asm.dp_imm(Dp::Cmp, 0, LR, 0);
        self.asm.b(Cond::Ne, slow);
        self.asm.ldr(LR, 0, array.len);
        self.asm.ldr(r, 0, array.elements);
        self.asm.b(Cond::Al, found);

        self.asm.bind(is_vector);
        self.asm.dp_imm(Dp::Cmp, 0, 0, self.layout.vector_tag);
        self.asm.b(Cond::Ne, slow);
        self.asm.ldr(0, base, off + 8);
        self.asm.ldr(LR, 0, vector.len);
        self.asm.ldr(r, 0, vector.elements);

        self.asm.bind(found);
        self.asm.dp(Dp::Cmp, 0, i, LR);
        self.asm.b(Cond::Hs, slow);
        self.asm.add_lsl(r, r, i, 4);
        // A hole?
        self.asm.ldr(0, r, 0);
        self.asm.dp_imm(Dp::Cmn, 0, 0, 1);
        self.asm.b(Cond::Eq, slow);
        self.push(Kind::Ref(r, 0), Ty::Any);
        true
    }

    pub(super) fn set_slot(&mut self, slot: u32) -> bool {
        let value = self.stack[self.stack.len() - 1];
        if value.ty == Ty::Obj {
            return false; // Needs the GC's write barrier.
        }
        if let Kind::Const([TAG_STRING | TAG_OBJECT, ..]) = value.kind {
            return false;
        }
        let object = self.stack[self.stack.len() - 2];
        // Operands may refer to the slot that's about to change.
        for i in 0..self.stack.len() - 2 {
            if matches!(self.stack[i].kind, Kind::Ref(..)) {
                self.materialise(i);
            }
        }
        self.pop();
        self.pop();
        let value = self.cached(value);
        self.pin(value);
        if value.ty == Ty::Any && !matches!(value.kind, Kind::Const(_)) {
            // Strings and objects need the write barrier too.
            let slow = self.slow();
            let (base, off) = self.mem_of(value).expect("untyped values are in memory");
            self.cmp_tag(base, off, TAG_STRING);
            self.asm.b(Cond::Hs, slow);
        }
        let r = self.slots_of(object, slot);
        if let Some((base, off)) = self.mem_of(value) {
            self.asm.vldr(0, base, off);
            self.asm.vldr(1, base, off + 8);
            let (base, off) = self.reach(r, slot * 16);
            self.asm.vstr(0, base, off);
            self.asm.vstr(1, base, off + 8);
        } else {
            let (base, off) = self.reach(r, slot * 16);
            self.store(value, base, off, false);
        }
        true
    }

    /// `Coerce` to a class: an object of exactly that class stays as it is.
    fn coerce(&mut self, e: Ent, class: Class<'gc>) {
        let slow = self.slow();
        let (base, off) = self.mem_of(e).expect("objects are in memory");
        if e.ty != Ty::Obj {
            self.cmp_tag(base, off, TAG_OBJECT);
            self.asm.b(Cond::Ne, slow);
        }
        self.asm.ldr(0, base, off + 8);
        self.asm.ldr(0, 0, self.layout.instance_class);
        self.asm.mov_imm(LR, gc_word(&class));
        self.asm.dp(Dp::Cmp, 0, 0, LR);
        self.asm.b(Cond::Ne, slow);
        let home = self.home(self.stack.len());
        if e.kind != Kind::Home(home) {
            self.store_frame(e, home, false);
        }
        self.push(Kind::Home(home), Ty::Any);
    }

    // --- Arithmetic ---

    fn step(&mut self, op: &Op<'gc>, a: DReg) -> DReg {
        if let Op::Negate = op {
            let d = self.alloc_f();
            self.asm.vneg(d, a);
            return d;
        }
        // d2: `alloc_f` keeps the operand and the result only.
        self.load_const_f(2, 1.0);
        let d = self.alloc_f();
        if let Op::Increment = op {
            self.asm.vadd(d, a, 2);
        } else {
            self.asm.vsub(d, a, 2);
        }
        d
    }

    fn arith(&mut self, op: &Op<'gc>) -> bool {
        let n = self.stack.len();
        let (a, b) = (self.stack[n - 2], self.stack[n - 1]);
        if !may_be_number(a) || !may_be_number(b) {
            return false;
        }
        let one_num = a.ty == Ty::Num || b.ty == Ty::Num;
        let both_int = a.ty.is_int() && b.ty.is_int();
        let mode = self.mode();
        if one_num || !both_int && mode == 0 {
            // Without a known Number, guess that both unknown ones are.
            let (strict_a, strict_b) = if one_num { (self.strict(a), self.strict(b)) } else { (true, true) };
            self.pop();
            self.pop();
            let guess = |e: Ent| if one_num || e.ty != Ty::Numeric { e } else { Ent { ty: Ty::Any, ..e } };
            let (a, b) = (self.to_f64(guess(a), strict_a), self.to_f64(guess(b), strict_b));
            let d = self.alloc_f();
            match op {
                Op::Add => self.asm.vadd(d, a, b),
                Op::Subtract => self.asm.vsub(d, a, b),
                _ => self.asm.vmul(d, a, b),
            }
            self.push(Kind::F(d), Ty::Num);
            return true;
        }
        if !both_int && mode == MODE_MIXED {
            // Sometimes integers, sometimes not: calculate with doubles.
            self.pop();
            self.pop();
            let (a, b) = (self.to_f64(a, false), self.to_f64(b, false));
            let d = self.alloc_f();
            match op {
                Op::Add => self.asm.vadd(d, a, b),
                Op::Subtract => self.asm.vsub(d, a, b),
                _ => self.asm.vmul(d, a, b),
            }
            self.push(Kind::F(d), Ty::Num);
            return true;
        }
        if !both_int && mode != 1 || both_int && mode >= 2 {
            return false;
        }
        self.pop();
        self.pop();
        let (a, b) = (self.to_small(a), self.to_small(b));
        let r = self.alloc_i();
        match op {
            Op::Add => self.asm.dp(Dp::Add, r, a, b),
            Op::Subtract => self.asm.dp(Dp::Sub, r, a, b),
            _ => {
                let slow = self.slow();
                self.asm.smull(0, LR, a, b);
                self.asm.dp_asr31(Dp::Cmp, 0, LR, 0);
                self.asm.b(Cond::Ne, slow);
                self.asm.mov(r, 0);
            }
        }
        self.push(Kind::I(r), Ty::Int);
        true
    }

    fn int_operand(&self, e: Ent) -> bool {
        e.ty.is_numeric() || e.ty == Ty::Bool || e.ty == Ty::Any && !matches!(e.kind, Kind::Const(_))
    }

    fn int_binop(&mut self, op: &Op<'gc>) {
        let (b, a) = (self.pop(), self.pop());
        let constant = match b.kind {
            Kind::Const([TAG_INTEGER, v, ..]) => Some(v),
            _ => None,
        };
        let a = self.to_i32(a);
        if let (Op::LShift | Op::RShift | Op::URShift, Some(v)) = (op, constant) {
            let kind = match op {
                Op::LShift => Shift::Lsl,
                Op::RShift => Shift::Asr,
                _ => Shift::Lsr,
            };
            if matches!(op, Op::URShift) && v & 31 == 0 {
                let slow = self.slow();
                self.asm.dp_imm(Dp::Cmp, 0, a, 0);
                self.asm.b(Cond::Lt, slow);
            }
            let r = self.alloc_i();
            self.asm.shift_imm(kind, r, a, v & 31);
            self.push(Kind::I(r), Ty::Int);
            return;
        }
        let dp = match op {
            Op::AddI => Some(Dp::Add),
            Op::SubtractI => Some(Dp::Sub),
            Op::BitAnd => Some(Dp::And),
            Op::BitOr => Some(Dp::Orr),
            Op::BitXor => Some(Dp::Eor),
            _ => None,
        };
        if let (Some(dp), Some(v)) = (dp, constant) {
            let (dp, v) = match dp {
                Dp::Add if imm12(v).is_none() => (Dp::Sub, v.wrapping_neg()),
                Dp::Sub if imm12(v).is_none() => (Dp::Add, v.wrapping_neg()),
                Dp::And if imm12(v).is_none() => (Dp::Bic, !v),
                other => (other, v),
            };
            if imm12(v).is_some() {
                let r = self.alloc_i();
                self.asm.dp_imm(dp, r, a, v);
                self.push(Kind::I(r), Ty::Int);
                return;
            }
        }
        let b = self.to_i32(b);
        if let Op::URShift = op {
            let slow = self.slow();
            self.asm.dp_imm(Dp::And, 0, b, 31);
            self.asm.shift_reg(Shift::Lsr, LR, a, 0);
            self.asm.dp_imm(Dp::Cmp, 0, LR, 0);
            self.asm.b(Cond::Lt, slow);
            let r = self.alloc_i();
            self.asm.mov(r, LR);
            self.push(Kind::I(r), Ty::Int);
            return;
        }
        let r = self.alloc_i();
        match op {
            Op::MultiplyI => self.asm.mul(r, a, b),
            Op::LShift | Op::RShift => {
                self.asm.dp_imm(Dp::And, 0, b, 31);
                self.asm.shift_reg(if matches!(op, Op::LShift) { Shift::Lsl } else { Shift::Asr }, r, a, 0);
            }
            _ => self.asm.dp(dp.expect("the other ops are handled above"), r, a, b),
        }
        self.push(Kind::I(r), Ty::Int);
    }

    // --- Comparisons and branches ---

    /// Pushes a bool: whether `cond` holds.
    fn push_flags(&mut self, cond: Cond) {
        let r = self.alloc_i();
        self.asm.dp_imm(Dp::Mov, r, 0, 0);
        self.asm.dp_imm_c(cond, Dp::Mov, r, 0, 1);
        self.push(Kind::I(r), Ty::Bool);
    }

    fn can_compare(&self, cmp: Cmp) -> bool {
        if !self.on(MASK_BRANCH) {
            return false;
        }
        let n = self.stack.len();
        let (a, b) = (self.stack[n - 2], self.stack[n - 1]);
        if matches!(cmp, Cmp::Eq | Cmp::StrictEq) {
            let null = |e: Ent| matches!(e.kind, Kind::Const([TAG_UNDEFINED | TAG_NULL, ..]));
            let memory = |e: Ent| is_object_like(e) && !matches!(e.kind, Kind::Const(_));
            if null(b) && memory(a) || null(a) && memory(b) {
                return true;
            }
            if cmp == Cmp::Eq && memory(a) && memory(b) {
                return true;
            }
            // Two values of unknown type are rarely numbers here.
            if !a.ty.is_numeric() && !b.ty.is_numeric() {
                return false;
            }
        }
        may_be_number(a) && may_be_number(b)
    }

    /// Pops two operands, compares them and returns the condition for "true".
    /// Only after `can_compare`.
    fn compare(&mut self, cmp: Cmp) -> Cond {
        let (b, a) = (self.pop(), self.pop());
        for (value, other) in [(a, b), (b, a)] {
            let Kind::Const([tag @ (TAG_UNDEFINED | TAG_NULL), ..]) = value.kind else { continue };
            let (base, off) = self.mem_of(other).expect("untyped values are in memory");
            if cmp == Cmp::StrictEq {
                self.cmp_tag(base, off, tag);
                return Cond::Eq;
            }
            let slow = self.slow();
            let (label, back) = (self.asm.label(), self.asm.label());
            self.cmp_tag(base, off, TAG_OBJECT);
            self.asm.b(Cond::Eq, label);
            self.asm.dp_imm(Dp::Cmp, 0, 0, TAG_NULL);
            self.asm.bind(back);
            self.ools.push(Ool::NullObject { label, back, base, off, slow });
            return Cond::Ls;
        }
        let memory = |e: Ent| is_object_like(e) && !matches!(e.kind, Kind::Const(_));
        if cmp == Cmp::Eq && memory(a) && memory(b) {
            return self.same_object(a, b);
        }
        if a.ty.is_int() && b.ty.is_int() {
            let ra = self.to_int(a);
            match b.kind {
                Kind::Const([_, v, ..]) if imm12(v).is_some() => self.asm.dp_imm(Dp::Cmp, 0, ra, v),
                Kind::Const([_, v, ..]) if v != 0 && imm12(v.wrapping_neg()).is_some() => {
                    self.asm.dp_imm(Dp::Cmn, 0, ra, v.wrapping_neg())
                }
                _ => {
                    let rb = self.to_int(b);
                    self.asm.dp(Dp::Cmp, 0, ra, rb);
                }
            }
            return match cmp {
                Cmp::Lt => Cond::Lt,
                Cmp::Le => Cond::Le,
                Cmp::Gt => Cond::Gt,
                Cmp::Ge => Cond::Ge,
                Cmp::Eq | Cmp::StrictEq => Cond::Eq,
            };
        }
        let da = self.to_f64(a, self.strict(a));
        if let Kind::Const([TAG_INTEGER, 0, ..] | [TAG_NUMBER, _, 0, 0]) = b.kind {
            self.asm.vcmp0(da);
        } else {
            let db = self.to_f64(b, self.strict(b));
            self.asm.vcmp(da, db);
        }
        self.asm.vmrs();
        // False when a NaN is involved, and so true when inverted.
        match cmp {
            Cmp::Lt => Cond::Mi,
            Cmp::Le => Cond::Ls,
            Cmp::Gt => Cond::Gt,
            Cmp::Ge => Cond::Ge,
            Cmp::Eq | Cmp::StrictEq => Cond::Eq,
        }
    }

    /// `==` of two values that are likely objects or null.
    fn same_object(&mut self, a: Ent, b: Ent) -> Cond {
        let slow = self.slow();
        // Only r0 and lr, so that it always finds registers. `word`: 0 is the
        // tag, 1 an object's kind, 2 its address.
        let load = |s: &mut Self, r: Reg, e: Ent, word: u32| {
            let (base, off) = s.mem_of(e).expect("untyped values are in memory");
            s.asm.ldr(r, base, off + word * 4);
        };
        // XML, QName and Namespace objects compare by content.
        let plain = |s: &mut Self, e: Ent| {
            load(s, 0, e, 1);
            s.asm.dp_imm(Dp::Cmp, 0, 0, s.layout.script_tag);
            s.asm.b(Cond::Ne, slow);
        };
        let (a_null, b_null) = (self.asm.label(), self.asm.label());
        let (differ, both_null, done) = (self.asm.label(), self.asm.label(), self.asm.label());
        let integers = self.asm.label();
        load(self, 0, a, 0);
        load(self, LR, b, 0);
        self.asm.dp_imm(Dp::Cmp, 0, 0, TAG_NULL);
        self.asm.b(Cond::Ls, a_null);
        self.asm.dp_imm(Dp::Cmp, 0, 0, TAG_OBJECT);
        self.asm.b(Cond::Ne, integers);
        self.asm.dp_imm(Dp::Cmp, 0, LR, TAG_NULL);
        self.asm.b(Cond::Ls, b_null);
        self.asm.dp_imm(Dp::Cmp, 0, LR, TAG_OBJECT);
        self.asm.b(Cond::Ne, slow);
        plain(self, a);
        plain(self, b);
        load(self, 0, a, 2);
        load(self, LR, b, 2);
        self.asm.dp(Dp::Cmp, 0, 0, LR);
        self.asm.b(Cond::Al, done);

        self.asm.bind(a_null);
        self.asm.dp_imm(Dp::Cmp, 0, LR, TAG_NULL);
        self.asm.b(Cond::Ls, both_null);
        self.asm.dp_imm(Dp::Cmp, 0, LR, TAG_OBJECT);
        self.asm.b(Cond::Ne, slow);
        plain(self, b);
        self.asm.b(Cond::Al, differ);

        self.asm.bind(b_null);
        plain(self, a);
        self.asm.bind(differ);
        self.asm.dp_imm(Dp::Cmp, 0, CTX, 0); // Never null: "not equal".
        self.asm.b(Cond::Al, done);

        self.asm.bind(integers);
        let bools = self.asm.label();
        self.asm.dp(Dp::Cmp, 0, 0, LR);
        self.asm.b(Cond::Ne, slow);
        self.asm.dp_imm(Dp::Cmp, 0, 0, TAG_BOOL);
        self.asm.b(Cond::Eq, bools);
        self.asm.dp_imm(Dp::Cmp, 0, 0, TAG_INTEGER);
        self.asm.b(Cond::Ne, slow);
        load(self, 0, a, 1);
        load(self, LR, b, 1);
        self.asm.dp(Dp::Cmp, 0, 0, LR);
        self.asm.b(Cond::Al, done);

        self.asm.bind(bools);
        let (base, off) = self.mem_of(a).expect("untyped values are in memory");
        self.asm.ldrb(0, base, off + 4);
        let (base, off) = self.mem_of(b).expect("untyped values are in memory");
        self.asm.ldrb(LR, base, off + 4);
        self.asm.dp(Dp::Cmp, 0, 0, LR);
        self.asm.b(Cond::Al, done);

        self.asm.bind(both_null);
        self.asm.dp(Dp::Cmp, 0, 0, 0);
        self.asm.bind(done);
        Cond::Eq
    }

    /// Sets the flags to "not equal" if `e` is truthy, "equal" if not.
    fn truthy(&mut self, e: Ent) {
        match e.ty {
            Ty::Bool | Ty::Int | Ty::Small => {
                let r = if e.ty == Ty::Bool { self.to_bool(e) } else { self.to_int(e) };
                self.asm.dp_imm(Dp::Cmp, 0, r, 0);
            }
            Ty::Num | Ty::Numeric => {
                let d = self.to_f64(e, false);
                self.asm.vcmp0(d);
                self.asm.vmrs();
                // NaN is false.
                self.asm.dp_c(Cond::Vs, Dp::Cmp, 0, 0, 0);
            }
            Ty::Obj => self.asm.dp_imm(Dp::Cmp, 0, CTX, 0), // Never null.
            Ty::Any => {
                let slow = self.slow();
                let (label, back) = (self.asm.label(), self.asm.label());
                let (base, off) = self.mem_of(e).expect("untyped values are in memory");
                self.cmp_tag(base, off, TAG_BOOL);
                self.asm.b(Cond::Hi, label);
                self.asm.ldrb_c(Cond::Eq, LR, base, off + 4);
                self.asm.dp_imm_c(Cond::Ne, Dp::Mov, LR, 0, 0);
                self.asm.bind(back);
                self.asm.dp_imm(Dp::Cmp, 0, LR, 0);
                self.ools.push(Ool::Truthy { label, back, base, off, slow });
            }
        }
    }

    fn branch(&mut self, op: &Op<'gc>, taken: Label) -> bool {
        let (cmp, positive) = match op {
            Op::IfLt { .. } => (Cmp::Lt, true),
            Op::IfNotLt { .. } => (Cmp::Lt, false),
            Op::IfLe { .. } => (Cmp::Le, true),
            Op::IfNotLe { .. } => (Cmp::Le, false),
            Op::IfGt { .. } => (Cmp::Gt, true),
            Op::IfNotGt { .. } => (Cmp::Gt, false),
            Op::IfGe { .. } => (Cmp::Ge, true),
            Op::IfNotGe { .. } => (Cmp::Ge, false),
            Op::IfEq { .. } => (Cmp::Eq, true),
            Op::IfNotEq { .. } => (Cmp::Eq, false),
            Op::IfStrictEq { .. } => (Cmp::StrictEq, true),
            Op::IfNotStrictEq { .. } => (Cmp::StrictEq, false),
            Op::IfTrue { .. } | Op::IfFalse { .. } => {
                let n = self.stack.len();
                if !self.on(MASK_BRANCH) || matches!(self.stack[n - 1].kind, Kind::Const(_)) {
                    return false;
                }
                // The target finds the other operands in the frame.
                for i in 0..n - 1 {
                    self.materialise(i);
                }
                let e = self.pop();
                self.truthy(e);
                self.asm.b(if matches!(op, Op::IfTrue { .. }) { Cond::Ne } else { Cond::Eq }, taken);
                return true;
            }
            _ => return false,
        };
        if !self.can_compare(cmp) {
            return false;
        }
        for i in 0..self.stack.len() - 2 {
            self.materialise(i);
        }
        let cond = self.compare(cmp);
        self.asm.b(if positive { cond } else { cond.invert() }, taken);
        true
    }

    fn helper_branch(&mut self, taken: Label, pops: usize) {
        self.materialise_all();
        self.set_sp(self.stack.len());
        self.call(rt::h_branch as unsafe extern "C" fn(_, _) -> _ as usize, self.ip);
        self.asm.dp_imm(Dp::Cmp, 0, 0, 1);
        self.asm.b(Cond::Hi, self.exit_minus_1);
        self.asm.b(Cond::Eq, taken);
        self.clobber();
        self.stack.truncate(self.stack.len() - pops);
    }

    // --- Out of line code ----------------------------------------------------

    fn ool(&mut self, ool: Ool) {
        match ool {
            Ool::Slow { label, back, ip, pre, post, pops, taken } => {
                self.asm.bind(label);
                self.slow_path(back, ip, pre, post, pops, taken);
            }
            Ool::BoxInt { label, back, r, base, off } => {
                self.asm.bind(label);
                self.asm.vmov_s_r(0, r);
                self.asm.vcvt_f64_s32(0, 0);
                self.store_tag(TAG_NUMBER, base, off);
                self.asm.vstr(0, base, off + 8);
                self.asm.b(Cond::Al, back);
            }
            Ool::LoadInt { label, back, r, base, off } => {
                self.asm.bind(label);
                self.asm.vldr(0, base, off + 8);
                self.asm.vcvt_s32_f64(0, 0);
                self.asm.vmov_r_s(r, 0);
                self.asm.b(Cond::Al, back);
            }
            Ool::IntToF { label, back, d, base, off, slow } => {
                self.asm.bind(label);
                if let Some(slow) = slow {
                    self.asm.dp_imm(Dp::Cmp, 0, 0, TAG_INTEGER);
                    self.asm.b(Cond::Ne, slow);
                }
                self.asm.vldr_s(0, base, off + 4);
                self.asm.vcvt_f64_s32(d, 0);
                self.asm.b(Cond::Al, back);
            }
            Ool::ToInt { label, back, r, base, off, slow } => {
                self.asm.bind(label);
                self.asm.dp_imm(Dp::Cmp, 0, 0, TAG_NUMBER);
                self.asm.b(Cond::Ne, slow);
                self.asm.vldr(1, base, off + 8);
                self.trunc(r, 1, slow);
                self.asm.b(Cond::Al, back);
            }
            Ool::Truthy { label, back, base, off, slow } => {
                self.asm.bind(label);
                self.asm.ldr(LR, base, off + 4);
                self.asm.dp_imm(Dp::Cmp, 0, 0, TAG_INTEGER);
                self.asm.b(Cond::Eq, back);
                self.asm.dp_imm(Dp::Cmp, 0, 0, TAG_OBJECT);
                self.asm.b(Cond::Ne, slow);
                self.asm.dp_imm(Dp::Mov, LR, 0, 1);
                self.asm.b(Cond::Al, back);
            }
            Ool::NullObject { label, back, base, off, slow } => {
                self.asm.bind(label);
                self.asm.ldr(LR, base, off + 4);
                self.asm.dp_imm(Dp::Cmp, 0, LR, self.layout.xml_tag);
                self.asm.b(Cond::Eq, slow);
                self.asm.dp_imm(Dp::Cmp, 0, LR, self.layout.xml_list_tag);
                self.asm.b(Cond::Eq, slow);
                self.asm.dp_imm(Dp::Cmp, 0, 0, TAG_NULL);
                self.asm.b(Cond::Al, back);
            }
            Ool::Loop { label, target } => {
                self.asm.bind(label);
                self.timeout_and_branch(target);
            }
        }
    }

    fn slow_path(&mut self, back: Label, ip: usize, pre: Snapshot, post: Snapshot, pops: usize, taken: Option<Label>) {
        let deopt = self.asm.label();
        let mut deopts = false;
        self.cache = pre.cache;
        for (i, e) in pre.stack.iter().enumerate() {
            let home = self.home(i);
            if e.kind != Kind::Home(home) {
                self.store_frame(*e, home, false);
            }
        }
        self.set_sp(pre.stack.len());
        // Whether `strict` guessed that a number is a `Number`.
        let guessed = self.site_mode(ip) == 0;
        if let Some(taken) = taken {
            let guessed = guessed && matches!(self.ops[ip], Op::IfLt { .. } | Op::IfNotLt { .. } | Op::IfLe { .. } | Op::IfNotLe { .. }
                | Op::IfGt { .. } | Op::IfNotGt { .. } | Op::IfGe { .. } | Op::IfNotGe { .. });
            type Helper = unsafe extern "C" fn(*mut rt::Ctx<'static>, u32) -> u32;
            let helper = if guessed { rt::h_wrong_branch as Helper } else { rt::h_branch as Helper };
            self.call(helper as usize, ip);
            self.asm.dp_imm(Dp::Cmp, 0, 0, 1);
            self.asm.b(Cond::Hi, self.exit_minus_1);
            self.asm.b(Cond::Eq, taken);
        } else {
            let guessed = guessed && matches!(self.ops[ip], Op::Add | Op::Subtract | Op::Multiply | Op::Divide | Op::LessThan
                | Op::LessEquals | Op::GreaterThan | Op::GreaterEquals);
            let helper = if guessed { rt::h_wrong_guess as unsafe extern "C" fn(_, _) -> _ as usize } else { rt::helper_for(&self.ops[ip]) };
            self.call(helper, ip);
            self.asm.dp_imm(Dp::Cmp, 0, 0, 0);
            self.asm.b(Cond::Ne, self.exit);
        }

        // What the code at `back` takes for granted and the op didn't promise.
        for k in 0..post.types.len() {
            if post.types[k] != pre.types[k] && post.types[k] != Ty::Any {
                self.check_type(k as u32, post.types[k], deopt);
                deopts = true;
            }
        }
        for i in pre.stack.len() - pops..post.stack.len() {
            if post.stack[i].ty != Ty::Any {
                self.check_type(self.home(i), post.stack[i].ty, deopt);
                deopts = true;
            }
        }

        let mut slot_regs = 0u32;
        for k in 0..post.types.len() {
            let (base, off) = match post.cache[k] {
                Cache::None => continue,
                _ => self.frame_addr(k as u32),
            };
            match post.cache[k] {
                Cache::F(d) => self.asm.vldr(d, base, off + 8),
                Cache::I(r) if post.types[k] == Ty::Bool => self.asm.ldrb(r, base, off + 4),
                Cache::I(r) => self.load_int(r, base, off, post.types[k]),
                Cache::Slots(r, _) => {
                    slot_regs |= 1 << r;
                    self.asm.ldr(0, base, off + 8);
                    self.asm.ldr(r, 0, self.layout.slots);
                }
                Cache::None => {}
            }
        }
        let mut refs: Vec<(Reg, u32)> = vec![];
        for i in 0..post.stack.len() {
            let home = self.home(i);
            match post.stack[i].kind {
                Kind::F(d) => {
                    let (base, off) = self.frame_addr(home);
                    self.asm.vldr(d, base, off + 8);
                }
                Kind::I(r) => {
                    let (base, off) = self.frame_addr(home);
                    if post.stack[i].ty == Ty::Bool {
                        self.asm.ldrb(r, base, off + 4);
                    } else {
                        self.load_int(r, base, off, post.stack[i].ty);
                    }
                }
                // The slot itself, through its object's cached slots...
                Kind::Ref(r, _) if slot_regs >> r & 1 == 1 => {}
                // ...or the copy in the frame.
                Kind::Ref(r, off) => match refs.iter().find(|(other, _)| *other == r) {
                    Some((_, other)) if *other == off => {}
                    Some(_) => {
                        self.asm.b(Cond::Al, deopt);
                        deopts = true;
                    }
                    None => {
                        refs.push((r, off));
                        self.asm.mov_imm(0, (home * 16).wrapping_sub(off));
                        self.asm.dp(Dp::Add, r, FRAME, 0);
                    }
                },
                _ => {}
            }
        }
        self.asm.b(Cond::Al, back);

        self.asm.bind(deopt);
        if deopts {
            self.call(rt::h_deopt as unsafe extern "C" fn(_, _) -> _ as usize, ip);
            self.asm.b(Cond::Al, self.exit);
        }
    }

    /// Goes to `deopt` unless the value at frame index `index` is a `ty`.
    fn check_type(&mut self, index: u32, ty: Ty, deopt: Label) {
        let (base, off) = self.frame_addr(index);
        self.asm.ldr(0, base, off);
        let tag = match ty {
            Ty::Num => TAG_NUMBER,
            Ty::Small => TAG_INTEGER,
            Ty::Bool => TAG_BOOL,
            Ty::Obj => TAG_OBJECT,
            Ty::Numeric => {
                self.asm.dp_imm(Dp::Sub, 0, 0, TAG_NUMBER);
                self.asm.dp_imm(Dp::Cmp, 0, 0, 1);
                self.asm.b(Cond::Hi, deopt);
                return;
            }
            Ty::Int => {
                let ok = self.asm.label();
                self.asm.dp_imm(Dp::Cmp, 0, 0, TAG_INTEGER);
                self.asm.b(Cond::Eq, ok);
                self.asm.dp_imm(Dp::Cmp, 0, 0, TAG_NUMBER);
                self.asm.b(Cond::Ne, deopt);
                self.asm.vldr(0, base, off + 8);
                self.asm.vcvt_s32_f64(2, 0);
                self.asm.vcvt_f64_s32(1, 2);
                self.asm.vcmp(0, 1);
                self.asm.vmrs();
                self.asm.b(Cond::Ne, deopt);
                self.asm.bind(ok);
                return;
            }
            Ty::Any => return,
        };
        self.asm.dp_imm(Dp::Cmp, 0, 0, tag);
        self.asm.b(Cond::Ne, deopt);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cmp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    StrictEq,
}

fn number_const(value: f64) -> Kind {
    let bits = value.to_bits();
    Kind::Const([TAG_NUMBER, 0, bits as u32, (bits >> 32) as u32])
}

/// Not known to be something other than an object, and in memory (or a constant object).
pub(super) fn is_object_like(e: Ent) -> bool {
    matches!(e.ty, Ty::Any | Ty::Obj) && !matches!(e.kind, Kind::Const([TAG_UNDEFINED | TAG_NULL | TAG_STRING, ..]))
}

pub(super) fn may_be_number(e: Ent) -> bool {
    e.ty.is_numeric() || e.ty == Ty::Any && !matches!(e.kind, Kind::Const(_))
}

/// The words of `value`; words its variant doesn't use are unspecified.
pub fn value_words(value: Value<'_>) -> [u32; 4] {
    let mut words = [std::mem::MaybeUninit::<u32>::zeroed(); 4];
    unsafe {
        std::ptr::copy_nonoverlapping((&raw const value).cast::<std::mem::MaybeUninit<u32>>(), words.as_mut_ptr(), 4);
        let tag = words[0].assume_init();
        let mut out = [tag, 0, 0, 0];
        match tag {
            TAG_BOOL => out[1] = (&raw const value).cast::<u8>().add(4).read().into(),
            TAG_INTEGER | TAG_STRING => out[1] = words[1].assume_init(),
            TAG_NUMBER => {
                out[2] = words[2].assume_init();
                out[3] = words[3].assume_init();
            }
            TAG_OBJECT => {
                out[1] = words[1].assume_init();
                out[2] = words[2].assume_init();
            }
            _ => {}
        }
        out
    }
}

/// The pointer inside a one-`Gc` type.
pub fn gc_word<T: Copy>(value: &T) -> u32 {
    assert_eq!(size_of::<T>(), 4);
    unsafe { std::mem::transmute_copy(value) }
}
