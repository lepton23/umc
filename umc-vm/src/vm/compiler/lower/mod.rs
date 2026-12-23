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

use std::cmp::Reverse;
use std::ops::Range;

use rustc_hash::{FxHashMap, FxHashSet};
use umc_model::RegIndex;
use umc_model::instructions::*;
use umc_model::reg_model::{MemRegT, RegOrConstant, SignedRegT};

use crate::vm::compiler::frame::{FrameSlot, MemKey, SlotKey};
use crate::vm::compiler::jit::Table;
use crate::vm::compiler::{BlockExit, CompileError, frame::FrameLayout};
use crate::vm::compiler::{INTERPRET_BIT, emit::*};
use crate::vm::{OPT, OptLevel, helper};

pub(crate) struct Lowered {
    pub code: Vec<u8>,
}

// mem view lives in homes VIEW1_HOME.. (H1 / H2)  VIEW2_HOME.. (H3 / H4)
const HOME_BASES: [usize; 2] = [1, 3];
const PAIRS: [(Tmp, Tmp); 2] = [(Tmp::H1, Tmp::H2), (Tmp::H3, Tmp::H4)];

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
    views: [Vec<FrameSlot>; 2],
    views_rr: usize,
    pinned: [Option<FrameSlot>; 2], // base block slot a pair is pinned to for the whole block
    // instruction currently being lowered
    pc: usize,
    entry: usize,
    // label for each pc in entry..end that an in-block jump lands on
    pc_labels: Vec<Option<Label>>,
    // loop region pins: (slot, reg, written in region), the slot lives in reg for the whole region
    // reads / writes are register moves, the frame only catches up at exits and host calls (dirty write-back)
    pins: Vec<(FrameSlot, Tmp, bool)>,
    fpins: Vec<(FrameSlot, FTmp, bool)>,
    // shared stub every exit goes through when there are pins: flush written pins, dispatch on T0
    flush: Option<Label>,
    // frame traffic per slot (int accesses, float accesses, written), a dry run's tally picks the pins
    uses: FxHashMap<FrameSlot, (u32, u32, bool)>,
    // what one access at each pc of the block counts for in uses, only filled for the dry run
    weights: Vec<u32>,
}

