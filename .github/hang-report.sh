#!/usr/bin/env bash
# Background watchdog for CI. If the tests are still running after the given
# number of seconds, print where every lazy-rspec and ruby process is stuck,
# so a hang leaves evidence in the log instead of only a timeout.
#
#   .github/hang-report.sh SECONDS &

sleep "$1"
echo "::group::Hang report after $1 seconds"
uname -r
echo "--- process tree"
ps -eo pid,ppid,stat,etime,wchan:32,args --forest | grep -E "lazy-rspec|ruby|cargo|[t]arget/" | grep -v hang-report || true

for pid in $(pgrep -f "lazy-rspec|ruby" || true); do
  [ -d "/proc/$pid" ] || continue
  echo
  echo "=== pid $pid: $(tr '\0' ' ' < "/proc/$pid/cmdline" | cut -c1-160)"
  grep -E "^(State|PPid|Threads|Seccomp|SigPnd|ShdPnd|SigBlk|SigCgt)" "/proc/$pid/status" || true
  for task in /proc/"$pid"/task/*; do
    tid=${task##*/}
    echo "--- thread $tid: state $(awk '{print $3}' "$task/stat" 2>/dev/null), syscall $(sudo cat "$task/syscall" 2>/dev/null)"
    sudo cat "$task/stack" 2>/dev/null | head -12 || true
  done
  echo "--- open files"
  sudo ls -l "/proc/$pid/fd" 2>/dev/null | awk '{print $9, $10, $11}' | head -30 || true
done

echo
echo "--- two seconds of syscalls from each lazy-rspec supervisor"
for pid in $(pgrep -x lazy-rspec || true); do
  sudo timeout 2 strace -f -tt -p "$pid" 2>&1 | head -40 || true
done
echo "::endgroup::"
