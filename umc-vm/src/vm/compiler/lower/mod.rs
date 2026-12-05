//! Lowers a basic block of UMC instructions to native code through an Emitter
//! Each instruction family has its own file, this one drives the block and dispatches

mod address;
mod cast;
mod control;
mod debug;
mod float;
mod int;
mod mem;
mod operand;

use std::ops::Range;

use umc_model::instructions::*;
use umc_model::reg_model::RegOrConstant;

use crate::vm::compiler::frame::FrameSlot;
use crate::vm::compiler::jit::Table;
use crate::vm::compiler::{BlockExit, CompileError, frame::FrameLayout};
use crate::vm::compiler::{INTERPRET_BIT, emit::*};
use crate::vm::helper;

pub(crate) struct Lowered {
    pub code: Vec<u8>,
}

// mem view lives in homes VIEW_HOME.. (H3 / H4)
const VIEW_HOME: usize = 3;
const VIEW_PTR: Tmp = Tmp::H3;
const VIEW_LEN: Tmp = Tmp::H4;

/// whether the block carries on after an instruction
enum Flow {
    Next,
    End,
}

/// state shared by every instruction lowered in a block
struct Ctx<'a, E: Emitter> {
    e: E,
    layout: &'a mut FrameLayout,
    table: Table,
    // out-of-line BlockExit::Interpret stubs, emitted after main code
    bails: Vec<(Label, usize)>,
    // which slot each home reg mirrors
    homes: [Option<(FrameSlot, OpWidth)>; 5],
    fhomes: [Option<(FrameSlot, OpWidth)>; 5],
    // round robin victims
    next_home: usize,
    next_fhome: usize,
    // block slots whose data ptr / len sit in VIEW_PTR / VIEW_LEN, all holding the same block
    // valid until one is stored to or a host call runs (alloc / free can move or shrink blocks)
    view: Vec<FrameSlot>,
    // instruction currently being lowered
    pc: usize,
    entry: usize,
    // label for each pc in entry..end that an in-block jump lands on
    pc_labels: Vec<Option<Label>>,
}

impl<'a, E: Emitter> Ctx<'a, E> {
    fn new(program: &[Instruction], range: Range<usize>, layout: &'a mut FrameLayout, table: Table) -> Self {
        let mut e = E::new();
        let mut pc_labels = vec![None; range.len()];
        let mut mark = |t: usize| {
            if range.contains(&t) {
                pc_labels[t - range.start].get_or_insert_with(|| e.new_label());
            }
        };
        for i in range.clone() {
            match &program[i] {
                Instruction::Jmp(t) | Instruction::Jal(t, _) => {
                    if let RegOrConstant::Const(t) = t {
                        mark(*t);
                    }
                }
                Instruction::Bz(t, _) | Instruction::Bnz(t, _) => {
                    if let RegOrConstant::Const(t) = t {
                        mark(*t);
                    }
                    mark(i + 1); // not-taken path
                }
                _ => {}
            }
        }
        let pc = range.start;
        Self {
            e,
            layout,
            table,
            bails: Vec::new(),
            homes: [None; 5],
            fhomes: [None; 5],
            next_home: 0,
            next_fhome: 0,
            view: Vec::new(),
            pc,
            entry: pc,
            pc_labels,
        }
    }

    fn pc_label(&self, pc: usize) -> Option<Label> {
        self.pc_labels.get(pc.checked_sub(self.entry)?).copied().flatten()
    }

    /// first pc at or after `from` that an in-block jump lands on
    fn next_target(&self, from: usize) -> Option<usize> {
        (from..self.entry + self.pc_labels.len()).find(|&p| self.pc_label(p).is_some())
    }

    /// return from compiled code, continuing at `to`
    fn exit(&mut self, to: BlockExit) {
        if let BlockExit::Goto(pc) = to
            && let Some(l) = self.pc_label(pc)
        {
            return self.e.jump(l);
        }
        match to {
            BlockExit::Goto(pc) if pc < self.table.len => {
                self.e
                    .dispatch_static(pc as u64, (self.table.base + pc * 8) as u64);
            }
            BlockExit::Goto(pc) => return self.e.ret_exit(pc as u64),
            BlockExit::Interpret(pc) => self.e.ret_exit(INTERPRET_BIT | pc as u64),
        }
    }

    /// return from compiled code, continuing at pc in slot
    fn exit_slot(&mut self, slot: FrameSlot) {
        self.e
            .dispatch_slot(slot, self.table.base as u64, self.table.len as u64);
    }

