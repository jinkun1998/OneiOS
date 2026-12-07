// SPDX-License-Identifier: MIT
//! Linux 4.14/4.19 KGSL SVM (`KGSL_MEMFLAGS_USE_CPU_MAP`) UAPI, `virgl_renderer_capset_drm` MSM capset encoder,
//! `drm/msm` native-context wire constants, and the mockable [`KgslDev`] trait with its real `/dev/kgsl-3d0`
//! implementation [`RealKgsl`].
//!
//! Targets older Qualcomm Android kernels (such as SM6125 / Adreno 610 on Linux 4.14) that lack `/dev/udmabuf`,
//! `/dev/dma_heap`, and `KGSL_MEMFLAGS_VBO`, where `IOCTL_KGSL_GPUMEM_ALLOC_ID` with `KGSL_MEMFLAGS_USE_CPU_MAP`
//! followed by `mmap(iova, mmapsize, ..., MAP_SHARED | MAP_FIXED_NOREPLACE, fd, id << 12)` pins `GPU VA == CPU VA`
//! inside the kernel's SVM aperture (e.g. `[0x7_0000_0000, 0x8_0000_0000)`).
use std::ffi::c_void;
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

use xh_core::bytes::le;
use xh_core::ioctl::{iow, iowr};

use crate::gpu3d::Errno;

// ---- virgl_renderer_capset_drm (external/virglrenderer/src/drm_hw.h, without ENABLE_DRM_AMDGPU) ----------------------
/// `sizeof(struct virgl_renderer_capset_drm)` as built by `drm2kgsl/config.h` (no `ENABLE_DRM_AMDGPU`):
/// 24-byte header + 136-byte union (`u.amdgpu` without `alignments`/`gpu_info` is 8 + 128 = 136; `u.msm` is 88).
pub const CAPSET_SIZE: usize = 160;

pub const VIRTGPU_DRM_CONTEXT_MSM: u32 = 1;
pub const VIRTGPU_CAP_BOOL_UNSUPPORTED_BY_HOST: u32 = 0;
pub const VIRTGPU_CAP_BOOL_FALSE: u32 = !0; // ~0 in drm_hw.h
pub const VIRTGPU_CAP_BOOL_TRUE: u32 = 1;

/// Byte offsets of `struct virgl_renderer_capset_drm` (header + `u.msm`), verified against `drm_hw.h`.
pub mod cap {
    pub const WIRE_FORMAT_VERSION: usize = 0;
    pub const VERSION_MAJOR: usize = 4;
    pub const VERSION_MINOR: usize = 8;
    pub const VERSION_PATCHLEVEL: usize = 12;
    pub const CONTEXT_TYPE: usize = 16;
    pub const PAD: usize = 20;
    pub const HAS_CACHED_COHERENT: usize = 24;
    pub const PRIORITIES: usize = 28;
    pub const VA_START: usize = 32;
    pub const VA_SIZE: usize = 40;
    pub const GPU_ID: usize = 48;
    pub const GMEM_SIZE: usize = 52;
    pub const GMEM_BASE: usize = 56;
    pub const CHIP_ID: usize = 64;
    pub const MAX_FREQ: usize = 72;
    pub const HIGHEST_BANK_BIT: usize = 76;
    pub const UBWC_SWIZZLE: usize = 80;
    pub const MACROTILE_MODE: usize = 88;
    pub const HAS_RAYTRACING: usize = 96;
    pub const HAS_PREEMPTION: usize = 100;
    pub const UCHE_TRAP_BASE: usize = 104;
}

// ---- KGSL UAPI constants (external/virglrenderer/src/drm/drm2kgsl/msm_kgsl.h) ----------------------------------------
pub const KGSL_DEVICE_NODE: &str = "/dev/kgsl-3d0";

pub const KGSL_CACHEMODE_WRITECOMBINE: u32 = 0 << 26;
pub const KGSL_CACHEMODE_WRITEBACK: u32 = 3 << 26;
pub const KGSL_MEMFLAGS_GPUREADONLY: u32 = 1 << 24;
pub const KGSL_MEMFLAGS_USE_CPU_MAP: u32 = 1 << 28;
pub const KGSL_MEMFLAGS_IOCOHERENT: u64 = 1u64 << 31;
pub const KGSL_MEMFLAGS_VBO: u64 = 1u64 << 34;
pub const KGSL_MEMFLAGS_VBO_NO_MAP_ZERO: u64 = 1u64 << 35;

pub const KGSL_USER_MEM_TYPE_ADDR: u32 = 2;
pub const KGSL_USER_MEM_TYPE_DMABUF: u32 = 3;

pub const KGSL_GPUMEM_RANGE_OP_BIND: u32 = 1;
pub const KGSL_GPUMEM_RANGE_OP_UNBIND: u32 = 2;

pub const KGSL_GPUMEM_CACHE_TO_GPU: u32 = 1 << 0;
pub const KGSL_GPUMEM_CACHE_FROM_GPU: u32 = 1 << 1;
pub const KGSL_GPUMEM_CACHE_RANGE: u32 = 1 << 31;

pub const KGSL_CMDLIST_IB: u32 = 1 << 0;
pub const KGSL_CMDBATCH_SUBMIT_IB_LIST: u64 = 0x004;

pub const KGSL_CONTEXT_SAVE_GMEM: u32 = 0x01;
pub const KGSL_CONTEXT_NO_GMEM_ALLOC: u32 = 0x02;
pub const KGSL_CONTEXT_PREAMBLE: u32 = 0x10;
pub const KGSL_CONTEXT_USER_GENERATED_TS: u32 = 0x80;
pub const KGSL_CONTEXT_PWR_CONSTRAINT: u32 = 0x0800;
pub const KGSL_CONTEXT_PRIORITY_MASK: u32 = 0xf000;
pub const KGSL_CONTEXT_PRIORITY_SHIFT: u32 = 12;

pub const KGSL_CTX_STAT_NO_ERROR: u32 = 0;
pub const KGSL_CTX_STAT_GUILTY_CONTEXT_RESET_EXT: u32 = 1;
pub const KGSL_CTX_STAT_INNOCENT_CONTEXT_RESET_EXT: u32 = 2;
pub const KGSL_CTX_STAT_UNKNOWN_CONTEXT_RESET_EXT: u32 = 3;

const KGSL_IOC_TYPE: u8 = 0x09;

const KGSL_PROP_DEVICE_INFO: u32 = 0x01;
const KGSL_PROP_GPU_RESET_STAT: u32 = 0x09;
const KGSL_PROP_PWR_CONSTRAINT: u32 = 0x12;
const KGSL_PROP_UCHE_GMEM_VADDR: u32 = 0x13;
const KGSL_PROP_HIGHEST_BANK_BIT: u32 = 0x17;
const KGSL_PROP_L3_PWR_CONSTRAINT: u32 = 0x22;
const KGSL_PROP_UCHE_TRAP_BASE: u32 = 0x2f;

const KGSL_CONSTRAINT_NONE: u32 = 0;
const KGSL_CONSTRAINT_PWRLEVEL: u32 = 1;
const KGSL_CONSTRAINT_PWR_MAX: u32 = 1;
const KGSL_CONSTRAINT_L3_NONE: u32 = 2;
const KGSL_CONSTRAINT_L3_PWRLEVEL: u32 = 3;
const KGSL_CONSTRAINT_L3_MAX: u32 = 1;

/// Hardcoded UCHE trap base fallback when `KGSL_PROP_UCHE_TRAP_BASE` is absent (matches `drm2kgsl_renderer.c`).
const FALLBACK_UCHE_TRAP_BASE: u64 = 0x0001_ffff_ffff_f000;
/// Minimum usable SVM VA aperture required to serve contexts (256 MiB).
const MIN_SVM_VA_SIZE: u64 = 256 << 20;
/// Linux `MAP_FIXED_NOREPLACE` (Linux 4.17+; ignored on 4.14 without backport, handled by checking the returned VA).
const MAP_FIXED_NOREPLACE: libc::c_int = 0x10_0000;

// ---- KGSL UAPI structs & ioctl numbers -------------------------------------------------------------------------------
#[repr(C)]
#[derive(Default)]
struct KgslDeviceGetproperty {
    kind: u32,
    value: *mut c_void,
    sizebytes: usize,
}

#[repr(C)]
#[derive(Default)]
struct KgslDevinfo {
    device_id: u32,
    chip_id: u32,
    mmu_enabled: u32,
    gmem_gpubaseaddr: libc::c_ulong,
    gpu_id: u32,
    gmem_sizebytes: usize,
}

#[repr(C)]
#[derive(Default)]
struct KgslGpumemAllocId {
    id: u32,
    flags: u32,
    size: usize,
    mmapsize: usize,
    gpuaddr: libc::c_ulong,
    pad: [libc::c_ulong; 2],
}

