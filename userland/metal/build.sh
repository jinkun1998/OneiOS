#!/bin/bash
# Build the Metal plug-in, NativeAdrenoMetal.bundle, for iOS 27 arm64e on macOS (Xcode) or Linux, for this guest's shared cache.
#
#   scripts/bg.sh metal userland/metal/build.sh            everything (about 25 minutes the first time)
#   userland/metal/build.sh stage|turnip|plugin|finish|addon   one step
#   ONEIOS_METAL_TARGET="iPhone18,2 24B156" userland/metal/build.sh   for iOS 27.2.1 (hooks/iPhone18,2-24B156.json), in
#                               out/userland-24B156 (the default target, iPhone18,2 24A446, is out/userland's)
#   METAL_RUNTIME=rt userland/metal/build.sh ...            the same with the bridge on metal2vulkan-rt (userland/metal/rt: the
#                               pin development 89fb42079 and its patches, the bridge rewritten on its API), in out/metal-rt and
#                               out/userland-rt unless METAL_WORK and METAL_OUT say otherwise; the default stays 624bab3
#
# What is built (docs/gpu.md section 7, docs/userland.md 7.1):
#   libvulkan_freedreno.dylib   Mesa's Turnip (external/mesa-droidvm cecc0e9 + Droid-VM-UniXNU patches/mesa, the list of
#                               scripts/data/adreno-compiler-inputs.json, + this folder's trace-turnip-init.patch,
#                               turnip-idle-bo-cache.patch, turnip-submit-split.patch,
#                               turnip-clear-unused-sp-xs-bases.patch, turnip-a8xx-no-fs-tex-prefetch.patch,
#                               turnip-a8xx-bindless-invalidate.patch, turnip-gmem-mutable-swap.patch,
#                               turnip-darwin-lazy-mappable-and-ro.patch,
#                               turnip-descriptor-set-align.patch,
#                               turnip-dynamic-feedback-gmem.patch) with the darwin virtio-gpu backend, a Mach-O dylib
#                               (the A750 SYSMEM patches turnip-a750-sysmem-clear-coherency.patch and
#                               turnip-a750-sysmem-prim-mode.patch, added for Batch 12 and rewritten in 180aad25,
#                               were reverted 2026-12-03: both rewrites were corrupt (hunk line counts), the older
#                               clear-coherency never applied to cecc0e9, and the older prim-mode regressed the
#                               phone; TODO docs/TODO.md to re-land them as working patches)
#   libadreno_metal_bridge.a    metal2vulkan (external/metal2vulkan 624bab3 + NativeMetal bridge/patches + Droid-VM-UniXNU
#                               patches/metal2vulkan + this folder's m2v-spare-command-pools.patch, m2v-idle-memory.patch and m2v-compile-deadline.patch) behind
#                               NativeMetal's C ABI; Rust, arm64e-apple-ios, std from source
#   NativeAdrenoMetal           external/NativeMetal b0d6a07: the plug-in and the Metal frontend, linked with the bridge
#                               (GpuScanoutPresenter.h includes the wire header of external/NativeMobileDisplay)
#   -> out/userland/NativeAdrenoMetal.bundle (Info.plist, NativeAdrenoMetal, libvulkan_freedreno.dylib, oneios-target)
#      out/userland/NativeAdrenoMetal.gpuaddon: the bundle as the kernel.kc.gpuaddon sidecar (build.sh addon makes it alone)
#      out/userland/NativeAdrenoMetal.build.json: the SDK and stubs used, the pins, sizes and CDHashes
#
# How: the kernel base's own build scripts (Droid-VM-UniXNU scripts/build-turnip-darwin.py, build-adreno-metal-bridge.py,
# build-adreno-metal-plugin.py, --target ios27) run from a staged copy of its tree (out/metal/root), with this folder's
# shim/ in front of PATH: xcrun's clang is scripts/ios/ios-clang (so every link is against the guest's stubs), codesign
# is `oneios-tool ios codesign` over `ios sign` (byte for byte Apple's codesign for a thin file; no bundle seal), strip and nm the linker's
# siblings. On macOS ios-clang is Xcode's clang and ld, and xcrun's other answers are Xcode's; on Linux the cross toolchain.
# The staged copies differ from upstream in the few lines `stage` prints. Before the compile, the plug-in's shared
# cache addresses are replaced with this guest's (hooks/<product>-<build>.json) and OneiOS files are appended: for
# backboardd drivers/brightness/BacklightMode.inc, DisplayWide.inc (half floats with oneios-display-wide=1) and
# ScreenRecord.inc (opt-in CPU scaler with oneios-screenrec=1); for every client DisplayLinks.inc (UIKit's animation
# links at the panel's rate), KeepRoom.inc (the pools' room kept ahead), CompileDeadline.inc (a longer compile deadline,
# not in backboardd), PrewarmSwitches.inc (opt-in oneios-prewarm=1, oneios-prewarm-archive=1, oneios-prewarm-max=N,
# oneios-client-cache=temp), CommandPoolRow.inc and ShaderFix.inc; for SpringBoard SnapshotFormat.inc (app snapshots
# JPEG or PNG, not ATX); `finish` then marks the bundle with
# `oneios-target`, which is what lets the root tweaks (`oneios-tool image tweaks`) place it.
#
# Needs: scripts/setup/ios-toolchain.sh says "ok"; scripts/setup/get-references.sh (NativeMetal, NativeAdreno,
# NativeMobileDisplay, AdrenoPM4, metal2vulkan, mesa-droidvm, Droid-VM-UniXNU); meson, ninja, glslang, glslc, spirv-val, bison, flex, llvm-as,
# llvm-objcopy, llvm-ar, python3 with mako and yaml (for the base's build scripts and Mesa's meson build: their Python, not
# this project's); rustup with 1.98.0 and its rust-src
# (rustup toolchain install 1.98.0 && rustup +1.98.0 component add rust-src).
# macOS: brew install ninja glslang shaderc spirv-tools bison llvm (LLVM's tools are found in `brew --prefix llvm`/bin,
# Homebrew's bison is put before /usr/bin's 2.3); uv pip install --python "$(command -v python3)" meson mako pyyaml.
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
HERE=$ROOT/userland/metal
. "$ROOT/scripts/ios/env.sh"
. "$ROOT/scripts/lib/oneios-tool.sh"
oneios_tool "$ROOT"     # (exported: the codesign shim runs it)
TARGET_ID=${ONEIOS_METAL_TARGET:-iPhone18,2 24A446}
HOOKS=$HERE/hooks/${TARGET_ID/ /-}.json
# The bridge's runtime: 624bab3 (the default, the base's bridge script) or rt (userland/metal/rt), each in its own folders.
RUNTIME=${METAL_RUNTIME:-624bab3}
case "$RUNTIME" in
  624bab3) DEFAULT_WORK=$ROOT/out/metal DEFAULT_OUT=$ROOT/out/userland ;;
  rt) DEFAULT_WORK=$ROOT/out/metal-rt DEFAULT_OUT=$ROOT/out/userland-rt ;;
  *) echo "metal: METAL_RUNTIME=$RUNTIME: 624bab3 or rt" >&2; exit 2 ;;