    /// hand current instruction to the interpreter when lhs cond rhs holds at runtime
    fn bail_if(&mut self, cond: CmpCond, lhs: Tmp, rhs: Src, w: OpWidth, s: Signedness) {
        let bail = self.bail_label();
        self.e.branch_cmp(cond, lhs, rhs, w, s, bail);
    }

    /// label that hands current instruction to the interpreter when jumped to
    fn bail_label(&mut self) -> Label {
        let bail = self.e.new_label();
        self.bails.push((bail, self.pc));
        bail
    }

    fn unsupported(&self, reason: &'static str) -> CompileError {
        CompileError::Unsupported {
            pc: self.pc,
            reason,
        }
    }

    fn finish(mut self) -> Result<Lowered, CompileError> {
        for (label, pc) in std::mem::take(&mut self.bails) {
            self.e.bind(label);
            self.exit(BlockExit::Interpret(pc));
        }
        Ok(Lowered {
            code: self.e.finish().map_err(CompileError::Emit)?,
        })
    }

    // wrapper functions for storing to slots to work with cache
    fn load_slot(&mut self, t: Tmp, slot: FrameSlot, w: OpWidth) {
        if let Some(h) = self.home_of(slot, w) {
            self.e.mov_rr(t, h, w);
        } else {
            self.e.load_slot(t, slot, w);
            self.bind(slot, t, w);
        }
    }
    fn fload_slot(&mut self, f: FTmp, slot: FrameSlot, w: OpWidth) {
        if let Some(h) = self.fhome_of(slot, w) {
            self.e.fmov_rr(f, h, w);
        } else {
            self.e.fload_slot(f, slot, w);
            self.fbind(slot, f, w);
        }
    }
    fn store_slot(&mut self, slot: FrameSlot, t: Tmp, w: OpWidth) {
        self.invalidate(slot);
        self.view.retain(|s| *s != slot);
        self.e.store_slot(slot, t, w);
    }
    fn fstore_slot(&mut self, slot: FrameSlot, f: FTmp, w: OpWidth) {
        self.finvalidate(slot);
        self.e.fstore_slot(slot, f, w);
    }
    // host calls clobber caller-saved homes (r8 / r9, all of arm x11-15)
    // adn they can also write any slot through Arg::Frame
    // so clear cache
    fn call_host(&mut self, f: usize, args: &[Arg]) {
        self.clear();
        self.e.call_host(f, args);
    }

    fn home_of(&mut self, slot: FrameSlot, w: OpWidth) -> Option<Tmp> {
        for (i, h) in self.homes.iter_mut().enumerate() {
            if let Some((s, h_w)) = h {
                if *s != slot {
                    continue;
                }
                // both slot and width match returns home Tmp
                // or if stored slot is W64 and check is for W32, since the bottom 32 bits will be the same
                if *h_w == w || (*h_w == OpWidth::W64 && w == OpWidth::W32) {
                    return Some(home_from_idx(i));
                }
                // width mismatch should drop entry
                *h = None;
            }
        }
        None
    }
    fn fhome_of(&mut self, slot: FrameSlot, w: OpWidth) -> Option<FTmp> {
        for (i, h) in self.fhomes.iter_mut().enumerate() {
            if let Some((s, h_w)) = h {
                if *s != slot {
                    continue;
                }
                if *h_w == w {
                    return Some(fhome_from_idx(i));
                }
                // Width mismatch: drop the entry
                *h = None;
            }
        }
        None
    }

    fn bind(&mut self, slot: FrameSlot, t: Tmp, w: OpWidth) {
        self.invalidate(slot);
        // the last two homes belong to the mem view while it is live
        let i = if self.view.is_empty() {
            self.next_home
        } else {
            self.next_home % VIEW_HOME
        };
        self.homes[i] = Some((slot, w));
        self.e.mov_rr(home_from_idx(i), t, w);
        self.next_home = (i + 1) % 5;
    }
    fn fbind(&mut self, slot: FrameSlot, f: FTmp, w: OpWidth) {
        self.finvalidate(slot);
        self.fhomes[self.next_fhome] = Some((slot, w));
        self.e.fmov_rr(fhome_from_idx(self.next_fhome), f, w);
        self.next_fhome = (self.next_fhome + 1) % 5;
    }

    fn invalidate(&mut self, slot: FrameSlot) {
        for h in &mut self.homes {
            if matches!(h, Some((s, _)) if *s == slot) {
                *h = None;
            }
        }
    }
    fn finvalidate(&mut self, slot: FrameSlot) {
        for h in &mut self.fhomes {
            if matches!(h, Some((s, _)) if *s == slot) {
                *h = None;
            }
        }
    }

