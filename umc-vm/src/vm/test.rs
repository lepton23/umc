//! End to end tests for the UMC VM
use std::io::Cursor;

use umc_compiler::error_display::assemble_prog;
use umc_model::binary::{decode, encode};

use crate::vm::types::uint::ArbitraryUnsignedInt;

use super::*;

fn compile_and_run(s: &str) -> VirtualMachine {
    let prog = assemble_prog(s).unwrap();
    let mut vm = VirtualMachine::create(prog, VMOptions::vm_debug()).unwrap();
    vm.execute();
    vm
}

#[test]
fn test_add() {
    const PROG: &str = "
        mov u32:0, #100
        dbg u32:0
        add u32:0, u32:0, #10
        dbg u32:0
    ";
    let vm = compile_and_run(PROG);
    let v: u32 = vm.inspect_uint(0, u32::BITS);
    assert_eq!(v, 110);
}

#[test]
fn expand_not() {
    const PROG: &str = "
        not u64:0, #1
        dbg u64:0

        mov u32:0, #1
        not u64:1, u32:0
        dbg u64:0
    ";
    let vm = compile_and_run(PROG);
    let v: u64 = vm.inspect_uint(0, u64::BITS);
    assert_eq!(v, u64::MAX - 1);
}

#[test]
fn non_native_int() {
    const PROG: &str = "
        mov u5:1, #2
        add u5:1, u5:1, #3
        dbg u5:1
    ";
    let vm = compile_and_run(PROG);
    let v: u32 = vm.inspect_uint(1, 5);
    assert_eq!(v, 5);
}

#[test]
fn signed_sub() {
    const PROG: &str = "
        sub i32:0, #0, #5
        dbg i32:0

        sub i32:1, #100, i32:0
        dbg i32:1
    ";
    let vm = compile_and_run(PROG);
    let i32_0: i32 = vm.inspect_int(0, i32::BITS);
    assert_eq!(i32_0, -5);
    let i32_1: i32 = vm.inspect_int(1, i32::BITS);
    assert_eq!(i32_1, 105);
}

#[test]
fn overflow_uint() {
    const PROG: &str = "
        not u32:0, #0
        add u32:0, u32:0, #1
        dbg u32:0

        not u64:0, #0
        add u64:0, u64:0, #4
        dbg u64:0

        add u3:0, #5, #5
        dbg u3:0

        add u5:0, 0b11101, 0b00010
        dbg u5:0
    ";
    let vm = compile_and_run(PROG);
    let u64_0: u64 = vm.inspect_uint(0, u64::BITS);
    assert_eq!(u64_0, 3);
    let u3_0: u32 = vm.inspect_uint(0, 3);
    assert_eq!(u3_0, (5 + 5) & 0b111);
    let u5_0: u32 = vm.inspect_uint(0, 5);
    assert_eq!(u5_0, u32::pow(2, 5) - 1);
}

#[test]
fn test_jmp() {
    const PROG: &str = "
        mov u32:0, #100
        jmp .END
        mov u32:0, #3 ; should be skipped

        .END:
            dbg u32:0
    ";
    let vm = compile_and_run(PROG);
    let u32_0: u32 = vm.inspect_uint(0, u32::BITS);
    assert_eq!(u32_0, 100);
}

#[test]
fn test_indirect_jmp() {
    const PROG: &str = "
        mov u32:0, #100
        mov n:0, .END
        jmp n:0
        mov u32:0, #3 ; should be skipped

        .END:
        	dbg u32:0
    ";
    let vm = compile_and_run(PROG);
    let u32_0: u32 = vm.inspect_uint(0, u32::BITS);
    assert_eq!(u32_0, 100);
}

#[test]
fn test_huge_int() {
    const PROG: &str = "
        not u64:0, #0
        add u65:0, u64:0, u64:0
        dbg u65:0
    ";
    let vm = compile_and_run(PROG);
    let v: ArbitraryUnsignedInt = vm.inspect_uint(0, 65);
    let s = format!("{}", v);
    assert_eq!(s, format!("0x1{:X}", u64::MAX - 1))
}

