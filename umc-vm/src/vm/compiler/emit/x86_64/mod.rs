use crate::vm::compiler::emit::*;

mod float;
mod int;
#[cfg(test)]
mod tests;

use iced_x86::{Code, Instruction, Register, code_asm::*};

const FRAME_BASE: AsmRegister64 = rbx;
const SCRATCH32: AsmRegister32 = r11d;
const SCRATCH64: AsmRegister64 = r11;
// staging registers for host call args, using since doesn't overlap with either ABI call_args
const STAGE: [AsmRegister64; 2] = [r10, r11];
const MEM_BASE: AsmRegister64 = r12;

#[cfg(windows)]
mod sys {
    use super::*;
    pub(super) const ARGS: [AsmRegister64; 3] = [rcx, rdx, r8];
    pub(super) const CALL_ARGS: [AsmRegister64; 4] = [rcx, rdx, r8, r9];
    pub(super) const SHADOW: i32 = 32;
    // xmm8-15 (float pins) are callee-saved on Win64
    pub(super) const XMM_SAVE: i32 = 128;
}

#[cfg(unix)]
mod sys {
    use super::*;
    pub(super) const ARGS: [AsmRegister64; 3] = [rdi, rsi, rdx];
    pub(super) const CALL_ARGS: [AsmRegister64; 4] = [rdi, rsi, rdx, rcx];
    pub(super) const SHADOW: i32 = 0;
    pub(super) const XMM_SAVE: i32 = 0;
}

use sys::*;

pub(super) fn r64(t: Tmp) -> AsmRegister64 {
    match t {
        Tmp::T0 => rax,
        Tmp::T1 => rcx,
        Tmp::T2 => rdx,
        Tmp::H0 => r8,
        Tmp::H1 => r9,
        Tmp::H2 => r13,
        Tmp::H3 => r14,
        Tmp::H4 => r15,
        Tmp::P0 => rsi,
        Tmp::P1 => rdi,
        Tmp::P2 => rbp,
    }
}

pub(super) fn r32(t: Tmp) -> AsmRegister32 {
    match t {
        Tmp::T0 => eax,
        Tmp::T1 => ecx,
        Tmp::T2 => edx,
        Tmp::H0 => r8d,
        Tmp::H1 => r9d,
        Tmp::H2 => r13d,
        Tmp::H3 => r14d,
        Tmp::H4 => r15d,
        Tmp::P0 => esi,
        Tmp::P1 => edi,
        Tmp::P2 => ebp,
    }
}

pub(super) fn reg16(t: Tmp) -> AsmRegister16 {
    match t {
        Tmp::T0 => ax,
        Tmp::T1 => cx,
        Tmp::T2 => dx,
        Tmp::H0 => r8w,
        Tmp::H1 => r9w,
        Tmp::H2 => r13w,
        Tmp::H3 => r14w,
        Tmp::H4 => r15w,
        Tmp::P0 => si,
        Tmp::P1 => di,
        Tmp::P2 => bp,
    }
}

pub(super) fn reg8(t: Tmp) -> AsmRegister8 {
    match t {
        Tmp::T0 => al,
        Tmp::T1 => cl,
        Tmp::T2 => dl,
        Tmp::H0 => r8b,
        Tmp::H1 => r9b,
        Tmp::H2 => r13b,
        Tmp::H3 => r14b,
        Tmp::H4 => r15b,
        Tmp::P0 => sil,
        Tmp::P1 => dil,
        Tmp::P2 => bpl,
    }
}

pub(super) fn xmm(t: FTmp) -> AsmRegisterXmm {
    match t {
        FTmp::F0 => xmm0,
        FTmp::F1 => xmm1,
        FTmp::F2 => xmm2,
        FTmp::H0 => xmm3,
        FTmp::H1 => xmm4,
        FTmp::H2 => xmm5,
        FTmp::H3 => xmm6,
        FTmp::H4 => xmm7,
        FTmp::P0 => xmm8,
        FTmp::P1 => xmm9,
        FTmp::P2 => xmm10,
        FTmp::P3 => xmm11,
        FTmp::P4 => xmm12,
        FTmp::P5 => xmm13,
        FTmp::P6 => xmm14,
        FTmp::P7 => xmm15,
    }
}

