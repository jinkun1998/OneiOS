# sapd: the App Store's action signature, made on the phone (Rust)

`tools/sapd` is a small storefront-signing service, written in Rust by OneiOS as a clean port of
[ipatool](https://github.com/majd/ipatool) v2.7.0's SAP (Mescal) engine. On the iOS boot it listens on
`127.0.0.1:8099` and answers `POST /sign` from the App Store / Weather chain, producing the
`X-Apple-ActionSignature` that Apple's storefront-token, catalog and Today/Weather requests must carry.
The App Store / Weather catalog can then be browsed — **without an Apple ID and without signing in**.

It runs **beside** the FairPlayIOKit kernel bridge of PR #110
(`kernel/patches/oneios-hosted/fairplay`, series 0118, `oneios-fairplay=1`): the kernel bridge keeps
fairplayd's IOKit channel complete (a working FairPlay channel — device identity, keyseed, verify, device
type), and sapd makes the *signature* the storefront chain needs. The two are different layers of the same
chain and both run.

## The honest boundary

**sapd signs; it does not decrypt or bypass.** The signature comes from Apple's own software — the macOS
CoreFP binary, run under the Unicorn emulator — so it has no Secure Enclave and no Apple-issued per-device
key. Apple's servers still decide what a given signature may buy. Specifically:

- **Works**: storefront / catalog / Today / Weather browse as content (the reference manifest is hakios's
  "App Store catalog", checked on Darwin 27). The `X-Apple-ActionSignature` header is present and
  authorised.
- **Not attempted**: app download/install, Apple Music content streaming, playback licenses, any purchase
  bypass. Those stay **gated by Apple's server-side device recognition** — the same honest line:
  Apple's servers accept or refuse the signature. This is the design, not a secret.

Signing happens on the phone's own Wi-Fi (sapd does the small SAP setup handshake with Apple once, then
signs from then on). Nothing runs on a host computer.

## What it is

The reference engine (`ipatool/internal/sap`, MIT) runs Apple's **x86-64 CoreFP** from a macOS 10.9
update in the **Unicorn emulator** (which translates x86-64 to arm64 while it runs), and does SAP's setup
handshake with Apple once, then signs whatever it is given. This is the `tools/sapd` Rust crate — a
byte-compatible port of that state machine: the same phases (assets → machine open → initialize →
certificate → exchange → sign), the same numbers, the same boundary. The port is a from-scratch Rust
implementation of the protocol (not a copy of the Go code), verified against the reference's own image
data on this host.

The crate is one source tree that builds for two targets (`scripts/sapd/build.sh`):

| Target | Use |
|---|---|
| Host (linux/macOS) | the build-time asset fetch and the host tests (`scripts/sapd/host-test.sh`) |
| `aarch64-apple-ios` | the phone binary `sapd-ios`, ldid-signed with `tools/sapd/sapd-ent.plist` |

Modules (`tools/sapd/src`): `assets` (the four pinned Apple files, fetched by byte range from Apple's
update package and verified by size + SHA-256), `xar` + `cpio` (the container readers), `machimage`
(Apple's x86-64 Mach-O: fat slice, segments, symbol table, export trie, dyld rebase/bind opcodes —
verified to match go-macho's lists exactly for CoreFP/CommerceKit/CommerceCore), `unicorn` (the Unicorn C
API FFI), `machine` + `shims` (the SAP guest: memory regions, scratch, SysV calls, the entry points, and
the shim services the Apple binaries import), `protocol` (the SAP setup certificate GET + exchange POST),
`signer`, `service` (the HTTP `/sign` + `/healthz` surface on the loopback).

## The build

`scripts/sapd/build.sh` (no Python, no Go module in the tree, no Apple file in the repo — everything it
downloads or builds lands in git-ignored `out/`):

```
scripts/sapd/build.sh [--out DIR] [--host] [--ios] [--inject] [JOBS=N]
```

1. **Unicorn 2.1.4** — the pinned tarball (SHA-256 checked), with ipatool's iOS patch
   (`tools/sapd/patches/unicorn-ios.patch`, MIT, credited in docs/references.md), built by cmake into a
   static `libunicorn.a` for the host and/or for arm64-apple-ios.
2. **The Rust crate** — `cargo build` for the host (the asset fetch + tests) and/or `--target
   aarch64-apple-ios` for the phone; the iOS binary is signed with ldid + `tools/sapd/sapd-ent.plist`
   (`get-task-allow`, `no-container`, `dynamic-codesigning` — the emulator generates code).
3. **The Apple assets** — `sapd assets fetch` (the Rust binary) pulls the four pinned files from Apple's
   OS X 10.9 update package, verifies them, and caches them under `out/sapd/sapd-home/.../apple-assets-v2`.
4. **The inject dylibs** (opt-in `--inject`, needs the iOS SDK + ldid) — hakios's `inject_mescal.m` +
   `inject_store.c`, fetched from a pinned hakios commit and compiled with the repo's `scripts/ios`
   toolchain into `out/sapd/lib/libhakios-mescal.dylib` / `libhakios-store.dylib`.