#[repr(C)]
#[derive(Default)]
struct KgslGpumemFreeId {
    id: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct KgslGpumemGetInfo {
    gpuaddr: libc::c_ulong,
    id: u32,
    flags: u32,
    size: usize,
    mmapsize: usize,
    useraddr: libc::c_ulong,
    pad: [libc::c_ulong; 4],
}

#[repr(C)]
#[derive(Default)]
struct KgslGpuobjInfo {
    gpuaddr: u64,
    flags: u64,
    size: u64,
    va_len: u64,
    va_addr: u64,
    id: u32,
}

#[repr(C)]
#[derive(Default)]
struct KgslGpumemSyncCache {
    gpuaddr: libc::c_ulong,
    id: u32,
    op: u32,
    offset: usize,
    length: usize,
}

#[repr(C)]
#[derive(Default)]
struct KgslDrawctxtCreate {
    flags: u32,
    drawctxt_id: u32,
}

#[repr(C)]
#[derive(Default)]
struct KgslDrawctxtDestroy {
    drawctxt_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KgslCommandObject {
    offset: u64,
    gpuaddr: u64,
    size: u64,
    flags: u32,
    id: u32,
}

#[repr(C)]
#[derive(Default)]
struct KgslGpuCommand {
    flags: u64,
    cmdlist: u64,
    cmdsize: u32,
    numcmds: u32,
    objlist: u64,
    objsize: u32,
    numobjs: u32,
    synclist: u64,
    syncsize: u32,
    numsyncs: u32,
    context_id: u32,
    timestamp: u32,
}

#[repr(C)]
#[derive(Default)]
struct KgslDeviceWaittimestampCtxtid {
    context_id: u32,
    timestamp: u32,
    timeout: u32,
}

const IOCTL_KGSL_DEVICE_GETPROPERTY: u32 = iowr(KGSL_IOC_TYPE, 0x02, size_of::<KgslDeviceGetproperty>());
const IOCTL_KGSL_SETPROPERTY: u32 = iow(KGSL_IOC_TYPE, 0x32, size_of::<KgslDeviceGetproperty>());

#[repr(C)]
struct KgslDeviceConstraintPwrlevel {
    level: u32,
}

#[repr(C)]
struct KgslDeviceConstraint {
    kind: u32,
    context_id: u32,
    data: u64,
    size: usize,
}
const IOCTL_KGSL_DEVICE_WAITTIMESTAMP_CTXTID: u32 =
    iow(KGSL_IOC_TYPE, 0x07, size_of::<KgslDeviceWaittimestampCtxtid>());
const IOCTL_KGSL_DRAWCTXT_CREATE: u32 = iowr(KGSL_IOC_TYPE, 0x13, size_of::<KgslDrawctxtCreate>());
const IOCTL_KGSL_DRAWCTXT_DESTROY: u32 = iow(KGSL_IOC_TYPE, 0x14, size_of::<KgslDrawctxtDestroy>());
const IOCTL_KGSL_GPUMEM_ALLOC_ID: u32 = iowr(KGSL_IOC_TYPE, 0x34, size_of::<KgslGpumemAllocId>());
const IOCTL_KGSL_GPUMEM_FREE_ID: u32 = iowr(KGSL_IOC_TYPE, 0x35, size_of::<KgslGpumemFreeId>());
const IOCTL_KGSL_GPUMEM_GET_INFO: u32 = iowr(KGSL_IOC_TYPE, 0x36, size_of::<KgslGpumemGetInfo>());
#[repr(C)]
#[derive(Default)]
struct KgslGpuobjAlloc {
    size: u64,
    flags: u64,
    va_len: u64,
    mmapsize: u64,
    id: u32,
    metadata_len: u32,
    metadata: u64,
}

#[repr(C)]
#[derive(Default)]
struct KgslGpuobjFree {
    flags: u64,
    priv_ptr: u64,
    id: u32,
    free_type: u32,
    len: u32,
}

#[repr(C)]
#[derive(Default)]
struct KgslGpuobjImport {
    priv_ptr: u64,
    priv_len: u64,
    flags: u64,
    mem_type: u32,
    id: u32,
}

#[repr(C)]
#[derive(Default)]
struct KgslGpuobjImportDmabuf {
    fd: i32,
}

#[repr(C)]
#[derive(Default)]
struct KgslGpuobjImportUseraddr {
    virtaddr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KgslGpumemBindRange {
    child_offset: u64,
    target_offset: u64,
    length: u64,
    child_id: u32,
    op: u32,
}

#[repr(C)]
#[derive(Default)]
struct KgslGpumemBindRanges {
    ranges: u64,
    ranges_nents: u32,
    ranges_size: u32,
    id: u32,
    flags: u32,
    fence_id: i32,
    padding: u32,
}

const IOCTL_KGSL_GPUMEM_SYNC_CACHE: u32 = iow(KGSL_IOC_TYPE, 0x37, size_of::<KgslGpumemSyncCache>());
const IOCTL_KGSL_GPUOBJ_ALLOC: u32 = iowr(KGSL_IOC_TYPE, 0x45, size_of::<KgslGpuobjAlloc>());
const IOCTL_KGSL_GPUOBJ_FREE: u32 = iow(KGSL_IOC_TYPE, 0x46, size_of::<KgslGpuobjFree>());
const IOCTL_KGSL_GPUOBJ_INFO: u32 = iowr(KGSL_IOC_TYPE, 0x47, size_of::<KgslGpuobjInfo>());
const IOCTL_KGSL_GPUOBJ_IMPORT: u32 = iowr(KGSL_IOC_TYPE, 0x48, size_of::<KgslGpuobjImport>());
const IOCTL_KGSL_GPU_COMMAND: u32 = iowr(KGSL_IOC_TYPE, 0x4a, size_of::<KgslGpuCommand>());
const IOCTL_KGSL_GPUMEM_BIND_RANGES: u32 = iowr(KGSL_IOC_TYPE, 0x56, size_of::<KgslGpumemBindRanges>());

// ---- MSM CCMD & DRM/MSM wire protocol constants (msm_proto.h, msm_drm.h) ---------------------------------------------
pub const MSM_CCMD_NOP: u32 = 1;
pub const MSM_CCMD_IOCTL_SIMPLE: u32 = 2;
pub const MSM_CCMD_GEM_NEW: u32 = 3;
pub const MSM_CCMD_GEM_SET_IOVA: u32 = 4;
pub const MSM_CCMD_GEM_CPU_PREP: u32 = 5;
pub const MSM_CCMD_GEM_SET_NAME: u32 = 6;
pub const MSM_CCMD_GEM_SUBMIT: u32 = 7;
pub const MSM_CCMD_GEM_UPLOAD: u32 = 8;
pub const MSM_CCMD_SUBMITQUEUE_QUERY: u32 = 9;
pub const MSM_CCMD_WAIT_FENCE: u32 = 10;
pub const MSM_CCMD_SET_DEBUGINFO: u32 = 11;

pub const DRM_COMMAND_BASE: u32 = 0x40;
pub const DRM_MSM_GET_PARAM: u32 = 0x00;
pub const DRM_MSM_SET_PARAM: u32 = 0x01;
pub const DRM_MSM_SUBMITQUEUE_NEW: u32 = 0x0a;
pub const DRM_MSM_SUBMITQUEUE_CLOSE: u32 = 0x0b;
pub const DRM_MSM_SUBMITQUEUE_QUERY: u32 = 0x0c;

pub const MSM_PARAM_GPU_ID: u32 = 0x01;
pub const MSM_PARAM_GMEM_SIZE: u32 = 0x02;
pub const MSM_PARAM_CHIP_ID: u32 = 0x03;
pub const MSM_PARAM_MAX_FREQ: u32 = 0x04;
pub const MSM_PARAM_TIMESTAMP: u32 = 0x05;
pub const MSM_PARAM_GMEM_BASE: u32 = 0x06;
pub const MSM_PARAM_PRIORITIES: u32 = 0x07;
pub const MSM_PARAM_PP_PGTABLE: u32 = 0x08;
pub const MSM_PARAM_FAULTS: u32 = 0x09;
pub const MSM_PARAM_SUSPENDS: u32 = 0x0a;
pub const MSM_PARAM_SYSPROF: u32 = 0x0b;
pub const MSM_PARAM_COMM: u32 = 0x0c;
pub const MSM_PARAM_CMDLINE: u32 = 0x0d;
pub const MSM_PARAM_VA_START: u32 = 0x0e;
pub const MSM_PARAM_VA_SIZE: u32 = 0x0f;
pub const MSM_PARAM_HIGHEST_BANK_BIT: u32 = 0x10;
pub const MSM_PARAM_RAYTRACING: u32 = 0x11;
pub const MSM_PARAM_UBWC_SWIZZLE: u32 = 0x12;
pub const MSM_PARAM_MACROTILE_MODE: u32 = 0x13;
pub const MSM_PARAM_UCHE_TRAP_BASE: u32 = 0x14;

pub const MSM_BO_SCANOUT: u32 = 0x0000_0001;
pub const MSM_BO_GPU_READONLY: u32 = 0x0000_0002;
pub const MSM_BO_CACHED: u32 = 0x0001_0000;
pub const MSM_BO_WC: u32 = 0x0002_0000;
pub const MSM_BO_UNCACHED: u32 = 0x0004_0000;
pub const MSM_BO_CACHED_COHERENT: u32 = 0x0008_0000;
pub const MSM_BO_GUEST_ALLOC: u32 = 0x8000_0000;

pub const MSM_SUBMIT_CMD_BUF: u32 = 1;
pub const MSM_SUBMIT_CMD_IB_TARGET_BUF: u32 = 2;
pub const MSM_SUBMIT_CMD_CTX_RESTORE_BUF: u32 = 3;

pub const MSM_SUBMIT_BO_READ: u32 = 0x0001;
pub const MSM_SUBMIT_BO_WRITE: u32 = 0x0002;

pub const MSM_SUBMITQUEUE_PARAM_FAULTS: u32 = 0;

// ---- struct msm_shmem layout (drm_hw.h vdrm_shmem + msm_proto.h msm_shmem) -------------------------------------------
pub const SHMEM_SEQNO: usize = 0;
pub const SHMEM_RSP_MEM_OFFSET: usize = 4;
pub const SHMEM_ASYNC_ERROR: usize = 8;
pub const SHMEM_GLOBAL_FAULTS: usize = 12;
pub const SHMEM_HDR_SIZE: usize = 16;

// ---- Public data types & device trait --------------------------------------------------------------------------------
/// Hardware properties and SVM VA aperture discovered from `/dev/kgsl-3d0` at startup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProbeInfo {
    pub chip_id: u64,
    pub raw_chip_id: u64,
    pub gpu_id: u32,
    pub gmem_size: u32,
    pub gmem_base: u64,
    pub highest_bank_bit: u32,
    pub uche_trap_base: u64,
    pub va_start: u64,
    pub va_size: u64,
    pub use_writeback: bool,
    pub use_iocoherent: bool,
}

impl ProbeInfo {
    /// Serializes this device's MSM capset into `struct virgl_renderer_capset_drm` wire bytes.
    pub fn encode_capset(&self, priorities: u32) -> [u8; CAPSET_SIZE] {
        let mut out = [0u8; CAPSET_SIZE];
        le::put_u32(&mut out, cap::WIRE_FORMAT_VERSION, 2);
        le::put_u32(&mut out, cap::VERSION_MAJOR, 1);
        le::put_u32(&mut out, cap::VERSION_MINOR, 12);
        le::put_u32(&mut out, cap::VERSION_PATCHLEVEL, 0);
        le::put_u32(&mut out, cap::CONTEXT_TYPE, VIRTGPU_DRM_CONTEXT_MSM);
        le::put_u32(&mut out, cap::PAD, 0);

        le::put_u32(&mut out, cap::HAS_CACHED_COHERENT, 1);
        le::put_u32(&mut out, cap::PRIORITIES, priorities);
        le::put_u64(&mut out, cap::VA_START, self.va_start);
        le::put_u64(&mut out, cap::VA_SIZE, self.va_size);
        le::put_u32(&mut out, cap::GPU_ID, self.gpu_id);
        le::put_u32(&mut out, cap::GMEM_SIZE, self.gmem_size);
        le::put_u64(&mut out, cap::GMEM_BASE, self.gmem_base);
        le::put_u64(&mut out, cap::CHIP_ID, self.chip_id);
        le::put_u32(&mut out, cap::MAX_FREQ, 0);
        le::put_u32(&mut out, cap::HIGHEST_BANK_BIT, self.highest_bank_bit);
        le::put_u64(&mut out, cap::UBWC_SWIZZLE, 0);
        le::put_u64(&mut out, cap::MACROTILE_MODE, 0);
        le::put_u32(&mut out, cap::HAS_RAYTRACING, VIRTGPU_CAP_BOOL_FALSE);
        le::put_u32(&mut out, cap::HAS_PREEMPTION, VIRTGPU_CAP_BOOL_FALSE);
        le::put_u64(&mut out, cap::UCHE_TRAP_BASE, self.uche_trap_base);
        out
    }
}

/// Result of `IOCTL_KGSL_GPUMEM_ALLOC_ID`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllocResult {
    pub id: u32,
    pub mmapsize: u64,
}

/// One indirect buffer command entry for `IOCTL_KGSL_GPU_COMMAND`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CmdIb {
    pub id: u32,
    pub gpuaddr: u64,
    pub size: u64,
    pub offset: u64,
    pub flags: u32,
}

