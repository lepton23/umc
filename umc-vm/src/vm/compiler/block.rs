use std::ops::Range;

use umc_model::instructions::*;

use crate::vm::{
    helper, memory::safe::SafeAddress, state::RegState, types::address::InstructionAddress,
};

pub(crate) fn scan(
    program: &[Instruction],
    entry_pc: usize,
    state: &RegState<SafeAddress>,
) -> Range<usize> {
    // shortcut: fixed cap stops chains of forward branches from taking over whole program
    const MAX: usize = 256;
    for i in entry_pc..program.len().min(entry_pc + MAX) {
        match &program[i] {
            // nothign after these is reachable by falling through, so block ends
            Instruction::Jmp(_) | Instruction::Jal(..) => return entry_pc..i + 1,
            // targets inside the range become labels, targets outside become exits
            Instruction::Bz(..) | Instruction::Bnz(..) => continue,
            _ => {}
        }
    }
    return entry_pc..program.len().min(entry_pc + MAX);
}

pub(crate) fn is_control_flow_pc(
    instr: &Instruction,
    state: &RegState<SafeAddress>,
) -> (bool, Option<InstructionAddress>) {
    match instr {
        Instruction::Bz(r, _) | Instruction::Bnz(r, _) | Instruction::Jmp(r) => {
            return (true, Some(helper::read_iaddr(r, state)));
        }
        Instruction::Jal(..) => (true, None),
        _ => return (false, None),
    }
}

pub(crate) fn is_control_flow(instr: &Instruction) -> bool {
    match instr {
        Instruction::Bz(..)
        | Instruction::Bnz(..)
        | Instruction::Jmp(..)
        | Instruction::Jal(..) => {
            return true;
        }
        _ => return false,
    }
}
