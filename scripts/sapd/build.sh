#!/bin/bash
# scripts/sapd/build.sh — build the sapd storefront-signing service for OneiOS.
#
# sapd is a small HTTP service on 127.0.0.1:8099 that makes the App Store's
# X-Apple-ActionSignature (Mescal/SAP) that the storefront/catalog/Today/Weather
# chain needs, by running Apple's x86-64 CoreFP (from a macOS 10.9 update) in
# the Unicorn emulator (docs/sapd.md). This is the OneiOS port of hakios's
# tools/sapd/build-ios.sh, written for this repo: Rust (tools/sapd), no Python,
# and **no Apple code in the repository** — the four pinned Apple files, the
# Unicorn build output and the built dylibs live only in the git-ignored OUT.
#
#   scripts/sapd/build.sh [--out DIR] [--host] [--ios] [--inject] [JOBS=N]
#
#   --out DIR   where the result goes (default out/sapd; OUT=/path overrides).
#               The layout is the reference's SAPD_DIR:
#                 DIR/sapd-ios              the signer (Mach-O arm64, ldid-signed)
#                 DIR/sapd-home/Library/Caches/ipatool/sap/apple-assets-v2/  the four Apple files
#                 DIR/lib/libhakios-mescal.dylib, libhakios-store.dylib      the inject libraries
#   --host      build the host sapd binary (tests, the asset fetch)  [default: on]
#   --ios       also build the aarch64-apple-ios sapd-ios binary
#   --inject    also build hakios's inject dylibs (needs the iOS SDK + ldid)
#   JOBS=N      compiles run in parallel (default: one per CPU)
#
# Prerequisites (checked with a clear message): cargo/rustc; clang + llvm tools
# in /usr/bin; cmake + ninja; curl; patch; sha256sum; for --ios/--inject the
# repo's iOS toolchain (scripts/ios/env.sh: SDK + ld64) and ldid; network the
# first time, for the Go-module-free crates, Unicorn's tarball and Apple's
# package server.
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
die() { echo "sapd-build: $*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

DO_HOST=1 DO_IOS=0 DO_INJECT=0
OUT=${OUT:-$ROOT/out/sapd}
JOBS=${JOBS:-$(nproc)}
UNICORN_SRC=${UNICORN_SRC:-$ROOT/out/unicorn-src}
UNICORN_SHA=ea8863f095a0136388694e5a6063afd9bb7650e30243dd6251af59c5ce5601f4
UNICORN_TARBALL=${UNICORN_TARBALL:-}
HAKIOS_INJECT_COMMIT=${HAKIOS_INJECT_COMMIT:-507298ae}

while [ $# -gt 0 ]; do
  case "$1" in
    --out) OUT=$2; shift 2 ;;
    --host) DO_HOST=1; shift ;;
    --no-host) DO_HOST=0; shift ;;
    --ios) DO_IOS=1; shift ;;
    --inject) DO_INJECT=1; shift ;;
    JOBS=*) JOBS=${1#JOBS=}; shift ;;
    --help|-h) sed -n '2,40p' "$0"; exit 0 ;;
    *) die "unknown option $1 (see the header)" ;;
  esac
done
mkdir -p "$OUT"

# ---------------------------------------------------------------------------
have cargo || die "no cargo (rustc/cargo needed; see docs/building.md)"
have clang || die "no clang in PATH"
have clang++ || die "no clang++ in PATH"
have llvm-ar || die "no llvm-ar in PATH"
have llvm-ranlib || die "no llvm-ranlib in PATH"
have cmake || die "no cmake in PATH"
have ninja || die "no ninja in PATH"
have curl || die "no curl in PATH"
have patch || die "no patch in PATH"
have sha256sum || die "no sha256sum in PATH"
have ldid || echo "sapd-build: warning: no ldid — iOS binaries will not be signed (needed on the phone)"

# ---------------------------------------------------------------------------
# 1. Unicorn 2.1.4.
#    - host: the official prebuilt `libunicorn.so.2` (manylinux wheel), SHA-256
#      pinned — the same library ipatool downloads for host runs. (A host cmake
#      build of Unicorn 2.1.4 segfaults on CoreFP; the prebuilt is what the
#      reference uses and what the host tests pass with.)
#    - ios: built from source by cmake for arm64-apple-ios, with ipatool's iOS
#      patch (tools/sapd/patches/unicorn-ios.patch, MIT, credited).
UNICORN_HOST_SHA=ddb196ec82b52e502c18e4a34478bf7b9f61c83c2ebaa95c74d8ded45a95da9c
UNICORN_HOST_WHEEL_SHA=9d6e6dea140560de4ebd8446661f7ef84a357d428c14a3ef09dacd306ec8c239