/// Mockable KGSL SVM device interface: [`RealKgsl`] on the phone, fakes in host unit tests.
pub trait KgslDev: Send + Sync {
    fn probe(&self) -> Result<ProbeInfo, String>;
    fn alloc_svm(&self, size: u64, flags: u32) -> Result<AllocResult, Errno>;
    fn mmap_svm(&self, id: u32, iova: u64, mmapsize: u64) -> Result<*mut u8, Errno>;
    fn munmap_svm(&self, ptr: *mut u8, mmapsize: u64);
    fn gpuobj_gpuaddr(&self, id: u32) -> Result<u64, Errno>;
    fn free_id(&self, id: u32);
    fn sync_cache(&self, id: u32, offset: u64, length: u64, op: u32) -> Result<(), Errno>;
    fn drawctxt_create(&self, flags: u32) -> Result<u32, Errno>;
    fn drawctxt_destroy(&self, drawctxt_id: u32);
    fn set_pwr_constraint(&self, _drawctxt_id: u32, _on: bool) -> Result<(), Errno> {
        Ok(())
    }
    fn set_l3_constraint(&self, drawctxt_id: u32, on: bool) -> Result<(), Errno>;
    fn gpu_command(&self, drawctxt_id: u32, timestamp: u32, cmds: &[CmdIb]) -> Result<(), Errno>;
    fn wait_timestamp(&self, drawctxt_id: u32, timestamp: u32, timeout_ms: u32) -> Result<(), Errno>;
    fn reset_stat(&self, drawctxt_id: u32) -> Result<u32, Errno>;
    /// The host's `MemAvailable` in bytes (`/proc/meminfo`), or `None` when it cannot be read. Every SVM buffer is
    /// host memory beside the guest's RAM, so the renderer checks it before allocating (fakes return a fixed figure).
    fn host_available(&self) -> Option<u64> {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        crate::hostmem::parse_meminfo(&text).into_iter().find(|(k, _)| k == "MemAvailable").map(|(_, v)| v)
    }
}

/// One child->VBO bind or unbind operation for [`KgslVboDev::bind_ranges`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BindRange {
    pub child_offset: u64,
    pub target_offset: u64,
    pub length: u64,
    pub child_id: u32,
    pub op: u32,
}

/// Mockable KGSL VBO + memory-import device interface built on top of [`KgslDev`].
pub trait KgslVboDev: KgslDev {
    fn as_kgsl_dev(self: std::sync::Arc<Self>) -> std::sync::Arc<dyn KgslDev>;
    fn probe_vbo_hw(&self) -> Result<ProbeInfo, String>;
    fn alloc_vbo(&self, size: u64, flags: u64) -> Result<(u32, u64), Errno>;
    fn free_gpuobj(&self, id: u32);
    fn import_dmabuf(&self, dmabuf_fd: std::os::fd::RawFd, flags: u64) -> Result<u32, Errno>;
    fn import_useraddr(&self, virtaddr: u64, flags: u64) -> Result<u32, Errno>;
    fn bind_ranges(&self, vbo_id: u32, ranges: &[BindRange]) -> Result<(), Errno>;
}

// ---- RealKgsl (/dev/kgsl-3d0) ----------------------------------------------------------------------------------------
fn is_l3_unsupported_errno(code: i32) -> bool {
    code == libc::EINVAL || code == libc::ENOTSUP || code == libc::ENOSYS || code == libc::EOPNOTSUPP
}

/// Live `/dev/kgsl-3d0` device driver implementing [`KgslDev`].
#[derive(Debug)]
pub struct RealKgsl {
    fd: OwnedFd,
    l3_unsupported: AtomicBool,
}

impl RealKgsl {
    /// Opens `/dev/kgsl-3d0` read-write, close-on-exec.
    pub fn open() -> Result<Self, String> {
        // SAFETY: NUL-terminated static device path; no O_CREAT so no mode argument.
        let fd = unsafe { libc::open(c"/dev/kgsl-3d0".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!("{KGSL_DEVICE_NODE}: {}", xh_core::sys::error_text(&err)));
        }
        // SAFETY: `fd` is a newly opened descriptor owned exclusively by this struct.
        Ok(Self { fd: unsafe { OwnedFd::from_raw_fd(fd) }, l3_unsupported: AtomicBool::new(false) })
    }

    /// Calls `ioctl` retrying on `EINTR`.
    fn ioctl<T>(&self, request: u32, arg: &mut T) -> Result<(), Errno> {
        loop {
            // SAFETY: caller passes a struct matching `request`'s UAPI layout.
            match unsafe { xh_core::ioctl::ioctl(self.fd.as_raw_fd(), request, arg as *mut T) } {
                Ok(_) => return Ok(()),
                Err(e) => {
                    let code = e.raw_os_error().unwrap_or(libc::EIO);
                    if code != libc::EINTR {
                        return Err(Errno(code));
                    }
                }
            }
        }
    }

    fn getprop<T>(&self, kind: u32, out: &mut T) -> Result<(), Errno> {
        let mut req = KgslDeviceGetproperty { kind, value: (out as *mut T).cast(), sizebytes: size_of::<T>() };
        self.ioctl(IOCTL_KGSL_DEVICE_GETPROPERTY, &mut req)
    }

    fn set_constraint(&self, prop_kind: u32, kind: u32, level: u32, drawctxt_id: u32, on: bool) -> Result<(), Errno> {
        let pwr = KgslDeviceConstraintPwrlevel { level };
        let mut constraint = KgslDeviceConstraint {
            kind,
            context_id: drawctxt_id,
            data: if on { (&pwr as *const KgslDeviceConstraintPwrlevel) as u64 } else { 0 },
            size: if on { size_of::<KgslDeviceConstraintPwrlevel>() } else { 0 },
        };
        let mut prop = KgslDeviceGetproperty {
            kind: prop_kind,
            value: (&mut constraint as *mut KgslDeviceConstraint).cast::<c_void>(),
            sizebytes: size_of::<KgslDeviceConstraint>(),
        };
        self.ioctl(IOCTL_KGSL_SETPROPERTY, &mut prop)
    }

