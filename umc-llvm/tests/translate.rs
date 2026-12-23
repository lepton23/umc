#![cfg(target_os = "linux")]
//! End to end: LLVM IR -> UMC assembly text -> assembler -> VM

use umc_compiler::error_display::assemble_prog;
use umc_vm::vm::{VMOptions, VirtualMachine};

/// Translate a .ll fixture, re-assemble the printed text (checks it is valid syntax), run it
fn run_fixture(name: &str) -> VirtualMachine {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    let module = llvm_ir::Module::from_ir_path(&path).unwrap();
    let asm = umc_llvm::llvm::translate(&module).to_string();
    println!("{asm}");
    let prog = assemble_prog(&asm).expect("translator emitted invalid assembly");
    let mut vm = VirtualMachine::create(prog, VMOptions::vm_debug()).unwrap();
    vm.execute();
    vm
}

#[test]
fn sum_squares() {
    let vm = run_fixture("sum_squares.ll");
    // main's return value lands in i32:0
    let r: i32 = vm.inspect_int(0, 32);
    assert_eq!(r, 30);
}

#[test]
fn allocas() {
    let path = format!("{}/tests/fixtures/allocas.ll", env!("CARGO_MANIFEST_DIR"));
    let asm = umc_llvm::llvm::translate(&llvm_ir::Module::from_ir_path(&path).unwrap()).to_string();
    // only %buf (escapes via GEP) needs memory; %i and %acc live in registers
    assert_eq!(asm.matches("alloc").count(), 1, "{asm}");
    let r: i32 = run_fixture("allocas.ll").inspect_int(0, 32);
    assert_eq!(r, 30);
}

#[test]
fn pow2_shifts() {
    let r: i32 = run_fixture("pow2.ll").inspect_int(0, 32);
    assert_eq!(r, 15079034);
}
