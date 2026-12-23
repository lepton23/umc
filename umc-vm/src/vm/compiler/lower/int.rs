//! Integer alu ops, not and compare

use umc_model::RegWidth;
use umc_model::instructions::{AnySingleReg, BinaryCondition, ShiftParams};
use umc_model::reg_model::{InstrRegT, Reg, RegOrConstant, SignedRegT, UnsignedRegT};

use super::operand::JitReg;
use super::{Ctx, Flow, control};
use crate::vm::compiler::bridge::jit_isqrt;
use crate::vm::compiler::emit::*;
use crate::vm::compiler::{BlockExit, CompileError};

/// integer register type with native alu ops
pub(super) trait JitInt: JitReg<WIDTH = RegWidth> {
    const SIGNEDNESS: Signedness;
    /// bring t back to the declared register width after an op
    fn wrap<E: Emitter>(e: &mut E, t: Tmp, bits: RegWidth, w: OpWidth);
}

impl JitInt for UnsignedRegT {
    const SIGNEDNESS: Signedness = Signedness::Unsigned;
    fn wrap<E: Emitter>(e: &mut E, t: Tmp, bits: RegWidth, w: OpWidth) {
        e.truncate_unsigned(t, bits, w);
    }
}

impl JitInt for SignedRegT {
    const SIGNEDNESS: Signedness = Signedness::Signed;
    fn wrap<E: Emitter>(e: &mut E, t: Tmp, bits: RegWidth, w: OpWidth) {
        e.sign_extend(t, bits, w);
    }
}

/// wrap T0 to dst width and store it
fn write_result<E: Emitter, RT: JitInt>(cx: &mut Ctx<E>, dst: &Reg<RT>, w: OpWidth) {
    RT::wrap(&mut cx.e, Tmp::T0, dst.width, w);
    cx.store(dst, Tmp::T0, w);
}

pub(super) fn mov<E: Emitter, RT: JitInt>(
    cx: &mut Ctx<E>,
    dst: &Reg<RT>,
    s: &RegOrConstant<RT>,
) -> Result<Flow, CompileError> {
    let w = cx.width(dst.width)?;
    // src -> T1, dst -> T0
    let s = cx.src(s, Tmp::T1, w);
    // pinned source and no wrap needed: store straight from the pin
    if let Src::Tmp(p) = s
        && p != Tmp::T1
        && matches!(dst.width, 32 | 64)
    {
        cx.store(dst, p, w);
        return Ok(Flow::Next);
    }
    cx.e.unop(UnOp::Mov, Tmp::T0, s, w);
    write_result(cx, dst, w);
    Ok(Flow::Next)
}

/// dst = c cond 0 ? t : (f, or dst's old value if no f), the fused form of lower::select
pub(super) fn select<E: Emitter, RT: JitInt, CT: JitInt>(
    cx: &mut Ctx<E>,
    dst: &Reg<RT>,
    f: Option<&RegOrConstant<RT>>,
    cond: CmpCond,
    c: &Reg<CT>,
    t: &RegOrConstant<RT>,
) -> Result<(), CompileError> {
    let w = cx.width(dst.width)?;
    let cw = cx.width(c.width)?;
    // f / old dst -> T0, t -> pin / T1, c -> pin / T2
    match f {
        Some(f) => cx.load(f, Tmp::T0, w),
        None => cx.load_reg(dst, Tmp::T0, w),
    }
    let t = cx.use_op(t, Tmp::T1, w);
    let c = cx.use_val(c, Tmp::T2, cw);
    cx.e.cmov(Tmp::T0, t, cond, c, Src::Imm(0), cw, CT::SIGNEDNESS);
    write_result(cx, dst, w);
    Ok(())
}

pub(super) fn binop<E: Emitter, RT: JitInt>(
    cx: &mut Ctx<E>,
    op: AluOp,
    dst: &Reg<RT>,
    lhs: &RegOrConstant<RT>,
    rhs: &RegOrConstant<RT>,
) -> Result<Flow, CompileError> {
    let w = cx.width(dst.width)?;
    // lhs -> pin / T0, rhs -> pin / T1 / immediate
    let l = cx.use_op(lhs, Tmp::T0, w);
    let rhs = cx.src(rhs, Tmp::T1, w);
    if let AluOp::Div | AluOp::Mod = op {
        if let Flow::End = guard_divisor::<E, RT>(cx, l, rhs, w) {
            return Ok(Flow::End);
        }
    } else if matches!(dst.width, 32 | 64) {
        // pinned dst: compute in the pin, no T0 round trip
        // natural widths only, as they need no wrap; div / mod are tied to rax / rdx
        let slot = cx.layout.write_slot(RT::key(dst));
        if let Some(p) = cx.pin_of(slot) {
            cx.e.alu(op, p, l, rhs, w, RT::SIGNEDNESS);
            cx.store_slot(slot, p, w); // bookkeeping only, the move to itself is elided
            return Ok(Flow::Next);
        }
    }
    cx.e.alu(op, Tmp::T0, l, rhs, w, RT::SIGNEDNESS);
    write_result(cx, dst, w);
    Ok(Flow::Next)
}

