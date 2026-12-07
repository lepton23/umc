// enable the JIT perf map only for `cargo build --profile profiling`
fn main() {
    println!("cargo::rustc-check-cfg=cfg(perf_map)");
    // shortcut: cargo exposes no custom profile name to build scripts, so read it from OUT_DIR (target/[triple/]profiling/build/..)
    let out = std::env::var("OUT_DIR").unwrap();
    if std::path::Path::new(&out).components().any(|c| c.as_os_str() == "profiling") {
        println!("cargo::rustc-cfg=perf_map");
    }
}
