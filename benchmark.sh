#!/bin/bash
# Runtime comparison of each translated Polybench kernel:
#     native C (from the same .bc the UMC translator consumed) vs UMC vs Wasm
#     each in a phis and no-phis (reg2mem) variant
# Run translate-polybench.sh first

set -euo pipefail
shopt -s nullglob

root="$HOME/PolyBenchC-4.2.1"
dataset=""
results_dir=./bench-results

umc_run="${UMC_RUN:-./target/release/umc-vm}"
umc_arm_run="${UMC_ARM_RUN:-qemu-aarch64 -L /usr/aarch64-linux-gnu ./target/aarch64-unknown-linux-gnu/release/umc-vm}"
wasm_compiler="${WASM_COMPILER:-winch}" # winch or cranelift
wasm_default="wasmtime run -C compiler=$wasm_compiler,cache=n"
wasm_run="${WASM_RUN:-$wasm_default}"
runs=10
warmup=2
cpu=""
precompile=0
check=1
arm=0
umc_ext=umb
opt_level=winch
bounds=1

usage() {
        cat >&2 <<EOF
Usage: $0 [options] [benchmark ...]
  benchmark   base names, e.g. gemm 2mm jacobi-2d (default: every .bc in polybench-output/DATASET/phis)
  -r N        timed runs per configuration (default: $runs)
  -w N        warm-up runs per configuration (default: $warmup)
  -u "cmd"    command that runs a .umc file (default: \$UMC_RUN or "$umc_run")
  -W "cmd"    command that runs a .wasm file (default: \$WASM_RUN or "$wasm_run")
  -c CPU      pin every run to one CPU with taskset
  -J          AOT-precompile wasm (and not include wasmtime's compile time in the timing)
  -C          skip the output-equivalence check
  -a          compile use compiled AArch64 target and run with QEMU
  -S          run UMC assembly (.umc) instead of bytecode (.umb)
  -o LEVEL    UMC JIT optimisation level, picks the umc-vm binary built for it: none, winch (only what Winch has) or full (default: winch)
  -B          let wasmtime use guard pages instead of checking memory bounds explicitly like UMC does
              (a -W / \$WASM_RUN command is always run as given)
  -d DATASET  MINI, SMALL, MEDIUM, LARGE or EXTRALARGE (prompts if omitted)
EOF
        exit 1
}

while getopts ":r:w:u:W:c:d:o:JCaSBh" opt; do
        case $opt in
                r) runs=$OPTARG ;;
                w) warmup=$OPTARG ;;
                u) umc_run=$OPTARG ;;
                W) wasm_run=$OPTARG ;;
                c) cpu=$OPTARG ;;
                J) precompile=1 ;;
                C) check=0 ;;
		a) arm=1 ;;
                S) umc_ext=umc ;;
                B) bounds=0 ;;
                d) dataset=$OPTARG ;;
                o) opt_level=$OPTARG ;;
                h) usage;;
                :) echo "Option -$OPTARG requires an argument" >&2; usage ;;
                \?) echo "Unknown option -$OPTARG" >&2; usage ;;
        esac
done
shift $((OPTIND - 1))

case $opt_level in
        none) opt_bin=umc-vm-no-opt ;;
        winch) opt_bin=umc-vm-mirror-winch ;;
        full) opt_bin=umc-vm ;;
        *) echo "Error: unknown opt level '$opt_level'" >&2; usage ;;
esac
# run that binary directly, going through umc-vm's flags would add a process start to every timing
use_opt_bin() { sed -E "s#(^|[ /])umc-vm(-no-opt|-mirror-winch)?( |\$)#\1$opt_bin\3#" <<<"$1"; }
umc_run=$(use_opt_bin "$umc_run")
umc_arm_run=$(use_opt_bin "$umc_arm_run")
if (( arm )); then umc_used=$umc_arm_run; else umc_used=$umc_run; fi
[[ " ${umc_used//\// } " == *" $opt_bin "* ]] ||
        { echo "Error: no umc-vm in '$umc_used' to apply -o $opt_level to" >&2; exit 1; }
echo "UMC command: $umc_used"

# no guard pages: wasmtime then emits bounds checks on every access, as the UMC JIT has to
wasm_bounds=""
if (( bounds )) && [[ $wasm_run == "$wasm_default" ]]; then
        wasm_bounds="-O memory-guard-size=0,memory-reservation=0"
        wasm_run+=" $wasm_bounds"
fi
echo "Wasm command: $wasm_run"

if [[ -z $dataset ]]; then
        PS3="Dataset: "
        select dataset in MINI SMALL MEDIUM LARGE EXTRALARGE; do [[ -n $dataset ]] && break; done
        [[ -n $dataset ]] || exit 1 # EOF on stdin
fi
dataset=${dataset^^}
case $dataset in
        MINI|SMALL|MEDIUM|LARGE|EXTRALARGE) ;;
        *) echo "Error: unknown dataset '$dataset'" >&2; usage ;;
