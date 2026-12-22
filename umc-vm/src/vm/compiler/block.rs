use std::ops::Range;

use umc_model::instructions::*;

use crate::vm::{
    helper, memory::safe::SafeAddress, state::RegState, types::address::InstructionAddress,
};

/// entry up to and including the first control flow instruction, the unit compiled without optimisations
pub(crate) fn basic_block(program: &[Instruction], entry_pc: usize) -> Range<usize> {
    let end = (entry_pc..program.len()).find(|&i| is_control_flow(&program[i]));
    entry_pc..end.map_or(program.len(), |i| i + 1)
}

pub(crate) fn scan(
    program: &[Instruction],
    entry_pc: usize,
    state: &RegState<SafeAddress>,
) -> Range<usize> {
    // shortcut: cap on how far a closing back edge is searched for, raise if big loop bodies stop compiling whole
    const MAX_REGION: usize = 1024;

    // straight-line block first, `return`s became `break`s so the loop region can grow from it
    let mut end = program.len();
    for i in entry_pc..program.len() {
        let (control, to) = is_control_flow_pc(&program[i], state);
        if control {
            if let Some(addr) = to {
                let to = addr.pc();
                // backward into the block, or skipping one instruction (cmov candidate, see lower::select)
                let skips_one = to == i + 2
                    && matches!(program[i], Instruction::Bz(..) | Instruction::Bnz(..));
                if to >= entry_pc && (to <= i || skips_one) {
                    continue;
                }
            }
            end = i + 1;
            break;
        }
    }

    // a later branch back into entry..end closes a loop around the block, so everything up to it
    // (inner loops, if/else arms) joins the region: lower_block labels in-region targets, the rest exit
    // targets past end are a following loop, not this one, so they don't grow it
    for i in end..program.len().min(entry_pc + MAX_REGION) {
        if let (true, Some(to)) = is_control_flow_pc(&program[i], state)
            && (entry_pc..end).contains(&to.pc())
        {
            end = i + 1;
        }
    }
    return entry_pc..end;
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
