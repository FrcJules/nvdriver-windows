//! Live RTX 5090 (`GB202` / R620) hardware execution engine:
//! - Per-process Blackwell `GMMU_FMT_VERSION_3` 6-level wrapper (`PD4 -> PD3 -> WDDM PD2`)
//!   with a private 512 MiB window at `0x0000_00ff_e000_0000` (`PD2[3] -> PD1[511] -> PD0[0..256]`).
//! - Live GSP-RM `FERMI_VASPACE_A` (`0x90f1`, externally owned) + `NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY` (`0x0080_1813`).
//! - Per-context live GSP-RM `KEPLER_CHANNEL_GROUP_A` (`0xa06c`) + `BLACKWELL_CHANNEL_GPFIFO_B` (`0xca6f`)
//!   + `BLACKWELL_COMPUTE_B` (`0xcec0`) / `BLACKWELL_B` (`0xce97`) / `BLACKWELL_DMA_COPY_B` (`0xcab5`).
//! - Hardware GPFIFO ring submission + 64-bit WFI semaphore release + BAR0 `0x00BB_0090` doorbell.
//!
//! Allocated exclusively in NonPagedPool to maintain `largest_stack <= 1024` and `simd_instructions == 0`.

pub mod indices;
pub mod primary;
mod private;
#[cfg(test)]
#[path = "../../tests/miniport/progress.rs"]
mod progress_tests;
mod release;

use crate::dma::{DmaAllocation, DEFAULT_DMA_MAX_PHYS};
use crate::gsp_session::{AllocReceipt, GspRuntimeSession};
use crate::klog;
use crate::nt::{
    ExAllocatePool2, ExFreePoolWithTag, KeDelayExecutionThread, KeQueryUnbiasedInterruptTime,
    NVWIN_POOL_TAG, POOL_FLAG_NON_PAGED,
};
use crate::pci::MappedBar0;
use core::mem::size_of;
use core::ptr;
use core::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use nv_win_abi::NvStatus;
use nv_win_core::channels::{GpEntry, HostFormat};
use nv_win_core::fifo::{NV_VIRTUAL_FUNCTION_DOORBELL_BAR0, USERD_GP_GET, USERD_GP_PUT};
use nv_win_core::gpu::MmioAccess;
use nv_win_core::mmu::{encode_dual_pde0_v3, encode_pde_v3, Aperture, K4, V3_PDE_INVALID};
use nv_win_core::scheduler::publication::{Cache, Source};
use nv_win_core::wddm_state::{
    descriptor_route, gp_completion_offset, gp_fits, gp_progress, gp_slot_retired, gp_sync_offset,
    gr_page_entry, gr_vram_page_entry, kernel_channel_flags, split_gp_prefix, user_channel_flags,
    GpRoute, GpSync, GrBacking, GrBufferSpec, GrObjects, GrPartners, GrPromotion, GrRole,
    CTRL_INTERNAL_GR_CTXSW_ZCULL_BIND, GP_CHANNELS, GP_LANES, GP_PRODUCER, GR_GLOBAL_COUNT,
};
use private::Span;

pub const MAX_HW_VASPACES: usize = 64;
const _: () = assert!(MAX_HW_VASPACES <= u64::BITS as usize);
pub const MAX_HW_CHANNELS: usize = 64;

/// Private 512 MiB KMD GPU VA window inside 40-bit GPFIFO segment (`PD2[3] -> PD1[511] -> PD0[0..256]`):
/// - `0x0000_00ff_e000_0000..0x0000_00ff_e400_0000` (64 MiB): GPU-global GR context buffers
/// - `0x0000_00ff_e400_0000..0x0000_00ff_f400_0000` (256 MiB): 64 x 4 MiB fixed per-channel `MAIN` + `PATCH`
/// - `0x0000_00ff_f400_0000..0x0000_00ff_f800_0000` (64 MiB): 512 pooled 128 KiB auxiliary channel ranges
/// - `0x0000_00ff_f800_0000..0x0000_00ff_f900_0000` (16 MiB): 64 x 256 KiB primary GP slots
/// - `0x0000_00ff_f900_0000..0x0000_00ff_f901_0000` (64 KiB): dedicated per-VASpace UMD provider scratch (`+0xD90`)
/// - `0x0000_00ff_f920_0000..0x0000_00ff_ff80_0000` (102 MiB): per-channel GR ZCull context-switch images
/// - `0x0000_00ff_ff80_0000..0x0000_0100_0000_0000` (8 MiB): 64 x 128 KiB private fence and semaphore slots
pub const KMD_VA_BASE: u64 = 0x0000_00ff_ff80_0000;
const KMD_WINDOW_END: u64 = 0x0000_0100_0000_0000;
pub const KMD_GR_VA_BASE: u64 = 0x0000_00ff_e000_0000;
const KMD_CH_GR_VA_BASE: u64 = 0x0000_00ff_e400_0000;
const KMD_CH_GR_STRIDE: u64 = 0x0040_0000; // 4 MiB per channel (>= 0x377000 + 0x9000)
const KMD_SIB_VA_BASE: u64 = 0x0000_00ff_f400_0000;
const KMD_SIB_SLOT_STRIDE: u64 = 0x0002_0000;
const KMD_PRIM_GP_VA_BASE: u64 = 0x0000_00ff_f800_0000;
pub const KMD_UMD_PROVIDER_VA_BASE: u64 = 0x0000_00ff_f900_0000;
const KMD_UMD_PROVIDER_BYTES: usize = 0x1_0000;
/// Per-channel ZCull context-switch images. The stride follows the image
/// size reported by the firmware (`zcull_slot`). These are context pages
/// like `MAIN` and `PATCH`, so `Span` gives them the context encoding.
const KMD_ZCULL_VA_BASE: u64 = 0x0000_00ff_f920_0000;
const KMD_ZCULL_VA_END: u64 = KMD_VA_BASE;
/// GR global buffers in local video memory (IDs 3..7).
const KMD_GR_FB_BASE: u64 = 0x0000_0007_8000_0000;
const KMD_GR_FB_END: u64 = 0x0000_0007_8400_0000;
/// Local video memory behind the ZCull images, directly above the GR
/// global reserve and outside the 30 GiB VidMm local segment. 621.47
/// builds the image's allocation record with segment selectors 1/1/1
/// (141923f39 record `+24h`, copied to private `+72h/+76h/+7Ah` at
/// 419249b5), which is the local segment. The window is used only while
/// it lies below the framebuffer length the firmware reports.
const KMD_ZCULL_FB_BASE: u64 = 0x0000_0007_8400_0000;
const KMD_ZCULL_FB_END: u64 = 0x0000_0007_8c00_0000;
const _: () = assert!(
    KMD_ZCULL_FB_BASE >= KMD_GR_FB_END
        && KMD_ZCULL_FB_BASE >= nv_win_core::segments::local_bytes(u64::MAX)
);
const _: () = assert!(
    KMD_ZCULL_VA_BASE >= KMD_UMD_PROVIDER_VA_BASE + KMD_UMD_PROVIDER_BYTES as u64
        && KMD_ZCULL_VA_BASE & 0x1f_ffff == 0
        && KMD_ZCULL_VA_END > KMD_ZCULL_VA_BASE
);
/// Local video memory behind the per-context `MAIN` images, directly above
/// the ZCull window: one slot of the per-channel address stride for each
/// channel index. 621.47 141923bb0 builds the `MAIN` record as it builds
/// the ZCull record, with segment selectors 1/1/1 (record `+24h = 1`), so
/// stock keeps this image in the local video-memory segment. The window is
/// used only while it lies below the framebuffer length the firmware
/// reports and inside BAR1.
const KMD_MAIN_FB_BASE: u64 = 0x0000_0007_8c00_0000;
const KMD_MAIN_FB_END: u64 = KMD_MAIN_FB_BASE + MAX_HW_CHANNELS as u64 * KMD_CH_GR_STRIDE;
const _: () = assert!(
    KMD_MAIN_FB_BASE >= KMD_ZCULL_FB_END
        && KMD_MAIN_FB_BASE & (KMD_CH_GR_STRIDE - 1) == 0
        && KMD_MAIN_FB_END == 0x0000_0007_9c00_0000
);
// These helpers take a checked channel index. Use the allocation
// geometry again when publishing the channel's tracking address.
fn primary_gp_base(slot: usize) -> u64 {
    KMD_PRIM_GP_VA_BASE + (slot * GPFIFO_RING_BYTES) as u64
}
fn private_pb_base(slot: usize) -> u64 {
    KMD_VA_BASE + (slot as u64) * 0x2_0000
}

const GR0_SIBLING_COUNT: usize = GP_PRODUCER + 1;
const AUX_VA_COUNT: usize =
    ((KMD_PRIM_GP_VA_BASE - KMD_SIB_VA_BASE) / KMD_SIB_SLOT_STRIDE) as usize;
const _: () = assert!(AUX_VA_COUNT == 512 && KMD_SIB_SLOT_STRIDE >= 0x19000);
const SIB_GPFIFO_RING_BYTES: usize = 0x8000; // 32 KiB = 4,096 GPFIFO entries per sibling
const SIB_GPFIFO_ENTRIES: u32 = (SIB_GPFIFO_RING_BYTES / 8) as u32;
const fn sibling_capacity(index: usize) -> u32 {
    if index == GP_PRODUCER {
        0x400
    } else {
        SIB_GPFIFO_ENTRIES
    }
}
const KMD_GR_PD0_START: usize = 0;
const KMD_GR_PT_SLOTS: usize = 256;
pub(crate) const KMD_PD2_INDEX: usize = (KMD_GR_VA_BASE >> 38) as usize;
const KMD_PD1_INDEX: usize = 511;

/// `NV_LITTER_NUM_SUBCTX` on Blackwell `GB202`: 64 x 4 KiB per-VEID subcontext headers appended to `MAIN`.
const GB202_SUBCTX_HEADER_BYTES: usize = 64 * 0x1000;

/// Per-channel GPFIFO ring size: `256 KiB` (`32,768` x `8 B` entries = `64` x `4 KiB` pages).
const GPFIFO_RING_BYTES: usize = 0x4_0000;
pub(crate) const GPFIFO_ENTRIES: u32 = (GPFIFO_RING_BYTES / 8) as u32;
const GPFIFO_MASK: u32 = GPFIFO_ENTRIES - 1;

/// RM class IDs verified against `NVIDIA/open-gpu-kernel-modules` `621.73.03` for `GB202` (RTX 5090).
const CLASS_FERMI_VASPACE_A: u32 = 0x90f1;
const CLASS_KEPLER_CHANNEL_GROUP_A: u32 = 0xa06c;
const CLASS_BLACKWELL_CHANNEL_GPFIFO_B: u32 = 0xca6f;
const CLASS_BLACKWELL_COMPUTE_B: u32 = 0xcec0;
const CLASS_BLACKWELL_B: u32 = 0xce97;
const CLASS_BLACKWELL_DMA_COPY_B: u32 = 0xcab5;
const CLASS_BLACKWELL_INLINE_TO_MEMORY: u32 = 0xcd40;
const CLASS_FERMI_TWOD_A: u32 = 0x902d;

/// RM control commands verified against `621.73.03` / `620.85.02`.
const CTRL_DMA_SET_PAGE_DIRECTORY: u32 = 0x0080_1813;
const CTRL_STATIC_KGR_GET_CTX_BUFS: u32 = 0x2080_0a32;
const CTRL_GPU_PROMOTE_CTX: u32 = 0x2080_012b;
const CTRL_GPU_EVICT_CTX: u32 = 0x2080_012c;
const CTRL_CHAN_STOP_CHANNEL: u32 = 0xa06f_0112;
const CTRL_CHAN_GET_WORK_SUBMIT_TOKEN: u32 = 0xc36f_0108;

/// Blackwell `GB202` PF VREG MMU TLB invalidate & L2 sysmem invalidate BAR0 offsets (`gb100/dev_vm.h`).
const BAR0_UFLUSH_FB_FLUSH: u32 = 0x0007_0000;
const BAR0_MMU_INVALIDATE: u32 = 0x00b8_30b0;
const BAR0_L2_SYSMEM_INVALIDATE: u32 = 0x00b8_0f10;
const BAR0_L2_SYSMEM_INVALIDATE_COMPLETED: u32 = 0x00b8_0f14;

/// Delegated GB202 flush sequence. The poll bounds limit CPU work.
/// Returning from this function does not certify hardware retirement.
/// Set whenever any CPU-virtual page table, private KMD mapping, or VASpace
/// root changes; cleared when `flush_tlb_gb202` performs a full `ALL_PDB | ALL_VA`
/// MMU TLB invalidation.
static PT_DIRTY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(true);

#[inline]
pub fn mark_pt_dirty() {
    PT_DIRTY.store(true, Ordering::Release);
}

/// Invalidates SysMem lines in the GB202 L2 cache without nuking the MMU TLB
/// when no page tables have changed since the last full `flush_tlb_gb202`.
#[inline(never)]
pub fn flush_l2_sysmem_gb202(bar0: &mut impl MmioAccess) {
    fence(Ordering::SeqCst);
    let wait = nv_win_core::mmu::progress::Progress::new(bar0.read32(BAR0_L2_SYSMEM_INVALIDATE));
    for _ in 0..50_000 {
        if !wait.pending(bar0.read32(BAR0_L2_SYSMEM_INVALIDATE_COMPLETED)) {
            break;
        }
        core::hint::spin_loop();
    }
    fence(Ordering::SeqCst);
}

/// Flushes full MMU TLB + L2 SysMem when page tables changed (`PT_DIRTY`),
/// otherwise only invalidates L2 SysMem lines for CPU-written SysMem pushbuffers.
#[inline(never)]
pub fn flush_for_submit_gb202(bar0: &mut impl MmioAccess) {
    if PT_DIRTY.swap(false, Ordering::AcqRel) {
        flush_tlb_gb202(bar0);
    } else {
        flush_l2_sysmem_gb202(bar0);
    }
}

#[inline(never)]
pub fn flush_tlb_gb202(bar0: &mut impl MmioAccess) {
    PT_DIRTY.store(false, Ordering::Release);
    fence(Ordering::SeqCst);
    // Drain posted BAR1 PCIe writes into FB/L2 (NV_UFLUSH_FB_FLUSH = 0x0007_0000).
    bar0.write32(BAR0_UFLUSH_FB_FLUSH, 1);
    let mut fb_spins = 0u32;
    while (bar0.read32(BAR0_UFLUSH_FB_FLUSH) & 0x3) != 0 && fb_spins < 50_000 {
        core::hint::spin_loop();
        fb_spins += 1;
    }
    let mut attempt = 0u32;
    while attempt < 2 {
        let mut spins = 0u32;
        while (bar0.read32(BAR0_MMU_INVALIDATE) & 0x8000_0000) != 0 && spins < 100_000 {
            core::hint::spin_loop();
            spins += 1;
        }
        // TRIGGER(31) | ACK_GLOBALLY(7) | SYS_MEMBAR(6) | ALL_PDB(1) | ALL_VA(0) = 0x8000_00c3
        bar0.write32(BAR0_MMU_INVALIDATE, 0x8000_00c3);
        let mut status = bar0.read32(BAR0_MMU_INVALIDATE);
        spins = 0;
        while (status & 0x8000_0000) != 0 && spins < 100_000 {
            core::hint::spin_loop();
            status = bar0.read32(BAR0_MMU_INVALIDATE);
            spins += 1;
        }
        // Retry once if HW reported SKIPPED (bit 30).
        if (status & 0x4000_0000) == 0 {
            break;
        }
        attempt += 1;
    }
    // This path still has a local spin bound. It has no RM deadline
    // or device-state provider. Share only the verified read predicate.
    let wait = nv_win_core::mmu::progress::Progress::new(bar0.read32(BAR0_L2_SYSMEM_INVALIDATE));
    for _ in 0..50_000 {
        if !wait.pending(bar0.read32(BAR0_L2_SYSMEM_INVALIDATE_COMPLETED)) {
            break;
        }
        core::hint::spin_loop();
    }
    fence(Ordering::SeqCst);
}

/// Engine types (`NV2080_ENGINE_TYPE_*`, `621.73.03`).
const ENGINE_GR0: u32 = 1;

/// `NV_ADDRESS_SPACE` / `NV_MEMORY_*` (`621.73.03`).
const ADDR_SYSMEM: u32 = 1;
const NV_MEMORY_CACHED: u32 = 0;

/// Per-WDDM-process hardware VASpace wrapping WDDM's 47-bit `PD2` under `PD4[0] -> PD3[0]`.
pub struct HwVaSpace {
    paging: primary::Source,
    paging_backing: primary::Backing,
    paging_aliases_mapped: bool,
    pub in_use: bool,
    pub root_pd2_pa: u64,
    pub root_ap: Aperture,
    pub gsp_vaspace_handle: u32,
    rm_client: u32,
    rm_device: u32,
    uncertain_owner: bool,
    pub pd_bound: bool,
    pub pd4_dma: Option<DmaAllocation>,
    pub pd3_dma: Option<DmaAllocation>,
    pub kmd_pd1_dma: Option<DmaAllocation>,
    pub kmd_pd0_dma: Option<DmaAllocation>,
    pub kmd_pt_dma: Option<DmaAllocation>,
    /// Dedicated 64 KiB UMD provider scratch backing mapped at `KMD_UMD_PROVIDER_VA_BASE`.
    pub umd_provider_dma: Option<DmaAllocation>,
    // Fixed private aliases remain reserved for the directory lifetime.
    private: [Option<private::Reservation>; MAX_HW_CHANNELS],
    auxiliary: [u64; AUX_VA_COUNT / 64],
    /// Lazy 4 KiB leaf tables covering the private 512 MiB window.
    pub kmd_gr_pts: [Option<DmaAllocation>; KMD_GR_PT_SLOTS],
    /// Mapped GPU VAs for the 8 GPU-global GR context buffers inside this VASpace.
    pub global_gr_vas: [u64; GR_GLOBAL_COUNT],
    /// Next free 64 KiB-aligned GPU VA inside `KMD_GR_VA_BASE..KMD_VA_BASE`.
    pub next_gr_va: u64,
}