// what emitter knows about label
struct LabelState {
    iced: CodeLabel,
    bound: bool,
    referenced: bool, // set by jump/branch_cmp
}

pub struct X86Emitter {
    asm: CodeAssembler,
    labels: Vec<LabelState>,
    error: Option<EmitError>,
}

// keep only first error
fn set_error(slot: &mut Option<EmitError>, e: EmitError) {
    if slot.is_none() {
        *slot = Some(e);
    }
}

// bridge iced result to trait methods
fn record(slot: &mut Option<EmitError>, r: Result<(), IcedError>) {
    if let Err(e) = r {
        set_error(slot, EmitError::Asm(e.to_string()));
    }
}

impl CoreEmitter for X86Emitter {
    const ARCH: &'static str = "x86_64";
    fn new() -> Self {
        Self {
            asm: CodeAssembler::new(64).expect("64 always valid bitness"),
            labels: Vec::new(),
            error: None,
        }
    }

    fn new_label(&mut self) -> Label {
        let id = self.labels.len() as u32;
        let iced = self.asm.create_label();
        self.labels.push(LabelState {
            iced,
            bound: false,
            referenced: false,
        });
        Label(id)
    }
    fn bind(&mut self, l: Label) {
        let state = &mut self.labels[l.0 as usize];
        state.bound = true;
        // iced allows one label per instruction so emit nops for when there is multiple labels at the same spot
        let mut r = self.asm.set_label(&mut state.iced);
        if r.is_err() {
            r = self
                .asm
                .nop()
                .and_then(|_| self.asm.set_label(&mut state.iced));
        }
        record(&mut self.error, r);
    }

    /// ABI aware methods
    fn trampoline(&mut self) {
        // push stack frame & membase, then non-callee-saved cache (home) regs, then mov args in from ARGS then JMP to arg 3
        // pins rbp / rsi / rdi are pushed too (callee-saved on Win64, rbp on both), pushing on SysV is harmless
        record(&mut self.error, self.asm.push(FRAME_BASE));
        record(&mut self.error, self.asm.push(MEM_BASE));
        record(&mut self.error, self.asm.push(r13));
        record(&mut self.error, self.asm.push(r14));
        record(&mut self.error, self.asm.push(r15));
        record(&mut self.error, self.asm.push(rbp));
        record(&mut self.error, self.asm.push(rsi));
        record(&mut self.error, self.asm.push(rdi));
        // 8 pushes + return address leave rsp 8 off 16-alignment, the extra 8 realigns it for host calls
        record(&mut self.error, self.asm.sub(rsp, XMM_SAVE + 8));
        for i in 0..XMM_SAVE / 16 {
            let r = self
                .asm
                .movdqu(xmmword_ptr(rsp + i * 16), xmm(FPINS[i as usize]));
            record(&mut self.error, r);
        }
        record(&mut self.error, self.asm.mov(FRAME_BASE, ARGS[0]));
        record(&mut self.error, self.asm.mov(MEM_BASE, ARGS[1]));
        record(&mut self.error, self.asm.jmp(ARGS[2]));
    }
    // ret_exit passes exit_id into eax for return calling convention
    fn ret_exit(&mut self, exit_id: u64) {
        // rax / eax for return values
        record(&mut self.error, self.asm.mov(rax, exit_id));
        self.exit_stub();
    }
    fn exit_slot(&mut self, slot: FrameSlot) {
        self.load_slot(Tmp::T0, slot, OpWidth::W64);
        self.exit_stub();
    }
    // pop stack & mem base & non-callee-saved home regs then return, mirror of trampoline
    fn exit_stub(&mut self) {
        for i in 0..XMM_SAVE / 16 {
            let r = self
                .asm
                .movdqu(xmm(FPINS[i as usize]), xmmword_ptr(rsp + i * 16));
            record(&mut self.error, r);
        }
        record(&mut self.error, self.asm.add(rsp, XMM_SAVE + 8));
        record(&mut self.error, self.asm.pop(rdi));
        record(&mut self.error, self.asm.pop(rsi));
        record(&mut self.error, self.asm.pop(rbp));
        record(&mut self.error, self.asm.pop(r15));
        record(&mut self.error, self.asm.pop(r14));
        record(&mut self.error, self.asm.pop(r13));
        record(&mut self.error, self.asm.pop(MEM_BASE));
        record(&mut self.error, self.asm.pop(FRAME_BASE));
        record(&mut self.error, self.asm.ret());
    }