#[test]
fn widening_add() {
    const PROG: &str = "
        mov u32:0, #10
        mov u64:0, #1
        add u64:1, u64:0, u32:0
        dbg u64:1
    ";
    let vm = compile_and_run(PROG);
    let v: u64 = vm.inspect_uint(1, u64::BITS);
    assert_eq!(v, 11);
}

#[test]
fn compare_uints() {
    const PROG: &str = "
        mov u32:0, #5
        mov u32:1, #0

        sgt u32:3, u32:0, u32:1
        dbg u32:3

        sle u1:0, u32:5, u32:5
        dbg u1:0

        slt u1:1, #10, u32:0
        dbg u1:1
    ";
    let vm = compile_and_run(PROG);
    let u32_3: u32 = vm.inspect_uint(3, u32::BITS);
    assert_eq!(u32_3, 1);

    let u1_0: u32 = vm.inspect_uint(0, 1);
    assert_eq!(u1_0, 1);

    let u1_1: u32 = vm.inspect_uint(1, 1);
    assert_eq!(u1_1, 0)
}

#[test]
fn add_floats() {
    const PROG: &str = "
        mov f64:0, #0.5
        dbg f64:0
        mov f64:1, #1.5
        dbg f64:1

        add f64:2, f64:0, f64:1
        dbg f64:2
    ";
    let vm = compile_and_run(PROG);
    let f64_2: f64 = vm.inspect_float(2, 64);
    assert_eq!(2.0f64, f64_2);
}

#[test]
fn unsigned_vector() {
    const PROG: &str = "
        ; abuse the default value for now
        add u32x6:0, u32x6:0, #10
        ; Double
        add u32x6:0, u32x6:0, u32x6:0
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(
        vec![20u32; 6],
        vm.inspect_uint_vec(0, u32::BITS, 6).unwrap()
    );
}

#[test]
fn basic_load_store_u32() {
    const PROG: &str = "
        alloc m:0, #4
        mov u32:5, #121
        store m:0, u32:5
        load u32:0, m:0
        free m:0

        dbg u32:0
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(121u32, vm.inspect_uint(0, u32::BITS));
}

#[test]
fn nat_numbers_array() {
    const PROG: &str = "
        mul u64:0, #4, #10
        alloc m:0, u64:0
        mov m:1, m:0

        ; Counter
        mov u32:0, #0
.FILL_LOOP:
        dbg m:1
        store m:1, u32:0
        add m:1, m:1, #4
        add u32:0, u32:0, #1
        dbg u32:0
        sge u1:0, u32:0, #10
        bz .FILL_LOOP, u1:0

        ; Get index 5
        mul i32:0, #5, #4
        add m:1, m:0, i32:0
        dbg m:1
        load u32:2, m:1

        dbg u32:2

        free m:0
    ";

    let vm = compile_and_run(PROG);
    assert_eq!(5u32, vm.inspect_uint(2, u32::BITS));
}

#[test]
fn fib_encode_and_decode() {
    // 1, 1, 2, 3, 5, 8, 13
    const PROG: &str = "
.FIB:
  mov u64:0, #7
  bz .END, u64:0

  mov u64:1, #0 ; int cur = 0
  mov u64:2, #1 ; int next = 1
  mov u64:3, #0 ; int i = 0

.LOOP: ; u64:3 next
  mov u64:4, u64:2        ; int next2 = next
  add u64:4, u64:4, u64:1 ; next2 += cur
  mov u64:1, u64:2        ; cur = next
  mov u64:2, u64:4        ; next = next2
  add u64:3, u64:3, #1

  dbg u64:3
  dbg u64:0

  xor u64:8, u64:3, u64:0 ; Compare :3 and :0
  bnz .LOOP, u64:8
.END:
  dbg u64:1
";
    const FIB_7: u64 = 13;
    let prog = assemble_prog(PROG).expect("Failed to assemble program");

    let mut vm = VirtualMachine::create(prog.clone(), VMOptions::vm_debug()).unwrap();

    vm.execute();
    let u64_1 = vm.inspect_uint(1, u64::BITS);
    assert_eq!(FIB_7, u64_1, "7th fibonacci number");

    let mut buffer = vec![];
    encode(&prog, &mut buffer).expect("Failed to encode fibonacci program");

    let mut cursor = Cursor::new(buffer);
    let decoded_prog = decode(&mut cursor).expect("Failed to decode program");

    assert_eq!(
        prog.instructions, decoded_prog.instructions,
        "Decoded fibonacci did not match encoded program\n{}\n-----\n{}",
        prog, decoded_prog
    );

    let mut vm = VirtualMachine::create(decoded_prog, VMOptions::vm_debug()).unwrap();
    vm.execute();
    let u64_1 = vm.inspect_uint(1, u64::BITS);
    assert_eq!(FIB_7, u64_1);
}

