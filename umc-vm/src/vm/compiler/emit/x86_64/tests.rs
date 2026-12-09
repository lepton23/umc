use super::*;
use iced_x86::{Decoder, DecoderOptions, Formatter, GasFormatter, Instruction};

/// Decodses bytes and fails if invalid or trailing bytes don't form whole instruction
fn disasm(bytes: &[u8]) -> Vec<String> {
    let mut decoder = Decoder::with_ip(64, bytes, 0, DecoderOptions::NONE);
    let mut formatter = GasFormatter::new();
    let mut instr = Instruction::default();
    let mut out = Vec::new();
    while decoder.can_decode() {
        decoder.decode_out(&mut instr);
        assert!(
            !instr.is_invalid(),
            "invalid instruction at {:#x}: {:02X?}",
            instr.ip(),
            bytes
        );
        let mut text = String::new();
        formatter.format(&instr, &mut text);
        out.push(text);
    }
    assert_eq!(decoder.position(), bytes.len(), "undecoded trailing bytes");
    out
}

#[test]
fn empty_emitter_finishes() {
    assert_eq!(X86Emitter::new().finish(), Ok(vec![]));
}

#[test]
fn rebinding_a_label_is_an_error() {
    let mut e = X86Emitter::new();
    let l = e.new_label();
    e.bind(l);
    // iced requires every label to be followed by instruction
    record(&mut e.error, e.asm.ret());
    e.bind(l);
    record(&mut e.error, e.asm.ret());
    assert_eq!(e.finish(), Err(EmitError::RebindLabel(l)));
}

#[test]
fn label_at_end_of_code_is_rejected_by_iced() {
    let mut e = X86Emitter::new();
    let l = e.new_label();
    e.bind(l);
    assert!(matches!(e.finish(), Err(EmitError::Asm(m)) if m.contains("Unused label")));
}

#[test]
fn disasm_round_trip() {
    let mut e = X86Emitter::new();
    record(&mut e.error, e.asm.push(FRAME_BASE));
    record(&mut e.error, e.asm.mov(FRAME_BASE, rcx));
    record(&mut e.error, e.asm.ret());
    let text = disasm(&e.finish().unwrap());
    assert_eq!(text, ["push %rbx", "mov %rcx,%rbx", "ret"])
}

#[test]
fn trampoline_saves_bases_and_jumps_to_entry() {
    let mut e = X86Emitter::new();
    e.trampoline();
    #[cfg(windows)]
    let args = ["mov %rcx,%rbx", "mov %rdx,%r12", "jmp *%r8"];
    #[cfg(unix)]
    let args = ["mov %rdi,%rbx", "mov %rsi,%r12", "jmp *%rdx"];
    let mut want = vec![
        "push %rbx", "push %r12", "push %r13", "push %r14", "push %r15", "push %rbp", "push %rsi",
        "push %rdi",
    ];
    // Win64 also saves the float pins xmm8-15
    #[cfg(windows)]
    want.extend([
        "sub $0x88,%rsp",
        "movdqu %xmm8,(%rsp)",
        "movdqu %xmm9,0x10(%rsp)",
        "movdqu %xmm10,0x20(%rsp)",
        "movdqu %xmm11,0x30(%rsp)",
        "movdqu %xmm12,0x40(%rsp)",
        "movdqu %xmm13,0x50(%rsp)",
        "movdqu %xmm14,0x60(%rsp)",
        "movdqu %xmm15,0x70(%rsp)",
    ]);
    #[cfg(unix)]
    want.push("sub $8,%rsp");
    want.extend(args);
    assert_eq!(disasm(&e.finish().unwrap()), want);
}

