use crate::vm::compiler::INTERPRET_BIT;
use crate::vm::compiler::block::{basic_block, scan};
use crate::vm::compiler::bridge::EnterFn;
use crate::vm::compiler::frame::FrameLayout;
use crate::vm::compiler::lower::lower_block;
use crate::vm::compiler::{
    BlockExit, CompileError, CompiledBlock, CompiledRequest, CompiledStats, Compiler,
    bridge::FrameBuffer,
    emit::Emitter,
    emit::NativeEmitter,
    exec_mem::{self, ExecPage},
};
use crate::vm::memory::safe::SafeMemoryManager;
use crate::vm::{OptLevel, RegState, SafeAddress};

use std::ffi::c_void;
use std::marker::PhantomData;
use umc_model::instructions::Instruction;

pub type NativeJit = Jit<NativeEmitter>;

pub(crate) struct Runtime {
    _page: ExecPage,
    pub(crate) enter: EnterFn,
    stub: usize,
}

impl Runtime {
    pub(crate) fn new<E: Emitter>() -> Self {
        let mut t = E::new();
        t.trampoline();
        let mut code = t.finish().expect("trampoline emit");
        let mut s = E::new();
        s.exit_stub();
        let stub_off = code.len();
        code.extend(s.finish().expect("exit stub emit"));
        // shortcut: panics if OS refuses one exec page at startup, can return Result from Jit::new if thats a problem down the line
        let page = ExecPage::commit(&code).expect("runtime page");
        let enter = unsafe { page.as_fn() };
        let stub = page.addr() + stub_off;
        exec_mem::perf_map(page.addr(), stub_off, "umc_jit_trampoline");
        exec_mem::perf_map(stub, code.len() - stub_off, "umc_jit_exit_stub");
        Self {
            _page: page,
            enter,
            stub,
        }
    }
}

#[derive(Clone, Copy)] // lower_block builds a dry-run Ctx and a real one from it
pub struct Table {
    pub base: usize,
    pub len: usize,
}

pub struct Jit<E: Emitter> {
    frame: FrameBuffer,
    _emitter: PhantomData<E>,
    runtime: Runtime,
    table: Box<[usize]>,
    opt: OptLevel,
    pub native_entries: u64,
    pub interpret_exits: Vec<u64>,
    pub blacklisted_pcs: Vec<Option<String>>,
}

impl<E: Emitter> Jit<E> {
    pub fn new(program_len: usize, opt: OptLevel) -> Self {
        let runtime = Runtime::new::<E>();
        // vec![x; n] allocates exactly n, into_boxed_slice drops any spare capacity
        let table = vec![runtime.stub; program_len].into_boxed_slice();
        Self {
            frame: FrameBuffer::new(),
            runtime,
            _emitter: PhantomData,
            table,
            opt,
            native_entries: 0,
            interpret_exits: vec![0; program_len],
            blacklisted_pcs: vec![None; program_len],
        }
    }

    pub fn prepare(
        &mut self,
        layout: &FrameLayout,
        state: &RegState<SafeAddress>,
        constants: &[SafeAddress],
    ) {
        self.frame.prepare(layout, state, constants);
    }

    pub fn commit(&self, layout: &FrameLayout, dirty: &[u16], state: &mut RegState<SafeAddress>) {
        self.frame.commit(layout, dirty, state);
    }

    // runs one block on current frame, no prepare or commit
    pub fn call(&mut self, block: &CompiledBlock, memory: &mut SafeMemoryManager) -> BlockExit {
        // Execute compiled code with Runtime.EnterFn
        let exit_pc = unsafe {
            (self.runtime.enter)(
                self.frame.as_mut_ptr(),
                memory as *mut _ as *mut c_void,
                block.page.addr(),
            )
        };
        self.native_entries += 1;

        // high bit set means hand the pc to the interpreter
        if exit_pc & INTERPRET_BIT != 0 {
            let pc = (exit_pc & !INTERPRET_BIT) as usize;
            self.interpret_exits[pc] += 1;
            BlockExit::Interpret(pc)
        } else {
            BlockExit::Goto(exit_pc as usize)
        }
    }
}