    /// Probes the low SVM aperture bound (and optional cache sync) using a hint of `0x1000` (clamps up to `svm_lo`).
    /// Returns `(svm_lo, effective_flags)` where `effective_flags` reflects the kernel-accepted allocation flags.
    fn probe_svm_low(&self, flags: u32, test_sync: bool) -> Result<(u64, u64), Errno> {
        let mut req = KgslGpumemAllocId { flags, size: 4096, ..KgslGpumemAllocId::default() };
        self.ioctl(IOCTL_KGSL_GPUMEM_ALLOC_ID, &mut req)?;
        let alloc_flags = u64::from(req.flags);
        let alloc = AllocResult { id: req.id, mmapsize: req.mmapsize as u64 };
        let len = usize::try_from(alloc.mmapsize).map_err(|_| {
            self.free_id(alloc.id);
            Errno(libc::EINVAL)
        })?;
        let off = ((alloc.id as u64) << 12) as libc::off_t;
        // SAFETY: mapping our freshly allocated KGSL object with a non-FIXED low hint so the kernel clamps up.
        let map = unsafe {
            libc::mmap(
                0x1000usize as *mut c_void,
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                self.fd.as_raw_fd(),
                off,
            )
        };
        if map == libc::MAP_FAILED {
            let err = Errno::last();
            self.free_id(alloc.id);
            return Err(err);
        }
        let svm_lo = map as u64;
        let (gpuaddr, obj_flags) = self.gpuobj_info(alloc.id);
        let sync_res = if test_sync && gpuaddr == Ok(svm_lo) {
            self.sync_cache(alloc.id, 0, 4096, KGSL_GPUMEM_CACHE_TO_GPU)
        } else {
            Ok(())
        };
        self.munmap_svm(map.cast::<u8>(), alloc.mmapsize);
        self.free_id(alloc.id);
        match gpuaddr {
            Ok(addr) if addr == svm_lo => {}
            Ok(_) => return Err(Errno(libc::ENOTSUP)),
            Err(e) => return Err(e),
        }
        sync_res?;
        let effective_flags = match obj_flags {
            Some(f) => alloc_flags & f,
            None => alloc_flags,
        };
        Ok((svm_lo, effective_flags))
    }

    fn gpuobj_info(&self, id: u32) -> (Result<u64, Errno>, Option<u64>) {
        let mut info = KgslGpuobjInfo { id, ..KgslGpuobjInfo::default() };
        match self.ioctl(IOCTL_KGSL_GPUOBJ_INFO, &mut info) {
            Ok(()) => (Ok(info.gpuaddr), Some(info.flags)),
            Err(Errno(libc::ENOTTY)) => {
                let mut legacy = KgslGpumemGetInfo { id, ..KgslGpumemGetInfo::default() };
                match self.ioctl(IOCTL_KGSL_GPUMEM_GET_INFO, &mut legacy) {
                    Ok(()) => (Ok(legacy.gpuaddr), Some(u64::from(legacy.flags))),
                    Err(e) => (Err(e), None),
                }
            }
            Err(e) => (Err(e), None),
        }
    }

    /// Probes the high SVM aperture bound using a hint of `0x7f_0000_0000` (clamps down to `svm_hi - mmapsize`).
    fn probe_svm_high(&self, flags: u32) -> Result<u64, Errno> {
        let alloc = self.alloc_svm(4096, flags)?;
        let len = usize::try_from(alloc.mmapsize).map_err(|_| {
            self.free_id(alloc.id);
            Errno(libc::EINVAL)
        })?;
        let off = ((alloc.id as u64) << 12) as libc::off_t;
        // SAFETY: mapping our freshly allocated KGSL object with a non-FIXED high hint so the kernel clamps down.
        let map = unsafe {
            libc::mmap(
                0x7f_0000_0000usize as *mut c_void,
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                self.fd.as_raw_fd(),
                off,
            )
        };
        if map == libc::MAP_FAILED {
            let err = Errno::last();
            self.free_id(alloc.id);
            return Err(err);
        }
        let base = map as u64;
        let gpuaddr = self.gpuobj_gpuaddr(alloc.id);
        self.munmap_svm(map.cast::<u8>(), alloc.mmapsize);
        self.free_id(alloc.id);
        match gpuaddr {
            Ok(addr) if addr == base => {}
            Ok(_) => return Err(Errno(libc::ENOTSUP)),
            Err(e) => return Err(e),
        }
        base.checked_add(alloc.mmapsize).ok_or(Errno(libc::EOVERFLOW))
    }

    /// Probes whether a single page at `addr` maps via `MAP_FIXED_NOREPLACE` with matching GPU address.
    fn probe_svm_fixed(&self, addr: u64, flags: u32) -> bool {
        let Ok(alloc) = self.alloc_svm(4096, flags) else {
            return false;
        };
        let Ok(ptr) = self.mmap_svm(alloc.id, addr, alloc.mmapsize) else {
            self.free_id(alloc.id);
            return false;
        };
        let gpuaddr = self.gpuobj_gpuaddr(alloc.id);
        self.munmap_svm(ptr, alloc.mmapsize);
        self.free_id(alloc.id);
        gpuaddr == Ok(addr)
    }

    /// Fallback window probe for 5.10+ GKI kernels where `mmap(0x1000)` allocates top-down near `svm_hi`
    /// or 39-bit VA hosts where `svm_hi` sits above the usable SVM range.
    /// Picks the largest contiguous `[lo, hi)` window (>= `MIN_SVM_VA_SIZE`) that has no `ENOMEM` aperture hole.
    fn probe_svm_window_bounds(&self, flags: u32, svm_hi: u64) -> Option<(u64, u64)> {
        const LO_CANDIDATES: [u64; 6] =
            [0x10_0000_0000, 0x8_0000_0000, 0x1_0000_0000, 0x4000_0000, 0x1000_0000, 0x100_0000];
        const HI_CANDIDATES: [u64; 11] = [
            0, // placeholder for svm_hi
            0x38_0000_0000,
            0x30_0000_0000,
            0x20_0000_0000,
            0x1fc0_000000, // 63 GiB window below 0x1fffc00000..0x2000000000 kernel stub pool
            0x1f_0000_0000,
            0x18_0000_0000,
            0x10_0000_0000,
            0x8_0000_0000,
            0x4_0000_0000,
            0x1_0000_0000,
        ];
        for (idx, &raw_hi) in HI_CANDIDATES.iter().enumerate() {
            let hi = if idx == 0 { svm_hi } else { raw_hi.min(svm_hi) };
            for lo in LO_CANDIDATES {
                if lo >= hi || hi - lo < MIN_SVM_VA_SIZE {
                    continue;
                }
                let mid = ((lo + hi) / 2) & !0xfff;
                let top = (hi - 4096) & !0xfff;
                if self.probe_svm_fixed(lo, flags)
                    && self.probe_svm_fixed(lo + MIN_SVM_VA_SIZE, flags)
                    && self.probe_svm_fixed(mid, flags)
                    && self.probe_svm_fixed(top, flags)
                {
                    return Some((lo, hi));
                }
            }
        }
        None
    }

    /// True when a 4 KiB KGSL object can be pinned at exactly `addr` (GPU VA == CPU VA); the object is given back.
    fn svm_addr_pins(&self, addr: u64, flags: u32) -> bool {
        self.probe_svm_fixed(addr, flags)
    }

    /// The low edge of the SVM range for kernels that do not clamp a low `mmap` hint up (Galaxy S23, SM8550, kernel
    /// 5.15.197: the `0x1000` hint comes back as the top page of the range). Walks down from `hi` in doubling steps
    /// while a fixed-address object still pins, then bisects the last gap. `None` when not even `hi - 4 KiB` pins.
    fn find_svm_low_from_top(&self, hi: u64, flags: u32) -> Option<u64> {
        const PAGE: u64 = 4096;
        let mut good = hi.checked_sub(PAGE)?;
        if !self.svm_addr_pins(good, flags) {
            return None;
        }
        let mut step = PAGE;
        let mut bad = loop {
            step = step.saturating_mul(2);
            if step >= hi {
                break 0;
            }
            let addr = hi - step;
            if self.svm_addr_pins(addr, flags) {
                good = addr;
            } else {
                break addr;
            }
        };
        while good - bad > PAGE {
            let mid = bad + (((good - bad) / 2) & !(PAGE - 1));
            if mid <= bad || mid >= good {
                break;
            }
            if self.svm_addr_pins(mid, flags) {
                good = mid;
            } else {
                bad = mid;
            }
        }
        Some(good)
    }
}

/// Canonicalizes KGSL's `devinfo.chip_id` for Mesa/Turnip's `freedreno_devices.py` lookup.
///
/// Most Adreno entries key on a zeroed low (fuse/patch) byte (e.g. A610 `0x06010000`, A750 `0x43051400`, A830
/// `0x44050000`), so stripping `& !0xff` hits the canonical row. Several A6xx/A7xx/A8xx GPUs instead require an exact
/// non-zero low byte (no `..00` row exists, or `..00` is a different SKU — e.g. `0x07030001` FD730, `0x07030002`
/// Adreno730v3/FD725 with `cmdbuf_start_a725_quirk`, `0x43050a01` FD740 vs `0x43050a00` FDA32); keep those verbatim so
/// Turnip enumerates them instead of returning `VK_ERROR_INCOMPATIBLE_DRIVER`.
pub(crate) fn canonical_chip_id(raw_chip_id: u64) -> u64 {
    match raw_chip_id & 0xffff_ffff {
        0x0606_0201 // FD644 (A662)
        | 0x0703_0001 // FD730 (Adreno 730 v1/v2)
        | 0x0703_0002 // FD725 / Adreno730v3 (SM8475, cmdbuf_start_a725_quirk)
        | 0x4305_0a01 // FD740 (0x43050a00 is FDA32)
        | 0x4305_0c01 // Adreno X1-85
        | 0x4403_0a20 // Adreno 829
        | 0x4407_0031 // Adreno X2-85
        | 0x4407_0041 => raw_chip_id, // Adreno X2-90
        _ => raw_chip_id & !0xff,
    }
}

