#!/bin/bash
# Build the hosted OneiOS XNU: the kernel of kernel/build-linux.sh plus the hosted machine layer
# (kernel/patches/oneios-hosted), which runs as a Linux process under xnuhost instead of at EL1.
#   scripts/bg.sh kernel-hosted env HOSTED_OUT=<name> kernel/build-hosted.sh
#   XNU_FILESET_REFERENCE=1 ...  also the RELEASE reference of the prelink -> out/kernel/current-hosted*/reference.macho
#   ONEIOS_OS_PROFILE=ios-27.2.1-24B156 ...  the kernel for iOS 27.2.1 (default ios-27.0.1-24A446): the board archives
#             bind that build's original classes (<Class>-<build>-v54.json; kernel/prelink/README.md "Another build")
# Linux (x86_64 or arm64): the host's clang and xnu-linux-toolchain (kernel/linux/), as kernel/build-linux.sh.
# macOS: Xcode's clang and iphoneos SDK, as kernel/build-macos.sh (Xcode of pins.sh; ALLOW_XCODE=1 accepts another,
# XCODE_APP=... another place). Same series, archives and output on both.
# Both need Rust (cargo) for tools/oneios-tool, which builds the board's archives (`oneios-tool kernel gen NAME`); it is
# built when missing or stale (ONEIOS_TOOL=PATH: that binary instead).
# Output: out/kernel/current-hosted*/xnu.macho (the sealed, fixed-up link of
# out/kernel-hosted*/unixnu/oneios/<os profile>/oneios_hosted), its build record xnu.macho.build.json and series.txt
# (`oneios-tool kernel build-record finish --kernel`: the record of that final file, the one kernel/publish.sh
# --hosted NAME packs), and with ONEIOS_CRYPTO=source xnu.macho.crypto-hmac.json (the seal's report).
# The VM kernel's build (build-linux.sh, out/kernel/current) is not touched:
# this one has its own output root and its own copy of the device repository (out/hosted-device: kernel/device as committed, with
# the hosted series added to the board's patch series), so the two never share a work tree.
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
HOST=$(uname -s)
case "$HOST" in Linux|Darwin) ;; *) echo "build-hosted: Linux or macOS only" >&2; exit 1 ;; esac
# HOSTED_OUT=NAME: a second, independent work tree and output (out/kernel-hosted-NAME, out/hosted-device-NAME,
# out/kernel/current-hosted-NAME), so that several people can build and edit at once. The default tree is the lead's.
# It must be named: HOSTED_OUT=lead is the default tree (out/kernel-hosted, out/kernel/current-hosted), which is the
# lead's; a build with no name once rebuilt that tree under its owner.
[ -n "${HOSTED_OUT:-}" ] || { echo "build-hosted: set HOSTED_OUT=<your name> (your own work tree; 'lead' is the lead's)" >&2; exit 2; }
[ "$HOSTED_OUT" != lead ] || HOSTED_OUT=
SUFFIX=${HOSTED_OUT:+-$HOSTED_OUT}
export KERNEL_OUT=$ROOT/out/kernel-hosted$SUFFIX KERNEL_DEFCONFIG=oneios_hosted_defconfig
. "$ROOT/kernel/lib/stage.sh"
. "$ROOT/kernel/lib/host.sh"
JOBS=${JOBS:-$(host_jobs)}
T0=$(date +%s)
if [ "$HOST" = Linux ]; then
  TOOLCHAIN=${XNU_LINUX_PREFIX:-$ROOT/out/toolchain}
  # The layout installs UniXNU's pinned Linux shims (external/Droid-VM-UniXNU/scripts/linux): a clean checkout has no
  # external/ yet, so the pin comes first (stage_sources fetches the others below; "at the pin" when it is there).
  # Found on a clean Linux checkout (YMGPwcca/OneiOS 5d5ed36b): the layout ran before any fetch and failed.
  "$ROOT/kernel/fetch.sh" Droid-VM-UniXNU
  "$ROOT/kernel/linux/setup-toolchain.sh"
  # made again when stale (older than the layout script or the clang wrapper), or when its ld link is broken (a layout
  # written from a worktree that is gone, 2026-11-25)
  [ -x "$TOOLCHAIN/unixnu/CommandLineTools/usr/bin/xnu-host-cc" ] && [ -x "$TOOLCHAIN/unixnu/CommandLineTools/usr/bin/ld" ] &&
    [ "$TOOLCHAIN/unixnu" -nt "$ROOT/kernel/linux/unixnu-layout.sh" ] &&
    [ "$TOOLCHAIN/unixnu" -nt "$ROOT/kernel/linux/clang-wrapper" ] || "$ROOT/kernel/linux/unixnu-layout.sh"
