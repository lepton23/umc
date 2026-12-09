#!/bin/bash
# perf counters for native vs UMC vs Wasm, to tell "UMC does more work" from "UMC stalls more".
#   - UMC/Wasm instruction ratio flat across sizes while the cycle ratio grows => stalls, not extra work
#   - sb% / rob% / l3miss% = resource_stalls.sb / .rob / cycle_activity.stalls_l3_miss as % of cycles
#   - MLP = l1d_pend_miss.pending / l1d_pend_miss.pending_cycles = average L1D misses in flight
# Intel-only events. Builds missing native binaries and .cwasm files itself (same commands as benchmark.sh).
# Usage: ./bench-perf.sh [-d "MEDIUM LARGE EXTRALARGE"] [-r runs] [-v phis|no-phis] [-c cpu] [benchmark ...]

set -euo pipefail

datasets="MEDIUM LARGE EXTRALARGE"
runs=3
variant=phis
cpu=0
root="$HOME/PolyBenchC-4.2.1"
umc_run="${UMC_RUN:-./target/release/umc-vm}"
wasm_run="${WASM_RUN:-wasmtime run}"
events=cycles,instructions,resource_stalls.sb,resource_stalls.rob,cycle_activity.stalls_l3_miss,l1d_pend_miss.pending,l1d_pend_miss.pending_cycles

while getopts ":d:r:v:c:" opt; do
        case $opt in
                d) datasets=${OPTARG^^} ;;
                r) runs=$OPTARG ;;
                v) variant=$OPTARG ;;
                c) cpu=$OPTARG ;;
                *) echo "Usage: $0 [-d datasets] [-r runs] [-v phis|no-phis] [-c cpu] [benchmark ...]" >&2; exit 1 ;;
        esac
done
shift $((OPTIND - 1))

command -v perf >/dev/null || { echo "Error: needs perf" >&2; exit 1; }
# event sets differ between CPU models (e.g. no resource_stalls.rob on newer Intel): count only the ones this CPU has
have=$(for e in ${events//,/ }; do perf stat -e "$e" true >/dev/null 2>&1 && printf '%s,' "$e" || echo "Note: no event $e on this CPU, its column will be '-'" >&2; done)
have=${have%,}

mkdir -p bench-results
csv="bench-results/perf-$variant-$(date +%Y%m%d-%H%M%S).csv"
echo "benchmark,dataset,config,${events//./_}" > "$csv"
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT

for ds in $datasets; do
        progs=./progs/translated/$ds build=./bench-build/$ds
        if (( $# )); then benches=("$@"); else
                benches=(); for f in "$progs/$variant"/*.umb; do benches+=("$(basename "$f" .umb)"); done
        fi
        mkdir -p "$build/native/$variant" "$build/wasm/$variant"
        po="$build/native/polybench.o"
        [[ -f $po ]] || clang-19 -O2 -fno-builtin -DPOLYBENCH_DUMP_ARRAYS -I "$root/utilities" -c "$root/utilities/polybench.c" -o "$po"
        for b in "${benches[@]}"; do
                # build missing artifacts the same way benchmark.sh does, without running anything
                bc=./polybench-output/$ds/$variant/$b.bc exe=$build/native/$variant/$b
                if [[ -f $bc && ( ! -x $exe || $bc -nt $exe ) ]]; then
                        llc-19 -O2 -relocation-model=pic -filetype=obj "$bc" -o "$exe.o" && clang-19 "$exe.o" "$po" -lm -o "$exe" || true
                fi
                w=$progs/wasm/$variant/$b.wasm cw=$build/wasm/$variant/$b.cwasm
                if [[ -f $w && ( ! -f $cw || $w -nt $cw ) ]]; then
                        wasmtime compile -o "$cw" "$w" || true
                fi
                declare -A cmd=(
                        [native]="$build/native/$variant/$b"
                        [umc]="$umc_run $progs/$variant/$b.umb"
                        [wasm]="$wasm_run --allow-precompiled $build/wasm/$variant/$b.cwasm"
                )
                for cfg in native umc wasm; do
                        echo "=== $b $ds $cfg ===" >&2
                        read -ra argv <<<"${cmd[$cfg]}"
                        if ! perf stat -x, -o "$tmp" -r "$runs" -e "$have" taskset -c "$cpu" "${argv[@]}" >/dev/null 2>&1; then
                                echo "  failed or missing (run translate_polybench.sh?)" >&2; continue
                        fi
                        # perf -x, lines: value,unit,event,...; "<not supported>" etc. become empty
                        awk -F, -v p="$b,$ds,$cfg" -v ev="$events" '
                                /^#/ || NF < 3 { next }
                                { sub(/:.*/, "", $3); v[$3] = ($1 ~ /^[0-9.]+$/) ? $1 : "" }
                                END { n = split(ev, E, ","); s = p; for (i = 1; i <= n; i++) s = s "," v[E[i]]; print s }' "$tmp" >> "$csv"
                done
        done
done

# columns: 1 bench 2 ds 3 cfg 4 cycles 5 instr 6 sb 7 rob 8 l3miss 9 pend 10 pend_cycles
awk -F, '
function d(a, b) { return b > 0 ? a / b : 0 }
function pct(a, b) { return (a == "" || b <= 0) ? "-" : sprintf("%.1f%%", 100 * a / b) }
NR == 1 { printf "%-14s %-10s %-7s %14s %14s %6s %7s %7s %8s %6s\n", "benchmark", "dataset", "config", "cycles", "instr", "IPC", "sb%", "rob%", "l3miss%", "MLP"; next }
{
        printf "%-14s %-10s %-7s %14.0f %14.0f %6.2f %7s %7s %8s %6s\n", $1, $2, $3, $4, $5,
                d($5, $4), pct($6, $4), pct($7, $4), pct($8, $4), ($9 == "" || $10 <= 0) ? "-" : sprintf("%.2f", $9 / $10)
        k = $1 SUBSEP $2; cyc[k, $3] = $4; ins[k, $3] = $5
        if ($3 == "wasm")
                printf "%-14s %-10s UMC/Wasm: instructions %.2fx, cycles %.2fx\n\n", $1, $2, d(ins[k, "umc"], $5), d(cyc[k, "umc"], $4)
}' "$csv"

printf '\nRaw results: %s\n' "$csv"