impl KgslDev for RealKgsl {
    fn probe(&self) -> Result<ProbeInfo, String> {
        let mut devinfo = KgslDevinfo::default();
        self.getprop(KGSL_PROP_DEVICE_INFO, &mut devinfo).map_err(|e| format!("KGSL_PROP_DEVICE_INFO failed: {e}"))?;

        let raw_chip_id = devinfo.chip_id as u64;
        let chip_id = canonical_chip_id(raw_chip_id);
        let mut gpu_id = devinfo.gpu_id;
        if gpu_id == 0 {
            gpu_id = ((devinfo.chip_id >> 24) & 0xff) * 100
                + ((devinfo.chip_id >> 16) & 0xff) * 10
                + ((devinfo.chip_id >> 8) & 0xff);
        }
        let gmem_size = devinfo.gmem_sizebytes as u32;

        let mut gmem_base: u64 = 0;
        let _ = self.getprop(KGSL_PROP_UCHE_GMEM_VADDR, &mut gmem_base);

        let mut highest_bank_bit: u32 = 0;
        let _ = self.getprop(KGSL_PROP_HIGHEST_BANK_BIT, &mut highest_bank_bit);

        let mut uche_trap_base: u64 = 0;
        if self.getprop(KGSL_PROP_UCHE_TRAP_BASE, &mut uche_trap_base).is_err() {
            uche_trap_base = FALLBACK_UCHE_TRAP_BASE;
        }

        let ioc_flag = KGSL_MEMFLAGS_IOCOHERENT as u32;
        let (use_writeback, use_iocoherent, mut svm_lo) =
            match self.probe_svm_low(KGSL_MEMFLAGS_USE_CPU_MAP | KGSL_CACHEMODE_WRITEBACK | ioc_flag, false) {
                Ok((lo, eff_flags)) if (eff_flags & KGSL_MEMFLAGS_IOCOHERENT) != 0 => (true, true, lo),
                _ => match self.probe_svm_low(KGSL_MEMFLAGS_USE_CPU_MAP | KGSL_CACHEMODE_WRITEBACK, true) {
                    Ok((lo, _)) => (true, false, lo),
                    Err(_) => {
                        let (lo, _) = self
                            .probe_svm_low(KGSL_MEMFLAGS_USE_CPU_MAP | KGSL_CACHEMODE_WRITECOMBINE, false)
                            .map_err(|e| format!("KGSL SVM low-bound probe failed: {e}"))?;
                        (false, false, lo)
                    }
                },
            };

        let cache_flag = if use_writeback { KGSL_CACHEMODE_WRITEBACK } else { KGSL_CACHEMODE_WRITECOMBINE }
            | if use_iocoherent { ioc_flag } else { 0 };
        let svm_flags = KGSL_MEMFLAGS_USE_CPU_MAP | cache_flag;
        let mut svm_hi =
            self.probe_svm_high(svm_flags).map_err(|e| format!("KGSL SVM high-bound probe failed: {e}"))?;
        // A kernel that does not clamp the low hint up returns the top of the range from `probe_svm_low`, and the
        // window collapses to one page: find the real low edge from the top first, falling back to fixed window bounds.
        if svm_hi.saturating_sub(svm_lo) < MIN_SVM_VA_SIZE {
            if let Some(found_lo) = self.find_svm_low_from_top(svm_hi, svm_flags) {
                svm_lo = found_lo;
            }
        }
        if svm_hi <= svm_lo || svm_hi - svm_lo < MIN_SVM_VA_SIZE {
            if let Some((lo, hi)) = self.probe_svm_window_bounds(svm_flags, svm_hi) {
                svm_lo = lo;
                svm_hi = hi;
            }
        }

        if svm_hi <= svm_lo {
            return Err(format!("invalid KGSL SVM window: lo=0x{svm_lo:x} hi=0x{svm_hi:x}"));
        }
        let va_size = svm_hi - svm_lo;
        if va_size < MIN_SVM_VA_SIZE {
            return Err(format!(
                "KGSL SVM window too small: [0x{svm_lo:x}, 0x{svm_hi:x}) ({} MiB < 256 MiB)",
                va_size >> 20
            ));
        }

        Ok(ProbeInfo {
            chip_id,
            raw_chip_id,
            gpu_id,
            gmem_size,
            gmem_base,
            highest_bank_bit,
            uche_trap_base,
            va_start: svm_lo,
            va_size,
            use_writeback,
            use_iocoherent,
        })
    }

    fn alloc_svm(&self, size: u64, flags: u32) -> Result<AllocResult, Errno> {
        let sz = usize::try_from(size).map_err(|_| Errno(libc::ENOMEM))?;
        let mut req = KgslGpumemAllocId { flags, size: sz, ..KgslGpumemAllocId::default() };
        self.ioctl(IOCTL_KGSL_GPUMEM_ALLOC_ID, &mut req)?;
        Ok(AllocResult { id: req.id, mmapsize: req.mmapsize as u64 })
    }

    fn mmap_svm(&self, id: u32, iova: u64, mmapsize: u64) -> Result<*mut u8, Errno> {
        if mmapsize == 0 {
            return Err(Errno(libc::EINVAL));
        }
        let addr = usize::try_from(iova).map_err(|_| Errno(libc::EINVAL))?;
        let len = usize::try_from(mmapsize).map_err(|_| Errno(libc::EINVAL))?;
        let off = ((id as u64) << 12) as libc::off_t;
        // SAFETY: mapping our KGSL object at exact address `iova` without clobbering existing mappings.
        let map = unsafe {
            libc::mmap(
                addr as *mut c_void,
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | MAP_FIXED_NOREPLACE,
                self.fd.as_raw_fd(),
                off,
            )
        };
        if map == libc::MAP_FAILED {
            return Err(Errno::last());
        }
        if map as u64 != iova {
            // Older kernels (4.14 without MAP_FIXED_NOREPLACE) treat the address as a hint and may relocate it.
            // SAFETY: `map` was returned by `mmap` above with length `len`.
            unsafe { libc::munmap(map, len) };
            return Err(Errno(libc::EEXIST));
        }
        match self.gpuobj_gpuaddr(id) {
            Ok(gpuaddr) if gpuaddr == iova => Ok(map.cast::<u8>()),
            _ => {
                // SAFETY: `map` was returned by `mmap` above with length `len`.
                unsafe { libc::munmap(map, len) };
                Err(Errno(libc::EINVAL))
            }
        }
    }

    fn munmap_svm(&self, ptr: *mut u8, mmapsize: u64) {
        if ptr.is_null() || mmapsize == 0 {
            return;
        }
        if let Ok(len) = usize::try_from(mmapsize) {
            // SAFETY: caller hands back the mapping returned by `mmap_svm` with its exact `mmapsize`.
            unsafe { libc::munmap(ptr.cast(), len) };
        }
    }

    fn gpuobj_gpuaddr(&self, id: u32) -> Result<u64, Errno> {
        let mut info = KgslGpuobjInfo { id, ..KgslGpuobjInfo::default() };
        match self.ioctl(IOCTL_KGSL_GPUOBJ_INFO, &mut info) {
            Ok(()) => Ok(info.gpuaddr),
            Err(Errno(libc::ENOTTY)) => {
                let mut legacy = KgslGpumemGetInfo { id, ..KgslGpumemGetInfo::default() };
                self.ioctl(IOCTL_KGSL_GPUMEM_GET_INFO, &mut legacy)?;
                Ok(legacy.gpuaddr)
            }
            Err(e) => Err(e),
        }
    }

    fn free_id(&self, id: u32) {
        let mut req = KgslGpumemFreeId { id, pad: 0 };
        let _ = self.ioctl(IOCTL_KGSL_GPUMEM_FREE_ID, &mut req);
    }

    fn sync_cache(&self, id: u32, offset: u64, length: u64, op: u32) -> Result<(), Errno> {
        let off = usize::try_from(offset).map_err(|_| Errno(libc::EINVAL))?;
        let len = usize::try_from(length).map_err(|_| Errno(libc::EINVAL))?;
        let mut req = KgslGpumemSyncCache { gpuaddr: 0, id, op, offset: off, length: len };
        self.ioctl(IOCTL_KGSL_GPUMEM_SYNC_CACHE, &mut req)
    }

    fn drawctxt_create(&self, flags: u32) -> Result<u32, Errno> {
        let mut req = KgslDrawctxtCreate { flags, drawctxt_id: 0 };
        match self.ioctl(IOCTL_KGSL_DRAWCTXT_CREATE, &mut req) {
            Ok(()) => Ok(req.drawctxt_id),
            Err(e)
                if e.0 == libc::EINVAL && (flags & (KGSL_CONTEXT_PRIORITY_MASK | KGSL_CONTEXT_PWR_CONSTRAINT)) != 0 =>
            {
                let fallback = flags & !(KGSL_CONTEXT_PRIORITY_MASK | KGSL_CONTEXT_PWR_CONSTRAINT);
                let mut req2 = KgslDrawctxtCreate { flags: fallback, drawctxt_id: 0 };
                self.ioctl(IOCTL_KGSL_DRAWCTXT_CREATE, &mut req2)?;
                Ok(req2.drawctxt_id)
            }
            Err(e) => Err(e),
        }
    }

