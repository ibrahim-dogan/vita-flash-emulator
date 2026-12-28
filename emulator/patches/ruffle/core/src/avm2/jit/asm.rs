//! RuffleVita: a small ARMv7 (A32) assembler for the AVM2 JIT.
//!
//! Only the encodings the code generator uses. Every encoder checks its
//! ranges; a value that doesn't fit marks the buffer as failed, and the method
//! stays interpreted.

pub type Reg = u8;
/// A double register, d0..d31.
pub type DReg = u8;

pub const LR: Reg = 14;
pub const PC: Reg = 15;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Cond {
    Eq = 0,
    Ne = 1,
    Hs = 2,
    Lo = 3,
    Mi = 4,
    Pl = 5,
    Vs = 6,
    Vc = 7,
    Hi = 8,
    Ls = 9,
    Ge = 10,
    Lt = 11,
    Gt = 12,
    Le = 13,
    Al = 14,
}

impl Cond {
    pub fn invert(self) -> Cond {
        use Cond::*;
        match self {
            Eq => Ne,
            Ne => Eq,
            Hs => Lo,
            Lo => Hs,
            Mi => Pl,
            Pl => Mi,
            Vs => Vc,
            Vc => Vs,
            Hi => Ls,
            Ls => Hi,
            Ge => Lt,
            Lt => Ge,
            Gt => Le,
            Le => Gt,
            Al => Al,
        }
    }
}

/// Data-processing opcodes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Dp {
    And = 0,
    Eor = 1,
    Sub = 2,
    Rsb = 3,
    Add = 4,
    Tst = 8,
    Cmp = 10,
    Cmn = 11,
    Orr = 12,
    Mov = 13,
    Bic = 14,
    Mvn = 15,
}

