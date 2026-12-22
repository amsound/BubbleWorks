#!/bin/bash
# The graphics audit: runs Bubble's audit mode (BUBBLE_AUDIT, see
# crates/bubble-ui/src/audit.rs) on Windows test PCs over SSH, once per renderer,
# and collects the results on this Mac for scripts/audit-report.py.
#
#   BUBBLE_AUDIT_PCS="user@arm-pc=arm64 user@x64-pc=x64" \
#       scripts/graphics-audit.sh [build|run|report|all]
#
#   BUBBLE_AUDIT_RENDERERS  renderers to try (default: "software femtovg wgpu")
#   BUBBLE_AUDIT_MAC=1      also run it on this Mac (default renderers: femtovg skia wgpu)
#   BUBBLE_AUDIT_SCRIPT=settings  run one of the audit's scripts instead of the default
#   BUBBLE_AUDIT_SCALE=1.25 force Slint's scale factor (SLINT_SCALE_FACTOR), to check a
#                           scale without changing the PC's display settings
#
# Each PC needs the OpenSSH server and this Mac's key (as for scripts/windows-test.sh),
# someone signed in (the audit draws on the desktop), and Bubble closed (a second copy
# would skew processor use). Results: dist/audit/<date-time>/<pc>/<renderer>/.
# A flash cannot be seen by screen capture: watch the screen during the run for that.
set -euo pipefail
cd "$(dirname "$0")/.."

PCS="${BUBBLE_AUDIT_PCS:-}"
RENDERERS="${BUBBLE_AUDIT_RENDERERS:-software femtovg wgpu}"
STAMP="${BUBBLE_AUDIT_STAMP:-$(date +%Y-%m-%d-%H%M)}"
OUT="dist/audit/$STAMP"
DIR='C:\BubbleTest'
TIMEOUT=240
SCALE_SET=""
if [ -n "${BUBBLE_AUDIT_SCALE:-}" ]; then SCALE_SET="set SLINT_SCALE_FACTOR=${BUBBLE_AUDIT_SCALE}&& "; fi
# BUBBLE_AUDIT_SCRIPT=<name> runs that script of the audit (see app/audit_run.rs).
if [ -n "${BUBBLE_AUDIT_SCRIPT:-}" ]; then SCALE_SET="${SCALE_SET}set BUBBLE_AUDIT_SCRIPT=${BUBBLE_AUDIT_SCRIPT}&& "; fi
# BUBBLE_TEST_MIDI_PORTS="Pad,Keys" pretends MIDI devices (Settings > Controllers).
if [ -n "${BUBBLE_TEST_MIDI_PORTS:-}" ]; then SCALE_SET="${SCALE_SET}set BUBBLE_TEST_MIDI_PORTS=${BUBBLE_TEST_MIDI_PORTS}&& "; fi

target_of() { case "$1" in arm64) echo aarch64-pc-windows-msvc ;; *) echo x86_64-pc-windows-msvc ;; esac; }

build() {
    local arches
    arches=$(for pc in $PCS; do echo "${pc#*=}"; done | sort -u)
    for a in $arches; do
        echo "== building for Windows $a"
        PATH="/opt/homebrew/opt/llvm/bin:$PATH" \
            CARGO_PROFILE_RELEASE_INCREMENTAL=true CARGO_PROFILE_RELEASE_CODEGEN_UNITS=256 \
            cargo xwin build --release --locked -p bubble-ui --target "$(target_of "$a")" 2>&1 |
            grep -vE 'LNK4099|\.pdb|^ +\|?$' | tail -3
    done
    if [ -n "${BUBBLE_AUDIT_MAC:-}" ]; then
        echo "== building for this Mac"
        cargo build --release -p bubble-ui 2>&1 | tail -2
    fi
}

ssh_pc() { ssh -o ConnectTimeout=10 -o BatchMode=yes -o StrictHostKeyChecking=accept-new "$@"; }

