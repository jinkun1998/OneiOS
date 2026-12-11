# Galaxy Z Fold4 (SM-F936B) Port & Milestones

> **Status (`2026-12-10`):** Boots **iOS 27.2.1 (`24B91034`, `iPhone19,4` / `V68AP`)** to Home Screen, opens apps, uses **Wi-Fi**, **Control Center**, **Bluetooth**, **Audio**, **S Pen**, **Haptics**, **Sensors**, and returns cleanly to One UI on stock Android 16 (Linux `5.10.252`). Zero-copy **`kgsl-vbo`** (chunked `4 MiB` `/dev/dma_heap/system` slices, per-context `6144 MiB` VBOs, wildcard + foreground-yielding async `4 MiB`-sliced background unbind, leaf `SmmuBindGate`, `virtio-gpu-f` `nice = -5`, Fold4 VBO cache sizing + `oneios-idle-dl-fps=1`) and **single-pass NEON direct-to-AHB display** (`1281 x 4 MiB` chunks at `5120 MiB` guest RAM, early `Done` ack before Binder `unlock_and_post`, `oneios-display` `nice = -10` + P-core fit `uclamp`, `oneios-display-trim-layers=1`) are phone-verified on Fold4 (Boots 25–30), reaching first frame in `+75.0 s`, `0.1 ms` mean display wakeup, settled `confirmed after` `1.9–2.2 ms`, settled `oneios-gpu-report` `3.47 ms` (`77.1% < 4 ms`, `98.8% < 8 ms`), `-76.7%` `BIND_RANGES` ops (`535.9k`, `4.58 s` total), `-58%` hangs (`36` / `50.3 s`, `-64.8%` duration), `0` compressor-thrashing jetsam kills, settled `nominal` thermal (`34.7 C` case, `48.7–54.3 C` SoC), and settled `188–195%` host CPU (`xnuhost 32–36%`). Boots 45–48 added the phone-built Fold4 `24B91034` kernel path and made the Fold4 host row append `com.apple.chronod` to the default disabled-job list; the nine-gesture automation now runs twice per boot, with the second burst at `402.7–502.9 ms` touch p95 and `270–358%` host CPU.

## Demo Video (2026-12-06)

Shows iOS 27.2.1 (`24B91034`) running on **Galaxy Z Fold4 (`SM-F936B`)**: Home Screen, opening apps, Wi-Fi, and Control Center (`kgsl-svm` + `metal2vulkan-rt` + Turnip; UI slightly laggy prior to `kgsl-vbo` on-device optimization):

https://github.com/user-attachments/assets/f8e98ebb-fdb5-4bd8-8a6a-9f1b3f9132be

---

## Milestone Status (`2026-12-06` Boots 13–22 & `2026-12-07` Boots 23–27)

| Area | State | Verified Details | Verification Scope |
|---|---|---|---|
| **Boot to Home Screen & Return** | ✅ works | Boots to Lock Screen & Home Screen, opens apps and Control Center; Volume Up + Volume Down returns cleanly in place (`Enforcing`) to One UI | Phone-booted (`2026-12-06` / `2026-12-07`, Boots 13–27) |
| **3D GPU (`Adreno 730`)** | ✅ works | `metal2vulkan-rt` + Turnip over zero-copy `kgsl-vbo` (`32 x 6144 MiB` per-ctx VBOs, `4 MiB` `/dev/dma_heap/system` slices, wildcard + async `2 MiB`-sliced unbind, `124–900 MHz`, `gpu-anim-hold-ms=1500`); `kgsl-svm` kept as automatic fallback | Phone-booted (Boots 25–27) |
| **Zero-copy `kgsl-vbo`** | ✅ works | [`gpu3d_kgsl_vbo.rs`](../runtime/xnuhost/src/gpu3d_kgsl_vbo.rs) (`Route 2A`, `/dev/dma_heap/system` `4 MiB` chunks + per-ctx VBO + async background `unbind_worker`); `unbacked 0, refused 0, not retired 0`, peak `KGSL kernel_max 1.50–1.88 MiB` | Phone-booted (Boots 25–27) & `gpu3d_kgsl_vbo::tests` (12/12) |
| **ARMv9.5 CSSC (`v95`)** | ✅ works | `mlock2(MLOCK_ONFAULT)` `2 MiB` trampoline + `48 MiB` shadow + `12 MiB` subcache pools (`cssc_fd`); `+0/+0` unlowered traps | Phone-booted (Boot 21+) |
| **Inner Folding Display** | ✅ works | `1812x2176@120` panel presenting `2007x2412@3x` (`669x804` pt) BGRX sRGB via chunked AHB direct copy (`XHDC`/`XHDB` `961–1025 x 4 MiB` chunks, `display-ack=send`) + non-direct `scanout_write_gen` elision; `0` fallback copies after startup | Phone-booted (Boots 26–27) & `oneios-display` (40/40) |
| **Touch & S Pen** | ✅ works | `sec_touchscreen` (`event14`) & `sec_e-pen` (`event17`) with pressure (`0..4095`), distance (`0..255`), and tilt | Phone-booted |
| **Wi-Fi & AirDrop/AirPlay** | ✅ works | `wlan0` AF_PACKET + vendor HIDL `ISupplicant`, `wifip2pd` / `airplayd` enabled | Phone-booted |
| **Bluetooth** | ✅ works | Android 12 vendor HIDL `IBluetoothHci@1.0`; controller initializes cleanly and receives LE advertising packets | Phone-booted |
| **Audio output** | ✅ works | `oneios-audio` AAudio MMAP exclusive (`48000 Hz` stereo, `599` frames / `12 ms` measured latency, `0` underruns) | Phone-booted |
| **Haptics** | ✅ works | `/dev/input/event12` (`sec_vibrator_inputff`) sine effects (`4..10 ms`) | Phone-booted |
| **Hardware Video Encode** | ✅ works | Qualcomm MediaCodec `c2.qti.hevc.encoder` (`encoder-10bit=8bit`, 8-bit safe default) | Phone-booted (Boot 14+) |
| **Sensors & Battery** | ✅ works | Qualcomm SSC/QRTR (`service 400`) `lsm6dso` accel/gyro/mag + `TCS3407 Light` ALS (`sensors-hz=25` + host ODR downsampling `should_emit_motion`); `/sys/class/power_supply` | Phone-booted (Boot 19+) |
| **CPU & Memory Tuning** | ✅ works | Reversible Qualcomm `core_ctl` un-isolation (`cpu4 2→3`, `cpu7 0→1`), reversible `walt` tuning (`up=0`/`down=20000`), `ram-gpu-reserve=256M` (`4864–5120 MiB` guest RAM on zero-copy `kgsl-vbo`), `gpu-level=hold`, `cpu-ui-hold-ms=20`, `oneios-edge-pullback=1`, `thermal-cap-uclamp-max=640`, `thermal-cap-dwell-ms=60000`, `ONEIOS_CPU_FAST_FIRST=1`, `ONEIOS_CPU_PIN_CORE_CTL=1`, reversible `takeover-swappiness=10`, `oneios-protect-runs=1`, `oneios-display-trim-layers=1`, `oneios-idle-dl-fps=1`, and Fold4 VBO `oneios-bb-block-mib=4 oneios-bb-reserve-ms=30000 oneios-bb-idle-ms=15000 oneios-bb-idle-max-mib=128 oneios-bb-bo-cache-mb=96` | Phone-booted (Boot 32; `core_ctl`/RAM Boot 22, `walt`/`swappiness` Boot 23) |
| **Dual-panel / Hinge & Camera** | 🟡 in progress | Cover touch (`sec_touchscreen2`) & `SW_LID` (`event5`) unit-tested (`8 passed`), HIDL `ICameraProvider` checked standalone; full iOS session integration pending | Host/standalone tested only |

