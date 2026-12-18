#!/bin/sh
# Hold only the real spawn reply. If the provider or handshake itself waits
# for publication, release the launcher without requiring the reply first.
"$HOME/real-tmux" "$@" || exit $?
for arg do
    case "$arg" in
        new-window|new-session)
            [ -e "$HOME/armed" ] && [ ! -e "$HOME/defer" ] || exit 0
            touch "$HOME/held"
            i=0
            while [ "$i" -lt 50 ]; do
                if [ -e "$HOME/listed" ]; then touch "$HOME/early"; break; fi
                i=$((i+1)); sleep .02
            done
            break;;
    esac
done
