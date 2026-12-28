#!/usr/bin/env bash
# Run from an extracted, verified Plex Offline TV kit on the installer laptop.
set -euo pipefail
cd "$(dirname "$0")"
if [[ $# -gt 1 || ( $# == 1 && "$1" != --verify-only ) ]]; then
    echo 'Usage: bash install-tv.sh [--verify-only]' >&2
    exit 2
fi
sha256sum --strict -c SHA256SUMS
package=plex-offline-tv-unsigned.tpk
test -s "$package"
if [[ $(uname -m) == x86_64 && -f linux-x86_64/tizenforge ]]; then
    echo '73daa2b624233297cd3491858ff2fc09e28a393b0b5a0e3977a90bf563714ac6  linux-x86_64/tizenforge' | sha256sum -c -
    # USB media may be mounted noexec or lack Unix executable bits.
    work=$(mktemp -d)
    trap 'rm -f -- "$work/tizenforge"; rmdir -- "$work"' EXIT
    install -m 0755 linux-x86_64/tizenforge "$work/tizenforge"
    cli="$work/tizenforge"
else
    cli=$(command -v tizenforge) || { echo 'Install the TizenForge CLI for this laptop first.' >&2; exit 1; }
fi
"$cli" --version
if [[ ${1:-} == --verify-only ]]; then
    exit 0
fi
# The CLI uses the laptop's existing TV_SIGN_DIR or its development certificate.
# Never uninstall first. That would remove the TV's data and USB pairing.
"$cli" run "./$package"