---

## Zero-Copy `kgsl-vbo` & Chunked Direct Display Benchmark (`2026-12-07`, `SM-F936B`)

All four boots ran the 9-gesture UI benchmark (Home unlock, swipes, Control Center open/dismiss, app launch, 3 scrolls) + post-gesture settle:

| Metric | Boot 23 (`kgsl-svm`) | Boot 25 (`kgsl-vbo` v1: shared `192G` VBO) | Boot 26 (`kgsl-vbo` v2: per-ctx VBO + chunked direct display) | Boot 27 (`kgsl-vbo` v3: + async `2 MiB`-sliced bg unbind) |
|---|---|---|---|---|
| **First frame (`guest ready`)** | — | `+76.5 s` | `+86.7 s` | `+86.3 s` |
| **Display path** | `memfd` direct copy | Fallback `xnuhost` copy (`2,829` flushes) | Chunked direct (`961 x 4 MiB`), **`0` fallback flushes after init** (`2,192` direct frames) | Chunked direct (`1025 x 4 MiB`), **`0` fallback flushes after init** (`1,722` direct frames) |
| **KGSL bind ops (time)** | — (copy SVM) | `4,204,162` (`43.11 s`) | `539,523` (`4.22 s`) | `591,936` (`5.19 s`) |
| **KGSL unbind ops (sync / bg)** | — (copy SVM) | `3,823,547` (`17.92 s` sync) | `421` (`1.74 s` sync) / `0` bg | **`1` (`81 us` sync) / `881` (`1.55 s` async bg)** |
| **Peak `KGSL kernel_max`** | `1,757 MiB` (`1,842,176,000` B) | `3.19 MiB` (`3,342,336` B) | **`1.50 MiB`** (`1,572,864` B) | **`1.88 MiB`** (`1,966,080` B) |
| **Guest GPU report (`oneios-gpu-report`)** | Active idle `16.3–19.7 ms` (late idle `13.9–15.0 ms`), `0` `<4 ms` | Gesture stalls / fence timeout `+1` | Settled `3.31–3.51 ms` (`65–70/90` `<4 ms`); gesture peak `1,581.0 ms` (worst `10 s` mean `259.3 ms`) | Gesture peak **`910.9 ms`** (worst `10 s` mean **`76.2 ms`**), `0` fence timeouts, `6/9` touch-downs got frames (`77.8–391.5 ms`) |
| **Settled host CPU / `xnuhost` / SoC** | `125–330%` / `48–102%` / `36.4–55.4 C` (no 9-gesture settle parity) | Did not settle (`751–776%` / `283–370%` / `84.8 C` / case `45.9 C`) | Settled `+333.5 s`: `268%` / `49%` / `55.9 C` / case `39.1 C` | Settled `+334.6 s`: **`200%`** / **`48%`** / **`49.5 C`** / case **`38.3 C`** (`moderate -> light`) |
| **`ioslog-health` (hangs / watchdog / jetsam / crashes)** | `133` (`173.6 s`) / `90` / `39` / `88` | `131` (`158.0 s`) / `88` / `19` / `20` | `55` (`108.6 s`) / `46` / `3` / `27` | **`79` (`85.6 s`, longest `11.65 s`, `12` `>1 s`) / `32` / `2` / `20`** |
| **Errors (`unbacked` / `refused` / `not retired` / `panics`)** | `0` panics | `0 / 0 / 0 / 0` | `0 / 0 / 0 / 0` | `0 / 0 / 0 / 0` |

### Boot 28 (Wave 2: softpin scanout elision, 2-worker slow lane, single-pass direct-to-AHB display)

Phone-booted on the Fold4 (`out/session-logs/fold4-boot28-*`; same 9 gestures as Boot 27, but spaced ~10 s apart and with only ~160 s of settling, so the late-settle row is not comparable). Host-tested: `gpu3d_kgsl_vbo::tests` 12/12, `virtio_gpu` 17/17 (4 new `concurrent_tests`), `display::tests` 24/24, `oneios-display` 51 passed + 1 ignored (run as root on the phone), Android `clippy -D warnings` clean.

| Change | Cause fixed | Boot 28 proof line |
|---|---|---|
| `kgsl-vbo` `ccmd_gem_submit`: a render-class submit counts as touching the scanout when a bound scanout BO is in the context, not only when it is listed in `bos[]` (Turnip soft-pins) | `scanout_write_gen` stayed `0`, so no unchanged flush was ever elided (Boots 26-27: `0` elided lines) | `display: 10 s: 86 / 173 / 225 unchanged no-GPU scanout flushes elided` |
| `virtio_gpu`: `SLOW_WORKERS = 2`, per-context FIFO, `ctx 0` unref barrier, attach after create ordering, `fast_wait_res` context first | one slow thread bound every app's BOs; `BIND_RANGES` bursts of `540-922 ms` per 10 s serialised behind it | `kgsl-vbo` bg unbind and bind overlap; gesture `oneios-gpu-report` peak `700-711 ms` (Boot 27: `910.9 ms`) |
| `oneios-display`: `Snapshot::update_direct_into_buffer` reads guest RAM once, CRC32C-hashes tiles, and writes only changed/stale tiles (B/R swap + alpha in register) straight into the write-only AHB; unchanged frames `unlock_discard` (no post) | two full-screen CPU copies (`~12 ms` mean, `34-55 ms` max) and `~74 MiB` DRAM traffic per scroll frame | `display.log`: `direct-ahb single-pass enabled`; read+copy `4.8-6.0 ms` mean (max `13.9-17.9 ms`) on `58-61%`-changed scroll frames; `16%` of a core (Boot 27: `21-23%`) |