run_pc() {
    local login="$1" arch="$2" host="${1#*@}"
    local exe="target/$(target_of "$arch")/release/BubbleWorks.exe"
    [ -f "$exe" ] || { echo "no build for $arch: run 'build' first" >&2; return 1; }
    echo "== $login ($arch)"
    if ssh_pc "$login" 'tasklist /nh' | grep -qiE '^(Bubble|BubbleWorks)\.exe'; then
        echo "   Bubble is running there: close it first (it would skew the numbers)" >&2
        return 1
    fi
    ssh_pc "$login" "if not exist $DIR mkdir $DIR" >/dev/null
    scp -q -o BatchMode=yes "$exe" "$login:/BubbleTest/BubbleAuditRun.exe"
    for r in $RENDERERS; do
        echo "   $r"
        local adir="$DIR\\audit\\$r"
        ssh_pc "$login" "if exist $adir rmdir /s /q $adir" >/dev/null 2>&1 || true
        # The whole PC's processor load and its busiest programs just before the run,
        # to explain numbers skewed by other work.
        local dest="$OUT/$host/$r"
        mkdir -p "$dest"
        ssh_pc "$login" "powershell -NoProfile -Command \"\$l = (Get-CimInstance Win32_Processor | Measure-Object LoadPercentage -Average).Average; 'load before run: ' + \$l + ' %'; Get-Process | Sort-Object CPU -Descending | Select-Object -First 8 Name, @{n='CPUs';e={[math]::Round(\$_.CPU,1)}} | Format-Table -HideTableHeaders | Out-String\"" \
            > "$dest/background.txt" 2>/dev/null || true
        # A task, because a program started over SSH alone would not reach the desktop.
        ssh_pc "$login" "powershell -NoProfile -Command \"\$a = New-ScheduledTaskAction -Execute 'cmd.exe' -Argument '/c ${SCALE_SET}set BUBBLE_RENDERER=$r&& set BUBBLE_AUDIT=$adir&& $DIR\\BubbleAuditRun.exe'; \$s = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries; \$p = New-ScheduledTaskPrincipal -UserId (whoami) -LogonType Interactive; Register-ScheduledTask -TaskName BubbleAudit -Action \$a -Settings \$s -Principal \$p -Force | Out-Null; Start-ScheduledTask -TaskName BubbleAudit\"" >/dev/null
        local waited=0
        until ssh_pc "$login" "if exist $adir\\results.json (exit 0) else (exit 1)" >/dev/null 2>&1; do
            sleep 5
            waited=$((waited + 5))
            if [ "$waited" -ge "$TIMEOUT" ]; then
                echo "   $r: no results after ${TIMEOUT}s (see its log)" >&2
                ssh_pc "$login" "taskkill /f /im BubbleAuditRun.exe >nul 2>&1 & exit /b 0"
                break
            fi
        done
        scp -q -o BatchMode=yes "$login:/BubbleTest/audit/$r/*.json" "$login:/BubbleTest/audit/$r/*.png" \
            "$login:/BubbleTest/audit/$r/bubble.log" "$dest/" 2>/dev/null || true
        sleep 3
    done
}

run_mac() {
    local exe="target/release/BubbleWorks"
    [ -x "$exe" ] || { echo "no Mac build: run 'build' with BUBBLE_AUDIT_MAC=1" >&2; return 1; }
    echo "== this Mac"
    for r in ${BUBBLE_AUDIT_MAC_RENDERERS:-femtovg skia wgpu}; do
        echo "   $r"
        local dest="$OUT/$(hostname -s)/$r"
        rm -rf "$dest"
        mkdir -p "$dest"
        BUBBLE_RENDERER="$r" BUBBLE_AUDIT="$PWD/$dest" perl -e 'alarm shift; exec @ARGV' "$TIMEOUT" "$exe" \
            >/dev/null 2>&1 || true
        rm -rf "$dest/home" "$dest/Audit Session"
    done
}

run() {
    mkdir -p "$OUT"
    for pc in $PCS; do
        run_pc "${pc%=*}" "${pc#*=}" || true
    done
    [ -n "${BUBBLE_AUDIT_MAC:-}" ] && run_mac
    echo "results in $OUT"
}

report() {
    local dir="${1:-$(ls -d dist/audit/*/ 2>/dev/null | sort | tail -1)}"
    python3 scripts/audit-report.py "$dir"
}

case "${1:-all}" in
build) build ;;
run) run ;;
report) report "${2:-}" ;;
all) build && run && report "$OUT" ;;
*) echo "unknown: $1" >&2; exit 2 ;;
esac
