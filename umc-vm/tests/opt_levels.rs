//! Every optimisation level binary must compute the same results, and really be a different level
#![cfg(feature = "jit")]

use std::process::Command;

// nested loops over GEPs, loads / stores, a select, floats, an alloc and a register jump
const PROG: &str = "
    alloc m:1, #64
    mov u64:9, #0
    mov n:1, .TAIL
.OUTER:
    mov i32:0, #0
.INNER:
    cast i64:1, i32:0
    mul i64:2, i64:1, #8
    add m:10, m:1, i64:2
    load f64:0, m:10
    add f64:0, f64:0, #1.5
    store m:10, f64:0
    load f64:1, m:10
    add f64:2, f64:2, f64:1
    mov i32:3, #1
    and i32:4, i32:0, #1
    bz .SKIP, i32:4
    mov i32:3, #5
.SKIP:
    add i32:5, i32:5, i32:3
    add i32:0, i32:0, #1
    slt u1:0, i32:0, #8
    bnz .INNER, u1:0
    alloc m:2, #8
    store m:2, u64:9
    load u64:8, m:2
    free m:2
    jmp n:1
.TAIL:
    add u64:9, u64:8, #1
    slt u1:1, u64:9, #20
    bnz .OUTER, u1:1
    dbg f64:2
    dbg i32:5
    dbg u64:9
";

/// (dbg output, native entries, code bytes of every compiled block)
fn run(exe: &str, args: &[&str]) -> (Vec<String>, u64, Vec<String>) {
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("opt_levels.umc");
    if !path.exists() || std::fs::read_to_string(&path).unwrap() != PROG {
        std::fs::write(&path, PROG).unwrap();
    }
    let out = Command::new(exe)
        .args(args)
        .arg("--util")
        .arg(&path)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let out = String::from_utf8(out.stdout).unwrap();
    let entries = out
        .lines()
        .find_map(|l| l.strip_prefix("Native entry calls: "))
        .unwrap();
    (
        out.lines()
            .filter(|l| l.contains(" = "))
            .map(str::to_owned)
            .collect(),
        entries.parse().unwrap(),
        out.lines()
            .filter(|l| l.starts_with("jitblock,"))
            .map(|l| l.split(',').nth(3).unwrap().to_owned())
            .collect(),
    )
}

#[test]
fn opt_level_binaries_agree_and_ablate() {
    let vm = env!("CARGO_BIN_EXE_umc-vm");
    let full = run(vm, &[]);
    let none = run(env!("CARGO_BIN_EXE_umc-vm-no-opt"), &[]);
    let winch = run(env!("CARGO_BIN_EXE_umc-vm-mirror-winch"), &[]);
    for r in [&full, &none, &winch] {
        // same values as interpreting it, whose dbg prints integers differently
        assert_eq!(r.0, ["f64:2 = 2520", "i32:5 = 480", "u64:9 = 0x14 = 20"]);
    }
    // unchained blocks come back to the VM on every iteration of the inner loop
    assert!(
        none.1 >= 8 * 19 && winch.1 < 8 * 19,
        "{} {}",
        none.1,
        winch.1
    );
    assert_ne!(winch.2, full.2);

    // flags hand over to the matching binary
    assert_eq!(run(vm, &["--no-opt"]), none);
    assert_eq!(run(vm, &["--mirror-winch"]), winch);
}