Not proven better: SoC peaked at `84.8-88.0 C` as in Boot 27 (`84.4 C`) under the same load; `ioslog-health` hangs `141` (`151.9 s`) vs `79` (`85.6 s`) in Boot 27, but this boot had a longer gesture window, so it is not a like-for-like regression or win. Touch-to-first-frame was `16.6-373 ms`, `4` of `~12` touch-downs got no frame. Next: an A/B boot with `ONEIOS_DISPLAY_DIRECT_AHB=0` and `SLOW_WORKERS=1` to attribute the hangs.

### Boot 29 (Wave 3: Fold4 host defaults, `ram-gpu-reserve=256M`, contention guards, NEON copy+CRC32C + async Binder ack, `2026-12-08`)

Phone-booted on the Fold4 (`out/session-logs/fold4-boot29-*`: 9 standard percentage gestures spaced `5 s` apart after `+35 s` post-ready, `120 s` settle before `pull-log`, clean `One UI restored in place`). Unit-tested and clippy clean: `xnuhost-abi` (`18/18` host), `oneios-phone host::tests` (`3/3` host), Android `clippy -D warnings` (`xnuhost-abi`, `onebridges`, `xnuhost`, `oneios-display` with & without `--features jni`), and on-device root tests (`hw::test_hw_backend` `2/2`, `oneios-display` `52/52` + `1` ignored bench, `gpu3d_kgsl_vbo::tests` `13/13`, `virtio_gpu` `18/18`, `display::tests` `24/24`). Note: running `onebridges` (`5` repo-header checks) or `xnuhost config::tests` (`5` tests without `--host-device none` auto-detecting the live Fold4) on-device hit expected pre-existing phone-environment assumptions.

| Change | Cause fixed | Boot 29 proof line / comparison vs Boot 28 |
|---|---|---|
| `galaxy-zfold4` host defaults ([`host_device.rs`](../runtime/bridges/hw/host_device.rs), [`config.rs`](../runtime/xnuhost/src/config.rs)): `ram-gpu-reserve=256M`, `gpu-level=hold`, `cpu-ui-hold-ms=250`, `thermal-cap-uclamp-max=448`, `thermal-cap-dwell-ms=120000`, `ONEIOS_CPU_FAST_FIRST=1`, `ONEIOS_CPU_PIN_CORE_CTL=1`, `boot-args-add=oneios-cpufreq-classes=0x3c8 oneios-malloc-reclaim=backboardd,SpringBoard oneios-icons-generation=8 oneios-gpu-role=1`, and `oneios-bb-*` BO limits gated to `gpu-kgsl=svm` | `kgsl-vbo` uses `< 2 MiB` KGSL kernel memory (`1.88 MiB` max in Boot 29) instead of `1536 MiB` `kgsl-svm`, leaving iOS starved at `3072 MiB` with `vm-compressor-thrashing`; `config.rs` also throttled `backboardd` BO caches under `kgsl-vbo` | `ram=auto`: **`4864 MiB`** (`1217 x 4 MiB` chunks vs Boot 28 `3072 MiB`); first frame **`+75.9 s`** (Boot 28 `+93.0 s`); `oneios-cpufreq` `0x3c8`, `oneios-malloc-reclaim`, `oneios-icons` gen `8`, `oneios-gpu-role` all active; **`0` `xnuhost` jetsam kills**, `ioslog-health` jetsam `2` (`per-process-limit`, **`0` compressor-thrashing**, Boot 28 `9`), hangs `86` (`142.8 s`, Boot 28 `141` / `151.9 s`), `xpc-timeouts` `36` (Boot 28 `132`), crashes `20` (Boot 28 `30`) |
| `kgsl-vbo` ([`gpu3d_kgsl_vbo.rs`](../runtime/xnuhost/src/gpu3d_kgsl_vbo.rs)) & `virtio_gpu` ([`virtio_gpu.rs`](../runtime/xnuhost/src/virtio_gpu.rs)): global foreground `global_active_binds` + `render_in_flight` (`RenderFlightGuard`) cause `unbind_worker` to yield below `BG_UNBIND_HIGH_WATER=64`; `Lanes::pick_slow_job` holds the 2nd slow worker idle instead of launching an unrelated context when `fast_wait_res` matches an active context | Background unbinds and unrelated slow blobs contended on KGSL's shared process SMMU pagetable lock alongside foreground `BIND_RANGES` and render submits | Settled `kgsl-vbo 10s`: `avg 4.05 ms` (`gpu 4.01 ms`, `max 10.21 ms`); `oneios-gpu-report` settled `4.33 ms` (`70/90` `< 4 ms`, `0` `> 16 ms`); host CPU **`172%`**, `xnuhost` **`50%`**, guest **`43%`**, SoC **`51.0 C`** (`light`) |
| `oneios-display` ([`snapshot.rs`](../runtime/display/src/xhd/snapshot.rs), [`run.rs`](../runtime/display/src/xhd/run.rs)): AArch64 NEON `vld1q_u8`+`vqtbl1q_u8`+`vorrq_u8`+`__crc32cd` fused copy+swap+hash; non-`OPTION_SERIAL_POST` direct-AHB frames publish `direct_result` (`Done`) and notify `read_loop` before blocking on `AHardwareBuffer_unlock` + `ASurfaceTransaction_apply` Binder IPC | `read_loop` waited ~`2.0–2.6 ms` extra per frame for SurfaceFlinger Binder IPC after the AHB write copy had already finished, and tile copy+swap used scalar 64-bit masks | Settled `confirmed after: mean 2.3–2.5 ms, max 3.5–5.2 ms` (Boot 28 `4.4–5.8 ms`, ~50% lower end-to-end ack latency); `display.log`: settled read+copy `mean 2.0–2.2 ms, max 2.5–3.3 ms` (`6%` core at `90` frames/10 s), `94%`-changed frame `mean 5.8 ms`; `85` unchanged scanout flushes elided |

Remaining bottlenecks before daily-use smoothness: during the gesture window (`387792–387945`), extension/poster churn (`CollectionsPoster`, `RhizomePoster`, `WidgetRenderer`, `StocksWidget`, `videocodecd`) drove `100k–172k` `BIND_RANGES` page binds (`905–2029 ms` / 10 s across `250–410` calls), `85.2 C` SoC peaks, `6/9` gestures missing immediate post-touch guest frames (3 measured: `154.6`, `169.9`, `277.9 ms`), and `8` `vkCreateDevice` extension `no-device` memory allocation failures (`DockFolderViewService`, `RhizomePoster`, `CollectionsPoster`).

### Boot 30 (Wave 4: `SmmuBindGate`, `oneios-bb-*` VBO cache, `oneios-protect-runs`, `nice = -10` display / `nice = -5` GPU fast lane, `cpu-ui-hold-ms=100`, `2026-12-08`)