impl<'a, E: Emitter> Ctx<'a, E> {
    fn new(
        program: &[Instruction],
        range: Range<usize>,
        layout: &'a mut FrameLayout,
        table: Table,
    ) -> Self {
        let mut e = E::new();
        let mut pc_labels = vec![None; range.len()];
        let mut mark = |t: usize| {
            // unlabelled targets leave the block, even a jump back to its own entry
            if OPT != OptLevel::None && range.contains(&t) {
                pc_labels[t - range.start].get_or_insert_with(|| e.new_label());
            }
        };
        for i in range.clone() {
            match &program[i] {
                // branch fallthrough is lowered inline (control::branch_zero), so only real targets get labels
                Instruction::Jmp(t)
                | Instruction::Jal(t, _)
                | Instruction::Bz(t, _)
                | Instruction::Bnz(t, _) => {
                    if let RegOrConstant::Const(t) = t {
                        mark(*t);
                    }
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
            views: [const { Vec::new() }; 2],
            views_rr: 0,
            pinned: [None; 2],
            pc,
            entry: pc,
            pc_labels,
            pins: Vec::new(),
            fpins: Vec::new(),
            flush: None,
            uses: FxHashMap::default(),
            weights: Vec::new(),
        }
    }

    fn pc_label(&self, pc: usize) -> Option<Label> {
        self.pc_labels
            .get(pc.checked_sub(self.entry)?)
            .copied()
            .flatten()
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
        // the pc (or Interpret bit) rides in T0 to the flush stub, which dispatches it like below
        if let Some(flush) = self.flush {
            let v = match to {
                BlockExit::Goto(pc) => pc as u64,
                BlockExit::Interpret(pc) => INTERPRET_BIT | pc as u64,
            };
            self.e.mov_imm(Tmp::T0, v, OpWidth::W64);
            return self.e.jump(flush);
        }
        match to {
            BlockExit::Goto(pc) if pc < self.table.len && OPT != OptLevel::None => {
                self.e
                    .dispatch_static(pc as u64, (self.table.base + pc * 8) as u64);
            }
            BlockExit::Goto(pc) => return self.e.ret_exit(pc as u64),
            BlockExit::Interpret(pc) => self.e.ret_exit(INTERPRET_BIT | pc as u64),
        }
    }

    /// return from compiled code, continuing at pc in slot
    fn exit_slot(&mut self, slot: FrameSlot) {
        if let Some(flush) = self.flush {
            // instr slots are never pinned, so the frame holds the target
            self.e.load_slot(Tmp::T0, slot, OpWidth::W64);
            return self.e.jump(flush);
        }
        if OPT == OptLevel::None {
            return self.e.exit_slot(slot);
        }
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
        // fixed pin set, so one stub serves every exit: unwritten pins still match the frame and are skipped
        if let Some(flush) = self.flush {
            self.e.bind(flush);
            self.flush_pins();
            self.e
                .dispatch_t0(self.table.base as u64, self.table.len as u64);
        }
        Ok(Lowered {
            code: self.e.finish().map_err(CompileError::Emit)?,
        })
    }

    // wrapper functions for storing to slots to work with cache
    fn load_slot(&mut self, t: Tmp, slot: FrameSlot, w: OpWidth) {
        self.count(slot, false, false);
        if let Some(p) = self.pin_of(slot) {
            return self.e.mov_rr(t, p, w);
        }
        if let Some(h) = self.home_of(slot, w) {
            self.e.mov_rr(t, h, w);
        } else {
            self.e.load_slot(t, slot, w);
            self.bind(slot, t, w);
        }
    }
    /// register holding slot: its pin, else scratch after loading it
    /// read it at w only (a W32 pin's top half can be stale) and before anything stores to slot
    fn use_reg(&mut self, slot: FrameSlot, scratch: Tmp, w: OpWidth) -> Tmp {
        if let Some(p) = self.pin_of(slot) {
            return p;
        }
        self.load_slot(scratch, slot, w);
        scratch
    }
    fn fload_slot(&mut self, f: FTmp, slot: FrameSlot, w: OpWidth) {
        self.count(slot, true, false);
        if let Some(p) = self.fpin_of(slot) {
            return self.e.fmov_rr(f, p, w);
        }
        if let Some(h) = self.fhome_of(slot, w) {
            self.e.fmov_rr(f, h, w);
        } else {
            self.e.fload_slot(f, slot, w);
            self.fbind(slot, f, w);
        }
    }
    /// use_reg for a float slot
    fn use_freg(&mut self, slot: FrameSlot, scratch: FTmp, w: OpWidth) -> FTmp {
        if let Some(p) = self.fpin_of(slot) {
            return p;
        }
        self.fload_slot(scratch, slot, w);
        scratch
    }
    fn store_slot(&mut self, slot: FrameSlot, t: Tmp, w: OpWidth) {
        self.count(slot, false, true);
        // a float slot can be cached in both files (host call results are stored as ints)
        self.invalidate(slot);
        self.finvalidate(slot);
        self.views[0].retain(|s| *s != slot);
        self.views[1].retain(|s| *s != slot);
        // pinned: no write-through, the flush stub writes it back once at exit
        if let Some(p) = self.pin_of(slot) {
            return self.e.mov_rr(p, t, w);
        }
        self.e.store_slot(slot, t, w);
        self.bind(slot, t, w);
    }
    fn fstore_slot(&mut self, slot: FrameSlot, f: FTmp, w: OpWidth) {
        self.count(slot, true, true);
        self.invalidate(slot);
        self.finvalidate(slot);
        if let Some(p) = self.fpin_of(slot) {
            return self.e.fmov_rr(p, f, w);
        }
        self.e.fstore_slot(slot, f, w);
        self.fbind(slot, f, w);
    }

    fn pin_of(&self, slot: FrameSlot) -> Option<Tmp> {
        self.pins.iter().find(|p| p.0 == slot).map(|p| p.1)
    }
    fn fpin_of(&self, slot: FrameSlot) -> Option<FTmp> {
        self.fpins.iter().find(|p| p.0 == slot).map(|p| p.1)
    }
    fn count(&mut self, slot: FrameSlot, float: bool, write: bool) {
        let w = self.weights.get(self.pc - self.entry).copied().unwrap_or(1);
        let u = self.uses.entry(slot).or_default();
        if float {
            u.1 += w;
        } else {
            u.0 += w;
        }
        u.2 |= write;
    }

    /// hottest int / float slots of a dry run, most frame accesses first (weighted by loop depth)
    /// a slot accessed as both int and float (casts, bitwise float ops) stays in the frame,
    /// pinning it to one register file would leave the other reading a stale frame
    /// value and mem offset slots only: instr slots are read by dispatch_slot and mem block slots by pin(),
    /// both straight from the frame; host calls are fine since call_host flushes and reloads pins
    fn choose_pins(&self) -> (Vec<(FrameSlot, Tmp, bool)>, Vec<(FrameSlot, FTmp, bool)>) {
        let mut ranked: Vec<_> = self.uses.iter().map(|(&s, &u)| (s, u)).collect();
        // slot index breaks ties so the choice doesn't depend on hash order
        ranked.sort_unstable_by_key(|&(s, (i, f, _))| (Reverse(i + f), s.0));
        let (mut pins, mut fpins) = (Vec::new(), Vec::new());
        for (s, (i, f, written)) in ranked {
            match self.layout.slots[s.0 as usize].key {
                SlotKey::Unsigned { .. } | SlotKey::Signed { .. } | SlotKey::MemOffset { .. }
                    if f == 0 && pins.len() < PINS.len() =>
                {
                    pins.push((s, PINS[pins.len()], written))
                }
                SlotKey::Float { .. } if i == 0 && fpins.len() < FPINS.len() => {
                    fpins.push((s, FPINS[fpins.len()], written))
                }
                _ => {}
            }
        }
        (pins, fpins)
    }
    // full 64 bits both ways so an unwritten pin round trips the slot unchanged
    fn load_pins(&mut self) {
        for &(s, p, _) in &self.pins {
            self.e.load_slot(p, s, OpWidth::W64);
        }
        for &(s, p, _) in &self.fpins {
            self.e.fload_slot(p, s, OpWidth::W64);
        }
    }
    fn flush_pins(&mut self) {
        for &(s, p, _) in self.pins.iter().filter(|p| p.2) {
            self.e.store_slot(s, p, OpWidth::W64);
        }
        for &(s, p, _) in self.fpins.iter().filter(|p| p.2) {
            self.e.fstore_slot(s, p, OpWidth::W64);
        }
    }
    // host calls clobber caller-saved homes (r8 / r9, all of arm x11-15)
    // adn they can also write any slot through Arg::Frame
    // alloc or free could also move or remove the block
    // so clear cache and retain pinned mem addrs
    fn call_host(&mut self, f: usize, args: &[Arg]) {
        self.clear();
        // host reads / writes the frame and clobbers caller-saved pins (SysV rsi / rdi / xmm), sync around it
        self.flush_pins();
        self.e.call_host(f, args);
        self.load_pins();
        for k in 0..PAIRS.len() {
            if self.pinned[k].is_some() {
                self.pin(k);
            }
        }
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
        // a pinned slot already has a register, caching it in a home too would only waste one
        if OPT == OptLevel::None || self.pin_of(slot).is_some() {
            return;
        }
        self.invalidate(slot);

        // skip any homes owned by live views (pinned ones always are)
        let owned = |i: usize| {
            (0..PAIRS.len()).any(|k| {
                !self.views[k].is_empty() && (HOME_BASES[k]..HOME_BASES[k] + 2).contains(&i)
            })
        };
        let mut i = self.next_home;
        // H0 never owned so this is guaranteed to end
        while owned(i) {
            i = (i + 1) % 5;
        }

        self.homes[i] = Some((slot, w));
        self.e.mov_rr(home_from_idx(i), t, w);
        self.next_home = (i + 1) % 5;
    }
    fn fbind(&mut self, slot: FrameSlot, f: FTmp, w: OpWidth) {
        if OPT == OptLevel::None || self.fpin_of(slot).is_some() {
            return;
        }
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

    // GEP uses m:10+ as temporary registers but we'd like to retain the original stored addresses using pinned
    fn clear(&mut self) {
        self.homes = [None; 5];
        self.fhomes = [None; 5];
        for k in 0..2 {
            self.views[k] = self.pinned[k].into_iter().collect(); // keep base, drop aliases
        }
    }

    // define pairs of home registers as being pinned to specific cached memory addrs
    fn pin(&mut self, k: usize) {
        let (p, n) = PAIRS[k];
        let b = self.pinned[k].unwrap();
        let skip = self.e.new_label();
        self.e.mov_imm(n, 0, OpWidth::W64); // len 0 if the view fails
        self.e.load_slot(p, b, OpWidth::W64); // raw emitter load: dont bind a home
        self.e.mem_view(p, p, n, skip); // block reg == ptr reg is fine on both emitters
        self.e.bind(skip);
        self.views[k] = vec![b];
    }
}

/// 8^(loop depth) for each pc in range, so a use in an inner loop outranks many outside it
fn loop_weights(program: &[Instruction], range: Range<usize>) -> Vec<u32> {
    // header -> last back edge, so a loop with several back edges is one level
    let mut loops = FxHashMap::default();
    for i in range.clone() {
        if let Instruction::Jmp(RegOrConstant::Const(t))
        | Instruction::Bz(RegOrConstant::Const(t), _)
        | Instruction::Bnz(RegOrConstant::Const(t), _) = &program[i]
            && (range.start..=i).contains(t)
        {
            loops.insert(*t, i);
        }
    }
    range
        .map(|pc| {
            let depth = loops.iter().filter(|&(&t, &end)| (t..=end).contains(&pc));
            // capped so the tallies can't overflow
            8u32.pow(depth.count().min(5) as u32)
        })
        .collect()
}

/// locate invariate bases used in llvm GEP loops and cache for quick access
/// address operands never written in range, most accessed first, at most `max`
/// an access through a reg made by mov / add from a base counts towards that base
/// (gemm only ever accesses through derived regs, so bases alone would count 0)
fn hoistable(program: &[Instruction], range: Range<usize>, max: usize) -> Vec<MemKey> {
    fn key(a: &RegOrConstant<MemRegT>) -> MemKey {
        match a {
            RegOrConstant::Reg(r) => MemKey::Reg(r.index),
            RegOrConstant::Const(c) => MemKey::Const(*c),
        }
    }
    // follows a derived reg back to the operand it was computed from
    fn root(roots: &FxHashMap<RegIndex, MemKey>, k: MemKey) -> MemKey {
        match k {
            MemKey::Reg(i) => roots.get(&i).copied().unwrap_or(k),
            c => c,
        }
    }

    let body = &program[range];
    let mut written = FxHashSet::default();
    let mut roots = FxHashMap::default();
    // first pass finds every write, so loop-carried derived regs (used above their add) still resolve
    for ins in body {
        match ins {
            Instruction::Mov(MovParams::MemAddress(d, s))
            | Instruction::Add(AddParams::MemAddress(d, s, _)) => {
                written.insert(d.index);
                let r = root(&roots, key(s));
                roots.insert(d.index, r);
            }
            Instruction::Alloc(d, _) | Instruction::Load(AnySingleReg::Mem(d), _) => {
                written.insert(d.index);
            }
            _ => {}
        }
    }

    let mut used: FxHashMap<MemKey, usize> = FxHashMap::default();
    for ins in body {
        if let Instruction::Load(_, a) | Instruction::Store(a, _) = ins {
            *used.entry(root(&roots, key(a))).or_default() += 1;
        }
    }

    let mut bases: Vec<(MemKey, usize)> = used
        .into_iter()
        .filter(|(k, _)| !matches!(k, MemKey::Reg(i) if written.contains(i)))
        .collect();
    bases.sort_unstable_by_key(|&(_, n)| Reverse(n));
    bases.into_iter().take(max).map(|(k, _)| k).collect()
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
    // only worth it when the region loops, the prologue then runs once per entry, not per iteration
    // any back edge counts now, loop regions can start with preheader code before the header
    let loops = range.clone().any(|i| match &program[i] {
        Instruction::Jmp(RegOrConstant::Const(t))
        | Instruction::Bz(RegOrConstant::Const(t), _)
        | Instruction::Bnz(RegOrConstant::Const(t), _) => (range.start..=i).contains(t),
        _ => false,
    });

    let loops = loops && OPT == OptLevel::Full;

    // dry run tallies frame traffic per slot to pick pins, its code is thrown away
    // lowering is deterministic, so the real run makes the same slots and accesses
    let pins = if loops {
        let mut dry = Ctx::<E>::new(program, range.clone(), layout, table);
        dry.weights = loop_weights(program, range.clone());
        lower_range(&mut dry, program, range.clone(), loops)?;
        dry.choose_pins()
    } else {
        Default::default()
    };

    let mut cx = Ctx::<E>::new(program, range.clone(), layout, table);
    (cx.pins, cx.fpins) = pins;
    if !cx.pins.is_empty() || !cx.fpins.is_empty() {
        cx.flush = Some(cx.e.new_label());
    }
    lower_range(&mut cx, program, range, loops)?;
    cx.finish()
}

/// prologue then every instruction of the region, shared by the dry and real runs
fn lower_range<E: Emitter>(
    cx: &mut Ctx<E>,
    program: &[Instruction],
    range: Range<usize>,
    loops: bool,
) -> Result<(), CompileError> {
    if loops {
        // the last pair stays floating for bases written in the loop and aliases dropped at labels
        let bases = hoistable(program, range.clone(), PAIRS.len() - 1);
        for (k, base) in bases.into_iter().enumerate() {
            cx.pinned[k] = Some(cx.layout.mem_read_slot(base));
        }
    }

    for k in 0..2 {
        if cx.pinned[k].is_some() {
            cx.pin(k);
        }
    }
    // preheader: pins load once per entry, back edges land on the entry label bound after this
    cx.load_pins();

    let mut pc = range.start;
    while pc < range.end {
        cx.pc = pc;
        if let Some(l) = cx.pc_label(pc) {
            // other paths land here with different home regs; cache is write-through so forgetting it is enough
            cx.clear();
            cx.e.bind(l);
        }
        // look ahead for gep instructions
        // never fuse across a jump target, its label must be bound at its own pc
        let stop = cx.next_target(pc + 1).unwrap_or(range.end);
        let fused = mem::gep(cx, &program[pc..stop])?;
        if fused > 0 {
            pc += fused;
            continue;
        }
        let fused = cmp_branch(cx, &program[pc..stop])?;
        if fused > 0 {
            pc += fused;
            continue;
        }
        // peek ahead for select instruction patterns, it checks jump targets itself
        // since its own bz labels the instructions it fuses
        let fused = select(cx, &program[range.clone()], pc - range.start)?;
        if fused > 0 {
            pc += fused;
            continue;
        }

        if let Flow::End = lower_instr(cx, &program[pc])? {
            // no fallthrough: code after here is only reachable through an in-block jump
            match cx.next_target(pc + 1) {
                Some(t) => pc = t,
                None => return Ok(()),
            }
            continue;
        }
        pc += 1;
    }

    // fallthrough exit at end of block
    cx.exit(BlockExit::Goto(range.end));
    Ok(())
}

/// int compare into a flag then bz / bnz on that flag (loop back edges), branching on the compare's operands
/// `rest` stops before the next jump target, so nothing can land on the branch and skip the compare
fn cmp_branch<E: Emitter>(cx: &mut Ctx<E>, rest: &[Instruction]) -> Result<usize, CompileError> {
    if OPT != OptLevel::Full {
        return Ok(0);
    }
    let (if_set, target, flag) = match rest.get(1) {
        Some(Instruction::Bnz(t, CompareToZero::Unsigned(RegOrConstant::Reg(f)))) => (true, t, f),
        Some(Instruction::Bz(t, CompareToZero::Unsigned(RegOrConstant::Reg(f)))) => (false, t, f),
        _ => return Ok(0),
    };
    let Some(Instruction::Compare {
        cond,
        params: CompareParams { dst, args },
    }) = rest.first()
    else {
        return Ok(0);
    };
    if dst != flag {
        return Ok(0);
    }
    let b = Some((if_set, target));
    match args {
        ConsistentComparison::UnsignedCompare(l, r) => int::compare(cx, cond, dst, l, r, b)?,
        ConsistentComparison::SignedCompare(l, r) => int::compare(cx, cond, dst, l, r, b)?,
        _ => return Ok(0),
    };
    Ok(2)
}

/// branch over a single mov, lowered as a cmov:
///   [mov d, f]       optional
///   bz/bnz c, +2     skips just the next mov
///   mov d, t
/// `block` is the whole block, `at` the index of the current pc in it
/// returns how many instructions were consumed, 0 if the shape doesn't start here
fn select<E: Emitter>(
    cx: &mut Ctx<E>,
    block: &[Instruction],
    at: usize,
) -> Result<usize, CompileError> {
    let rest = &block[at..];
    let mov1 = match rest.first() {
        Some(Instruction::Mov(MovParams::SignedInt(d, f))) => Some((d, f)),
        _ => None,
    };
    let n = mov1.is_some() as usize;
    // the mov executes on the not-taken path
    let (cond, to, c) = match rest.get(n) {
        Some(Instruction::Bz(to, c)) => (CmpCond::Ne, to, c),
        Some(Instruction::Bnz(to, c)) => (CmpCond::Eq, to, c),
        _ => return Ok(0),
    };
    let Some(Instruction::Mov(MovParams::SignedInt(d, t))) = rest.get(n + 1) else {
        return Ok(0);
    };
    let bz = cx.pc + n;
    if !matches!(to, RegOrConstant::Const(p) if *p == bz + 2) {
        return Ok(0);
    }
    if let Some((d1, _)) = mov1 {
        // another path reaching the bz would skip the first mov
        if d1 != d || cx.pc_label(bz).is_some() {
            return Ok(0);
        }
        // c and t must be read before the first mov overwrites d, refuse rather than reorder
        let reads_d = |r: &RegOrConstant<SignedRegT>| matches!(r, RegOrConstant::Reg(r) if r.index == d.index);
        if reads_d(t) || matches!(c, CompareToZero::Signed(c) if reads_d(c)) {
            return Ok(0);
        }
    }
    // any other jump into the guarded mov needs the branch
    let mid = bz + 1;
    let jumped_into = block.iter().any(|ins| match ins {
        Instruction::Jmp(RegOrConstant::Const(p))
        | Instruction::Jal(RegOrConstant::Const(p), _)
        | Instruction::Bz(RegOrConstant::Const(p), _)
        | Instruction::Bnz(RegOrConstant::Const(p), _) => *p == mid,
        _ => false,
    });
    if jumped_into {
        return Ok(0);
    }

    let f = mov1.map(|(_, f)| f);
    // constant condition: leave it to branch_zero, which folds it
    match c {
        CompareToZero::Signed(RegOrConstant::Reg(c)) => int::select(cx, d, f, cond, c, t)?,
        CompareToZero::Unsigned(RegOrConstant::Reg(c)) => int::select(cx, d, f, cond, c, t)?,
        _ => return Ok(0),
    }
    Ok(n + 2)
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
        } => int::compare(cx, cond, dst, lhs, rhs, None),
        Instruction::Compare {
            cond,
            params:
                CompareParams {
                    dst,
                    args: ConsistentComparison::SignedCompare(lhs, rhs),
                },
        } => int::compare(cx, cond, dst, lhs, rhs, None),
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

fn not_lowered<E: Emitter>(cx: &mut Ctx<E>) -> Result<Flow, CompileError> {
    // println!("Unsupported instruction for lowering as of now");
    // loop regions span cold paths too, so only refuse at the entry and interpret it elsewhere
    // rather than blacklisting the whole loop (nothing has been emitted for this pc yet)
    if cx.pc == cx.entry {
        return Err(cx.unsupported("instruction not lowered"));
    }
    cx.exit(BlockExit::Interpret(cx.pc));
    Ok(Flow::End)
}

#[cfg(test)]
mod tests {
    use super::*;
    use umc_compiler::error_display::assemble_prog;

    #[test]
    fn hoistable_credits_derived_regs_and_skips_written() {
        // gemm shape: accesses only through m:10 / m:12, derived from invariant m:1 / m:2
        // m:3 is rewritten in the loop so it can't be pinned
        const PROG: &str = "
            add m:10, m:1, i64:0
            load u64:0, m:10
            add m:12, m:2, i64:0
            load u64:1, m:12
            store m:12, u64:1
            alloc m:3, #8
            store m:3, u64:0
            store m:3, u64:0
            store m:3, u64:0
        ";
        let prog = assemble_prog(PROG).unwrap().instructions;
        let bases = hoistable(&prog, 0..prog.len(), 4);
        assert_eq!(bases, vec![MemKey::Reg(2), MemKey::Reg(1)]);
        assert_eq!(hoistable(&prog, 0..prog.len(), 1), vec![MemKey::Reg(2)]);
    }

    #[test]
    fn loop_weights_follow_nesting() {
        let to = |t| Instruction::Jmp(RegOrConstant::Const(t));
        // 0: outside, 1..=5: outer loop, 2..=4: inner loop with two back edges, 6: forward exit
        let program = [to(1), to(2), to(3), to(2), to(2), to(1), to(7)];
        assert_eq!(loop_weights(&program, 0..7), [1, 8, 64, 64, 64, 8, 1]);
    }
}
