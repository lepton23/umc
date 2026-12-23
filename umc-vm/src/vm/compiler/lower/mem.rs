//! Memory address ops and load / store / alloc / free through host calls
//! An address is a block slot followed by offset slot

use umc_model::{
    RegWidth,
    instructions::{
        AddParams, AnyConsistentNumOp, AnySingleReg, BinaryCondition, ConsistentOp, Instruction,
        OffsetOp, ResizeCast, SimpleCast,
    },
    reg_model::{MemRegT, Reg, RegOrConstant, SignedRegT, UnsignedRegT},
};

use crate::vm::compiler::{
    CompileError,
    bridge::NULL_BLOCK,
    emit::{AluOp, Arg, CmpCond, Emitter, FTmp, OpWidth, Signedness, Src, Tmp},
    frame::{FrameSlot, MemKey},
    host_mem::{self, jit_load, jit_store},
    lower::{
        Ctx, Flow, HOME_BASES, PAIRS, address, float,
        int::{cmp_cond, store_flag},
        operand::JitReg,
    },
};
use crate::vm::types::address::InstructionAddress;
use crate::vm::{OPT, OptLevel};

fn next(s: FrameSlot) -> FrameSlot {
    FrameSlot::new(s.0 + 1)
}

fn addr_slot<E: Emitter>(cx: &mut Ctx<E>, op: &RegOrConstant<MemRegT>) -> FrameSlot {
    match op {
        RegOrConstant::Reg(r) => cx.layout.mem_read_slot(MemKey::Reg(r.index)),
        RegOrConstant::Const(label) => cx.layout.mem_read_slot(MemKey::Const(*label)),
    }
}

/// (ptr, len) of the block in slot a, looked up once per block while a still holds it
fn view<E: Emitter>(cx: &mut Ctx<E>, a: FrameSlot) -> (Tmp, Tmp) {
    // look the block up again on every access, the pair is still reserved until the next one
    if OPT != OptLevel::Full {
        cx.views.iter_mut().for_each(Vec::clear);
    }
    if let Some(k) = cx.views.iter().position(|v| v.contains(&a)) {
        return PAIRS[k];
    }
    // only unpinned pairs can be evicted: empty one first, then round robin
    let free: Vec<usize> = (0..PAIRS.len())
        .filter(|&k| cx.pinned[k].is_none())
        .collect();
    let k = match free.iter().copied().find(|&k| cx.views[k].is_empty()) {
        Some(k) => k,
        None => {
            cx.views_rr = (cx.views_rr + 1) % free.len();
            free[cx.views_rr]
        }
    };
    let (p, n) = PAIRS[k];
    cx.load_slot(Tmp::T0, a, OpWidth::W64);
    // load_slot may have bound slot a into this pair's homes, which are about to be overwritten
    cx.homes[HOME_BASES[k]..HOME_BASES[k] + 2].fill(None);
    cx.views[k].clear();
    let fail = cx.bail_label();
    cx.e.mem_view(Tmp::T0, p, n, fail);
    cx.views[k].push(a);
    PAIRS[k]
}

/// d now holds the same block as a, so it shares a's view
fn alias_view<E: Emitter>(cx: &mut Ctx<E>, had_view: Option<usize>, d: FrameSlot) {
    match had_view {
        Some(0) => {
            if !cx.views[0].contains(&d) {
                cx.views[0].push(d);
            };
        }
        Some(1) => {
            if !cx.views[1].contains(&d) {
                cx.views[1].push(d);
            };
        }
        Some(2..) => unreachable!("only 2 views"),
        None => (),
    }
}

/// block into t, interpreter panics or skips on unset address so let it
fn load_block_checked<E: Emitter>(cx: &mut Ctx<E>, a: FrameSlot, t: Tmp) {
    cx.load_slot(t, a, OpWidth::W64);
    cx.bail_if(
        CmpCond::Eq,
        t,
        Src::Imm(NULL_BLOCK),
        OpWidth::W64,
        Signedness::Unsigned,
    );
}

/// host status in T0, nonzero means the access failed
/// host returns u32 so only the low half of T0 is defined
fn call_checked<E: Emitter>(cx: &mut Ctx<E>, f: usize, args: &[Arg]) {
    cx.call_host(f, args);
    cx.bail_if(
        CmpCond::Ne,
        Tmp::T0,
        Src::Imm(0),
        OpWidth::W32,
        Signedness::Unsigned,
    );
}