else
  xcode_setup build-hosted
fi
stage_sources

# The device repository of this build: the committed one, the hosted defconfig, and the hosted series last.
# (two levels below the repository, as kernel/device is: the board's archive script finds drivers/ from there)
DEVICE=$ROOT/out/hosted-device$SUFFIX
# The archive scripts take their sources (drivers/, kernel/patches/oneios-hosted/*) from this checkout, named here:
# found from DEVICE's resolved path they came from another checkout whenever out/ is a link into it (a worktree
# whose out/ points at the shared checkout built that checkout's older drivers/ into its kernel: no touch).
export ONEIOS_REPO=$ROOT
rm -rf "$DEVICE"; mkdir -p "$DEVICE"
git -C "$ROOT" archive HEAD kernel/device | tar -x -C "$DEVICE" --strip-components=2
# The OS profile of this build (ONEIOS_OS_PROFILE, kernel/lib/stage.sh; the committed board.toml names 24A446's):
# UniXNU's driver builds that profile, and the board archives take the original classes' records of its build.
sed_i "s#^os_profile = \".*\"#os_profile = \"$OS_PROFILE\"#" "$DEVICE/board.toml"
grep -q "^os_profile = \"$OS_PROFILE\"$" "$DEVICE/board.toml" || { echo "build-hosted: could not set os_profile in $DEVICE/board.toml" >&2; exit 1; }
cp "$ROOT/kernel/device/configs/oneios_hosted_defconfig" "$DEVICE/configs/"
sed_i "s#^\.\./\.\./\.\./\.\./external/#$ROOT/external/#" "$DEVICE/patches/xnu-12377/series"
# oneios-tool (kernel/lib/stage.sh: built when missing or stale, on PATH for UniXNU's driver) makes this build's two
# edits of the device copy: the hosted series last in board.toml's patch_series (`kernel hosted-series`), and below
# the archives and the defconfig (`kernel hosted-archives`). Inline Python until 2026-11-21: the same text.
stage_tool
"$ONEIOS_TOOL" kernel hosted-series "$DEVICE/board.toml" "${HOSTED_SERIES:-$ROOT/kernel/patches/oneios-hosted/series}"
# The board archives of this build only, each one more entry of board.toml's [kernel] archives, built between the two
# kernel passes by `oneios-tool kernel gen NAME` (tools/oneios-tool/crates/oneios-kernel; the sources stay in
# kernel/patches/oneios-hosted/NAME). In the order they are built:
#   storage   The disks (0004-root-mount-launchd.patch): OneiOSHostedDisk and the source IOBlockStorageDevice,
#             force-loaded by the hosted defconfig. Before the board's own entry, which is the last of the committed list.
#   board     The committed entry: drivers/ and Droid-VM's cpufreq.
#   aes       Software AES (0008-software-aes.patch): UniXNU's NativeAES under the collection's IOAESAccelerator.
#             AppleImage4's start waits for it.
#   keystore  The key store (0022-keystore.patch): UniXNU's AppleKeyStoreState with OneiOS's class keys and software
#             key wrap. launchd and MobileKeyBag look for the AppleKeyStore service; the collection's AppleSEPKeyStore
#             is left out (no Secure Enclave).
#   fairplay  The FairPlayIOKit bridge (0118-fairplayiokit.patch): the software IOService of class FairPlayIOKit
#             (default off, oneios-fairplay=1). The real kext is FORCE_OUT; without a service fairplayd hangs
#             lockdownd and the apps behind it (droidvm; docs/userland.md 4a). Not the real FairPlay.
#   net       The Wi-Fi, en0 (no numbered patch: oneios_drivers_start calls oneios_net_start): the Wi-Fi controller and
#             interface under the collection's original IOEthernetController and IOEthernetInterface
#             (IONetworking-24A446-v54.json is their layout; the collection keeps Apple's IONetworkingFamily), their
#             station xnuhost's Wi-Fi bridge, and UniXNU-droidvm's virtio-net transport from xnuhost's /arm-io/net
#             (README.md in the patch folder).
#   hid       Touch, buttons and the light sensor (no numbered patch: oneios_drivers_start calls
#             oneios_hid_input_start): UniXNU's NativeHidInput and OneiOSALSDevice under the collection's original
#             IOHIDDevice (kernel/patches/oneios-hosted/hid/OriginalHidDeviceABI.h is its layout), fed by
#             UniXNU-droidvm's virtio-input transport from xnuhost's input device. backboardd takes touches from its
#             Digitizer service.
#   audio     The speaker and the microphone (no numbered patch: oneios_drivers_start calls oneios_audio_start):
#             UniXNU-droidvm's virtio-snd transport and its two IOAudio2Devices from xnuhost's /arm-io/virtio-snd.
#   codec     The video encoder and decoder (no numbered patch: oneios_drivers_start calls oneios_codec_start, which
#             has a weak default for a kernel without this archive): UniXNU-droidvm's virtio-media transport from
#             xnuhost's /arm-io/virtio-media-0 (encoder=auto) and its AppleVideoToolboxParavirtualizationDriver, iOS's
#             own paravirtualized VideoToolbox codecs (README.md in the patch folder; docs/hardware.md 7g).
#   gpu       The GPU (0005-gpu-3d.patch): Droid-VM's virtio-gpu 3D driver, force-loaded like the board's others.
#   display   The display (0020-display.patch): UniXNU's NativeMobileDisplay under the collection's
#             IOMobileFramebufferLegacy, with Droid-VM's probe and virtio-gpu scanout client.
#             CONFIG_XNU_NATIVE_LEGACY_DISPLAY makes UniXNU's build link
#             build/native-legacy-display/libNativeLegacyDisplay.late.a and compile bsd_init's two calls into it.
#             After the GPU's archive (the last): the scanout client uses that archive's transport.
#
# UniXNU's driver runs an archive entry that is not a script as a command, in the build tree: stage_tool (above;
# kernel/lib/stage.sh) built or found oneios-tool and put it on PATH under that name. The generators were Python
# scripts until 2026-11-13 (build-oneios-NAME.py, copied into the device repository); their output is frozen in
# tools/oneios-tool/tests/kernelgen/golden.
ENTRIES=()
for name in storage board aes keystore fairplay net hid audio codec gpu display; do
  ENTRIES+=("oneios-tool kernel gen $name")
