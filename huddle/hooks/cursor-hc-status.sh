#!/bin/sh
# Cursor runs hooks in detached shells. Find the controlling terminal of the
# Cursor process in our ancestry and report to hc there, outside hook stdout.
[ -n "${HC_TERMINAL_ID:-}" ] || exit 0
case "$1" in idle|working|done|clear) ;; *) exit 1 ;; esac
pid=$PPID
while [ "$pid" -gt 1 ] 2>/dev/null; do
    set -- "$1" $(ps -p "$pid" -o ppid= -o tty=)
    [ "$#" -eq 3 ] || break
    case "$3" in
        ttys[0-9]*|pts/[0-9]*)
            [ -c "/dev/$3" ] || break
            printf '\033]7501;state=%s:app=cursor-agent\033\\' "$1" > "/dev/$3"
            break ;;
    esac
    pid=$2
done