Result (`out/sapd`, the reference's `SAPD_DIR`): `sapd-ios`, `sapd-host`, the four Apple files under
`sapd-home/`, and the inject dylibs under `lib/`.

**What this build host has:** cargo/rustc, clang + llvm tools, cmake, ninja, curl, network to Apple —
so the host binary, the asset fetch, the engine and the real signature are all **tested here**
(`scripts/sapd/host-test.sh`). **What is missing here** for the full phone build: the `aarch64-apple-ios`
Rust target's **ld64 linker** (`scripts/setup/ios-toolchain.sh --ld`), `ldid`, and (for the dylibs) the
theos-equivalent SDK — those are built/fetched on the Mac or on a host that has them. The iOS cross-link
and the inject dylib are the only unbuilt steps; they are mechanical (same Rust/C sources).

## Staging into the image (opt-in)

`sapd` is too big for the RAM disk, so it goes in the flash image like the reference. On OneiOS the
mapping is:

- **the seed tree** (`/private/var/oneios` on the guest): `oneios/sapd/sapd-ios`, the four Apple files
  under `oneios/sapd/sapd-home/.../apple-assets-v2`, `oneios/sapd/lib/*.dylib`, and a **oneios-init
  service** (`oneios/services.d/sapd.conf` + `oneios/enabled/sapd`) that starts sapd at boot — the repo's
  own service manager (docs/userland.md), the equivalent of hakios's `rc.jobs` line. sapd reads its
  asset cache read-only from flash and sets its own `HOME` to `sapd-home`.
- **the overlay** (`overlay/userland/sapd`) — the same files for the runtime to hand the guest.
- **the launchd compiled cache** (optional, `--os-root`): adds
  `EnvironmentVariables: DYLD_INSERT_LIBRARIES=/private/var/oneios/sapd/lib/libhakios-mescal.dylib` to
  the store/AMS daemons (`--procs`, default `appstored amsaccountsd accountsd itunesstored itunescloudd
  jetpackassetd weatherd weatherservicesd`). The inject library only hooks processes that carry the AMS
  Mescal classes and does nothing in the others; when sapd does not answer each hook falls back to the
  phone's own (broken) path, so the default-off build is safe.

The stage command is `oneios-tool image sapd-patch` (tools/oneios-tool/crates/oneios-sapd), wrapped by
`scripts/image/sapd-stage.sh`, and `scripts/image/build.sh --patch-sapd` drives it at the right point of
a make-image run — mirroring `--patch-fairplay`. **Off by default; the default image is byte-for-byte
unchanged; no S24 Ultra default is flipped.**

The inject library is **hakios's own code** (`components/apple-id/src/inject_mescal.m`,
`inject_store.c`; MIT for hakios's own work — docs/references.md), fetched from a pinned hakios commit and
built here; it does not embed Apple code (it hooks Apple's ObjC classes at runtime) so it is not
committed — it is built from hakios's pinned sources, credited in docs/references.md, and the exact
pinned commit is in `scripts/sapd/build.sh` (`HAKIOS_INJECT_COMMIT`).

## Host tests

`scripts/sapd/host-test.sh` runs on the build host:
1. `cargo test` in `tools/sapd` — config/protocol validation, the cpio + XAR readers, the Mach-O loader
   and its dyld rebase/bind decode (the host test cross-checks the decoded lists against the pinned
   Apple files; the port's lists matched go-macho's exactly), and the HTTP surface.
2. the four pinned Apple files fetched and SHA-256 verified (network, cached).
3. the **full engine against Apple's real servers**: signer build (cert from `s.mzstatic.com`, setup
   exchange to `fpinit.itunes.apple.com`) and a real `/sign` — a 501-byte `X-Apple-ActionSignature`.
4. the HTTP surface over the loopback (`POST /sign` 200, `GET /healthz` ok).

Not covered here: the `aarch64-apple-ios` cross-link and the inject dylib (need the SDK/ld64/ldid), and a
phone boot (the Mac drives the phone).

### What a staged boot on the phone must show

From `phone log --save FILE` (or a pulled ioslog) once the kit is staged and `--patch-sapd` was used:

```
oneios-init: start sapd            (or the sapd service's start line in state/status)
sapd: listening on 127.0.0.1:8099  right after boot
sapd: signer ready                 once Wi-Fi is up and the SAP setup handshake has finished
sign(N bytes) -> signature N bytes one line per signature asked for
hakios: mescal: … -> sapd …        the inject hook delegating a sign to sapd
```

Before Wi-Fi connects sapd may log `warning: initial signer setup failed (will retry on first request)` —
normal; the first `/sign` rebuilds the signer. The App Store open on Today with its stories and Weather
showing a forecast are the acceptance proxies.

## References

- `ipatool` v2.7.0 `internal/sap` (MIT) — the protocol state machine this crate ports; `tools/sapd` is a
  clean Rust re-implementation, not a copy.
- `oosexgang/hakios-xnu-kernel` (MIT for its own work) tools/sapd + components/apple-id inject — the
  reference integration (the STOREFRONT wiring) this OneiOS feature is mapped from; `inject_mescal.m` /
  `inject_store.c` are fetched and built from it. docs/references.md.
- `unicorn-engine` 2.1.4 (GPL-2.0 for its own code) — the emulator; built as a static lib, never
  redistributed here (out/ is git-ignored).
- Apple's OS X 10.9 update package — the source of the four pinned files (Apple's code; fetched, never
  committed).

## Not one-boot probe

This is a real service (a signer + a boot job + an opt-in image stage), not a probe. The only "probe"
surface is a cheap lasting `sign(N bytes) -> …` log line that a staged boot needs to prove the chain.