/// access size of an integer register the inline path handles
fn prim_bytes<E: Emitter>(cx: &Ctx<E>, width: RegWidth) -> Result<u8, CompileError> {
    match width {
        8 | 16 | 32 | 64 => Ok((width / 8) as u8),
        _ => Err(cx.unsupported("load width")),
    }
}

pub(super) fn mov<E: Emitter>(
    cx: &mut Ctx<E>,
    dst: &Reg<MemRegT>,
    src: &RegOrConstant<MemRegT>,
) -> Result<Flow, CompileError> {
    let a = addr_slot(cx, src);
    load_block_checked(cx, a, Tmp::T0);
    let off = cx.use_reg(next(a), Tmp::T1, OpWidth::W64);

    let d = cx.layout.mem_write_slot(dst.index);
    // storing a block over itself would drop its view, letting the store cache over the view's registers
    if d == a {
        return Ok(Flow::Next);
    }
    let had_view = match (cx.views[0].contains(&a), cx.views[1].contains(&a)) {
        (false, false) => None,
        (true, false) => Some(0),
        (false, true) => Some(1),
        (true, true) => unreachable!("only one view should have block"),
    };
    cx.store_slot(d, Tmp::T0, OpWidth::W64);
    cx.store_slot(next(d), off, OpWidth::W64);
    alias_view(cx, had_view, d);

    Ok(Flow::Next)
}

pub(super) fn add<E: Emitter>(
    cx: &mut Ctx<E>,
    dst: &Reg<MemRegT>,
    base: &RegOrConstant<MemRegT>,
    offset: &OffsetOp,
) -> Result<Flow, CompileError> {
    let a = addr_slot(cx, base);
    load_block_checked(cx, a, Tmp::T0);
    let idx = address::load_offset(cx, offset, Tmp::T2)?;
    add_offset(cx, a, dst, idx);
    Ok(Flow::Next)
}

/// dst = (block in T0, a's offset + idx), T0 must hold a's checked block
fn add_offset<E: Emitter>(cx: &mut Ctx<E>, a: FrameSlot, dst: &Reg<MemRegT>, idx: Tmp) {
    let off = cx.use_reg(next(a), Tmp::T1, OpWidth::W64);
    let d = cx.layout.mem_write_slot(dst.index);
    let sum = cx.pin_of(next(d)).unwrap_or(Tmp::T1);
    cx.e.alu(
        AluOp::Add,
        sum,
        off,
        Src::Tmp(idx),
        OpWidth::W64,
        Signedness::Unsigned,
    );
    let had_view = match (cx.views[0].contains(&a), cx.views[1].contains(&a)) {
        (false, false) => None,
        (true, false) => Some(0),
        (false, true) => Some(1),
        (true, true) => unreachable!("only one view should have block"),
    };
    cx.store_slot(next(d), sum, OpWidth::W64);
    // d == a already holds the block
    if d != a {
        cx.store_slot(d, Tmp::T0, OpWidth::W64);
    }
    alias_view(cx, had_view, d);
}

/// frontend GEP shape: [cast i64:t1, iN:r] [mul i64:t2, i64:t1, #s] add m:d, m:b, i64:t2
/// lowered as one op so the index stays in T2 and the block is loaded once
/// temps are still stored since nothing proves they are dead
/// returns how many instructions were consumed, 0 if rest doesn't start with the shape
pub(super) fn gep<E: Emitter>(
    cx: &mut Ctx<E>,
    rest: &[Instruction],
) -> Result<usize, CompileError> {
    if OPT != OptLevel::Full {
        return Ok(0);
    }
    let mut n = 0;
    let cast = match rest.first() {
        Some(Instruction::Cast(SimpleCast::Resize(ResizeCast::Signed(t, s))))
            if t.width == 64 && matches!(s, RegOrConstant::Reg(_)) =>
        {
            n += 1;
            Some((t, s))
        }
        _ => None,
    };
    let mul = match rest.get(n) {
        Some(Instruction::Mul(AnyConsistentNumOp::SignedInt(ConsistentOp::Single(
            t,
            RegOrConstant::Reg(x),
            RegOrConstant::Const(s),
        )))) if t.width == 64 && x.width == 64 && cast.is_none_or(|(t1, _)| t1 == x) => {
            n += 1;
            Some((t, x, *s))
        }
        _ => None,
    };
    let Some(Instruction::Add(AddParams::MemAddress(
        dst,
        base,
        OffsetOp::Signed(RegOrConstant::Reg(off)),
    ))) = rest.get(n)
    else {
        return Ok(0);
    };
    let last = mul.map(|(t, ..)| t).or(cast.map(|(t, _)| t));
    if last != Some(off) {
        return Ok(0);
    }

    let a = addr_slot(cx, base);
    // bails before anything is written, at the first instruction, so the interpreter reruns all of it
    load_block_checked(cx, a, Tmp::T0);
    match (cast, mul) {
        // same as cast::int_to_int
        (Some((t1, s)), _) => {
            let sw = cx.width(s.width().unwrap_or(64))?;
            cx.load(s, Tmp::T2, sw);
            if sw == OpWidth::W32 {
                cx.e.sign_extend(Tmp::T2, 32, OpWidth::W64);
            }
            store_temp(cx, t1);
        }
        (None, Some((_, x, _))) => cx.load_reg(x, Tmp::T2, OpWidth::W64),
        (None, None) => unreachable!("last is Some"),
    }
    if let Some((t2, _, s)) = mul {
        cx.e.alu(
            AluOp::Mul,
            Tmp::T2,
            Tmp::T2,
            Src::Imm(s as u64),
            OpWidth::W64,
            Signedness::Signed,
        );
        store_temp(cx, t2);
    }
    add_offset(cx, a, dst, Tmp::T2);
    Ok(n + 1)
}