#[test]
fn exit_stub_restores_bases_and_returns() {
    let mut e = X86Emitter::new();
    e.exit_stub();
    #[cfg(windows)]
    let mut want = vec![
        "movdqu (%rsp),%xmm8",
        "movdqu 0x10(%rsp),%xmm9",
        "movdqu 0x20(%rsp),%xmm10",
        "movdqu 0x30(%rsp),%xmm11",
        "movdqu 0x40(%rsp),%xmm12",
        "movdqu 0x50(%rsp),%xmm13",
        "movdqu 0x60(%rsp),%xmm14",
        "movdqu 0x70(%rsp),%xmm15",
        "add $0x88,%rsp",
    ];
    #[cfg(unix)]
    let mut want = vec!["add $8,%rsp"];
    want.extend([
        "pop %rdi", "pop %rsi", "pop %rbp", "pop %r15", "pop %r14", "pop %r13", "pop %r12",
        "pop %rbx", "ret",
    ]);
    assert_eq!(disasm(&e.finish().unwrap()), want);
}

#[test]
fn mov_imm_picks_shortest_encoding() {
    let mut e = X86Emitter::new();
    e.mov_imm(Tmp::T0, 7, OpWidth::W64); // fits u32 -> zero-extending 32 bit mov
    e.mov_imm(Tmp::T1, u64::MAX, OpWidth::W64); // -1 -> sign-extended imm32
    e.mov_imm(Tmp::T2, 0x1_0000_0000, OpWidth::W64); // needs full imm64
    let bytes = e.finish().unwrap();
    assert_eq!(
        disasm(&bytes),
        [
            "mov $7,%eax",
            "mov $0xFFFFFFFFFFFFFFFF,%rcx",
            "movabs $0x100000000,%rdx"
        ]
    );
    // 5 + 7 + 10 bytes
    assert_eq!(bytes.len(), 22);
}

#[test]
fn alu_sub_with_dst_aliasing_rhs_negates_first() {
    let mut e = X86Emitter::new();
    // T0 = T1 - T0
    e.alu(
        AluOp::Sub,
        Tmp::T0,
        Tmp::T1,
        Src::Tmp(Tmp::T0),
        OpWidth::W64,
        Signedness::Unsigned,
    );
    assert_eq!(disasm(&e.finish().unwrap()), ["neg %rax", "add %rcx,%rax"]);
}

#[test]
fn alu_wide_imm_goes_through_scratch() {
    let mut e = X86Emitter::new();
    e.alu(
        AluOp::Add,
        Tmp::T0,
        Tmp::T1,
        Src::Imm(0x1_0000_0000),
        OpWidth::W64,
        Signedness::Unsigned,
    );
    assert_eq!(
        disasm(&e.finish().unwrap()),
        ["mov %rcx,%rax", "movabs $0x100000000,%r11", "add %r11,%rax"]
    );
}

#[test]
fn not_of_imm_is_folded() {
    let mut e = X86Emitter::new();
    e.unop(UnOp::Not, Tmp::T0, Src::Imm(0xF0), OpWidth::W32);
    assert_eq!(disasm(&e.finish().unwrap()), ["mov $0xFFFFFF0F,%eax"]);
}

#[test]
fn mov_imm_w32_truncates_sign_extended() {
    let mut e = X86Emitter::new();
    e.mov_imm(Tmp::T0, (-23814i64) as u64, OpWidth::W32); // sign-extended i32 const
    assert_eq!(disasm(&e.finish().unwrap()), ["mov $0xFFFFA2FA,%eax"]);
}

#[test]
fn truncate_and_sign_extend_use_shift_pairs() {
    let mut e = X86Emitter::new();
    e.truncate_unsigned(Tmp::T0, 8, OpWidth::W64);
    e.truncate_unsigned(Tmp::T0, 32, OpWidth::W32); // natural width -> nop
    e.sign_extend(Tmp::T1, 16, OpWidth::W32);
    assert_eq!(
        disasm(&e.finish().unwrap()),
        [
            "shl $0x38,%rax",
            "shr $0x38,%rax",
            "nop",
            "shl $0x10,%ecx",
            "sar $0x10,%ecx"
        ]
    );
}

#[test]
fn fsqrt_uses_sse_sqrt() {
    let mut e = X86Emitter::new();
    e.fsqrt(FTmp::F0, OpWidth::W64);
    e.fsqrt(FTmp::F0, OpWidth::W32);
    assert_eq!(
        disasm(&e.finish().unwrap()),
        ["sqrtsd %xmm0,%xmm0", "sqrtss %xmm0,%xmm0"]
    );
}