impl Dp {
    fn sets_only_flags(self) -> bool {
        matches!(self, Dp::Tst | Dp::Cmp | Dp::Cmn)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Shift {
    Lsl = 0,
    Lsr = 1,
    Asr = 2,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Label(pub u32);

const UNBOUND: u32 = u32::MAX;

#[derive(Default)]
pub struct Asm {
    pub code: Vec<u32>,
    labels: Vec<u32>,
    fixups: Vec<(u32, Label)>,
    pub failed: Option<&'static str>,
}

/// `value` as an A32 modified immediate (8 bits rotated right by an even amount).
pub fn imm12(value: u32) -> Option<u32> {
    (0..16).find_map(|rot| {
        let v = value.rotate_left(rot * 2);
        (v < 256).then_some(rot << 8 | v)
    })
}

fn d_hi(d: DReg) -> u32 {
    u32::from(d >> 4) & 1
}
fn d_lo(d: DReg) -> u32 {
    u32::from(d & 15)
}

impl Asm {
    pub fn fail(&mut self, why: &'static str) {
        self.failed.get_or_insert(why);
    }

    pub fn emit(&mut self, word: u32) {
        self.code.push(word);
    }

    pub fn label(&mut self) -> Label {
        self.labels.push(UNBOUND);
        Label(self.labels.len() as u32 - 1)
    }

    pub fn bind(&mut self, label: Label) {
        debug_assert_eq!(self.labels[label.0 as usize], UNBOUND);
        self.labels[label.0 as usize] = self.code.len() as u32;
    }

    /// Where `rewind` can go back to. Labels made since then may no longer be used.
    pub fn mark(&self) -> (usize, usize, Option<&'static str>) {
        (self.code.len(), self.fixups.len(), self.failed)
    }

    pub fn rewind(&mut self, (code, fixups, failed): (usize, usize, Option<&'static str>)) {
        self.code.truncate(code);
        self.fixups.truncate(fixups);
        self.failed = failed;
    }

    pub fn offset(&self, label: Label) -> Option<u32> {
        let at = self.labels[label.0 as usize];
        (at != UNBOUND).then_some(at)
    }

    /// Patches every branch. All labels that are used must be bound.
    pub fn finish(&mut self) {
        for (at, label) in std::mem::take(&mut self.fixups) {
            let target = self.labels[label.0 as usize];
            if target == UNBOUND {
                self.fail("branch to an unbound label");
                return;
            }
            let delta = target as i32 - at as i32 - 2;
            if !(-(1 << 23)..(1 << 23)).contains(&delta) {
                self.fail("branch out of range");
                return;
            }
            self.code[at as usize] |= delta as u32 & 0x00FF_FFFF;
        }
    }

    // --- Control ---

    pub fn b(&mut self, cond: Cond, label: Label) {
        self.fixups.push((self.code.len() as u32, label));
        self.emit((cond as u32) << 28 | 0x0A00_0000);
    }
    pub fn blx(&mut self, rm: Reg) {
        self.emit(0xE12F_FF30 | u32::from(rm));
    }
    pub fn bx(&mut self, rm: Reg) {
        self.emit(0xE12F_FF10 | u32::from(rm));
    }
    pub fn push(&mut self, regs: &[Reg]) {
        self.emit(0xE92D_0000 | regs.iter().fold(0, |m, r| m | 1 << r));
    }
    pub fn pop(&mut self, regs: &[Reg]) {
        self.emit(0xE8BD_0000 | regs.iter().fold(0, |m, r| m | 1 << r));
    }
    pub fn vpush(first: DReg, count: u32) -> u32 {
        0xED2D_0B00 | d_hi(first) << 22 | d_lo(first) << 12 | count * 2
    }
    pub fn vpop(first: DReg, count: u32) -> u32 {
        0xECBD_0B00 | d_hi(first) << 22 | d_lo(first) << 12 | count * 2
    }
    pub const NOP: u32 = 0xE1A0_0000; // mov r0, r0

    // --- Integer ---

    pub fn dp_imm_c(&mut self, cond: Cond, op: Dp, rd: Reg, rn: Reg, value: u32) {
        let Some(imm) = imm12(value) else {
            self.fail("immediate not encodable");
            return;
        };
        let s = u32::from(op.sets_only_flags());
        self.emit((cond as u32) << 28 | 1 << 25 | (op as u32) << 21 | s << 20 | u32::from(rn) << 16 | u32::from(rd) << 12 | imm);
    }
    pub fn dp_imm(&mut self, op: Dp, rd: Reg, rn: Reg, value: u32) {
        self.dp_imm_c(Cond::Al, op, rd, rn, value);
    }
    pub fn dp_c(&mut self, cond: Cond, op: Dp, rd: Reg, rn: Reg, rm: Reg) {
        let s = u32::from(op.sets_only_flags());
        self.emit((cond as u32) << 28 | (op as u32) << 21 | s << 20 | u32::from(rn) << 16 | u32::from(rd) << 12 | u32::from(rm));
    }
    pub fn dp(&mut self, op: Dp, rd: Reg, rn: Reg, rm: Reg) {
        self.dp_c(Cond::Al, op, rd, rn, rm);
    }
    /// `add rd, rn, rm, lsl #amount`
    pub fn add_lsl(&mut self, rd: Reg, rn: Reg, rm: Reg, amount: u32) {
        self.emit(0xE080_0000 | u32::from(rn) << 16 | u32::from(rd) << 12 | (amount & 31) << 7 | u32::from(rm));
    }
    /// `op rd, rn, rm, asr #31`
    pub fn dp_asr31(&mut self, op: Dp, rd: Reg, rn: Reg, rm: Reg) {
        let s = u32::from(op.sets_only_flags());
        self.emit(0xE000_0000 | (op as u32) << 21 | s << 20 | u32::from(rn) << 16 | u32::from(rd) << 12 | 31 << 7 | 2 << 5 | u32::from(rm));
    }
    pub fn mov(&mut self, rd: Reg, rm: Reg) {
        if rd != rm {
            self.dp(Dp::Mov, rd, 0, rm);
        }
    }
    pub fn movw(&mut self, rd: Reg, v: u32) {
        self.emit(0xE300_0000 | (v >> 12 & 0xF) << 16 | u32::from(rd) << 12 | v & 0xFFF);
    }
    pub fn movt(&mut self, rd: Reg, v: u32) {
        self.emit(0xE340_0000 | (v >> 12 & 0xF) << 16 | u32::from(rd) << 12 | v & 0xFFF);
    }
    pub fn mov_imm(&mut self, rd: Reg, value: u32) {
        if imm12(value).is_some() {
            self.dp_imm(Dp::Mov, rd, 0, value);
        } else if imm12(!value).is_some() {
            self.dp_imm(Dp::Mvn, rd, 0, !value);
        } else {
            self.movw(rd, value & 0xFFFF);
            if value >> 16 != 0 {
                self.movt(rd, value >> 16);
            }
        }
    }
    pub fn shift_imm(&mut self, kind: Shift, rd: Reg, rm: Reg, amount: u32) {
        debug_assert!(amount < 32);
        if amount == 0 {
            self.dp(Dp::Mov, rd, 0, rm);
        } else {
            self.emit(0xE1A0_0000 | u32::from(rd) << 12 | amount << 7 | (kind as u32) << 5 | u32::from(rm));
        }
    }
    pub fn shift_reg(&mut self, kind: Shift, rd: Reg, rm: Reg, rs: Reg) {
        self.emit(0xE1A0_0010 | u32::from(rd) << 12 | u32::from(rs) << 8 | (kind as u32) << 5 | u32::from(rm));
    }
    pub fn mul(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.emit(0xE000_0090 | u32::from(rd) << 16 | u32::from(rm) << 8 | u32::from(rn));
    }
    pub fn smull(&mut self, lo: Reg, hi: Reg, rn: Reg, rm: Reg) {
        self.emit(0xE0C0_0090 | u32::from(hi) << 16 | u32::from(lo) << 12 | u32::from(rm) << 8 | u32::from(rn));
    }

    fn mem(&mut self, cond: Cond, base: u32, rt: Reg, rn: Reg, off: u32) {
        if off > 4095 {
            self.fail("load/store offset");
            return;
        }
        self.emit((cond as u32) << 28 | base | u32::from(rn) << 16 | u32::from(rt) << 12 | off);
    }
    pub fn ldr(&mut self, rt: Reg, rn: Reg, off: u32) {
        self.mem(Cond::Al, 0x0590_0000, rt, rn, off);
    }
    pub fn ldr_c(&mut self, cond: Cond, rt: Reg, rn: Reg, off: u32) {
        self.mem(cond, 0x0590_0000, rt, rn, off);
    }
    pub fn str(&mut self, rt: Reg, rn: Reg, off: u32) {
        self.mem(Cond::Al, 0x0580_0000, rt, rn, off);
    }
    pub fn str_c(&mut self, cond: Cond, rt: Reg, rn: Reg, off: u32) {
        self.mem(cond, 0x0580_0000, rt, rn, off);
    }
    pub fn ldrb(&mut self, rt: Reg, rn: Reg, off: u32) {
        self.mem(Cond::Al, 0x05D0_0000, rt, rn, off);
    }
    pub fn ldrb_c(&mut self, cond: Cond, rt: Reg, rn: Reg, off: u32) {
        self.mem(cond, 0x05D0_0000, rt, rn, off);
    }

    // --- VFP ---

    fn vmem(&mut self, base: u32, vd: u32, d: u32, rn: Reg, off: u32) {
        if off > 1020 || off & 3 != 0 {
            self.fail("vldr/vstr offset");
            return;
        }
        self.emit(base | d << 22 | u32::from(rn) << 16 | vd << 12 | off >> 2);
    }
    pub fn vldr(&mut self, d: DReg, rn: Reg, off: u32) {
        self.vmem(0xED90_0B00, d_lo(d), d_hi(d), rn, off);
    }
    pub fn vstr(&mut self, d: DReg, rn: Reg, off: u32) {
        self.vmem(0xED80_0B00, d_lo(d), d_hi(d), rn, off);
    }
    pub fn vldr_s(&mut self, s: u8, rn: Reg, off: u32) {
        self.vmem(0xED90_0A00, u32::from(s >> 1), u32::from(s & 1), rn, off);
    }
    fn v3(&mut self, base: u32, d: DReg, n: DReg, m: DReg) {
        self.emit(base | d_hi(d) << 22 | d_lo(n) << 16 | d_lo(d) << 12 | d_hi(n) << 7 | d_hi(m) << 5 | d_lo(m));
    }
    pub fn vadd(&mut self, d: DReg, n: DReg, m: DReg) {
        self.v3(0xEE30_0B00, d, n, m);
    }
    pub fn vsub(&mut self, d: DReg, n: DReg, m: DReg) {
        self.v3(0xEE30_0B40, d, n, m);
    }
    pub fn vmul(&mut self, d: DReg, n: DReg, m: DReg) {
        self.v3(0xEE20_0B00, d, n, m);
    }
    pub fn vdiv(&mut self, d: DReg, n: DReg, m: DReg) {
        self.v3(0xEE80_0B00, d, n, m);
    }
    pub fn vneg(&mut self, d: DReg, m: DReg) {
        self.v3(0xEEB1_0B40, d, 0, m);
    }
    pub fn vabs(&mut self, d: DReg, m: DReg) {
        self.v3(0xEEB0_0BC0, d, 0, m);
    }
    pub fn vsqrt(&mut self, d: DReg, m: DReg) {
        self.v3(0xEEB1_0BC0, d, 0, m);
    }
    pub fn vmov(&mut self, d: DReg, m: DReg) {
        if d != m {
            self.v3(0xEEB0_0B40, d, 0, m);
        }
    }
    /// `vmov.f64 d, #imm8`; returns false if `value` has no such encoding.
    pub fn vmov_imm(&mut self, d: DReg, value: f64) -> bool {
        let bits = value.to_bits();
        // aBbbbbbb bbcdefgh 0...0
        if bits & 0x0000_FFFF_FFFF_FFFF != 0 {
            return false;
        }
        let top = (bits >> 48) as u32;
        let b = top >> 13 & 1;
        let expected = (b ^ 1) << 14 | if b == 1 { 0x3FC0 } else { 0 };
        if top & 0x7FC0 != expected {
            return false;
        }
        let imm8 = (top >> 8 & 0x80) | b << 6 | (top & 0x3F);
        self.emit(0xEEB0_0B00 | d_hi(d) << 22 | (imm8 >> 4) << 16 | d_lo(d) << 12 | imm8 & 0xF);
        true
    }
    pub fn vcmp(&mut self, d: DReg, m: DReg) {
        self.v3(0xEEB4_0B40, d, 0, m);
    }
    pub fn vcmp0(&mut self, d: DReg) {
        self.v3(0xEEB5_0B40, d, 0, 0);
    }
    /// Copies the VFP comparison flags to the integer ones.
    pub fn vmrs(&mut self) {
        self.emit(0xEEF1_FA10);
    }
    /// Double from the signed int in single register `s` (0..31).
    pub fn vcvt_f64_s32(&mut self, d: DReg, s: u8) {
        self.emit(0xEEB8_0BC0 | d_hi(d) << 22 | d_lo(d) << 12 | u32::from(s & 1) << 5 | u32::from(s >> 1));
    }
    /// Signed int (rounded towards zero, saturating) into `s` from a double.
    pub fn vcvt_s32_f64(&mut self, s: u8, m: DReg) {
        self.emit(0xEEBD_0BC0 | u32::from(s & 1) << 22 | u32::from(s >> 1) << 12 | d_hi(m) << 5 | d_lo(m));
    }
    pub fn vmov_s_r(&mut self, s: u8, rt: Reg) {
        self.emit(0xEE00_0A10 | u32::from(s >> 1) << 16 | u32::from(rt) << 12 | u32::from(s & 1) << 7);
    }
    pub fn vmov_r_s(&mut self, rt: Reg, s: u8) {
        self.emit(0xEE10_0A10 | u32::from(s >> 1) << 16 | u32::from(rt) << 12 | u32::from(s & 1) << 7);
    }
    /// `d = hi:lo`
    pub fn vmov_d_rr(&mut self, d: DReg, lo: Reg, hi: Reg) {
        self.emit(0xEC40_0B10 | u32::from(hi) << 16 | u32::from(lo) << 12 | d_hi(d) << 5 | d_lo(d));
    }
}
