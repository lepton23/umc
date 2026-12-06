#!/bin/bash
# Sweep the JIT threshold over the translated PolyBench kernels (UMC only).
# t=4294967295 never reaches the threshold, so it is the interpreter-only baseline for speedup.
# Plot the output with: python3 plot-threshold.py <csv>
# Usage: ./bench-threshold.sh [-t "0,1,2,5,10,20,50,100,500,1000"] [-r runs] [-v phis|no-phis] [benchmark ...]

set -euo pipefail

umc_run="${UMC_RUN:-./target/release/umc-vm}"
progs=./progs/translated/${DATASET:-MEDIUM}
thresholds="0,5,10,50,100,500,1000,5000,10000,50000,100000,500000,1000000"
runs=5
variant=phis

while getopts ":t:r:v:" opt; do
        case $opt in
                t) thresholds=$OPTARG ;;
                r) runs=$OPTARG ;;
                v) variant=$OPTARG ;;
                *) echo "Usage: $0 [-t list] [-r runs] [-v phis|no-phis] [benchmark ...]" >&2; exit 1 ;;
        esac
done
shift $((OPTIND - 1))

command -v hyperfine >/dev/null || { echo "Error: needs hyperfine" >&2; exit 1; }

if (( $# )); then benches=("$@"); else
        benches=(); for f in "$progs/$variant"/*.umc; do benches+=("$(basename "$f" .umc)"); done
fi

mkdir -p bench-results
csv="bench-results/threshold-$variant-$(date +%Y%m%d-%H%M%S).csv"
echo "benchmark,threshold,mean_s,stddev_s" > "$csv"
tmp=$(mktemp)
for b in "${benches[@]}"; do
        echo "=== $b ==="
        hyperfine -N --warmup 1 --runs "$runs" --export-csv "$tmp" \
                -L t "$thresholds,4294967295" "$umc_run -t {t} $progs/$variant/$b.umc"
        # hyperfine csv columns: command,mean,stddev,median,user,system,min,max,parameter_t
        tail -n +2 "$tmp" | awk -F, -v b="$b" '{ print b "," $9 "," $2 "," $3 }' >> "$csv"
done
rm -f "$tmp"
echo "Results: $csv"
