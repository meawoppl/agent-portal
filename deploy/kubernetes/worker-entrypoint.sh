#!/bin/sh
# Worker pod entrypoint: install the owner's provider logins, then run
# `agent-portal` with the controller's arguments.
#
# An operator may provision the owner's logins as Secret
# portal-provider-<user-id>, mounted read-only at /var/run/portal-provider.
# Each one is copied into the workspace home only when that file is absent
# there, so a login made or refreshed inside a session is never overwritten.
set -eu
umask 077

provider=/var/run/portal-provider

install_login() {
    src="$provider/$1"
    dest="$2"
    # A dangling symlink is "absent" to -e; never write through one.
    if [ -f "$src" ] && [ ! -e "$dest" ] && [ ! -L "$dest" ]; then
        mkdir -p "$(dirname "$dest")"
        cp "$src" "$dest"
        chmod 600 "$dest"
    fi
}

install_login claude-credentials.json "$HOME/.claude/.credentials.json"
install_login codex-auth.json "$HOME/.codex/auth.json"

exec /usr/local/bin/agent-portal "$@"