impl HwVaSpace {
    // An RM allocation can outlive its Windows root. Retain the original
    // owner for FREE, but never use a detached or unbound slot for work.
    fn attached(&self) -> bool {
        self.owned_by(self.rm_client, self.rm_device)
            && self.pd_bound
            && self.root_pd2_pa != 0
            && self.root_pd2_pa & 4095 == 0
            && self.root_ap == Aperture::SystemCoherent
    }
}

/// GPU-wide global GR context buffer descriptors & DMA allocations (`GB202` `bClientRmAllocatedCtxBuffer`).
pub struct GrGlobalCtx {
    pub queried: bool,
    pub initialized: u16,
    pub main_size: usize,
    pub patch_size: usize,
    /// The firmware refused a `MAIN` image described as video memory.
    /// Later channels keep `MAIN` in system pages.
    pub main_fb_refused: bool,
    /// Per-context ZCull context-switch image. Size zero means the
    /// firmware reports none and no channel binds one.
    pub zcull: GrBufferSpec,
    pub specs: [GrBufferSpec; GR_GLOBAL_COUNT],
    pub bufs: [Option<DmaAllocation>; GR_GLOBAL_COUNT],
    pub vram_pa: [u64; GR_GLOBAL_COUNT],
}

impl GrGlobalCtx {
    fn backing(&self, index: usize) -> Option<(u64, u64)> {
        let spec = self.specs[index];
        if self.vram_pa[index] != 0 {
            return Some((self.vram_pa[index], spec.size as u64));
        }
        let d = self.bufs[index].as_ref()?;
        Some((
            spec.aligned_base(d.phys_addr(), d.size())?,
            spec.size as u64,
        ))
    }

    fn is_vram(&self, index: usize) -> bool {
        self.vram_pa[index] != 0
    }

    fn ready(&self) -> bool {
        self.main_size > 0
            && self
                .specs
                .iter()
                .enumerate()
                .all(|(i, s)| s.size == 0 || self.backing(i).is_some())
    }
}

/// Atomic 32-bit fence slot with an explicit validity bit (bit 32).
/// Neither `0` nor any other 32-bit fence ID is reserved for the idle or
/// unobserved state. When `FENCE_VALID == 0`, the low 32 bits may hold a
/// seeded baseline (`first_fence - 1`) for wrap-safe modular deltas before
/// the first GPU observation arrives.
pub const FENCE_VALID: u64 = 1 << 32;

#[repr(transparent)]
pub struct FenceSlot(AtomicU64);

impl FenceSlot {
    #[inline]
    pub fn clear(&self) {
        self.0.store(0, Ordering::Release);
    }

    #[inline]
    pub fn store(&self, fence: u32, order: Ordering) {
        self.0.store(FENCE_VALID | u64::from(fence), order);
    }

    #[inline]
    pub fn seed_unobserved(&self, baseline: u32) {
        self.0.store(u64::from(baseline), Ordering::Release);
    }

    #[inline]
    pub fn load(&self, order: Ordering) -> Option<u32> {
        let raw = self.0.load(order);
        (raw & FENCE_VALID != 0).then_some(raw as u32)
    }

    #[inline]
    pub fn load_raw(&self, order: Ordering) -> u64 {
        self.0.load(order)
    }

    #[inline]
    pub fn store_raw(&self, raw: u64, order: Ordering) {
        self.0.store(raw, order);
    }

    #[inline]
    pub fn compare_exchange_raw(
        &self,
        current: u64,
        new: u64,
        success: Ordering,
        failure: Ordering,
    ) -> Result<u64, u64> {
        self.0.compare_exchange(current, new, success, failure)
    }

    #[inline]
    pub fn clear_if(&self, fence: u32) {
        let _ = self.0.compare_exchange(
            FENCE_VALID | u64::from(fence),
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

/// Sibling hardware channel (`subctx 1..7`) inside a `GR0` TSG for concurrent multi-PB execution.
pub struct SiblingChannel {
    pub ready: bool,
    pub chan_handle: u32,
    pub compute_handle: u32,
    pub gr3d_handle: u32,
    pub twod_handle: u32,
    pub i2m_handle: u32,
    pub i2m_class: u32,
    pub grce_handle: u32,
    pub work_submit_token: u32,
    pub gp_put: u32,
    pub gpfifo_va: u64,
    pub fence_pb_va: u64,
    pub sem_va: u64,
    pub submitted_fence: FenceSlot,
    pub sem_cpu_va: AtomicU64,
    pub instance_dma: Option<DmaAllocation>,
    pub userd_dma: Option<DmaAllocation>,
    pub mthdbuf_dma: Option<DmaAllocation>,
    pub gpfifo_dma: Option<DmaAllocation>,
    pub fence_pb_dma: Option<DmaAllocation>,
    pub sem_dma: Option<DmaAllocation>,
}

impl SiblingChannel {
    /// Arm a sibling target fence before ringing its doorbell. When the
    /// sibling has no pending target, seed its semaphore to `fence_id - 1`
    /// so a stale zero can never falsely satisfy a wrapped or high-half fence.
    pub fn arm_fence(&self, fence_id: u32) {
        if self.submitted_fence.load(Ordering::Acquire).is_none() {
            let va = self.sem_cpu_va.load(Ordering::Acquire);
            if va != 0 {
                unsafe { ptr::write_volatile(va as *mut u64, u64::from(fence_id.wrapping_sub(1))) };
                fence(Ordering::SeqCst);
            }
        }
        self.submitted_fence.store(fence_id, Ordering::Release);
    }
}

/// Per-WDDM-context live GSP-RM Blackwell hardware channel.
pub struct HwChannel {
    primary: primary::Queue,
    owner: release::Owner,
    software_handle: u32,
    pub in_use: bool,
    pub ready: bool,
    pub context_handle: u32,
    pub node_ordinal: u32,
    pub vaspace_idx: usize,
    pub tsg_handle: u32,
    rm_client: u32,
    pub chan_handle: u32,
    pub compute_handle: u32,
    pub gr3d_handle: u32,
    pub i2m_handle: u32,
    pub twod_handle: u32,
    pub copy_handle: u32,
    pub work_submit_token: u32,
    /// CA6F reply +8C. This value is separate from the host Device
    /// channel list and must never be used as a completion signal.
    pub class_output: u32,
    pub gp_put: u32,
    pub gpfifo_va: u64,
    pub fence_pb_va: u64,
    pub sem_va: u64,
    pub main_ctx_va: u64,
    pub patch_ctx_va: u64,
    /// Mapped ZCull image. Zero while no image is mapped.
    pub zcull_ctx_va: u64,
    /// The firmware accepted the separate-buffer bind for `zcull_ctx_va`.
    pub zcull_bound: bool,
    pub pb0_ring_base: u64,
    pub last_gp_count: AtomicU32,
    pub last_gp0: AtomicU64,
    pub last_gp1: AtomicU64,
    pub last_gp2: AtomicU64,
    pub stall_fence: AtomicU32,
    pub stall_gp_count: AtomicU32,
    pub stall_gp0: AtomicU64,
    pub stall_gp1: AtomicU64,
    pub submitted_fence: FenceSlot,
    pub notified_fence: FenceSlot,
    pub pending_sib_mask: AtomicU32,
    pub engine_ordinal: AtomicU32,
    pub sem_cpu_va: AtomicU64,
    pub pending_since_us: AtomicU64,
    pub hung_logged: AtomicU32,
    pub instance_dma: Option<DmaAllocation>,
    pub userd_dma: Option<DmaAllocation>,
    pub mthdbuf_dma: Option<DmaAllocation>,
    pub err_notif_dma: Option<DmaAllocation>,
    pub gpfifo_dma: Option<DmaAllocation>,
    pub fence_pb_dma: Option<DmaAllocation>,
    pub sem_dma: Option<DmaAllocation>,
    pub main_ctx_dma: Option<DmaAllocation>,
    pub patch_ctx_dma: Option<DmaAllocation>,
    pub num_siblings: u8,
    pub siblings: [SiblingChannel; GR0_SIBLING_COUNT],
}

/// Adapter-wide NonPagedPool manager for live Blackwell VASpaces and hardware channels.
pub struct HwExecManager {
    pub indices: indices::Indices,
    pub(crate) physical: crate::dma::physical::Callbacks,
    paging_provider: primary::Provider,
    gr_partners: GrPartners,
    pub next_rm_handle: u32,
    last_producer: [Cache; GP_LANES],
    pub gr_global: GrGlobalCtx,
    pub vaspaces: [HwVaSpace; MAX_HW_VASPACES],
    pub channels: [HwChannel; MAX_HW_CHANNELS],
    /// Off-stack scratch buffer for GSP-RM alloc/control payloads (`0x700` B >= `0x680` KGR_GET_CTX_BUFS).
    pub rpc_buf: [u8; 0x700],
    last_copy_failure: u64,
    /// CPU physical base and length of BAR1, which GSP-RM maps 1:1 onto
    /// video memory. Zero until `DxgkDdiStartDevice` has read the
    /// resources.
    pub fb_cpu: (u64, u64),
    /// Bitmask of channels (0..64) with a live `sem_cpu_va` so `scan_channel_fences`
    /// only touches active channel cache lines instead of streaming all 64 slots.
    pub active_channel_mask: AtomicU64,
}

#[inline(never)]
fn fill_invalid_pdes_4k(dma: &mut DmaAllocation, dual: bool) {
    let ptr = dma.as_mut_ptr().cast::<u64>();
    let count = dma.size() / 8;
    let mut i = 0usize;
    while i < count {
        unsafe { ptr::write_volatile(ptr.add(i), V3_PDE_INVALID) };
        i += 1;
    }
    let _ = dual;
}

/// Outcome of checking an ordinary channel group before staging/issuing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Readiness {
    Ready,
    /// Transient ring-space, in-flight slot, or channel-setup backpressure.
    Busy,
    /// Permanent per-submission defect that cannot clear by retrying.
    Rejected,
}

/// GB202 has no legacy USERD GET. Queue slot two is a GPU-written
/// progress marker (621.01 0x140e30097, 0x140e59525, 0x140e38b91).
/// In addition to ring space, require retirement of the command storage.
#[inline(never)]
unsafe fn ring_readiness(
    pb: &Option<DmaAllocation>,
    base: u64,
    sem: &Option<DmaAllocation>,
    id: u32,
    cap: u32,
    put: u32,
    required: u32,
) -> Readiness {
    if required >= cap {
        return Readiness::Rejected;
    }
    let (Some(pb), Some(sem)) = (pb, sem) else {
        return Readiness::Busy;
    };
    let off = gp_completion_offset(id);
    if base == 0
        || pb.size() < off + 96
        || sem.size() < 4
        || GpEntry::encode(
            HostFormat::Hopper { segment_base: 0 },
            base + off as u64,
            56,
            false,
        )
        .is_err()
        || GpEntry::encode(
            HostFormat::Hopper { segment_base: 0 },
            base + gp_sync_offset(id) as u64,
            24,
            false,
        )
        .is_err()
    {
        return Readiness::Busy;
    }
    let get = unsafe { ptr::read_volatile(pb.as_ptr().add(0x40).cast::<u32>()) };
    let assigned = unsafe { ptr::read_volatile(pb.as_ptr().add(off + 36).cast::<u32>()) };
    let completed = unsafe { ptr::read_volatile(sem.as_ptr().cast::<u32>()) };
    let ok = gp_fits(cap, put, get, required) && gp_slot_retired(assigned, completed);
    if !ok {
        static LAST: AtomicU32 = AtomicU32::new(0);
        if LAST.swap(id, Ordering::Relaxed) != id {
            klog::record(
                b"GpSpace",
                u64::from(required),
                u64::from(cap),
                u64::from(put),
                u64::from(get),
            );
            klog::record(
                b"GpBusy",
                u64::from(id),
                u64::from(assigned),
                u64::from(completed),
                base,
            );
        }
        return Readiness::Busy;
    }
    Readiness::Ready
}

#[inline(never)]
unsafe fn progress_before_completion(
    pb: &mut DmaAllocation,
    offset: usize,
    base: u64,
    put: u32,
) -> *mut u32 {
    let dst = unsafe { pb.as_mut_ptr().add(offset).cast::<u32>() };
    for (i, v) in gp_progress(base, put).into_iter().enumerate() {
        unsafe { ptr::write_volatile(dst.add(i), v) };
    }
    unsafe { dst.add(6) }
}

#[inline(never)]
fn write_mem_desc(buf: &mut [u8], off: usize, base: u64, size: u64) {
    buf[off..off + 8].copy_from_slice(&base.to_le_bytes());
    buf[off + 8..off + 16].copy_from_slice(&size.to_le_bytes());
    buf[off + 16..off + 20].copy_from_slice(&ADDR_SYSMEM.to_le_bytes());
    buf[off + 20..off + 24].copy_from_slice(&NV_MEMORY_CACHED.to_le_bytes());
}

#[inline(never)]
fn zero_slice(buf: &mut [u8]) {
    let mut i = 0usize;
    while i < buf.len() {
        buf[i] = 0;
        i += 1;
    }
}

#[inline]
fn now_us() -> u64 {
    unsafe { KeQueryUnbiasedInterruptTime() / 10 }
}

#[inline(never)]
fn sleep_100us() {
    if crate::sync::SpinLock::at_or_above_dpc() {
        let dl = now_us().saturating_add(50);
        while now_us() < dl {
            core::hint::spin_loop();
        }
        return;
    }
    let ticks: i64 = -1_000; // 100 us
    unsafe {
        let _ = KeDelayExecutionThread(0, 0, &ticks);
    }
}

impl HwChannel {
    /// Seed the channel semaphore and unobserved baseline when transitioning
    /// from idle (first submission or after a >= 2^31 fence jump) so a stale
    /// zero in `sem_dma` can never falsely satisfy a wrapped or high-half fence.
    pub fn prepare_fence(&self, fence_id: u32) {
        let sub = self.submitted_fence.load(Ordering::Acquire);
        let not = self.notified_fence.load(Ordering::Acquire);
        let needs_seed = match (sub, not) {
            (None, None) => true,
            (Some(s), Some(n)) if s == n => fence_id.wrapping_sub(n) >= 0x8000_0000,
            _ => false,
        };
        if needs_seed {
            let baseline = fence_id.wrapping_sub(1);
            let va = self.sem_cpu_va.load(Ordering::Acquire);
            if va != 0 {
                unsafe { ptr::write_volatile(va as *mut u64, u64::from(baseline)) };
                fence(Ordering::SeqCst);
            }
            self.notified_fence.seed_unobserved(baseline);
        }
    }
    fn producer(&self, indexed: bool) -> Source {
        Source {
            has_clients: self.rm_client != 0,
            client: self.rm_client,
            channel: if indexed {
                self.siblings[GP_PRODUCER].chan_handle
            } else {
                self.chan_handle
            },
        }
    }
}

impl HwExecManager {
    /// Called once under the channel lifetime guard and submission lock.
    /// Only the historical IDs survive. The owner is never dereferenced.
    pub(crate) fn publish_channel(
        &mut self,
        lane: usize,
        index: usize,
        indexed: bool,
        owner: usize,
        context: u32,
    ) {
        let source = self.channels[index].producer(indexed);
        self.last_producer[lane].publish(owner, context, source, |_| {
            klog::record(
                b"PubClient",
                lane as u64,
                u64::from(context),
                u64::from(source.channel),
                0,
            );
        });
    }

    #[cfg(test)]
    pub(crate) fn cached_pair(&self, lane: usize) -> Cache {
        self.last_producer[lane]
    }

    /// Allocates and zero-initializes `HwExecManager` in NonPagedPool.
    #[inline(never)]
    pub unsafe fn alloc_uninit() -> *mut Self {
        let raw =
            unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, size_of::<Self>(), NVWIN_POOL_TAG) };
        if raw.is_null() {
            return ptr::null_mut();
        }
        let p = raw.cast::<Self>();
        unsafe {
            ptr::write_bytes(p, 0, 1);
            (*p).next_rm_handle = 0x7700_0001;
            (*p).indices.initialize();
        }
        p
    }

    #[inline]
    fn alloc_rm_handle(&mut self) -> u32 {
        let h = self.next_rm_handle;
        self.next_rm_handle = self.next_rm_handle.wrapping_add(1);
        if self.next_rm_handle < 0x7700_0001 {
            self.next_rm_handle = 0x7700_0001;
        }
        h
    }

    /// Finds or allocates a `HwVaSpace` keyed by WDDM's root `PD2` physical address.
    #[inline(never)]
    unsafe fn get_or_create_vaspace(&mut self, root_pd2_pa: u64) -> Option<usize> {
        if root_pd2_pa == 0 || root_pd2_pa & 0xfff != 0 {
            return None;
        }
        for i in 0..MAX_HW_VASPACES {
            if self.vaspaces[i].in_use && self.vaspaces[i].root_pd2_pa == root_pd2_pa {
                return Some(i);
            }
        }
        let mut slot = None;
        for i in 0..MAX_HW_VASPACES {
            if !self.vaspaces[i].in_use
                && matches!(self.vaspaces[i].paging_backing, primary::Backing::Empty)
            {
                slot = Some(i);
                break;
            }
        }
        let idx = slot?;
        let mut pd4 = unsafe { DmaAllocation::alloc_coherent(0x1000, DEFAULT_DMA_MAX_PHYS)? };
        let mut pd3 = unsafe { DmaAllocation::alloc_coherent(0x1000, DEFAULT_DMA_MAX_PHYS)? };
        let mut kmd_pd1 = unsafe { DmaAllocation::alloc_coherent(0x1000, DEFAULT_DMA_MAX_PHYS)? };
        let mut kmd_pd0 = unsafe { DmaAllocation::alloc_coherent(0x1000, DEFAULT_DMA_MAX_PHYS)? };
        let kmd_pt = unsafe { DmaAllocation::alloc_coherent(0x1000, DEFAULT_DMA_MAX_PHYS)? };
        let umd_provider =
            unsafe { DmaAllocation::alloc_coherent(KMD_UMD_PROVIDER_BYTES, DEFAULT_DMA_MAX_PHYS)? };
        let umd_span = Span::dma(KMD_UMD_PROVIDER_VA_BASE, &umd_provider)?;

        fill_invalid_pdes_4k(&mut pd4, false);
        fill_invalid_pdes_4k(&mut pd3, false);
        fill_invalid_pdes_4k(&mut kmd_pd1, false);
        fill_invalid_pdes_4k(&mut kmd_pd0, true);

        let pde4 = encode_pde_v3(pd3.phys_addr(), Aperture::SystemCoherent, true).ok()?;
        let pde1 = encode_pde_v3(kmd_pd0.phys_addr(), Aperture::SystemCoherent, true).ok()?;
        unsafe {
            ptr::write_volatile(pd4.as_mut_ptr().cast::<u64>(), pde4);
            ptr::write_volatile(kmd_pd1.as_mut_ptr().cast::<u64>().add(KMD_PD1_INDEX), pde1);
        }
        // PD0[0..256] page tables are lazily wired by the mapping helpers.
        fence(Ordering::SeqCst);

        let va = &mut self.vaspaces[idx];
        va.root_pd2_pa = root_pd2_pa;
        va.root_ap = Aperture::SystemCoherent;
        va.record_directory(0, 0, 0);
        va.pd_bound = false;
        va.pd4_dma = Some(pd4);
        va.pd3_dma = Some(pd3);
        va.kmd_pd1_dma = Some(kmd_pd1);
        va.kmd_pd0_dma = Some(kmd_pd0);
        va.kmd_pt_dma = Some(kmd_pt);
        va.umd_provider_dma = Some(umd_provider);
        va.next_gr_va = KMD_GR_VA_BASE;
        if unsafe { va.map_private(&[umd_span]) }.is_none() {
            va.pd4_dma.take();
            va.pd3_dma.take();
            va.kmd_pd1_dma.take();
            va.kmd_pd0_dma.take();
            va.kmd_pt_dma.take();
            va.umd_provider_dma.take();
            for pt in &mut va.kmd_gr_pts {
                pt.take();
            }
            va.root_pd2_pa = 0;
            return None;
        }
        va.in_use = true;
        Some(idx)
    }