/// native div faults on zero, interpreter reports the error instead
fn guard_divisor<E: Emitter, RT: JitInt>(cx: &mut Ctx<E>, lhs: Tmp, rhs: Src, w: OpWidth) -> Flow {
    let signed = matches!(RT::SIGNEDNESS, Signedness::Signed);
    match rhs {
        Src::Imm(0) => {
            cx.exit(BlockExit::Interpret(cx.pc));
            Flow::End
        }
        // constant -1 overflows if dividend is MIN
        Src::Imm(d) if signed && is_neg_one(d, w) => {
            cx.bail_if(CmpCond::Eq, lhs, Src::Imm(signed_min(w)), w, RT::SIGNEDNESS);
            Flow::Next
        }
        Src::Imm(_) => Flow::Next,
        Src::Tmp(t) => {
            cx.bail_if(CmpCond::Eq, t, Src::Imm(0), w, RT::SIGNEDNESS);
            if signed {
                // if divisor is -1 and dividend is MIN
                let ok = cx.e.new_label();
                cx.e.branch_cmp(CmpCond::Ne, t, Src::Imm(u64::MAX), w, RT::SIGNEDNESS, ok);
                cx.bail_if(CmpCond::Eq, lhs, Src::Imm(signed_min(w)), w, RT::SIGNEDNESS);
                cx.e.bind(ok);
            }
            Flow::Next
        }
    }
}

fn is_neg_one(d: u64, w: OpWidth) -> bool {
    match w {
        OpWidth::W32 => d as u32 == u32::MAX,
        OpWidth::W64 => d == u64::MAX,
    }
}

fn signed_min(w: OpWidth) -> u64 {
    match w {
        OpWidth::W32 => i32::MIN as u32 as u64,
        OpWidth::W64 => i64::MIN as u64,
    }
}

pub(super) fn not<E: Emitter, RT: JitInt>(
    cx: &mut Ctx<E>,
    dst: &Reg<RT>,
    s: &RegOrConstant<RT>,
) -> Result<Flow, CompileError> {
    let w = cx.width(dst.width)?;
    // src -> T1, dst -> T0
    let s = cx.src(s, Tmp::T1, w);
    cx.e.unop(UnOp::Not, Tmp::T0, s, w);
    write_result(cx, dst, w);
    Ok(Flow::Next)
}

/// dst = 1 if lhs cond rhs else 0
pub(super) fn compare<E: Emitter, RT: JitInt>(
    cx: &mut Ctx<E>,
    cond: &BinaryCondition,
    dst: &Reg<UnsignedRegT>,
    lhs: &RegOrConstant<RT>,
    rhs: &RegOrConstant<RT>,
    // fused bz (false) / bnz (true) on dst: branch straight on the operands, not a reload + test of the flag
    branch: Option<(bool, &RegOrConstant<InstrRegT>)>,
) -> Result<Flow, CompileError> {
    let w = cx.width(lhs.width().or(rhs.width()).unwrap_or(64))?;
    let c = cmp_cond(cond);
    // a fused branch reads the operands again after the flag store, so one sharing dst's slot needs its own copy
    let flag = UnsignedRegT::key(dst);
    let overwritten = |op: &RegOrConstant<RT>| {
        branch.is_some() && matches!(op, RegOrConstant::Reg(r) if RT::key(r) == flag)
    };
    let l = if overwritten(lhs) {
        cx.load(lhs, Tmp::T1, w);
        Tmp::T1
    } else {
        cx.use_op(lhs, Tmp::T1, w)
    };
    let rhs = if overwritten(rhs) {
        cx.load(rhs, Tmp::T2, w);
        Src::Tmp(Tmp::T2)
    } else {
        cx.src(rhs, Tmp::T2, w)
    };
    cx.e.set_cmp(Tmp::T0, c, l, rhs, w, RT::SIGNEDNESS);
    // the flag is still stored, nothing proves dst is dead
    store_flag(cx, dst)?;
    if let Some((if_set, target)) = branch {
        let c = if if_set { c } else { c.negate() };
        control::branch_on(cx, c, l, rhs, w, RT::SIGNEDNESS, target);
    }
    Ok(Flow::Next)
}

