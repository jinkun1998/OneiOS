#!/bin/bash
# Build the OneiOS image set of a profile from inputs/<build>/ (scripts/fetch/fetch.sh) into out/image/<build>/,
# and pack it as the .tar.zst the OneOS fork imports. Format: docs/image-format.md.
#
#   scripts/bg.sh image scripts/image/build.sh PROFILE          (hashes and packs about 16 GiB: run it in tmux)
#
# Options: --kernel FILE   the kernel collection to put in the set (default out/kernel/<build>/kernel.kc)
#          --no-kernel     build a set without one (the runtime cannot start it; for work on the images)
#          --vm-backend xnuhost|auto|kvm|gunyah
#                          execution backend recorded for the image set (default: xnuhost, unchanged).
#                          For auto|kvm|gunyah, verifies the kernel's sibling build record is not a hosted
#                          (oneios_hosted_defconfig / CONFIG_XNU_HOSTED=y) kernel unless --allow-hosted-kernel
#                          is passed, and writes vm-backend=<val> + hw-backend=auto into overlay/userland/xnuhost.conf
#          --allow-hosted-kernel
#                          explicit escape hatch allowing a hosted kernel record with --vm-backend auto|kvm|gunyah
#          --hook FILE     another userland hook: an executable file run with hook API 1's ONEIOS_* (docs/image-format.md 6)
#          --no-hook       do not run a hook: the seed is the OS volume's own /private/var
#          (default: the Rust hook `oneios-tool image tweaks hook --repo ROOT`, the port of the Python
#          userland/image-hook, which ran here until 2026-11-21 and is deleted: the same seed and overlay byte for
#          byte, tools/oneios-tool/README.md "image tweaks")
#          --seed tar|apfs the Data seed's format. tar (default) is made anywhere; apfs needs macOS
#          --no-pack       stop after the set folder; no .tar.zst
#          --patch-fairplay
#                          the opt-in CoreFP/FairPlay patch of an already-built image (experimental,
#                          local materials only: inputs/corefp or out/corefp, or COREFP_SRC=...; see
#                          docs/userland.md "App Store and FairPlay"). Off by default: the default
#                          build is unchanged
#          --os-root DIR, --systemos-root DIR, --app-root DIR
#                          the volumes' files are already readable here (mounted by other means, or a
#                          fixture): do not mount the images. With --os-root, apfs-fuse/hdiutil is not needed
#          --help          print usage and exit 0
# Env: INPUTS (default inputs/<build>), OUT (default out/image).
#      ONEIOS_METAL_PLUGIN=DIR overrides the built-in NativeAdrenoMetal bundle path.
#      ONEIOS_ALLOW_NO_METAL=1 deliberately omits Metal from an S24 Ultra image; otherwise the hook requires an exact bundle.
#      ONEIOS_TOOL=PATH    the image tool's binary. The tool is `oneios-tool image` (tools/oneios-tool, Rust: built when
#                          it is missing or older than its sources, scripts/lib/oneios-tool.sh). It replaced
#                          scripts/image/imagetool.py here on 2026-11-13 (the same files, byte for byte:
#                          tools/oneios-tool/README.md "image"); that script was deleted on 2026-11-21.
# Needs no Python: the hook's record and the seed's record are written with `oneios-tool json set`.
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
die() { echo "build: $*" >&2; exit 1; }
usage() {
  cat <<'EOF'
usage: scripts/image/build.sh [OPTIONS] PROFILE

Build the OneiOS Format 1 image set for PROFILE from inputs/<build>/ into out/image/<build>/
and pack the .tar.zst archive (see docs/image-format.md).

Options:
  --kernel FILE                    Kernel collection to include (default: out/kernel/<build>/kernel.kc)
  --no-kernel                      Build an image set without a kernel collection
  --vm-backend xnuhost|auto|kvm|gunyah
                                   Target VM backend (default: xnuhost, S24 Ultra hosted default).
                                   auto|kvm|gunyah targets native-EL1 VM + Project Treble (hw-backend=auto)
                                   and requires a native VM XNU kernel (kernel/build-native-vm.sh)
  --allow-hosted-kernel            Explicit escape hatch allowing a hosted kernel build record in native VM mode
  --patch-fairplay                 Opt-in CoreFP/FairPlay patch of the image (local materials only;
                                   inputs/corefp or out/corefp, or COREFP_SRC=DIR|APK; docs/userland.md
                                   "App Store and FairPlay"). Off by default
  --patch-sapd                     Opt-in storefront-signing patch (sapd + the Mescal inject library, from
                                   out/sapd; docs/sapd.md). Off by default
  --hook FILE                      Custom userland hook executable (Hook API 1)
  --no-hook                        Skip the userland hook (seed is unmodified /private/var)
  --seed tar|apfs                  Data seed format (default: tar; apfs is macOS only)
  --no-pack                        Stop after creating the image set directory (no .tar.zst)
  --os-root DIR                    Use an already-readable OS volume root (skip mounting)
  --systemos-root DIR              Use an already-readable SystemOS volume root
  --app-root DIR                   Use an already-readable AppOS volume root
  -h, --help                       Show this help message and exit 0
EOF
}
sha256() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }
# relpath TARGET BASE: TARGET relative to BASE (both absolute and clean), as Python's os.path.relpath gives it
relpath() {
  local t=$1 b=$2 up=
  while :; do
    if [ "$b" = / ]; then echo "$up${t#/}"; return; fi
    case "$t" in
    "$b") up=${up%/}; echo "${up:-.}"; return ;;
    "$b"/*) echo "$up${t#"$b"/}"; return ;;
    esac
    b=$(dirname "$b"); up="../$up"
  done
}

kernel= no_kernel=0 hook= no_hook=0 seed=tar pack=1 profile= os_root= sys_root= app_root=
vm_backend=xnuhost allow_hosted_kernel=0 patch_fairplay=0 patch_sapd=0
while [ $# -gt 0 ]; do
  case "$1" in
  -h|--help) usage; exit 0 ;;
  --kernel) [ $# -ge 2 ] || die "--kernel FILE"; kernel=$2; shift ;;
  --no-kernel) no_kernel=1 ;;
  --vm-backend) [ $# -ge 2 ] || die "--vm-backend xnuhost|auto|kvm|gunyah"; vm_backend=$2; shift ;;
  --vm-backend=*) vm_backend=${1#--vm-backend=} ;;
  --allow-hosted-kernel) allow_hosted_kernel=1 ;;
  --hook) [ $# -ge 2 ] || die "--hook FILE"; hook=$2; shift ;;
  --no-hook) no_hook=1 ;;
  --seed) [ $# -ge 2 ] || die "--seed tar|apfs"; seed=$2; shift ;;
  --no-pack) pack=0 ;;
  --patch-fairplay) patch_fairplay=1 ;;
  --patch-sapd) patch_sapd=1 ;;
  --os-root) [ $# -ge 2 ] || die "--os-root DIR"; os_root=$2; shift ;;
  --systemos-root) [ $# -ge 2 ] || die "--systemos-root DIR"; sys_root=$2; shift ;;
  --app-root) [ $# -ge 2 ] || die "--app-root DIR"; app_root=$2; shift ;;
  -*) die "unknown option $1" ;;
  *) [ -z "$profile" ] || die "one profile at a time"; profile=$1 ;;
  esac
  shift
done
case "$vm_backend" in
  xnuhost|auto|kvm|gunyah) ;;
  *) die "invalid --vm-backend '$vm_backend' (expected xnuhost, auto, kvm, or gunyah)" ;;
esac
[ -n "$profile" ] || die "usage: scripts/image/build.sh [--kernel FILE|--no-kernel] [--vm-backend xnuhost|auto|kvm|gunyah] [--allow-hosted-kernel] [--hook FILE|--no-hook] [--seed tar|apfs] [--no-pack] PROFILE"
[ -f "$profile" ] || die "no profile $profile"
case "$seed" in tar|apfs) ;; *) die "--seed is tar or apfs" ;; esac
OS=$(uname -s)

# ---- tools first: one line that names everything missing
missing=()
need() { command -v "$1" >/dev/null 2>&1 || missing+=("$1${2:+ ($2)}"); }
[ "$pack" = 0 ] || need zstd
case "$OS" in
Linux)
  if [ -z "$os_root" ]; then
    need apfs-fuse "github.com/sgan81/apfs-fuse; reads the OS volume without root"
    command -v fusermount3 >/dev/null 2>&1 || command -v fusermount >/dev/null 2>&1 || missing+=("fusermount3 (fuse3)")
  fi
  [ "$seed" = tar ] || missing+=("macOS (--seed apfs makes an APFS volume; Linux builds --seed tar)") ;;
Darwin)
  [ "$seed" = tar ] || { need newfs_apfs; [ "$(id -u)" = 0 ] || missing+=("root (--seed apfs: run it with sudo)"); }
  [ -n "$os_root" ] || need hdiutil ;;
*) missing+=("Linux or macOS (this is $OS)") ;;
esac
[ ${#missing[@]} = 0 ] || die "missing tools: $(IFS=';'; echo "${missing[*]}" | sed 's/;/; /g')"

# tool SUBCOMMAND ARGS...: the image tool.
. "$ROOT/scripts/lib/oneios-tool.sh"
oneios_tool "$ROOT" || die "the image tool is oneios-tool (Rust): cargo build --release --manifest-path tools/oneios-tool/Cargo.toml"
tool() { "$ONEIOS_TOOL" image "$@"; }

eval "$(tool profile "$profile" --shell)"
IN=${INPUTS:-$ROOT/inputs/$P_BUILD}
OUT=${OUT:-$ROOT/out/image}
SET=$OUT/$P_BUILD
WORK=$OUT/.work-$P_BUILD

# ---- inputs: one line that names everything missing
absent=()
os_out= sys_out= app_out=
while IFS=$'\t' read -r role member name aea size out; do
  [ "$out" != - ] || continue
  [ -f "$IN/$name" ] || absent+=("$name")
  case "$role" in os) os_out=$out ;; systemos) sys_out=$out ;; app) app_out=$out ;; esac
done < <(tool profile "$profile" --members)
[ ${#absent[@]} = 0 ] || die "missing inputs in $IN: ${absent[*]} (run scripts/fetch/fetch.sh $profile)"

if [ "$no_kernel" = 0 ]; then
  kernel=${kernel:-$ROOT/out/kernel/$P_BUILD/kernel.kc}
  [ -f "$kernel" ] || die "missing kernel collection $kernel (build it under kernel/, or pass --kernel FILE or --no-kernel)"
  if [ "$vm_backend" != xnuhost ] && [ "$allow_hosted_kernel" = 0 ]; then
    check_kernel_record_file() {
      local rec=$1 val
      [ -f "$rec" ] || return 0
      val=$("$ONEIOS_TOOL" json get --default "" "$rec" config 2>/dev/null || true)
      if [ "$val" = "oneios_hosted_defconfig" ]; then
        die "kernel $kernel has hosted build record ($rec: config=oneios_hosted_defconfig); native VM mode (--vm-backend $vm_backend) requires a native VM XNU kernel built with kernel/build-native-vm.sh (oneios_defconfig, without CONFIG_XNU_HOSTED=y) and passed via --kernel FILE (or pass --allow-hosted-kernel for testing)"
      fi
      val=$("$ONEIOS_TOOL" json get --default "" "$rec" defconfig 2>/dev/null || true)
      if [ "$val" = "oneios_hosted_defconfig" ]; then
        die "kernel $kernel has hosted build record ($rec: defconfig=oneios_hosted_defconfig); native VM mode (--vm-backend $vm_backend) requires a native VM XNU kernel built with kernel/build-native-vm.sh (oneios_defconfig, without CONFIG_XNU_HOSTED=y) and passed via --kernel FILE (or pass --allow-hosted-kernel for testing)"
      fi
      val=$("$ONEIOS_TOOL" json get --default "" "$rec" config.XNU_HOSTED 2>/dev/null || true)
      if [ "$val" = "y" ]; then
        die "kernel $kernel has hosted build record ($rec: CONFIG_XNU_HOSTED=y); native VM mode (--vm-backend $vm_backend) requires a native VM XNU kernel built with kernel/build-native-vm.sh (oneios_defconfig, without CONFIG_XNU_HOSTED=y) and passed via --kernel FILE (or pass --allow-hosted-kernel for testing)"
      fi
      val=$("$ONEIOS_TOOL" json get --default "" "$rec" hosted 2>/dev/null || true)
      if [ "$val" = "true" ]; then
        die "kernel $kernel has hosted build record ($rec: hosted=true); native VM mode (--vm-backend $vm_backend) requires a native VM XNU kernel built with kernel/build-native-vm.sh (oneios_defconfig, without CONFIG_XNU_HOSTED=y) and passed via --kernel FILE (or pass --allow-hosted-kernel for testing)"
      fi
    }
    kdir=$(dirname "$kernel")
    check_kernel_record_file "$kdir/xnu.macho.build.json"
    check_kernel_record_file "${kernel%.kc}.build.json"
    if [ "${kernel}.build.json" != "${kernel%.kc}.build.json" ] && [ "${kernel}.build.json" != "$kdir/xnu.macho.build.json" ]; then
      check_kernel_record_file "${kernel}.build.json"
      if [ -f "${kernel}.build.json" ]; then
        src_kernel=$("$ONEIOS_TOOL" json get --default "" "${kernel}.build.json" inputs.kernel.path 2>/dev/null || true)
        [ -z "$src_kernel" ] || check_kernel_record_file "${src_kernel}.build.json"
      fi
    fi
  fi
fi
if [ "$no_hook" = 0 ]; then
  if [ -n "$hook" ]; then
    [ -x "$hook" ] || die "the hook $hook is not an executable file"
  else
    hook=builtin
  fi
fi

# Fail before mounting or copying the large OS volumes if the built-in S24 Ultra hook would omit or misplace Metal.
if [ "$no_hook" = 0 ] && [ "$hook" = builtin ] && [ "$P_DEVICE" = "iPhone18,2" ] && [ "${ONEIOS_ALLOW_NO_METAL:-0}" != 1 ]; then
  metal_plugin=${ONEIOS_METAL_PLUGIN:-$ROOT/out/userland/NativeAdrenoMetal.bundle}
  [ -d "$metal_plugin" ] || die "S24 Ultra image requires $metal_plugin; build it with scripts/bg.sh metal userland/metal/build.sh"
  [ -f "$metal_plugin/oneios-target" ] || die "Metal bundle has no oneios-target: $metal_plugin"
  metal_target=$(tr -d '\r\n' < "$metal_plugin/oneios-target")
  expected_target="$P_DEVICE $P_BUILD"
  [ "$metal_target" = "$expected_target" ] || die "Metal bundle targets '$metal_target', expected '$expected_target'; rebuild with ONEIOS_METAL_TARGET='$expected_target'"
  metal_record=${metal_plugin%.bundle}.build.json
  [ -f "$metal_record" ] || die "Metal bundle has no build record: $metal_record"
  metal_record_target=$("$ONEIOS_TOOL" json get "$metal_record" target) || die "Metal build record has no target: $metal_record"
  [ "$metal_record_target" = "$expected_target" ] || die "Metal build record targets '$metal_record_target', expected '$expected_target'; rebuild the bundle"
fi

mounts=()
unmount() {
  case "$OS" in
  Linux) fusermount3 -u "$1" 2>/dev/null || fusermount -u "$1" 2>/dev/null || true ;;
  Darwin) hdiutil detach -quiet "$1" 2>/dev/null || hdiutil detach -quiet -force "$1" 2>/dev/null || true; rmdir "$1" 2>/dev/null || true ;;
  esac
}
cleanup() { for m in ${mounts[@]+"${mounts[@]}"}; do unmount "$m"; done; }
trap cleanup EXIT
# mount_ro IMAGE DIR: a read-only view of an image's volume; prints the volume's root folder.
# It runs in $(...), so the caller adds DIR to mounts itself, before the call.
mount_ro() {
  mkdir -p "$2"
  case "$OS" in
  Linux) apfs-fuse "$1" "$2" >&2 || die "apfs-fuse cannot open $1"; echo "$2/root" ;;
  Darwin)
    # -owners off: a user may read every file (the owners come from the image's records, see tree-copy below)
    hdiutil attach -readonly -nobrowse -noverify -noautoopen -owners off -imagekey diskimage-class=CRawDiskImage \
      -mountpoint "$2" "$1" 2>&1 >/dev/null | { grep -v 'is deprecated' >&2 || true; }
    [ -d "$2/System" ] || die "hdiutil cannot attach $1"
    echo "$2" ;;
  esac
}

rm -rf "$WORK"
mkdir -p "$WORK/set" "$WORK/mnt"
NEW=$WORK/set

# ---- the read-only images and the trust files: the inputs, unchanged
put() { # SOURCE NAME: hard link when the folder allows it, else copy
  mkdir -p "$(dirname "$NEW/$2")"
  ln "$1" "$NEW/$2" 2>/dev/null || cp "$1" "$NEW/$2"
}
while IFS=$'\t' read -r role member name aea size out; do
  [ "$out" != - ] || continue
  put "$IN/$name" "$out"
  case "$role" in os|systemos|app)
    tool apfs-info "$NEW/$out" >/dev/null || die "$name is not a raw APFS image (see the line above)" ;;
  esac
done < <(tool profile "$profile" --members)
[ "$no_kernel" = 1 ] || put "$kernel" "$P_KERNEL"

# ---- the Data seed: the OS volume's /private/var, then the userland hook
echo "reading $P_DATA_SOURCE of the OS volume"
owners=()
if [ -z "$os_root" ]; then
  mounts+=("$WORK/mnt/os")
  os_root=$(mount_ro "$NEW/$os_out" "$WORK/mnt/os")
  [ "$OS" != Darwin ] || owners=(--owners-from "$NEW/$os_out" --owners-path "$P_DATA_SOURCE")
fi
[ -d "$os_root/$P_DATA_SOURCE" ] || die "the OS volume has no /$P_DATA_SOURCE"
tool tree-copy "$os_root/$P_DATA_SOURCE" "$WORK/data" "$WORK/data.meta.json" ${owners[@]+"${owners[@]}"}
mkdir -p "$WORK/overlay"
: > "$WORK/owners.tsv"
tweaks=$WORK/tweaks.json
echo null > "$tweaks"
if [ -n "$hook" ]; then
  if [ "$hook" = builtin ]; then
    echo "running the userland hook: oneios-tool image tweaks hook (Rust)"
    run_hook=("$ONEIOS_TOOL" image tweaks hook --repo "$ROOT")
  else
    echo "running the userland hook $hook"
    run_hook=("$hook")
  fi
  if [ -z "$sys_root" ]; then
    mounts+=("$WORK/mnt/systemos")
    sys_root=$(mount_ro "$NEW/$sys_out" "$WORK/mnt/systemos")
  fi
  if [ -z "$app_root" ]; then
    mounts+=("$WORK/mnt/app")
    app_root=$(mount_ro "$NEW/$app_out" "$WORK/mnt/app")
  fi
  : > "$WORK/hook-info.json"
  ONEIOS_HOOK_API=1 ONEIOS_PROFILE=$(cd "$(dirname "$profile")" && pwd)/$(basename "$profile") \
  ONEIOS_BUILD=$P_BUILD ONEIOS_VERSION=$P_VERSION ONEIOS_DEVICE=$P_DEVICE ONEIOS_BOARD=$P_BOARD \
  ONEIOS_INPUTS=$IN ONEIOS_OS_ROOT=$os_root ONEIOS_SYSTEMOS_ROOT=$sys_root ONEIOS_APP_ROOT=$app_root \
  ONEIOS_DATA=$WORK/data ONEIOS_OVERLAY=$WORK/overlay ONEIOS_OWNERS=$WORK/owners.tsv \
  ONEIOS_INFO=$WORK/hook-info.json ONEIOS_EPOCH=$P_EPOCH ONEIOS_DATA_UUID=$P_DATA_UUID \
    "${run_hook[@]}" || die "the userland hook failed (exit $?); nothing was written to $SET"
  # the record: the hook and its SHA-256 (the Rust hook: "oneios-tool image tweaks", the tool's binary), the commit
  # and whether the hook's sources differ from it, the hook's summary. The keys and values are the ones the Python
  # writer here gave until 2026-11-21 (the manifest reads them again: its `tweaks` object is the same bytes).
  if [ "$hook" = builtin ]; then
    hook_name="oneios-tool image tweaks" hook_file=$ONEIOS_TOOL hook_paths=(userland tools/oneios-tool/crates/oneios-tweaks)
  else
    hook_name=$(relpath "$(cd "$(dirname "$hook")" && pwd)/$(basename "$hook")" "$ROOT") hook_file=$hook hook_paths=(userland)
  fi
  echo '{}' > "$tweaks"
  "$ONEIOS_TOOL" json set --string "$tweaks" hook "$hook_name"
  "$ONEIOS_TOOL" json set --string "$tweaks" hook_sha256 "$(sha256 "$hook_file")"
  if command -v git >/dev/null 2>&1 && commit=$(git -C "$ROOT" rev-parse HEAD 2>/dev/null); then
    "$ONEIOS_TOOL" json set --string "$tweaks" commit "$commit"
    if changed=$(git -C "$ROOT" status --porcelain -- "${hook_paths[@]}"); then
      "$ONEIOS_TOOL" json set "$tweaks" dirty "$([ -n "$changed" ] && echo true || echo false)"
    fi
  fi
  [ -z "$(tr -d ' \t\r\n' < "$WORK/hook-info.json")" ] || "$ONEIOS_TOOL" json set "$tweaks" info "$(cat "$WORK/hook-info.json")"
else
  echo "no userland hook: the seed is the OS volume's own /$P_DATA_SOURCE"
fi
cleanup; mounts=()

# the optional FairPlay kit (`--patch-fairplay`, scripts/image/corefp-stage.sh, docs/image-format.md 6 and
# docs/userland.md "App Store and FairPlay"): from local materials only, hands the extracted Apple Music
# lib set to the guest as overlay/userland/corefp and bakes it into the seed tree; the FairPlay piece itself
# is the kernel-side FairPlayIOKit bridge (series 0118, oneios-tool kernel gen fairplay, default off —
# oneios-fairplay=1), whose kernel.kc the --kernel option of the make-image run carries into the set. Off by
# default; COREFP_SRC may name the APK/XAPK or extracted dir (default inputs/corefp, then out/corefp, both
# git-ignored; nothing is downloaded here). Experimental, no release default changes.
if [ "$patch_fairplay" = 1 ] || [ -n "$COREFP_SRC" ]; then
  if [ -n "$COREFP_SRC" ] || [ -d "$ROOT/inputs/corefp" ] || [ -d "$ROOT/out/corefp" ]; then
    echo "corefp stage: the CoreFP canary of an already-built image (local materials; docs/userland.md)"
    corp_args=(--set "$NEW" --overlay "$WORK/overlay" --seed-tree "$WORK/data")
    [ -n "$COREFP_SRC" ] && corp_args+=(--libs "$COREFP_SRC")
    "$ROOT/scripts/image/corefp-stage.sh" "${corp_args[@]}" || die "the corefp stage failed (exit $?)"
  else
    die "--patch-fairplay: no local CoreFP inputs (inputs/corefp or out/corefp); extract them first with `oneios-tool corefp unpack APK DIR`"
  fi
fi

# the optional storefront-signing kit (`--patch-sapd`, scripts/image/sapd-stage.sh, docs/sapd.md): the Rust
# apd service (tools/sapd, built by scripts/sapd/build.sh into out/sapd) + hakios's Mescal inject library,
# staged into the seed tree under /private/var/oneios and the overlay, so oneios-init starts sapd at boot and
# the App Store / Weather chain can sign its requests. Local materials only (out/sapd, git-ignored); the
# default build is unchanged. The launchd-cache env injection needs the mounted OS volume root (--os-root).
if [ "$patch_sapd" = 1 ]; then
  [ -d "$ROOT/out/sapd" ] || die "--patch-sapd: no $ROOT/out/sapd — build it first with scripts/sapd/build.sh (docs/sapd.md)"
  sapd_args=(--set "$NEW" --overlay "$WORK/overlay" --seed-tree "$WORK/data")
  [ -n "$os_root" ] && sapd_args+=(--os-root "$os_root")
  "$ROOT/scripts/image/sapd-stage.sh" "${sapd_args[@]}" || die "the sapd stage failed (exit $?)"
fi

tool seed-pack "$WORK/data" "$WORK/data.meta.json" "$WORK/data.seed.tar" --epoch "$P_EPOCH" --owners "$WORK/owners.tsv" > "$WORK/seed.json"
if [ "$seed" = apfs ]; then
  "$ROOT/scripts/image/seed-apfs-macos.sh" "$WORK/data.seed.tar" "$NEW/$P_SEED" "$P_DATA_UUID" "$profile"
  "$ONEIOS_TOOL" json set --string "$WORK/seed.json" format apfs-raw
else
  mv "$WORK/data.seed.tar" "$NEW/$P_SEED"
fi
if [ "$vm_backend" != xnuhost ]; then
  mkdir -p "$WORK/overlay/userland"
  conf_file=$WORK/overlay/userland/xnuhost.conf
  if [ -f "$conf_file" ]; then
    awk '!/^[[:space:]]*(vm-backend|hw-backend)[[:space:]]*=/' "$conf_file" > "$WORK/xnuhost.conf.tmp"
    mv "$WORK/xnuhost.conf.tmp" "$conf_file"
  fi
  printf 'vm-backend=%s\nhw-backend=auto\n' "$vm_backend" >> "$conf_file"
  echo "vm-backend: $vm_backend (native VM kernel + Project Treble hw-backend=auto; no xnuhost required on unlocked devices)"
fi
if [ -n "$(find "$WORK/overlay" -mindepth 1 -print -quit)" ]; then
  [ -z "$(find "$WORK/overlay" -mindepth 1 ! -type f ! -type d -print -quit)" ] || die "the hook put something other than files and folders in the overlay"
  cp -R "$WORK/overlay" "$NEW/overlay"
fi

# ---- manifest, check, replace the old set, pack
margs=(--seed-info "$WORK/seed.json" --tweaks "$tweaks")
[ ! -f "$IN/inputs.json" ] || margs+=(--inputs "$IN/inputs.json")
tool manifest "$profile" "$NEW" "${margs[@]}"
tool verify "$NEW"
rm -rf "$SET"
mv "$NEW" "$SET"
chmod -R u+w "$WORK"; rm -rf "$WORK"
echo "image set: $SET"
if [ "$pack" = 1 ]; then
  tool pack "$SET" "$OUT/$P_ARCHIVE"
  tool verify "$OUT/$P_ARCHIVE"
  echo "archive: $OUT/$P_ARCHIVE (+ .sha256). Import it in the OneOS fork's app; never upload it."
fi