Phone-booted on the Fold4 (`out/session-logs/fold4-boot30-*`: same 9 percentage gestures spaced `5 s` apart after `+35 s` post-ready, `120 s` settle before `xnuhost`/`display` snapshot and clean `phone return`, `ioslog` pulled after return). Unit-tested, formatted, and clippy clean: `oneios-phone host::tests` (`3/3` host), `xnuhost-abi` (`18/18` host), Android `clippy -D warnings` (`xnuhost`, `oneios-display` with `+crt-static` and `--features jni`), and on-device root tests (`hw::test_hw_backend` `2/2`, `t_xnuhost tests_xiaomi_mi_a3` `2/2`, `t_xnuhost gpu3d_kgsl_vbo::tests` `14/14`, `t_xnuhost virtio_gpu` `19/19`, `t_xnuhost display::tests` `24/24`, and 3 consecutive runs of `t_display` `53 passed; 0 failed; 1 ignored` after adding the `#[cfg(test)]` `queue_first_direct_frame` synchronization helper).

| Metric | Boot 28 | Boot 29 (Wave 3) | Boot 30 (Wave 4) |
|---|---|---|---|
| **Guest RAM / First frame** | `3072 MiB` / `+93.0 s` | `4864 MiB` (`1217 x 4 MiB`) / `+75.9 s` | **`5120 MiB` (`1281 x 4 MiB`) / `+75.0 s`** |
| **Total `BIND_RANGES` ops / calls / ms (`us/op`)** | `895,601` / `2,614` / `8,471.7 ms` (`9.46`) | `2,303,510` / `6,090` / `23,452.8 ms` (`10.18`) | **`535,864` (`-76.7%`) / `1,498` (`-75.4%`) / `4,578.7 ms` (`-80.5%`, `8.54 us/op`)** |
| **Async `bg` unbind ops / ms & blobs made** | `1,960` / `4,154.0 ms`; `1,395` blobs | `4,751` / `9,456.2 ms`; `2,622` blobs | **`562` / `1,775.3 ms` (`-81.2%`); `606` blobs (`-76.9%`)** |
| **Display wakeup delay (`display.log`)** | — | `10–49 ms` under contention | **`0.1 ms` mean (`0.2–1.1 ms` max settled; `3.1–3.6 ms` mean / `16.6 ms` max boot burst)** |
| **Display copy / `confirmed after` settled** | `confirmed after 4.4–5.8 ms` | copy `2.0–2.2 ms`; `confirmed after 2.3–2.5 ms` | copy **`1.6–1.8 ms`**; **`confirmed after 1.9–2.2 ms` (`3.2–5.3 ms` max)** |
| **Settled GPU report (`oneios-gpu-report`)** | `0` `<4 ms` bursts | `4.33 ms` (`70/90 < 4 ms`) | **`3.47 ms` (`832/1,079` = `77.1% < 4 ms`, `98.8% < 8 ms`, `0 > 32 ms`)** |
| **Gestures responded (`touch -> next frame`)** | `4` of `~12` missed (`16.6–373 ms`) | `3/9` (`154.6, 169.9, 277.9 ms`) | **`5/9` (`101.7, 126.8, 179.7, 389.8, 390.8 ms`; `4/9` `no guest frame`)** |
| **`vkCreateDevice` `no-device` failures** | — | `8` (`DockFolder`, `Rhizome`, `Collections`) | **`2` (`-75%`: `DockFolderViewService`, `MercuryPosterExtension`)** |
| **`ioslog-health` hangs (total s)** | `141` (`151.9 s`) | `86` (`142.8 s`) | **`36` (`50.3 s` — `-58%` count, `-64.8%` duration; longest `7.93 s`)** |
| **`ioslog-health` watchdog / xpc / jetsam / crash** | `47` / `132` / `9` / `30` | `70` / `36` / `2` (`0` thrash) / `20` | `56` / `36` / **`3` (`per-process-limit`, `0` thrash)** / `24` (`0` encode-fail) |
| **Settled thermal / host CPU / `xnuhost`** | Did not settle fully | `light` / `172%` / `xnuhost 50%` / `51.0 C` SoC | **`nominal`** (`34.7 C` case, `48.7–54.3 C` SoC) / `188–195%` / **`xnuhost 32–36%`** |

Key Wave 4 observations:
- `oneios-bb-*` on VBO (`oneios-bb-block-mib=4 oneios-bb-reserve-ms=30000 oneios-bb-idle-ms=15000 oneios-bb-idle-max-mib=128 oneios-bb-bo-cache-mb=96`) cut total BO creation from `2,622` to `606` (`-76.9%`) and total `BIND_RANGES` ops from `2.30M` to `535.9k` (`-76.7%`).
- `oneios-idle-dl-fps=1` clamped SpringBoard's idle `15..120, 15` link to `1 Hz`, holding `10–14` frames/`10 s` at `6.18 ms` GPU mean (`389880..389970`) until Gesture 9 opened Spotlight (`90` frames/`10 s` at `3.47 ms` GPU mean).
- `oneios-protect-runs=1` coalesced `28,338` single-span and `2,935` multi-run flushes (`7,375` runs); `SmmuBindGate` + `UNBIND_SLICE_BYTES = 4 MiB` + `BG_UNBIND_HIGH_WATER = 512` reduced bg unbinds by `-81.2%` (`1,775.3 ms`).

Remaining Wave 4 bottlenecks targeted next:
1. **`policy4` (`96%` top, `2,671/2,745 MHz`) & `policy7` (`95%` top, `3,067/3,187 MHz`) pinned near max clocks even when settled `busy 8–12%`**, largely sustained by `cpu-ui-hold-ms=100` overlapping `~9 Hz` (`111 ms`) idle wakes and `15,878` `sched_setattr` vCPU uclamp updates/`30 s`.
2. **Peak `130,522`-op bind burst & `512`-op bg chunks**: `oneios-bb-idle-max-mib=128` still evicted/rebound poster/widget caches after `15 s`, while background `512`-op `BIND_RANGES` batches (~`4.4 ms` at `8.54 us/op`) and `nice=0` `kgsl-svm-fence-render` coincided with `22–343 ms` burst `retired -> guest flush` tails and `4/9` missed gesture frames.
3. **`StocksWidget` poll loop**: widget extension spun `100%` vCPU (`select` syscall `75` loop) until `runningboardd` watchdogged it (`com.apple.stocks.widget` x4 in `ioslog-health`).

---

### Boot 32 Result and Busy-IPI Fix (`2026-12-08` to `2026-12-09`)

Boot 32 fixed the Metal `vkCreateDevice` address mismatch (`0` `no-device` failures across `3,789.4 s`) and enabled
`oneios-edge-pullback=1`. Settled wake latency improved to `20–26 us` from `47–155 ms`, and `touch -> next flush`
reached `12.6 ms` p50 / `58.7 ms` p95 across 63 touches. GPU and disk were not the remaining bottleneck.