pub(super) fn cmp_cond(cond: &BinaryCondition) -> CmpCond {
    match cond {
        BinaryCondition::Equal => CmpCond::Eq,
        BinaryCondition::NotEqual => CmpCond::Ne,
        BinaryCondition::GreaterThan => CmpCond::Gt,
        BinaryCondition::GreaterThanOrEqualTo => CmpCond::Ge,
        BinaryCondition::LessThan => CmpCond::Lt,
        BinaryCondition::LessThanOrEqualTo => CmpCond::Le,
    }
}

/// compare result (0 / 1 in T0) into unsigned dst of any native width
/// setcc + movzx already cleare dupper bits of T0
pub(super) fn store_flag<E: Emitter>(
    cx: &mut Ctx<E>,
    dst: &Reg<UnsignedRegT>,
) -> Result<Flow, CompileError> {
    let w = cx.width(dst.width)?;
    cx.store(dst, Tmp::T0, w);
    Ok(Flow::Next)
}

/// left shift
pub(super) fn left_shift<E: Emitter>(
    cx: &mut Ctx<E>,
    params: &ShiftParams,
) -> Result<Flow, CompileError> {
    match params.dst {
        AnySingleReg::Unsigned(dst) => {
            let w = cx.width(dst.width)?;
            let d = cx.use_val(&dst, Tmp::T0, w);
            let src = cx.src(&params.size, Tmp::T1, w);
            cx.e.lshift(d, src, w);
            cx.store(&dst, d, w);
        }
        AnySingleReg::Signed(dst) => {
            let w = cx.width(dst.width)?;
            let d = cx.use_val(&dst, Tmp::T0, w);
            let src = cx.src(&params.size, Tmp::T1, w);
            cx.e.lshift(d, src, w);
            cx.store(&dst, d, w);
        }
        _ => panic!("Only uint and int can be bit shifted"),
    }
    Ok(Flow::Next)
}

/// logical right shift
pub(super) fn logical_rshift<E: Emitter>(
    cx: &mut Ctx<E>,
    params: &ShiftParams,
) -> Result<Flow, CompileError> {
    match params.dst {
        AnySingleReg::Unsigned(dst) => {
            let w = cx.width(dst.width)?;
            let d = cx.use_val(&dst, Tmp::T0, w);
            let src = cx.src(&params.size, Tmp::T1, w);
            cx.e.l_rshift(d, src, w);
            cx.store(&dst, d, w);
        }
        AnySingleReg::Signed(dst) => {
            let w = cx.width(dst.width)?;
            let d = cx.use_val(&dst, Tmp::T0, w);
            let src = cx.src(&params.size, Tmp::T1, w);
            cx.e.l_rshift(d, src, w);
            cx.store(&dst, d, w);
        }
        _ => panic!("Only uint and int can be bit shifted"),
    }
    Ok(Flow::Next)
}

/// arithmetic right shift
pub(super) fn arithmetic_rshift<E: Emitter>(
    cx: &mut Ctx<E>,
    params: &ShiftParams,
) -> Result<Flow, CompileError> {
    match params.dst {
        AnySingleReg::Unsigned(dst) => {
            let w = cx.width(dst.width)?;
            let d = cx.use_val(&dst, Tmp::T0, w);
            let src = cx.src(&params.size, Tmp::T1, w);
            cx.e.a_rshift(d, src, w);
            cx.store(&dst, d, w);
        }
        AnySingleReg::Signed(dst) => {
            let w = cx.width(dst.width)?;
            let d = cx.use_val(&dst, Tmp::T0, w);
            let src = cx.src(&params.size, Tmp::T1, w);
            cx.e.a_rshift(d, src, w);
            cx.store(&dst, d, w);
        }
        _ => panic!("Only uint and int can be bit shifted"),
    }
    Ok(Flow::Next)
}

/// integer square root in place, no native instruction so call into the host
pub(super) fn sqrt<E: Emitter, RT: JitInt>(
    cx: &mut Ctx<E>,
    dst: &Reg<RT>,
) -> Result<Flow, CompileError> {
    let w = cx.width(dst.width)?;
    cx.load_reg(dst, Tmp::T0, w);
    // interpreter panics on negative isqrt, let it
    if let Signedness::Signed = RT::SIGNEDNESS {
        cx.bail_if(CmpCond::Lt, Tmp::T0, Src::Imm(0), w, Signedness::Signed);
    }
    // non-negative and zero extended here, so one u64 isqrt covers every width
    cx.call_host(jit_isqrt as *const () as usize, &[Arg::Tmp(Tmp::T0)]);
    cx.store(dst, Tmp::T0, w);
    Ok(Flow::Next)
}