esac
# Another target than the default (the image's device and build, hooks/<device>-<build>.json): its own output folder,
# out/userland-<build> (out/userland-rt-<build>), so that the default's bundle stays; the work folder is shared (stage
# stages the sources again, only the plug-in is built again).
[ "$TARGET_ID" = "iPhone18,2 24A446" ] || DEFAULT_OUT=$DEFAULT_OUT-${TARGET_ID#* }
W=${METAL_WORK:-$DEFAULT_WORK}
R=$W/root
EXT=${ONEIOS_METAL_EXT:-$ROOT/external}
BASE=$EXT/Droid-VM-UniXNU
OUT=${METAL_OUT:-$DEFAULT_OUT}
JOBS=${JOBS:-$(getconf _NPROCESSORS_ONLN)}
export PATH="$HERE/shim:$PATH"
AR=llvm-ar
if [ "$IOS_HOST" = Darwin ]; then
  # Homebrew's LLVM is keg-only: its llvm-ar here, its llvm-as and llvm-objcopy found by the base's scripts themselves
  LLVM_BIN=${LLVM_BIN:-$(brew --prefix llvm 2>/dev/null || echo /opt/homebrew/opt/llvm)/bin}
  if [ -x "$LLVM_BIN/llvm-ar" ]; then AR=$LLVM_BIN/llvm-ar; else AR=$(/usr/bin/xcrun --sdk iphoneos --find ar); fi
fi
# cc-rs (the Rust crates' C and assembly) and rustc's own probes: the same compiler and SDK. On macOS SDKROOT stays
# unset: the crates' build scripts are linked for the Mac with its SDK, and rustc asks xcrun (the shim) for iOS's.
[ "$IOS_HOST" = Darwin ] || export SDKROOT=$IOS_SDK
export CC_arm64e_apple_ios=$IOS_DIR/ios-clang CXX_arm64e_apple_ios=$IOS_DIR/ios-clang++
export AR_arm64e_apple_ios=$AR CARGO_TARGET_ARM64E_APPLE_IOS_LINKER=$IOS_DIR/ios-clang

say() { echo "metal: $*"; }

stage() {
  [ -f "$HOOKS" ] || { echo "metal: no $HOOKS: the plug-in's shared cache addresses are not known for $TARGET_ID" >&2; exit 1; }
  for d in Droid-VM-UniXNU NativeMetal NativeAdreno NativeMobileDisplay AdrenoPM4 metal2vulkan mesa-droidvm; do
    [ -d "$EXT/$d" ] || { echo "metal: no external/$d (scripts/setup/get-references.sh $d)" >&2; exit 1; }
  done
  mkdir -p "$R/drivers" "$R/kits" "$R/.cache/gpu-reference" "$R/.cache/mesa-venv/bin" "$R/.cache/mesa-tools/bin" "$R/build"
  rsync -a --delete "$BASE/scripts/" "$R/scripts/"
  rsync -a --delete "$BASE/patches/" "$R/patches/"
  # This project's extra metal2vulkan patches (userland/metal/patches/metal2vulkan: the Adreno-generic shader
  # translation fixes of hakios-arm64e-dada, rebased on the pin): copied as 9xxx. The base's build-adreno-metal-bridge.py
  # applies a fixed list of names, not *.patch: since 2026-11-25 `ios metal-stage-edit` appends 90101, 90102 and
  # 90110 (the switch: both fixes on unless the boot argument oneios-m2v-shader-fix=0; ShaderFix.inc below sets
  # METAL2VULKAN_SHADER_FIX=1 otherwise; docs/switches.md). 90103 stays in no list (it does not apply on the bridge's stack).
  # `.github/workflows/gpu-patch-check.yml` checks that they apply to the pin.
  if ls "$HERE"/patches/metal2vulkan/*.patch >/dev/null 2>&1; then
    mkdir -p "$R/patches/metal2vulkan"
    for p in "$HERE"/patches/metal2vulkan/*.patch; do cp "$p" "$R/patches/metal2vulkan/9$(basename "$p")"; done
    say "copied $(ls "$HERE"/patches/metal2vulkan/*.patch | wc -l) metal2vulkan patches of OneiOS (9xxx: 90101, 90102, 90110 in the bridge's list, on unless oneios-m2v-shader-fix=0; 90103 in none)"
  fi
  # Lasting debug tooling, off by default (each patch only logs when its environment variable is set:
  # ONEIOS_VK_INIT, ONEIOS_SURFACE_TRACE): the trace patches staged beside the base's own, applied by the
  # `ios metal-stage-edit` below. Re-running stage is idempotent: the mesa-work copy is patched after its clone below,
  # again from the pin only when a patch or the list changed (build/mesa-patches.stamp; a fresh METAL_WORK has no
  # mesa-work yet: applied before the clone, stage stopped with git's status 128).
  cp "$HERE/trace-turnip-init.patch" "$R/patches/mesa/"
  cp "$HERE/turnip-idle-bo-cache.patch" "$R/patches/mesa/"
  cp "$HERE/turnip-submit-split.patch" "$R/patches/mesa/"
  cp "$HERE/turnip-clear-unused-sp-xs-bases.patch" "$R/patches/mesa/"
  cp "$HERE/turnip-a8xx-no-fs-tex-prefetch.patch" "$R/patches/mesa/"
  cp "$HERE/turnip-a8xx-bindless-invalidate.patch" "$R/patches/mesa/"
  cp "$HERE/turnip-gmem-mutable-swap.patch" "$R/patches/mesa/"
  cp "$HERE/turnip-darwin-lazy-mappable-and-ro.patch" "$R/patches/mesa/"
  cp "$HERE/turnip-descriptor-set-align.patch" "$R/patches/mesa/"
  cp "$HERE/turnip-dynamic-feedback-gmem.patch" "$R/patches/mesa/"
  cp "$HERE/turnip-a750-sysmem-clear-coherency.patch" "$R/patches/mesa/"
  cp "$HERE/turnip-a750-sysmem-prim-mode.patch" "$R/patches/mesa/"
  cp "$HERE/trace-metal-vulkan-init.patch" "$R/patches/metal2vulkan/"
  cp "$HERE/trace-metal-surfaces.patch" "$R/patches/"
  # Not a trace: spare command pools follow their recent use (docs/gpu.md, "Who keeps a blob"), applied after the trace
  # patch by `ios metal-stage-edit` (a name of the bridge script's list; the 9xxx copies above are in no list).
  cp "$HERE/m2v-spare-command-pools.patch" "$R/patches/metal2vulkan/"
  # Not a trace either: the idle trim frees the spare dedicated image blocks past their 10 s, and the memory census of
  # the GPU memory row (docs/gpu.md, "Who keeps a blob"; switch oneios-idle-spares=0), applied after the pool patch.
  cp "$HERE/m2v-idle-memory.patch" "$R/patches/metal2vulkan/"
  # The compile deadline per process (METAL2VULKAN_COMPILE_DEADLINE_S; the plug-in's CompileDeadline.inc sets it), after the idle one.
  cp "$HERE/m2v-compile-deadline.patch" "$R/patches/metal2vulkan/"
  rsync -a --delete --exclude .git "$EXT/NativeMetal/" "$R/drivers/AdrenoMetal/"
  rsync -a --delete --exclude .git "$EXT/NativeAdreno/" "$R/drivers/Adreno740/"
  rsync -a --delete --exclude .git "$EXT/NativeMobileDisplay/" "$R/drivers/GopFramebuffer/"
  rsync -a --delete --exclude .git "$EXT/AdrenoPM4/" "$R/kits/AdrenoPM4/"
  ln -sf "$(command -v meson)" "$R/.cache/mesa-venv/bin/meson"
  # macOS's own bison is 2.3: Homebrew's goes first (the base's scripts put .cache/mesa-tools/bin first in PATH)
  if [ "$IOS_HOST" = Darwin ] && [ -x "$(brew --prefix bison 2>/dev/null)/bin/bison" ]; then
    ln -sf "$(brew --prefix bison)/bin/bison" "$R/.cache/mesa-tools/bin/bison"
  fi
  # Mesa's work tree: the pin, the base's recorded patches (adreno-compiler-inputs.json "patches", in its order), then
  # this folder's, in the order `ios metal-stage-edit` appends them to that list (build-turnip-darwin.py checks the tree
  # is the pin plus exactly that list):
  #   trace-turnip-init.patch            lasting debug tooling, logs only with ONEIOS_VK_INIT set
  #   turnip-idle-bo-cache.patch         the idle trim of Turnip's cached BOs (tu_darwin_bo_cache_trim_idle,
  #                                      userland/metal/CommandPoolRow.inc; switch oneios-bo-cache-idle=0)
  #   turnip-submit-split.patch          a kernel submission ends only where a command buffer begins (Droid-VM/UniXNU
  #                                      fb9fb47: the GPU hang at 5-10% of backboardd's starts)
  #   turnip-clear-unused-sp-xs-bases.patch  Mesa 78fd465c (CHIP >= A8XX): no stale shader bases on gen8 GPUs
  #   turnip-a8xx-no-fs-tex-prefetch.patch   A8XX only: disable has_fs_tex_prefetch on a8xx_base (covers Adreno 830)
  #   turnip-a8xx-bindless-invalidate.patch  A8XX only: emit SP_{GFX,CS}_BINDLESS_INVALIDATE on descriptor bind / init / r3d
  #   turnip-gmem-mutable-swap.patch     GMEM mutable-view swap fixup, unpadded linear attachment load/store, lazy-BO GMEM
  #                                      preference (needed for TU_DEBUG=nocb)
  #   turnip-darwin-lazy-mappable-and-ro.patch  lazy BLOB_FLAG_MAPPABLE on BoAlloc + "map"/"idl"/"act" GEM_SET_NAME hints
  #                                      and MSM_BO_GPU_READONLY propagation (no-op on drm2kgsl; cuts kgsl-svm sync copies)
  #   turnip-descriptor-set-align.patch  Mesa cd38201d: 64-byte bindless descriptor-set alignment + alloc_high=false on reset
  #   turnip-dynamic-feedback-gmem.patch  guard tu6_draw_common early exit with dynamic_graphics_state.dirty so A750 dynamic feedback loops always disable GMEM
  #   turnip-a750-sysmem-clear-coherency.patch  A750 has_generic_clear: SYSMEM CCU flush before subpass clear + conditional FD_CCU_CLEAN_BLIT_CACHE at SYSMEM render end
  #   turnip-a750-sysmem-prim-mode.patch  A750 has_coherent_ubwc_flag_caches: dynamic FLUSH_PER_OVERLAP override on dynamic feedback / input-attachment draws
  # The list and every patch in it are remembered (a checksum in build/mesa-patches.stamp, as the translator's in
  # m2v-patches.stamp below). Until 2026-11-29 each of ours was applied once ("not applied yet": git apply --reverse
  # --check), so a patch edited after the first stage (turnip-gmem-mutable-swap.patch) left the old one in the tree, or
  # failed to apply over it. Now, when the checksum differs (or no stage recorded one), the tree goes back to the pin and
  # the whole list is applied again; Turnip is built again only if the tree's diff then differs (the build's own key).
  local mesa=$R/.cache/mesa-work pins=$R/scripts/data/adreno-compiler-inputs.json mstamp=$R/build/mesa-patches.stamp
  local mpatches=() n i mwant
  n=$("$ONEIOS_TOOL" json len "$pins" patches)
  i=0
  while [ "$i" -lt "$n" ]; do
    mpatches+=("$R/$("$ONEIOS_TOOL" json get "$pins" "patches.$i")")
    i=$((i + 1))
  done
  for p in trace-turnip-init turnip-idle-bo-cache turnip-submit-split turnip-clear-unused-sp-xs-bases turnip-a8xx-no-fs-tex-prefetch turnip-a8xx-bindless-invalidate turnip-gmem-mutable-swap turnip-darwin-lazy-mappable-and-ro turnip-descriptor-set-align turnip-dynamic-feedback-gmem turnip-a750-sysmem-clear-coherency turnip-a750-sysmem-prim-mode; do
    mpatches+=("$R/patches/mesa/$p.patch")
  done
  mwant=$(cat "$pins" "${mpatches[@]}" | cksum)
  if [ ! -d "$mesa/.git" ]; then
    git clone -q "$EXT/mesa-droidvm" "$mesa"
    rm -f "$mstamp"
  elif [ ! -f "$mstamp" ] || [ "$(cat "$mstamp")" != "$mwant" ]; then
    git -C "$mesa" checkout -q -- . && git -C "$mesa" clean -qfd
    rm -f "$mstamp"
    say "Mesa's patch list or a patch changed since the last stage: $mesa is back at the pin, the list is applied again"
  fi
  if [ ! -f "$mstamp" ]; then
    for p in "${mpatches[@]}"; do git -C "$mesa" apply "$p"; done
    printf '%s\n' "$mwant" > "$mstamp"
    say "Mesa $(git -C "$mesa" rev-parse --short HEAD) with ${#mpatches[@]} patches (the recorded ones and OneiOS's) in $mesa"
  fi
  [ -d "$R/.cache/gpu-reference/metal2vulkan/.git" ] || git clone -q "$EXT/metal2vulkan" "$R/.cache/gpu-reference/metal2vulkan"
  # The staged scripts and sources: what differs from upstream, each said.
  # clang 23's -Wunused-but-set-global: Xcode 27.2's clang 21 does not know it (and -Werror makes an unknown
  # warning option an error), so the plug-in script is told about it only when the compiler knows it
  local knows=0
  echo 'int x;' | "$IOS_DIR/ios-clang" -Werror -Wno-error=unused-but-set-global -x c -c - -o /dev/null 2>/dev/null && knows=1
  # macOS runners ship Bash 3.2, where expanding an empty array under `set -u` is an error.
  if [ "$RUNTIME" = rt ]; then
    "$ONEIOS_TOOL" ios metal-stage-edit "$R" "$HOOKS" "$JOBS" "$knows" --rt
  else
    "$ONEIOS_TOOL" ios metal-stage-edit "$R" "$HOOKS" "$JOBS" "$knows"
  fi
  # The bridge script takes the translator's source only as the pin plus a prefix of its patch list ("Translator source
  # differs from the pinned revision plus its recorded patches"). A list whose order or a patch that changed since the
  # last stage leaves a tree that is no prefix (2026-11-25: main's 90101, 90102, 90110 came before this branch's
  # m2v-compile-deadline.patch, which an older stage had applied right after m2v-idle-memory.patch). So the list and the
  # patches are remembered (a checksum in build/m2v-patches.stamp); when they changed, or when no stage recorded them and
  # the tree has changes, the source goes back to the pin and the script applies the whole list again (the bridge is
  # then built again, as it would be for any patch change).
  local m2v=$R/.cache/gpu-reference/metal2vulkan stamp=$R/build/m2v-patches.stamp want
  want=$(cat "$R/scripts/build-adreno-metal-bridge.py" "$R"/drivers/AdrenoMetal/bridge/patches/*.patch \
    "$R"/patches/metal2vulkan/*.patch 2>/dev/null | cksum)
  if { [ -f "$stamp" ] && [ "$(cat "$stamp")" != "$want" ]; } \
    || { [ ! -f "$stamp" ] && [ -n "$(git -C "$m2v" status --porcelain)" ]; }; then
    git -C "$m2v" checkout -q -- . && git -C "$m2v" clean -qfd
    say "the translator's patch list or a patch changed since the last stage: $m2v is back at the pin (the bridge script applies the list again)"
  fi
  printf '%s\n' "$want" > "$stamp"
  # drivers/brightness/BacklightMode.inc (owner: brightness): backboardd's CoreBrightness gets BLControl, not the
  # VMBLControl that vmm-present selects, and no frame-synchronous brightness (no handler for it here), so the slider
  # reaches the backlight service as brightness-nits. The plug-in is the OneiOS code
  # that runs in backboardd; the file is appended whole, so its constructor is in the plug-in's image.
  cat "$ROOT/drivers/brightness/BacklightMode.inc" >> "$R/drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm"
  say "staged NativeAdrenoMetalPlugin.mm: drivers/brightness/BacklightMode.inc appended (backboardd: initBLControl: mode 3 -> 1; useSyncBrightnessTransactionForDisplay: NO)"
  # userland/metal/DisplayWide.inc (owner: display): with the kernel's oneios-display-wide=1 (xnuhost's
  # display-format=rgba16f) backboardd's framebuffer is half floats ('RGhA'), which the display path then keeps whole.
  cat "$HERE/DisplayWide.inc" >> "$R/drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm"
  say "staged NativeAdrenoMetalPlugin.mm: userland/metal/DisplayWide.inc appended (backboardd: CA_FORCE_FP16_FRAMEBUFFER with oneios-display-wide=1)"
  # userland/metal/ScreenRecord.inc (owner: display): opt-in CPU IOSurfaceAccelerator scaler in backboardd for screen
  # recording (oneios-screenrec=1, default OFF; skips cleanly if the target's hooks file lacks scaler gate addresses).
  cat "$HERE/ScreenRecord.inc" >> "$R/drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm"
  say "staged NativeAdrenoMetalPlugin.mm: userland/metal/ScreenRecord.inc appended (backboardd: opt-in CPU scaler for screen recording with oneios-screenrec=1)"
  # userland/metal/PrewarmSwitches.inc (owner: gpu): opt-in switches for render pipeline prewarm (oneios-prewarm=1,
  # default OFF), async binary-archive compile (oneios-prewarm-archive=1, default OFF), cap (oneios-prewarm-max=N),
  # and client cache override (oneios-client-cache=temp).
  cat "$HERE/PrewarmSwitches.inc" >> "$R/drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm"
  say "staged NativeAdrenoMetalPlugin.mm: userland/metal/PrewarmSwitches.inc appended (opt-in oneios-prewarm=1, oneios-prewarm-archive=1, oneios-prewarm-max=N, oneios-client-cache=temp)"
  # userland/metal/DisplayLinks.inc (owner: display): UIKit's in-process animations at the panel's rate (oneios-dl-full=0: off).
  cat "$HERE/DisplayLinks.inc" >> "$R/drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm"
  say "staged NativeAdrenoMetalPlugin.mm: userland/metal/DisplayLinks.inc appended (UIKit's in-process animation links at the panel's rate; oneios-dl-full=0: off)"
  # userland/metal/KeepRoom.inc (owner: gpu memory): the room metal2vulkan keeps ahead in a pool, 8 MiB (oneios-keep-room=MIB; 0: half a block).
  cat "$HERE/KeepRoom.inc" >> "$R/drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm"
  say "staged NativeAdrenoMetalPlugin.mm: userland/metal/KeepRoom.inc appended (METAL2VULKAN_KEEP_ROOM_MIB from oneios-keep-room, 8 without it)"
  # userland/metal/CompileDeadline.inc (owner: camera): a 120 s compile deadline for every client but backboardd (oneios-compile-s=S; 0: 20 s).
  cat "$HERE/CompileDeadline.inc" >> "$R/drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm"
  say "staged NativeAdrenoMetalPlugin.mm: userland/metal/CompileDeadline.inc appended (METAL2VULKAN_COMPILE_DEADLINE_S from oneios-compile-s, 120 without it, not in backboardd)"
  # userland/metal/SnapshotFormat.inc (owner: display): SpringBoard's app snapshots JPEG or PNG, never ATX, now that the device answers ASTC (oneios-snapshot-astc=1: iOS's choice).
  cat "$HERE/SnapshotFormat.inc" >> "$R/drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm"
  say "staged NativeAdrenoMetalPlugin.mm: userland/metal/SnapshotFormat.inc appended (SpringBoard: app snapshots JPEG or PNG, not ATX)"
  # userland/metal/CommandPoolRow.inc: each client's command pools on its kernel text line every 60 s while they move
  # (oneios-gpu-text: ... CP pools/command buffers cut ... idle ... tuc ...); metal-stage-edit added its calls.
  cat "$HERE/CommandPoolRow.inc" >> "$R/drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm"
  say "staged NativeAdrenoMetalPlugin.mm: userland/metal/CommandPoolRow.inc appended (the command pool row)"
  # userland/metal/ShaderFix.inc (owner: gpu): sets METAL2VULKAN_SHADER_FIX=1, the switch of the shader fixes 0101 and
  # 0102 (90110-shader-fix-switch.patch), unless the boot argument oneios-m2v-shader-fix=0 (on by default since 2026-11-25).
  cat "$HERE/ShaderFix.inc" >> "$R/drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm"
  say "staged NativeAdrenoMetalPlugin.mm: userland/metal/ShaderFix.inc appended (METAL2VULKAN_SHADER_FIX=1 unless oneios-m2v-shader-fix=0)"
  # userland/metal/rt/RtSwitches.inc (METAL_RUNTIME=rt): the boot word oneios-dont-care=1 turns rt patch
  # 0005 on (off by default since 2026-11-28: not sound where a pass splits), oneios-queue-priority=0 turns 0006 off
  # (docs/switches.md).
  if [ "$RUNTIME" = rt ]; then
    cat "$ROOT/userland/metal/rt/RtSwitches.inc" >> "$R/drivers/AdrenoMetal/NativeAdrenoMetalPlugin.mm"
    say "staged NativeAdrenoMetalPlugin.mm: userland/metal/rt/RtSwitches.inc appended (the rt bridge's switches)"
  fi
}

# The base's build-turnip-darwin.py writes build/mesa-tu-ios27.cross each run, but an existing build directory only gets
# `meson configure` with its options: a cross file is read at setup alone, so new cross-file values (the SDK, the
# compilers, the c_args of the script) never reached an old directory (2026-11-23, fix/gpu-blobs: a stale
# build/mesa-tu-ios27 had to be removed by hand). The inputs of that cross file are kept beside the directory; when they
# differ the directory is removed and set up again. A directory with no record yet is kept, and recorded.
turnip_cross_inputs() {
  printf '%s\n' "$(xcrun --sdk iphoneos --show-sdk-path)"
  for t in clang clang++ ar strip; do xcrun --sdk iphoneos --find "$t"; done
  cksum < "$R/scripts/build-turnip-darwin.py"
}

turnip() {
  local dir=$R/build/mesa-tu-ios27 rec=$R/build/mesa-tu-ios27.cross-inputs now
  now=$(turnip_cross_inputs)
  if [ -f "$dir/build.ninja" ] && [ -f "$rec" ] && [ "$(cat "$rec")" != "$now" ]; then
    say "turnip: the cross file's inputs changed since $dir was set up: removed, meson sets it up again"
    rm -rf "$dir"
  fi
  (cd "$R" && python3 scripts/build-turnip-darwin.py --target ios27) && printf '%s\n' "$now" > "$rec"
}

plugin() {
  # Restore OneiOSTurnipBuild.h from the Turnip build directory when stage() ran after turnip() (rsync --delete clears
  # drivers/AdrenoMetal/), so PrimeShaders.h and the shader-cache proof line keep Turnip's -Dtu-build-id.
  local tu_id_file=$R/build/mesa-tu-ios27/oneios-tu-build-id.txt tu_id
  if [ -f "$tu_id_file" ]; then
    tu_id=$(tr -d '\n' < "$tu_id_file")
    case "$tu_id" in
      ''|*[!0-9a-f]*) echo "metal: $tu_id_file is not a hex id: $tu_id" >&2; exit 1 ;;
    esac
    printf '#define ONEIOS_TURNIP_BUILD "%s"\n' "$tu_id" > "$R/drivers/AdrenoMetal/OneiOSTurnipBuild.h"
    say "Turnip pipeline cache id $tu_id -> drivers/AdrenoMetal/OneiOSTurnipBuild.h"
  fi
  # METAL_RUNTIME=rt: the bridge library is metal2vulkan-rt's, built into the place the plug-in script links (its stage
  # edit took the old bridge's build out).
  if [ "$RUNTIME" = rt ]; then
    "$ROOT/userland/metal/rt/build.sh" ios "$R/build/adreno-metal-bridge/ios27/libadreno_metal_bridge.a"
  fi
  (cd "$R" && python3 scripts/build-adreno-metal-plugin.py --target ios27)
}

finish() {
  local built=$R/build/adreno-metal-plugin27/NativeAdrenoMetal.bundle bundle=$OUT/NativeAdrenoMetal.bundle
  [ -f "$built/NativeAdrenoMetal" ] && [ -f "$built/libvulkan_freedreno.dylib" ] || { echo "metal: no built bundle in $built" >&2; exit 1; }
  mkdir -p "$OUT"
  rm -rf "$bundle"
  cp -r "$built" "$bundle"
  # The file the root tweaks look for: this bundle's addresses are this guest's.
  echo "$TARGET_ID" > "$bundle/oneios-target"
  if [ -s "$IOS_TBD/usr/lib/libSystem.B.tbd" ]; then
    "$ONEIOS_TOOL" ios macho-check --tbd "$IOS_TBD" --local "$bundle/libvulkan_freedreno.dylib" \
      "$bundle/NativeAdrenoMetal" "$bundle/libvulkan_freedreno.dylib" | tee "$OUT/NativeAdrenoMetal.check.txt"
  else
    say "guest shared-cache stubs are unavailable; checking against the iPhoneOS SDK stubs"
    "$ONEIOS_TOOL" ios macho-check --sdk --local "$bundle/libvulkan_freedreno.dylib" \
      "$bundle/NativeAdrenoMetal" "$bundle/libvulkan_freedreno.dylib" | tee "$OUT/NativeAdrenoMetal.check.txt"
  fi
  "$ONEIOS_TOOL" ios metal-record "$ROOT" "$bundle" "$OUT/NativeAdrenoMetal.build.json" "$HOOKS" "$TARGET_ID"
  # Which bridge runtime the bundle carries, beside the record (the record names the base's pins either way).
  echo "$RUNTIME" > "$OUT/NativeAdrenoMetal.runtime"
  say "bundle $bundle; record $OUT/NativeAdrenoMetal.build.json"
}

# The bundle as a GPU addon: the sidecar kernel.kc.gpuaddon (format NGPUADD2, the format of Droid-VM-UniXNU's
# make-gpu-addon.py). xnuhost hands it to the kernel, which writes it into /private/var/ngpu before its addon mount
# (0031-gpu-addon-mount.patch), so the Data store survives a rebuilt plug-in. The bundle's CDHashes must be in the
# image's overlay/userland/owner-trust.json all the same; this is for changing the plug-in without a new Data seed.
addon() {
  local bundle=$OUT/NativeAdrenoMetal.bundle
  [ -s "$bundle/NativeAdrenoMetal" ] && [ -s "$bundle/libvulkan_freedreno.dylib" ] && [ -s "$bundle/oneios-target" ] || {
    echo "metal: incomplete bundle in $OUT: run the build first" >&2
    exit 1
  }
  [ "$(cat "$bundle/oneios-target")" = "$TARGET_ID" ] || {
    echo "metal: bundle target does not match $TARGET_ID in $bundle/oneios-target" >&2
    exit 1
  }
  # `phone addon` needs the .cdhashes companion to update owner-trust.json. `ios addon` writes the same NGPUADD2
  # bundle payload as `ios gpuaddon`, and writes every packaged Mach-O's CDHash beside it.
  "$ONEIOS_TOOL" ios addon "$OUT/NativeAdrenoMetal.gpuaddon" --metal "$bundle"
}

say "SDK $IOS_SDK_VERSION ($IOS_SDK); stubs $([ -f "$IOS_TBD/usr/lib/libSystem.B.tbd" ] && echo "$IOS_TBD" || echo "none: the SDK's own"); target $IOS_TARGET"
case "${1:-all}" in
  stage) stage ;;
  turnip) turnip ;;
  plugin) plugin ;;
  finish) finish; addon ;;
  addon) addon ;;
  all) stage; turnip; plugin; finish; addon ;;
  *) sed -n '2,9p' "$0"; exit 2 ;;
esac
