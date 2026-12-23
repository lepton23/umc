mod aarch64;
mod x86_64;

use crate::vm::RegWidth;
use crate::vm::compiler::FrameSlot;
use crate::vm::memory::safe::SafeMemoryManager;

// where the block table lives inside the manager MEM_BASE points at
pub(crate) const TABLE_PTR_OFF: u32 = core::mem::offset_of!(SafeMemoryManager, table_ptr) as u32;
pub(crate) const TABLE_LEN_OFF: u32 = core::mem::offset_of!(SafeMemoryManager, table_len) as u32;
// emitters index the table with block << 4 and read len at +8
const _: () = assert!(size_of::<crate::vm::memory::safe::BlockEntry>() == 16);
// inline loads must agree with Serializable's from_le_bytes
const _: () = assert!(cfg!(target_endian = "little"));

// Home registers will be used to cache values between blocks to avoid unnecessary loads
pub const HOMES: [Tmp; 5] = [Tmp::H0, Tmp::H1, Tmp::H2, Tmp::H3, Tmp::H4];
pub const FHOMES: [FTmp; 5] = [FTmp::H0, FTmp::H1, FTmp::H2, FTmp::H3, FTmp::H4];
// pin registers hold one slot each for a whole loop region, separate from homes so views / cache keep theirs
// only ever touched by mov_rr / fmov_rr and slot loads / stores, so backends need no other encodings
pub const PINS: [Tmp; 3] = [Tmp::P0, Tmp::P1, Tmp::P2];
pub const FPINS: [FTmp; 8] = [
    FTmp::P0,
    FTmp::P1,
    FTmp::P2,
    FTmp::P3,
    FTmp::P4,
    FTmp::P5,
    FTmp::P6,
    FTmp::P7,
];

#[cfg(target_arch = "aarch64")]
pub type NativeEmitter = aarch64::ArmEmitter;