    /// The live allocator has a single owner (SetRoot under gsp_lock).
    /// The paging callback receives only this encoded value, never DMA.
    pub fn private_pde(&self, idx: usize) -> Option<u64> {
        let va = self.vaspaces.get(idx)?;
        if !va.attached() {
            return None;
        }
        encode_pde_v3(
            va.kmd_pd1_dma.as_ref()?.phys_addr(),
            Aperture::SystemCoherent,
            true,
        )
        .ok()
    }

    /// Validate the entire ADL before exposing any mapping. A primary
    /// slot is 256 KiB aligned within one 2 MiB leaf table. The
    /// registered physical owner determines the queue leaf attributes.
    #[inline(never)]
    unsafe fn map_paging_queue(
        &mut self,
        va_idx: usize,
        channel: usize,
        start: u64,
        size: usize,
    ) -> Option<()> {
        if channel >= MAX_HW_CHANNELS
            || start != primary_gp_base(channel)
            || size == 0
            || !size.is_multiple_of(4096)
            || size > GPFIFO_RING_BYTES
            || start.checked_add(size as u64)? > KMD_WINDOW_END
        {
            return None;
        }
        let va = self.vaspaces.get_mut(va_idx)?;
        let primary::Backing::Owned {
            slot,
            dma,
            page_kind,
        } = &mut va.paging_backing
        else {
            return None;
        };
        if slot.is_some() || dma.size() != size {
            return None;
        }
        let pd_index = ((start >> 21) & 0xff) as usize;
        let table = va
            .kmd_gr_pts
            .get_mut(pd_index.checked_sub(KMD_GR_PD0_START)?)?;
        let first = ((start >> 12) & 0x1ff) as usize;
        let count = size / 4096;
        if first + count > 512 {
            return None;
        }
        let mut entries = [0u64; GPFIFO_RING_BYTES / 4096];
        for (p, entry) in entries[..count].iter_mut().enumerate() {
            *entry = page_kind.page_entry(dma.page(p)?)?;
        }
        let pd0 = va.kmd_pd0_dma.as_mut()?;
        private::check_parent(pd0, pd_index, table.as_ref())?;
        let mut fresh = None;
        let mut publish = None;
        if table.is_none() {
            let page = unsafe { DmaAllocation::alloc_coherent(4096, DEFAULT_DMA_MAX_PHYS)? };
            let words = encode_dual_pde0_v3(
                None,
                Some((page.phys_addr(), Aperture::SystemCoherent, true)),
            )
            .ok()?;
            publish = Some((
                unsafe { pd0.as_mut_ptr().cast::<u64>().add(pd_index * 2) },
                words,
            ));
            fresh = Some(page);
        }
        let page = table.as_mut().or(fresh.as_mut())?;
        if page.size() < 4096 {
            return None;
        }
        let dest = unsafe { page.as_mut_ptr().cast::<u64>().add(first) };
        for p in 0..count {
            if unsafe { dest.add(p).read_volatile() } != 0 {
                return None;
            }
        }
        // No further fallible operation. Keep the VA and backing
        // reserved through any later channel creation failure.
        *slot = Some(channel);
        for (i, &pte) in entries[..count].iter().enumerate() {
            unsafe { dest.add(i).write_volatile(pte) };
        }
        fence(Ordering::SeqCst);
        if let Some((dst, [lo, hi])) = publish {
            *table = fresh;
            unsafe {
                dst.write_volatile(lo);
                dst.add(1).write_volatile(hi);
            }
            fence(Ordering::SeqCst);
        }
        Some(())
    }

    #[inline(never)]
    unsafe fn alloc_and_map_gr_va(
        &mut self,
        va_idx: usize,
        phys_base: u64,
        size: usize,
        alignment: usize,
        is_vram: bool,
    ) -> Option<u64> {
        let aligned = size.checked_add(0xfff)? & !0xfff;
        let mask = alignment.max(65536) as u64 - 1;
        let va_start = self.vaspaces[va_idx].next_gr_va.checked_add(mask)? & !mask;
        if va_start.checked_add(aligned as u64)? > KMD_CH_GR_VA_BASE {
            return None;
        }
        let span = if is_vram {
            Span::vram(va_start, phys_base, aligned)?
        } else {
            Span::new(va_start, phys_base, aligned)?
        };
        unsafe { self.vaspaces[va_idx].map_private(&[span])? };
        self.vaspaces[va_idx].next_gr_va = va_start + aligned as u64;
        Some(va_start)
    }

