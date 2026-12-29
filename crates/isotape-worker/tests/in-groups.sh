#!/bin/sh
# Runs a program where it may make memory groups: in a group below one that it may divide, as with `DelegateSubgroup=` of
# systemd. For the tests in tests/starter/groups.rs:
#
#   cargo test -p isotape-worker --test starter --no-run
#   systemd-run --user --scope -p Delegate=yes crates/isotape-worker/tests/in-groups.sh target/debug/deps/starter-<hash> --ignored groups::
#
# All processes that are in its group go into a new one below it, and back when the program has ended.
set -eu
top=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)
move() {
  while read -r process; do
    echo "$process" > "$2/cgroup.procs" 2>/dev/null || [ ! -e "/proc/$process" ] || exit 1
  done < "$1/cgroup.procs"
}
mkdir "$top/tests"
move "$top" "$top/tests"
code=0
"$@" || code=$?
echo '-memory -pids' > "$top/cgroup.subtree_control" || true
move "$top/tests" "$top"
rmdir "$top/tests" || true
exit "$code"