    fn drawctxt_destroy(&self, drawctxt_id: u32) {
        let mut req = KgslDrawctxtDestroy { drawctxt_id };
        let _ = self.ioctl(IOCTL_KGSL_DRAWCTXT_DESTROY, &mut req);
    }

    fn set_pwr_constraint(&self, drawctxt_id: u32, on: bool) -> Result<(), Errno> {
        let kind = if on { KGSL_CONSTRAINT_PWRLEVEL } else { KGSL_CONSTRAINT_NONE };
        self.set_constraint(KGSL_PROP_PWR_CONSTRAINT, kind, KGSL_CONSTRAINT_PWR_MAX, drawctxt_id, on)
    }

    fn set_l3_constraint(&self, drawctxt_id: u32, on: bool) -> Result<(), Errno> {
        if self.l3_unsupported.load(Ordering::Acquire) {
            return Ok(());
        }
        let kind = if on { KGSL_CONSTRAINT_L3_PWRLEVEL } else { KGSL_CONSTRAINT_L3_NONE };
        match self.set_constraint(KGSL_PROP_L3_PWR_CONSTRAINT, kind, KGSL_CONSTRAINT_L3_MAX, drawctxt_id, on) {
            Ok(()) => Ok(()),
            Err(Errno(code)) if is_l3_unsupported_errno(code) => {
                self.l3_unsupported.store(true, Ordering::Release);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn gpu_command(&self, drawctxt_id: u32, timestamp: u32, cmds: &[CmdIb]) -> Result<(), Errno> {
        let mut stack = [KgslCommandObject::default(); 16];
        let heap: Vec<KgslCommandObject>;
        let list: &[KgslCommandObject] = if cmds.len() <= stack.len() {
            for (dst, src) in stack.iter_mut().zip(cmds.iter()) {
                *dst = KgslCommandObject {
                    offset: src.offset,
                    gpuaddr: src.gpuaddr,
                    size: src.size,
                    flags: src.flags,
                    id: src.id,
                };
            }
            &stack[..cmds.len()]
        } else {
            heap = cmds
                .iter()
                .map(|src| KgslCommandObject {
                    offset: src.offset,
                    gpuaddr: src.gpuaddr,
                    size: src.size,
                    flags: src.flags,
                    id: src.id,
                })
                .collect();
            &heap
        };

        let mut req = KgslGpuCommand {
            flags: KGSL_CMDBATCH_SUBMIT_IB_LIST,
            cmdlist: if list.is_empty() { 0 } else { list.as_ptr() as u64 },
            cmdsize: size_of::<KgslCommandObject>() as u32,
            numcmds: list.len() as u32,
            objlist: 0,
            objsize: 0,
            numobjs: 0,
            synclist: 0,
            syncsize: 0,
            numsyncs: 0,
            context_id: drawctxt_id,
            timestamp,
        };
        self.ioctl(IOCTL_KGSL_GPU_COMMAND, &mut req)
    }

    fn wait_timestamp(&self, drawctxt_id: u32, timestamp: u32, timeout_ms: u32) -> Result<(), Errno> {
        let mut req = KgslDeviceWaittimestampCtxtid { context_id: drawctxt_id, timestamp, timeout: timeout_ms };
        self.ioctl(IOCTL_KGSL_DEVICE_WAITTIMESTAMP_CTXTID, &mut req)
    }

    fn reset_stat(&self, drawctxt_id: u32) -> Result<u32, Errno> {
        let mut status = drawctxt_id;
        self.getprop(KGSL_PROP_GPU_RESET_STAT, &mut status)?;
        Ok(status)
    }
}

impl KgslVboDev for RealKgsl {
    fn as_kgsl_dev(self: std::sync::Arc<Self>) -> std::sync::Arc<dyn KgslDev> {
        self
    }

    fn probe_vbo_hw(&self) -> Result<ProbeInfo, String> {
        let mut devinfo = KgslDevinfo::default();
        self.getprop(KGSL_PROP_DEVICE_INFO, &mut devinfo)
            .map_err(|e| format!("KGSL_PROP_DEVICE_INFO failed: {e}"))?;

        let raw_chip_id = devinfo.chip_id as u64;
        let chip_id = canonical_chip_id(raw_chip_id);
        let mut gpu_id = devinfo.gpu_id;
        if gpu_id == 0 {
            gpu_id = ((devinfo.chip_id >> 24) & 0xff) * 100
                + ((devinfo.chip_id >> 16) & 0xff) * 10
                + ((devinfo.chip_id >> 8) & 0xff);
        }
        let gmem_size = devinfo.gmem_sizebytes as u32;

        let mut gmem_base: u64 = 0;
        let _ = self.getprop(KGSL_PROP_UCHE_GMEM_VADDR, &mut gmem_base);

        let mut highest_bank_bit: u32 = 0;
        let _ = self.getprop(KGSL_PROP_HIGHEST_BANK_BIT, &mut highest_bank_bit);

        let mut uche_trap_base: u64 = 0;
        if self.getprop(KGSL_PROP_UCHE_TRAP_BASE, &mut uche_trap_base).is_err() {
            uche_trap_base = FALLBACK_UCHE_TRAP_BASE;
        }

        // Probe cache coherency / writeback without requiring an SVM aperture.
        let (use_writeback, use_iocoherent) = {
            let mut req = KgslGpuobjAlloc {
                size: 4096,
                flags: u64::from(KGSL_CACHEMODE_WRITEBACK) | KGSL_MEMFLAGS_IOCOHERENT,
                ..KgslGpuobjAlloc::default()
            };
            if self.ioctl(IOCTL_KGSL_GPUOBJ_ALLOC, &mut req).is_ok() {
                let (_, eff) = self.gpuobj_info(req.id);
                let ioc = eff.is_some_and(|f| (f & KGSL_MEMFLAGS_IOCOHERENT) != 0);
                self.free_gpuobj(req.id);
                (true, ioc)
            } else {
                let mut wb_req =
                    KgslGpuobjAlloc { size: 4096, flags: u64::from(KGSL_CACHEMODE_WRITEBACK), ..KgslGpuobjAlloc::default() };
                if self.ioctl(IOCTL_KGSL_GPUOBJ_ALLOC, &mut wb_req).is_ok() {
                    self.free_gpuobj(wb_req.id);
                    (true, false)
                } else {
                    (false, false)
                }
            }
        };

        Ok(ProbeInfo {
            chip_id,
            raw_chip_id,
            gpu_id,
            gmem_size,
            gmem_base,
            highest_bank_bit,
            uche_trap_base,
            va_start: 0,
            va_size: 0,
            use_writeback,
            use_iocoherent,
        })
    }

    fn alloc_vbo(&self, size: u64, flags: u64) -> Result<(u32, u64), Errno> {
        let mut req = KgslGpuobjAlloc { size, flags: KGSL_MEMFLAGS_VBO | flags, ..KgslGpuobjAlloc::default() };
        self.ioctl(IOCTL_KGSL_GPUOBJ_ALLOC, &mut req)?;
        let (gpuaddr, _) = self.gpuobj_info(req.id);
        match gpuaddr {
            Ok(addr) if addr != 0 => Ok((req.id, addr)),
            Ok(_) => {
                self.free_gpuobj(req.id);
                Err(Errno(libc::ENOMEM))
            }
            Err(e) => {
                self.free_gpuobj(req.id);
                Err(e)
            }
        }
    }

    fn free_gpuobj(&self, id: u32) {
        let mut req = KgslGpuobjFree { id, ..KgslGpuobjFree::default() };
        if self.ioctl(IOCTL_KGSL_GPUOBJ_FREE, &mut req).is_err() {
            self.free_id(id);
        }
    }

    fn import_dmabuf(&self, dmabuf_fd: std::os::fd::RawFd, flags: u64) -> Result<u32, Errno> {
        let mut priv_data = KgslGpuobjImportDmabuf { fd: dmabuf_fd };
        let mut req = KgslGpuobjImport {
            priv_ptr: (&mut priv_data as *mut KgslGpuobjImportDmabuf) as u64,
            priv_len: size_of::<KgslGpuobjImportDmabuf>() as u64,
            flags,
            mem_type: KGSL_USER_MEM_TYPE_DMABUF,
            id: 0,
        };
        self.ioctl(IOCTL_KGSL_GPUOBJ_IMPORT, &mut req)?;
        Ok(req.id)
    }

    fn import_useraddr(&self, virtaddr: u64, flags: u64) -> Result<u32, Errno> {
        let mut priv_data = KgslGpuobjImportUseraddr { virtaddr };
        let mut req = KgslGpuobjImport {
            priv_ptr: (&mut priv_data as *mut KgslGpuobjImportUseraddr) as u64,
            priv_len: size_of::<KgslGpuobjImportUseraddr>() as u64,
            flags,
            mem_type: KGSL_USER_MEM_TYPE_ADDR,
            id: 0,
        };
        self.ioctl(IOCTL_KGSL_GPUOBJ_IMPORT, &mut req)?;
        Ok(req.id)
    }

    fn bind_ranges(&self, vbo_id: u32, ranges: &[BindRange]) -> Result<(), Errno> {
        if ranges.is_empty() {
            return Ok(());
        }
        let mut k_ranges: Vec<KgslGpumemBindRange> = Vec::with_capacity(ranges.len());
        for r in ranges {
            k_ranges.push(KgslGpumemBindRange {
                child_offset: r.child_offset,
                target_offset: r.target_offset,
                length: r.length,
                child_id: r.child_id,
                op: r.op,
            });
        }
        let mut req = KgslGpumemBindRanges {
            ranges: k_ranges.as_ptr() as u64,
            ranges_nents: u32::try_from(k_ranges.len()).map_err(|_| Errno(libc::EINVAL))?,
            ranges_size: size_of::<KgslGpumemBindRange>() as u32,
            id: vbo_id,
            flags: 0,
            fence_id: 0,
            padding: 0,
        };
        self.ioctl(IOCTL_KGSL_GPUMEM_BIND_RANGES, &mut req)
    }
}

/// Maps `[0, len)` of `fd` through a closed second-open `/proc/self/fd/<fd>` view so `KGSL_USER_MEM_TYPE_ADDR`
/// does not find an entry in the process fd table (matching `gpuctl.rs:svm_routes`). Falls back to direct `fd` map.
pub(crate) fn mmap_closed_memfd_slice(fd: std::os::fd::RawFd, offset: i64, len: usize) -> Result<*mut u8, Errno> {
    let path = std::ffi::CString::new(format!("/proc/self/fd/{fd}")).map_err(|_| Errno(libc::EINVAL))?;
    // SAFETY: NUL-terminated procfs path; returned fd is closed immediately after `mmap`.
    let view = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    let map_fd = if view >= 0 { view } else { fd };
    // SAFETY: maps our valid memfd/slice into a fresh kernel-chosen VA (`MAP_SHARED`).
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            map_fd,
            offset,
        )
    };
    let err = if ptr == libc::MAP_FAILED { Some(Errno::last()) } else { None };
    if view >= 0 {
        // SAFETY: closing temporary second-open fd; mapping retains references to the pages.
        unsafe { libc::close(view) };
    }
    if let Some(e) = err {
        return Err(e);
    }
    Ok(ptr.cast::<u8>())
}

fn verify_swapped_bind_and_dual_alias(dev: &RealKgsl, vbo_id: u32, child_id: u32) -> Result<(), String> {
    let half = 512u64 << 10;
    let init = [
        BindRange {
            child_offset: half,
            target_offset: 0,
            length: half,
            child_id,
            op: KGSL_GPUMEM_RANGE_OP_BIND,
        },
        BindRange {
            child_offset: 0,
            target_offset: half,
            length: half,
            child_id,
            op: KGSL_GPUMEM_RANGE_OP_BIND,
        },
        BindRange {
            child_offset: 0,
            target_offset: 2 << 20,
            length: half,
            child_id,
            op: KGSL_GPUMEM_RANGE_OP_BIND,
        },
    ];
    if let Err(e) = dev.bind_ranges(vbo_id, &init) {
        return Err(format!("BIND_RANGES (non-zero child_offset + dual-alias): {e}"));
    }
    // Verify single-alias UNBIND leaves sibling aliases intact.
    let single_unbind = [BindRange {
        child_offset: 0,
        target_offset: half,
        length: half,
        child_id,
        op: KGSL_GPUMEM_RANGE_OP_UNBIND,
    }];
    let res = dev.bind_ranges(vbo_id, &single_unbind);
    let cleanup = [
        BindRange {
            child_offset: 0,
            target_offset: 0,
            length: half,
            child_id,
            op: KGSL_GPUMEM_RANGE_OP_UNBIND,
        },
        BindRange {
            child_offset: 0,
            target_offset: 2 << 20,
            length: half,
            child_id,
            op: KGSL_GPUMEM_RANGE_OP_UNBIND,
        },
    ];
    let _ = dev.bind_ranges(vbo_id, &cleanup);
    res.map_err(|e| format!("BIND_RANGES (single-alias unbind): {e}"))
}

/// Fast ~1 ms startup probe for Route 1: `KGSL_MEMFLAGS_VBO` + `KGSL_USER_MEM_TYPE_ADDR` over a closed-view `memfd`
/// VMA + multi-entry non-zero `child_offset` `BIND_RANGES`. Cleans up all temporary resources before returning.
pub fn probe_vbo_useraddr_support() -> Result<(), String> {
    let dev = RealKgsl::open()?;
    let (vbo_id, _) = dev
        .alloc_vbo(4 << 20, KGSL_MEMFLAGS_VBO_NO_MAP_ZERO)
        .map_err(|e| format!("VBO alloc: {e}"))?;
    let mem_res = xh_core::fd::sealed_memfd(c"oneios-vbo-probe", 0, 1 << 20);
    let memfd = match mem_res {
        Ok(fd) => fd,
        Err(e) => {
            dev.free_gpuobj(vbo_id);
            return Err(format!("memfd: {}", xh_core::sys::error_text(&e)));
        }
    };
    let map = match mmap_closed_memfd_slice(memfd.as_raw_fd(), 0, 1 << 20) {
        Ok(p) => p,
        Err(e) => {
            dev.free_gpuobj(vbo_id);
            return Err(format!("mmap closed view: {e}"));
        }
    };
    let flag_tries = [
        KGSL_MEMFLAGS_IOCOHERENT | u64::from(KGSL_CACHEMODE_WRITEBACK),
        KGSL_MEMFLAGS_IOCOHERENT,
        u64::from(KGSL_CACHEMODE_WRITEBACK),
        0,
    ];
    let mut child_id = 0u32;
    let mut last_err = Errno(libc::EINVAL);
    for flags in flag_tries {
        match dev.import_useraddr(map as u64, flags) {
            Ok(id) => {
                child_id = id;
                break;
            }
            Err(e) => last_err = e,
        }
    }
    if child_id == 0 {
        // SAFETY: `map` was returned by `mmap_closed_memfd_slice(..., 1 << 20)`.
        unsafe { libc::munmap(map.cast(), 1 << 20) };
        dev.free_gpuobj(vbo_id);
        return Err(format!("USER_MEM_TYPE_ADDR: {last_err}"));
    }
    let check = verify_swapped_bind_and_dual_alias(&dev, vbo_id, child_id);
    dev.free_gpuobj(child_id);
    // SAFETY: child gpuobj is freed before unmapping the user VMA.
    unsafe { libc::munmap(map.cast(), 1 << 20) };
    dev.free_gpuobj(vbo_id);
    check
}

/// Fast ~1 ms startup probe for Route 2A: `/dev/dma_heap/system` RWX `mmap` (with ARM64 code-exec test) + KGSL
/// `USER_MEM_TYPE_DMABUF` + `KGSL_MEMFLAGS_VBO` + multi-entry non-zero `child_offset` `BIND_RANGES`.
pub fn probe_vbo_dma_heap_support() -> Result<(), String> {
    #[repr(C)]
    struct DmaHeapAllocationData {
        len: u64,
        fd: u32,
        fd_flags: u32,
        heap_flags: u64,
    }
    const DMA_HEAP_IOCTL_ALLOC: u32 = xh_core::ioctl::iowr(b'H', 0, size_of::<DmaHeapAllocationData>());

    let dev = RealKgsl::open()?;
    let (vbo_id, _) = dev
        .alloc_vbo(4 << 20, KGSL_MEMFLAGS_VBO_NO_MAP_ZERO)
        .map_err(|e| format!("VBO alloc: {e}"))?;
    let heap = match std::fs::OpenOptions::new().read(true).open("/dev/dma_heap/system") {
        Ok(f) => f,
        Err(e) => {
            dev.free_gpuobj(vbo_id);
            return Err(format!("/dev/dma_heap/system: {}", xh_core::sys::error_text(&e)));
        }
    };
    let mut alloc = DmaHeapAllocationData {
        len: 1 << 20,
        fd: 0,
        fd_flags: (libc::O_RDWR | libc::O_CLOEXEC) as u32,
        heap_flags: 0,
    };
    // SAFETY: `DMA_HEAP_IOCTL_ALLOC` writes `alloc.fd` for our open heap descriptor.
    if let Err(e) = unsafe { xh_core::ioctl::ioctl(heap.as_raw_fd(), DMA_HEAP_IOCTL_ALLOC, &mut alloc) } {
        dev.free_gpuobj(vbo_id);
        return Err(format!("DMA_HEAP_IOCTL_ALLOC: {}", xh_core::sys::error_text(&e)));
    }
    // SAFETY: new owned dma-buf fd from `DMA_HEAP_IOCTL_ALLOC`.
    let dmabuf = unsafe { OwnedFd::from_raw_fd(alloc.fd as i32) };
    // SAFETY: maps 1 MiB RWX from our dma-buf fd to test kernel/SELinux exec permission.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            1 << 20,
            libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
            libc::MAP_SHARED,
            dmabuf.as_raw_fd(),
            0,
        )
    };
    if map == libc::MAP_FAILED {
        let e = Errno::last();
        dev.free_gpuobj(vbo_id);
        return Err(format!("dma-heap mmap(RWX): {e}"));
    }
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: offset 4096 inside our 1 MiB RWX mapping; writes `ret` (`0xd65f_03c0`), cleans D$/I$, and calls it.
        unsafe {
            let code_ptr = map.cast::<u8>().add(4096).cast::<u32>();
            code_ptr.write_volatile(0xd65f_03c0);
            std::arch::asm!(
                "dc cvau, {p}",
                "dsb ish",
                "ic ivau, {p}",
                "dsb ish",
                "isb",
                p = in(reg) code_ptr,
                options(nostack)
            );
            let f: extern "C" fn() = std::mem::transmute(code_ptr);
            f();
        }
    }
    // SAFETY: unmaps the probe RWX mapping now that execution succeeded.
    unsafe { libc::munmap(map, 1 << 20) };

    let flag_tries = [KGSL_MEMFLAGS_IOCOHERENT | u64::from(KGSL_CACHEMODE_WRITEBACK), KGSL_MEMFLAGS_IOCOHERENT, 0];
    let mut child_id = 0u32;
    let mut last_err = Errno(libc::EINVAL);
    for flags in flag_tries {
        match dev.import_dmabuf(dmabuf.as_raw_fd(), flags) {
            Ok(id) => {
                child_id = id;
                break;
            }
            Err(e) => last_err = e,
        }
    }
    if child_id == 0 {
        dev.free_gpuobj(vbo_id);
        return Err(format!("USER_MEM_TYPE_DMABUF: {last_err}"));
    }
    let check = verify_swapped_bind_and_dual_alias(&dev, vbo_id, child_id);
    dev.free_gpuobj(child_id);
    dev.free_gpuobj(vbo_id);
    check
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kgsl_struct_sizes_and_ioctls() {
        assert_eq!(size_of::<KgslDeviceGetproperty>(), 24);
        assert_eq!(IOCTL_KGSL_DEVICE_GETPROPERTY, 0xc018_0902);
        assert_eq!(size_of::<KgslDevinfo>(), 40);
        assert_eq!(size_of::<KgslGpumemAllocId>(), 48);
        assert_eq!(IOCTL_KGSL_GPUMEM_ALLOC_ID, 0xc030_0934);
        assert_eq!(size_of::<KgslGpumemFreeId>(), 8);
        assert_eq!(IOCTL_KGSL_GPUMEM_FREE_ID, 0xc008_0935);
        assert_eq!(size_of::<KgslGpumemGetInfo>(), 72);
        assert_eq!(IOCTL_KGSL_GPUMEM_GET_INFO, 0xc048_0936);
        assert_eq!(size_of::<KgslGpumemSyncCache>(), 32);
        assert_eq!(IOCTL_KGSL_GPUMEM_SYNC_CACHE, 0x4020_0937);
        assert_eq!(size_of::<KgslGpuobjAlloc>(), 48);
        assert_eq!(IOCTL_KGSL_GPUOBJ_ALLOC, 0xc030_0945);
        assert_eq!(size_of::<KgslGpuobjFree>(), 32);
        assert_eq!(IOCTL_KGSL_GPUOBJ_FREE, 0x4020_0946);
        assert_eq!(size_of::<KgslGpuobjInfo>(), 48);
        assert_eq!(IOCTL_KGSL_GPUOBJ_INFO, 0xc030_0947);
        assert_eq!(size_of::<KgslGpuobjImport>(), 32);
        assert_eq!(IOCTL_KGSL_GPUOBJ_IMPORT, 0xc020_0948);
        assert_eq!(size_of::<KgslGpuobjImportDmabuf>(), 4);
        assert_eq!(size_of::<KgslGpuobjImportUseraddr>(), 8);
        assert_eq!(size_of::<KgslGpumemBindRange>(), 32);
        assert_eq!(size_of::<KgslGpumemBindRanges>(), 32);
        assert_eq!(IOCTL_KGSL_GPUMEM_BIND_RANGES, 0xc020_0956);
        assert_eq!(size_of::<KgslDrawctxtCreate>(), 8);
        assert_eq!(IOCTL_KGSL_DRAWCTXT_CREATE, 0xc008_0913);
        assert_eq!(size_of::<KgslDrawctxtDestroy>(), 4);
        assert_eq!(IOCTL_KGSL_DRAWCTXT_DESTROY, 0x4004_0914);
        assert_eq!(size_of::<KgslCommandObject>(), 32);
        assert_eq!(size_of::<KgslGpuCommand>(), 64);
        assert_eq!(IOCTL_KGSL_GPU_COMMAND, 0xc040_094a);
        assert_eq!(size_of::<KgslDeviceWaittimestampCtxtid>(), 12);
        assert_eq!(IOCTL_KGSL_DEVICE_WAITTIMESTAMP_CTXTID, 0x400c_0907);
        assert_eq!(IOCTL_KGSL_SETPROPERTY, 0x4018_0932);
        assert_eq!(size_of::<KgslDeviceConstraintPwrlevel>(), 4);
        assert_eq!(size_of::<KgslDeviceConstraint>(), 24);
        assert_eq!(KGSL_CONTEXT_PWR_CONSTRAINT, 0x0800);
        assert_eq!(KGSL_CONTEXT_PRIORITY_MASK, 0xf000);
        assert_eq!(KGSL_CONTEXT_PRIORITY_SHIFT, 12);
        assert_eq!(KGSL_PROP_L3_PWR_CONSTRAINT, 0x22);
        assert_eq!(KGSL_CONSTRAINT_L3_NONE, 2);
        assert_eq!(KGSL_CONSTRAINT_L3_PWRLEVEL, 3);
        assert_eq!(KGSL_CONSTRAINT_L3_MAX, 1);
        assert!(is_l3_unsupported_errno(libc::EINVAL));
        assert!(is_l3_unsupported_errno(libc::ENOTSUP));
        assert!(is_l3_unsupported_errno(libc::ENOSYS));
        assert!(is_l3_unsupported_errno(libc::EOPNOTSUPP));
        assert!(!is_l3_unsupported_errno(libc::EIO));
    }

    #[test]
    fn capset_layout_and_encode() {
        assert_eq!(CAPSET_SIZE, 160);
        assert_eq!(VIRTGPU_CAP_BOOL_FALSE, 0xffff_ffff);
        assert_eq!(SHMEM_HDR_SIZE, 16);

        assert_eq!(KGSL_MEMFLAGS_IOCOHERENT, 1u64 << 31);

        let info = ProbeInfo {
            chip_id: 0x0601_0000,
            raw_chip_id: 0x0601_0001,
            gpu_id: 610,
            gmem_size: 256 << 10,
            gmem_base: 0x0010_0000,
            highest_bank_bit: 14,
            uche_trap_base: 0x0001_ffff_ffff_f000,
            va_start: 0x7_0000_0000,
            va_size: 0x1_0000_0000,
            use_writeback: true,
            use_iocoherent: false,
        };
        let bytes = info.encode_capset(1);
        assert_eq!(bytes.len(), CAPSET_SIZE);
        assert_eq!(le::u32(&bytes, cap::WIRE_FORMAT_VERSION), 2);
        assert_eq!(le::u32(&bytes, cap::VERSION_MAJOR), 1);
        assert_eq!(le::u32(&bytes, cap::VERSION_MINOR), 12);
        assert_eq!(le::u32(&bytes, cap::VERSION_PATCHLEVEL), 0);
        assert_eq!(le::u32(&bytes, cap::CONTEXT_TYPE), VIRTGPU_DRM_CONTEXT_MSM);
        assert_eq!(le::u32(&bytes, cap::PAD), 0);
        assert_eq!(le::u32(&bytes, cap::HAS_CACHED_COHERENT), 1);
        assert_eq!(le::u32(&bytes, cap::PRIORITIES), 1);
        assert_eq!(le::u64(&bytes, cap::VA_START), 0x7_0000_0000);
        assert_eq!(le::u64(&bytes, cap::VA_SIZE), 0x1_0000_0000);
        assert_eq!(le::u32(&bytes, cap::GPU_ID), 610);
        assert_eq!(le::u32(&bytes, cap::GMEM_SIZE), 256 << 10);
        assert_eq!(le::u64(&bytes, cap::GMEM_BASE), 0x0010_0000);
        assert_eq!(le::u64(&bytes, cap::CHIP_ID), 0x0601_0000);
        assert_eq!(le::u32(&bytes, cap::MAX_FREQ), 0);
        assert_eq!(le::u32(&bytes, cap::HIGHEST_BANK_BIT), 14);
        assert_eq!(le::u64(&bytes, cap::UBWC_SWIZZLE), 0);
        assert_eq!(le::u64(&bytes, cap::MACROTILE_MODE), 0);
        assert_eq!(le::u32(&bytes, cap::HAS_RAYTRACING), VIRTGPU_CAP_BOOL_FALSE);
        assert_eq!(le::u32(&bytes, cap::HAS_PREEMPTION), VIRTGPU_CAP_BOOL_FALSE);
        assert_eq!(le::u64(&bytes, cap::UCHE_TRAP_BASE), 0x0001_ffff_ffff_f000);
        // Trailing padding beyond u.msm (bytes 112..160) must remain zeroed.
        assert!(bytes[112..].iter().all(|&b| b == 0));
    }

    #[test]
    fn canonical_chip_id_preserves_nonzero_mesa_revisions() {
        for exact in
            [0x0606_0201u64, 0x0703_0001, 0x0703_0002, 0x4305_0a01, 0x4305_0c01, 0x4403_0a20, 0x4407_0031, 0x4407_0041]
        {
            assert_eq!(canonical_chip_id(exact), exact, "must keep 0x{exact:08x}");
        }
        assert_eq!(canonical_chip_id(0x0601_0001), 0x0601_0000);
        assert_eq!(canonical_chip_id(0x4305_1401), 0x4305_1400);
        assert_eq!(canonical_chip_id(0x4405_0001), 0x4405_0000);
        assert_eq!(canonical_chip_id(0x4405_0a31), 0x4405_0a00);
    }
}
