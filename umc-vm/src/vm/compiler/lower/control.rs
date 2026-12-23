//! Block-ending control flow: jumps and branches

use umc_model::reg_model::{InstrRegT, Reg, RegOrConstant};

use super::int::JitInt;
use super::{Ctx, Flow};
use crate::vm::compiler::emit::*;
use crate::vm::compiler::lower::operand::JitReg;
use crate::vm::compiler::{BlockExit, CompileError};
use crate::vm::{OPT, OptLevel};

fn exit_to<E: Emitter>(cx: &mut Ctx<E>, target: &RegOrConstant<InstrRegT>) {
    match target {
        RegOrConstant::Const(pc) => cx.exit(BlockExit::Goto(*pc)),
        RegOrConstant::Reg(r) => {
            let slot = cx.layout.read_slot(InstrRegT::key(r));
            cx.exit_slot(slot);
        }
    }
}

pub(super) fn jmp<E: Emitter>(
    cx: &mut Ctx<E>,
    target: &RegOrConstant<InstrRegT>,
) -> Result<Flow, CompileError> {
    exit_to(cx, target);
    Ok(Flow::End)
}

/// link register gets the address of the next instruction, then jump
pub(super) fn jal<E: Emitter>(
    cx: &mut Ctx<E>,
    target: &RegOrConstant<InstrRegT>,
    link: &Reg<InstrRegT>,
) -> Result<Flow, CompileError> {
    cx.e.mov_imm(Tmp::T0, (cx.pc + 1) as u64, OpWidth::W64);
    // link written before target is read so jal n:0 n:0 returns to pc+1
    cx.store(link, Tmp::T0, OpWidth::W64);
    exit_to(cx, target);
    Ok(Flow::End)
}

/// bz (cond Eq) / bnz (cond Ne): go to target if op cond 0, else fall through to the next instruction
/// fallthrough stays inline (Flow::Next) so it needs no label, and keeps the home / view cache a label would clear
pub(super) fn branch_zero<E: Emitter, RT: JitInt>(
    cx: &mut Ctx<E>,
    cond: CmpCond,
    target: &RegOrConstant<InstrRegT>,
    op: &RegOrConstant<RT>,
) -> Result<Flow, CompileError> {
    match op {
        // constant operand is just plain jump as outcome is known at compile time
        RegOrConstant::Const(c) => {
            let taken = (RT::imm_bits(c) == 0) == (cond == CmpCond::Eq);
            if !taken {
                return Ok(Flow::Next);
            }
            exit_to(cx, target);
            Ok(Flow::End)
        }
        RegOrConstant::Reg(r) => {
            let w = cx.width(r.width)?;
            cx.load_reg(r, Tmp::T0, w);
            branch_on(cx, cond, Tmp::T0, Src::Imm(0), w, RT::SIGNEDNESS, target);
            Ok(Flow::Next)
        }
    }
}

/// go to target if lhs cond rhs, else fall through
pub(super) fn branch_on<E: Emitter>(
    cx: &mut Ctx<E>,
    cond: CmpCond,
    lhs: Tmp,
    rhs: Src,
    w: OpWidth,
    s: Signedness,
    target: &RegOrConstant<InstrRegT>,
) {
    let in_block = match target {
        RegOrConstant::Const(t) => cx.pc_label(*t),
        RegOrConstant::Reg(_) => None,
    };
    match in_block {
        // one jcc straight to the target, instead of jcc + jmp next + jmp target
        Some(l) => cx.e.branch_cmp(cond, lhs, rhs, w, s, l),
        // leaving the block: skip the exit when not taken
        None => {
            let skip = cx.e.new_label();
            cx.e.branch_cmp(cond.negate(), lhs, rhs, w, s, skip);
            exit_to(cx, target);
            cx.e.bind(skip);
        }
    }
    // Winch spills at every conditional branch, so its cached registers don't reach the fallthrough
    if OPT != OptLevel::Full {
        cx.clear();
    }
}