#[test]
fn hot_div_mod_loop() {
    // runs past the jit threshold so the loop body is compiled
    const PROG: &str = "
        mov u64:0, #50
        mov u64:1, #0
        mov u64:2, #0
        mov u64:5, #7
    .LOOP:
        sge u64:6, u64:0, u64:5 ; leaves a value in rdx before the div
        div u64:3, u64:0, #3
        add u64:1, u64:1, u64:3
        mod u64:4, u64:0, u64:5
        add u64:2, u64:2, u64:4
        sub u64:0, u64:0, #1
        bnz .LOOP, u64:0
    ";
    let vm = compile_and_run(PROG);
    let div_sum: u64 = (1..=50u64).map(|i| i / 3).sum();
    let mod_sum: u64 = (1..=50u64).map(|i| i % 7).sum();
    assert_eq!(vm.inspect_uint::<u64>(1, u64::BITS), div_sum);
    assert_eq!(vm.inspect_uint::<u64>(2, u64::BITS), mod_sum);
}

#[test]
fn hot_nested_loop_mid_block_target() {
    // inner bnz lands mid-block, so lowering must bind a label there and drop the home cache
    const PROG: &str = "
        mov u64:0, #50
        mov u64:1, #0
        mov u64:2, #0
    .LOOP:
        sub u64:0, u64:0, #1
    .MID:
        add u64:1, u64:1, u64:0
        add u64:2, u64:2, #1
        slt u1:0, u64:2, #3
        bnz .MID, u1:0
        mov u64:2, #0
        bnz .LOOP, u64:0
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(vm.inspect_uint::<u64>(1, u64::BITS), 3 * (0..50u64).sum::<u64>());
}

#[test]
fn hot_mem_mov_loop() {
    // compiled `mov m, m` must copy block and offset, a decoy block 0 catches a dropped block id
    const PROG: &str = "
        alloc m:1, #8
        alloc m:2, #400
        mov u64:0, #0
    .LOOP:
        mov m:3, m:2
        mul u64:1, u64:0, #8
        add m:4, m:3, u64:1
        store m:4, u64:0
        add u64:0, u64:0, #1
        slt u1:0, u64:0, #50
        bnz .LOOP, u1:0
        add m:4, m:2, #392
        load u64:2, m:4
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(vm.inspect_uint::<u64>(2, u64::BITS), 49);
}

#[test]
fn hot_pinned_mem_offset_survives_host_calls() {
    // m:4's offset is a loop pin, written by register moves only; alloc mid-loop flushes and reloads it
    const PROG: &str = "
        alloc m:2, #400
        mov m:4, m:2
        mov u64:0, #0
    .LOOP:
        store m:4, u64:0
        alloc m:5, #8
        add m:4, m:4, #8
        add u64:0, u64:0, #1
        slt u1:0, u64:0, #50
        bnz .LOOP, u1:0
        add m:6, m:2, #392
        load u64:2, m:6
        add m:7, m:2, #400
        seq u64:3, m:4, m:7
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(vm.inspect_uint::<u64>(2, u64::BITS), 49);
    assert_eq!(vm.inspect_uint::<u64>(3, u64::BITS), 1);
}

