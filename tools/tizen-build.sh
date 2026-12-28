#!/usr/bin/env bash
# Build only the TV and the core. Keep the Windows/Android manifests, lockfiles,
# credentials and local changes outside the Nix source tree.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
mode=${1:-build}
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
mkdir "$stage/tizen"
cp Cargo.toml build.rs "$stage/"
cp -R src assets "$stage/"
cp tizen/{flake.nix,flake.lock,Cargo.lock} "$stage/"
if [[ -n "${RELEASE_VERSION:-}" ]]; then
    grep -Fxq "version = \"$RELEASE_VERSION\"" tizen/Cargo.toml || { echo "TV version mismatch" >&2; exit 1; }
    printf 'v%s' "$RELEASE_VERSION" > "$stage/release-tag"
fi
cp -R tizen/{Cargo.toml,build.rs,src,ui,icon.png} "$stage/tizen/"
mkdir "$stage/tizen/runtime"
cp tizen/runtime/{default.nix,NOTICE,resolve.py} "$stage/tizen/runtime/"

# nativeApp needs all path dependencies in the same workspace. The TV pins
# Slint and TizenForge separately so desktop Cargo never needs the TV SDK.
sed -i '/^\[profile.release\]/,$d' "$stage/Cargo.toml"
sed -n '/^\[profile.release\]/,$p' "$stage/tizen/Cargo.toml" >> "$stage/Cargo.toml"
sed -i '/^\[profile.release\]/,$d' "$stage/tizen/Cargo.toml"
printf '\n[workspace]\nmembers = ["tizen"]\nresolver = "2"\n' >> "$stage/Cargo.toml"
# git on Windows may have checked out shell scripts and manifests with CRLF.
find "$stage" -type f \( -name '*.rs' -o -name '*.slint' -o -name '*.toml' \) -exec sed -i 's/\r$//' {} +
nixcmd=(nix --extra-experimental-features 'nix-command flakes')
case "$mode" in
  build)
    mkdir -p dist
    out=$("${nixcmd[@]}" build "path:$stage" --no-update-lock-file --no-link --print-out-paths)
    # Store outputs are read-only. A normal copy would make the next build fail.
    install -m 0644 "$out/app.plexoffline.tv.tpk" dist/plex-offline-tv-unsigned.tpk
    echo "$root/dist/plex-offline-tv-unsigned.tpk"
    ;;
  test) "${nixcmd[@]}" build "path:$stage#checks.x86_64-linux.tests" --no-update-lock-file --no-link -L ;;
  smoke)
    # Check the files from the actual unsigned package using the pinned SDK.
    python3 tools/tizen-package.py
    work=$(mktemp -d)
    trap 'rm -rf -- "$work" "$stage"' EXIT
    mkdir "$work/data"
    unzip -q dist/plex-offline-tv-unsigned.tpk 'bin/libtfloader.so' 'res/app/video/*' -d "$work/app"
    cp android/gen/android/app/src/androidTest/assets/{pattern.mp4,silence.m4a} "$work/"
    cp tizen/runtime/smoke.rs "$work/"
    "${nixcmd[@]}" print-dev-env "path:$stage" --no-update-lock-file > "$work/sdk.env"
    bash -ec '
      cd "$1"
      source sdk.env
      tv-cc -DSTART=1 -rdynamic -O1 "$TV_TEST_HOST" -o host -Wl,--no-as-needed -lgcc_s -ldl
      rustc --edition 2024 --target "$CARGO_BUILD_TARGET" --crate-type cdylib -C panic=abort \
        -C linker="$CARGO_TARGET_ARMV5TE_UNKNOWN_LINUX_GNUEABI_LINKER" \
        $CARGO_TARGET_ARMV5TE_UNKNOWN_LINUX_GNUEABI_RUSTFLAGS smoke.rs -o app/res/app/libsmoke.so
      # The TV .NET host already supplies libgcc_s. Provide it to the C test host too.
      timeout 150 $CARGO_TARGET_ARMV5TE_UNKNOWN_LINUX_GNUEABI_RUNNER -E LD_PRELOAD=libgcc_s.so.1 \
        ./host "$PWD/app/bin/libtfloader.so" "$PWD/app" "$PWD/data" libsmoke.so > check.json
    ' video-test "$work"
    python3 - "$work/check.json" <<'PY'
import json, sys
with open(sys.argv[1]) as source:
    info = json.load(source)
if info["version"] != "2026.12.12" or not info["quickjs"] or not info["roots"]:
    sys.exit("Invalid ARM video runtime")
print("ARM video runtime OK", info)
PY
    ffmpeg -v error -nostdin -xerror -i "$work/merged.mp4" -map 0:v:0 -map 0:a:0 -f null -
    echo "ARM FFmpeg produced a decodable MP4 with both tracks"
    ;;
  *) echo "Usage: bash tools/tizen-build.sh [build|test|smoke]" >&2; exit 2 ;;
esac
