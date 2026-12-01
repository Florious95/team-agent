#!/bin/sh
printf '%s\n' "$*" >> "$CTL/ps.log"
if [ "$#" = 4 ] && [ "$1" = -o ] && [ "$2" = pid=,ppid=,stat=,comm= ] && [ "$3" = -p ]; then
    printf '%s\n' "$4" >> "$CTL/batches"
    exec awk -v csv=",$4," 'index(csv, "," $1 ",")' "$CTL/table"
fi
case "$*" in
'-axo pid=,ppid=,stat=') printf '%s 0 %s\n' "$SEAT_PID" "${SEAT_STATE:-S}";;
'-axo pid=,ppid=') [ -z "$OWN_PID" ] || printf '%s 0\n' "$OWN_PID";;
"-p $OWN_PID -o stat=") [ -n "$OWN_PID" ] && exec /bin/ps "$@"; exit 1;;
*) [ -z "$SCAN_FAIL" ];;
esac
