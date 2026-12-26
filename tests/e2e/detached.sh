#!/bin/sh

log_name=$1
shift
python3 /scenario.py "$@" > "/fixtures/$log_name.log" 2>&1
rc=$?
printf '%s\n' "$rc" > "/fixtures/$log_name.rc"
exit "$rc"
