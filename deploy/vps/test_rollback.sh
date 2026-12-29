#!/usr/bin/env bash
# Run with bash deploy/vps/test_rollback.sh. No root or running service needed.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/deploy.sh"

root="$(mktemp -d)"
trap 'rm -rf -- "${root:?}"' EXIT
export TMPDIR="$root"
RELEASES_DIR="$root/releases"
CURRENT_LINK="$root/current"
PREVIOUS_LINK="$root/previous"
ENV_FILE="$root/server.env"
old="$RELEASES_DIR/old"
mkdir -p "$old"
printf '#!/bin/sh\n' > "$old/$SERVICE_NAME"
chmod +x "$old/$SERVICE_NAME"
atomic_swap_symlink "$old" "$CURRENT_LINK"

require_root() { :; }
install_systemd_unit() { :; }
sleep() { :; }
systemctl() {
    [[ "$2" == "$SERVICE_NAME" ]] || return 1
    local release
    release="$(readlink -f "$CURRENT_LINK")"
    if [[ "$release" != "$old" ]]; then
        [[ "$1" == restart ]] || return 1
        # systemd accepts the new binary, which repeatedly exits before /healthz.
        touch "$root/limited"
        return 0
    fi
    case "$1" in
        reset-failed) rm -f "$root/limited" ;;
        restart)
            [[ ! -f "$root/limited" && ! -f "$root/broken" ]] || return 1
            touch "$root/running"
            ;;
        *) return 1 ;;
    esac
}
curl() {
    [[ -f "$root/running" ]] || return 1
    printf '{"status":"ok"}\n'
}

# A failed upgrade must return failure even when the old release is healthy.
if (cmd_upgrade "$old/$SERVICE_NAME" "" "" "" "" 18921) 2>"$root/log"; then
    die "failed upgrade reported success"
fi
grep -q 'Automatic rollback succeeded' "$root/log"
[[ "$(readlink -f "$CURRENT_LINK")" == "$old" && -f "$root/running" ]]

prepare_manual() {
    mkdir -p "$RELEASES_DIR/bad"
    atomic_swap_symlink "$RELEASES_DIR/bad" "$CURRENT_LINK"
    atomic_swap_symlink "$old" "$PREVIOUS_LINK"
    rm -f "$root/running"
    touch "$root/limited"
}
prepare_manual
cmd_rollback 18921
[[ -f "$root/running" && "$(readlink -f "$PREVIOUS_LINK")" == "$RELEASES_DIR/bad" ]]

prepare_manual
touch "$root/broken"
if (cmd_rollback 18921) 2>"$root/log"; then
    die "failed restart reported success"
fi
grep -q 'Rollback could not restart' "$root/log"
echo 'Rollback checks passed'