/// write T2 to a GEP temp
/// in a pinned loop region this is a register move, written back once at exit instead of every iteration
fn store_temp<E: Emitter>(cx: &mut Ctx<E>, t: &Reg<SignedRegT>) {
    let slot = cx.layout.write_slot(JitReg::key(t));
    cx.store_slot(slot, Tmp::T2, OpWidth::W64);
}

pub(super) fn compare<E: Emitter>(
    cx: &mut Ctx<E>,
    cond: &BinaryCondition,
    dst: &Reg<UnsignedRegT>,
    lhs: &RegOrConstant<MemRegT>,
    rhs: &RegOrConstant<MemRegT>,
) -> Result<Flow, CompileError> {
    let l = addr_slot(cx, lhs);
    let r = addr_slot(cx, rhs);
    load_block_checked(cx, l, Tmp::T0);
    load_block_checked(cx, r, Tmp::T1);

    let other = cx.e.new_label();
    let done = cx.e.new_label();
    cx.e.branch_cmp(
        CmpCond::Ne,
        Tmp::T0,
        Src::Tmp(Tmp::T1),
        OpWidth::W64,
        Signedness::Unsigned,
        other,
    );
    let lo = cx.use_reg(next(l), Tmp::T1, OpWidth::W64);
    let ro = cx.use_reg(next(r), Tmp::T2, OpWidth::W64);
    cx.e.set_cmp(
        Tmp::T0,
        cmp_cond(cond),
        lo,
        Src::Tmp(ro),
        OpWidth::W64,
        Signedness::Unsigned,
    );
    cx.e.jump(done);
    cx.e.bind(other);
    // different blocks are unordered, every condition is false
    cx.e.mov_imm(Tmp::T0, 0, OpWidth::W64);
    cx.e.bind(done);

    store_flag(cx, dst)
}

pub(super) fn load<E: Emitter>(
    cx: &mut Ctx<E>,
    dst: &AnySingleReg,
    src: &RegOrConstant<MemRegT>,
) -> Result<Flow, CompileError> {
    let a = addr_slot(cx, src);
    let (bytes, sign, d) = match dst {
        AnySingleReg::Unsigned(r) => (
            prim_bytes(cx, r.width)?,
            Signedness::Unsigned,
            cx.layout.write_slot(JitReg::key(r)),
        ),
        AnySingleReg::Signed(r) => (
            prim_bytes(cx, r.width)?,
            Signedness::Signed,
            cx.layout.write_slot(JitReg::key(r)),
        ),
        // straight into a float register, going through an integer one would keep the slot from being pinned
        AnySingleReg::Float(r) => {
            let w = float::fwidth(cx, r.width)?;
            let d = cx.layout.write_slot(JitReg::key(r));
            let (p, n) = view(cx, a);
            let off = cx.use_reg(next(a), Tmp::T1, OpWidth::W64);
            let fail = cx.bail_label();
            let t = cx.fpin_of(d).unwrap_or(FTmp::F0);
            cx.e.fload_mem(t, p, n, off, w, fail);
            cx.fstore_slot(d, t, w);
            return Ok(Flow::Next);
        }
        // rare, stay on host calls
        AnySingleReg::Instr(r) => {
            let d = cx.layout.write_slot(JitReg::key(r));
            return host_access(
                cx,
                jit_load::<InstructionAddress> as *const () as usize,
                a,
                d,
            );
        }
        AnySingleReg::Mem(r) => {
            let d = cx.layout.mem_write_slot(r.index);
            return host_access(cx, host_mem::jit_load_mem as *const () as usize, a, d);
        }
    };
    let (p, n) = view(cx, a);
    let off = cx.use_reg(next(a), Tmp::T1, OpWidth::W64);
    let fail = cx.bail_label();
    // only written once the bounds checks pass, so a pinned dst still holds its old value on bail
    let t = cx.pin_of(d).unwrap_or(Tmp::T0);
    cx.e.load_mem(t, p, n, off, bytes, sign, fail);
    cx.store_slot(d, t, OpWidth::W64);
    Ok(Flow::Next)
}