#[test]
fn hot_in_place_ops_on_pinned_counters() {
    // dst = dst op rhs on pinned counters is computed in the pin: sub / mul / xor at both widths,
    // rhs = dst itself, and a u8 that wraps so it must take the T0 path
    const PROG: &str = "
        mov i64:0, #100
        mov i32:1, #-7
        mov u64:2, #1
        mov u8:3, #250
    .LOOP:
        sub i64:0, i64:0, #1
        mul i32:1, i32:1, #-1
        xor u64:2, u64:2, u64:2
        add u64:2, u64:2, #3
        add u8:3, u8:3, #1
        bnz .LOOP, i64:0
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(vm.inspect_int::<i64>(0, 64), 0);
    assert_eq!(vm.inspect_int::<i32>(1, 32), -7); // 100 sign flips
    assert_eq!(vm.inspect_uint::<u64>(2, u64::BITS), 3);
    assert_eq!(vm.inspect_uint::<u8>(3, 8), (250u32 + 100) as u8);
}

#[test]
fn hot_pinned_loop_writes_back_at_exits() {
    // counters and the float sum sit in loop pins: alloc is a host call mid-loop (flush then reload),
    // the bz breaks out mid-loop through the flush stub, so dirty pins must reach RegState both ways
    const PROG: &str = "
        mov u64:0, #0
        mov u64:1, #0
        mov f64:0, #0.0
    .LOOP:
        alloc m:3, #8
        add f64:0, f64:0, #1.5
        add u64:1, u64:1, u64:0
        add u64:0, u64:0, #1
        sub u64:2, u64:0, #150
        bz .OUT, u64:2
        jmp .LOOP
    .OUT:
        mov u64:3, u64:1
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(vm.inspect_uint::<u64>(0, u64::BITS), 150);
    assert_eq!(vm.inspect_uint::<u64>(3, u64::BITS), (0..150u64).sum());
    assert_eq!(vm.inspect_float::<f64>(0, 64), 225.0);
}

#[test]
fn hot_fused_compare_overwriting_its_operand() {
    // the flag goes in the register being compared, the branch must still see the old value
    const PROG: &str = "
        mov u64:0, #100
        mov u64:2, #0
    .LOOP:
        sub u64:0, u64:0, #1
        add u64:2, u64:2, #1
        mov u64:1, u64:0
        sgt u64:1, u64:1, #5
        bnz .LOOP, u64:1
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(vm.inspect_uint::<u64>(0, u64::BITS), 5);
    assert_eq!(vm.inspect_uint::<u64>(1, u64::BITS), 0);
    assert_eq!(vm.inspect_uint::<u64>(2, u64::BITS), 95);
}

#[test]
fn hot_pinned_dst_aliases_rhs() {
    // dst = lhs op dst: moving lhs into dst's pin first would lose rhs
    const PROG: &str = "
        mov i64:0, #50
        mov i64:1, #7
        mov f64:0, #3.0
        mov f64:1, #1.0
    .LOOP:
        sub i64:1, i64:0, i64:1
        sub f64:1, f64:0, f64:1
        div f64:1, f64:0, f64:1
        sub i64:0, i64:0, #1
        bnz .LOOP, i64:0
    ";
    let (mut i, mut x, mut f) = (50i64, 7i64, 1.0f64);
    while i != 0 {
        x = i - x;
        f = 3.0 / (3.0 - f);
        i -= 1;
    }
    let vm = compile_and_run(PROG);
    assert_eq!(vm.inspect_int::<i64>(1, 64), x);
    assert_eq!(vm.inspect_float::<f64>(1, 64), f);
}

#[test]
fn hot_pinned_i32_offset_is_sign_extended() {
    // a W32 pin only has its low half defined, so a negative mem offset must be widened, not used as is
    const PROG: &str = "
        alloc m:0, #400
        add m:1, m:0, #396
        mov i32:0, #0
    .LOOP:
        add m:2, m:1, i32:0
        store m:2, i32:0
        sub i32:0, i32:0, #4
        sgt u1:0, i32:0, #-400
        bnz .LOOP, u1:0
        load i32:1, m:0
        add m:3, m:0, #200
        load i32:2, m:3
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(vm.inspect_int::<i32>(1, 32), -396);
    assert_eq!(vm.inspect_int::<i32>(2, 32), -196);
}

