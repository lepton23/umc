use std::fs::{self, File};
use std::io::BufReader;
use std::path::PathBuf;
use std::process::Command;

use clap::Parser;
use umc_model::Program;
use umc_model::binary::decode;

// built into each binary rather than taken from the library, so vm::OPT is that binary's own
mod vm;
use vm::VirtualMachine;
use vm::{DEFAULT_THRESHOLD, OPT, OptLevel, VMOptions};

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    /// The UMC file to run (bytecode or assembly)
    program: PathBuf,

    /// Turn verbose mode on
    #[arg(short, long)]
    verbose: bool,

    /// JIT threshold for compilation
    #[arg(short, long, default_value_t = DEFAULT_THRESHOLD)]
    threshold: u32,

    /// turn jit utilisation info on
    #[arg(short, long)]
    util: bool,

    /// Turn all JIT optimisations off (chaining, loop regions, register caching / pinning, fusion): runs umc-vm-no-opt
    #[arg(long, conflicts_with = "mirror_winch")]
    no_opt: bool,

    /// Only keep JIT optimisations that Wasmtime's Winch backend has an equivalent of: runs umc-vm-mirror-winch
    #[arg(long)]
    mirror_winch: bool,
}

/// hand over to the binary next to this one, called with the same arguments
fn run_sibling(name: &str) -> ! {
    let exe = std::env::current_exe()
        .expect("path of this binary")
        .with_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let mut cmd = Command::new(&exe);
    cmd.args(std::env::args_os().skip(1));
    // replaces this process, so only the start-up is paid twice
    #[cfg(unix)]
    let err = std::os::unix::process::CommandExt::exec(&mut cmd);
    #[cfg(not(unix))]
    let err = match cmd.status() {
        Ok(s) => std::process::exit(s.code().unwrap_or(1)),
        Err(e) => e,
    };
    eprintln!("Failed to run {}: {err}", exe.display());
    std::process::exit(1);
}

fn main() {
    let args = Args::parse();
    if args.no_opt && OPT != OptLevel::None {
        run_sibling("umc-vm-no-opt");
    }
    if args.mirror_winch && OPT != OptLevel::MirrorWinch {
        run_sibling("umc-vm-mirror-winch");
    }

    let path = args.program;
    let is_assembly = path.extension().is_some_and(|ext| ext == "umc");

    let prog: Program = if is_assembly {
        let prog_str = match fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Failed to read file: {:?} - {}", &path, e);
                return;
            }
        };
        match umc_compiler::error_display::assemble_prog(&prog_str) {
            Ok(prog) => prog,
            Err(_) => return,
        }
    } else {
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("Failed to open file: {:?} - {}", &path, e);
                return;
            }
        };
        match file.metadata() {
            Ok(m) => {
                if m.is_dir() {
                    eprintln!("Expected program to be a file, not a directory!");
                    return;
                }
            }
            Err(e) => {
                eprintln!("Failed to read file metadata: {:?} - {}", &path, e);
            }
        }
        let buf_reader = BufReader::new(file);
        decode(buf_reader).expect("Invalid UMC Bytecode file")
    };

    let options = VMOptions {
        verbose: args.verbose,
        jit_threshold: args.threshold,
        jit_util: args.util,
    };
    println!("Executing program");
    VirtualMachine::create(prog, options).unwrap().execute();
}