    fn call_host(&mut self, f: usize, args: &[Arg]) {
        debug_assert!(args.len() <= CALL_ARGS.len());
        // copy Tmp args in first
        let mut staged = 0;
        let mut from = [None; 4];
        for (i, a) in args.iter().enumerate() {
            if let Arg::Tmp(t) = *a {
                debug_assert!(staged < STAGE.len(), "at most 2 Tmp args");
                record(&mut self.error, self.asm.mov(STAGE[staged], r64(t)));
                from[i] = Some(STAGE[staged]);
                staged += 1;
            }
        }
        for (i, a) in args.iter().enumerate() {
            let r = match (*a, from[i]) {
                (_, Some(s)) => self.asm.mov(CALL_ARGS[i], s),
                (Arg::Imm(v), None) => self.asm.mov(CALL_ARGS[i], v),
                (Arg::Frame, None) => self.asm.mov(CALL_ARGS[i], FRAME_BASE),
                (Arg::Mem, None) => self.asm.mov(CALL_ARGS[i], MEM_BASE),
                (Arg::Tmp(_), None) => unreachable!(),
            };
            record(&mut self.error, r);
        }
        // Win64 ABI requires 32 bytes of shadow space before calls so push then pop it after call
        // rsp is 16-aligned, 8 mod 16 on entry, plus entry trampoline pushes rbx
        if SHADOW > 0 {
            record(&mut self.error, self.asm.sub(rsp, SHADOW));
        }
        record(&mut self.error, self.asm.mov(SCRATCH64, f as u64));
        record(&mut self.error, self.asm.call(SCRATCH64));
        if SHADOW > 0 {
            record(&mut self.error, self.asm.add(rsp, SHADOW));
        }
    }

    fn jump(&mut self, target: Label) {
        let st = &mut self.labels[target.0 as usize];
        st.referenced = true;
        let l = st.iced;
        record(&mut self.error, self.asm.jmp(l));
    }

    fn dispatch_static(&mut self, pc: u64, slot_addr: u64) {
        record(&mut self.error, self.asm.mov(rax, pc));
        record(&mut self.error, self.asm.mov(SCRATCH64, slot_addr));
        record(&mut self.error, self.asm.jmp(qword_ptr(SCRATCH64)));
    }
    fn dispatch_slot(&mut self, slot: FrameSlot, table_base: u64, len: u64) {
        self.load_slot(Tmp::T0, slot, OpWidth::W64);
        self.dispatch_t0(table_base, len);
    }
    // split out of dispatch_slot so a region's flush stub can dispatch whatever exit is in T0
    fn dispatch_t0(&mut self, table_base: u64, len: u64) {
        record(&mut self.error, self.asm.mov(r11, len));
        record(&mut self.error, self.asm.cmp(r64(Tmp::T0), r11));
        let ret = self.new_label();
        record(
            &mut self.error,
            self.asm.jae(self.labels[ret.0 as usize].iced),
        );
        record(&mut self.error, self.asm.mov(SCRATCH64, table_base));
        record(
            &mut self.error,
            self.asm.jmp(qword_ptr(SCRATCH64 + r64(Tmp::T0) * 8)),
        );
        self.bind(ret);
        self.exit_stub();
    }

    fn finish(mut self) -> Result<Vec<u8>, EmitError> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        if let Some(i) = self.labels.iter().position(|s| s.referenced && !s.bound) {
            return Err(EmitError::UnboundLabel(Label(i as u32)));
        }
        self.asm
            .assemble(0)
            .map_err(|e| EmitError::Asm(e.to_string()))
    }
}
