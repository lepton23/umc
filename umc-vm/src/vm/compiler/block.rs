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
    for i in entry_pc..program.len() {
        let (control, to) = is_control_flow_pc(&program[i], state);
        if control {
            match to {
                Some(addr) => {
                    let to = addr.pc();
                    // backward into the block, or skipping one instruction (cmov candidate, see lower::select)
                    let skips_one = to == i + 2
                        && matches!(program[i], Instruction::Bz(..) | Instruction::Bnz(..));
                    if to >= entry_pc && (to <= i || skips_one) {
                        continue;
                    }
                }
                None => return entry_pc..i + 1,
            }
            return entry_pc..i + 1;
        }
    }
    return entry_pc..program.len();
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
