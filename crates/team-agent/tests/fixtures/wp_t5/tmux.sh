#!/bin/sh
# One record per client; tabs delimit tokens (including arguments with spaces).
IFS='	'
args="$IFS$*$IFS"
action=forward
case "$args" in
    *"$IFS-S$IFS$FAULT$IFS"*)
        case "$args" in *"${IFS}list-sessions$IFS"*|*"${IFS}ls$IFS"*) action=denied ;; esac ;;
esac
printf '%s\t%s\n' "$action" "$*" >> "$TRACE"
if [ "$action" = denied ]; then
    printf 'tmux: %s: Permission denied\n' "$FAULT" >&2
    exit 1
fi
exec "$REAL_TMUX" "$@"
