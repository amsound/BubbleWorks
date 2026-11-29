#!/bin/bash
# Builds Bubble natively on a Windows test PC, from this checkout as it is now
# (committed or not), and installs it there as C:\BubbleTest\BubbleNext.exe.
#   BUBBLE_TEST_PC=user@host scripts/pc-build.sh [build|test|both|wait]
# "build" (the default) builds and installs; "test" runs the workspace tests on the PC;
# "both" does both; "wait" waits for a run already started and prints its result.
# The PC needs the OpenSSH server, this Mac's key, Rust (rustup) and the Visual Studio C++
# Build Tools. Only files git tracks or would track are copied, so local-only folders never
# leave this Mac. The PC keeps its build cache in C:\BubbleBuild\target, so later builds are
# incremental. The build runs as a scheduled task on the PC (a program started over SSH
# ends when the connection does), logging to C:\BubbleBuild\run.log.
set -euo pipefail
cd "$(dirname "$0")/.."
PC="${BUBBLE_TEST_PC:?set BUBBLE_TEST_PC=user@host}"
SSH=(ssh -o ConnectTimeout=10 -o StrictHostKeyChecking=accept-new -o BatchMode=yes "$PC")
WHAT="${1:-build}"
WAIT_MIN="${BUBBLE_PC_WAIT_MIN:-9}"

sync() {
    local tar
    tar="$(mktemp -t bubble-src).tar"
    git ls-files -co --exclude-standard -z | COPYFILE_DISABLE=1 tar -cf "$tar" --null -T -
    "${SSH[@]}" 'if not exist C:\BubbleBuild mkdir C:\BubbleBuild'
    scp -q -o BatchMode=yes "$tar" "$PC:/BubbleBuild/src.tar"
    rm -f "$tar"
    # A fresh copy each time, so files deleted here do not linger there.
    "${SSH[@]}" '(if exist C:\BubbleBuild\src rmdir /s /q C:\BubbleBuild\src) & mkdir C:\BubbleBuild\src && tar -xf C:\BubbleBuild\src.tar -C C:\BubbleBuild\src && del C:\BubbleBuild\src.tar'
}

start() {
    local build='' test=''
    [[ $WHAT == build || $WHAT == both ]] && build='cargo build --release --locked -p bubble-ui || goto done
if not exist C:\BubbleTest mkdir C:\BubbleTest
copy /y C:\BubbleBuild\target\release\BubbleWorks.exe C:\BubbleTest\BubbleNext.exe && echo installed C:\BubbleTest\BubbleNext.exe'
    [[ $WHAT == test || $WHAT == both ]] && test='cargo test --locked --workspace'
    printf '%s\r\n' '@echo off' 'cd /d C:\BubbleBuild\src' \
        'set CARGO_TARGET_DIR=C:\BubbleBuild\target' 'set PATH=%USERPROFILE%\.cargo\bin;%PATH%' \
        "$build" "$test" ':done' 'echo exit %ERRORLEVEL%' 'echo finished> C:\BubbleBuild\run.done' \
        >/tmp/bubble-run.cmd
    "${SSH[@]}" 'del /q C:\BubbleBuild\run.done C:\BubbleBuild\run.log 2>nul & exit /b 0'
    scp -q -o BatchMode=yes /tmp/bubble-run.cmd "$PC:/BubbleBuild/run-inner.cmd"
    rm -f /tmp/bubble-run.cmd
    printf '%s\r\n' '@call C:\BubbleBuild\run-inner.cmd > C:\BubbleBuild\run.log 2>&1' >/tmp/bubble-run.cmd
    scp -q -o BatchMode=yes /tmp/bubble-run.cmd "$PC:/BubbleBuild/run.cmd"
    rm -f /tmp/bubble-run.cmd
    "${SSH[@]}" 'schtasks /create /f /tn BubbleBuild /sc once /st 23:59 /rl highest /tr C:\BubbleBuild\run.cmd >nul && powershell -NoProfile -Command "$s=(Get-ScheduledTask BubbleBuild).Settings; $s.DisallowStartIfOnBatteries=$false; $s.StopIfGoingOnBatteries=$false; $s.ExecutionTimeLimit=\"PT2H\"; Set-ScheduledTask -TaskName BubbleBuild -Settings $s | Out-Null; Start-ScheduledTask BubbleBuild"'
    echo "started on $PC"
}

wait_done() {
    local i
    for ((i = 0; i < WAIT_MIN * 4; i++)); do
        if "${SSH[@]}" 'if exist C:\BubbleBuild\run.done (exit /b 0) else (exit /b 1)'; then
            "${SSH[@]}" 'type C:\BubbleBuild\run.log' | tr -d '\r' |
                grep -E '^(test result|installed|exit |error|warning: unused)|FAILED|panicked|^failures|Finished' | sort | uniq -c
            return 0
        fi
        sleep 15
    done
    echo "still running on $PC (scripts/pc-build.sh wait to keep waiting)"
}

case "$WHAT" in
build | test | both) sync && start && wait_done ;;
wait) wait_done ;;
*) echo "unknown: $WHAT" >&2; exit 2 ;;
esac