build_unicorn() {
  local target=$1           # host | ios
  if [ "$target" = host ]; then
    local dir=$ROOT/out/unicorn/host
    mkdir -p "$dir"
    if [ ! -f "$dir/libunicorn.so.2" ]; then
      local wheel=$ROOT/out/unicorn-host.whl
      curl -fL --retry 3 \
        "https://files.pythonhosted.org/packages/e7/df/ded5e3684c2d7600b30cc8a7530277b8cb36644a1a9d34cade7ebb45604c/unicorn-2.1.4-cp37-abi3-manylinux_2_17_x86_64.manylinux2014_x86_64.whl" \
        -o "$wheel"
      echo "$UNICORN_HOST_WHEEL_SHA  $wheel" | sha256sum -c - >/dev/null || die "Unicorn host wheel failed its SHA-256"
      rm -rf "$ROOT/out/unicorn-host-x" && mkdir -p "$ROOT/out/unicorn-host-x"
      unzip -q "$wheel" -d "$ROOT/out/unicorn-host-x"
      cp "$ROOT/out/unicorn-host-x/unicorn/lib/libunicorn.so.2" "$dir/libunicorn.so.2"
      ln -sf libunicorn.so.2 "$dir/libunicorn.so"
      rm -rf "$ROOT/out/unicorn-host-x" "$wheel"
    fi
    echo "$UNICORN_HOST_SHA  $dir/libunicorn.so.2" | sha256sum -c - >/dev/null || die "host libunicorn.so.2 failed its SHA-256"
    echo "sapd-build: Unicorn host library: $dir/libunicorn.so.2"
    return 0
  fi

  # ios: build from source with the iOS patch.
  local builddir=$ROOT/out/unicorn/$target
  local archflags=()
  if [ -n "${UNICORN_TARBALL:-}" ]; then
    cp "$UNICORN_TARBALL" "$ROOT/out/unicorn.tar.gz"
  elif [ ! -f "$ROOT/out/unicorn.tar.gz" ]; then
    mkdir -p "$ROOT/out"
    curl -fL --retry 3 https://github.com/unicorn-engine/unicorn/archive/refs/tags/2.1.4.tar.gz -o "$ROOT/out/unicorn.tar.gz"
  fi
  echo "$UNICORN_SHA  $ROOT/out/unicorn.tar.gz" | sha256sum -c - >/dev/null || die "Unicorn tarball failed its SHA-256"
  rm -rf "$UNICORN_SRC"
  mkdir -p "$UNICORN_SRC"
  tar -xzf "$ROOT/out/unicorn.tar.gz" -C "$UNICORN_SRC"
  patch -d "$UNICORN_SRC"/unicorn-2.1.4 -p1 < "$ROOT/tools/sapd/patches/unicorn-ios.patch"

  if [ "$target" = ios ]; then
    # shellcheck disable=SC1091
    . "$ROOT/scripts/ios/env.sh" || die "iOS toolchain missing (SDK/ld64): scripts/sapd/build.sh --ios needs it"
    # Unicorn's configure invokes the compiler directly; wrap clang like the reference.
    local wrap=$ROOT/out/unicorn/ios-bin
    mkdir -p "$wrap"
    local unicorn_min=${UNICORN_IOS_MIN:-16.5}
    for cc in clang clang++; do
      cat > "$wrap/$cc" <<EOF
#!/bin/sh
exec /usr/bin/$cc -target arm64-apple-ios${unicorn_min} -isysroot "\$IOS_SDK" -Qunused-arguments --ld-path="\$IOS_LD" "\$@"
EOF
      chmod +x "$wrap/$cc"
    done
    archflags=( -DCMAKE_SYSTEM_NAME=Darwin -DCMAKE_SYSTEM_PROCESSOR=arm64
      -DCMAKE_OSX_SYSROOT="$IOS_SDK" -DCMAKE_OSX_ARCHITECTURES=arm64
      -DCMAKE_OSX_DEPLOYMENT_TARGET="$unicorn_min"
      -DCMAKE_C_COMPILER="$wrap/clang" -DCMAKE_CXX_COMPILER="$wrap/clang++" )
  fi
  cmake -S "$UNICORN_SRC"/unicorn-2.1.4 -B "$builddir" -G Ninja \
    -DCMAKE_AR=/usr/bin/llvm-ar -DCMAKE_RANLIB=/usr/bin/llvm-ranlib \
    -DCMAKE_INSTALL_NAME_TOOL=/usr/bin/llvm-install-name-tool \
    -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF -DUNICORN_ARCH=x86 \
    -DUNICORN_BUILD_TESTS=OFF -DUNICORN_INSTALL=OFF "${archflags[@]}"
  cmake --build "$builddir" --parallel "$JOBS"
  test -f "$builddir/libunicorn.a" || die "Unicorn built without libunicorn.a"
  echo "sapd-build: Unicorn $target library: $builddir/libunicorn.a"
}