esac
ir=./polybench-output/$dataset
progs=./progs/translated/$dataset
build=./bench-build/$dataset # per dataset so native/cwasm builds aren't reused across sizes

# ---- preflight -----------------------------------------------------------
read -ra umc_argv  <<<"$umc_run"
read -ra wasm_argv <<<"$wasm_run"
command -v "${umc_argv[0]}" >/dev/null ||
        { echo "Error: UMC runner '${umc_argv[0]}' not found; pass -u \"/path/to/vm [args]\"" >&2; exit 1; }
command -v "${wasm_argv[0]}" >/dev/null ||
        { echo "Error: Wasm runner '${wasm_argv[0]}' not found; pass -W \"runtime [args]\"" >&2; exit 1; }

pin="taskset -c 0 "
if [[ -n $cpu ]]; then pin="taskset -c $cpu "; fi

use_wasmtime_aot=0
if (( precompile )) && [[ $(basename "${wasm_argv[0]}") == wasmtime ]]; then
use_wasmtime_aot=1; fi

have_hyperfine=0
if command -v hyperfine >/dev/null; then
        have_hyperfine=1
else
        echo "Note: hyperfine not found, using the built-in timer (install hyperfine for better statistics)" >&2
fi

if (( $# )); then
        benches=("$@")
else
        benches=()
        for f in "$ir"/phis/*.bc; do benches+=("$(basename "$f" .bc)"); done
fi
if (( ${#benches[@]} == 0 )); then
        echo "Error: no translated benchmarks in $ir/phis; run translate-polybench.sh first" >&2
        exit 1
fi

configs=(native-phis native-no-phis umc-phis umc-no-phis wasm-phis wasm-no-phis) # first = baseline

mkdir -p "$build"/native/{phis,no-phis} "$build"/wasm/{phis,no-phis} "$build/out" "$results_dir"
if (( arm )); then
	csv="$results_dir/results-$dataset-AArch64-$(date +%Y%m%d-%H%M%S).csv"
else
	csv="$results_dir/results-$dataset-x86_64-$(date +%Y%m%d-%H%M%S).csv"
fi
partial="$csv.partial"; trap 'rm -f "$partial"' EXIT # only renamed to $csv after the whole pass
echo "benchmark,config,mean_s,stddev_s,min_s,max_s,output,checksum" > "$partial"

# Native polybench runtime, same flags as the kernels
clang-19 -O2 -fno-builtin -DPOLYBENCH_DUMP_ARRAYS -I "$root/utilities" \
        -c "$root/utilities/polybench.c" -o "$build/native/polybench.o"

# ---- helpers -------------------------------------------------------------
run_cmd() { local -a argv; read -ra argv <<<"$1"; "${argv[@]}"; }

# checksum of a run's dumped arrays, comparable across runtimes:
# native/wasm write PolyBench's "%0.2lf " dump to stderr, UMC writes "reg = value" dbg lines to stdout,
# so both are reduced to one value per line rounded like PolyBench, then hashed
checksum() {
        local outd=$1 cfg=$2
        if [[ $cfg == umc-* ]]; then
                awk -F' = ' 'NF == 2 { printf "%.2f\n", $2 }' "$outd/$cfg.stdout"
        else
                # "begin dump: %s" has no newline, so kernels that print a value before their "\n" (trisolv) glue it to the name ("x0.00")
                # buffer each dump and strip the exact name, which the "end   dump: NAME" line gives
                awk '
                        /DUMP_ARRAYS/ { next }
                        /^begin dump: / { sub(/^begin dump: /, ""); n = 0; buf[++n] = $0; next }
                        /^end   dump: / { sub("^" $3, "", buf[1])
                                for (k = 1; k <= n; k++) { m = split(buf[k], f, " "); for (i = 1; i <= m; i++) printf "%.2f\n", f[i] }
                                n = 0; next }
                        { buf[++n] = $0 }' "$outd/$cfg.stderr"
        fi | sha256sum | cut -c1-16
}

# print command line for benchmark & config, building if needed
# returns 1 if input artifact is missing or build fails
cmd_for() {
        local b=$1 cfg=$2 kind=${2%%-*} v=${2#*-} # v = phis / no-phis
        case $kind in
        native)
                # llc, not 'clang -O2 x.bc' as re-running IR pipeline would undo reg2mem
                # PIC because ubuntu distro clang links PIE by default i think
                local bc="$ir/$v/$b.bc" obj="$build/native/$v/$b.o" exe="$build/native/$v/$b"
                [[ -f $bc ]] || return 1
                if [[ ! -x $exe || $bc -nt $exe ]]; then
                        llc-19 -O2 -relocation-model=pic -filetype=obj "$bc" -o "$obj" >&2 &&
                        clang-19 "$obj" "$build/native/polybench.o" -lm -o "$exe" >&2 || return 1
                fi
                echo "$pin$exe" ;;
        umc)
                local f="$progs/$v/$b.$umc_ext"
                [[ -f $f ]] || return 1
		if (( arm )); then
			echo "$pin$umc_arm_run $f"
		else
			echo "$pin$umc_run $f"
		fi ;;
        wasm)
                local w="$progs/wasm/$v/$b.wasm"
                [[ -f $w ]] || return 1
                if (( use_wasmtime_aot )); then
                        local cw="$build/wasm/$v/$b.$wasm_compiler${wasm_bounds:+-bounds}.cwasm"
                        if [[ ! -f $cw || $w -nt $cw ]]; then
                                "${wasm_argv[0]}" compile -C compiler="$wasm_compiler" $wasm_bounds -o "$cw" "$w" >&2 || return 1
                        fi
                        echo "$pin$wasm_run --allow-precompiled $cw"
                else
                        echo "$pin$wasm_run $w"
                fi ;;
        esac
}

# fallback timer if no hyperfine
# uses EPOCHREALTIME so no timezone shenanigans
time_cmd() {
        local i t0 t1; local -a ts=()
        for ((i = 0; i < warmup; i++)); do run_cmd "$1" >/dev/null 2>&1 || true; done
        for ((i = 0; i < runs; i++)); do
                t0=$EPOCHREALTIME
                run_cmd "$1" >/dev/null 2>&1 || true
                t1=$EPOCHREALTIME
                ts+=($(( 10#${t1//[.,]/} - 10#${t0//[.,]/} ))) # microseconds
        done
        printf '%s\n' "${ts[@]}" | awk '
                { x = $1 / 1e6; s += x; ss += x * x; if (NR == 1 || x < mn) mn = x; if (x > mx) mx = x }
                END { m = s / NR; v = (NR > 1) ? (ss - NR * m * m) / (NR - 1) : 0; if (v < 0) v = 0
                        printf "%.6f,%.6f,%.6f,%.6f\n", m, sqrt(v), mn, mx }'
}


# ---- main loop -----------------------------------------------------------
declare -A status sum
for b in "${benches[@]}"; do
        printf '\n=== %s (%s) ===\n' "$b" "$dataset"
        outd="$build/out/$b"
        mkdir -p "$outd"
        status=(); sum=()
        names=(); cmds=()
        ref_ok=0

        for cfg in "${configs[@]}"; do
                if ! cmd=$(cmd_for "$b" "$cfg"); then
                        status[$cfg]=missing
                        echo "  $cfg: missing or failed to build" >&2
                        continue
                fi
                if (( check )); then
                        # POLYBENCH_DUMP_ARRAYS always writes to stderr
                        if ! run_cmd "$cmd" > "$outd/$cfg.stdout" 2>"$outd/$cfg.stderr"; then
                                status[$cfg]=FAIL
                                echo "  $cfg: non-zero exit (see $outd/$cfg.stderr)" >&2
                                continue
                        fi
                        sum[$cfg]=$(checksum "$outd" "$cfg")
                        printf '  %-16s checksum %s\n' "$cfg" "${sum[$cfg]}"
                        if [[ $cfg == "${configs[0]}" ]]; then
                                status[$cfg]=reference; ref_ok=1
                        elif (( ! ref_ok )); then
                                status[$cfg]=no-reference
                        elif [[ ${sum[$cfg]} == "${sum[${configs[0]}]}" ]]; then
                                status[$cfg]=match
                        else
                                status[$cfg]=diff
                                echo "  $cfg: output differs from ${configs[0]}" >&2
                        fi
                else
                        status[$cfg]=unchecked
                fi
                names+=("$cfg"); cmds+=("$cmd")
        done

        if (( ${#names[@]} )); then
                if (( have_hyperfine )); then
                        hf=(-N --warmup "$warmup" --runs "$runs" --export-csv "$outd/hyperfine.csv")
                        for i in "${!names[@]}"; do hf+=(-n "${names[i]}" "${cmds[i]}"); done
                        if hyperfine "${hf[@]}"; then
                                # hyperfine csv columns: command,mean,stddev,median,user,system,min,max
                                while IFS=, read -r name mean stddev _median _user _system min max _rest; do
                                        echo "$b,$name,$mean,$stddev,$min,$max,${status[$name]},${sum[$name]:-}" >> "$partial"
                                done < <(tail -n +2 "$outd/hyperfine.csv")
                        else
                                echo "  hyperfine failed for $b, skipping" >&2
                        fi
                else
                        for i in "${!names[@]}"; do
                                printf '  timing %-16s ' "${names[i]}"
                                stats=$(time_cmd "${cmds[i]}")
                                echo "$stats"
                                echo "$b,${names[i]},$stats,${status[${names[i]}]},${sum[${names[i]}]:-}" >> "$partial"
                        done
                fi
        fi

        # Record configurations that never got timed
        for cfg in "${configs[@]}"; do
                case ${status[$cfg]:-} in missing|FAIL) echo "$b,$cfg,,,,,${status[$cfg]}," >> "$partial" ;; esac
        done
done

mv -f "$partial" "$csv"; trap - EXIT # whole pass done: publish the results
# ---- summary -------------------------------------------------------------
"$(dirname "$0")/bench-stats.sh" "$csv"

printf '\nRaw results: %s\n' "$csv"