    /// Queries `NV2080_CTRL_CMD_INTERNAL_STATIC_KGR_GET_CONTEXT_BUFFERS_INFO` (`0x2080_0a32`) once
    /// and allocates GPU-wide global GR context buffers for `GB202` (`bClientRmAllocatedCtxBuffer`).
    #[inline(never)]
    unsafe fn ensure_gr_global_ctx(
        &mut self,
        gsp: &mut GspRuntimeSession,
        bar0: &mut MappedBar0,
    ) -> bool {
        if self.gr_global.queried {
            return self.gr_global.ready();
        }
        let client = gsp.static_info.internal_client;
        let subdev = gsp.static_info.internal_subdevice;
        zero_slice(&mut self.rpc_buf[..0x680]);
        let res = gsp.forward_rm_control_obj_live(
            bar0,
            client,
            subdev,
            CTRL_STATIC_KGR_GET_CTX_BUFS,
            &mut self.rpc_buf[..0x680],
        );
        let st = match res {
            Ok(s) => s.0,
            Err(e) => e.0,
        };
        if !matches!(res, Ok(NvStatus::OK)) {
            klog::record(b"GrBufErr", u64::from(st), u64::from(subdev), 0, 0);
            return false;
        }
        let rd_sz = |buf: &[u8], idx: usize| -> usize {
            let off = idx * 8;
            u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()) as usize
        };
        let main_raw = rd_sz(&self.rpc_buf, 0x00);
        let patch_raw = rd_sz(&self.rpc_buf, 0x10);
        // 0x1403dfdca..0x1403dfe4f supplies one 0xd0-byte record
        // per engine. 0x1407738f2 reads both words of property 0x17.
        for (i, spec) in self.gr_global.specs.iter_mut().enumerate() {
            let Some(value) = GrBufferSpec::global(&self.rpc_buf[..0xd0], i) else {
                return false;
            };
            *spec = value;
        }
        // 621.47 141923d20 sizes each context's ZCull image from the same
        // engine-context table (adapter +3B40h). A malformed pair leaves
        // ZCull unbound and does not fail graphics bring-up.
        self.gr_global.zcull = GrBufferSpec::zcull(&self.rpc_buf[..0xd0]).unwrap_or(GrBufferSpec {
            size: 0,
            alignment: 0,
        });
        klog::record(
            b"GrZcBuf",
            self.gr_global.zcull.size as u64,
            self.gr_global.zcull.alignment as u64,
            u64::from(u32::from_le_bytes(
                self.rpc_buf[0x40..0x44].try_into().unwrap(),
            )),
            u64::from(u32::from_le_bytes(
                self.rpc_buf[0x44..0x48].try_into().unwrap(),
            )),
        );
        let specs = &mut self.gr_global.specs;
        // GFXP control storage accompanies the preemption pool.
        if specs[4].size == 0 {
            specs[5].size = 0;
        }
        self.gr_global.main_size = if main_raw > 0 {
            ((main_raw + 0xfff) & !0xfff) + GB202_SUBCTX_HEADER_BYTES
        } else {
            0
        };
        self.gr_global.patch_size = if patch_raw > 0 {
            (patch_raw + 0xfff) & !0xfff
        } else {
            0
        };
        klog::record(
            b"GrBuf",
            self.gr_global.main_size as u64,
            self.gr_global.patch_size as u64,
            specs[6].size as u64,
            specs[6].alignment as u64,
        );
        // Place hot GPU-only global GR rendering buffers (indices 0..5 = IDs 3..7:
        // BUNDLE_CB, PAGEPOOL, ATTRIBUTE_CB, RTV_CB, GFXP_POOL) in dedicated local
        // GDDR7 VRAM above the 30 GiB VidMm ceiling (0x7_8000_0000..0x7_8400_0000).
        let mut vram_cursor: u64 = KMD_GR_FB_BASE;
        let vram_end: u64 = KMD_GR_FB_END;
        let specs = self.gr_global.specs;
        for (i, spec) in specs.iter().enumerate() {
            if spec.size == 0 {
                continue;
            }
            if i < 5 {
                let align = (spec.alignment.max(65536) as u64) - 1;
                let base = (vram_cursor + align) & !align;
                let sz = (spec.size as u64 + 0xfff) & !0xfff;
                if base.checked_add(sz).is_some_and(|e| e <= vram_end) {
                    self.gr_global.vram_pa[i] = base;
                    vram_cursor = base + sz;
                    continue;
                }
            }
            let Some(len) = spec.allocation_size() else {
                return false;
            };
            let Some(dma) = (unsafe { DmaAllocation::alloc_coherent(len, DEFAULT_DMA_MAX_PHYS) })
            else {
                klog::record(b"GrOom", i as u64, len as u64, 0, 0);
                return false;
            };
            self.gr_global.bufs[i] = Some(dma);
        }
        self.gr_global.queried = true;
        self.gr_global.ready()
    }

    /// Allocates per-channel `MAIN` & `PATCH` GR context buffers, maps all GR context buffers into
    /// `va_idx`, and promotes the channel via `NV2080_CTRL_CMD_GPU_PROMOTE_CTX` (`0x2080_012b`).
    ///
    /// `MAIN` is described to the firmware as a physical range with its
    /// memory type (`GrBacking`). 621.47 itself passes the mapped address
    /// and size of its video-memory allocation (1419a5837..1419a5857, no
    /// entries), for which the firmware builds a virtual-address descriptor
    /// (13691b2..13691c4). That form is not used here: what else the
    /// firmware needs before it (context field `+660h` in 19a3b40) is not
    /// derived.
    #[inline(never)]
    unsafe fn promote_gr_channel_ctx(
        &mut self,
        gsp: &mut GspRuntimeSession,
        bar0: &mut MappedBar0,
        va_idx: usize,
        ch_idx: usize,
        chan_h: u32,
    ) -> Option<(Option<DmaAllocation>, Option<DmaAllocation>, u64, u64, bool)> {
        if !unsafe { self.ensure_gr_global_ctx(gsp, bar0) } {
            return None;
        }
        // 621.47 keeps `MAIN` in local video memory (141923bb0). A channel
        // without a usable slot keeps the system pages of earlier builds.
        let main_len = self.gr_global.main_size;
        let main_fb = unsafe { self.main_fb_slot(gsp, ch_idx) };
        let main_dma = match main_fb {
            Some(_) => None,
            None => Some(unsafe { DmaAllocation::alloc_coherent(main_len, DEFAULT_DMA_MAX_PHYS)? }),
        };
        let main_span_len = main_dma.as_ref().map_or(main_len, DmaAllocation::size);
        let patch_dma = if self.gr_global.patch_size > 0 {
            Some(unsafe {
                DmaAllocation::alloc_coherent(self.gr_global.patch_size, DEFAULT_DMA_MAX_PHYS)?
            })
        } else {
            None
        };
        let patch_off = ((main_span_len as u64) + 0xffff) & !0xffff;
        if patch_off.checked_add(self.gr_global.patch_size as u64)? > KMD_CH_GR_STRIDE {
            return None;
        }

        // Ensure GPU-global GR buffers are mapped into `va_idx` (once per VASpace).
        let mut g = 0usize;
        while g < GR_GLOBAL_COUNT {
            if self.vaspaces[va_idx].global_gr_vas[g] == 0 {
                if let Some((pa, sz)) = self.gr_global.backing(g) {
                    let alignment = self.gr_global.specs[g].alignment;
                    let is_vram = self.gr_global.is_vram(g);
                    self.vaspaces[va_idx].global_gr_vas[g] = unsafe {
                        self.alloc_and_map_gr_va(va_idx, pa, sz as usize, alignment, is_vram)?
                    };
                }
            }
            g += 1;
        }
        // No explicit context share. Legacy groups select the full
        // candidate set even when compute is created first (621.01
        // 0x1405b39e5). PM is absent. Initialize shared pages once.
        let init = |d: &DmaAllocation| (d.phys_addr(), d.size() as u64);
        let mut packet = GrPromotion::new(
            &mut self.rpc_buf,
            0,
            gsp.static_info.internal_client,
            chan_h,
        )?;
        match (main_fb, &main_dma) {
            (Some(pa), _) => {
                packet.add_backed(0, Some((pa, main_len as u64)), None, GrBacking::Video)?
            }
            (None, dma) => packet.add(0, dma.as_ref().map(init), None)?,
        }
        packet.add(2, patch_dma.as_ref().map(init), None)?;
        let globals = &self.gr_global;
        let pending = packet.initialize_globals(globals.initialized, |i| globals.backing(i))?;
        let main_va = KMD_CH_GR_VA_BASE + ch_idx as u64 * KMD_CH_GR_STRIDE;
        let main = match (main_fb, &main_dma) {
            (Some(pa), _) => Span::vram(main_va, pa, main_len)?,
            (None, dma) => Span::dma(main_va, dma.as_ref()?)?,
        };
        let va = &mut self.vaspaces[va_idx];
        let patch_va = if let Some(dma) = &patch_dma {
            let start = main_va + patch_off;
            unsafe { va.map_private(&[main, Span::dma(start, dma)?])? };
            start
        } else {
            unsafe { va.map_private(&[main])? };
            0
        };
        // No fallible return after publishing MAIN or PATCH. The caller
        // retains both even when the promotion control fails.
        flush_tlb_gb202(bar0);
        let ok = Self::send_promotion(gsp, bar0, packet, chan_h, 0).is_some();
        if ok {
            self.gr_global.initialized = pending;
        } else if main_fb.is_some() {
            // This channel fails as before. The next one does not ask for
            // video memory again.
            self.gr_global.main_fb_refused = true;
        }
        klog::record(
            if main_fb.is_some() {
                b"GrMainFb"
            } else {
                b"GrMainSys"
            },
            u64::from(chan_h),
            main_va,
            main_fb.unwrap_or(0),
            main_len as u64,
        );
        Some((main_dma, patch_dma, main_va, patch_va, ok))
    }

    /// Video-memory range for the `MAIN` image of channel slot `ch_idx`,
    /// zeroed through BAR1. `None` leaves the image in system pages: no
    /// BAR1, a slot beyond the firmware's framebuffer length, an image
    /// larger than the stride, or an earlier refusal by the firmware.
    #[inline(never)]
    unsafe fn main_fb_slot(&self, gsp: &GspRuntimeSession, ch_idx: usize) -> Option<u64> {
        let len = self.gr_global.main_size;
        if self.gr_global.main_fb_refused
            || len == 0
            || len & 0xfff != 0
            || len as u64 > KMD_CH_GR_STRIDE
            || ch_idx >= MAX_HW_CHANNELS
        {
            return None;
        }
        let pa = KMD_MAIN_FB_BASE + ch_idx as u64 * KMD_CH_GR_STRIDE;
        let end = pa.checked_add(len as u64)?;
        if end > KMD_MAIN_FB_END.min(gsp.static_info.fb_length) {
            return None;
        }
        unsafe { self.zero_fb(pa, len) }.then_some(pa)
    }

    /// Zero `len` bytes of video memory at framebuffer offset `pa` through
    /// BAR1. False when BAR1 is unknown or does not reach the range.
    #[inline(never)]
    unsafe fn zero_fb(&self, pa: u64, len: usize) -> bool {
        let (bar1, bar1_len) = self.fb_cpu;
        if bar1 == 0
            || len == 0
            || len & 7 != 0
            || pa.checked_add(len as u64).is_none_or(|end| end > bar1_len)
        {
            return false;
        }
        let map = unsafe { crate::nt::MmMapIoSpaceEx(bar1 + pa, len, crate::nt::PAGE_READWRITE) };
        if map.is_null() {
            return false;
        }
        let words = map.cast::<u64>();
        let mut i = 0usize;
        while i < len / 8 {
            unsafe { ptr::write_volatile(words.add(i), 0) };
            i += 1;
        }
        fence(Ordering::SeqCst);
        unsafe { crate::nt::MmUnmapIoSpace(map, len) };
        true
    }

    // 621.01 0x1405b3d83..0x1405b3db3 tests the control result before
    // committing any initialization state. Suppress empty requests.
    #[inline(never)]
    fn send_promotion(
        gsp: &mut GspRuntimeSession,
        bar0: &mut MappedBar0,
        packet: GrPromotion<'_>,
        channel: u32,
        phase: u32,
    ) -> Option<()> {
        let Some(buf) = packet.finish() else {
            return Some(());
        };
        let count = buf[0x28];
        let result = gsp.forward_rm_control_obj_live(
            bar0,
            gsp.static_info.internal_client,
            gsp.static_info.internal_subdevice,
            CTRL_GPU_PROMOTE_CTX,
            buf,
        );
        let ok = matches!(result, Ok(NvStatus::OK));
        let status = match result {
            Ok(v) | Err(v) => v.0,
        };
        klog::record(
            if ok { b"GrCtxOk" } else { b"GrCtxErr" },
            u64::from(channel),
            u64::from(phase),
            u64::from(count),
            u64::from(status),
        );
        ok.then_some(())
    }

    /// 621.47 141923d20 gives each virtual graphics context a ZCull
    /// context-switch image of the size the firmware reports (adapter
    /// `+3B40h`), maps it into that context's address space and has
    /// 14198d2d0 -> 14198d0e0 bind it with
    /// `NV2080_CTRL_CMD_GR_CTXSW_ZCULL_BIND` in separate-buffer mode. Host RM
    /// forwards those 18h bytes to the firmware as `0x2080_0a04` (1403cff40).
    /// Without the bind the firmware keeps its default ZCull mode.
    ///
    /// The image is zeroed local video memory at a fixed per-channel
    /// address, as the stock record's segment selectors ask
    /// (`KMD_ZCULL_FB_BASE`). A system-memory image measured 8% slower in
    /// Steel Nomad than no bind at all. Every failure leaves the channel
    /// usable with ZCull unbound.
    #[inline(never)]
    unsafe fn bind_gr_zcull(
        &mut self,
        gsp: &mut GspRuntimeSession,
        bar0: &mut MappedBar0,
        va_idx: usize,
        ch_idx: usize,
        chan_h: u32,
    ) {
        let spec = self.gr_global.zcull;
        if spec.size == 0 || self.channels[ch_idx].zcull_ctx_va != 0 {
            return;
        }
        let fail = |step: u64| {
            klog::record(
                b"GrZcSkip",
                u64::from(chan_h),
                step,
                spec.size as u64,
                ch_idx as u64,
            );
        };
        let (va, pa) = {
            use nv_win_core::wddm_state::zcull_slot;
            let fb_end = KMD_ZCULL_FB_END.min(gsp.static_info.fb_length);
            match (
                zcull_slot(KMD_ZCULL_VA_BASE, KMD_ZCULL_VA_END, spec, ch_idx),
                zcull_slot(KMD_ZCULL_FB_BASE, fb_end, spec, ch_idx),
            ) {
                (Some(va), Some(pa)) => (va, pa),
                _ => return fail(1),
            }
        };
        // The image starts zeroed, as the system pages of the first
        // implementation did. What 621.47 leaves in a fresh image is not
        // derived.
        if !unsafe { self.zero_fb(pa, spec.size) } {
            return fail(2);
        }
        let Some(span) = Span::vram(va, pa, spec.size) else {
            return fail(4);
        };
        if unsafe { self.vaspaces[va_idx].map_private(&[span]) }.is_none() {
            return fail(5);
        }
        self.channels[ch_idx].zcull_ctx_va = va;
        flush_tlb_gb202(bar0);
        let client = gsp.static_info.internal_client;
        let mut params = nv_win_core::wddm_state::zcull_bind_params(client, chan_h, va);
        let result = gsp.forward_rm_control_obj_live(
            bar0,
            client,
            gsp.static_info.internal_subdevice,
            CTRL_INTERNAL_GR_CTXSW_ZCULL_BIND,
            &mut params,
        );
        let ok = matches!(result, Ok(NvStatus::OK));
        self.channels[ch_idx].zcull_bound = ok;
        klog::record(
            if ok { b"GrZcOk" } else { b"GrZcErr" },
            u64::from(chan_h),
            va,
            pa,
            u64::from(result.unwrap_or_else(|e| e).0),
        );
    }

    /// The KMD owns these mappings. Bind the channel after creating
    /// its objects, before scheduling. No physical page is reinitialized.
    #[inline(never)]
    fn bind_gr_channel(
        &mut self,
        gsp: &mut GspRuntimeSession,
        bar0: &mut MappedBar0,
        va_idx: usize,
        channel: u32,
        main_va: u64,
        patch_va: u64,
    ) -> Option<()> {
        let mut packet = GrPromotion::new(
            &mut self.rpc_buf,
            0,
            gsp.static_info.internal_client,
            channel,
        )?;
        packet.add(0, None, Some(main_va))?;
        packet.add(
            2,
            None,
            (self.gr_global.patch_size != 0).then_some(patch_va),
        )?;
        let mappings = &self.vaspaces[va_idx].global_gr_vas;
        if self
            .gr_global
            .specs
            .iter()
            .zip(mappings)
            .any(|(s, va)| (s.size != 0) != (*va != 0))
        {
            return None;
        }
        packet.bind_globals(self.gr_global.initialized, mappings)?;
        Self::send_promotion(gsp, bar0, packet, channel, 2)
    }

    /// Resolve both runqueues once per live adapter under the GSP lock.
    #[inline(never)]
    fn gr_objects(
        &mut self,
        gsp: &mut GspRuntimeSession,
        bar0: &mut MappedBar0,
        chan_h: u32,
        role: GrRole,
        ch_idx: usize,
        objects: &mut GrObjects,
    ) -> Option<()> {
        let client = gsp.static_info.internal_client;
        if self.gr_partners.primary == 0 {
            if let Some(inventory) = gsp
                .r620_engines
                .as_ref()
                .filter(|inv| inv.associations_queried())
            {
                self.gr_partners = inventory.gr_partners()?;
            } else {
                let subdev = gsp.static_info.internal_subdevice;
                self.gr_partners = GrPartners::discover(&mut self.rpc_buf, |cmd, p| {
                    // Reuse the same ordered class inventory as KMT and RM.
                    if cmd == nv_win_core::rmapi::controls::cmd::NV2080_CTRL_CMD_GPU_GET_ENGINES_V2
                    {
                        if let Some(inv) = &gsp.r620_engines {
                            return inv.write(p) == NvStatus::OK;
                        }
                    }
                    let result = gsp.forward_rm_control_obj_live(bar0, client, subdev, cmd, p);
                    if !matches!(result, Ok(NvStatus::OK)) {
                        klog::record(
                            b"GrQuery",
                            u64::from(cmd),
                            p.len() as u64,
                            u64::from(result.unwrap_or_else(|e| e).0),
                            0,
                        );
                        return false;
                    }
                    true
                })?;
            }
        }
        objects.allocate(role, self.gr_partners, |class, engine, slot| {
            let h = self.alloc_rm_handle();
            // Flat R620 class parameters used by this GSP interface, as
            // verified by successful GB202 RM allocations before binding.
            zero_slice(&mut self.rpc_buf[..16]);
            let len = match class {
                CLASS_BLACKWELL_DMA_COPY_B => {
                    self.rpc_buf[..4].copy_from_slice(&1u32.to_le_bytes());
                    self.rpc_buf[4..8].copy_from_slice(&engine.to_le_bytes());
                    8
                }
                CLASS_FERMI_TWOD_A => 0,
                CLASS_BLACKWELL_COMPUTE_B
                | CLASS_BLACKWELL_B
                | CLASS_BLACKWELL_INLINE_TO_MEMORY => {
                    self.rpc_buf[..4].copy_from_slice(&2u32.to_le_bytes());
                    self.rpc_buf[8..12].copy_from_slice(&16u32.to_le_bytes());
                    16
                }
                _ => return None,
            };
            let result =
                gsp.forward_rm_alloc_live(bar0, client, chan_h, h, class, &mut self.rpc_buf[..len]);
            if !matches!(result, AllocReceipt::Absent(_)) {
                *slot = h;
            }
            if result == AllocReceipt::Accepted {
                Some(())
            } else {
                if matches!(result, AllocReceipt::Unresolved(_)) {
                    self.channels[ch_idx].owner = release::Owner::Unresolved;
                }
                klog::record(
                    b"GrObjErr",
                    u64::from(chan_h),
                    u64::from(class),
                    u64::from(engine),
                    u64::from(result.status().0),
                );
                None
            }
        })
    }

    /// Allocates the auxiliary `GR0` channels inside `tsg_h` before scheduling the group.
    #[inline(never)]
    unsafe fn alloc_gr0_siblings(
        &mut self,
        gsp: &mut GspRuntimeSession,
        bar0: &mut MappedBar0,
        va_idx: usize,
        ch_idx: usize,
        tsg_h: u32,
        main_va: u64,
        patch_va: u64,
        mut members: u32,
    ) -> u8 {
        let client = gsp.static_info.internal_client;
        let mut created = 0u8;
        let indexed = members & 1 != 0;
        // 0x141983625 allocates the producer before attached child
        // channels. Bits 1..31 retain sparse logical descriptor numbers.
        while members != 0 {
            let bit = members.trailing_zeros() as usize;
            members &= members - 1;
            let s = if bit == 0 { GP_PRODUCER } else { bit - 1 };
            let (Some(inst), Some(userd), Some(mthd), Some(gp), Some(fpb), Some(sem)) = (
                unsafe { DmaAllocation::alloc_coherent(0x1000, DEFAULT_DMA_MAX_PHYS) },
                unsafe { DmaAllocation::alloc_coherent(0x1000, DEFAULT_DMA_MAX_PHYS) },
                unsafe { DmaAllocation::alloc_coherent(0x1_0000, DEFAULT_DMA_MAX_PHYS) },
                unsafe {
                    DmaAllocation::alloc_coherent(SIB_GPFIFO_RING_BYTES, DEFAULT_DMA_MAX_PHYS)
                },
                unsafe { DmaAllocation::alloc_coherent(0x1_0000, DEFAULT_DMA_MAX_PHYS) },
                unsafe { DmaAllocation::alloc_coherent(0x1000, DEFAULT_DMA_MAX_PHYS) },
            ) else {
                break;
            };
            let Some((slot, base_va)) = self.vaspaces[va_idx].next_auxiliary() else {
                break;
            };
            let gp_va = base_va;
            let fpb_va = base_va + 0x8000;
            let sem_va = base_va + 0x1_8000;
            let (Some(a), Some(b), Some(c)) = (
                Span::dma(gp_va, &gp),
                Span::dma(fpb_va, &fpb),
                Span::dma(sem_va, &sem),
            ) else {
                break;
            };
            let va = &mut self.vaspaces[va_idx];
            if unsafe { va.map_private(&[a, b, c]) }.is_none() {
                break;
            }
            va.auxiliary[slot / 64] |= 1u64 << (slot % 64);
            let chan_h = self.alloc_rm_handle();
            zero_slice(&mut self.rpc_buf[..0x178]);
            self.rpc_buf[0x08..0x10].copy_from_slice(&gp_va.to_le_bytes());
            self.rpc_buf[0x10..0x14].copy_from_slice(&sibling_capacity(s).to_le_bytes());
            // Standalone descriptors enter 0x141981ad0 directly at
            // 0x141983c06. Only the 0x141983820 constructor supplies
            // the role bits tested by 0x1419820bf.
            let role = if bit == 0 {
                GrRole::Producer
            } else if indexed {
                GrRole::Child
            } else {
                GrRole::Graphics
            };
            self.rpc_buf[0x88..0x8c].copy_from_slice(&ENGINE_GR0.to_le_bytes());
            write_mem_desc(&mut self.rpc_buf, 0x98, inst.phys_addr(), 0x1000);
            write_mem_desc(&mut self.rpc_buf, 0xb0, userd.phys_addr(), 0x200);
            write_mem_desc(&mut self.rpc_buf, 0xc8, inst.phys_addr(), 0x200);
            write_mem_desc(&mut self.rpc_buf, 0xe0, mthd.phys_addr(), 0x1_0000);
            let (flags, internal) = user_channel_flags(if indexed { 0x1000_0010 } else { 0 });
            self.rpc_buf[0x14..0x18].copy_from_slice(&flags.to_le_bytes());
            self.rpc_buf[0xfc..0x100].copy_from_slice(&internal.to_le_bytes());
            let r_ch = gsp.forward_rm_alloc_live(
                bar0,
                client,
                tsg_h,
                chan_h,
                CLASS_BLACKWELL_CHANNEL_GPFIFO_B,
                &mut self.rpc_buf[..0x178],
            );
            // Rejection still leaves the private aliases published.
            let sib = &mut self.channels[ch_idx].siblings[s];
            sib.gpfifo_dma = Some(gp);
            sib.fence_pb_dma = Some(fpb);
            sib.sem_dma = Some(sem);
            if matches!(r_ch, AllocReceipt::Absent(_)) {
                break;
            }
            if matches!(r_ch, AllocReceipt::Unresolved(_)) {
                self.channels[ch_idx].owner = release::Owner::Unresolved;
            }
            let sib = &mut self.channels[ch_idx].siblings[s];
            sib.ready = false;
            sib.chan_handle = chan_h;
            sib.work_submit_token = 0;
            sib.gp_put = 0;
            sib.gpfifo_va = gp_va;
            sib.fence_pb_va = fpb_va;
            sib.sem_va = sem_va;
            sib.submitted_fence.clear();
            sib.sem_cpu_va.store(0, Ordering::Release);
            sib.instance_dma = Some(inst);
            sib.userd_dma = Some(userd);
            sib.mthdbuf_dma = Some(mthd);
            if let Some(fpb) = &mut sib.fence_pb_dma {
                unsafe { ptr::write_volatile(fpb.as_mut_ptr().add(0x40).cast::<u32>(), u32::MAX) };
            }
            if r_ch != AllocReceipt::Accepted {
                break;
            }
            // Shared backing is already initialized by the TSG owner.
            flush_tlb_gb202(bar0);
            let mut objects = GrObjects::default();
            let built = self.gr_objects(gsp, bar0, chan_h, role, ch_idx, &mut objects);
            let sib = &mut self.channels[ch_idx].siblings[s];
            sib.compute_handle = objects.compute;
            sib.gr3d_handle = objects.threed;
            sib.twod_handle = objects.twod;
            sib.i2m_handle = objects.inline;
            sib.i2m_class = if objects.inline != 0 {
                CLASS_BLACKWELL_INLINE_TO_MEMORY
            } else {
                0
            };
            sib.grce_handle = objects.copy;
            if built.is_none()
                || self
                    .bind_gr_channel(gsp, bar0, va_idx, chan_h, main_va, patch_va)
                    .is_none()
            {
                break;
            }
            // 14198220a invokes 14197fa50 inside the constructor. Do
            // not visit the next member on failure. Storage order is
            // independent of construction order (producer lives last).
            let Some(token) = Self::submit_token(gsp, bar0, chan_h) else {
                break;
            };
            self.channels[ch_idx].siblings[s].work_submit_token = token;
            created += 1;
        }
        flush_tlb_gb202(bar0);
        created
    }

    /// C36F0108 is mandatory for this capability-43 path (14197fc49).
    /// Keep transport failure distinct from a status returned by RM.
    #[inline(never)]
    fn submit_token(
        gsp: &mut GspRuntimeSession,
        bar0: &mut MappedBar0,
        channel: u32,
    ) -> Option<u32> {
        let mut bytes = [0u8; 4];
        let result = gsp.forward_rm_control_obj_live(
            bar0,
            gsp.static_info.internal_client,
            channel,
            CTRL_CHAN_GET_WORK_SUBMIT_TOKEN,
            &mut bytes,
        );
        let token = u32::from_le_bytes(bytes);
        (matches!(result, Ok(NvStatus::OK)) && token != 0).then_some(token)
    }

    /// One enable for the current shared group. For the compact copy
    /// path 1418a7629..7687 sets F12 and 141982310 selects the command.
    /// Ordinary graphics also has a late enable at 141983c62, including
    /// when the additional channel list is empty.
    #[inline(never)]
    fn enable_group(
        gsp: &mut GspRuntimeSession,
        bar0: &mut MappedBar0,
        channel: u32,
        group: u32,
        node: u32,
    ) -> bool {
        let Some((descriptor, options)) = nv_win_core::rmapi::schedule_descriptor(node) else {
            return false;
        };
        let schedule = nv_win_core::scheduler::schedule::Schedule {
            channel,
            group,
            flags: 1 << 12,
            descriptor,
            options,
        };
        let client = gsp.static_info.internal_client;
        let status = schedule
            .issue(|obj, cmd, p| gsp.forward_rm_control_obj_live(bar0, client, obj, cmd, p));
        // This provider submits to firmware directly. A failed or absent
        // enable is no evidence of runnable hardware. Retain ownership.
        matches!(status, Some(Ok(NvStatus::OK)))
    }

    /// Initialize members only after the parent group is enabled.
    #[inline(never)]
    unsafe fn init_gr0_siblings(
        &mut self,
        bar0: &mut MappedBar0,
        ch_idx: usize,
        num_siblings: u8,
    ) -> bool {
        let mut ok_cnt = 0u32;
        let mut s = 0usize;
        while s < GR0_SIBLING_COUNT {
            let sib = &mut self.channels[ch_idx].siblings[s];
            if sib.chan_handle == 0 {
                s += 1;
                continue;
            }
            sib.ready = sib.work_submit_token != 0;
            if sib.ready {
                let mut init_gp = 0u64;
                if let Some(ref mut fpb) = sib.fence_pb_dma {
                    const INIT_OFF: usize = 0xFF00;
                    let p = unsafe { fpb.as_mut_ptr().add(INIT_OFF).cast::<u32>() };
                    let mut nw = 0usize;
                    let mut push_set_obj = |subch: u32, class_id: u32| {
                        let hdr = 0x2001_0000u32 | ((subch & 7) << 13);
                        unsafe {
                            ptr::write_volatile(p.add(nw), hdr);
                            ptr::write_volatile(p.add(nw + 1), class_id);
                        }
                        nw += 2;
                    };
                    if sib.gr3d_handle != 0 {
                        push_set_obj(0, CLASS_BLACKWELL_B);
                    }
                    if sib.compute_handle != 0 {
                        push_set_obj(1, CLASS_BLACKWELL_COMPUTE_B);
                    }
                    if sib.i2m_handle != 0 && sib.i2m_class != 0 {
                        push_set_obj(2, sib.i2m_class);
                    }
                    if sib.twod_handle != 0 {
                        push_set_obj(3, CLASS_FERMI_TWOD_A);
                    }
                    if sib.grce_handle != 0 {
                        push_set_obj(4, CLASS_BLACKWELL_DMA_COPY_B);
                    }
                    if sib.compute_handle != 0 {
                        // Exact stock nvlddmkm.sys 0x140e59341: NVCDC0_SET_NOTIFY_A (subch 1, method 0x0104, count=2)
                        let notify_va = sib.sem_va.wrapping_add(0x200);
                        unsafe {
                            ptr::write_volatile(p.add(nw), 0x2002_2041);
                            ptr::write_volatile(p.add(nw + 1), (notify_va >> 32) as u32);
                            ptr::write_volatile(p.add(nw + 2), notify_va as u32);
                        }
                        nw += 3;
                    }
                    if nw > 0 {
                        fence(Ordering::SeqCst);
                        let init_va = sib.fence_pb_va + (INIT_OFF as u64);
                        if let Ok(gp) = GpEntry::encode(
                            HostFormat::Hopper { segment_base: 0 },
                            init_va,
                            (nw * 4) as u32,
                            false,
                        ) {
                            init_gp = gp.0;
                        }
                    }
                }
                if let Some(ref mut sem) = self.channels[ch_idx].siblings[s].sem_dma {
                    let p = sem.as_mut_ptr().cast::<u64>();
                    unsafe { ptr::write_volatile(p, 0) };
                    fence(Ordering::SeqCst);
                    self.channels[ch_idx].siblings[s]
                        .sem_cpu_va
                        .store(p as u64, Ordering::Release);
                }
                if init_gp != 0 {
                    let sib = &mut self.channels[ch_idx].siblings[s];
                    if let (Some(ref mut gpfifo), Some(ref mut userd)) =
                        (sib.gpfifo_dma.as_mut(), sib.userd_dma.as_mut())
                    {
                        let gp_ptr = gpfifo.as_mut_ptr().cast::<u64>();
                        let put = sib.gp_put;
                        unsafe {
                            ptr::write_volatile(
                                gp_ptr.add((put & (sibling_capacity(s) - 1)) as usize),
                                init_gp,
                            );
                        }
                        let new_put = (put + 1) & (sibling_capacity(s) - 1);
                        sib.gp_put = new_put;
                        fence(Ordering::SeqCst);
                        unsafe {
                            ptr::write_volatile(
                                userd.as_mut_ptr().add(USERD_GP_PUT as usize).cast::<u32>(),
                                new_put,
                            );
                        }
                        fence(Ordering::SeqCst);
                        bar0.write32(NV_VIRTUAL_FUNCTION_DOORBELL_BAR0, sib.work_submit_token);
                        ok_cnt += 1;
                    }
                }
            }
            s += 1;
        }
        ok_cnt == u32::from(num_siblings)
    }

    /// Enqueues a slice of GPFIFO entries + WFI `SEM_RELEASE(fence_id)` on `siblings[s]` and rings doorbell.
    #[inline(never)]
    unsafe fn ring_sibling_slice(
        &mut self,
        bar0: &mut MappedBar0,
        ch_idx: usize,
        s: usize,
        entries: &[u64],
        fence_id: u32,
        tsg_sync: Option<GpSync>,
        staged: u32,
    ) {
        let sib = &mut self.channels[ch_idx].siblings[s];
        let (Some(ref mut gpfifo), Some(ref mut fence_pb), Some(ref mut userd)) = (
            sib.gpfifo_dma.as_mut(),
            sib.fence_pb_dma.as_mut(),
            sib.userd_dma.as_mut(),
        ) else {
            return;
        };
        let gp_ptr = gpfifo.as_mut_ptr().cast::<u64>();
        let mut put = sib.gp_put;
        if let Some(gate) = tsg_sync {
            let acq_off = gp_sync_offset(fence_id);
            let acq_ptr = unsafe { fence_pb.as_mut_ptr().add(acq_off).cast::<u32>() };
            for (i, v) in gate.words(true).into_iter().enumerate() {
                unsafe { ptr::write_volatile(acq_ptr.add(i), v) };
            }
            let acq_va = sib.fence_pb_va + (acq_off as u64);
            if let Ok(gp_acq) =
                GpEntry::encode(HostFormat::Hopper { segment_base: 0 }, acq_va, 24, false)
            {
                unsafe {
                    ptr::write_volatile(
                        gp_ptr.add((put & (sibling_capacity(s) - 1)) as usize),
                        gp_acq.0,
                    )
                };
                put = (put + 1) & (sibling_capacity(s) - 1);
            }
        }
        put = (put + staged) & (sibling_capacity(s) - 1);
        for &entry in entries {
            if entry != 0 {
                unsafe {
                    ptr::write_volatile(
                        gp_ptr.add((put & (sibling_capacity(s) - 1)) as usize),
                        entry,
                    )
                };
                put = (put + 1) & (sibling_capacity(s) - 1);
            }
        }
        let slot_off = gp_completion_offset(fence_id);
        let pb_ptr =
            unsafe { progress_before_completion(fence_pb, slot_off, sib.fence_pb_va, put) };
        unsafe {
            ptr::write_volatile(pb_ptr.add(0), 0x2005_0017);
            ptr::write_volatile(pb_ptr.add(1), sib.sem_va as u32);
            ptr::write_volatile(pb_ptr.add(2), (sib.sem_va >> 32) as u32);
            ptr::write_volatile(pb_ptr.add(3), fence_id);
            ptr::write_volatile(pb_ptr.add(4), 0);
            // 32-bit RELEASE | WFI so sibling work completes before fence signals
            ptr::write_volatile(pb_ptr.add(5), 0x0010_0001);
        }
        let pb_va = sib.fence_pb_va + (slot_off as u64);
        if let Ok(gp_fence) =
            GpEntry::encode(HostFormat::Hopper { segment_base: 0 }, pb_va, 48, false)
        {
            unsafe {
                ptr::write_volatile(
                    gp_ptr.add((put & (sibling_capacity(s) - 1)) as usize),
                    gp_fence.0,
                )
            };
            put = (put + 1) & (sibling_capacity(s) - 1);
        }
        sib.gp_put = put;
        fence(Ordering::SeqCst);
        unsafe {
            ptr::write_volatile(
                userd.as_mut_ptr().add(USERD_GP_PUT as usize).cast::<u32>(),
                put,
            );
        }
        fence(Ordering::SeqCst);
        bar0.write32(NV_VIRTUAL_FUNCTION_DOORBELL_BAR0, sib.work_submit_token);
    }

    #[inline(never)]
    #[allow(dead_code)]
    unsafe fn ring_sibling(
        &mut self,
        bar0: &mut MappedBar0,
        ch_idx: usize,
        s: usize,
        entry: u64,
        fence_id: u32,
    ) {
        let arr = [entry];
        let slice = if entry != 0 { &arr[..] } else { &[][..] };
        unsafe { self.ring_sibling_slice(bar0, ch_idx, s, slice, fence_id, None, 0) };
    }

    /// Read the scheduled channel under gsp_lock. Slot identity and
    /// backing must both match. An 1813 response alone is insufficient.
    #[inline(never)]
    pub fn installed_directory(
        &self,
        index: usize,
    ) -> Option<nv_win_core::wddm_state::directory::Installed> {
        let ch = self.channels.get(index)?;
        let va = self.vaspaces.get(ch.vaspace_idx)?;
        if !ch.in_use
            || !ch.ready
            || ch.work_submit_token == 0
            || !va.attached()
            || !ch.tracking_backed(va, index)
        {
            return None;
        }
        let instance = ch.instance_dma.as_ref()?;
        if instance.size() < 0x208 {
            return None;
        }
        // The live, coherent instance is page aligned. Sample both
        // halves of RAMIN.PAGE_DIR_BASE as a single aligned field.
        let pdb = unsafe { ptr::read_volatile(instance.as_ptr().add(0x200).cast::<u64>()) };
        nv_win_core::wddm_state::directory::Installed::coherent(
            va.root_pd2_pa,
            ch.vaspace_idx,
            va.pd4_dma.as_ref()?.phys_addr(),
            pdb,
            ch.fence_pb_va,
        )
    }

    /// Called under gsp_lock after withdrawing the channel from the
    /// producer. No new references can appear on a detached VA space.
    /// The next bind reaps slots that finish asynchronously.
    #[inline(never)]
    pub(crate) fn reclaim_directory(
        &mut self,
        slot: usize,
        retained: u64,
        gsp: Option<&mut GspRuntimeSession>,
        bar0: &mut MappedBar0,
    ) {
        let Some(va) = self.vaspaces.get_mut(slot) else {
            return;
        };
        if !va.in_use
            || self
                .channels
                .iter()
                .any(|ch| ch.in_use && ch.vaspace_idx == slot)
        {
            return;
        }
        // A pending ALLOC still owns the key. It cannot be replaced or
        // released until the original registration has a known outcome.
        if va.uncertain_owner {
            return;
        }
        // PD2 can be recycled by Windows before an older CE invalidate
        // retires. Detach this key even if RM is temporarily unavailable.
        va.root_pd2_pa = 0;
        if retained & (1u64 << slot) != 0 {
            return;
        }
        if !va.release_directory(gsp, bar0) {
            return;
        }
        va.pd_bound = false;
        va.pd4_dma.take();
        va.pd3_dma.take();
        va.kmd_pd1_dma.take();
        va.kmd_pd0_dma.take();
        va.kmd_pt_dma.take();
        va.umd_provider_dma.take();
        for pt in &mut va.kmd_gr_pts {
            pt.take();
        }
        // The released directory no longer contains any private leaves.
        for slot in &mut va.private {
            slot.take();
        }
        va.auxiliary.fill(0);
        va.paging_backing.retire();
        va.paging = primary::Source::Absent;
        va.paging_aliases_mapped = false;
        va.global_gr_vas = [0; GR_GLOBAL_COUNT];
        va.next_gr_va = KMD_GR_VA_BASE;
        va.in_use = false;
    }

    /// Ensures the `HwVaSpace` has a live GSP-RM `FERMI_VASPACE_A` bound to `PD4 -> PD3 -> root_pd2_pa`.
    #[inline(never)]
    pub unsafe fn bind_vaspace_live(
        &mut self,
        gsp: &mut GspRuntimeSession,
        bar0: &mut MappedBar0,
        root_pd2_pa: u64,
        retained: u64,
        root_ap: Aperture,
    ) -> Option<usize> {
        // A new 90F1 must have the same client and Device required by
        // owned_by on reuse and FREE. Check before reclaiming any slot.
        let client = gsp.static_info.internal_client;
        let device = gsp.static_info.internal_device;
        if !gsp.ready || client == 0 || device == 0 || root_ap != Aperture::SystemCoherent {
            return None;
        }
        for v in 0..MAX_HW_VASPACES {
            self.reclaim_directory(v, retained, Some(gsp), bar0);
        }
        let idx = unsafe { self.get_or_create_vaspace(root_pd2_pa)? };
        let va = &self.vaspaces[idx];
        if va.gsp_vaspace_handle != 0 && !va.owned_by(client, device) {
            return None;
        }
        let pde3 = encode_pde_v3(root_pd2_pa, root_ap, true).ok()?;
        let pd3 = self.vaspaces[idx].pd3_dma.as_mut()?;
        unsafe { ptr::write_volatile(pd3.as_mut_ptr().cast::<u64>(), pde3) };
        fence(Ordering::SeqCst);

        // 1. Allocate externally owned FERMI_VASPACE_A (0x90f1) if not yet allocated.
        if self.vaspaces[idx].gsp_vaspace_handle == 0 {
            let va_h = self.alloc_rm_handle();
            zero_slice(&mut self.rpc_buf[..0x38]);
            // +0x00 index = 0 (GPU_NEW), +0x04 flags = 0x08 (IS_EXTERNALLY_OWNED)
            self.rpc_buf[0x04..0x08].copy_from_slice(&0x08u32.to_le_bytes());
            // +0x20 bigPageSize = 0x10000 (64 KiB)
            self.rpc_buf[0x20..0x24].copy_from_slice(&0x1_0000u32.to_le_bytes());
            let res = gsp.forward_rm_alloc_live(
                bar0,
                client,
                device,
                va_h,
                CLASS_FERMI_VASPACE_A,
                &mut self.rpc_buf[..0x38],
            );
            let st_raw = res.status().0;
            klog::record(
                b"HwVaAl",
                u64::from(va_h),
                u64::from(st_raw),
                root_pd2_pa,
                root_pd2_pa >> 32,
            );
            if matches!(res, AllocReceipt::Absent(_)) {
                return None;
            }
            let va = &mut self.vaspaces[idx];
            va.record_directory(client, device, va_h);
            if matches!(res, AllocReceipt::Unresolved(_)) {
                va.uncertain_owner = true;
                return None;
            }
        }

        // 2. Bind PD4 PA via NV0080_CTRL_CMD_DMA_SET_PAGE_DIRECTORY (0x0080_1813).
        if !self.vaspaces[idx].pd_bound {
            let pd4_pa = self.vaspaces[idx].pd4_dma.as_ref()?.phys_addr();
            let va_h = self.vaspaces[idx].gsp_vaspace_handle;
            zero_slice(&mut self.rpc_buf[..0x20]);
            // +0x00 physAddress = pd4_pa
            self.rpc_buf[0x00..0x08].copy_from_slice(&pd4_pa.to_le_bytes());
            // +0x08 numEntries = 2 (Ver3 PD4)
            self.rpc_buf[0x08..0x0c].copy_from_slice(&2u32.to_le_bytes());
            // +0x0c flags = SYSMEM_COH(1) | ALL_CHANNELS(8) | IGNORE_CHANNEL_BUSY(0x10)
            self.rpc_buf[0x0c..0x10].copy_from_slice(&0x19u32.to_le_bytes());
            // +0x10 hVASpace = va_h
            self.rpc_buf[0x10..0x14].copy_from_slice(&va_h.to_le_bytes());
            let res = gsp.forward_rm_control_obj_live(
                bar0,
                client,
                device,
                CTRL_DMA_SET_PAGE_DIRECTORY,
                &mut self.rpc_buf[..0x20],
            );
            let st_raw = match res {
                Ok(s) => s.0,
                Err(e) => e.0,
            };
            klog::record(b"HwVaPd", u64::from(va_h), u64::from(st_raw), pd4_pa, 0);
            if matches!(res, Ok(NvStatus::OK)) {
                self.vaspaces[idx].pd_bound = true;
            } else {
                return None;
            }
        }
        Some(idx)
    }

    /// Ensures WDDM context `context_handle` (`node_ordinal`) has a live scheduled Blackwell hardware channel.
    #[inline(never)]
    pub unsafe fn ensure_channel_live(
        &mut self,
        gsp: &mut GspRuntimeSession,
        bar0: &mut MappedBar0,
        context_handle: u32,
        node_ordinal: u32,
        va_idx: usize,
        members: u32,
    ) -> Option<usize> {
        if !gsp.ready || context_handle == 0 || va_idx >= MAX_HW_VASPACES {
            return None;
        }
        // 14197f14b, 140e4a44b and 14197fbc3 consume the same
        // descriptor engine. Resolve it before allocating or mapping DMA.
        let route = nv_win_core::rmapi::channel_engine(node_ordinal, gsp.r620_engines.as_ref())?;
        let engine_type = route.id();
        let va = &self.vaspaces[va_idx];
        if !va.attached() {
            return None;
        }
        for (i, ch) in self.channels.iter().enumerate() {
            if ch.in_use && ch.context_handle == context_handle {
                let registered = matches!(ch.owner, release::Owner::Registered { .. });
                return (ch.ready
                    && ch.vaspace_idx == va_idx
                    && ch.node_ordinal == node_ordinal
                    && ch.matches_session(va, gsp)
                    && (!registered || members == 0))
                    .then_some(i);
            }
        }
        let va_h = va.gsp_vaspace_handle;
        if !va.owned_by(
            gsp.static_info.internal_client,
            gsp.static_info.internal_device,
        ) {
            return None;
        }
        let client = gsp.static_info.internal_client;
        let device = gsp.static_info.internal_device;
        let service = if node_ordinal == nv_win_core::wddm_state::PAGING_NODE
            && !matches!(va.paging, primary::Source::Absent)
        {
            // Dedicated service, single physical member. Never let another
            // producer race the same semaphore or reuse an old creation.
            if members != 0
                || va.paging_backing.slot().is_some()
                || self
                    .channels
                    .iter()
                    .any(|c| c.in_use && c.node_ordinal == node_ordinal)
                || !matches!(route, nv_win_core::rmapi::ChannelEngine::Copy(_))
            {
                return None;
            }
            Some(va.paging.get(client, va_h)?.geometry()?)
        } else {
            None
        };
        let ch_idx = (0..MAX_HW_CHANNELS).find(|&i| {
            !self.channels[i].in_use
                && va.private[i].is_none()
                && !self
                    .vaspaces
                    .iter()
                    .any(|v| v.paging_backing.slot() == Some(i))
        })?;

        let instance_dma = unsafe { DmaAllocation::alloc_coherent(0x1000, DEFAULT_DMA_MAX_PHYS)? };
        let userd_dma = unsafe { DmaAllocation::alloc_coherent(0x1000, DEFAULT_DMA_MAX_PHYS)? };
        let mthdbuf_dma = unsafe { DmaAllocation::alloc_coherent(0x1_0000, DEFAULT_DMA_MAX_PHYS)? };
        let err_notif_dma = unsafe { DmaAllocation::alloc_coherent(0x1000, DEFAULT_DMA_MAX_PHYS)? };
        let ch_va_base = private_pb_base(ch_idx);
        // Fixed VA slot stride. The GP capacity and the mapped extent
        // are separate properties, determined before the allocation RPC.
        let gpfifo_va = primary_gp_base(ch_idx);
        let (gpfifo_dma, fence_pb_dma, sem_dma, fence_pb_va, sem_va, entries) = if let Some(g) =
            service
        {
            unsafe { self.map_paging_queue(va_idx, ch_idx, gpfifo_va, g.allocation as usize)? };
            (
                None,
                None,
                None,
                gpfifo_va + u64::from(g.tracking),
                0,
                g.entries,
            )
        } else {
            let gp =
                unsafe { DmaAllocation::alloc_coherent(GPFIFO_RING_BYTES, DEFAULT_DMA_MAX_PHYS)? };
            let pb = unsafe { DmaAllocation::alloc_coherent(0x1_f000, DEFAULT_DMA_MAX_PHYS)? };
            let sem = unsafe { DmaAllocation::alloc_coherent(0x1000, DEFAULT_DMA_MAX_PHYS)? };
            let sem_va = ch_va_base + 0x1_f000;
            let reservation = private::Reservation::new()?;
            let va = &mut self.vaspaces[va_idx];
            unsafe {
                va.map_private(&[
                    Span::dma(gpfifo_va, &gp)?,
                    Span::dma(ch_va_base, &pb)?,
                    Span::dma(sem_va, &sem)?,
                ])?;
            }
            va.private[ch_idx] = Some(reservation);
            (
                Some(gp),
                Some(pb),
                Some(sem),
                ch_va_base,
                sem_va,
                GPFIFO_ENTRIES,
            )
        };
        // Install ownership before the first ALLOC. Until there is a
        // confirmed reply, neither scheduling nor destruction is allowed.
        let ch = &mut self.channels[ch_idx];
        ch.in_use = true;
        ch.owner = release::Owner::Unresolved;
        ch.ready = false;
        ch.context_handle = context_handle;
        ch.node_ordinal = node_ordinal;
        ch.vaspace_idx = va_idx;
        ch.rm_client = client;
        ch.gp_put = 0;
        ch.gpfifo_va = gpfifo_va;
        ch.fence_pb_va = fence_pb_va;
        ch.sem_va = sem_va;
        ch.pb0_ring_base = 0;
        ch.pending_sib_mask.store(0, Ordering::Release);
        ch.instance_dma = Some(instance_dma);
        ch.userd_dma = Some(userd_dma);
        ch.mthdbuf_dma = Some(mthdbuf_dma);
        ch.err_notif_dma = Some(err_notif_dma);
        ch.gpfifo_dma = gpfifo_dma;
        ch.fence_pb_dma = fence_pb_dma;
        ch.sem_dma = sem_dma;
        if let Some(ref mut pb) = ch.fence_pb_dma {
            unsafe { ptr::write_volatile(pb.as_mut_ptr().add(0x40).cast::<u32>(), u32::MAX) };
        }

        // 1. Allocate TSG (KEPLER_CHANNEL_GROUP_A 0xa06c, 0x20 B).
        let tsg_h = self.alloc_rm_handle();
        zero_slice(&mut self.rpc_buf[..0x20]);
        self.rpc_buf[0x08..0x0c].copy_from_slice(&va_h.to_le_bytes());
        self.rpc_buf[0x0c..0x10].copy_from_slice(&engine_type.to_le_bytes());
        let res_tsg = gsp.forward_rm_alloc_live(
            bar0,
            client,
            device,
            tsg_h,
            CLASS_KEPLER_CHANNEL_GROUP_A,
            &mut self.rpc_buf[..0x20],
        );
        let st_tsg = res_tsg.status().0;
        klog::record(
            b"HwTsg",
            u64::from(context_handle),
            u64::from(engine_type),
            u64::from(tsg_h),
            u64::from(st_tsg),
        );
        let ch = &mut self.channels[ch_idx];
        if matches!(res_tsg, AllocReceipt::Absent(_)) {
            ch.retire_storage(self.vaspaces[va_idx].private[ch_idx].as_mut());
            return None;
        }
        ch.tsg_handle = tsg_h;
        if res_tsg != AllocReceipt::Accepted {
            return None;
        }

        // 2. Allocate Channel (BLACKWELL_CHANNEL_GPFIFO_B 0xca6f, 0x178 B) under TSG.
        let chan_h = self.alloc_rm_handle();
        zero_slice(&mut self.rpc_buf[..0x178]);
        self.rpc_buf[0x08..0x10].copy_from_slice(&gpfifo_va.to_le_bytes());
        self.rpc_buf[0x10..0x14].copy_from_slice(&entries.to_le_bytes());
        self.rpc_buf[0x88..0x8c].copy_from_slice(&engine_type.to_le_bytes());
        let ch = &self.channels[ch_idx];
        let instance_dma = ch.instance_dma.as_ref()?;
        let userd_dma = ch.userd_dma.as_ref()?;
        let mthdbuf_dma = ch.mthdbuf_dma.as_ref()?;
        // Physical memory descriptors for GSP-RM client mode
        write_mem_desc(&mut self.rpc_buf, 0x98, instance_dma.phys_addr(), 0x1000);
        write_mem_desc(&mut self.rpc_buf, 0xb0, userd_dma.phys_addr(), 0x200);
        write_mem_desc(&mut self.rpc_buf, 0xc8, instance_dma.phys_addr(), 0x200);
        write_mem_desc(&mut self.rpc_buf, 0xe0, mthdbuf_dma.phys_addr(), 0x1_0000);
        let (flags, internal) = if node_ordinal == nv_win_core::wddm_state::PAGING_NODE {
            kernel_channel_flags(0)
        } else {
            user_channel_flags(0)
        };
        self.rpc_buf[0x14..0x18].copy_from_slice(&flags.to_le_bytes());
        self.rpc_buf[0xfc..0x100].copy_from_slice(&internal.to_le_bytes());

        let res_ch = gsp.forward_rm_alloc_live(
            bar0,
            client,
            tsg_h,
            chan_h,
            CLASS_BLACKWELL_CHANNEL_GPFIFO_B,
            &mut self.rpc_buf[..0x178],
        );
        let st_ch = res_ch.status().0;
        let class_output = u32::from_le_bytes(self.rpc_buf[0x8c..0x90].try_into().unwrap());
        klog::record(
            b"HwCh",
            u64::from(context_handle),
            u64::from(chan_h),
            u64::from(class_output),
            u64::from(st_ch),
        );
        let ch = &mut self.channels[ch_idx];
        if matches!(res_ch, AllocReceipt::Absent(_)) {
            ch.rollback_start(gsp, bar0, self.vaspaces[va_idx].private[ch_idx].as_mut());
            return None;
        }
        ch.chan_handle = chan_h;
        if res_ch != AllocReceipt::Accepted {
            return None;
        }
        ch.class_output = class_output;
        ch.owner = if service.is_some() {
            release::Owner::Registered { device }
        } else {
            release::Owner::Ordinary {
                device,
                subdevice: gsp.static_info.internal_subdevice,
            }
        };

        // 3. Allocate engine class objects on the channel.
        let primary_token;
        let mut objects = primary::StartObjects::NEW;
        let mut num_siblings: u8 = 0;
        if route == nv_win_core::rmapi::ChannelEngine::Graphics {
            // The parent of each graphics object is the channel, one
            // level below its TSG (621.01 0x1405b3d26..0x1405b3d36).
            let (main, patch, main_ctx_va, patch_ctx_va, promoted) =
                unsafe { self.promote_gr_channel_ctx(gsp, bar0, va_idx, ch_idx, chan_h)? };
            let ch = &mut self.channels[ch_idx];
            ch.main_ctx_dma = main;
            ch.patch_ctx_dma = patch;
            ch.main_ctx_va = main_ctx_va;
            ch.patch_ctx_va = patch_ctx_va;
            if !promoted {
                return None;
            }
            let mut gr = GrObjects::default();
            let built = self.gr_objects(gsp, bar0, chan_h, GrRole::Graphics, ch_idx, &mut gr);
            let ch = &mut self.channels[ch_idx];
            ch.compute_handle = gr.compute;
            ch.gr3d_handle = gr.threed;
            ch.i2m_handle = gr.inline;
            ch.twod_handle = gr.twod;
            ch.copy_handle = gr.copy;
            built?;
            self.bind_gr_channel(gsp, bar0, va_idx, chan_h, main_ctx_va, patch_ctx_va)?;
            unsafe { self.bind_gr_zcull(gsp, bar0, va_idx, ch_idx, chan_h) };
            // 140e0f091..af: complete primary setup before v168.
            primary_token = Self::submit_token(gsp, bar0, chan_h);
            if primary_token.is_some() && members != 0 {
                num_siblings = unsafe {
                    self.alloc_gr0_siblings(
                        gsp,
                        bar0,
                        va_idx,
                        ch_idx,
                        tsg_h,
                        main_ctx_va,
                        patch_ctx_va,
                        members,
                    )
                };
            }
        } else if service.is_some() && !self.vaspaces[va_idx].paging.software(chan_h, &mut objects)
        {
            // Preserve the channel and any created child for reverse teardown.
            self.channels[ch_idx].software_handle = objects.software;
            return None;
        } else {
            let h_ce = self.alloc_rm_handle();
            zero_slice(&mut self.rpc_buf[..0x08]);
            // NVB0B5_ALLOCATION_PARAMETERS: version 1 and the descriptor engine
            self.rpc_buf[0x00..0x04].copy_from_slice(&1u32.to_le_bytes());
            self.rpc_buf[0x04..0x08].copy_from_slice(&engine_type.to_le_bytes());
            let r_ce = gsp.forward_rm_alloc_live(
                bar0,
                client,
                chan_h,
                h_ce,
                CLASS_BLACKWELL_DMA_COPY_B,
                &mut self.rpc_buf[..0x08],
            );
            let ch = &mut self.channels[ch_idx];
            ch.software_handle = objects.software;
            if r_ce != AllocReceipt::Accepted {
                klog::record(
                    b"GrObjErr",
                    u64::from(chan_h),
                    u64::from(CLASS_BLACKWELL_DMA_COPY_B),
                    u64::from(engine_type),
                    u64::from(r_ce.status().0),
                );
                if matches!(r_ce, AllocReceipt::Unresolved(_)) {
                    ch.copy_handle = h_ce;
                    ch.owner = release::Owner::Unresolved;
                } else if self.vaspaces[va_idx].paging.rollback(chan_h, &mut objects) {
                    ch.software_handle = 0;
                    ch.rollback_start(gsp, bar0, self.vaspaces[va_idx].private[ch_idx].as_mut());
                }
                return None;
            }
            ch.copy_handle = h_ce;
            primary_token = if service.is_none()
                || self.vaspaces[va_idx]
                    .paging
                    .copy(chan_h, h_ce, &mut objects)
            {
                Self::submit_token(gsp, bar0, chan_h)
            } else {
                None
            };
        }

        // A partial construction must never schedule. Keep the owner
        // reachable for teardown while RM could still hold references.
        let complete = route != nv_win_core::rmapi::ChannelEngine::Graphics
            || u32::from(num_siblings) == members.count_ones();
        let ch = &mut self.channels[ch_idx];
        ch.ready = false;
        ch.work_submit_token = primary_token.unwrap_or(0);
        ch.num_siblings = num_siblings;

        // 14197F960 calls E30480 before 1982310. Resolve the registered
        // views and seed tracking before the group can start. The cold
        // producer stays owned but unavailable if direct enable fails.
        let provisioned = primary_token.is_some() && complete;
        if provisioned && service.is_some() {
            let va = &self.vaspaces[va_idx];
            let view = va.paging.get(client, va_h)?;
            unsafe { view.attach(ch, va.paging_backing.get()?).ok()? };
        }
        let enabled = provisioned && Self::enable_group(gsp, bar0, chan_h, tsg_h, node_ordinal);
        if service.is_some() {
            if !enabled {
                return None;
            }
            flush_tlb_gb202(bar0);
            ch.start_service(bar0, engine_type, objects).ok()?;
            ch.ready = true;
            gsp.drain_events_to_klog(bar0);
            return Some(ch_idx);
        }
        ch.ready = enabled;
        if ch.ready {
            // Pre-bind standard NVIDIA WDDM subchannels via SET_OBJECT (method 0x0000) in the
            // reserved init slot of fence_pb_dma (+0xF80, 128 B), then run the 0x55aa WFI self-test.
            // Windows nvcuda64.dll assumes subchannels are pre-bound by KMD:
            //   subch 0 = 3D (0xce97), subch 1 = COMPUTE (0xcec0), subch 2 = I2M (0xa140),
            //   subch 3 = 2D (0x902d), subch 4 = COPY (0xcab5).
            let mut init_gp = [0u64; 1];
            let mut init_cnt = 0usize;
            if let Some(ref mut fpb) = self.channels[ch_idx].fence_pb_dma {
                const INIT_OFF: usize = 0x1_E800;
                let p = unsafe { fpb.as_mut_ptr().add(INIT_OFF).cast::<u32>() };
                let mut nw = 0usize;
                let mut push_set_obj = |subch: u32, class_id: u32| {
                    let hdr = 0x2001_0000u32 | ((subch & 7) << 13);
                    unsafe {
                        ptr::write_volatile(p.add(nw), hdr);
                        ptr::write_volatile(p.add(nw + 1), class_id);
                    }
                    nw += 2;
                };
                if self.channels[ch_idx].gr3d_handle != 0 {
                    push_set_obj(0, CLASS_BLACKWELL_B);
                }
                if self.channels[ch_idx].compute_handle != 0 {
                    push_set_obj(1, CLASS_BLACKWELL_COMPUTE_B);
                }
                if self.channels[ch_idx].i2m_handle != 0 {
                    push_set_obj(2, CLASS_BLACKWELL_INLINE_TO_MEMORY);
                }
                if self.channels[ch_idx].twod_handle != 0 {
                    push_set_obj(3, CLASS_FERMI_TWOD_A);
                }
                if self.channels[ch_idx].copy_handle != 0 {
                    push_set_obj(4, CLASS_BLACKWELL_DMA_COPY_B);
                }
                if nw > 0 {
                    fence(Ordering::SeqCst);
                    let init_va = self.channels[ch_idx].fence_pb_va + (INIT_OFF as u64);
                    if let Ok(gp) = GpEntry::encode(
                        HostFormat::Hopper { segment_base: 0 },
                        init_va,
                        (nw * 4) as u32,
                        false,
                    ) {
                        init_gp[0] = gp.0;
                        init_cnt = 1;
                    }
                }
            }
            flush_tlb_gb202(bar0);
            // Initialize sem_dma = 0 BEFORE ringing init_gp (SET_OBJECT) so hardware FIFO order
            // binds all subchannels before user fence_id=1 without any 0x55aa sentinel race or
            // 100ms blocking spin inside SubmitCommandVirtual.
            if let Some(ref mut sem) = self.channels[ch_idx].sem_dma {
                let p = sem.as_mut_ptr();
                unsafe { ptr::write_volatile(p.cast::<u64>(), 0) };
                fence(Ordering::SeqCst);
                self.channels[ch_idx].submitted_fence.clear();
                self.channels[ch_idx].notified_fence.clear();
                self.channels[ch_idx]
                    .pending_sib_mask
                    .store(0, Ordering::Release);
                self.channels[ch_idx]
                    .hung_logged
                    .store(0, Ordering::Release);
                self.channels[ch_idx]
                    .sem_cpu_va
                    .store(p as u64, Ordering::Release);
                self.active_channel_mask
                    .fetch_or(1u64 << ch_idx, Ordering::Release);
            }
            if init_cnt > 0 {
                let ch = &mut self.channels[ch_idx];
                if let (Some(ref mut gpfifo), Some(ref mut userd)) =
                    (ch.gpfifo_dma.as_mut(), ch.userd_dma.as_mut())
                {
                    let gp_ptr = gpfifo.as_mut_ptr().cast::<u64>();
                    let mut put = ch.gp_put;
                    for &e in &init_gp[..init_cnt] {
                        unsafe { ptr::write_volatile(gp_ptr.add((put & GPFIFO_MASK) as usize), e) };
                        put = (put + 1) & GPFIFO_MASK;
                    }
                    ch.gp_put = put;
                    fence(Ordering::SeqCst);
                    unsafe {
                        ptr::write_volatile(
                            userd.as_mut_ptr().add(USERD_GP_PUT as usize).cast::<u32>(),
                            put,
                        );
                    }
                    fence(Ordering::SeqCst);
                    bar0.write32(NV_VIRTUAL_FUNCTION_DOORBELL_BAR0, ch.work_submit_token);
                }
            }
            gsp.drain_events_to_klog(bar0);
            if num_siblings > 0 && !unsafe { self.init_gr0_siblings(bar0, ch_idx, num_siblings) } {
                // Keep channel backing pinned until the context teardown.
                self.channels[ch_idx].ready = false;
                return None;
            }
            Some(ch_idx)
        } else {
            None
        }
    }

    /// Finds the active `HwChannel` index for `context_handle`.
    pub fn find_channel(&self, context_handle: u32) -> Option<usize> {
        for i in 0..MAX_HW_CHANNELS {
            if self.channels[i].in_use
                && self.channels[i].ready
                && self.channels[i].context_handle == context_handle
            {
                return Some(i);
            }
        }
        None
    }

    /// Enqueues pre-encoded 64-bit Blackwell GPFIFO entries onto channel `ch_idx`, appends a
    /// 64-bit WFI semaphore release + `NON_STALL_INTERRUPT`, rings BAR0 `0x00BB_0090`, and
    /// waits (up to `timeout_us`) for the RTX 5090 to write `fence_id` to `sem_dma`.
    #[inline(never)]
    pub unsafe fn submit_and_wait(
        &mut self,
        bar0: &mut MappedBar0,
        ch_idx: usize,
        entries: &[u64],
        fence_id: u32,
        timeout_us: u64,
    ) -> (u64, u32, u64) {
        if self.channels[ch_idx].primary_bound() {
            return (0, 0, 0);
        }
        let ch = &mut self.channels[ch_idx];
        let (Some(ref mut gpfifo), Some(ref mut fence_pb), Some(ref mut userd), Some(ref sem)) = (
            ch.gpfifo_dma.as_mut(),
            ch.fence_pb_dma.as_mut(),
            ch.userd_dma.as_mut(),
            ch.sem_dma.as_ref(),
        ) else {
            return (0, 0, 0);
        };

        let gp_ptr = gpfifo.as_mut_ptr().cast::<u64>();
        let mut put = ch.gp_put;
        for &e in entries {
            if e != 0 {
                unsafe { ptr::write_volatile(gp_ptr.add((put & GPFIFO_MASK) as usize), e) };
                put = (put + 1) & GPFIFO_MASK;
            }
        }

        // GP progress release, OS fence release and non-stall interrupt.
        let slot_off = gp_completion_offset(fence_id);
        let pb_ptr = unsafe { progress_before_completion(fence_pb, slot_off, ch.fence_pb_va, put) };
        unsafe {
            ptr::write_volatile(pb_ptr.add(0), 0x2005_0017);
            ptr::write_volatile(pb_ptr.add(1), ch.sem_va as u32);
            ptr::write_volatile(pb_ptr.add(2), (ch.sem_va >> 32) as u32);
            ptr::write_volatile(pb_ptr.add(3), fence_id);
            ptr::write_volatile(pb_ptr.add(4), 0);
            // Exact stock 32-bit RELEASE | WFI so sibling work completes before fence signals
            ptr::write_volatile(pb_ptr.add(5), 0x0010_0001);
            ptr::write_volatile(pb_ptr.add(6), 0x2001_0008);
            ptr::write_volatile(pb_ptr.add(7), 0);
        }

        let pb_va = ch.fence_pb_va + (slot_off as u64);
        if let Ok(gp_fence) =
            GpEntry::encode(HostFormat::Hopper { segment_base: 0 }, pb_va, 56, false)
        {
            unsafe { ptr::write_volatile(gp_ptr.add((put & GPFIFO_MASK) as usize), gp_fence.0) };
            put = (put + 1) & GPFIFO_MASK;
        }
        ch.gp_put = put;
        fence(Ordering::SeqCst);

        // Publish USERD.GPPut (+0x8c) and ring GB202 BAR0 doorbell (0x00BB_0090).
        unsafe {
            ptr::write_volatile(
                userd.as_mut_ptr().add(USERD_GP_PUT as usize).cast::<u32>(),
                put,
            );
        }
        fence(Ordering::SeqCst);
        bar0.write32(NV_VIRTUAL_FUNCTION_DOORBELL_BAR0, ch.work_submit_token);

        let start = now_us();
        let spin_dl = start.saturating_add(2_000);
        let dl = start.saturating_add(timeout_us);
        let sem_ptr = sem.as_ptr().cast::<u64>();
        let target = u64::from(fence_id);
        let mut cur_sem = unsafe { ptr::read_volatile(sem_ptr) };
        while cur_sem < target && now_us() < spin_dl {
            core::hint::spin_loop();
            cur_sem = unsafe { ptr::read_volatile(sem_ptr) };
        }
        while cur_sem < target && now_us() < dl {
            sleep_100us();
            cur_sem = unsafe { ptr::read_volatile(sem_ptr) };
        }
        let gp_get =
            unsafe { ptr::read_volatile(userd.as_ptr().add(USERD_GP_GET as usize).cast::<u32>()) };
        let gp_put_rd =
            unsafe { ptr::read_volatile(userd.as_ptr().add(USERD_GP_PUT as usize).cast::<u32>()) };
        let pb_get = unsafe { ptr::read_volatile(userd.as_ptr().add(0x44).cast::<u32>()) };
        let elapsed = now_us().saturating_sub(start);
        if cur_sem < target {
            klog::record(
                b"HwTout",
                u64::from(gp_get),
                u64::from(gp_put_rd),
                u64::from(pb_get),
                u64::from(ch.node_ordinal),
            );
        }
        (cur_sem, gp_get, elapsed)
    }

    /// Non-blocking submission with short fast-path spin (`fast_spin_us`).
    /// Returns `true` if hardware already completed `fence_id` (caller notifies immediately),
    /// or `false` if left pending for the background completion poller thread (preventing
    /// `GR0` <-> `COPY0` cross-channel scheduler deadlocks on `dxgmms2`).
    #[inline(never)]
    pub unsafe fn submit_async(
        &mut self,
        bar0: &mut MappedBar0,
        ch_idx: usize,
        entries: &[u64],
        fence_id: u32,
        engine_ordinal: u32,
        fast_spin_us: u64,
    ) -> bool {
        unsafe {
            self.submit_async_ex(
                bar0,
                ch_idx,
                entries,
                fence_id,
                engine_ordinal,
                fast_spin_us,
                true,
            )
        }
    }

    #[inline(never)]
    pub unsafe fn submit_async_ex(
        &mut self,
        bar0: &mut MappedBar0,
        ch_idx: usize,
        entries: &[u64],
        fence_id: u32,
        engine_ordinal: u32,
        fast_spin_us: u64,
        allow_subctx: bool,
    ) -> bool {
        if self.channels[ch_idx].primary_bound() {
            return false;
        }
        // Group GR0 entries by their 4 MiB subcontext pushbuffer ring (relative to subctx 0 ring base)
        // so wrapped/split multi-segment entries stay ordered on their own subcontext channel while
        // distinct subcontext rings (PB0..PB7) execute concurrently on sibling TSG channels.
        let use_subctx = allow_subctx
            && self.channels[ch_idx].node_ordinal == 0
            && self.channels[ch_idx].num_siblings > 0
            && !entries.is_empty();
        if use_subctx && self.channels[ch_idx].pb0_ring_base == 0 {
            // Subcontext 0 PB ring is 2 MiB-aligned (e.g. 0x2_0060_0000), followed by 4 MiB-strided
            // subcontexts 0..7 (0x2_0060_0000, 0x2_00a0_0000, ..., 0x2_0220_0000).
            let mut min_base = u64::MAX;
            for &e in entries {
                if e != 0 {
                    let va = e & 0x0000_00ff_ffe0_0000;
                    if va < min_base {
                        min_base = va;
                    }
                }
            }
            if min_base != u64::MAX {
                self.channels[ch_idx].pb0_ring_base = min_base;
            }
        }
        let ring_base = self.channels[ch_idx].pb0_ring_base;
        let num_sibs = (self.channels[ch_idx].num_siblings as usize).min(GP_PRODUCER);
        self.channels[ch_idx]
            .last_gp_count
            .store(entries.len() as u32, Ordering::Release);
        self.channels[ch_idx].last_gp0.store(
            if !entries.is_empty() { entries[0] } else { 0 },
            Ordering::Release,
        );
        self.channels[ch_idx].last_gp1.store(
            if entries.len() > 1 { entries[1] } else { 0 },
            Ordering::Release,
        );
        self.channels[ch_idx].last_gp2.store(
            if entries.len() > 2 { entries[2] } else { 0 },
            Ordering::Release,
        );

        // 1. Enqueue all slot-0 (primary) entries + WFI semaphore release and ring primary doorbell.
        self.channels[ch_idx].prepare_fence(fence_id);
        {
            let ch = &mut self.channels[ch_idx];
            let (Some(ref mut gpfifo), Some(ref mut fence_pb), Some(ref mut userd)) = (
                ch.gpfifo_dma.as_mut(),
                ch.fence_pb_dma.as_mut(),
                ch.userd_dma.as_mut(),
            ) else {
                return false;
            };
            let gp_ptr = gpfifo.as_mut_ptr().cast::<u64>();
            let mut put = ch.gp_put;
            for &e in entries {
                if e == 0 {
                    continue;
                }
                let is_primary = if use_subctx && ring_base != 0 {
                    let va = e & 0x0000_00ff_ffff_fffc;
                    let slot = (va.wrapping_sub(ring_base) >> 22) as usize;
                    slot == 0 || slot > num_sibs
                } else {
                    true
                };
                if is_primary {
                    unsafe { ptr::write_volatile(gp_ptr.add((put & GPFIFO_MASK) as usize), e) };
                    put = (put + 1) & GPFIFO_MASK;
                }
            }
            let slot_off = gp_completion_offset(fence_id);
            let pb_ptr =
                unsafe { progress_before_completion(fence_pb, slot_off, ch.fence_pb_va, put) };
            unsafe {
                ptr::write_volatile(pb_ptr.add(0), 0x2005_0017);
                ptr::write_volatile(pb_ptr.add(1), ch.sem_va as u32);
                ptr::write_volatile(pb_ptr.add(2), (ch.sem_va >> 32) as u32);
                ptr::write_volatile(pb_ptr.add(3), fence_id);
                ptr::write_volatile(pb_ptr.add(4), 0);
                ptr::write_volatile(pb_ptr.add(5), 0x0110_0001);
                ptr::write_volatile(pb_ptr.add(6), 0x2001_0008);
                ptr::write_volatile(pb_ptr.add(7), 0);
            }
            let pb_va = ch.fence_pb_va + (slot_off as u64);
            if let Ok(gp_fence) =
                GpEntry::encode(HostFormat::Hopper { segment_base: 0 }, pb_va, 56, false)
            {
                unsafe {
                    ptr::write_volatile(gp_ptr.add((put & GPFIFO_MASK) as usize), gp_fence.0)
                };
                put = (put + 1) & GPFIFO_MASK;
            }
            ch.gp_put = put;
            fence(Ordering::SeqCst);
            unsafe {
                ptr::write_volatile(
                    userd.as_mut_ptr().add(USERD_GP_PUT as usize).cast::<u32>(),
                    put,
                );
            }
            fence(Ordering::SeqCst);
            bar0.write32(NV_VIRTUAL_FUNCTION_DOORBELL_BAR0, ch.work_submit_token);
        }

        // 2. Enqueue sibling subcontext entries (slot 1..=num_sibs) onto their dedicated TSG sibling channels.
        if use_subctx && ring_base != 0 {
            let mut s = 0usize;
            while s < num_sibs {
                if self.channels[ch_idx].siblings[s].ready {
                    let mut bucket = [0u64; 8];
                    let mut bcnt = 0usize;
                    for &e in entries {
                        if e == 0 {
                            continue;
                        }
                        let va = e & 0x0000_00ff_ffff_fffc;
                        let slot = (va.wrapping_sub(ring_base) >> 22) as usize;
                        if slot == s + 1 && bcnt < bucket.len() {
                            bucket[bcnt] = e;
                            bcnt += 1;
                        }
                    }
                    if bcnt > 0 {
                        self.channels[ch_idx].siblings[s].arm_fence(fence_id);
                        unsafe {
                            self.ring_sibling_slice(
                                bar0,
                                ch_idx,
                                s,
                                &bucket[..bcnt],
                                fence_id,
                                None,
                                0,
                            );
                        }
                    }
                }
                s += 1;
            }
        }

        let start = now_us();
        let spin_dl = start.saturating_add(fast_spin_us);
        let ch = &self.channels[ch_idx];
        let sem_va = ch.sem_cpu_va.load(Ordering::Acquire);
        if sem_va == 0 {
            return false;
        }
        let all_done = || -> bool {
            let cur0 = unsafe { ptr::read_volatile(sem_va as *const u64) } as u32;
            if cur0.wrapping_sub(fence_id) >= 0x8000_0000 {
                return false;
            }
            let mut s = 0usize;
            while s < ch.siblings.len() {
                if let Some(target_s) = ch.siblings[s].submitted_fence.load(Ordering::Acquire) {
                    let sv = ch.siblings[s].sem_cpu_va.load(Ordering::Acquire);
                    if sv == 0 {
                        return false;
                    } else {
                        let cs = unsafe { ptr::read_volatile(sv as *const u64) } as u32;
                        if cs.wrapping_sub(target_s) >= 0x8000_0000 {
                            return false;
                        }
                    }
                }
                s += 1;
            }
            true
        };
        let mut done = all_done();
        while !done && now_us() < spin_dl {
            core::hint::spin_loop();
            done = all_done();
        }
        if done {
            for sib in &ch.siblings {
                if let Some(target_s) = sib.submitted_fence.load(Ordering::Acquire) {
                    let sv = sib.sem_cpu_va.load(Ordering::Acquire);
                    if sv != 0 {
                        let cs = unsafe { ptr::read_volatile(sv as *const u64) } as u32;
                        if cs.wrapping_sub(target_s) < 0x8000_0000 {
                            sib.submitted_fence.clear_if(target_s);
                        }
                    }
                }
            }
            ch.submitted_fence.store(fence_id, Ordering::Release);
            ch.notified_fence.store(fence_id, Ordering::Release);
            ch.stall_fence.store(0, Ordering::Release);
            ch.hung_logged.store(0, Ordering::Release);
            true
        } else {
            if ch
                .stall_fence
                .compare_exchange(0, fence_id, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                ch.stall_gp_count
                    .store(entries.len() as u32, Ordering::Release);
                ch.stall_gp0.store(
                    if !entries.is_empty() { entries[0] } else { 0 },
                    Ordering::Release,
                );
                ch.stall_gp1.store(
                    if entries.len() > 1 { entries[1] } else { 0 },
                    Ordering::Release,
                );
                ch.pending_since_us.store(start, Ordering::Release);
                ch.hung_logged.store(0, Ordering::Release);
            }
            ch.engine_ordinal.store(engine_ordinal, Ordering::Release);
            ch.submitted_fence.store(fence_id, Ordering::Release);
            false
        }
    }

    /// Withdraw a channel, then release children before their dependent DMA.
    ///
    /// # Safety
    /// Hold the same owner guard as the completion scan, or have exclusive
    /// access after joining the worker. No CPU reader may retain an address.
    #[inline(never)]
    pub unsafe fn destroy_channel(
        &mut self,
        mut gsp: Option<&mut GspRuntimeSession>,
        bar0: &mut MappedBar0,
        retained: u64,
        context_handle: u32,
    ) {
        for i in 0..MAX_HW_CHANNELS {
            if self.channels[i].in_use && self.channels[i].context_handle == context_handle {
                // The caller has already withdrawn this context's outstanding
                // records. Close lookup before any destructive operation.
                self.channels[i].ready = false;
                self.channels[i].primary = primary::Queue::Empty;
                // Disarm poller thread cleanly before freeing sem_dma / GSP channel state.
                self.active_channel_mask
                    .fetch_and(!(1u64 << i), Ordering::Release);
                self.channels[i].sem_cpu_va.store(0, Ordering::Release);
                self.channels[i].submitted_fence.clear();
                self.channels[i].notified_fence.clear();
                self.channels[i].stall_fence.store(0, Ordering::Release);
                self.channels[i].hung_logged.store(0, Ordering::Release);
                self.channels[i]
                    .pending_sib_mask
                    .store(0, Ordering::Release);
                for sib in &mut self.channels[i].siblings {
                    sib.sem_cpu_va.store(0, Ordering::Release);
                    sib.submitted_fence.clear();
                }
                // 140E007D5 withdraws the owner under synchronization.
                // The poller cannot outlive the guard. A failed RM release
                // retains all dependent DMA and the directory association.
                let vi = self.channels[i].vaspace_idx;
                let Some(va) = self.vaspaces.get_mut(vi) else {
                    return;
                };
                if !self.channels[i].release_objects(va, gsp.as_deref_mut(), bar0) {
                    return;
                }
                self.channels[i].retire_storage(va.private[i].as_mut());
                self.reclaim_directory(vi, retained, gsp.as_deref_mut(), bar0);
                break;
            }
        }
    }

    #[inline(never)]
    pub unsafe fn read_phys_u64(pa: u64, qidx: usize) -> u64 {
        if pa == 0 || (pa & 0xfff) != 0 {
            return 0;
        }
        let p = unsafe { crate::nt::MmMapIoSpaceEx(pa, 0x1000, crate::nt::PAGE_READWRITE) };
        if p.is_null() {
            return 0;
        }
        let v = unsafe { ptr::read_volatile(p.cast::<u64>().add(qidx)) };
        unsafe { crate::nt::MmUnmapIoSpace(p, 0x1000) };
        v
    }

    #[inline(never)]
    pub unsafe fn walk_va_to_pa(
        &self,
        ch_idx: usize,
        va: u64,
        bar1_pa: u64,
        bar1_size: u64,
    ) -> Result<(u64, u64), u32> {
        let va_i = self.channels[ch_idx].vaspace_idx;
        if va_i >= self.vaspaces.len() || !self.vaspaces[va_i].in_use {
            return Err(2);
        }
        let host_pa = |pa: u64, ap: u64| -> Option<u64> {
            match ap {
                2 | 3 => Some(pa),
                1 if bar1_pa != 0 && pa < bar1_size => Some(bar1_pa + pa),
                _ => None,
            }
        };
        let pd2_pa = self.vaspaces[va_i].root_pd2_pa;
        if pd2_pa == 0 {
            return Err(2);
        }
        let pd2_idx = ((va >> 38) & 0x1ff) as usize;
        let e2 = unsafe { Self::read_phys_u64(pd2_pa, pd2_idx) };
        let ap2 = (e2 >> 1) & 3;
        let pd1_pa = host_pa(e2 & 0x000f_ffff_ffff_f000, ap2).ok_or(3u32)?;

        let pd1_idx = ((va >> 29) & 0x1ff) as usize;
        let e1 = unsafe { Self::read_phys_u64(pd1_pa, pd1_idx) };
        let ap1 = (e1 >> 1) & 3;
        let pd0_pa = host_pa(e1 & 0x000f_ffff_ffff_f000, ap1).ok_or(4u32)?;

        let pd0_idx = ((va >> 21) & 0xff) as usize;
        let lo = unsafe { Self::read_phys_u64(pd0_pa, pd0_idx * 2) };
        let hi = unsafe { Self::read_phys_u64(pd0_pa, pd0_idx * 2 + 1) };
        if (lo & 1) != 0 {
            let ap = (lo >> 1) & 3;
            let pa = (lo & 0x000f_ffff_ffe0_0000) | (va & 0x1f_ffff);
            return Ok((pa, ap));
        }
        let hi_ap = (hi >> 1) & 3;
        if hi_ap != 0 {
            if let Some(pt_pa) = host_pa(hi & 0x000f_ffff_ffff_f000, hi_ap) {
                let pte_idx = ((va >> 12) & 0x1ff) as usize;
                let pte = unsafe { Self::read_phys_u64(pt_pa, pte_idx) };
                if (pte & 1) != 0 {
                    let ap = (pte >> 1) & 3;
                    let pa = (pte & 0x000f_ffff_ffff_f000) | (va & 0xfff);
                    return Ok((pa, ap));
                }
            }
        }
        let lo_ap = (lo >> 1) & 3;
        if lo_ap != 0 {
            if let Some(pt_pa) = host_pa(lo & 0x000f_ffff_ffff_f000, lo_ap) {
                let pte_idx = ((va >> 16) & 0x1f) as usize;
                let pte = unsafe { Self::read_phys_u64(pt_pa, pte_idx) };
                if (pte & 1) != 0 {
                    let ap = (pte >> 1) & 3;
                    let pa = (pte & 0x000f_ffff_ffff_0000) | (va & 0xffff);
                    return Ok((pa, ap));
                }
            }
        }
        Err(if hi_ap == 0 && lo_ap == 0 { 5 } else { 6 })
    }

    /// Stage GPU-resident lists in the reserved, unpublished region.
    /// There are no fallible GPU reads in the publication phase.
    #[inline(never)]
    unsafe fn stage_group(
        &mut self,
        id: usize,
        base: u64,
        main: u32,
        counts: &[u32],
        offsets: &[u32; GP_CHANNELS],
        setup: u32,
        wait: bool,
        fence_id: u32,
        bar1_pa: u64,
        bar1_size: u64,
    ) -> Option<u64> {
        let mut first = 0;
        let result = nv_win_core::wddm_state::stage_gp_pages(base, main, counts, offsets, |page| {
            let (pa, ap) = unsafe { self.walk_va_to_pa(id, page.va & !4095, bar1_pa, bar1_size) }?;
            let hpa = match ap {
                2 | 3 if pa != 0 => pa,
                1 if pa.checked_add(4096).is_some_and(|end| end <= bar1_size) && bar1_pa != 0 => {
                    bar1_pa.checked_add(pa).ok_or(7u32)?
                }
                _ => return Err(7),
            };
            let ch = &mut self.channels[id];
            let (gp, start, cap) = match page.route {
                GpRoute::Main => (&mut ch.gpfifo_dma, ch.gp_put + setup, GPFIFO_ENTRIES),
                GpRoute::Auxiliary(i) => {
                    let sib = &mut ch.siblings[i];
                    (&mut sib.gpfifo_dma, sib.gp_put, sibling_capacity(i))
                }
            };
            let ring = gp.as_mut().ok_or(8u32)?;
            if ring.size() < cap as usize * 8 {
                return Err(8);
            }
            let ptr = ring.as_mut_ptr().cast::<u64>();
            let pos = start + u32::from(wait) + page.dst;
            let map = unsafe { crate::nt::MmMapIoSpaceEx(hpa, 4096, crate::nt::PAGE_READWRITE) };
            if map.is_null() {
                return Err(9);
            }
            let src = unsafe { map.cast::<u64>().add(((page.va & 4095) / 8) as usize) };
            for k in 0..page.count {
                let word = unsafe { ptr::read_volatile(src.add(k as usize)) };
                if page.route == GpRoute::Main && page.dst == 0 && k == 0 {
                    first = word;
                }
                unsafe { ptr::write_volatile(ptr.add(((pos + k) & (cap - 1)) as usize), word) };
            }
            unsafe { crate::nt::MmUnmapIoSpace(map, 4096) };
            Ok(())
        });
        if let Err((page, why)) = result {
            let ch = &self.channels[id];
            let key = (u64::from(ch.context_handle) << 32) | u64::from(fence_id);
            if key != self.last_copy_failure {
                self.last_copy_failure = key;
                let slot = match page.route {
                    GpRoute::Main => 0,
                    GpRoute::Auxiliary(i) => i + 1,
                };
                let va = &self.vaspaces[ch.vaspace_idx];
                klog::record(
                    b"D3dMiss",
                    u64::from(ch.context_handle),
                    u64::from(fence_id),
                    (slot as u64) << 16 | u64::from(why),
                    u64::from(page.count),
                );
                klog::record(
                    b"D3dRoot",
                    u64::from(va.gsp_vaspace_handle),
                    ch.vaspace_idx as u64,
                    va.root_pd2_pa,
                    va.root_pd2_pa >> 32,
                );
                klog::record(
                    b"D3dPage",
                    page.va,
                    page.va >> 32,
                    u64::from(page.dst),
                    u64::from(main),
                );
            }
            return None;
        }
        Some(first)
    }

    /// Reserve all participating rings before advancing any PUT. The
    /// single consumer can retry the unchanged head if space is unavailable.
    #[inline(never)]
    /// Distinguishes transient ring/channel backpressure (`Busy`) from
    /// permanent per-submission defects (`Rejected`, such as oversize
    /// counts or an unconstructed sibling stream).
    pub unsafe fn group_readiness(
        &self,
        id: usize,
        fence_id: u32,
        main: u32,
        pre: usize,
        indexed: bool,
        counts: &[u32],
    ) -> Readiness {
        let ch = &self.channels[id];
        if ch.primary_bound() || counts.len() > GP_CHANNELS {
            return Readiness::Rejected;
        }
        if !ch.ready
            || ch.sem_cpu_va.load(Ordering::Acquire) == 0
            || ch.gpfifo_dma.is_none()
            || ch.userd_dma.is_none()
            || ch.work_submit_token == 0
            || ch.rm_client == 0
            || ch.chan_handle == 0
        {
            return Readiness::Busy;
        }
        let base = counts.first().copied().unwrap_or_default();
        let Some(required) = main
            .checked_add(base)
            .and_then(|n| n.checked_add(if indexed { 3 } else { pre as u32 + 1 }))
        else {
            return Readiness::Rejected;
        };
        let main_state = unsafe {
            ring_readiness(
                &ch.fence_pb_dma,
                ch.fence_pb_va,
                &ch.sem_dma,
                fence_id,
                GPFIFO_ENTRIES,
                ch.gp_put,
                required,
            )
        };
        if main_state != Readiness::Ready {
            return main_state;
        }
        for (i, sib) in ch.siblings.iter().enumerate() {
            let n = if indexed && i == GP_PRODUCER {
                pre as u32
            } else {
                counts.get(i + 1).copied().unwrap_or_default()
            };
            if n == 0 && !(indexed && i == GP_PRODUCER) {
                continue;
            }
            if !sib.ready
                || sib.sem_cpu_va.load(Ordering::Acquire) == 0
                || sib.chan_handle == 0
                || sib.work_submit_token == 0
                || sib.userd_dma.is_none()
                || sib.gpfifo_dma.is_none()
            {
                return Readiness::Rejected;
            }
            let sib_state = unsafe {
                ring_readiness(
                    &sib.fence_pb_dma,
                    sib.fence_pb_va,
                    &sib.sem_dma,
                    fence_id,
                    sibling_capacity(i),
                    sib.gp_put,
                    n.saturating_add(2),
                )
            };
            if sib_state != Readiness::Ready {
                return sib_state;
            }
        }
        Readiness::Ready
    }

    pub unsafe fn group_ready(
        &self,
        id: usize,
        fence_id: u32,
        main: u32,
        pre: usize,
        indexed: bool,
        counts: &[u32],
    ) -> bool {
        matches!(
            unsafe { self.group_readiness(id, fence_id, main, pre, indexed, counts) },
            Readiness::Ready
        )
    }

    /// Publish a host semaphore method on the selected ring. A consumer
    /// can wait on +0x20 without waiting for the UMD completion list.
    #[inline(never)]
    unsafe fn publish_group_sync(
        &mut self,
        bar0: &mut MappedBar0,
        ch_idx: usize,
        sync: GpSync,
        fence_id: u32,
        wait: bool,
    ) {
        let ch = &mut self.channels[ch_idx];
        let (pb, va, gp, put, userd, token, mask) = if wait {
            (
                &mut ch.fence_pb_dma,
                ch.fence_pb_va,
                &mut ch.gpfifo_dma,
                &mut ch.gp_put,
                &mut ch.userd_dma,
                ch.work_submit_token,
                GPFIFO_MASK,
            )
        } else {
            let p = &mut ch.siblings[GP_PRODUCER];
            (
                &mut p.fence_pb_dma,
                p.fence_pb_va,
                &mut p.gpfifo_dma,
                &mut p.gp_put,
                &mut p.userd_dma,
                p.work_submit_token,
                sibling_capacity(GP_PRODUCER) - 1,
            )
        };
        let (Some(pb), Some(gp), Some(userd)) = (pb, gp, userd) else {
            return;
        };
        let off = gp_sync_offset(fence_id);
        let Ok(word) = GpEntry::encode(
            HostFormat::Hopper { segment_base: 0 },
            va + off as u64,
            24,
            false,
        ) else {
            return;
        };
        let dst = unsafe { pb.as_mut_ptr().add(off).cast::<u32>() };
        for (i, v) in sync.words(wait).into_iter().enumerate() {
            unsafe { ptr::write_volatile(dst.add(i), v) };
        }
        unsafe {
            ptr::write_volatile(
                gp.as_mut_ptr().cast::<u64>().add((*put & mask) as usize),
                word.0,
            )
        };
        *put = (*put + 1) & mask;
        fence(Ordering::SeqCst);
        unsafe {
            ptr::write_volatile(
                userd.as_mut_ptr().add(USERD_GP_PUT as usize).cast::<u32>(),
                *put,
            )
        };
        fence(Ordering::SeqCst);
        bar0.write32(NV_VIRTUAL_FUNCTION_DOORBELL_BAR0, token);
    }

    /// Reads D3D12 GPFIFO entries from GPU memory and submits them in-order to the channel.
    /// Must be called at PASSIVE_LEVEL.
    #[inline(never)]
    pub unsafe fn submit_d3d_async(
        &mut self,
        bar0: &mut MappedBar0,
        ch_idx: usize,
        gp_va: u64,
        gp_count: u32,
        sub_n: usize,
        sub_counts: &[u32; GP_CHANNELS],
        sub_offsets: &[u32; GP_CHANNELS],
        pre_gp: &[u64],
        indexed: bool,
        sequence: u32,
        lane: usize,
        fence_id: u32,
        engine_ordinal: u32,
        bar1_pa: u64,
        bar1_size: u64,
        begin_issue: impl FnOnce() -> bool,
    ) -> Option<bool> {
        if self.channels[ch_idx].primary_bound() {
            return None;
        }
        let (prefix, setup) = split_gp_prefix(pre_gp, indexed);
        let lim = sub_n.min(GP_CHANNELS);
        let ch = &self.channels[ch_idx];
        let sync = if indexed {
            GpSync::producer(
                ch.siblings[GP_PRODUCER].fence_pb_va,
                sequence,
                self.last_producer[lane].identity(),
                ch.producer(true).identity(),
            )
        } else {
            None
        };
        let acquire = sync.filter(|s| s.acquire);
        // No descriptor can ever alias the completion producer. The
        // scheduler's prefix is still queued here, independent of main.
        let has_main = gp_count != 0 || (lim > 0 && sub_counts[0] != 0) || !setup.is_empty();
        if has_main || lim > 0 {
            flush_for_submit_gb202(bar0);
        }
        // GPFIFO entries include legitimate all-zero CA6F NOPs. Copy
        // the exact range once, into reserved slots beyond visible PUT.
        let staged_main = unsafe {
            self.stage_group(
                ch_idx,
                gp_va,
                gp_count,
                &sub_counts[..lim],
                sub_offsets,
                setup.len() as u32,
                acquire.is_some(),
                fence_id,
                bar1_pa,
                bar1_size,
            )?
        };
        // Staging can still fail or request a retry. From this point
        // forward the scheduler must retain issue ownership.
        if !begin_issue() {
            return None;
        }
        if let Some(gate) = sync {
            self.channels[ch_idx].siblings[GP_PRODUCER].arm_fence(fence_id);
            unsafe { self.publish_group_sync(bar0, ch_idx, gate, fence_id, false) };
        }
        let mut any_sib_rang = sync.is_some();
        for s in 1..lim {
            let Some(GpRoute::Auxiliary(sib_idx)) = descriptor_route(s) else {
                continue;
            };
            let sc = sub_counts[s];
            if sc > 0 {
                any_sib_rang = true;
                self.channels[ch_idx].siblings[sib_idx].arm_fence(fence_id);
                unsafe {
                    self.ring_sibling_slice(bar0, ch_idx, sib_idx, &[], fence_id, acquire, sc)
                };
            }
        }
        if let Some(gate) = acquire {
            if has_main {
                unsafe { self.publish_group_sync(bar0, ch_idx, gate, fence_id, true) };
            }
        }

        if (gp_va != 0 && has_main) || !setup.is_empty() || any_sib_rang {
            self.channels[ch_idx].prepare_fence(fence_id);
        }
        let prev_notified = self.channels[ch_idx]
            .notified_fence
            .load_raw(Ordering::Acquire);
        // In the owner, descriptor zero resolves to the base channel
        // (0x14198345e). Its range precedes the main range. Never fold
        // the producer into either one, regardless of list size.
        let prim_done = if gp_va != 0 && has_main {
            let gp_ptr = match self.channels[ch_idx].gpfifo_dma.as_mut() {
                Some(g) => g.as_mut_ptr().cast::<u64>(),
                None => return Some(false),
            };
            let mut put = self.channels[ch_idx].gp_put;
            let mut first_gp = 0;
            let mut total_n = 0usize;
            for &entry in setup {
                if first_gp == 0 {
                    first_gp = entry;
                }
                unsafe { ptr::write_volatile(gp_ptr.add((put & GPFIFO_MASK) as usize), entry) };
                put = (put + 1) & GPFIFO_MASK;
                total_n += 1;
            }
            let n = gp_count + sub_counts[..lim].first().copied().unwrap_or_default();
            if total_n == 0 {
                first_gp = staged_main;
            }
            total_n += n as usize;
            put = (put + n) & GPFIFO_MASK;
            {
                let ch = &mut self.channels[ch_idx];
                ch.last_gp_count.store(total_n as u32, Ordering::Release);
                ch.last_gp0.store(first_gp, Ordering::Release);
                let (Some(ref mut fence_pb), Some(ref mut userd)) =
                    (ch.fence_pb_dma.as_mut(), ch.userd_dma.as_mut())
                else {
                    return Some(false);
                };
                let slot_off = gp_completion_offset(fence_id);
                let pb_ptr =
                    unsafe { progress_before_completion(fence_pb, slot_off, ch.fence_pb_va, put) };
                unsafe {
                    ptr::write_volatile(pb_ptr.add(0), 0x2005_0017);
                    ptr::write_volatile(pb_ptr.add(1), ch.sem_va as u32);
                    ptr::write_volatile(pb_ptr.add(2), (ch.sem_va >> 32) as u32);
                    ptr::write_volatile(pb_ptr.add(3), fence_id);
                    ptr::write_volatile(pb_ptr.add(4), 0);
                    ptr::write_volatile(pb_ptr.add(5), 0x0110_0001);
                    ptr::write_volatile(pb_ptr.add(6), 0x2001_0008);
                    ptr::write_volatile(pb_ptr.add(7), 0);
                }
                let pb_va = ch.fence_pb_va + (slot_off as u64);
                if let Ok(gp_fence) =
                    GpEntry::encode(HostFormat::Hopper { segment_base: 0 }, pb_va, 56, false)
                {
                    unsafe {
                        ptr::write_volatile(gp_ptr.add((put & GPFIFO_MASK) as usize), gp_fence.0)
                    };
                    put = (put + 1) & GPFIFO_MASK;
                }
                ch.gp_put = put;
                fence(Ordering::SeqCst);
                unsafe {
                    ptr::write_volatile(
                        userd.as_mut_ptr().add(USERD_GP_PUT as usize).cast::<u32>(),
                        put,
                    );
                }
                fence(Ordering::SeqCst);
                bar0.write32(NV_VIRTUAL_FUNCTION_DOORBELL_BAR0, ch.work_submit_token);
                if ch
                    .stall_fence
                    .compare_exchange(0, fence_id, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    ch.stall_gp_count.store(total_n as u32, Ordering::Release);
                    ch.stall_gp0.store(first_gp, Ordering::Release);
                    ch.pending_since_us.store(now_us(), Ordering::Release);
                    ch.hung_logged.store(0, Ordering::Release);
                }
                ch.engine_ordinal.store(engine_ordinal, Ordering::Release);
                ch.submitted_fence.store(fence_id, Ordering::Release);
                false
            }
        } else {
            let ch = &self.channels[ch_idx];
            if setup.is_empty()
                && !any_sib_rang
                && ch.submitted_fence.load(Ordering::Acquire)
                    == ch.notified_fence.load(Ordering::Acquire)
            {
                return Some(true);
            }
            unsafe { self.submit_async_ex(bar0, ch_idx, setup, fence_id, engine_ordinal, 0, false) }
        };
        // The producer's waits depend on both preceding streams. Publish
        // its UMD list at final commit, then track its own WFI completion.
        if sync.is_some() {
            unsafe {
                self.ring_sibling_slice(bar0, ch_idx, GP_PRODUCER, prefix, fence_id, None, 0)
            };
        }
        if any_sib_rang && prim_done {
            self.channels[ch_idx]
                .notified_fence
                .store_raw(prev_notified, Ordering::Release);
        }
        Some(prim_done && !any_sib_rang)
    }

    /// Tears down live channels and VA spaces, then frees the manager.
    ///
    /// # Safety
    /// PASSIVE_LEVEL only. The manager must be exclusive, with all
    /// asynchronous access stopped and dxgkrnl callbacks still live.
    #[inline(never)]
    #[must_use]
    pub unsafe fn teardown_and_free(
        ptr: *mut Self,
        mut gsp: Option<&mut GspRuntimeSession>,
        bar0: &mut MappedBar0,
    ) -> bool {
        if ptr.is_null() {
            return true;
        }
        let mgr = unsafe { &mut *ptr };
        for i in 0..MAX_HW_CHANNELS {
            if mgr.channels[i].in_use {
                let h = mgr.channels[i].context_handle;
                unsafe { mgr.destroy_channel(gsp.as_deref_mut(), bar0, u64::MAX, h) };
            }
        }
        // Forced software retirement (1418B23D6) does not establish
        // that the last hardware user has gone. Preserve the tree.
        if mgr.channels.iter().any(|ch| ch.in_use) {
            return false;
        }
        for i in 0..MAX_HW_VASPACES {
            mgr.reclaim_directory(i, 0, gsp.as_deref_mut(), bar0);
        }
        if mgr.vaspaces.iter().any(|va| va.in_use) {
            return false;
        }
        // Includes detached ADL/MDL owners and adapter-wide GR storage.
        // Their destructors run at PASSIVE_LEVEL, outside the GSP lock.
        unsafe {
            ptr::drop_in_place(ptr);
            ExFreePoolWithTag(ptr.cast(), NVWIN_POOL_TAG);
        }
        true
    }
}
