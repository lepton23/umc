#!/bin/bash
# Sweep matrix sizes of the hand-written gemm (progs/polybench_gemm_small.umc) from MINI to LARGE
# to find where per-iteration performance drops off (e.g. the working set leaving a cache level).
# Sizes keep PolyBench's MEDIUM/LARGE ratios: NJ = 1.1*NI, NK = 1.2*NI.
# Usage: ./bench-gemm-sizes.sh [-s "20,40,...,1000"] [-r runs] [-w warmup]
#        ./bench-gemm-sizes.sh results.csv     (only print the table for an existing CSV)

set -euo pipefail

show() {
        printf '\nns/iter = mean / (NI*NJ*NK) inner-loop iterations; vs prev = ns/iter change from the previous size. File: %s\n\n' "$1"
        awk -F, 'NR == 1 { next }
        { it = $1 * $2 * $3; ns = $5 / it * 1e9
          vs = (prev > 0) ? sprintf("%+.1f%%", (ns - prev) / prev * 100) : "-"
          rows[NR] = sprintf("%-16s  %10.1f  %10.4fs  %8.4fs  %9.3f  %8s", $1 "x" $2 "x" $3, $4 / 1024, $5, $6, ns, vs)
          nsv[NR] = ns; if (ns > mx) mx = ns; prev = ns }
        END {
                printf "%-16s  %10s  %11s  %9s  %9s  %8s\n", "NIxNJxNK", "set (KiB)", "mean", "stddev", "ns/iter", "vs prev"
                for (i = 2; i <= NR; i++) {
                        bar = ""; for (j = 0; j < int(nsv[i] / mx * 30 + 0.5); j++) bar = bar "#"
                        print rows[i] "  " bar
                }
        }' "$1"
}

if (( $# == 1 )) && [[ $1 == *.csv ]]; then show "$1"; exit; fi

umc_run="${UMC_RUN:-./target/release/umc-vm}"
base=./progs/polybench_gemm_small.umc
sizes="20,40,60,80,100,120,160,200,250,300,400,500,600,700,800,1000" # 20 = MINI, 1000 = LARGE
runs=5
warmup=1

while getopts ":s:r:w:" opt; do
        case $opt in
                s) sizes=$OPTARG ;;
                r) runs=$OPTARG ;;
                w) warmup=$OPTARG ;;
                *) echo "Usage: $0 [-s NI list] [-r runs] [-w warmup] | $0 results.csv" >&2; exit 1 ;;
        esac
done

command -v hyperfine >/dev/null || { echo "Error: needs hyperfine" >&2; exit 1; }

gen=./bench-build/gemm-sizes
mkdir -p "$gen" bench-results
for ni in ${sizes//,/ }; do
        nj=$(( ni * 11 / 10 )) nk=$(( ni * 12 / 10 ))
        # sizes are set by the SMALL constants (60/70/80) and the three alloc byte counts
        sed -e "s/\(mov i32:0, #\)60\b/\1$ni/" -e "s/\(mov i32:1, #\)70\b/\1$nj/" -e "s/\(mov i32:2, #\)80\b/\1$nk/" \
            -e "s/\(alloc m:20, #\)[0-9]*/\1$(( ni * nj * 8 ))/" \
            -e "s/\(alloc m:21, #\)[0-9]*/\1$(( ni * nk * 8 ))/" \
            -e "s/\(alloc m:22, #\)[0-9]*/\1$(( nk * nj * 8 ))/" \
            "$base" > "$gen/gemm-$ni.umc"
        # every size line must have been rewritten, or the baseline file changed shape
        (( ni == 60 )) || ! grep -qE 'mov i32:0, #60\b|alloc m:2[0-2], #(33600|38400|44800)\b' "$gen/gemm-$ni.umc" ||
                { echo "Error: failed to rewrite sizes in $base" >&2; exit 1; }
done

csv="bench-results/gemm-sizes-$(date +%Y%m%d-%H%M%S).csv"
tmp=$(mktemp)
hyperfine -N --warmup "$warmup" --runs "$runs" --export-csv "$tmp" \
        -L ni "$sizes" "$umc_run $gen/gemm-{ni}.umc"
# columns by header name: hyperfine 1.x says "mean", 2.x "time_wall_clock_mean"
echo "ni,nj,nk,working_set_bytes,mean_s,stddev_s,min_s,max_s" > "$csv"
awk -F, 'NR == 1 { for (i = 1; i <= NF; i++) if ($i ~ /(^|_)(mean|stddev|min|max)$|^parameter_ni$/) { n = $i; sub(/.*_/, "", n); c[n] = i }; next }
        { ni = $c["ni"]; nj = int(ni * 11 / 10); nk = int(ni * 12 / 10)
          print ni "," nj "," nk "," (ni * nj + ni * nk + nk * nj) * 8 "," $c["mean"] "," $c["stddev"] "," $c["min"] "," $c["max"] }' "$tmp" >> "$csv"
rm -f "$tmp"

show "$csv"
printf '\nRaw results: %s\n' "$csv"
