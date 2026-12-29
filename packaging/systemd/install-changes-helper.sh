#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Seifelden Abdelmonem
# SPDX-License-Identifier: MIT OR Apache-2.0
#
# Installs the root helper `ams-changes` and allows it for the user who runs
# this with sudo:
#   cargo build --release --bin ams-changes
#   sudo packaging/systemd/install-changes-helper.sh [path/to/ams-changes]
#
# Safe to run again, and by each user of the machine in turn: it only adds the
# lines the allowlist is missing and never removes or rewrites anyone's rules.
# The helper itself answers each user only about folders that user owns.
set -euo pipefail

CONF=${AMS_CHANGES_CONF:-/etc/amalgam-search/changes.conf}
UNIT_DIR=/etc/systemd/system
DROPIN=$UNIT_DIR/ams-changes@.service.d/devices.conf
HERE=$(dirname "$(readlink -f "$0")")

# Appends LINE to FILE unless FILE already has exactly that line.
add_line() {
    grep -qxF -- "$2" "$1" 2>/dev/null || printf '%s\n' "$2" >>"$1"
}

# The systemd drop-in that lets the sandboxed helper read exactly the NTFS
# devices the allowlist names (the unit itself allows no device).
write_dropin() {
    mkdir -p "$(dirname "$DROPIN")"
    {
        echo "# Written by install-changes-helper.sh from $CONF; run it again after editing."
        echo "[Service]"
        awk '$1 == "ntfs" && NF >= 3 { print "DeviceAllow=" $3 " r" }' "$CONF"
    } >"$DROPIN"
}

main() {
    [[ $EUID -eq 0 ]] || { echo "run this with sudo" >&2; exit 1; }
    local user=${SUDO_USER:-}
    [[ -n $user && $user != root ]] || { echo "run this with sudo from your own account" >&2; exit 1; }
    local uid home
    uid=$(id -u "$user")
    home=$(getent passwd "$user" | cut -d: -f6)

    local binary=${1:-$HERE/../../target/release/ams-changes}
    [[ -x $binary ]] || { echo "$binary not found; build it with: cargo build --release --bin ams-changes" >&2; exit 1; }
    install -D -m 0755 -o root -g root "$binary" /usr/local/libexec/ams-changes
    install -m 0644 -o root -g root "$HERE/ams-changes.socket" "$HERE/ams-changes@.service" "$UNIT_DIR/"

    mkdir -p "$(dirname "$CONF")"
    if [[ ! -e $CONF ]]; then
        install -m 0644 -o root -g root /dev/null "$CONF"
        sed -n '1,3p' "$HERE/changes.conf.example" >"$CONF"
    fi
    add_line "$CONF" "uid $uid"

    if [[ $(findmnt -no FSTYPE -T "$home") == btrfs ]]; then
        add_line "$CONF" "btrfs $home"
    else
        echo "$home is not on btrfs: no btrfs rule added"
    fi

    # NTFS volumes, however they are mounted (ntfs3, ntfs, or ntfs-3g as fuseblk).
    local target source
    while read -r target source; do
        [[ $(blkid -o value -s TYPE "$source" 2>/dev/null) == ntfs ]] || continue
        if [[ $(stat -c %u "$target") != "$uid" ]]; then
            echo "skipping $target: it belongs to uid $(stat -c %u "$target"), not to $user"
            continue
        fi
        grep -qxF -- "ntfs $target $source" "$CONF" && continue
        local answer
        read -r -p "Let the helper read $source (mounted at $target) for $user? [y/N] " answer </dev/tty
        [[ $answer == [yY]* ]] && add_line "$CONF" "ntfs $target $source"
    done < <(findmnt -rn -t ntfs3,ntfs,fuseblk -o TARGET,SOURCE)

    write_dropin
    systemctl daemon-reload
    systemctl enable --now ams-changes.socket
    echo "Allowlist: $CONF"
    cat "$CONF"
}

# Tests source this file to call the functions without running main.
[[ ${BASH_SOURCE[0]} != "$0" ]] || main "$@"