The repeatable widget/app-open burst still produced:
- `78,920` scheduler IPIs to busy vCPUs in one 30-second window (`0091 preempt 6,171 idle / 78,920 busy`).
- `72,125` interrupt-line raises, `64,811` iOS-thread placements, and Mach RPC mean `17.9 ms` / max `23.5 s`.
- Wake-to-IPI mean `136.3 ms`, max `52.1 s`; SpringBoard hangs `55` / `78.4 s`; chronod watchdog kills `52`.

**Fix:** `runtime/xnuhost/src/ipi.rs` adds `ipi-coalesce-us`. The first IPI to a busy vCPU is delivered
immediately; follow-ups in the `64 us` window join one trailing timerfd delivery per target. Idle-vCPU wakeups
stay immediate. Fold4 defaults to `64 us`; every other phone keeps `0`. The `640/60000` thermal ceiling remains
Fold4-only; the S24 Ultra and other phones keep `448/120000` pending their own A/B boots.

**Phone A/B:** Boots 33-36 proved the original trailing-edge coalescer could delay the first wake, and
`oneios-edge-pullback=0` did not remove the busy preempt storm. Boot 37 changed the coalescer to leading-edge;
Boot 38 was the settled control with the same Fold4 defaults but `ipi-coalesce-us=0`. After the guest settled,
Boot 37 versus Boot 38 measured:

- Worst busy preempt IPIs in 30 s: `10,074` versus `32,631` (`-69.1%`).
- Worst wake-to-IPI mean: `1,077 us` versus `8,993 us` (`-88.0%`).
- Final interrupt-line raises: `813,848` versus `1,130,783` (`-28.0%`).
- Peak host CPU: `232%` versus `385%` (`-39.7%`).
- Touch p95 remained mixed (`2,794 ms` outlier versus `940 ms`); app/widget startup work differed and Boot 38's
  hold ended after six of nine gestures, so touch p95 is not claimed fixed. The scheduler-pressure and wake-latency
  reductions are the proof for this change.

**Changelog:**

