#!/bin/bash
# Print benchmark.sh's summary table for a results CSV.
# With a second CSV, also show each cell's % improvement of the first over the second
# (+ = first is faster, i.e. (second - first) / second).
# Usage: ./bench-stats.sh results.csv [baseline.csv]

set -euo pipefail

if (( $# < 1 || $# > 2 )); then
        echo "Usage: $0 results.csv [baseline.csv]" >&2
        exit 1
fi

configs=(native-phis native-no-phis umc-phis umc-no-phis wasm-phis wasm-no-phis) # first = baseline

printf '\nMean wall time; (Nx) = slowdown vs baseline %s; "!" = output differs. File: %s\n' "${configs[0]}" "$1"
(( $# == 2 )) && printf '[+N%%] = improvement over %s\n' "$2"
printf '\n'

awk -F, -v cfgs="$(IFS=,; echo "${configs[*]}")" -v two=$(( $# == 2 )) '
FNR == 1 { f++; next }
{ k = $1 SUBSEP $2
  if (f == 1) { mean[k] = $3; out[k] = $7; if (!($1 in seen)) { seen[$1] = 1; order[++n] = $1 } }
  else if ($3 != "") omean[k] = $3 }
function pct(new, old) { return sprintf(" [%+.1f%%]", (old - new) / old * 100) }
END {
        nc = split(cfgs, C, ",")
        w = two ? 30 : 20
        printf "%-16s", "benchmark"
        for (i = 1; i <= nc; i++) printf "  %-*s", w, C[i]
        printf "\n"
        for (j = 1; j <= n; j++) {
                b = order[j]; base = mean[b SUBSEP C[1]]; obase = omean[b SUBSEP C[1]]
                printf "%-16s", b
                for (i = 1; i <= nc; i++) {
                        k = b SUBSEP C[i]
                        if (!(k in out))        cell = "-"
                        else if (mean[k] == "") cell = out[k]
                        else {
                                cell = sprintf("%.4fs", mean[k])
                                if (i > 1 && base > 0) {
                                        r = mean[k] / base
                                        cell = cell sprintf(" (%.2fx)", r)
                                        lg[i] += log(r); cnt[i]++
                                        if (obase > 0 && (k in omean)) { olg[i] += log(omean[k] / obase); ocnt[i]++ }
                                }
                                if (out[k] == "diff") cell = cell "!"
                                if (two && omean[k] > 0) cell = cell pct(mean[k], omean[k])
                        }
                        printf "  %-*s", w, cell
                }
                printf "\n"
        }
        printf "%-16s  %-*s", "geomean", w, "1.00x"
        for (i = 2; i <= nc; i++) {
                if (!cnt[i]) { printf "  %-*s", w, "-"; continue }
                g = exp(lg[i] / cnt[i]); cell = sprintf("%.2fx", g)
                if (two && ocnt[i]) cell = cell pct(g, exp(olg[i] / ocnt[i]))
                printf "  %-*s", w, cell
        }
        printf "\n"
}' "$@"