#[test]
fn hot_float_load_store_see_latest_value() {
    // same float register written by arithmetic between stores, and by loads between arithmetic, in one block
    const PROG: &str = "
        alloc m:0, #32
        add m:1, m:0, #8
        mov u64:0, #50
    .LOOP:
        mov f64:0, #1.5
        store m:0, f64:0
        add f64:0, f64:0, #1.0
        store m:1, f64:0
        load f64:1, m:0
        add f64:2, f64:1, #0.0
        load f64:1, m:1
        add f64:3, f64:1, #0.0
        sub u64:0, u64:0, #1
        bnz .LOOP, u64:0
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(vm.inspect_float::<f64>(2, 64), 1.5);
    assert_eq!(vm.inspect_float::<f64>(3, 64), 2.5);
}

#[test]
fn hot_float_memory_both_widths() {
    // pinned f64 / f32 loaded from, updated and stored back to memory every iteration
    const PROG: &str = "
        alloc m:0, #800
        alloc m:1, #400
        mov u64:0, #0
        mov f64:0, #0.5
        mov f32:0, #0.25
    .LOOP:
        mul u64:1, u64:0, #8
        add m:2, m:0, u64:1
        mul u64:2, u64:0, #4
        add m:3, m:1, u64:2
        store m:2, f64:0
        store m:3, f32:0
        load f64:1, m:2
        load f32:1, m:3
        add f64:0, f64:1, #1.0
        add f32:0, f32:1, #2.0
        add u64:0, u64:0, #1
        slt u1:0, u64:0, #100
        bnz .LOOP, u1:0
        add m:4, m:0, #792
        load f64:2, m:4
        add m:5, m:1, #396
        load f32:2, m:5
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(vm.inspect_float::<f64>(0, 64), 100.5);
    assert_eq!(vm.inspect_float::<f32>(0, 32), 200.25);
    assert_eq!(vm.inspect_float::<f64>(2, 64), 99.5);
    assert_eq!(vm.inspect_float::<f32>(2, 32), 198.25);
}

#[test]
fn hot_host_result_changed_by_float_op() {
    // mod's result comes back as int bits, the add writes it as a float, the next mod reads int bits again
    const PROG: &str = "
        mov u64:0, #50
    .LOOP:
        mov f64:0, #7.0
        mod f64:0, f64:0, #5.0
        add f64:0, f64:0, #2.0
        mod f64:1, f64:0, #3.0
        sub u64:0, u64:0, #1
        bnz .LOOP, u64:0
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(vm.inspect_float::<f64>(1, 64), 1.0);
}

#[test]
fn hot_mem_self_mov_keeps_view() {
    // m:1 is loaded, so nothing else shares its view; repeated movs step through every cache register
    // block number over 8: used as a length by mistake it must pass the bounds check, not bail to the interpreter
    const PROG: &str = "
        mov u64:3, #20
    .FILL:
        alloc m:0, #8
        sub u64:3, u64:3, #1
        bnz .FILL, u64:3
        alloc m:9, #64
        store m:9, m:0
        mov u64:0, #50
        mov u64:1, #0
    .LOOP:
        load m:1, m:9
        store m:1, u64:0
        mov m:1, m:1
        mov m:1, m:1
        mov m:1, m:1
        load u64:2, m:1
        add u64:1, u64:1, u64:2
        sub u64:0, u64:0, #1
        bnz .LOOP, u64:0
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(vm.inspect_uint::<u64>(1, u64::BITS), (1..=50u64).sum());
}

#[cfg(feature = "jit")]
#[test]
fn jit_only_compiles_block_leaders() {
    const PROG: &str = "
        mov u64:0, #50
        mov u64:1, #0
    .LOOP:
        add u64:1, u64:1, u64:0
        sub u64:0, u64:0, #1
        bnz .LOOP, u64:0
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(vm.inspect_uint::<u64>(1, u64::BITS), (1..=50u64).sum());
    let compiled: Vec<usize> = (0..vm.jit.states.len())
        .filter(|&pc| matches!(vm.jit.states[pc], compiler::engine::PcState::Compiled(_)))
        .collect();
    // only the loop header, never the mid-block pcs 3 and 4
    assert_eq!(compiled, vec![2]);
}

