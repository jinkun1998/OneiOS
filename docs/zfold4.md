# Galaxy Z Fold4 (SM-F936B) Port & Milestones

> **Status (`2026-12-08`):** Boots **iOS 27.2.1 (`24B91034`, `iPhone19,4` / `V68AP`)** to Home Screen, opens apps, uses **Wi-Fi**, **Control Center**, **Bluetooth**, **Audio**, **S Pen**, **Haptics**, **Sensors**, and returns cleanly to One UI on stock Android 16 (Linux `5.10.252`). Zero-copy **`kgsl-vbo`** (chunked `4 MiB` `/dev/dma_heap/system` slices, per-context `6144 MiB` VBOs, wildcard + foreground-yielding async `2 MiB`-sliced background unbind, unlocked `virtio_gpu::work_concurrent`) and **single-pass NEON direct-to-AHB display** (`1217 x 4 MiB` chunks at `4864 MiB` guest RAM, early `Done` ack before Binder `unlock_and_post`) are phone-verified on Fold4 (Boots 25–29), reaching first frame in `+75.9 s`, settled `confirmed after` display latency of `2.3–2.5 ms`, `0` jetsam thrashing kills, settled `172%` host CPU (`xnuhost 50%`), guest `43%`, and SoC `51.0 C`.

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
| **CPU & Memory Tuning** | ✅ works | Reversible Qualcomm `core_ctl` un-isolation (`cpu4 2→3`, `cpu7 0→1`), reversible `walt` tuning (`up=0`/`down=20000`), `ram-gpu-reserve=256M` (`4864 MiB` guest RAM on zero-copy `kgsl-vbo`), `gpu-level=hold`, `cpu-ui-hold-ms=250`, `thermal-cap-uclamp-max=448`, `thermal-cap-dwell-ms=120000`, `ONEIOS_CPU_FAST_FIRST=1`, `ONEIOS_CPU_PIN_CORE_CTL=1`, reversible `takeover-swappiness=10` | Phone-booted (Boot 29; `core_ctl`/RAM Boot 22, `walt`/`swappiness` Boot 23) |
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

---

## Verified Device & Firmware Facts (`[F]`)

Recorded in [profiles/host-galaxy-zfold4-sm8475.toml](../profiles/host-galaxy-zfold4-sm8475.toml), [runtime/bridges/hw/host_device.rs](../runtime/bridges/hw/host_device.rs), and [docs/hardware.md](hardware.md):

- **Model / Codename / SoC:** `SM-F936B` (`q4q`), Snapdragon 8+ Gen 1 (`SM8475` / `taro`, `CAPE`).
- **Firmware & Kernel:** Android 16 (`BP2A.250605.031.A3.F936BXXUCIZJC`), Linux `5.10.252-android12-9-31998796-abF936BXXUCIZJC` (`4 KiB` pages, **39-bit user VA**, KernelSU, SELinux enforcing, `# CONFIG_UDMABUF is not set`).
- **CPU:** 4× Cortex-A510 + 3× Cortex-A710 + 1× Cortex-X2 (`core_ctl` isolates cluster `4..6` & `7` unless un-isolated by `cpu-core-ctl-unisolate=1`).
- **GPU:** Adreno 730 (`0x7030002`, Adreno730v3) on `/dev/kgsl-3d0`; `dma_heap` (`/dev/dma_heap/system`) and `KGSL_MEMFLAGS_VBO` available despite no `/dev/udmabuf`.
- **RAM:** 12 GB (`11251 MiB` total reported by Linux; zero-copy `kgsl-vbo` default `ram-gpu-reserve=256M` -> `4864 MiB` `ram=auto` guest RAM in Boot 29; `ram-tasks=360`, `ram-tasks-awake=160`, `ram-task-cost=2M`, `ram-session-reserve=1536M`).
- **Displays:** Inner panel `1812x2176@120` (`card0-DSI-1`); cover panel `904x2316@120` (`card0-DSI-2`).