done
# The archives: the committed list ends with the board's own entry; the hosted list takes its place. The defconfig:
# the archives the kernel force-loads beside the committed ones, in the link order (gpu aes keystore net hid audio codec),
# and CONFIG_XNU_NATIVE_LEGACY_DISPLAY=y. Refused (nothing written) when either file is not as expected.
"$ONEIOS_TOOL" kernel hosted-archives "$DEVICE/board.toml" "$DEVICE/configs/oneios_hosted_defconfig" "${ENTRIES[@]}"
# ONEIOS_CRYPTO=original: a kernel with none of the source corecrypto in it. The source-mode bootstrap
# (prng_random.c, UniXNU's) already starts the kernel collection's own com.apple.kec.corecrypto early; its fallback,
# the source provider's corecrypto_kext_start, is the kernel's one reference into the source corecrypto archive
# (Apple's Internal Use License). kernel/patches/oneios-hosted/optional/original-corecrypto-only.patch replaces that
# fallback with a panic, so the linker takes nothing of the archive, and there is no source POST to seal. The patch
# is added last to this build's hosted series (written into the device copy, with absolute paths); the committed
# series is not touched. (UniXNU's XNU_CRYPTO_BOOTSTRAP="prelinked" does not link here: xnu-12377's OSKext::start
# calls the source-mode entry.) Default: source, the qualified path.
CRYPTO=${ONEIOS_CRYPTO:-source}
case "$CRYPTO" in
  source) ;;
  original)
    SERIES_IN=$(grep -o '"[^"]*oneios-hosted[^"]*series[^"]*"' "$DEVICE/board.toml" | tail -1 | tr -d '"')
    [ -f "$SERIES_IN" ] || { echo "build-hosted: the hosted series in board.toml ($SERIES_IN) is not a file" >&2; exit 1; }
    SERIES_OUT=$DEVICE/hosted-series-original-crypto
    SDIR=$(cd "$(dirname "$SERIES_IN")" && pwd)
    sed -e '/^[[:space:]]*#/b' -e '/^[[:space:]]*$/b' -e "s#^#$SDIR/#" "$SERIES_IN" > "$SERIES_OUT"
    echo "$ROOT/kernel/patches/oneios-hosted/optional/original-corecrypto-only.patch" >> "$SERIES_OUT"
    sed_i "s#\"$SERIES_IN\"#\"$SERIES_OUT\"#" "$DEVICE/board.toml"
    grep -q "\"$SERIES_OUT\"" "$DEVICE/board.toml" || { echo "build-hosted: could not point board.toml at $SERIES_OUT" >&2; exit 1; }
    # UniXNU's kernel step seals the source POST after the link; there is none (kernel/patches/unixnu/0003).
    export ONEIOS_SKIP_SOURCE_SEAL=1
    echo "build-hosted: original corecrypto only (the kernel collection's; no source corecrypto linked)" ;;
  *) echo "build-hosted: ONEIOS_CRYPTO is source or original, not '$CRYPTO'" >&2; exit 1 ;;