#[cfg(feature = "jit")]
#[test]
fn jit_compiles_whole_loop_region() {
    // forward bz over a 2 instruction if arm (1 would be a cmov candidate) and an inner loop used to end the block, the outer back edge pulls them in
    const PROG: &str = "
        mov u64:0, #200
        mov u64:1, #0
    .OUTER:
        and u64:3, u64:0, #1
        bz .EVEN, u64:3
        add u64:1, u64:1, #100
        add u64:1, u64:1, #1
    .EVEN:
        mov u64:2, #3
    .INNER:
        add u64:1, u64:1, u64:0
        sub u64:2, u64:2, #1
        bnz .INNER, u64:2
        sub u64:0, u64:0, #1
        bnz .OUTER, u64:0
    ";
    let vm = compile_and_run(PROG);
    assert_eq!(vm.inspect_uint::<u64>(1, u64::BITS), 100 * 101 + 3 * (1..=200u64).sum::<u64>());
    let compiled: Vec<usize> = (0..vm.jit.states.len())
        .filter(|&pc| matches!(vm.jit.states[pc], compiler::engine::PcState::Compiled(_)))
        .collect();
    // the if arm (4) and the code after the inner loop (10) stay inside the header's region
    assert!(compiled.contains(&2), "{compiled:?}");
    assert!(!compiled.contains(&4) && !compiled.contains(&10), "{compiled:?}");
}

#[cfg(feature = "jit")]
#[test]
fn jit_counts_only_hot_edges() {
    // threshold 0 would compile every leader if all counted; forward-only blocks must stay cold
    const PROG: &str = "
        mov u64:0, #50
        jmp .LOOP
    .LOOP:
        sub u64:0, u64:0, #1
        bnz .LOOP, u64:0
        jmp .END
    .END:
        mov u64:1, #7
    ";
    let prog = assemble_prog(PROG).unwrap();
    let opts = VMOptions {
        jit_threshold: 0,
        ..VMOptions::vm_debug()
    };
    let mut vm = VirtualMachine::create(prog, opts).unwrap();
    vm.execute();
    assert_eq!(vm.inspect_uint::<u64>(1, u64::BITS), 7);
    let compiled: Vec<usize> = (0..vm.jit.states.len())
        .filter(|&pc| matches!(vm.jit.states[pc], compiler::engine::PcState::Compiled(_)))
        .collect();
    // loop header is hot via bnz; pc 0 is only ever reached at program start
    assert!(compiled.contains(&2), "{compiled:?} {:?}", vm.jit.jit.blacklisted_pcs.iter().enumerate().filter(|(_, b)| b.is_some()).collect::<Vec<_>>());
    assert!(!compiled.contains(&0));
}

#[test]
#[should_panic(expected = "divide by zero")]
fn hot_div_by_zero_panics_like_interpreter() {
    // divisor reaches zero after the loop body has been compiled
    const PROG: &str = "
        mov u64:0, #25
    .LOOP:
        sub u64:0, u64:0, #1
        div u64:1, #100, u64:0
        bnz .LOOP, u64:0
    ";
    compile_and_run(PROG);
}

#[test]
fn jump_and_link() {
    const PROG: &str = "
        mov u32:1, #300
        jal .FUNC, n:0 ; If this doesn't return, the add won't run
        add u32:1, u32:1, #50
        jmp .END

        .FUNC:
            sub u32:1, u32:1, #100
            jmp n:0
        .END:
            dbg u32:1
    ";

    let vm = compile_and_run(PROG);
    let v: u32 = vm.inspect_uint(1, u32::BITS);

    assert_eq!(250, v);
}

#[test]
fn cast_integers() {
    const PROG: &str = "
        mov i32:0, #100
        cast u32:0, i32:0

        mov i32:1, #-1
        cast u32:1, i32:1

        cast i32:3, 0xFFFFFFFF
    ";
    let vm = compile_and_run(PROG);
    let u32_0: u32 = vm.inspect_uint(0, u32::BITS);
    let u32_1: u32 = vm.inspect_uint(1, u32::BITS);
    let i32_3: i32 = vm.inspect_int(3, i32::BITS);

    assert_eq!(u32_0, 100);
    assert_eq!(u32_1, u32::MAX);
    assert_eq!(i32_3, -1);
}