- Runtime: leading-edge busy-vCPU IPI delivery in [`runtime/xnuhost/src/ipi.rs`](../runtime/xnuhost/src/ipi.rs);
  [full branch comparison](https://github.com/jinkun1998/OneiOS/compare/88b9af114702d9794d6fdce0a2fe0a1e35c95cce...feat/fold4-iphone-duo-27.2.1).
- Phone proof: Boot 37 leading-edge and Boot 38 no-coalesce control under
  `out/session-logs/2026-12-09/fold4-boot37-leading-settle/` and
  `out/session-logs/2026-12-09/fold4-boot38-no-coalesce-settle/`; both returned to One UI cleanly.
- Exact-final proof: Boot 39 booted the final `bin/xnuhost` SHA-256
  `e0ba243e2735fef84a57cf0d65d3d0b8ab7182ff684583054cdf59e6b6ebf518`, ran the nine-gesture burst, logged no panic,
  and returned to One UI cleanly.
- Host proof: targeted xnuhost IPI/config tests, switches `10` passed, phone-host `3` passed, and
  `rustfmt --check` passed for the changed Rust files in Parallels Ubuntu ARM64. Onebridges passed `214` on the
  earlier equivalent runtime; the final full run passed `212` with two Parallels host-timing failures
  (`audio_helper` period count and haptics effect count), the haptics rerun passed, and the audio rerun repeated the
  host-timing failure (`178` periods). These failures do not touch the changed IPI path.

---

### Boot 45–48: Fold4 Kernel Profile and `chronod` A/B (`2026-12-10`)

The Linux build host now builds Fold4's `24B91034` hosted kernel through
`oneios-tool build kernel --profile 24B91034 --out fold4-0125`. The resulting collection's SHA-256 is
`c1a686cfa958b45ac8d550a9479257181b049d095c18f4b764abd612acc64cbd`. The same build needed the Clang 22
`__PTRAUTH_INTRINSICS__=1` definition and a Linux `llvm-objcopy`/`objcopy` lookup.

The repeatable phone test injects the same nine-gesture burst twice, 60 seconds apart, after iOS settles. The
second burst is the steady-state comparison:

`oneios-tool cycle --exercise` now runs this workload automatically after the first frame, before the hold, and
returns to One UI afterward. Use it with `--pull-data` to collect iOS's health report with the same cycle. The
cycle's `collect` also writes `analysis.md`, with the boot summary and performance tables from the same
`xnuhost.log`, so touch latency, CPU and fault evidence lands beside the health report.

| Boot | Disabled jobs | Touch p95 | Second-burst host CPU | iOS health |
|---|---|---:|---:|---:|
| 45 | `chronod` added, old runtime | `519.2 ms`, then `994.8 ms` | `577%` | `54` hangs / `78.1 s`; `27` XPC timeouts |
| 46 | none added (chronod enabled) | `587.7 ms`, then `895.1 ms` | `418%` | `78` hangs / `96.2 s`; `26` XPC timeouts |
| 47 | Fold4 profile adds `chronod` | `402.7 ms`, then `852.9 ms` | `358%` | `63` hangs / `92.2 s`; `60` XPC timeouts |
| 48 | profile plus five S24 background jobs | `502.9 ms`, then `935.1 ms` | `270%` | `77` hangs / `125.3 s`; `90` XPC timeouts |

Boots 45 and 46 isolate `chronod`: it added widget-renderer hangs and raised burst host CPU to `768%`. The rebuilt
Fold4 row in Boot 47 uses the additive kernel switch, so the kernel's default disabled-job list stays intact while
`chronod` is off. Boot 48 tested the five extra S24 labels (`PerfPowerServices`, `mediaanalysisd`,
`mediaanalysisd.service`, `intelligenceflowd`, `intelligenceplatformd`); lower CPU alone did not improve health or
latency consistently, so they remain off the Fold4 default. The phone returned cleanly to One UI after every boot.
The automation reached Spotlight with `0`, `2`, and `4` key taps in Boots 45, 47, and 48, so the XPC-timeout counts
show interaction load as well as background load; touch p95 and host CPU are the direct burst comparisons.

Boot 49 cleared the mutable config and booted the rebuilt profile alone. The kernel logged one added label
(`com.apple.chronod`), the five jobs disabled only in Boot 48 were enabled again, and the nine-gesture burst measured
`320.9 ms` touch p95 after its initial `1,262.1 ms` window at `293%` host CPU. iOS logged `73` hangs / `101.0 s`,
`12` XPC timeouts, and `0` watchdog kills. The phone returned to
One UI cleanly; its final logs are under `out/session-logs/2026-12-10/fold4-boot49-final-profile/`.

### Boot 67: `promotedcontentd` A/B (`2026-12-11`)

Boot 61's iOS health report showed `promotedcontentd` crashing 17 times while the advertisement daemon repeatedly
initialized its database, keychain settings and Apple Ads signing services. The same boot had `96` hangs totaling
`139.8 s` and `25` crashes. Boot 67 changed only the mutable session config: it added
`com.apple.ap.promotedcontentd` to Fold4's existing additive `oneios-disable-jobs-add` switch. The staged kernel
(`bcc14f52...`) and runtime (`0.1.57-fold4.4`) were unchanged.

| Metric | Boot 61 baseline | Boot 67 disabled |
|---|---:|---:|
| Kernel entry to first frame | `70.4 s` | `69.2 s` |
| iOS hangs | `96` / `139.8 s` | `25` / `60.6 s` |
| iOS crashes | `25` | `4` |
| `promotedcontentd` crashes | `17` | `0` |
| Return | One UI, in place | One UI, in place |

The kernel logged `oneios-disable-jobs-add: 2 labels added` and disabled
`com.apple.ap.promotedcontentd` in `disabled.plist`. The mutable config was cleared after the test. Proof is under
`out/session-logs/2026-12-11/fold4-boot67-promotedcontent-off/`.

**Changelog:**

- Runtime/profile: Fold4 now adds `com.apple.ap.promotedcontentd` beside `com.apple.chronod` in
  [`runtime/bridges/hw/host_device.rs`](../runtime/bridges/hw/host_device.rs),
  [`runtime/xnuhost/src/config.rs`](../runtime/xnuhost/src/config.rs), and
  [`profiles/host-galaxy-zfold4-sm8475.toml`](../profiles/host-galaxy-zfold4-sm8475.toml).
- Tooling: the phone's effective host row and the kernel's `oneios-jobs:` lines show the same two-label list.
- Phone proof: `out/session-logs/2026-12-11/fold4-boot67-promotedcontent-off/`; same kernel and runtime as Boot 61,
  mutable config as the only change.

**Boot 45–48 changelog:**

- Runtime/profile: Fold4 appends `oneios-disable-jobs-add=com.apple.chronod` in
  [`runtime/bridges/hw/host_device.rs`](../runtime/bridges/hw/host_device.rs) and
  [`profiles/host-galaxy-zfold4-sm8475.toml`](../profiles/host-galaxy-zfold4-sm8475.toml).
- Tooling: `oneios-tool build kernel` accepts `24B91034`; Linux Clang receives Apple's ptrauth intrinsic definition.
- Source: [full branch comparison](https://github.com/jinkun1998/OneiOS/compare/5bb0cf6aa1e76b24f069e050ce4a97e2887989f...feat/fold4-iphone-duo-27.2.1).
- Phone proof: `out/session-logs/2026-12-10/fold4-boot45-kernel0125-additive/`,
  `fold4-boot46-kernel0125-default/`, `fold4-boot47-chronod-profile/`, and `fold4-boot48-jobs/`.
- Host proof: `kernel/tests/host.sh` passed `33/33`; the Fold4 host/config and phone-host mirror tests passed;
  the Fold4 runtime build completed through `oneios-tool build runtime` on Parallels.

---

### Core Haptics Tuning Repair (`2026-12-10`, host-tested only)

Boot 49's kernel line showed `oneios-audio-tunings: ... V68/Haptics ... stage 3, status 2`. Core Haptics'
server then reported its preset missing and gave up; SpringBoard logged `12` XPC timeouts. The cause was the
guest model name being used as an audio-tuning folder. `24B91034`'s sealed OS volume has
`/Library/Audio/Tunings/AID8029`, not `V68`, and Apple's `DeviceTree.v68ap.im4p` gives
`/product/audio/acoustic-id = 0x1f5d` (`8029`). The decrypted image contains both
`AID8029/Haptics/hapticengineconfig.plist` and `AID8029/VAD/actuator_general.{austrip,dspg}`.

The runtime now selects `AID8029` only for `iPhone19,4`. Hosted patch 0127 makes an `AID####` tuning name supply
both Haptics and Actuator-chain links and refreshes stale symlinks in the current Data store. The V54/S24 Ultra
path keeps `AID8022`.

**Changelog:**

- Runtime: [`runtime/xnuhost/src/session/board.rs`](../runtime/xnuhost/src/session/board.rs) selects the device's
  acoustic-ID tuning folder for iPhone19,4.
- Kernel: [`kernel/patches/oneios-hosted/0127-audio-tunings-acoustic-id.patch`](../kernel/patches/oneios-hosted/0127-audio-tunings-acoustic-id.patch)
  refreshes existing tuning links and derives the VAD source from `AID####`.
- Source: [full branch comparison](https://github.com/jinkun1998/OneiOS/compare/a2846920...feat/fold4-iphone-duo-27.2.1).
- Proof state: Apple artifact hashes, APFS paths, kernel host tests, and focused runtime test pass on Parallels;
  phone A/B pending.

The first phone attempt (Boot 50, 2026-12-10) exposed a report-only argument-order bug in `0127`: the tuning-folder
entry count was passed where the new VAD-board `%s` was expected. `printf` data-aborted during kernel startup. The
session stopped itself and One UI was restored; the proof is under
`out/session-logs/2026-12-10/fold4-boot50-0128-panic/`. The patch now passes the VAD board before the count, and
the host test checks that order. The first rebuild also caught a dropped base-context line in the report hunk; the
host test now checks that context and the patch applies to the full hosted series.

Boot 51 (2026-12-10) phone-booted the corrected kernel (`8ac9054864ee08f9...`): first frame reached, no panic,
`oneios-audio-tunings` mounted at stage 5/status 0, and One UI restored in place afterward. The staged runtime was
still `0.1.57-fold4.3`, so it selected `V68` rather than `AID8029`; the haptics repair still needs a boot with the
updated runtime. The same boot's opt-in fault-around A/B was not an improvement (`touch -> next flush` p95
`744.9 ms`, first burst `2,375.8 ms`, versus Boot 49's `320.9 ms` and `1,262.1 ms`), so `oneios-fault-around`
remains off by default. Proof: `out/session-logs/2026-12-10/fold4-boot51-0129-fault-around/`.

Boot 52 (2026-12-10) phone-booted runtime `0.1.57-fold4.4` with the corrected kernel. The report now names
`AID8029/Haptics` and `AID8029/VAD/actuator_general`, stage 5/status 0; iOS's haptics report shows the server up,
preset missing `0`, gave up `0`, chain made `1`, and no missing strips file. The first frame was reached without a
panic, the nine-gesture cycle completed, and One UI was restored in place. Proof:
`out/session-logs/2026-12-10/fold4-boot52-haptics-runtime/`.

**Changelog:**

- Runtime acoustic-ID selection: [`798b3eab`](https://github.com/jinkun1998/OneiOS/commit/798b3eabb34fe2da766631bfd72a598190c96177).
- Kernel report context and argument order: [`4174dcc7`](https://github.com/jinkun1998/OneiOS/commit/4174dcc708ab133ec0d6ad009472263ec7546b08).
- Proof state: corrected kernel and updated runtime phone-booted on Fold4; `oneios-fault-around` remains host-tested
  and opt-in only.

---

### Per-Target Busy-vCPU IPI Delivery (`2026-12-10`, host-tested only)

Boot 49's final settled burst logged `476,720` busy-vCPU IPI requests in 30 seconds, `161,271` requests joining an
earlier window, and `469,845` host deliveries. The old leading-edge coalescer made only the first target immediate;
an IPI for another busy vCPU could wait for the trailing `64 us` timer. The runtime now tracks seen and pending
targets separately: the first IPI to each target is delivered immediately, repeat IPIs to that target join one
trailing delivery, and a new target neither waits for nor extends the active window. The perf report separates
first-target and trailing deliveries so a later phone A/B can prove both latency and delivery cost.

The same path still asked the GIC to recompute the target's interrupt line for every duplicate SGI, even when that
SGI was already pending. The GIC now treats that duplicate as a no-op: it neither recomputes the line nor signals the
target again. This removes repeated work from the `469,845` host deliveries seen in Boot 49 without changing which
interrupt the target eventually takes.

**Proof state:** host-tested on Parallels; phone A/B pending. The focused xnuhost IPI test passed `1/1`, the
`oneios-tool` SDK-path test passed `1/1`, `rustfmt --check` passed for both changed Rust files, `kernel/tests/host.sh`
passed `33/33`, and `oneios-tool build runtime out/runtime/ipi-per-target` completed with the `xnuhost` binary at
`3,783,944` bytes. The focused GIC tests and IPI test then passed with the duplicate-SGI change, `rustfmt --check`
passed, and `oneios-tool build runtime out/runtime/gic-duplicate-sgi` completed with the `xnuhost` binary at
`3,784,008` bytes. The phone remains on One UI and its mutable session config remains clear.

**Changelog:**

- Runtime: per-target leading-edge coalescing in
  [`runtime/xnuhost/src/ipi.rs`](../runtime/xnuhost/src/ipi.rs) and split delivery counters in
  [`runtime/xnuhost/src/perf.rs`](../runtime/xnuhost/src/perf.rs); duplicate pending SGIs skip repeated line work in
  [`runtime/xnuhost/src/gic.rs`](../runtime/xnuhost/src/gic.rs).
- Source: [Fold4 branch comparison](https://github.com/jinkun1998/OneiOS/compare/eda0f119f3aaada41b7a89a7ef80cf885a61c126...feat/fold4-iphone-duo-27.2.1).

---

### Deferred Map Coalescing (`2026-12-10`, host-tested only)

Boot 49's settled window carried `106,910` maps by release, mean `36.88 us` each and p99 `114.69 us`; only `4,916`
queue operations joined. The deferred queue only compared a new map with the last entry, so contiguous guest regions
split by another disjoint pending map still paid one `mmap` each. The queue now falls back to the trailing run of map
entries and joins an earlier map when protection matches, virtual and backing-file ranges are exactly contiguous in
either direction, and intervening maps are disjoint. Unmap and protect entries remain hard barriers; overlapping
intervening maps are not reordered.

**Proof state:** host-tested on Parallels; phone A/B pending. The focused coalescer test passed `1/1`, all task-module
tests passed `12/12`, `rustfmt --check` passed, and `oneios-tool build runtime out/runtime/deferred-map-coalesce`
completed with the `xnuhost` binary at `3,781,672` bytes. The full xnuhost suite reached `378` passing tests and five
unrelated failures: missing local image artifacts in two config tests, the existing Xiaomi NoRoom case, one display
host-timing case, and one GPU PM4 case. The phone remains on One UI and its mutable session config remains clear.

**Changelog:**

- Runtime: deferred map coalescing in [`runtime/xnuhost/src/task.rs`](../runtime/xnuhost/src/task.rs).
- Source: [Fold4 branch comparison](https://github.com/jinkun1998/OneiOS/compare/d81932532ce43c2bdcc126cf39584ab8108ade34...feat/fold4-iphone-duo-27.2.1).

---

### Adaptive-Spin Counter (`2026-12-10`, host-tested only)

The iOS task stub's adaptive hand-off spin checked its virtual-counter deadline with an `isb` before every counter
read. That flushed the instruction pipeline on every spin iteration and consumed host CPU without improving wake
latency. The spin budget now uses a plain counter read, matching xnuhost's hot-path counter. The stub's separate
precise timestamp counter keeps `isb`, so hand-off and Mach-time measurements remain unchanged.

**Proof state:** host-tested on Parallels; phone A/B pending. `rustfmt --check` passed and the canonical
`oneios-tool build runtime out/runtime/stub-fast-counter` completed with the `xnuhost` binary at `3,781,672` bytes;
the runtime ELF check reported `0` failures. The phone remains on One UI and its mutable session config remains clear.

**Changelog:**

- Runtime: fast spin-budget counter in [`runtime/xnuhost/stub/src/main.rs`](../runtime/xnuhost/stub/src/main.rs).
- Source: [Fold4 branch comparison](https://github.com/jinkun1998/OneiOS/compare/e21ef98906defe463e6a124d3c399467964b86c6...feat/fold4-iphone-duo-27.2.1).

---

### Boot 53–63: Mapping Cost and App-Transition Proof (`2026-12-11`)

Boots 53–55 phone-tested kernel patch `0129-fault-around-runs-only.patch`. It removes 0128's extra one-page host maps
for isolated neighbours: Boot 51's old path used `1,195,939` to `2,190,107` host maps per 30 seconds against
`432,213` to `736,785` guest faults, while Boots 54–55 kept host maps within `5` to `186` of guest faults. The touch
result did not reproduce consistently (`118.0 ms` settled p95 in Boot 54, then `1,246.5 ms` and `1,405.0 ms` in Boot
55), so `oneios-fault-around` remains opt-in and the Fold4 default is unchanged.

Boot 60 used the existing gated UBT and CPU diagnostics. The symbolized SpringBoard main thread (`0x638`) stayed in
`os_state_request_for_self_block_invoke` from report `+70 s` through report `+120 s`: its dispatch call waited on a
libdispatch queue while all host paths were busy. The boot also recorded `1,705,532` guest faults, `1,705,575` host
maps, a `14.33 s` maximum kernel-syscall interval, and a `9.80 s` maximum Mach RPC round trip. Proof:
`out/session-logs/2026-12-11/fold4-boot60-startup-ubt/`.

Boot 61 captured a real Settings transition. SpringBoard launched `com.apple.Preferences` at `02:18:55.823`; its
scene began preparing at `02:18:56.274`, the process became foreground at `02:18:56.611`, and the scene became ready
at `02:19:01.568`: **5.29 s from launch to ready**. Closing it took **0.42 s** (`notReady` at `02:19:13.494`,
background at `02:19:13.914`). In the same 30-second host window, XNU made `357,373` faults and `357,366` maps;
`maps by release` averaged `70.95 us`, and Preferences alone made `17,893` faults (`1.58 s` of VM-fault CPU). The
host used `520%` of eight cores. Proof:
`out/session-logs/2026-12-11/fold4-boot61-oslog-off/`.

Two possible causes were tested and rejected. Disabling `oneios-oslog` in Boot 61 removed the live log stream but
made the immediate gesture exercise worse (`8.6–22.1 s` touch response, nine gestures without a following guest
frame, `96` hangs) and did not remove the Settings delay. Boot 62 disabled `com.apple.searchd` and
`com.apple.spotlight.IndexAgent`; the first frame arrived at `+70.5 s`, but iOS recorded `146` hangs (`79` over one
second) against Boot 59's `40`, with Weather, Photos and Widget Snapshot extensions dominating. Both settings remain
off. Proof: `out/session-logs/2026-12-11/fold4-boot62-no-spotlight-index/`.

The Rust cycle automation now writes `exercise.md` beside `analysis.md`: the exact nine gestures and the
touch-to-frame answer for every touch, including the missing-frame cases and display swaps that held an answer.
Parallels built the release tool and the focused tests passed `2/2`; `cargo fmt --check` over the pre-existing
workspace reported unrelated formatting differences, while the changed code passed compilation and `git diff --check`.

Boot 63 phone-tested the exact remote `oneios-tool cycle --exercise` path end to end: stage `1.9 s`, switch `11.7 s`,
watch `89.7 s`, exercise `22.5 s`, hold `32.3 s`, return `68.9 s`, and collect `0.4 s` all succeeded, with no panic and
One UI restored in place. The guest reached its first frame at `+77.2 s` and SpringBoard appeared at `+79.2 s`. The
exercise ran nine gestures immediately after first frame: eight had no following guest frame before lift, while one
was not measured because the screen moved during the gesture. This isolates the remaining startup lag ahead of the
guest's first responsive frame rather than a cycle-tool failure. Proof:
`out/session-logs/2026-12-11/fold4-boot63-cycle-exercise/`.

**Changelog:**

- Cycle gesture-response report: [`4177dd21`](https://github.com/jinkun1998/OneiOS/commit/4177dd21).
- Portable cycle exercise report: [`fba956db`](https://github.com/jinkun1998/OneiOS/commit/fba956dbdc97741e83dfe31521ff2d58c35d7935).
- Fault-around mapping fix: [`e31b522e`](https://github.com/jinkun1998/OneiOS/commit/e31b522eb7fdcfcddd8f4537aa2a458afdb4ed5b).

---

### Boot 77: Bulk Kernel Paging Host-Map Batching (`2026-12-11`)

The startup pmap report showed about `1.55` million explicit kernel host-map lock acquisitions before SpringBoard.
Permanent counters separated demand fills from explicit maps and flushed ranges: Boot 71 reported only `808` demand-fill
locks, while `1,536,306` explicit kernel maps dominated. Further samples identified `PMAP_OPTIONS_INTERNAL` bulk
kernel-paging ranges in `vm_pageout`, not demand faults or ordinary zone allocation.

Kernel patch `0132-kernel-pageout-batch.patch` now defers the host mappings made while a UPL range or VM-object range is
bulk-mapped into the kernel pmap, then walks each completed range once. Guest PTEs, protections, object locks, page
accounting and single-page paths stay unchanged.

Boot 77 used kernel `cb322f2807f7374afe9487da83fa8e95a1785c14e916d25d4f79f095240d2a2d`. The first 30-second window took
`54,024` TLB locks instead of Boot 69's `1,550,094` (`96.5%` fewer). Explicit kernel host-map locks fell from
`1,550,094` to `41,116` (`97.3%` fewer), and TLB wait time fell from `2,027,755 us` to `1,568,737 us`. Kernel entry to
first frame improved from `69.5 s` to `63.9 s`; the cycle reported first frame in `81 s` instead of `87 s`.

The nine-gesture exercise completed with no panic, watchdog kill or XPC timeout. One UI was restored in place and the
mutable config was cleared. iOS health was `22` hangs / `73.2 s`, `0` jetsam and `5` crashes. Proof:
`out/session-logs/2026-12-11/fold4-boot77-kernel-pageout-batch/`.

Boot 78 then paired the same kernel with the rebuilt `0.1.57-fold4.4` runtime. Its staged Fold4 profile disables
`chronod` and `promotedcontentd` by default, so the mutable config was absent rather than repeating Boot 77's override.
The first 30-second window took `52,057` TLB locks and kernel entry to first frame was `60.8 s`. iOS health was `21`
hangs / `67.7 s`, `0` jetsam and `5` crashes, with no watchdog kill or XPC timeout. Proof:
`out/session-logs/2026-12-11/fold4-boot78-final-runtime-defaults/`.

**Changelog:**

- Bulk kernel paging host-map batching: [`b7f04117`](https://github.com/jinkun1998/OneiOS/commit/b7f04117).
- Fold4 promoted-content default: [`4d858e0d`](https://github.com/jinkun1998/OneiOS/commit/4d858e0d).

---

## Verified Device & Firmware Facts (`[F]`)

Recorded in [profiles/host-galaxy-zfold4-sm8475.toml](../profiles/host-galaxy-zfold4-sm8475.toml), [runtime/bridges/hw/host_device.rs](../runtime/bridges/hw/host_device.rs), and [docs/hardware.md](hardware.md):

- **Model / Codename / SoC:** `SM-F936B` (`q4q`), Snapdragon 8+ Gen 1 (`SM8475` / `taro`, `CAPE`).
- **Firmware & Kernel:** Android 16 (`BP2A.250605.031.A3.F936BXXUCIZJC`), Linux `5.10.252-android12-9-31998796-abF936BXXUCIZJC` (`4 KiB` pages, **39-bit user VA**, KernelSU, SELinux enforcing, `# CONFIG_UDMABUF is not set`).
- **CPU:** 4× Cortex-A510 + 3× Cortex-A710 + 1× Cortex-X2 (`core_ctl` isolates cluster `4..6` & `7` unless un-isolated by `cpu-core-ctl-unisolate=1`).
- **GPU:** Adreno 730 (`0x7030002`, Adreno730v3) on `/dev/kgsl-3d0`; `dma_heap` (`/dev/dma_heap/system`) and `KGSL_MEMFLAGS_VBO` available despite no `/dev/udmabuf`.
- **RAM:** 12 GB (`11251 MiB` total reported by Linux; zero-copy `kgsl-vbo` default `ram-gpu-reserve=256M` -> `4864 MiB` `ram=auto` guest RAM in Boot 29; `ram-tasks=360`, `ram-tasks-awake=160`, `ram-task-cost=2M`, `ram-session-reserve=1536M`).
- **Displays:** Inner panel `1812x2176@120` (`card0-DSI-1`); cover panel `904x2316@120` (`card0-DSI-2`).