#[cfg(target_arch = "x86_64")]
pub type NativeEmitter = x86_64::X86Emitter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tmp {
    T0,
    T1,
    T2,
    H0,
    H1,
    H2,
    H3,
    H4,
    P0,
    P1,
    P2,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FTmp {
    F0,
    F1,
    F2,
    H0,
    H1,
    H2,
    H3,
    H4,
    P0,
    P1,
    P2,
    P3,
    P4,
    P5,
    P6,
    P7,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpWidth {
    W32,
    W64,
}
impl OpWidth {
    pub fn bytes(self) -> u8 {
        match self {
            OpWidth::W32 => 4,
            OpWidth::W64 => 8,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Src {
    Tmp(Tmp),
    Imm(u64),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AluOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    And,
    Or,
    Xor,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FAluOp {
    Add,
    Sub,
    Mul,
    Div,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Mov,
    Not,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpCond {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}
impl CmpCond {
    pub fn negate(self) -> Self {
        match self {
            CmpCond::Eq => CmpCond::Ne,
            CmpCond::Ne => CmpCond::Eq,
            CmpCond::Lt => CmpCond::Ge,
            CmpCond::Ge => CmpCond::Lt,
            CmpCond::Le => CmpCond::Gt,
            CmpCond::Gt => CmpCond::Le,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signedness {
    Unsigned,
    Signed,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Label(pub u32);

#[derive(Debug, PartialEq)]
pub enum EmitError {
    Unencodable { what: &'static str, value: u64 },
    UnboundLabel(Label),
    RebindLabel(Label),
    Asm(String), // for Iced errors that don't map easily
}

// argument to host call
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arg {
    Tmp(Tmp),
    Imm(u64),
    Frame, // frame base
    Mem,   // memory manager passed to block
}

pub fn home_from_idx(idx: usize) -> Tmp {
    match idx {
        0 => Tmp::H0,
        1 => Tmp::H1,
        2 => Tmp::H2,
        3 => Tmp::H3,
        4 => Tmp::H4,
        _ => panic!("Only 5 home/cache registers are supported"),
    }
}
pub fn fhome_from_idx(idx: usize) -> FTmp {
    match idx {
        0 => FTmp::H0,
        1 => FTmp::H1,
        2 => FTmp::H2,
        3 => FTmp::H3,
        4 => FTmp::H4,
        _ => panic!("Only 5 float home/cache registers are supported"),
    }
}

/// block structure, ABI, host calls
pub trait CoreEmitter: Sized {
    const ARCH: &'static str;
    fn new() -> Self;

    fn new_label(&mut self) -> Label;
    fn bind(&mut self, l: Label);

    /// ABI aware methods
    // rather than having a prologue which is called each time a block is called,
    // each blocks entry address will be its page base and use trampoline function
    fn trampoline(&mut self);
    fn ret_exit(&mut self, exit_id: u64);
    fn exit_slot(&mut self, slot: FrameSlot);
    fn exit_stub(&mut self);

    // call extern "C" fn at f, integer retrun lands in T0
    fn call_host(&mut self, f: usize, args: &[Arg]);

    fn jump(&mut self, target: Label);

    // jump to static page address of compiled block
    fn dispatch_static(&mut self, pc: u64, slot_addr: u64);
    // jump to address stored in slot
    fn dispatch_slot(&mut self, slot: FrameSlot, table_base: u64, len: u64);
    // jump to address for pc in T0, or return T0 when it is out of table (Interpret bit / past end)
    fn dispatch_t0(&mut self, table_base: u64, len: u64);

    fn finish(self) -> Result<Vec<u8>, EmitError>;
}

/// integer slots, alu, cmps on Tmp
pub trait IntEmitter {
    fn load_slot(&mut self, dst: Tmp, slot: FrameSlot, w: OpWidth);
    fn store_slot(&mut self, slot: FrameSlot, src: Tmp, w: OpWidth);

    fn mov_imm(&mut self, dst: Tmp, imm: u64, w: OpWidth);
    fn mov_rr(&mut self, dst: Tmp, src: Tmp, w: OpWidth);
    fn alu_rr(&mut self, op: AluOp, dst: Tmp, src: Tmp, w: OpWidth, sign: Signedness);
    fn neg(&mut self, dst: Tmp, w: OpWidth);

    fn alu(&mut self, op: AluOp, dst: Tmp, lhs: Tmp, rhs: Src, w: OpWidth, sign: Signedness);
    fn unop(&mut self, op: UnOp, dst: Tmp, src: Src, w: OpWidth);

    fn lshift(&mut self, dst: Tmp, size: Src, w: OpWidth);
    fn l_rshift(&mut self, dst: Tmp, size: Src, w: OpWidth);
    fn a_rshift(&mut self, dst: Tmp, size: Src, w: OpWidth);

    /// UMC wrap at declared width - noop when bits already natural for withd
    fn truncate_unsigned(&mut self, dst: Tmp, bits: RegWidth, w: OpWidth);
    fn sign_extend(&mut self, dst: Tmp, bits: RegWidth, w: OpWidth);

    fn set_cmp(&mut self, dst: Tmp, cond: CmpCond, lhs: Tmp, rhs: Src, w: OpWidth, s: Signedness);
    /// dst = src if lhs cond rhs holds, else dst is left alone (moves all 64 bits)
    #[allow(clippy::too_many_arguments)]
    fn cmov(
        &mut self,
        dst: Tmp,
        src: Tmp,
        cond: CmpCond,
        lhs: Tmp,
        rhs: Src,
        w: OpWidth,
        s: Signedness,
    );
    fn branch_cmp(
        &mut self,
        cond: CmpCond,
        lhs: Tmp,
        rhs: Src,
        w: OpWidth,
        s: Signedness,
        target: Label,
    );

    /// ptr = data ptr, len = byte len of block, jumps to fail on bad or NULL block
    /// a freed block has len 0 so its accesses fail the bounds check instead
    fn mem_view(&mut self, block: Tmp, ptr: Tmp, len: Tmp, fail: Label);
    /// dst = bytes at ptr + offset, zero or sign extended to 64
    /// jumps to fail unless offset + bytes <= len
    fn load_mem(
        &mut self,
        dst: Tmp,
        ptr: Tmp,
        len: Tmp,
        offset: Tmp,
        bytes: u8,
        s: Signedness,
        fail: Label,
    );
    /// low bytes of src to ptr + offset, same checks as load_mem
    fn store_mem(&mut self, ptr: Tmp, len: Tmp, offset: Tmp, src: Tmp, bytes: u8, fail: Label);
}

pub trait FloatEmitter {
    fn fload_slot(&mut self, dst: FTmp, slot: FrameSlot, w: OpWidth);
    fn fstore_slot(&mut self, slot: FrameSlot, src: FTmp, w: OpWidth);

    /// load_mem / store_mem for a float of width w, same checks
    fn fload_mem(
        &mut self,
        dst: FTmp,
        ptr: Tmp,
        len: Tmp,
        offset: Tmp,
        w: OpWidth,
        fail: Label,
    );
    fn fstore_mem(
        &mut self,
        ptr: Tmp,
        len: Tmp,
        offset: Tmp,
        src: FTmp,
        w: OpWidth,
        fail: Label,
    );

    // raw IEEE bits, f32 in low 32
    fn fmov_imm(&mut self, dst: FTmp, bits: u64, w: OpWidth);
    fn fmov_rr(&mut self, dst: FTmp, src: FTmp, w: OpWidth);

    // dst = sqrt(dst)
    fn fsqrt(&mut self, dst: FTmp, w: OpWidth);

    // dst = dst op rhs
    fn falu(&mut self, op: FAluOp, dst: FTmp, rhs: FTmp, w: OpWidth);
    fn fset_cmp(&mut self, dst: Tmp, cond: CmpCond, lhs: FTmp, rhs: FTmp, w: OpWidth);

    // dst (width w) = src (the other width), rounding to nearest
    fn fcvt(&mut self, dst: FTmp, src: FTmp, w: OpWidth);
    // dst (width w) = signed int src read at src_w
    fn cvt_from_int(&mut self, dst: FTmp, src: Tmp, src_w: OpWidth, w: OpWidth);
}

/// everything lowering needs from backend
pub trait Emitter: CoreEmitter + IntEmitter + FloatEmitter {}
impl<T: CoreEmitter + IntEmitter + FloatEmitter> Emitter for T {}