#[test]
fn pre_init_addresses() {
    const PROG: &str = "
        &CONST_A: [0x01]
        &CONST_B: [0x12]

        load u8:0, &CONST_A
        load u8:1, &CONST_B

        dbg u8:0
        dbg u8:1

        seq u1:0, &CONST_A, &CONST_B
        dbg u1:0
    ";
    let vm = compile_and_run(PROG);
    let u8_0: u32 = vm.inspect_uint(0, u8::BITS);
    let u8_1: u32 = vm.inspect_uint(1, u8::BITS);
    let u1_0: u32 = vm.inspect_uint(0, 1);

    assert_eq!(0x01, u8_0);
    assert_eq!(0x12, u8_1);
    assert_eq!(false as u32, u1_0);
}

#[test]
fn test_compare_uint_constant() {
    const PROG: &str = "
        mov u32:0, 0x1
        slt u1:0, u32:0, 0x800000000
        dbg u1:0
    ";
    let vm = compile_and_run(PROG);
    let u1_0: u32 = vm.inspect_uint(0, 1);
    assert_eq!(true as u32, u1_0);
}

#[test]
fn test_store_iaddress() {
    const PROG: &str = "
        ; Find out how much room an instruction address takes up
        nsize u32:0
        dbg u32:0
        ; Allocate that amount of memory
        alloc m:0, u32:0

        ; Store a label
        mov n:1, .DUMMY_LABEL_1
        mov n:2, .DUMMY_LABEL_2

        .DUMMY_LABEL_1:
            nop
        .DUMMY_LABEL_2:
            nop

        ; Store then load it back from memory
        store m:0, n:2
        load n:3, m:0
        dbg n:3

        ; Should be true
        seq u1:0, n:3, .DUMMY_LABEL_2
        ; Should be false
        seq u1:1, n:3, .DUMMY_LABEL_1

        dbg u1:0
        dbg u1:1
    ";

    let vm = compile_and_run(PROG);
    let u1_0: bool = vm.inspect_bool(0);
    let u1_1: bool = vm.inspect_bool(1);

    assert_eq!(u1_0, true, ".DUMMY_LABEL_2 == .DUMMY_LABEL_2 (u1:0)");
    assert_eq!(u1_1, false, ".DUMMY_LABEL_2 != .DUMMY_LABEL_1 (u1:1)");
}

#[test]
fn test_store_mem_addr() {
    const PROG: &str = "
        msize u32:0
        alloc m:0, u32:0
        alloc m:1, #4
        ; Store the memory address m:1 at m:0
        store m:0, m:1

        ; m:0 and m:1 should be different
        seq u1:0, m:0, m:1
        ; But the value at m:0 should be m:1
        load m:2, m:0
        seq u1:1, m:1, m:2

        dbg m:0
        dbg m:1
        dbg m:2

        dbg u1:0
        dbg u1:1
    ";

    let vm = compile_and_run(PROG);
    let u1_0 = vm.inspect_bool(0);
    let u1_1 = vm.inspect_bool(1);

    assert_eq!(u1_0, false, "m:0 != m:1");
    assert_eq!(u1_1, true, "m:1 == m:2");
}

#[test]
fn u1_bin_op_reads_p1_twice() {
    const PROG: &str = "
        mov u1:1, #1
        mov u1:2, #0

        and u1:0, u1:1, u1:2

        dbg u1:0
    ";

    let vm = compile_and_run(PROG);
    let u1_0 = vm.inspect_bool(0);

    assert_eq!(u1_0, false, "1 AND 0 == 0");
}

#[test]
fn arbitrary_width_cmp_reads_p1_twice() {
    const PROG: &str = "
        mov u65:1, #3
        mov u65:2, #1

        sgt u1:0, u65:1, u65:2

        dbg u1:0
    ";

    let vm = compile_and_run(PROG);
    let u1_0 = vm.inspect_bool(0);

    assert_eq!(u1_0, true, "3 > 1");
}