#[test]
fn set_cmp_unsigned_uses_below() {
    let mut e = X86Emitter::new();
    e.set_cmp(
        Tmp::T2,
        CmpCond::Lt,
        Tmp::T0,
        Src::Imm(5),
        OpWidth::W64,
        Signedness::Unsigned,
    );
    assert_eq!(
        disasm(&e.finish().unwrap()),
        ["cmp $5,%rax", "setb %dl", "movzbl %dl,%edx"]
    );
}

#[test]
fn cmov_ne_zero() {
    let mut e = X86Emitter::new();
    e.cmov(
        Tmp::T0,
        Tmp::T1,
        CmpCond::Ne,
        Tmp::T2,
        Src::Imm(0),
        OpWidth::W32,
        Signedness::Signed,
    );
    assert_eq!(
        disasm(&e.finish().unwrap()),
        ["cmp $0,%edx", "cmovne %rcx,%rax"]
    );
}

#[test]
fn branch_to_unbound_label_is_an_error() {
    let mut e = X86Emitter::new();
    let l = e.new_label();
    e.jump(l);
    assert_eq!(e.finish(), Err(EmitError::UnboundLabel(l)));
}

// everything below runs emitted code, so only on an x86_64 host
#[cfg(target_arch = "x86_64")]
mod exec {
    use super::*;
    use crate::vm::compiler::exec_mem::ExecPage;

    // blocks have no prologue, so enter through a trampoline page like Jit::call does
    fn run(e: X86Emitter, frame: &mut [u64]) -> u64 {
        let mut t = X86Emitter::new();
        t.trampoline();
        let tramp = ExecPage::commit(&t.finish().unwrap()).unwrap();
        let page = ExecPage::commit(&e.finish().unwrap()).unwrap();
        unsafe { tramp.as_fn()(frame.as_mut_ptr(), std::ptr::null_mut(), page.addr()) }
    }

    // emit a block, commit it to exec memory and run it on real frame
    #[test]
    fn emitted_block_runs_on_frame() {
        // slot2 = slot0 - slot1; exit 2 if slot0 < slot1 (signed) else exit 1
        let mut e = X86Emitter::new();
        let less = e.new_label();
        e.load_slot(Tmp::T0, FrameSlot::new(0), OpWidth::W64);
        e.load_slot(Tmp::T1, FrameSlot::new(1), OpWidth::W64);
        e.alu(
            AluOp::Sub,
            Tmp::T2,
            Tmp::T0,
            Src::Tmp(Tmp::T1),
            OpWidth::W64,
            Signedness::Unsigned,
        );
        e.store_slot(FrameSlot::new(2), Tmp::T2, OpWidth::W64);
        e.branch_cmp(
            CmpCond::Lt,
            Tmp::T0,
            Src::Tmp(Tmp::T1),
            OpWidth::W64,
            Signedness::Signed,
            less,
        );
        e.ret_exit(1);
        e.bind(less);
        e.ret_exit(2);
        let code = e.finish().unwrap();

        let mut t = X86Emitter::new();
        t.trampoline();
        let tramp = ExecPage::commit(&t.finish().unwrap()).unwrap();
        let page = ExecPage::commit(&code).unwrap();
        let enter = |frame: &mut [u64]| unsafe {
            tramp.as_fn()(frame.as_mut_ptr(), std::ptr::null_mut(), page.addr())
        };

        let mut frame = [10u64, 3, 0];
        let exit = enter(&mut frame);
        assert_eq!((exit, frame), (1, [10, 3, 7]));

        let mut frame = [3u64, 10, 0];
        let exit = enter(&mut frame);
        assert_eq!((exit, frame), (2, [3, 10, (-7i64) as u64]));
    }

