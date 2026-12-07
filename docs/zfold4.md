# Galaxy Z Fold4 (SM-F936B) Port & Milestones

> **Status (`2026-12-06` / `2026-12-07`):** Boots **iOS 27.2.1 (`24B91034`, `iPhone19,4` / `V68AP`)** to Home Screen, opens apps, uses **Wi-Fi**, **Control Center**, **Bluetooth**, **Audio**, **S Pen**, **Haptics**, **Sensors**, and returns cleanly to One UI on stock Android 16 (Linux `5.10.252`). UI is currently **slightly laggy** on the `kgsl-svm` path; the zero-copy `kgsl-vbo` renderer is built and host-tested, awaiting phone verification.

## Demo Video (2026-12-06)

Shows iOS 27.2.1 (`24B91034`) running on **Galaxy Z Fold4 (`SM-F936B`)**: Home Screen, opening apps, Wi-Fi, and Control Center (`kgsl-svm` + `metal2vulkan-rt` + Turnip; UI slightly laggy prior to `kgsl-vbo` on-device testing):

https://github.com/user-attachments/assets/f8e98ebb-fdb5-4bd8-8a6a-9f1b3f9132be

---

## Milestone Status (`2026-12-06` Boots 13–22 & `2026-12-07` Boot 23)

| Area | State | Verified Details | Verification Scope |
|---|---|---|---|
| **Boot to Home Screen & Return** | ✅ works (slightly laggy) | Boots to Lock Screen & Home Screen, opens apps and Control Center; Volume Up + Volume Down returns cleanly to One UI | Phone-booted (`2026-12-06` / `2026-12-07`) |
| **3D GPU (`Adreno 730`)** | 🟡 works (slightly laggy) | `metal2vulkan-rt` + Turnip over `kgsl-svm` (`63.00 GiB` iocoherent SVM window at `0x1000000000`, `124–900 MHz`, `gpu-anim-hold-ms=1500`) | Phone-booted (`2026-12-06` / `2026-12-07`) |
| **Zero-copy `kgsl-vbo`** | 🟡 in progress | [`gpu3d_kgsl_vbo.rs`](../runtime/xnuhost/src/gpu3d_kgsl_vbo.rs) (`Option B`, `/dev/dma_heap/system` + `KGSL_MEMFLAGS_VBO`, `BIND_RANGES`) built to eliminate per-frame SVM scans | Host-tested / built only (pending Boot 25) |
| **ARMv9.5 CSSC (`v95`)** | ✅ works | `mlock2(MLOCK_ONFAULT)` `2 MiB` trampoline + `48 MiB` shadow + `12 MiB` subcache pools; `+0/+0` unlowered traps in Boot 22 | Phone-booted (Boot 21–22) |
| **Inner Folding Display** | ✅ works | `1812x2176@120` panel presenting `2007x2412@3x` (`669x804` pt) BGRX sRGB via AHB direct copy + `display-ack=send` | Phone-booted |
| **Touch & S Pen** | ✅ works | `sec_touchscreen` (`event14`) & `sec_e-pen` (`event17`) with pressure (`0..4095`), distance (`0..255`), and tilt | Phone-booted |
| **Wi-Fi & AirDrop/AirPlay** | ✅ works | `wlan0` AF_PACKET + vendor HIDL `ISupplicant`, `wifip2pd` / `airplayd` enabled | Phone-booted |
| **Bluetooth** | ✅ works | Android 12 vendor HIDL `IBluetoothHci@1.0`; controller initializes cleanly and receives LE advertising packets | Phone-booted |
| **Audio output** | ✅ works | `oneios-audio` AAudio MMAP exclusive (`48000 Hz` stereo, `599` frames / `12 ms` measured latency, `0` underruns) | Phone-booted |
| **Haptics** | ✅ works | `/dev/input/event12` (`sec_vibrator_inputff`) sine effects (`4..10 ms`) | Phone-booted |
| **Hardware Video Encode** | ✅ works | Qualcomm MediaCodec `c2.qti.hevc.encoder` (`encoder-10bit=8bit`, 8-bit safe default) | Phone-booted (Boot 14+) |
| **Sensors & Battery** | ✅ works | Qualcomm SSC/QRTR (`service 400`) `lsm6dso` accel/gyro/mag + `TCS3407 Light` ALS (`sensors-hz=25` + host ODR downsampling `should_emit_motion`); `/sys/class/power_supply` | Phone-booted (Boot 19+) |
| **CPU & Memory Tuning** | ✅ works | Reversible Qualcomm `core_ctl` un-isolation (`cpu4 2→3`, `cpu7 0→1`), reversible `walt` tuning (`up=0`/`down=20000`), `ram-gpu-reserve=1536M` (`2.7–3.1 GiB` host `MemAvailable`), reversible `takeover-swappiness=10` | Phone-booted (`core_ctl`/RAM Boot 22; `walt`/`swappiness` Boot 23) |
| **Dual-panel / Hinge & Camera** | 🟡 in progress | Cover touch (`sec_touchscreen2`) & `SW_LID` (`event5`) unit-tested (`8 passed`), HIDL `ICameraProvider` checked standalone; full iOS session integration pending | Host/standalone tested only |

---

## Verified Device & Firmware Facts (`[F]`)

Recorded in [profiles/host-galaxy-zfold4-sm8475.toml](../profiles/host-galaxy-zfold4-sm8475.toml), [runtime/bridges/hw/host_device.rs](../runtime/bridges/hw/host_device.rs), and [docs/hardware.md](hardware.md):

- **Model / Codename / SoC:** `SM-F936B` (`q4q`), Snapdragon 8+ Gen 1 (`SM8475` / `taro`, `CAPE`).
- **Firmware & Kernel:** Android 16 (`BP2A.250605.031.A3.F936BXXUCIZJC`), Linux `5.10.252-android12-9-31998796-abF936BXXUCIZJC` (`4 KiB` pages, **39-bit user VA**, KernelSU, SELinux enforcing, `# CONFIG_UDMABUF is not set`).
- **CPU:** 4× Cortex-A510 + 3× Cortex-A710 + 1× Cortex-X2 (`core_ctl` isolates cluster `4..6` & `7` unless un-isolated by `cpu-core-ctl-unisolate=1`).
- **GPU:** Adreno 730 (`0x7030002`, Adreno730v3) on `/dev/kgsl-3d0`; `dma_heap` (`/dev/dma_heap/system`) and `KGSL_MEMFLAGS_VBO` available despite no `/dev/udmabuf`.
- **RAM:** 12 GB (`11251 MiB` total reported by Linux; `ram-gpu-reserve=1536M`, `ram-tasks=360`, `ram-tasks-awake=160`, `ram-task-cost=2M`, `ram-session-reserve=1536M`).
- **Displays:** Inner panel `1812x2176@120` (`card0-DSI-1`); cover panel `904x2316@120` (`card0-DSI-2`).