impl<E: Emitter> Compiler for Jit<E> {
    // compile basic block starting at 'entry_pc'
    fn compile_block<'p>(
        &mut self,
        program: &'p [Instruction],
        entry_pc: usize,
        state: &RegState<SafeAddress>,
        layout: &mut FrameLayout,
    ) -> Result<CompiledRequest<'p>, CompileError> {
        let covered = match self.opt {
            OptLevel::None => basic_block(program, entry_pc),
            _ => scan(program, entry_pc, state),
        };
        // table entry is reset to stub before ExecPage is dropped
        match lower_block::<E>(
            program,
            covered.clone(),
            layout,
            Table {
                base: self.table.as_ptr() as usize,
                len: self.table.len(),
            },
            self.opt,
        ) {
            Ok(lowered) => {
                let page = match ExecPage::commit(&lowered.code) {
                    Ok(p) => p,
                    Err(e) => return Err(CompileError::ExecMem(e)),
                };
                exec_mem::perf_map(
                    page.addr(),
                    lowered.code.len(),
                    format_args!("umc_jit_block_pc{entry_pc}-{0}", covered.end),
                );
                // save address of compiled page in jump table
                self.table[entry_pc] = page.addr();
                // save dirty slots early to avoid iterating over read-only slots for commits
                let dirty: Box<[u16]> = layout
                    .slots
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.dirty)
                    .map(|(i, _)| i as u16)
                    .collect();
                let slots = layout.slots.clone();
                Ok(CompiledRequest {
                    block: CompiledBlock {
                        entry_pc,
                        covered,
                        dirty,
                        page,
                    },
                    stats: CompiledStats {
                        program,
                        code: lowered.code,
                        slots,
                    },
                })
            }
            Err(e) => {
                self.blacklisted_pcs[entry_pc as usize] = Some(format!("{:?}", e));
                Err(e)
            }
        }
    }

    // load registers from 'state' to frame, call host code, spill registers, return where to continue from
    fn execute_block(
        &mut self,
        block: &CompiledBlock,
        layout: &FrameLayout,
        state: &mut RegState<SafeAddress>,
        memory: &mut SafeMemoryManager,
        constants: &[SafeAddress],
    ) -> BlockExit {
        // load register states into frame layout
        self.prepare(layout, state, constants);

        // call compiled block
        let exit = self.call(block, memory);

        // spill results from frame back into register state
        self.frame.commit(layout, &block.dirty, state);

        exit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::compiler::CompileError;
    use crate::vm::helper::{read_float, read_iaddr, read_uint};
    use crate::vm::state::StorePrim;
    use crate::vm::types::CastSingleFloat;
    use crate::vm::widths::uint::UIntWidth;
    use umc_compiler::error_display::assemble_prog;
    use umc_model::instructions::{AddParams, AnyConsistentNumOp, ConsistentOp};
    use umc_model::reg_model::{
        FloatRegT, InstrRegT, Reg, RegOrConstant, SignedRegT, UnsignedRegT,
    };
    use umc_model::{RegIndex, RegWidth};

    fn unsigned(index: RegIndex, width: RegWidth) -> Reg<UnsignedRegT> {
        Reg { index, width }
    }

    fn u64_reg(index: RegIndex) -> Reg<UnsignedRegT> {
        unsigned(index, 64)
    }

    // compile block at pc 0, run it once with given u64 regs set
    fn run_block(src: &str, regs: &[(RegIndex, u64)]) -> (BlockExit, RegState<SafeAddress>) {
        let regs: Vec<_> = regs.iter().map(|&(i, v)| (u64_reg(i), v)).collect();
        run_block_with(src, &regs)
    }

    fn run_block_with(
        src: &str,
        regs: &[(Reg<UnsignedRegT>, u64)],
    ) -> (BlockExit, RegState<SafeAddress>) {
        run_instructions(&assemble_prog(src).unwrap().instructions, regs)
    }

    // for instructions the assembler can't produce
    fn run_instructions(
        program: &[Instruction],
        regs: &[(Reg<UnsignedRegT>, u64)],
    ) -> (BlockExit, RegState<SafeAddress>) {
        run_on(program, |state| {
            for &(reg, v) in regs {
                UIntWidth::store_u64(reg, state, v);
            }
        })
    }

    // compile at pc 0, run once on a state built by setup
    fn run_on(
        program: &[Instruction],
        setup: impl FnOnce(&mut RegState<SafeAddress>),
    ) -> (BlockExit, RegState<SafeAddress>) {
        let (exit, state, _) = run_on_mem(program, setup);
        (exit, state)
    }

    fn run_on_mem(
        program: &[Instruction],
        setup: impl FnOnce(&mut RegState<SafeAddress>),
    ) -> (BlockExit, RegState<SafeAddress>, SafeMemoryManager) {
        let mut jit = NativeJit::new(program.len(), OptLevel::Full);
        let mut layout = FrameLayout::new();
        let mut state = RegState::new();
        let mut memory = SafeMemoryManager::new();
        setup(&mut state);
        let request = jit.compile_block(program, 0, &state, &mut layout).unwrap();
        let exit = jit.execute_block(&request.block, &layout, &mut state, &mut memory, &[]);
        (exit, state, memory)
    }

    fn compile_err(src: &str) -> CompileError {
        compile_err_instrs(&assemble_prog(src).unwrap().instructions)
    }

    fn compile_err_instrs(program: &[Instruction]) -> CompileError {
        match NativeJit::new(program.len(), OptLevel::Full).compile_block(
            program,
            0,
            &RegState::new(),
            &mut FrameLayout::new(),
        ) {
            Ok(_) => panic!("expected compile error"),
            Err(e) => e,
        }
    }

    fn f64_reg(index: RegIndex) -> Reg<FloatRegT> {
        Reg { index, width: 64 }
    }

    fn f32_reg(index: RegIndex) -> Reg<FloatRegT> {
        Reg { index, width: 32 }
    }

    // compile block at pc 0, run it once with given f64 regs set
    fn run_f64(src: &str, regs: &[(RegIndex, f64)]) -> (BlockExit, RegState<SafeAddress>) {
        run_on(&assemble_prog(src).unwrap().instructions, |state| {
            for &(i, v) in regs {
                state.store_prim(f64_reg(i), v);
            }
        })
    }

    fn readf<T: CastSingleFloat>(state: &RegState<SafeAddress>, r: Reg<FloatRegT>) -> T {
        read_float(&RegOrConstant::Reg(r), state)
    }

    fn getf(state: &RegState<SafeAddress>, index: RegIndex) -> f64 {
        readf(state, f64_reg(index))
    }

    fn read(state: &RegState<SafeAddress>, reg: Reg<UnsignedRegT>) -> u64 {
        read_uint::<u64, _>(&RegOrConstant::Reg(reg), state).unwrap_or_default()
    }

    fn get(state: &RegState<SafeAddress>, index: RegIndex) -> u64 {
        read(state, u64_reg(index))
    }

    const DIV_PROG: &str = "
        mov u64:3, #1
        div u64:2, u64:0, u64:1
        mov u64:4, #9
    ";

    #[test]
    fn div_runs_natively_when_divisor_nonzero() {
        let (exit, state) = run_block(DIV_PROG, &[(0, 17), (1, 5)]);
        assert_eq!(exit, BlockExit::Goto(3));
        assert_eq!([get(&state, 2), get(&state, 3), get(&state, 4)], [3, 1, 9]);
    }

    #[test]
    fn div_by_zero_register_hands_instruction_to_interpreter() {
        let (exit, state) = run_block(DIV_PROG, &[(0, 17), (1, 0), (2, 5), (4, 7)]);
        assert_eq!(exit, BlockExit::Interpret(1));
        // effects before the div are kept, registers written after it are untouched
        assert_eq!([get(&state, 2), get(&state, 3), get(&state, 4)], [5, 1, 7]);
    }

    #[test]
    fn util_counters_track_entries_exits_and_blacklist() {
        let program = assemble_prog(DIV_PROG).unwrap().instructions;
        let mut jit = NativeJit::new(program.len(), OptLevel::Full);
        let mut layout = FrameLayout::new();
        let (mut state, mut memory) = (RegState::new(), SafeMemoryManager::new());
        let request = jit.compile_block(&program, 0, &state, &mut layout).unwrap();
        // u64:1 unset so div bails at pc 1
        jit.execute_block(&request.block, &layout, &mut state, &mut memory, &[]);
        assert_eq!(jit.native_entries, 1);
        assert_eq!(jit.interpret_exits, [0, 1, 0]);

        let bad = assemble_prog("add u65:0, u65:0, #1\n")
            .unwrap()
            .instructions;
        let mut jit = NativeJit::new(bad.len(), OptLevel::Full);
        assert!(
            jit.compile_block(&bad, 0, &RegState::new(), &mut FrameLayout::new())
                .is_err()
        );
        assert!(jit.blacklisted_pcs[0].is_some());
    }

    #[test]
    fn mod_by_zero_register_hands_instruction_to_interpreter() {
        let (exit, _) = run_block("mod u64:2, u64:0, u64:1\n", &[(0, 17), (1, 0)]);
        assert_eq!(exit, BlockExit::Interpret(0));
    }

    #[test]
    fn div_by_zero_constant_hands_instruction_to_interpreter() {
        let (exit, state) = run_block("div u64:2, u64:0, #0\n", &[(0, 17), (2, 5)]);
        assert_eq!(exit, BlockExit::Interpret(0));
        assert_eq!(get(&state, 2), 5);
    }

    #[test]
    fn straight_line_unsigned_ops() {
        const PROG: &str = "
            mov u64:2, u64:0
            add u64:3, u64:0, u64:1
            sub u64:4, u64:0, u64:1
            mul u64:5, u64:0, #3
            and u64:6, u64:0, u64:1
            xor u64:7, u64:0, u64:1
            not u64:8, u64:1
            sgt u64:9, u64:0, u64:1
            slt u64:10, u64:0, #5
            mod u64:11, u64:0, #5
        ";
        let (exit, state) = run_block(PROG, &[(0, 12), (1, 10)]);
        assert_eq!(exit, BlockExit::Goto(10));
        let got: Vec<u64> = (2..=11).map(|i| get(&state, i)).collect();
        assert_eq!(got, [12, 22, 2, 36, 8, 6, !10, 1, 0, 2]);
    }

    #[test]
    fn jmp_exits_to_target() {
        let (exit, _) = run_block("jmp .END\nnop\n.END:\nnop\n", &[]);
        assert_eq!(exit, BlockExit::Goto(2));
    }

    #[test]
    fn jal_links_next_pc() {
        let (exit, state) = run_block("jal .END, n:0\nnop\n.END:\nnop\n", &[]);
        assert_eq!(exit, BlockExit::Goto(2));
        let link = read_iaddr(&RegOrConstant::Reg(Reg::<InstrRegT>::from_index(0)), &state);
        assert_eq!(link.pc(), 1);
    }

    #[test]
    fn dbg_calls_host_and_continues() {
        let (exit, _) = run_block("dbg u64:0\n", &[(0, 3)]);
        assert_eq!(exit, BlockExit::Goto(1));
    }

    #[test]
    fn non_native_width_is_unsupported() {
        let e = compile_err("add u65:0, u65:0, #1\n");
        assert!(
            matches!(e, CompileError::Unsupported { pc: 0, .. }),
            "{e:?}"
        );
    }

    #[test]
    fn float_arith_f64() {
        const PROG: &str = "
            add f64:2, f64:0, f64:1
            sub f64:3, f64:0, f64:1
            mul f64:4, f64:0, f64:1
            div f64:5, f64:0, f64:1
            mod f64:6, f64:0, f64:1
            add f64:7, f64:0, #0.25
        ";
        let (exit, state) = run_f64(PROG, &[(0, -7.5), (1, 2.0)]);
        assert_eq!(exit, BlockExit::Goto(6));
        let got: Vec<f64> = (2..=7).map(|i| getf(&state, i)).collect();
        assert_eq!(
            got,
            [-5.5, -9.5, -15.0, -3.75, (-7.5f64).rem_euclid(2.0), -7.25]
        );
    }

    #[test]
    fn float_f32_narrows_constants_and_mods() {
        let prog = assemble_prog("add f32:1, f32:0, #0.1\nmod f32:2, f32:0, #2.0\n").unwrap();
        let (_, state) = run_on(&prog.instructions, |s| s.store_prim(f32_reg(0), -7.5f32));
        assert_eq!(readf::<f32>(&state, f32_reg(1)), -7.5f32 + 0.1f64 as f32);
        assert_eq!(readf::<f32>(&state, f32_reg(2)), (-7.5f32).rem_euclid(2.0));
    }

    #[test]
    fn float_mov_turns_neg_zero_positive() {
        let (_, state) = run_f64("mov f64:1, f64:0\n", &[(0, -0.0)]);
        assert_eq!(getf(&state, 1).to_bits(), 0.0f64.to_bits());
    }

    #[test]
    fn casts_match_rust_as() {
        use crate::vm::helper::read_int;
        use umc_model::reg_model::SignedRegT;
        let s = |index, width| Reg::<SignedRegT> { index, width };
        let u = unsigned;
        const PROG: &str = "
            cast i64:1, f32:0
            cast u32:2, f64:0
            cast i32:3, f64:1
            cast f64:2, i32:4
            cast f32:3, i64:5
            cast f64:4, f32:0
            cast i64:6, i32:4
            cast u64:7, u32:8
            cast u32:9, u64:10
            cast u32:11, i32:4
            cast u64:12, f32:5
        ";
        let prog = assemble_prog(PROG).unwrap();
        let (exit, st) = run_on(&prog.instructions, |st| {
            st.store_prim(f32_reg(0), -3.75f32);
            st.store_prim(f64_reg(0), 1e20f64);
            st.store_prim(f64_reg(1), f64::NAN);
            st.store_prim(s(4, 32), -7i32);
            st.store_prim(s(5, 64), i64::MAX);
            st.store_prim(u(8, 32), u32::MAX);
            st.store_prim(u(10, 64), 0x1_2345_6789u64);
            st.store_prim(f32_reg(5), -1.0f32);
        });
        assert_eq!(exit, BlockExit::Goto(11));
        let int = |r| read_int::<i64, _>(&RegOrConstant::Reg(r), &st);
        assert_eq!(int(s(1, 64)), -3); // trunc toward zero
        assert_eq!(read(&st, u(2, 32)), u32::MAX as u64); // saturates
        assert_eq!(int(s(3, 32)), 0); // NaN
        assert_eq!(readf::<f64>(&st, f64_reg(2)), -7.0);
        assert_eq!(readf::<f32>(&st, f32_reg(3)), i64::MAX as f32);
        assert_eq!(readf::<f64>(&st, f64_reg(4)), -3.75);
        assert_eq!(int(s(6, 64)), -7); // sign extends
        assert_eq!(read(&st, u(7, 64)), u32::MAX as u64); // zero extends
        assert_eq!(read(&st, u(9, 32)), 0x2345_6789); // truncates
        assert_eq!(read(&st, u(11, 32)), -7i32 as u32 as u64); // bitwise
        assert_eq!(read(&st, u(12, 64)), 0); // negative float to unsigned
    }

    #[test]
    fn native_int_and_float_resize_casts_match_rust_as() {
        const PROG: &str = "
            cast f32:1, u32:0
            cast f64:1, u8:1
            cast f32:2, f64:0
            cast f64:2, i64:2
            cast f64:3, u64:3
        ";
        let prog = assemble_prog(PROG).unwrap();
        let (exit, st) = run_on(&prog.instructions, |st| {
            st.store_prim(unsigned(0, 32), u32::MAX);
            st.store_prim(unsigned(1, 8), 200u8);
            st.store_prim(f64_reg(0), 0.1f64);
            st.store_prim(Reg::<SignedRegT> { index: 2, width: 64 }, -5i64);
            st.store_prim(u64_reg(3), u64::MAX);
        });
        assert_eq!(exit, BlockExit::Goto(5));
        assert_eq!(readf::<f32>(&st, f32_reg(1)), u32::MAX as f32);
        assert_eq!(readf::<f64>(&st, f64_reg(1)), 200.0);
        assert_eq!(readf::<f32>(&st, f32_reg(2)), 0.1f64 as f32);
        assert_eq!(readf::<f64>(&st, f64_reg(2)), -5.0);
        assert_eq!(readf::<f64>(&st, f64_reg(3)), u64::MAX as f64); // host path
    }

    #[test]
    fn float_div_by_zero_is_inf() {
        let (exit, state) = run_f64("div f64:1, f64:0, #0.0\n", &[(0, 1.0)]);
        assert_eq!(exit, BlockExit::Goto(1));
        assert_eq!(getf(&state, 1), f64::INFINITY);
    }

    // Only works on x86, NAN is greater than 0 on arm
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn float_compare() {
        const PROG: &str = "
            seq u64:2, f64:0, f64:1
            sgt u64:3, f64:0, f64:1
            sge u64:4, f64:0, f64:1
            slt u64:5, f64:0, f64:1
            sle u64:6, f64:0, f64:1
        ";
        let flags = |a, b| {
            let (_, state) = run_f64(PROG, &[(0, a), (1, b)]);
            (2..=6).map(|i| get(&state, i)).collect::<Vec<_>>()
        };
        assert_eq!(flags(1.0, 2.0), [0, 0, 0, 1, 1]);
        assert_eq!(flags(1.0, f64::NAN), [0, 0, 0, 0, 0]);
    }

    #[test]
    fn float_bitwise_and_mixed_widths_are_unsupported() {
        let and = Instruction::And(AnyConsistentNumOp::Float(ConsistentOp::Single(
            f64_reg(0),
            RegOrConstant::Reg(f64_reg(1)),
            RegOrConstant::Const(1.0),
        )));
        let mixed = Instruction::Add(AddParams::Float(ConsistentOp::Single(
            f64_reg(0),
            RegOrConstant::Reg(f32_reg(1)),
            RegOrConstant::Const(1.0),
        )));
        for instr in [and, mixed] {
            let e = compile_err_instrs(&[instr]);
            assert!(
                matches!(e, CompileError::Unsupported { pc: 0, .. }),
                "{e:?}"
            );
        }
    }

    use crate::vm::memory::MemoryManager;

    fn geti(state: &RegState<SafeAddress>, index: RegIndex, width: RegWidth) -> i64 {
        crate::vm::helper::read_int::<i64, _>(
            &RegOrConstant::Reg(Reg::<SignedRegT> { index, width }),
            state,
        )
    }

    #[test]
    fn inline_load_store_extends_by_width() {
        const PROG: &str = "
            alloc m:0, #16
            store m:0, u64:0
            load u8:1, m:0
            load i8:2, m:0
            load u16:3, m:0
            load i16:4, m:0
            load u32:5, m:0
            load i32:6, m:0
            load u64:7, m:0
            add m:1, m:0, #8
            store m:1, f32:0
            load f32:1, m:1
            store m:1, u8:9
        ";
        let prog = assemble_prog(PROG).unwrap().instructions;
        let (exit, state, mem) = run_on_mem(&prog, |st| {
            UIntWidth::store_u64(u64_reg(0), st, 0x8081_8283_8485_8687);
            UIntWidth::store_u64(unsigned(9, 8), st, 0xAB);
            st.store_prim(f32_reg(0), -2.5f32);
        });
        assert_eq!(exit, BlockExit::Goto(prog.len()));
        assert_eq!(read(&state, unsigned(1, 8)), 0x87);
        assert_eq!(geti(&state, 2, 8), 0x87u8 as i8 as i64);
        assert_eq!(read(&state, unsigned(3, 16)), 0x8687);
        assert_eq!(geti(&state, 4, 16), 0x8687u16 as i16 as i64);
        assert_eq!(read(&state, unsigned(5, 32)), 0x8485_8687);
        assert_eq!(geti(&state, 6, 32), 0x8485_8687u32 as i32 as i64);
        assert_eq!(get(&state, 7), 0x8081_8283_8485_8687);
        assert_eq!(readf::<f32>(&state, f32_reg(1)), -2.5);
        // native stores must match the interpreter's little endian Serializable
        let base = SafeAddress::from_id(0);
        assert_eq!(mem.load_prim::<u64>(&base).unwrap(), 0x8081_8283_8485_8687);
        let hi = SafeAddress::from_parts(0, 8);
        assert_eq!(
            mem.load_prim::<u32>(&hi).unwrap(),
            (-2.5f32).to_bits() & !0xFF | 0xAB
        );
    }

    #[test]
    fn mem_view_shared_through_add_and_survives_homes() {
        // m:1 = m:0 + 8 shares m:0's view, value loads in between churn the home regs
        const PROG: &str = "
            alloc m:0, #16
            store m:0, u64:0
            add m:1, m:0, #8
            store m:1, u64:1
            add u64:4, u64:0, u64:1
            add u64:5, u64:4, u64:1
            add u64:6, u64:5, u64:0
            load u64:2, m:1
            load u64:3, m:0
        ";
        let prog = assemble_prog(PROG).unwrap().instructions;
        let (exit, state, _) = run_on_mem(&prog, |st| {
            UIntWidth::store_u64(u64_reg(0), st, 11);
            UIntWidth::store_u64(u64_reg(1), st, 22);
        });
        assert_eq!(exit, BlockExit::Goto(prog.len()));
        assert_eq!(get(&state, 2), 22);
        assert_eq!(get(&state, 3), 11);
        assert_eq!(get(&state, 6), 11 + 22 + 22 + 11);
    }

    #[test]
    fn fused_gep_matches_unfused_semantics() {
        const PROG: &str = "
            alloc m:0, #64
            mov i32:2, #-3
            mov i64:9, #2
            add m:0, m:0, #32
            cast i64:1, i32:2
            mul i64:3, i64:1, #8
            add m:1, m:0, i64:3
            store m:1, u64:5
            mul i64:4, i64:9, #4
            add m:2, m:0, i64:4
            store m:2, u32:6
            cast i64:10, i32:2
            mul i64:10, i64:10, #8
            add m:0, m:0, i64:10
            load u64:7, m:0
        ";
        let prog = assemble_prog(PROG).unwrap().instructions;
        let (exit, state, mem) = run_on_mem(&prog, |st| {
            UIntWidth::store_u64(u64_reg(5), st, 0xDEAD_BEEF_CAFE);
            UIntWidth::store_u64(unsigned(6, 32), st, 0x1234_5678);
        });
        assert_eq!(exit, BlockExit::Goto(prog.len()));
        // temps are still written for anything that reads them later
        assert_eq!(geti(&state, 1, 64), -3);
        assert_eq!(geti(&state, 3, 64), -24);
        assert_eq!(geti(&state, 4, 64), 8);
        assert_eq!(geti(&state, 10, 64), -24);
        // m:1 = 32 - 24, m:2 = 32 + 8, m:0 moved onto m:1 in place
        let at = |off| {
            mem.load_prim::<u64>(&SafeAddress::from_parts(0, off))
                .unwrap()
        };
        assert_eq!(at(8), 0xDEAD_BEEF_CAFE);
        assert_eq!(at(40) as u32, 0x1234_5678);
        assert_eq!(get(&state, 7), 0xDEAD_BEEF_CAFE);
    }

    #[test]
    fn inline_access_bails_on_bad_address() {
        let cases = [
            // reads past end
            (
                "alloc m:0, #4
                load u64:1, m:0
                ",
                1,
            ),
            (
                "alloc m:0, #4
                add m:0, m:0, #1
                load u32:1, m:0
                ",
                2,
            ),
            (
                "alloc m:0, #4
                add m:0, m:0, #4
                store m:0, u8:1
                ",
                2,
            ),
            // freed block
            (
                "alloc m:0, #8
                free m:0
                load u8:1, m:0
                ",
                2,
            ),
            // unset register is the NULL block
            ("store m:3, u64:1\n", 0),
            // fused GEP bails at its first instruction, before writing temps
            (
                "cast i64:1, i32:2
                mul i64:3, i64:1, #8
                add m:1, m:3, i64:3
                ",
                0,
            ),
            // cached view of a block must not survive a free
            (
                "alloc m:0, #8
                load u8:1, m:0
                free m:0
                load u8:2, m:0
                ",
                3,
            ),
            // or the register being pointed at a different block
            (
                "alloc m:0, #8
                alloc m:1, #4
                load u64:1, m:0
                mov m:0, m:1
                load u64:2, m:0
                ",
                4,
            ),
        ];
        for (src, pc) in cases {
            let (exit, _) = run_block(src, &[]);
            assert_eq!(exit, BlockExit::Interpret(pc), "{src}");
        }
    }

    // runs src with i64:0 = 9, i64:1 = cond, returns (exit, i64:0, i64:1)
    fn run_select(src: &str, cond: i64) -> (BlockExit, i64, i64) {
        let (exit, st) = run_on(&assemble_prog(src).unwrap().instructions, |st| {
            st.store_prim(
                Reg::<SignedRegT> {
                    index: 0,
                    width: 64,
                },
                9i64,
            );
            st.store_prim(
                Reg::<SignedRegT> {
                    index: 1,
                    width: 64,
                },
                cond,
            );
        });
        (exit, geti(&st, 0, 64), geti(&st, 1, 64))
    }

    #[test]
    fn fused_compare_branch_matches_flag() {
        // bz skipping one stays in the block, so .OUT is an in-block label; the flag is still written
        let in_block = "
            slt u64:1, u64:0, #5
            bz .OUT, u64:1
            mov u64:2, #7
        .OUT:
            nop
        ";
        for (x, flag, two) in [(3, 1, 7), (5, 0, 0), (9, 0, 0)] {
            let (exit, st) = run_block(in_block, &[(0, x)]);
            assert_eq!(exit, BlockExit::Goto(4));
            assert_eq!((get(&st, 1), get(&st, 2)), (flag, two), "x = {x}");
        }
        // .OUT is past the block end, so the branch leaves it; signed compare, bz negates it
        let leaves = |br: &str| {
            format!(
                "sge u64:1, i64:0, #-2
                {br} .OUT, u64:1
                nop
                nop
            .OUT:
                nop
            "
            )
        };
        for (x, flag) in [(-5i64, 0), (-2, 1), (4, 1)] {
            for (br, taken) in [("bnz", flag == 1), ("bz", flag == 0)] {
                let prog = assemble_prog(&leaves(br)).unwrap().instructions;
                let (exit, st) = run_on(&prog, |st| {
                    st.store_prim(Reg::<SignedRegT> { index: 0, width: 64 }, x)
                });
                assert_eq!(exit, BlockExit::Goto(if taken { 4 } else { 2 }), "{br} x = {x}");
                assert_eq!(get(&st, 1), flag);
            }
        }
    }

    // block runs on through .END since bz skipping one instruction stays in it
    #[test]
    fn branch_over_mov_selects() {
        let full = "
            mov i64:0, #1
            bz .END, i64:1
            mov i64:0, #2
        .END:
            nop
        ";
        assert_eq!(run_select(full, 0), (BlockExit::Goto(4), 1, 0));
        assert_eq!(run_select(full, -5), (BlockExit::Goto(4), 2, -5));

        // no default mov: old value kept, bnz flips the condition
        let bare = "
            bnz .END, i64:1
            mov i64:0, #2
        .END:
            nop
        ";
        assert_eq!(run_select(bare, 0), (BlockExit::Goto(3), 2, 0));
        assert_eq!(run_select(bare, 4), (BlockExit::Goto(3), 9, 4));

        // condition is the register the first mov writes, must see the new value
        let alias = "
            mov i64:1, #0
            bz .END, i64:1
            mov i64:1, #2
        .END:
            nop
        ";
        assert_eq!(run_select(alias, 7), (BlockExit::Goto(4), 9, 0));
    }
}
