"""Speedup over the interpreter vs JIT threshold, from bench-threshold.sh's CSV.
Usage: python3 plot-threshold.py results.csv [out.png]"""
import csv, math, sys
from collections import defaultdict
import matplotlib.pyplot as plt

INTERP = 4294967295
rows = defaultdict(dict)  # benchmark -> threshold -> mean seconds
with open(sys.argv[1]) as f:
    for r in csv.DictReader(f):
        rows[r["benchmark"]][int(r["threshold"])] = float(r["mean_s"])

ts = sorted({t for d in rows.values() for t in d if t != INTERP})
speedup = {b: [d[INTERP] / d[t] for t in ts] for b, d in rows.items() if INTERP in d}
geo = [math.exp(sum(math.log(s[i]) for s in speedup.values()) / len(speedup)) for i in range(len(ts))]

fig, ax = plt.subplots(figsize=(7, 4))
for s in speedup.values():  # per-kernel context, recessive
    ax.plot(ts, s, color="#c8c8c8", linewidth=1)
ax.plot(ts, geo, color="#257de0", linewidth=2, marker="o", markersize=5)
ax.axhline(1, color="#666666", linewidth=1, linestyle="--")
ax.set_xscale("symlog", linthresh=1)
ax.set_xlim(left=0)
ax.set_xlabel("JIT threshold (hot-edge arrivals before compiling)")
ax.set_ylabel("Speedup over interpreter")
ax.set_title(f"Geomean speedup over {len(speedup)} PolyBench kernels (grey: each kernel)")
ax.grid(axis="y", color="#e7e7e7")
for side in ("top", "right"):
    ax.spines[side].set_visible(False)
fig.tight_layout()
out = sys.argv[2] if len(sys.argv) > 2 else sys.argv[1].replace(".csv", ".png")
fig.savefig(out, dpi=200)
print(out)