    fn clear(&mut self) {
        self.view.clear();
        self.homes = [None; 5];
        self.fhomes = [None; 5];
    }
}

pub(crate) fn lower_block<E: Emitter>(
    program: &[Instruction],
    range: Range<usize>,
    layout: &mut FrameLayout,
    table: Table,
) -> Result<Lowered, CompileError> {
    if range.is_empty() {
        return Err(CompileError::EmptyBlock { pc: range.start });
    }
    let mut cx = Ctx::<E>::new(program, range.clone(), layout, table);

    let mut pc = range.start;
    while pc < range.end {
        cx.pc = pc;
        if let Some(l) = cx.pc_label(pc) {
            // other paths land here with different home regs; cache is write-through so forgetting it is enough
            cx.clear();
            cx.e.bind(l);
        }
        // never fuse across a jump target, its label must be bound at its own pc
        let stop = cx.next_target(pc + 1).unwrap_or(range.end);
        let fused = mem::gep(&mut cx, &program[pc..stop])?;
        if fused > 0 {
            pc += fused;
            continue;
        }
        if let Flow::End = lower_instr(&mut cx, &program[pc])? {
            // no fallthrough: code after here is only reachable through an in-block jump
            match cx.next_target(pc + 1) {
                Some(t) => pc = t,
                None => return cx.finish(),
            }
            continue;
        }
        pc += 1;
    }

    // fallthrough exit at end of block
    cx.exit(BlockExit::Goto(range.end));
    cx.finish()
}

fn lower_instr<E: Emitter>(cx: &mut Ctx<E>, instr: &Instruction) -> Result<Flow, CompileError> {
    match instr {
        Instruction::Nop => Ok(Flow::Next),
        Instruction::Mov(MovParams::UnsignedInt(dst, s)) => int::mov(cx, dst, s),
        Instruction::Mov(MovParams::SignedInt(dst, s)) => int::mov(cx, dst, s),
        Instruction::Mov(MovParams::Float(dst, s)) => float::mov(cx, dst, s),
        Instruction::Mov(MovParams::InstrAddress(dst, s)) => address::mov_iaddr(cx, dst, s),
        Instruction::Mov(MovParams::MemAddress(dst, s)) => mem::mov(cx, dst, s),
        Instruction::Add(AddParams::MemAddress(dst, base, off)) => mem::add(cx, dst, base, off),
        Instruction::Add(AddParams::UnsignedInt(ConsistentOp::Single(dst, lhs, rhs))) => {
            int::binop(cx, AluOp::Add, dst, lhs, rhs)
        }
        Instruction::Add(AddParams::SignedInt(ConsistentOp::Single(dst, lhs, rhs))) => {
            int::binop(cx, AluOp::Add, dst, lhs, rhs)
        }
        Instruction::Add(AddParams::Float(ConsistentOp::Single(dst, lhs, rhs))) => {
            float::binop(cx, AluOp::Add, dst, lhs, rhs)
        }
        Instruction::Add(AddParams::InstrAddress(dst, base, off)) => {
            address::add_iaddr(cx, dst, base, off)
        }
        Instruction::Sub(p) => num_op(cx, AluOp::Sub, p),
        Instruction::Mul(p) => num_op(cx, AluOp::Mul, p),
        Instruction::Div(p) => num_op(cx, AluOp::Div, p),
        Instruction::Mod(p) => num_op(cx, AluOp::Mod, p),
        Instruction::And(p) => num_op(cx, AluOp::And, p),
        Instruction::Or(p) => num_op(cx, AluOp::Or, p),
        Instruction::Xor(p) => num_op(cx, AluOp::Xor, p),
        Instruction::Not(NotParams::UnsignedInt(dst, s)) => int::not(cx, dst, s),
        Instruction::Compare {
            cond,
            params:
                CompareParams {
                    dst,
                    args: ConsistentComparison::UnsignedCompare(lhs, rhs),
                },
        } => int::compare(cx, cond, dst, lhs, rhs),
        Instruction::Compare {
            cond,
            params:
                CompareParams {
                    dst,
                    args: ConsistentComparison::SignedCompare(lhs, rhs),
                },
        } => int::compare(cx, cond, dst, lhs, rhs),
        Instruction::Compare {
            cond,
            params:
                CompareParams {
                    dst,
                    args: ConsistentComparison::FloatCompare(lhs, rhs),
                },
        } => float::compare(cx, cond, dst, lhs, rhs),
        Instruction::Compare {
            cond,
            params:
                CompareParams {
                    dst,
                    args: ConsistentComparison::InstrAddressCompare(lhs, rhs),
                },
        } => address::compare_iaddr(cx, cond, dst, lhs, rhs),
        Instruction::Compare {
            cond,
            params:
                CompareParams {
                    dst,
                    args: ConsistentComparison::MemAddressCompare(lhs, rhs),
                },
        } => mem::compare(cx, cond, dst, lhs, rhs),
        Instruction::Alloc(dst, size) => mem::alloc(cx, dst, size),
        Instruction::Free(r) => mem::free(cx, r),
        Instruction::Load(dst, src) => mem::load(cx, dst, src),
        Instruction::Store(dst, src) => mem::store(cx, dst, src),
        Instruction::Jmp(target) => control::jmp(cx, target),
        Instruction::Jal(target, link) => control::jal(cx, target, link),
        Instruction::Bz(target, CompareToZero::Unsigned(op)) => {
            control::branch_zero(cx, CmpCond::Eq, target, op)
        }
        Instruction::Bz(target, CompareToZero::Signed(op)) => {
            control::branch_zero(cx, CmpCond::Eq, target, op)
        }
        Instruction::Bnz(target, CompareToZero::Unsigned(op)) => {
            control::branch_zero(cx, CmpCond::Ne, target, op)
        }
        Instruction::Bnz(target, CompareToZero::Signed(op)) => {
            control::branch_zero(cx, CmpCond::Ne, target, op)
        }
        Instruction::SizeOf(dst, set) => {
            int::mov(cx, dst, &RegOrConstant::Const(helper::size_of(set) as u64))
        }
        Instruction::Cast(c) => cast::cast(cx, c),
        Instruction::Shift(params, ShiftType::LeftShift) => int::left_shift(cx, params),
        Instruction::Shift(params, ShiftType::RightLogicalShift) => int::logical_rshift(cx, params),
        Instruction::Shift(params, ShiftType::RightArithmeticShift) => {
            int::arithmetic_rshift(cx, params)
        }
        Instruction::Sqrt(AnySingleReg::Unsigned(r)) => int::sqrt(cx, r),
        Instruction::Sqrt(AnySingleReg::Signed(r)) => int::sqrt(cx, r),
        Instruction::Sqrt(AnySingleReg::Float(r)) => float::sqrt(cx, r),
        Instruction::Exp(dst, op) => float::exp(cx, dst, op),
        Instruction::Pow(params) => float::pow(cx, &params.dst, &params.op1, &params.op2),
        Instruction::ECall(_) => hand_over(cx),
        Instruction::Dbg(AnyReg::Single(AnySingleReg::Unsigned(r))) => debug::dbg_unsigned(cx, r),
        Instruction::Dbg(AnyReg::Single(AnySingleReg::Signed(r))) => debug::dbg_signed(cx, r),
        Instruction::Dbg(AnyReg::Single(AnySingleReg::Float(r))) => debug::dbg_float(cx, r),
        Instruction::Dbg(AnyReg::Single(AnySingleReg::Instr(r))) => debug::dbg_instr(cx, r),
        Instruction::Dbg(AnyReg::Single(AnySingleReg::Mem(r))) => debug::dbg_mem(cx, r),
        _ => {
            // println!("{}", instr);
            not_lowered(cx)
        }
    }
}

