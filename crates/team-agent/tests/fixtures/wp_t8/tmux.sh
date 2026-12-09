#!/bin/sh
# Only the three fixture endpoints exist. No fallback to a host tmux.
printf '%s\n' "$*" >> "$CTL/tmux.log"
case "$1:$2" in
-L:a|-L:b|-L:c) ep=$2;;
-S:"$TMUX_TMPDIR/tmux-$FIX_UID/a") ep=a;;
*) exit 1;;
esac
shift 2
fmt=$(printf '#{session_name}\t#{window_name}\t#{pane_id}\t#{pane_pid}\t#{pane_current_command}')
if [ "$#" = 4 ] && [ "$1" = list-panes ] && [ "$2" = -a ] && [ "$3" = -F ] && [ "$4" = "$fmt" ]; then
    printf '%s\n' "$ep" >> "$CTL/lists"
    exec /bin/cat "$CTL/panes.$ep"
fi
case "$1:$2:$3" in
has-session:-t:crew|has-session:-t:=crew:) exit 0;;
list-panes:-a:-F)
    case "$4" in *'__TA_FIELD__'*) printf '%%1__TA_FIELD__crew__TA_FIELD__0__TA_FIELD__work__TA_FIELD__0__TA_FIELD__tty1__TA_FIELD__sh__TA_FIELD__1__TA_FIELD__workspace__TA_FIELD__1__TA_FIELD__0__TA_FIELD__%s__TA_FIELD__nonce\n' "$SEAT_PID"; exit 0;; esac;;
esac
case "$1" in
display-message)
    case "$*" in
    *'#{pane_in_mode}') printf '0\n'; exit 0;;
    *'#{pane_dead}|#{pane_pid}|'*) [ "$3" = -t ] && [ "$4" = %1 ] || exit 1; printf '0|%s|%s|a|\n' "$SEAT_PID" "$SEAT_PID"; exit 0;;
    esac;;
capture-pane) printf '> \n'; exit 0;;
esac
exit 1
