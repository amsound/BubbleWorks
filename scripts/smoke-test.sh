#!/bin/bash
# Smoke test of a built exe on a Windows PC: runs Bubble's audit mode with the "smoke"
# script (every main window and action once; crates/bubble-ui/src/app/audit_run.rs)
# and passes only if the run finished, Bubble exited normally and its log shows no
# panic, crash or failure.
#
#   BUBBLE_SMOKE_PC=user@host scripts/smoke-test.sh [path/to/BubbleWorks.exe]
#
# The PC needs the OpenSSH server and this Mac's key, someone signed in (the audit draws
# on the desktop) and C:\BubbleTest. Results: dist/smoke/<date-time>/.
set -euo pipefail
cd "$(dirname "$0")/.."
PC="${BUBBLE_SMOKE_PC:?set BUBBLE_SMOKE_PC=user@host}"
EXE="${1:-target/x86_64-pc-windows-msvc/release/BubbleWorks.exe}"
OUT="dist/smoke/$(date +%Y-%m-%d-%H%M)"
DIR='C:\BubbleTest\audit\smoke'
TIMEOUT=180
ssh_pc() { ssh -o ConnectTimeout=10 -o BatchMode=yes "$PC" "$@"; }
[ -f "$EXE" ] || { echo "no exe at $EXE" >&2; exit 2; }
scp -q -o BatchMode=yes "$EXE" "$PC:/BubbleTest/BubbleSmoke.exe"
ssh_pc "powershell -NoProfile -Command \"Remove-Item -Recurse -Force $DIR -ErrorAction SilentlyContinue; New-Item -ItemType Directory $DIR | Out-Null; \$a = New-ScheduledTaskAction -Execute 'cmd.exe' -Argument '/c set BUBBLE_AUDIT_SCRIPT=smoke&& set BUBBLE_AUDIT=$DIR&& C:\\BubbleTest\\BubbleSmoke.exe'; \$s = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries; \$p = New-ScheduledTaskPrincipal -UserId (whoami) -LogonType Interactive; Register-ScheduledTask -TaskName BubbleSmoke -Action \$a -Settings \$s -Principal \$p -Force | Out-Null; Start-ScheduledTask -TaskName BubbleSmoke\"" >/dev/null
echo "== running the smoke script on $PC (up to ${TIMEOUT} s)"
waited=0
until ssh_pc "if exist $DIR\\results.json echo done" 2>/dev/null | grep -q done; do
    sleep 3; waited=$((waited + 3))
    [ "$waited" -lt "$TIMEOUT" ] || { echo "FAIL: no results after ${TIMEOUT} s (hung or crashed)"; exit 1; }
done
sleep 3 # let it exit and flush its log
mkdir -p "$OUT"
# The run's own log (the audit folder's bubble.log is a copy made before it quits).
scp -q -o BatchMode=yes "$PC:/BubbleTest/audit/smoke/results.json" "$PC:/BubbleTest/audit/smoke/home/data/Logs/bubble.log" "$OUT/" 2>/dev/null || true
scp -q -o BatchMode=yes "$PC:/BubbleTest/audit/smoke/*.png" "$OUT/" 2>/dev/null || true
fail=0
grep -q "exited normally" "$OUT/bubble.log" || { echo "FAIL: no 'exited normally' in the log"; fail=1; }
if grep -iE "panicked|crash report|could not|failed|refused" "$OUT/bubble.log" | grep -v "^.*audit:" ; then
    echo "FAIL: problems in the log (above)"; fail=1
fi
grep -q '"notes": \[\]' "$OUT/results.json" || { echo "FAIL: the audit has notes:"; grep -A3 '"notes"' "$OUT/results.json"; fail=1; }
[ -f "$OUT/smoke-end.png" ] || { echo "FAIL: no final screenshot"; fail=1; }
head -1 "$OUT/bubble.log" | sed 's/^/   /'
if [ "$fail" = 0 ]; then echo "PASS ($OUT)"; else echo "results in $OUT"; exit 1; fi
