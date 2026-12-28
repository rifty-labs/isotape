#!/bin/sh
# apart.sh start <isotape-worker> <runs>: the starter in a process namespace of its own, but with the /proc of the outer one.
exec unshare --user --pid --fork "$2" "$@"