esac
mkdir -p "$UNIXNU_OUT_DIR"
[ -e "$UNIXNU_OUT_DIR/feeds" ] || [ ! -d "$ROOT/out/kernel/unixnu/feeds" ] || ln -s "$ROOT/out/kernel/unixnu/feeds" "$UNIXNU_OUT_DIR/feeds"

run_build() {
  # macOS has xcrun, plutil, codesign and csh in place (Xcode); Linux gets UniXNU's shims there in a namespace.
  if [ "$HOST" = Darwin ]; then "$@"; return; fi
  if [ -x /usr/bin/xcrun ] && [ -x /usr/bin/plutil ] && [ -x /usr/bin/codesign ] && [ -x /bin/csh ]; then "$@"; return; fi
  local binds=() shim
  for shim in xcrun plutil codesign csh; do
    [ -e "/usr/bin/$shim" ] || binds+=(--ro-bind "$TOOLCHAIN/unixnu/usrbin/$shim" "/usr/bin/$shim")
  done
  bwrap --dev-bind / / --overlay-src /usr/bin --tmp-overlay /usr/bin "${binds[@]}" -- "$@"
}
export JOBS
if [ "$HOST" = Linux ]; then
  export UNIXNU_TOOLCHAIN=$TOOLCHAIN/unixnu ONEIOS_IOS_VERSION=27.0
  export PATH=$TOOLCHAIN/unixnu/hostbin:$PATH
fi
export UNIXNU_OUT=$UNIXNU_OUT_DIR
export -f unixnu
export UNIXNU DEVICE UNIXNU_OUT_DIR
unixnu defconfig "$CONFIG_NAME"
WORK=$UNIXNU_OUT_DIR/oneios/$OS_PROFILE/${CONFIG_NAME%_defconfig}
if ! run_build bash -c "unixnu build kernel --skip-prelink -j $JOBS"; then
  echo "build-hosted: FAILED. Logs: $WORK/logs" >&2
  grep -n -m 40 -E "error:|Undefined symbols|symbol\(s\) not found|No rule to make" "$WORK/logs/kernel.log" >&2 || true
  exit 1
