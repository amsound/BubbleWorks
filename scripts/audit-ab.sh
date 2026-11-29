#!/bin/bash
# A/B comparison with the graphics audit: runs two Bubble builds on one Windows PC,
# alternating, several rounds each with one renderer, so the PC's own ups and downs
# (heat, power, other work) fall on both alike.
#   scripts/audit-ab.sh user@host A.exe B.exe [renderer] [rounds]
# A and B are names of builds already in C:\BubbleTest on the PC. Results:
# dist/audit/ab-<date-time>/<A or B>-<round>/results.json, and a summary.
set -euo pipefail
cd "$(dirname "$0")/.."
PC="$1"; A="$2"; B="$3"; R="${4:-femtovg}"; N="${5:-2}"
OUT="dist/audit/ab-$(date +%Y-%m-%d-%H%M)-${PC#*@}"
ssh_pc() { ssh -o ConnectTimeout=10 -o BatchMode=yes "$PC" "$@"; }
for round in $(seq 1 "$N"); do
    for exe in "$A" "$B"; do
        name="${exe%.exe}-$round"; adir="C:\\BubbleTest\\ab\\$name"
        echo "   $name"
        ssh_pc "if exist $adir rmdir /s /q $adir" >/dev/null 2>&1 || true
        ssh_pc "powershell -NoProfile -Command \"\$a = New-ScheduledTaskAction -Execute 'cmd.exe' -Argument '/c set BUBBLE_RENDERER=$R&& set BUBBLE_AUDIT=$adir&& C:\\BubbleTest\\$exe'; \$s = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries; \$p = New-ScheduledTaskPrincipal -UserId (whoami) -LogonType Interactive; Register-ScheduledTask -TaskName BubbleAB -Action \$a -Settings \$s -Principal \$p -Force | Out-Null; Start-ScheduledTask -TaskName BubbleAB\"" >/dev/null
        w=0
        until ssh_pc "if exist $adir\\results.json (exit 0) else (exit 1)" >/dev/null 2>&1; do
            sleep 5; w=$((w + 5)); [ "$w" -ge 240 ] && { echo "   $name: no results" >&2; break; }
        done
        mkdir -p "$OUT/$name"
        scp -q -o BatchMode=yes "$PC:/BubbleTest/ab/$name/results.json" "$PC:/BubbleTest/ab/$name/*.png" "$OUT/$name/" 2>/dev/null || true
        sleep 3
    done
done
python3 - "$OUT" "${A%.exe}" "${B%.exe}" <<'PY'
import json, statistics as st, sys, glob
out, a, b = sys.argv[1:]
def runs(name):
    return [json.load(open(f)) for f in sorted(glob.glob(f"{out}/{name}-*/results.json"))]
def ph(d, n, k):
    return next((p.get(k) for p in d["phases"] if p["name"] == n), None)
def med(vals):
    vals = [v for v in vals if v is not None]
    return st.median(vals) if vals else float("nan")
print(f"{'':22}{a:>22}{b:>22}")
for label, n, k in [("draw, 6 playing ms", "playing 6", "draw_avg_ms"), ("CPU, 6 playing %", "playing 6", "cpu_percent"),
                    ("draw, all playing ms", "playing all", "draw_avg_ms"), ("CPU, all playing %", "playing all", "cpu_percent"),
                    ("CPU, idle %", "idle", "cpu_percent"),
                    ("Cart Setup draw ms", "cart setup playing", "other_window_draw_ms"),
                    ("Cart Setup fps", "cart setup playing", "other_window_fps"),
                    ("wall fps under it", "cart setup playing", "fps"),
                    ("CPU, Cart Setup play %", "cart setup playing", "cpu_percent")]:
    va = med([ph(d, n, k) for d in runs(a)]); vb = med([ph(d, n, k) for d in runs(b)])
    print(f"{label:22}{va:22.2f}{vb:22.2f}")
for kind in ["page", "edit", "play", "quick edit"]:
    va = med([x for d in runs(a) for x in d["latency_ms"].get(kind, [])])
    vb = med([x for d in runs(b) for x in d["latency_ms"].get(kind, [])])
    print(f"{kind + ' ms':22}{va:22.1f}{vb:22.1f}")
PY
echo "results in $OUT"
