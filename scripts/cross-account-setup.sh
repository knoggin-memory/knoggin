#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
#
# Makes what the cross-account tests need, the way "Keeping an agent away from your
# other memories" in docs/apps-and-keys.md does: a second OS account, knoggin-agent, and
# the key-only socket's folder for the calling account. Every step that needs root runs
# through sudo. CI only: it changes the machine's accounts.
#
# Usage: scripts/cross-account-setup.sh
set -eu

if [ "${CI:-}" != true ]; then
    echo "$0: this adds an OS account; it runs in CI only" >&2
    exit 2
fi

agent=knoggin-agent
owner=$(id -un)

case "$(uname -s)" in
    Darwin)
        # Without a password the account would open with an empty one: a random one that
        # nobody keeps, and no place on the login window.
        password=$(openssl rand -base64 24)
        sudo sysadminctl -addUser "$agent" -password "$password"
        sudo dscl . create "/Users/$agent" IsHidden 1
        sudo mkdir -p "/Library/Application Support/Knoggin/$owner"
        sudo chown "$owner" "/Library/Application Support/Knoggin/$owner"
        sudo chmod 755 "/Library/Application Support/Knoggin/$owner"
        # An empty password does not open it.
        if out=$(dscl . -authonly "$agent" "" 2>&1 </dev/null); then
            echo "$0: an empty password opens $agent" >&2
            exit 1
        fi
        case $out in
            *eDSAuthFailed*) ;;
            *) echo "$0: $out" >&2; exit 1 ;;
        esac
        ;;
    Linux)
        sudo useradd --create-home "$agent"
        sudo install -d -m 755 /var/lib/knoggin
        sudo install -d -o "$owner" -m 755 "/var/lib/knoggin/$owner"
        # The account has no password: it is locked.
        status=$(sudo passwd -S "$agent")
        case $status in
            "$agent L "*) ;;
            *) echo "$0: $status" >&2; exit 1 ;;
        esac
        ;;
    *)
        echo "$0: Linux and macOS only" >&2
        exit 2
        ;;
esac

# The account answers at once, as another user than the caller.
uid=$(sudo -n -u "$agent" id -u)
test "$uid" != "$(id -u)"