build_rust() {
  local target=$1  # host | ios
  if [ "$target" = host ]; then
    ( cd "$ROOT/tools/sapd" && SAPD_UNICORN_LIB="$ROOT/out/unicorn/host/libunicorn.so" \
      cargo build --release )
    cp "$ROOT/tools/sapd/target/release/sapd" "$OUT/sapd-host"
    echo "sapd-build: host sapd: $OUT/sapd-host"
  else
    rustup target list --installed 2>/dev/null | grep -q '^aarch64-apple-ios$' || rustup target add aarch64-apple-ios
    . "$ROOT/scripts/ios/env.sh" || die "iOS toolchain missing (SDK/ld64): scripts/sapd/build.sh --ios needs it"
    local wrap=$ROOT/out/unicorn/ios-bin
    CC_aarch64_apple_ios="$wrap/clang" CARGO_TARGET_AARCH64_APPLE_IOS_LINKER="$wrap/clang" \
      SAPD_UNICORN_LIB="$ROOT/out/unicorn/ios/libunicorn.a" \
      cargo build --release --target aarch64-apple-ios --manifest-path "$ROOT/tools/sapd/Cargo.toml"
    local bin=$ROOT/tools/sapd/target/aarch64-apple-ios/release/sapd
    if have ldid; then
      ldid -S"$ROOT/tools/sapd/sapd-ent.plist" "$bin"
      echo "sapd-build: sapd-ios signed with tools/sapd/sapd-ent.plist"
    else
      echo "sapd-build: warning: ldid missing — sapd-ios left unsigned"
    fi
    cp "$bin" "$OUT/sapd-ios"
    echo "sapd-build: sapd-ios: $OUT/sapd-ios"
  fi
}

fetch_assets() {
  # The four Apple files via the host sapd's `assets fetch` (Rust, no python).
  if [ "$DO_HOST" = 1 ]; then
    "$OUT/sapd-host" assets fetch "$OUT/sapd-home" || die "asset fetch failed"
  else
    ( cd "$ROOT/tools/sapd" && cargo run --release --bin sapd -- assets fetch "$OUT/sapd-home" ) || die "asset fetch failed"
  fi
}

build_inject() {
  # hakios's inject libraries (components/apple-id/src/inject_mescal.m,
  # inject_store.c, MIT, credited in docs/sapd.md): the Mescal signing hook the
  # store daemons load, and the store library with the STORE_CONF switches.
  . "$ROOT/scripts/ios/env.sh" || die "iOS toolchain missing (SDK/ld64): scripts/sapd/build.sh --inject needs it"
  have ldid || die "ldid missing: the inject dylibs must be signed"
  local work=$ROOT/out/sapd/inject-src
  rm -rf "$work"; mkdir -p "$work" "$OUT/lib"
  curl -fsSL --retry 3 "https://raw.githubusercontent.com/oosexgang/hakios-xnu-kernel/$HAKIOS_INJECT_COMMIT/components/apple-id/src/inject_mescal.m" -o "$work/inject_mescal.m"
  curl -fsSL --retry 3 "https://raw.githubusercontent.com/oosexgang/hakios-xnu-kernel/$HAKIOS_INJECT_COMMIT/components/apple-id/src/inject_store.c" -o "$work/inject_store.c"
  curl -fsSL --retry 3 "https://raw.githubusercontent.com/oosexgang/hakios-xnu-kernel/$HAKIOS_INJECT_COMMIT/components/apple-id/src/absinthe_bag.h" -o "$work/absinthe_bag.h" 2>/dev/null || true
  "$ROOT/scripts/ios/ios-clang" -dynamiclib -fobjc-arc -framework Foundation \
    "$work/inject_mescal.m" -o "$work/libhakios-mescal.dylib"
  "$ROOT/scripts/ios/ios-clang" -dynamiclib -framework Foundation -framework CoreFoundation "$work/inject_store.c" -o "$work/libhakios-store.dylib"
  ldid -S "$work/libhakios-mescal.dylib"
  ldid -S "$work/libhakios-store.dylib"
  cp "$work/libhakios-mescal.dylib" "$work/libhakios-store.dylib" "$OUT/lib/"
  echo "sapd-build: inject dylibs (hakios $HAKIOS_INJECT_COMMIT): $OUT/lib/"
}

# ---------------------------------------------------------------------------
echo "sapd-build: OUT=$OUT JOBS=$JOBS host=$DO_HOST ios=$DO_IOS inject=$DO_INJECT"
build_unicorn host
[ "$DO_IOS" = 1 ] && build_unicorn ios
[ "$DO_HOST" = 1 ] && build_rust host
[ "$DO_IOS" = 1 ] && build_rust ios
fetch_assets
[ "$DO_INJECT" = 1 ] && build_inject

cat <<EOF
sapd-build: done.
  sapd-ios       $OUT/sapd-ios        (the signer; stage with 'image sapd-patch')
  assets         $OUT/sapd-home/Library/Caches/ipatool/sap/apple-assets-v2/
  inject         $OUT/lib/            (libhakios-mescal.dylib, libhakios-store.dylib)
On the phone: oneios-init starts sapd from /private/var/oneios/sapd (docs/sapd.md).
EOF
