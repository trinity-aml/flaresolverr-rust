#!/usr/bin/env bash
# Build static binaries for every platform on a Linux x86_64 host, into dist/.
# Usage: ./build-all.sh [PLATFORM...], for example ./build-all.sh linux-arm64 windows-amd64
#        ./build-all.sh --list    print every platform and its Rust target
#        VERSION=1.2.3 ./build-all.sh
# Needs cargo-zigbuild, zig and the Rust targets (rustup target add ...).
# Platforms whose target is not installed are skipped.
set -euo pipefail
cd "$(dirname "$0")"

PLATFORMS=(
    'linux-amd64 x86_64-unknown-linux-musl'
    'linux-arm64 aarch64-unknown-linux-musl'
    'linux-arm armv7-unknown-linux-musleabihf'
    'linux-386 i686-unknown-linux-musl'
    'darwin-amd64 x86_64-apple-darwin'
    'darwin-arm64 aarch64-apple-darwin'
    'windows-amd64 x86_64-pc-windows-gnu'
    'windows-arm64 aarch64-pc-windows-gnullvm'
    'windows-386 i686-pc-windows-gnu'
    'freebsd-amd64 x86_64-unknown-freebsd'
    'freebsd-arm64 aarch64-unknown-freebsd'
)
OUT=dist
WORK=target/platforms
export ZIG="${ZIG:-$(command -v zig || echo "$HOME/.local/opt/zig-0.17.1/zig")}"
export CARGO_ZIGBUILD_ZIG_PATH="$ZIG"
export MACOSX_DEPLOYMENT_TARGET=11.0

build() {
    local name=$1 target=$2 suffix=''
    [[ $name != windows-* ]] || suffix=.exe
    # A directory for each target, so that they can be built at the same time.
    CARGO_TARGET_DIR="$WORK/$target" CARGO_BUILD_JOBS="${JOBS:-4}" \
        cargo zigbuild --release --locked --bin flaresolverr --target "$target"
    install -m 755 "$WORK/$target/$target/release/flaresolverr$suffix" "$OUT/flaresolverr-$name$suffix"
}

if [[ ${1:-} == --list ]]; then
    printf '%s\n' "${PLATFORMS[@]}"
    exit
fi
mkdir -p "$OUT" "$WORK/log"
if [[ ${1:-} == --one ]]; then
    shift
    if build "$@" > "$WORK/log/$1.log" 2>&1; then
        echo "ok      $1"
    else
        echo "FAILED  $1, see $WORK/log/$1.log"
        exit 1
    fi
    exit
fi

installed=$(rustup target list --installed)
selected=()
known=0
for platform in "${PLATFORMS[@]}"; do
    read -r name target <<< "$platform"
    [[ $# == 0 || " $* " == *" $name "* ]] || continue
    known=1
    if grep -qx "$target" <<< "$installed"; then
        selected+=("$platform")
        rm -f "$OUT/flaresolverr-$name" "$OUT/flaresolverr-$name.exe"
    else
        echo "skipped $name: rustup target add $target"
    fi
done
[[ $known == 1 ]] || { echo "unknown platform: $*" >&2; exit 2; }
[[ ${#selected[@]} -gt 0 ]] || exit 1
cargo fetch --locked
status=0
printf '%s\n' "${selected[@]}" | xargs -P "${PARALLEL:-3}" -L 1 "$PWD/build-all.sh" --one || status=1
(cd "$OUT" && sha256sum flaresolverr-* > SHA256SUMS)
exit "$status"