    // run dst = slot0 op rhs for each (op, rhs) with rdx dirtied beforehand, results stored from slot 2 onwards
    fn run_div_mod(w: OpWidth, ops: &[(AluOp, Src)], frame: &mut [u64]) {
        let mut e = X86Emitter::new();
        for (i, (op, rhs)) in ops.iter().enumerate() {
            e.mov_imm(Tmp::T2, 0xDEAD, OpWidth::W64); // garbage high half of dividend
            e.load_slot(Tmp::T0, FrameSlot::new(0), w);
            e.load_slot(Tmp::T1, FrameSlot::new(1), w);
            e.alu(*op, Tmp::T0, Tmp::T0, *rhs, w, Signedness::Unsigned);
            e.store_slot(FrameSlot::new(2 + i as u16), Tmp::T0, w);
        }
        e.ret_exit(0);
        run(e, frame);
    }

    #[test]
    fn div_mod_64_ignore_dirty_rdx() {
        let ops = [
            (AluOp::Div, Src::Tmp(Tmp::T1)),
            (AluOp::Mod, Src::Tmp(Tmp::T1)),
            (AluOp::Div, Src::Imm(7)),
            (AluOp::Mod, Src::Imm(7)),
        ];
        let mut frame = [100u64, 3, 0, 0, 0, 0];
        run_div_mod(OpWidth::W64, &ops, &mut frame);
        assert_eq!(frame, [100, 3, 33, 1, 14, 2]);
    }

    #[test]
    fn div_mod_32_ignore_dirty_rdx() {
        let ops = [
            (AluOp::Div, Src::Tmp(Tmp::T1)),
            (AluOp::Mod, Src::Tmp(Tmp::T1)),
            (AluOp::Div, Src::Imm(7)),
            (AluOp::Mod, Src::Imm(7)),
        ];
        let mut frame = [100u64, 3, 0, 0, 0, 0];
        run_div_mod(OpWidth::W32, &ops, &mut frame);
        assert_eq!(frame, [100, 3, 33, 1, 14, 2]);
    }

    #[test]
    fn div_mod_divisor_aliasing_rax_or_rdx() {
        let mut e = X86Emitter::new();
        // slot2 = slot0 / T0 where T0 = slot1 (divisor in rax), lhs in rcx
        e.load_slot(Tmp::T1, FrameSlot::new(0), OpWidth::W64);
        e.load_slot(Tmp::T0, FrameSlot::new(1), OpWidth::W64);
        e.alu(
            AluOp::Div,
            Tmp::T0,
            Tmp::T1,
            Src::Tmp(Tmp::T0),
            OpWidth::W64,
            Signedness::Unsigned,
        );
        e.store_slot(FrameSlot::new(2), Tmp::T0, OpWidth::W64);
        // slot3 = slot0 % T2 where T2 = slot1 (divisor in rdx)
        e.load_slot(Tmp::T0, FrameSlot::new(0), OpWidth::W64);
        e.load_slot(Tmp::T2, FrameSlot::new(1), OpWidth::W64);
        e.alu(
            AluOp::Mod,
            Tmp::T1,
            Tmp::T0,
            Src::Tmp(Tmp::T2),
            OpWidth::W64,
            Signedness::Unsigned,
        );
        e.store_slot(FrameSlot::new(3), Tmp::T1, OpWidth::W64);
        e.ret_exit(0);
        let mut frame = [100u64, 3, 0, 0];
        run(e, &mut frame);
        assert_eq!(frame, [100, 3, 33, 1]);
    }

    extern "C" fn host_sub(a: u64, b: u64) -> u64 {
        a.wrapping_sub(b)
    }

    // args in reverse Tmp order would clobber each other on Win64 without staging
    #[test]
    fn call_host_stages_tmp_args() {
        let mut e = X86Emitter::new();
        e.load_slot(Tmp::T1, FrameSlot::new(0), OpWidth::W64);
        e.load_slot(Tmp::T2, FrameSlot::new(1), OpWidth::W64);
        e.call_host(
            host_sub as *const () as usize,
            &[Arg::Tmp(Tmp::T2), Arg::Tmp(Tmp::T1)],
        );
        e.store_slot(FrameSlot::new(2), Tmp::T0, OpWidth::W64);
        e.ret_exit(0);
        let mut frame = [10u64, 3, 0];
        run(e, &mut frame);
        assert_eq!(frame[2], 3u64.wrapping_sub(10));
    }
}