fi
# The kernel to boot is the sealed one: the build fills corecrypto's POST HMAC field (and writes the static_if test
# sites in their boot state) in mach.development.bcm2837.unstripped only. UniXNU's driver stages the .noctf file,
# whose HMAC field is empty: corecrypto's integrity self-test fails on it (-2074).
SEALED=$WORK/tree/build/xnu/ios-obj/DEVELOPMENT_ARM64_BCM2837/mach.development.bcm2837.unstripped
[ "$CRYPTO" = original ] || [ -f "$SEALED.crypto-hmac.json" ] || { echo "build-hosted: $SEALED was not sealed" >&2; exit 1; }
KDIR=$ROOT/out/kernel/current-hosted$SUFFIX
mkdir -p "$KDIR"
# A record, series or seal report of an earlier build in this folder is not this kernel's.
rm -f "$KDIR/xnu.macho.build.json" "$KDIR/series.txt" "$KDIR/xnu.macho.crypto-hmac.json"
cp "$SEALED" "$KDIR/xnu.macho"
# The changes made to the link's output, in order, for the build record (source: the build's seal, then ours below).
POST_LINK=()
[ "$CRYPTO" = original ] || POST_LINK+=(--post-link seal)
POST_LINK+=(--post-link hosted-fixup)
# Post-link text fixes of the hosted layer (`oneios-tool kernel hosted-fixup`, kernel/hosted-fixup.py until 2026-11-13: a
# vCPU's identity comes from xnuhost, not
# MPIDR_EL1), on the copy; then the seal again, over the changed text (the build's own seal script, which takes
# an already sealed kernel).
SEALED=$KDIR/xnu.macho
"$ONEIOS_TOOL" kernel hosted-fixup "$SEALED"
if [ "$CRYPTO" = original ]; then
  # No source POST to seal; and the kernel must hold no symbol of the source corecrypto archive.
  CC_ARCHIVE=$WORK/tree/build/corecrypto-2023/libcorecrypto_kernel_noasm-namespaced.a
  NM=$(command -v llvm-nm || true)
  if [ -n "$NM" ] && [ -f "$CC_ARCHIVE" ]; then
    CC_IN=$(comm -12 <("$NM" -g --defined-only "$CC_ARCHIVE" 2>/dev/null | awk 'NF==3{print $3}' | sort -u) \
                     <("$NM" -g "$SEALED" 2>/dev/null | awk '{print $NF}' | sort -u) | wc -l | tr -d ' ')
    [ "$CC_IN" = 0 ] || { echo "build-hosted: the original-corecrypto kernel holds $CC_IN symbols of the source corecrypto" >&2; exit 1; }
    echo "build-hosted: no symbol of the source corecrypto archive in the kernel"
  else
    echo "build-hosted: llvm-nm or the corecrypto archive missing: the no-corecrypto check was not run" >&2
  fi
else
  # UniXNU's own seal script (the build tree's scripts/, from the pinned UniXNU): other projects' Python, run as it is.
  ( cd "$WORK/tree" && UNIXNU_XNU_ARCH=arm64e python3 scripts/seal-source-crypto-kernel.py "$SEALED" )
  POST_LINK+=(--post-link seal)
fi
# The build record of the file left in $KDIR (its sha256, bytes and Mach-O facts; the board's and the hosted series'
# patches; the profile and build id), and series.txt beside it. It counts the source corecrypto archive's symbols in
# the kernel itself: ONEIOS_CRYPTO=original must come out releasable, source does not (Apple's Internal Use License).
case "$HOST" in Darwin) RECORD_HOST=macos ;; *) RECORD_HOST=linux ;; esac
"$ONEIOS_TOOL" kernel build-record finish --host "$RECORD_HOST" --work "$WORK" --config "$CONFIG_NAME" --kernel "$SEALED" "${POST_LINK[@]}" --repo "$ROOT"
if [ "$CRYPTO" = original ] && ! grep -q '"releasable": true' "$SEALED.build.json"; then
  echo "build-hosted: the original-corecrypto kernel's record is not releasable ($SEALED.build.json: restricted_sources, linked)" >&2; exit 1
fi
# XNU_FILESET_REFERENCE=1: the RELEASE reference of the prelink (kernel/prelink/build.sh REFERENCE=), next to the kernel.
REF=$WORK/tree/build/xnu/fileset-reference/mach.release.bcm2837.unstripped.noctf
if [ "${XNU_FILESET_REFERENCE:-0}" = 1 ]; then
  [ -f "$REF" ] || { echo "build-hosted: XNU_FILESET_REFERENCE=1 left no $REF" >&2; exit 1; }
  cp "$REF" "$ROOT/out/kernel/current-hosted$SUFFIX/reference.macho"
  echo "build-hosted: reference $ROOT/out/kernel/current-hosted$SUFFIX/reference.macho ($(file_size "$REF") bytes)"
fi
echo "build-hosted: $ROOT/out/kernel/current-hosted$SUFFIX/xnu.macho ($(file_size "$SEALED") bytes, sha256 $(sha256 "$SEALED" | cut -c1-16)...) in $(( $(date +%s) - T0 )) s on $HOST"