/// unset source reads 0 / NULL, same as interpreter's unwrap_or defaults
pub(super) fn store<E: Emitter>(
    cx: &mut Ctx<E>,
    dst: &RegOrConstant<MemRegT>,
    src: &AnySingleReg,
) -> Result<Flow, CompileError> {
    let a = addr_slot(cx, dst);
    let (bytes, s) = match src {
        AnySingleReg::Unsigned(r) => (
            prim_bytes(cx, r.width)?,
            cx.layout.read_slot(JitReg::key(r)),
        ),
        AnySingleReg::Signed(r) => (
            prim_bytes(cx, r.width)?,
            cx.layout.read_slot(JitReg::key(r)),
        ),
        AnySingleReg::Float(r) => {
            let w = float::fwidth(cx, r.width)?;
            let s = cx.layout.read_slot(JitReg::key(r));
            let (p, n) = view(cx, a);
            let off = cx.use_reg(next(a), Tmp::T1, OpWidth::W64);
            let v = cx.use_freg(s, FTmp::F0, w);
            let fail = cx.bail_label();
            cx.e.fstore_mem(p, n, off, v, w, fail);
            return Ok(Flow::Next);
        }
        AnySingleReg::Instr(r) => {
            let s = cx.layout.read_slot(JitReg::key(r));
            return host_access(
                cx,
                jit_store::<InstructionAddress> as *const () as usize,
                a,
                s,
            );
        }
        AnySingleReg::Mem(r) => {
            let s = cx.layout.mem_read_slot(MemKey::Reg(r.index));
            return host_access(cx, host_mem::jit_store_mem as *const () as usize, a, s);
        }
    };
    let (p, n) = view(cx, a);
    let off = cx.use_reg(next(a), Tmp::T1, OpWidth::W64);
    // only the low `bytes` are stored, so a stale top half doesn't matter
    let v = cx.use_reg(s, Tmp::T2, OpWidth::W64);
    let fail = cx.bail_label();
    cx.e.store_mem(p, n, off, v, bytes, fail);
    Ok(Flow::Next)
}

/// load / store through host fn f(mem, frame, addr slot, value slot)
fn host_access<E: Emitter>(
    cx: &mut Ctx<E>,
    f: usize,
    a: FrameSlot,
    v: FrameSlot,
) -> Result<Flow, CompileError> {
    call_checked(
        cx,
        f,
        &[
            Arg::Mem,
            Arg::Frame,
            Arg::Imm(a.0 as u64),
            Arg::Imm(v.0 as u64),
        ],
    );
    Ok(Flow::Next)
}

pub(super) fn alloc<E: Emitter>(
    cx: &mut Ctx<E>,
    dst: &Reg<MemRegT>,
    size: &RegOrConstant<UnsignedRegT>,
) -> Result<Flow, CompileError> {
    let w = size.width().map_or(Ok(OpWidth::W64), |b| cx.width(b))?;
    cx.load(size, Tmp::T0, w);
    let d = cx.layout.mem_write_slot(dst.index);
    cx.call_host(
        host_mem::jit_alloc as *const () as usize,
        &[
            Arg::Mem,
            Arg::Frame,
            Arg::Imm(d.0 as u64),
            Arg::Tmp(Tmp::T0),
        ],
    );
    Ok(Flow::Next)
}

pub(super) fn free<E: Emitter>(cx: &mut Ctx<E>, r: &Reg<MemRegT>) -> Result<Flow, CompileError> {
    let a = addr_slot(cx, &RegOrConstant::Reg(r.clone()));
    // interpreter panics on unset
    load_block_checked(cx, a, Tmp::T0);
    cx.call_host(
        host_mem::jit_free as *const () as usize,
        &[Arg::Mem, Arg::Frame, Arg::Imm(a.0 as u64)],
    );
    Ok(Flow::Next)
}