/// leave instruction to interpreter but don't blacklist blockt that would be wasteful
fn hand_over<E: Emitter>(cx: &mut Ctx<E>) -> Result<Flow, CompileError> {
    if cx.pc == cx.entry {
        return Err(cx.unsupported("instruction always interpreted"));
    }
    cx.exit(BlockExit::Interpret(cx.pc));
    Ok(Flow::End)
}

/// Sub / Mul / Div / Mod / And / Or / Xor share operand shapes
fn num_op<E: Emitter>(
    cx: &mut Ctx<E>,
    op: AluOp,
    p: &AnyConsistentNumOp,
) -> Result<Flow, CompileError> {
    match p {
        AnyConsistentNumOp::UnsignedInt(ConsistentOp::Single(dst, lhs, rhs)) => {
            int::binop(cx, op, dst, lhs, rhs)
        }
        AnyConsistentNumOp::SignedInt(ConsistentOp::Single(dst, lhs, rhs)) => {
            int::binop(cx, op, dst, lhs, rhs)
        }
        AnyConsistentNumOp::Float(ConsistentOp::Single(dst, lhs, rhs)) => {
            float::binop(cx, op, dst, lhs, rhs)
        }
        _ => not_lowered(cx),
    }
}

fn not_lowered<E: Emitter>(cx: &Ctx<E>) -> Result<Flow, CompileError> {
    // println!("Unsupported instruction for lowering as of now");
    Err(cx.unsupported("instruction not lowered"))
}
