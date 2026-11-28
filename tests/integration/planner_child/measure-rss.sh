#!/bin/sh
# The arguments specify the planner test subprocess command.
set -eu
case "$(uname -s)" in
    Darwin) exec /usr/bin/time -l "$@" ;;
    Linux)  exec /usr/bin/time -f 'planner child peak RSS: %M KiB' "$@" ;;
    *) exit 1 ;;
esac
