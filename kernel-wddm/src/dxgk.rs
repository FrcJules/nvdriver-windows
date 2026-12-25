//! WDDM 3.3 display miniport DDI (`displib!DxgkInitialize` + `DRIVER_INITIALIZATION_DATA` + `DxgkDdi*`).
//!
//! All 56 wired `DRIVER_INITIALIZATION_DATA` callback offsets (`0x608` B, `Version = 0x11007`) and
//! `DxgkInitialize` IOCTL handshakes are verified via REA (`[A]`) against `621.47` `nvlddmkm.sys`
//! (`DriverEntry` `0x1461f00b0`, `0x1461f2e10`, `0x1461f3f70`, `displib!DxgkInitialize` `0x1400e2b1c`).

#[path = "dxgk/ahead.rs"]
mod ahead;
#[path = "dxgk/allocation.rs"]
mod allocation;
#[path = "dxgk/cuda_limit.rs"]
mod cuda_limit;
#[path = "dxgk/cuda_nodes.rs"]
mod cuda_nodes;
#[path = "dxgk/ended.rs"]
mod ended;
#[path = "dxgk/gpu_time.rs"]
mod gpu_time;
#[path = "dxgk/gsp_lock.rs"]
mod gsp_lock;
#[path = "dxgk/nodes.rs"]
mod nodes;
#[path = "dxgk/opening.rs"]
mod opening;
#[path = "dxgk/power.rs"]
mod power;
#[path = "dxgk/present.rs"]
mod present;
#[path = "dxgk/pstates.rs"]
mod pstates;
#[path = "dxgk/segments.rs"]
mod segments;
#[path = "dxgk/stats.rs"]
mod stats;
#[path = "dxgk/switch.rs"]
mod switch;
#[path = "dxgk/vidpn.rs"]
mod vidpn;
#[path = "dxgk/wake.rs"]
mod wake;

use crate::admin::{
    card_runs, card_stops, close_all_doors, close_door, hook_major_functions, open_door,
};
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
pub(crate) use gsp_lock::{GspLock, GspLockGuard};
use nodes::{raise, NODES};
use nv_win_core::gpu::submit_fence::{self, fence_after, raise_watermark};
use nv_win_core::gpu::taken_back::Place;
use stats::count;
pub(crate) use wake::Wake;

/// `STATUS_DEVICE_BUSY` (warning severity): returned when the GSP is busy for too long.
pub(crate) const STATUS_DEVICE_BUSY: NtStatusRaw = 0x8000_0011_u32 as i32;
use crate::gsp_session::{
    GspRuntimeSession, PERF_BOOST_CMD_BOOST_TO_MAX, PERF_BOOST_CUDA, PERF_BOOST_DURATION_INFINITE,
};
use crate::hw_exec::{HwExecManager, Room};
use crate::klog;
use crate::nt::{
    copy_from_user, copy_to_user, CmResourceList, DbgPrintEx, DeviceObject, DriverObject,
    ExAllocatePool2, ExFreePoolWithTag, FileObject, Handle, IoBuildDeviceIoControlRequest,
    IoGetDeviceObjectPointer, IoStatusBlock, IofCallDriver, KEvent, KeDelayExecutionThread,
    KeInitializeEvent, KeWaitForSingleObject, MmGetPhysicalAddress, NtStatusRaw,
    ObReferenceObjectByHandle, ObfDereferenceObject, PsCreateSystemThread, PsTerminateSystemThread,
    Pvoid, RtlInitUnicodeString, UnicodeString, ZwClose, DPFLTR_ERROR_LEVEL, DPFLTR_IHVVIDEO_ID,
    NVWIN_POOL_TAG, POOL_FLAG_NON_PAGED,
};
use crate::pci::{
    extract_all_bars_from_cm_resource_list, read_pci_cfg_snapshot, try_function_level_reset,
    write_pci_command, MappedBar0, PciCfgSnapshot,
};
use crate::sync::SpinLock;
use core::ffi::c_void;
use core::mem::{offset_of, size_of};
use nv_win_abi::wddm::PciResourceBar;
use nv_win_abi::wddm::{
    is_supported_dxgk_interface_version, QueryAdapterInfoType,
    DRIVER_INITIALIZATION_DATA_SIZE_WDDM3_3, DXGKDDI_INTERFACE_VERSION_WDDM2_0,
    IOCTL_DXGK_INITIALIZE_V1, IOCTL_DXGK_INITIALIZE_V2, NVL_ESC_STATUS_SUCCESS,
    UMDRIVERPRIVATE_COMPACT_SIZE, UMDRIVERPRIVATE_SIZE_582, UMDRIVERPRIVATE_SIZE_621,
};
use nv_win_abi::{NtStatus, NvStatus};
use nv_win_core::allocation::pool::PoolPages;
use nv_win_core::channels::{ChannelWish, JobInMemory, JobLists, JOB_LISTS};
use nv_win_core::gpu::board_info;
use nv_win_core::gpu::chip_arch::ArchFamily;
use nv_win_core::gpu::chip_arch::NV_PMC_BOOT_0;
use nv_win_core::gpu::clock_boost;
use nv_win_core::gpu::display::{DisplayEngine, DisplayMode};
use nv_win_core::gpu::pci_cfg;
use nv_win_core::gpu::GpuAdapter;
use nv_win_core::gpu::MmioAccess;
use nv_win_core::gpu::ProbedIdentity;
use nv_win_core::mmu::{wddm_leaf_entries, Aperture, Protection, Pte, Reservation};
use nv_win_core::rmapi::{
    dispatch_escape, fill_driver_caps_baseline, fill_gpu_mmu_caps, fill_node_metadata,
    fill_page_table_level_desc_ex, fill_query_segment4_header, fill_segment_descriptor4_at,
    fill_umdriver_private_with_vram, lists, load, private_facts, stock_answers, Caller, RmServer,
};
use nv_win_core::wddm_state::{publish_cuda_allocation, WddmState};

/// Kernel `dxgkrnl!DxgkInitialize` entry function returned by `\Device\DxgKrnl`
/// internal IOCTL `0x00230047` (or fallback `0x0023003F`).
type DxgkInitializeFn = unsafe extern "system" fn(
    *mut DriverObject,
    *const UnicodeString,
    *mut DriverInitializationData,
) -> NtStatusRaw;

/// WDK `DXGK_DEVICE_INFO` (`0x50` B) returned by `DxgkCbGetDeviceInformation` (`DXGKRNL_INTERFACE+0x18`).
#[repr(C)]
pub struct DxgkDeviceInfo {
    pub miniport_device_context: Pvoid,
    pub physical_device_object: *mut DeviceObject,
    pub device_registry_path: UnicodeString,
    pub translated_resource_list: *const CmResourceList,
    pub system_memory_size: u64,
    pub highest_physical_address: u64,
    pub agp_aperture_base: u64,
    pub agp_aperture_size: usize,
    pub docking_state: u32,
    pub _pad: u32,
}

/// Exact x64 WDK `DXGKARGCB_NOTIFY_INTERRUPT_DATA` (`d3dkmddi.h:1009`) for `DxgkCbNotifyInterrupt`.
/// Union arm starts at `+0x08` (8-byte aligned): `DmaCompleted` puts `SubmissionFenceId` at `+0x08`,
/// `NodeOrdinal` at `+0x0c`, and `EngineOrdinal` at `+0x10`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DxgkArgCbNotifyInterruptData {
    /// `DXGK_INTERRUPT_TYPE`: 1 = `DMA_COMPLETED`, 11 = `MONITORED_FENCE_SIGNALED`.
    pub interrupt_type: u32,
    pub _pad0: u32,
    pub submission_fence_id: u32,
    pub node_ordinal: u32,
    pub engine_ordinal: u32,
    pub _pad1: u32,
    /// The rest of the 64-byte union, then `Flags` and its padding.
    pub payload_tail: [u64; 7],
}

const _: () = {
    assert!(offset_of!(DxgkArgCbNotifyInterruptData, interrupt_type) == 0x00);
    assert!(offset_of!(DxgkArgCbNotifyInterruptData, submission_fence_id) == 0x08);
    assert!(offset_of!(DxgkArgCbNotifyInterruptData, node_ordinal) == 0x0c);
    assert!(offset_of!(DxgkArgCbNotifyInterruptData, engine_ordinal) == 0x10);
    assert!(offset_of!(DxgkArgCbNotifyInterruptData, payload_tail) == 0x18);
    assert!(size_of::<DxgkArgCbNotifyInterruptData>() == 0x50);
};

/// `DXGK_INTERRUPT_DMA_PAGE_FAULTED`: a packet failed. `dxgkrnl` takes the packets before it as completed, stops the
/// device it came from and hands `D3DKMTGetDeviceState` what follows here; the other devices go on.
const INTERRUPT_DMA_PAGE_FAULTED: u32 = 9;

/// `DXGK_FAULT_ERROR_CODE` of work that was lost: a general error, but none that has a name. With a code of this driver
/// `nvcuda64.dll` asks the shader units what went wrong, and waits on for ever when they know nothing.
const LOST_WORK: u32 = 2 << 1;
/// `ROBUST_CHANNEL_GR_EXCEPTION`, the one report of GSP-RM that the shader units can explain.
const SHADER_EXCEPTION: u32 = 13;
/// `ROBUST_CHANNEL_FIFO_ERROR_MMU_ERR_FLT`: a page fault, also when the address is 0.
const MEMORY_FAULT: u32 = 31;

/// `DmaPageFaulted` of `DXGKARGCB_NOTIFY_INTERRUPT_DATA` (d3dkmddi.h of the WDK, WDDM 2.0 and later).
fn page_fault_data(
    fence: u32,
    node: u32,
    engine: u32,
    fault: nv_win_core::gpu::submit_fence::Fault,
) -> DxgkArgCbNotifyInterruptData {
    // `DXGK_FAULT_ERROR_CODE`: 0 = page fault; with bit 0 the code above it is one of this driver.
    let code = if fault.address != 0 || fault.code == MEMORY_FAULT {
        0
    } else if fault.code == SHADER_EXCEPTION {
        SHADER_EXCEPTION << 1 | 1
    } else {
        LOST_WORK
    };
    DxgkArgCbNotifyInterruptData {
        interrupt_type: INTERRUPT_DMA_PAGE_FAULTED,
        _pad0: 0,
        submission_fence_id: fence, // +0x08 FaultedFenceId
        node_ordinal: 0,
        engine_ordinal: 0, // +0x10 FaultedPrimitiveAPISequenceNumber: unknown
        _pad1: 0,
        payload_tail: [
            0,                      // +0x18 FaultedPipelineStage, FaultedBindTableEntry: unknown
            u64::from(fault.write), // +0x20 PageFaultFlags
            fault.address,          // +0x28 FaultedVirtualAddress
            u64::from(engine) << 32 | u64::from(node), // +0x30 NodeOrdinal, EngineOrdinal
            u64::from(code) << 32,  // +0x38 PageTableLevel, FaultErrorCode
            0,                      // +0x40 FaultedProcessHandle: the fence names the packet
            0,
        ],
    }
}

/// Exact x64 WDDM `DXGKRNL_INTERFACE` (`dispmprt.h`) passed as arg 3 to `DxgkDdiStartDevice`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DxgkInterface {
    pub size: u32,
    pub version: u32,
    pub device_handle: Handle,
    /// `+0x10`: `DxgkCbEvalAcpiMethod`
    pub dxgk_cb_eval_acpi_method: Pvoid,
    /// `+0x18`: `DxgkCbGetDeviceInformation`
    pub dxgk_cb_get_device_information:
        Option<unsafe extern "system" fn(Handle, *mut DxgkDeviceInfo) -> NtStatusRaw>,
    /// `+0x20`: `DxgkCbIndicateChildStatus`
    pub dxgk_cb_indicate_child_status: Pvoid,
    /// `+0x28`: `DxgkCbMapMemory`
    pub dxgk_cb_map_memory: Pvoid,
    /// `+0x30`: `DxgkCbQueueDpc`
    pub dxgk_cb_queue_dpc: Option<unsafe extern "system" fn(Handle) -> u8>,
    /// `+0x38`: `DxgkCbQueryServices`
    pub dxgk_cb_query_services: Pvoid,
    /// `+0x40`: `DxgkCbReadDeviceSpace`
    pub dxgk_cb_read_device_space: Pvoid,
    /// `+0x48`: `DxgkCbSynchronizeExecution`
    pub dxgk_cb_synchronize_execution: Option<
        unsafe extern "system" fn(
            Handle,
            unsafe extern "system" fn(Pvoid) -> u8,
            Pvoid,
            u32,
            *mut u8,
        ) -> NtStatusRaw,
    >,
    /// `+0x50`: `DxgkCbUnmapMemory`
    pub dxgk_cb_unmap_memory: Pvoid,
    /// `+0x58`: `DxgkCbWriteDeviceSpace`
    pub dxgk_cb_write_device_space: Pvoid,
    /// `+0x60`: `DxgkCbIsDevicePresent`
    pub dxgk_cb_is_device_present: Pvoid,
    /// `+0x68..+0x78`: `GetHandleData`, `GetHandleParent`, `EnumHandleChildren`
    pub _reserved_68_80: [Pvoid; 3],
    /// `+0x80`: `DxgkCbNotifyInterrupt`
    pub dxgk_cb_notify_interrupt:
        Option<unsafe extern "system" fn(Handle, *const DxgkArgCbNotifyInterruptData)>,
    /// `+0x88`: `DxgkCbNotifyDpc`
    pub dxgk_cb_notify_dpc: Option<unsafe extern "system" fn(Handle)>,
    /// `+0x90`: `DxgkCbQueryVidPnInterface`
    pub dxgk_cb_query_vid_pn_interface: Pvoid,
    /// `+0x98`: `DxgkCbQueryMonitorInterface`
    pub dxgk_cb_query_monitor_interface: Pvoid,
}

const _: () = {
    assert!(offset_of!(DxgkInterface, device_handle) == 0x08);
    assert!(offset_of!(DxgkInterface, dxgk_cb_get_device_information) == 0x18);
    assert!(offset_of!(DxgkInterface, dxgk_cb_queue_dpc) == 0x30);
    assert!(offset_of!(DxgkInterface, dxgk_cb_synchronize_execution) == 0x48);
    assert!(offset_of!(DxgkInterface, dxgk_cb_notify_interrupt) == 0x80);
    assert!(offset_of!(DxgkInterface, dxgk_cb_notify_dpc) == 0x88);
    assert!(offset_of!(DxgkInterface, dxgk_cb_query_vid_pn_interface) == 0x90);
};

/// `DxgkCbReserveGpuVirtualAddressRange`.
type ReserveRange = unsafe extern "system" fn(Handle, *mut Reservation) -> NtStatusRaw;

impl DxgkInterface {
    /// It stands at +0x118, behind what this structure knows, since WDDM 2.0.
    ///
    /// # Safety
    /// `interface` as `DxgkDdiStartDevice` gets it.
    unsafe fn reserve_callback(interface: *const Self) -> Option<ReserveRange> {
        const AT: usize = 0x118;
        let (size, version) = unsafe { ((*interface).size, (*interface).version) };
        if version < nv_win_abi::wddm::DXGKDDI_INTERFACE_VERSION_WDDM2_0
            || (size as usize) < AT + size_of::<Pvoid>()
        {
            return None;
        }
        unsafe {
            interface
                .cast::<u8>()
                .add(AT)
                .cast::<Option<ReserveRange>>()
                .read_unaligned()
        }
    }

    pub const fn empty() -> Self {
        Self {
            size: 0,
            version: 0,
            device_handle: core::ptr::null_mut(),
            dxgk_cb_eval_acpi_method: core::ptr::null_mut(),
            dxgk_cb_get_device_information: None,
            dxgk_cb_indicate_child_status: core::ptr::null_mut(),
            dxgk_cb_map_memory: core::ptr::null_mut(),
            dxgk_cb_queue_dpc: None,
            dxgk_cb_query_services: core::ptr::null_mut(),
            dxgk_cb_read_device_space: core::ptr::null_mut(),
            dxgk_cb_synchronize_execution: None,
            dxgk_cb_unmap_memory: core::ptr::null_mut(),
            dxgk_cb_write_device_space: core::ptr::null_mut(),
            dxgk_cb_is_device_present: core::ptr::null_mut(),
            _reserved_68_80: [core::ptr::null_mut(); 3],
            dxgk_cb_notify_interrupt: None,
            dxgk_cb_notify_dpc: None,
            dxgk_cb_query_vid_pn_interface: core::ptr::null_mut(),
            dxgk_cb_query_monitor_interface: core::ptr::null_mut(),
        }
    }
}

/// Deferred D3D12 GPU submission handed from `DxgkDdiSubmitCommandVirtual` (DISPATCH_LEVEL)
/// to `hw_completion_poller` (PASSIVE_LEVEL) so GPU-resident GPFIFO arrays can be read safely.
#[repr(C)]
#[derive(Copy, Clone)]
pub struct PendingD3dSub {
    pub ch: u32,
    pub node_ord: u32,
    pub eng_ord: u32,
    pub fence_id: u32,
    /// Its entries stand in memory of the GPU: `job` says where, and `inline_gp` has those that come behind the first list.
    pub in_memory: bool,
    pub job: JobInMemory,
    /// The context had no channel yet, or jobs that waited for it (`opening`).
    pub waits: bool,
    /// `Nodes::turn` of its node when it came.
    pub turn: u32,
    /// GPFIFO entries that came with the submission itself (CUDA), for a job that waits for its channel, and how many of them
    /// each channel of the group gets (`JobLists::counts`, all 0 when the job does not say it).
    pub inline_n: u32,
    pub inline_lists: [u8; JOB_LISTS],
    pub inline_gp: [u64; 64],
}

impl PendingD3dSub {
    pub const fn zeroed() -> Self {
        Self {
            ch: 0,
            node_ord: 0,
            eng_ord: 0,
            fence_id: 0,
            in_memory: false,
            job: JobInMemory::NONE,
            waits: false,
            turn: 0,
            inline_n: 0,
            inline_lists: [0; JOB_LISTS],
            inline_gp: [0; 64],
        }
    }

    /// How many entries each channel of the group gets at most.
    fn counts(&self) -> [u32; JOB_LISTS] {
        if !self.in_memory {
            return inline_counts(&self.inline_lists, self.inline_n);
        }
        let mut counts = self.job.counts();
        counts[0] = counts[0].saturating_add(self.inline_n);
        counts
    }
}

/// How many of `n` entries that came with a job each channel of the group gets at most.
fn inline_counts(lists: &[u8; JOB_LISTS], n: u32) -> [u32; JOB_LISTS] {
    if *lists == [0; JOB_LISTS] {
        [n; JOB_LISTS]
    } else {
        lists.map(u32::from)
    }
}

/// Per-adapter kernel context allocated in NonPagedPool during `DxgkDdiAddDevice`.
#[repr(C)]
pub struct WddmAdapterContext {
    pub physical_device_object: *mut DeviceObject,
    pub dxgk_interface: DxgkInterface,
    pub state_lock: SpinLock,
    pub bar0_map: MappedBar0,
    pub adapter_luid: u64,
    pub bar1_pa: u64,
    pub bar1_size: u64,
    pub interrupts: crate::interrupts::Interrupts,
    /// Windows has given the card a message-signaled interrupt.
    pub message_interrupt: bool,
    /// Size of the local VRAM segment reported to VidMm (0 = not known yet: 30 GiB cap).
    pub vram_segment_size: u64,
    pub d3d_q: [PendingD3dSub; 64],
    pub d3d_q_head: AtomicU32,
    pub d3d_q_tail: AtomicU32,
    /// See `opening`. Guarded by `state_lock`.
    roots: opening::Roots,
    /// Jobs that wait for the channel of their context, or for room in its ring, oldest first. The completion poller only, but
    /// everybody may ask how many there are.
    waiting: [PendingD3dSub; 64],
    waiting_n: AtomicUsize,
    pub gsp_session: *mut GspRuntimeSession,
    pub hw_exec: *mut HwExecManager,
    pub poller_thread: Pvoid,
    pub poller_stop: AtomicU32,
    /// `gsp_session`, `rm_server` and the calls of `hw_exec` to GSP-RM. Such a call waits for its answer, so this lock is taken
    /// below DISPATCH_LEVEL only, and never inside of `state_lock`: threads that waited for it at DISPATCH_LEVEL ended in bug
    /// check 0x133 on an RTX 5090.
    pub(crate) gsp_lock: GspLock,
    /// When GSP-RM was last asked for its highest clocks (`qpc_us`), and how often so far. The owner of `gsp_lock` writes them.
    boosted_us: AtomicU64,
    boosts: AtomicU32,
    /// Whether CUDA programs want its limit of the clocks. The owner of `gsp_lock` counts.
    cuda_limit: nv_win_core::rmapi::cuda_limit::CudaLimit,
    /// When the clocks were read last ([`read_clocks`]).
    clocks_us: AtomicU64,
    pub last_completed_fence: [AtomicU32; NODES],
    pub adapter: GpuAdapter,
    pub rm_server: RmServer,
    pub wddm_state: WddmState,
    pub display: DisplayEngine,
    /// The monitors of the card.
    screens: vidpn::Place,
    late_callbacks: [(usize, Pvoid); 2],
    /// What the memory system can do with surfaces, read once per start.
    surface_memory: allocation::Memory,
    handles: allocation::Handles,
    reserve_range: Option<ReserveRange>,
    nodes: nodes::Nodes,
    stats: stats::Stats,
    /// What it shares with its channels.
    shared: crate::hw_exec::Shared,
    /// See [`crate::hw_exec::join_cards`].
    joined: bool,
    /// Only on GB202: the others fill with the copy engine.
    fills: Option<crate::paging_fill::Fills>,
    stuck: [StuckWatch; crate::hw_exec::MAX_HW_CHANNELS],
    segments: segments::Segments,
    /// Bytes of the allocations that are in video memory now.
    resident: AtomicU64,
    /// Which programs use the nodes for CUDA.
    cuda: cuda_nodes::Users,
    /// The system paging context's handle (its channel runs paging buffers submitted with no hContext).
    paging_ctx: AtomicU32,
    resets: Resets,
    /// Status of the startup clock boost, reported by "BoostSum": 1 once requested, and the NV status.
    boost: [AtomicU32; 2],
    /// Threads of `ended`, of `opening`, of `ahead` and of `switch` that are at work for this card.
    threads: AtomicU32,
    /// 1 while a thread brings programs back to the card (`switch`).
    returning: AtomicU32,
    sleep: power::Sleep,
}

/// Adapter resets (`DxgkDdiResetFromTimeout`) since the card was added, and what the last one did.
/// Reported by [`log_status_summary`] at the end of every live klog read, so it can never scroll
/// out of the ring.
struct Resets {
    count: AtomicU32,
    last_hung: AtomicU32,
    last_rebuilt: AtomicU32,
}

/// NonPagedPool wrapper handed back to `dxgkrnl` as `hDevice` from `DxgkDdiCreateDevice`.
#[repr(C)]
struct WddmDeviceWrapper {
    adapter: *mut WddmAdapterContext,
    handle: u32,
    /// 1 when an RM question came through it: a client may have been made with it.
    asked_rm: AtomicU32,
    cuda_limit: nv_win_core::rmapi::cuda_limit::Wishes,
}

/// NonPagedPool wrapper handed back to `dxgkrnl` as `hContext` from `DxgkDdiCreateContext`.
#[repr(C)]
struct WddmContextWrapper {
    adapter: *mut WddmAdapterContext,
    handle: u32,
    node_ordinal: u32,
    /// The program that made it.
    process: u64,
    /// Its channel is made with the first job.
    lazy: bool,
    wish: ChannelWish,
}

/// NonPagedPool wrapper handed back to `dxgkrnl` as `hKmdProcess` from `DxgkDdiCreateProcess`.
#[repr(C)]
struct WddmProcessWrapper {
    adapter: *mut WddmAdapterContext,
    handle: u32,
}

/// NonPagedPool wrapper handed back to `dxgkrnl` as `hHwQueue` from `DxgkDdiCreateHwQueue`.
#[repr(C)]
struct WddmHwQueueWrapper {
    adapter: *mut WddmAdapterContext,
    handle: u32,
}

/// Subset of WDDM `DXGK_START_INFO` handed to `DxgkDdiStartDevice`.
#[repr(C)]
pub struct DxgkStartInfo {
    pub required_dma_queue_entry: u32,
    pub adapter_guid: [u8; 16],
    pub adapter_luid_low: u32,
    pub adapter_luid_high: i32,
    pub flags: u32,
}

/// Exact WDDM `DXGKARG_ESCAPE` layout verified against `nvlddmkm.sys` (`0x140e4d14d..0x140e4d170`).
#[repr(C)]
pub struct DxgkArgEscape {
    pub h_device: Pvoid,
    pub flags: u32,
    pub _pad0: u32,
    pub private_driver_data: Pvoid,
    pub private_driver_data_size: u32,
    pub _pad1: u32,
    pub h_context: Pvoid,
    pub h_kmd_process_handle: Pvoid,
}

/// Exact WDDM `DXGKARG_QUERYADAPTERINFO` layout verified against `nvlddmkm.sys` (`0x141890de8..0x141890f85`).
#[repr(C)]
pub struct DxgkArgQueryAdapterInfo {
    pub r#type: u32,
    pub _pad0: u32,
    pub input_data: Pvoid,
    pub input_data_size: u32,
    pub _pad1: u32,
    pub output_data: Pvoid,
    pub output_data_size: u32,
    pub flags: u32,
    pub h_kmd_process_handle: Pvoid,
}

/// WDDM `DXGKARG_CREATEDEVICE` (`+0x00`: `hDevice` in/out, `+0x08`: `Flags`).
#[repr(C)]
pub struct DxgkArgCreateDevice {
    pub h_device: Pvoid,
    pub flags: u32,
    pub _pad: u32,
}

/// Exact WDK `DXGK_CONTEXTINFO` (`0x20` B, 4-byte aligned, starts at `+0x24` inside `DXGKARG_CREATECONTEXT`).
#[repr(C)]
pub struct DxgkContextInfo {
    pub dma_buffer_size: u32,
    pub dma_buffer_segment_set: u32,
    pub dma_buffer_private_data_size: u32,
    pub allocation_list_size: u32,
    pub patch_location_list_size: u32,
    pub reserved: u32,
    pub caps: u32,
    pub paging_companion_node_id: u32,
}

/// Exact WDK `DXGKARG_CREATECONTEXT` (`+0x00`: `hContext` in/out, `+0x08`: `NodeOrdinal`,
/// `+0x0c`: `EngineAffinity`, `+0x10`: `Flags`, `+0x18`: `pPrivateDriverData`,
/// `+0x20`: `PrivateDriverDataSize`, `+0x24`: `ContextInfo`).
#[repr(C)]
pub struct DxgkArgCreateContext {
    pub h_context: Pvoid,
    pub node_ordinal: u32,
    pub engine_affinity: u32,
    pub flags: u32,
    pub _pad: u32,
    pub private_driver_data: Pvoid,
    pub private_driver_data_size: u32,
    pub context_info: DxgkContextInfo,
    pub _pad_tail: u32,
}

const _: () = {
    assert!(core::mem::offset_of!(DxgkArgCreateContext, private_driver_data) == 0x18);
    assert!(core::mem::offset_of!(DxgkArgCreateContext, private_driver_data_size) == 0x20);
    assert!(core::mem::offset_of!(DxgkArgCreateContext, context_info) == 0x24);
    assert!(size_of::<DxgkContextInfo>() == 0x20);
    assert!(size_of::<DxgkArgCreateContext>() == 0x48);
};

/// Exact x64 WDK `DXGKARG_SUBMITCOMMAND` (`d3dkmddi.h`, `0x60` B).
#[repr(C)]
pub struct DxgkArgSubmitCommand {
    pub h_context: Pvoid,
    pub dma_buffer_segment_id: u32,
    pub _pad0: u32,
    pub dma_buffer_physical_address: u64,
    pub dma_buffer_size: u32,
    pub dma_buffer_submission_start_offset: u32,
    pub dma_buffer_submission_end_offset: u32,
    pub _pad1: u32,
    pub dma_buffer_private_data: Pvoid,
    pub dma_buffer_private_data_size: u32,
    pub dma_buffer_private_data_start_offset: u32,
    pub dma_buffer_private_data_end_offset: u32,
    pub submission_fence_id: u32,
    pub vid_pn_source_id: u32,
    pub flip_interval: u32,
    pub flags: u32,
    pub engine_ordinal: u32,
    pub dma_buffer_virtual_address: u64,
    pub node_ordinal: u32,
    pub _pad2: u32,
}

const _: () = {
    assert!(offset_of!(DxgkArgSubmitCommand, dma_buffer_physical_address) == 0x10);
    assert!(offset_of!(DxgkArgSubmitCommand, dma_buffer_size) == 0x18);
    assert!(offset_of!(DxgkArgSubmitCommand, submission_fence_id) == 0x3c);
    assert!(offset_of!(DxgkArgSubmitCommand, engine_ordinal) == 0x4c);
    assert!(offset_of!(DxgkArgSubmitCommand, dma_buffer_virtual_address) == 0x50);
    assert!(offset_of!(DxgkArgSubmitCommand, node_ordinal) == 0x58);
};

/// Exact x64 WDK `DXGKARG_SUBMITCOMMANDVIRTUAL` (`d3dkmddi.h:5344`, `0x40` B).
#[repr(C)]
pub struct DxgkArgSubmitCommandVirtual {
    pub h_context: Pvoid,
    pub dma_buffer_virtual_address: u64,
    pub dma_buffer_size: u32,
    pub _pad0: u32,
    pub dma_buffer_private_data: Pvoid,
    pub dma_buffer_private_data_size: u32,
    pub dma_buffer_umd_private_data_size: u32,
    pub submission_fence_id: u32,
    pub vid_pn_source_id: u32,
    pub flip_interval: u32,
    pub flags: u32,
    pub engine_ordinal: u32,
    pub node_ordinal: u32,
}

const _: () = {
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, dma_buffer_private_data) == 0x18);
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, dma_buffer_private_data_size) == 0x20);
    assert!(
        offset_of!(
            DxgkArgSubmitCommandVirtual,
            dma_buffer_umd_private_data_size
        ) == 0x24
    );
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, submission_fence_id) == 0x28);
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, flags) == 0x34);
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, engine_ordinal) == 0x38);
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, node_ordinal) == 0x3c);
    assert!(size_of::<DxgkArgSubmitCommandVirtual>() == 0x40);
};

/// WDDM `DXGKARG_PREEMPTCOMMAND` subset (`+0x00`: `PreemptionFenceId`, `+0x04`: `NodeOrdinal`).
#[repr(C)]
pub struct DxgkArgPreemptCommand {
    pub preemption_fence_id: u32,
    pub node_ordinal: u32,
    pub engine_ordinal: u32,
    pub flags: u32,
}

/// WDDM `DXGK_CHILD_STATUS` subset (`+0x00`: `Type`, `+0x04`: `ChildUid`, `+0x08`: `HotPlug.Connected`).
#[repr(C)]
pub struct DxgkChildStatus {
    pub r#type: u32,
    pub child_uid: u32,
    pub value: u8,
    pub _pad: [u8; 7],
}

/// WDDM `DXGK_DEVICE_DESCRIPTOR` (`+0x00`: `DescriptorOffset`, `+0x04`: `DescriptorLength`, `+0x08`: `DescriptorBuffer`).
#[repr(C)]
pub struct DxgkDeviceDescriptor {
    pub descriptor_offset: u32,
    pub descriptor_length: u32,
    pub descriptor_buffer: Pvoid,
}

/// WDDM `DXGKARG_ISSUPPORTEDVIDPN` (`+0x00`: `hDesiredVidPn`, `+0x08`: `IsVidPnSupported`).
#[repr(C)]
pub struct DxgkArgIsSupportedVidPn {
    pub h_desired_vid_pn: Pvoid,
    pub is_vid_pn_supported: u8,
    pub _pad: [u8; 7],
}

/// WDDM `DXGKARG_SETVIDPNSOURCEADDRESS` (`+0x00`: `VidPnSourceId`, `+0x04`: `PrimarySegment`, `+0x08`: `PrimaryAddress`).
#[repr(C)]
pub struct DxgkArgSetVidPnSourceAddress {
    pub vid_pn_source_id: u32,
    pub primary_segment: u32,
    pub primary_address: u64,
    pub h_allocation: Pvoid,
    pub context_count: u32,
    pub _pad: u32,
}

/// WDDM `DXGKARG_SETVIDPNSOURCEVISIBILITY` (`+0x00`: `VidPnSourceId`, `+0x04`: `Visible`).
#[repr(C)]
pub struct DxgkArgSetVidPnSourceVisibility {
    pub vid_pn_source_id: u32,
    pub visible: u8,
    pub _pad: [u8; 3],
}

/// WDDM `DXGKARG_GETSCANLINE` (`+0x00`: `VidPnTargetId`, `+0x04`: `InVerticalBlank`, `+0x08`: `ScanLine`).
#[repr(C)]
pub struct DxgkArgGetScanLine {
    pub vid_pn_target_id: u32,
    pub in_vertical_blank: u8,
    pub _pad: [u8; 3],
    pub scan_line: u32,
}

/// WDDM `DXGKARG_CONTROLINTERRUPT2` (`+0x00`: `InterruptType`, `+0x04`: `InterruptState`).
/// Passed **by value** (8 bytes in `RDX` on x64) to `DXGKDDI_CONTROLINTERRUPT2`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DxgkArgControlInterrupt2 {
    pub interrupt_type: u32,
    pub interrupt_state: u32,
}

const _: () = assert!(core::mem::size_of::<DxgkArgControlInterrupt2>() == 8);

/// WDDM `DXGKARG_CONTROLINTERRUPT3` (`+0x00`: `InterruptType`, `+0x04`: `InterruptState`, `+0x08`: `VidPnSourceId`).
#[repr(C)]
pub struct DxgkArgControlInterrupt3 {
    pub interrupt_type: u32,
    pub interrupt_state: u32,
    pub vid_pn_source_id: u32,
}

/// WDDM `DXGKARG_SETVIDPNSOURCEADDRESSWITHMULTIPLANEOVERLAY3` header subset.
#[repr(C)]
pub struct DxgkArgSetVidPnSourceAddressMpo3 {
    pub vid_pn_source_id: u32,
    pub input_flags: u32,
    pub output_flags: u32,
    pub plane_count: u32,
    pub planes: *const *mut Pvoid,
    /// `DXGK_MULTIPLANE_OVERLAY_POST_COMPOSITION`, or null.
    pub after: *const vidpn::Finish,
}

/// WDDM `DXGKARG_CREATEPROCESS` (`+0x00`: `hDxgkProcess`, `+0x08`: `hKmdProcess` out, `+0x10`: `Flags`).
#[repr(C)]
pub struct DxgkArgCreateProcess {
    pub h_dxgk_process: Pvoid,
    pub h_kmd_process: Pvoid,
    pub flags: u32,
    pub _pad: u32,
}

/// WDDM `DXGKARG_GETROOTPAGETABLESIZE` (`+0x00`: `NumberOfPte` in/out, `+0x04`: `PhysicalAdapterIndex`).
#[repr(C)]
pub struct DxgkArgGetRootPageTableSize {
    pub number_of_pte: u32,
    pub physical_adapter_index: u32,
}

/// WDDM `DXGKARG_SETROOTPAGETABLE` (`+0x00`: `hContext`, `+0x08`: `Address` phys/segment, `+0x18`: `NumEntries`).
#[repr(C)]
pub struct DxgkArgSetRootPageTable {
    pub h_context: Pvoid,
    pub segment_id: u32,
    pub _pad0: u32,
    pub segment_offset: u64,
    pub num_entries: u32,
    pub _pad1: u32,
}

/// WDDM `DXGKARG_MAPCPUHOSTAPERTURE` (`+0x00`: `hAllocation`, `+0x08`: `SegmentId`, `+0x10`: `NumberOfPages`, `+0x18`: `pPages`).
#[repr(C)]
pub struct DxgkArgMapCpuHostAperture {
    pub h_allocation: Pvoid,
    pub segment_id: u16,
    pub physical_adapter_index: u16,
    pub number_of_pages: u32,
    pub p_pages: *const u32,
    pub p_cpu_host_aperture_pages: *const u32,
}

/// WDDM `DXGKARG_UNMAPCPUHOSTAPERTURE` (`+0x00`: `NumberOfPages`, `+0x08`: `pCpuHostAperturePages`).
#[repr(C)]
pub struct DxgkArgUnmapCpuHostAperture {
    pub number_of_pages: u32,
    pub physical_adapter_index: u16,
    pub _pad: u16,
    pub p_cpu_host_aperture_pages: *const u32,
}

/// Exact x64 WDK `DXGK_ALLOCATIONINFO` (`0x58` B).
#[repr(C)]
pub struct DxgkAllocationInfo {
    pub p_private_driver_data: Pvoid,
    pub private_driver_data_size: u32,
    pub alignment: u32,
    pub size: usize,
    pub pitch_aligned_size: usize,
    pub hinted_bank: u32,
    pub preferred_segment: u32,
    pub supported_read_segment_set: u32,
    pub supported_write_segment_set: u32,
    pub eviction_segment_set: u32,
    pub physical_adapter_index: u32,
    pub h_allocation: Pvoid,
    pub flags: u32,
    pub _pad0: u32,
    pub p_allocation_usage_hint: Pvoid,
    pub allocation_priority: u32,
    pub flags2: u32,
}

const _: () = {
    assert!(core::mem::offset_of!(DxgkAllocationInfo, size) == 0x10);
    assert!(core::mem::offset_of!(DxgkAllocationInfo, preferred_segment) == 0x24);
    assert!(core::mem::offset_of!(DxgkAllocationInfo, supported_read_segment_set) == 0x28);
    assert!(core::mem::offset_of!(DxgkAllocationInfo, h_allocation) == 0x38);
    assert!(core::mem::offset_of!(DxgkAllocationInfo, flags) == 0x40);
    assert!(core::mem::offset_of!(DxgkAllocationInfo, allocation_priority) == 0x50);
    assert!(size_of::<DxgkAllocationInfo>() == 0x58);
};

/// Exact x64 WDK `DXGKARG_CREATEALLOCATION` (`0x28` B).
#[repr(C)]
pub struct DxgkArgCreateAllocation {
    pub private_driver_data: Pvoid,
    pub private_driver_data_size: u32,
    pub num_allocations: u32,
    pub p_allocation_info: *mut DxgkAllocationInfo,
    pub h_resource: Pvoid,
    pub flags: u32,
    pub _pad: u32,
}

/// Exact x64 WDK `DXGKARG_DESTROYALLOCATION` (`0x20` B).
#[repr(C)]
pub struct DxgkArgDestroyAllocation {
    pub num_allocations: u32,
    pub _pad0: u32,
    pub p_allocation_list: *const Pvoid,
    pub h_resource: Pvoid,
    pub flags: u32,
    pub _pad1: u32,
}

/// Exact x64 WDK `DXGK_OPENALLOCATIONINFO` (`0x20` B).
#[repr(C)]
pub struct DxgkOpenAllocationInfo {
    pub h_allocation: u32,
    pub _pad0: u32,
    pub p_private_driver_data: Pvoid,
    pub private_driver_data_size: u32,
    pub _pad1: u32,
    pub h_device_specific_allocation: Pvoid,
}

/// Exact x64 WDK `DXGKARG_OPENALLOCATION` prefix (`0x28` B).
#[repr(C)]
pub struct DxgkArgOpenAllocation {
    pub num_allocations: u32,
    pub _pad0: u32,
    pub p_open_allocation: *mut DxgkOpenAllocationInfo,
    pub p_private_driver_data: Pvoid,
    pub private_driver_size: u32,
    pub flags: u32,
}

const _: () = {
    assert!(core::mem::offset_of!(DxgkArgCreateAllocation, p_allocation_info) == 0x10);
    assert!(core::mem::offset_of!(DxgkArgDestroyAllocation, p_allocation_list) == 0x08);
    assert!(core::mem::offset_of!(DxgkOpenAllocationInfo, h_device_specific_allocation) == 0x18);
    assert!(size_of::<DxgkOpenAllocationInfo>() == 0x20);
};

/// WDDM `DXGKARG_DESCRIBEALLOCATION` subset (`+0x00`: `hAllocation`, `+0x08`: `Width`, `+0x0c`: `Height`, `+0x10`: `Format`).
#[repr(C)]
pub struct DxgkArgDescribeAllocation {
    pub h_allocation: Pvoid,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub multisample_method: [u32; 2],
    pub refresh_rate: [u32; 2],
    pub private_driver_format_attribute: u32,
    pub flags: u32,
    pub rotation: u32,
}

/// Exact x64 WDK `DXGK_PTE` (`0x10` B, `PageAddress` is byte-addressed PA/segment offset).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DxgkPte {
    pub flags: u64,
    pub page_address: u64,
}

/// Exact x64 WDK `DXGK_BUILDPAGINGBUFFER_UPDATEPAGETABLE` (`0x68` B, starts at `+0x28` of `DXGKARG_BUILDPAGINGBUFFER`).
#[repr(C)]
pub struct DxgkBuildPagingUpdatePageTable {
    pub page_table_level: u32,
    pub _pad0: u32,
    pub h_allocation: Pvoid,
    pub page_table_address_lo: u64, // CpuVirtual / GpuVirtual / GpuPhysical.SegmentId
    pub page_table_address_hi: u64, // GpuPhysical.SegmentOffset
    pub p_page_table_entries: *const DxgkPte,
    pub start_index: u32,
    pub num_page_table_entries: u32,
    pub reserved0: u32,
    pub flags: u32,
    pub driver_protection: u64,
    pub allocation_offset_in_bytes: u64,
    pub h_process: Pvoid,
    pub update_mode: u32,
    pub _pad1: u32,
    pub p_page_table_entries_64kb: *const DxgkPte,
    pub first_pte_virtual_address: u64,
}

/// Exact x64 WDK `DXGK_BUILDPAGINGBUFFER_FLUSHTLB` (`0x28` B, starts at `+0x28`).
#[repr(C)]
pub struct DxgkBuildPagingFlushTlb {
    pub root_segment_id: u32,
    pub _pad0: u32,
    pub root_segment_offset: u64,
    pub h_process: Pvoid,
    pub start_virtual_address: u64,
    pub end_virtual_address: u64,
}

/// Exact x64 WDK `DXGK_BUILDPAGINGBUFFER_FILLVIRTUAL` (`0x28` B, starts at `+0x28`).
#[repr(C)]
pub struct DxgkBuildPagingFillVirtual {
    pub h_allocation: Pvoid,
    pub allocation_offset_in_bytes: u64,
    pub fill_size_in_bytes: u64,
    pub fill_pattern: u32,
    pub _pad0: u32,
    pub destination_virtual_address: u64,
}

/// Exact x64 WDK `DXGK_BUILDPAGINGBUFFER_TRANSFERVIRTUAL` (`0x40` B, starts at `+0x28`).
#[repr(C)]
pub struct DxgkBuildPagingTransferVirtual {
    pub h_allocation: Pvoid,
    pub allocation_offset_in_bytes: u64,
    pub transfer_size_in_bytes: u64,
    pub source_virtual_address: u64,
    pub destination_virtual_address: u64,
    pub source_page_table: u64,
    pub transfer_direction: u32,
    pub flags: u32,
    pub destination_page_table: u64,
}

/// Exact x64 WDK `DXGKARG_BUILDPAGINGBUFFER` (`0x140` B; union payload at `+0x28`, `0x100` B).
#[repr(C)]
pub struct DxgkArgBuildPagingBuffer {
    pub p_dma_buffer: Pvoid,
    pub dma_size: u32,
    pub _pad0: u32,
    pub p_dma_buffer_private_data: Pvoid,
    pub dma_buffer_private_data_size: u32,
    pub operation: u32,
    pub multipass_offset: u32,
    pub _pad1: u32,
    pub payload: [u64; 32],
    pub h_system_context: Pvoid,
    pub dma_buffer_gpu_va: u64,
    pub dma_buffer_write_offset: u32,
    pub _pad2: u32,
}

const _: () = {
    assert!(size_of::<DxgkPte>() == 0x10);
    assert!(offset_of!(DxgkArgBuildPagingBuffer, operation) == 0x1c);
    assert!(offset_of!(DxgkArgBuildPagingBuffer, payload) == 0x28);
    assert!(size_of::<DxgkArgBuildPagingBuffer>() == 0x140);
    assert!(offset_of!(DxgkBuildPagingUpdatePageTable, page_table_address_lo) == 0x10);
    assert!(offset_of!(DxgkBuildPagingUpdatePageTable, p_page_table_entries) == 0x20);
    assert!(offset_of!(DxgkBuildPagingUpdatePageTable, start_index) == 0x28);
    assert!(offset_of!(DxgkBuildPagingUpdatePageTable, flags) == 0x34);
    assert!(offset_of!(DxgkBuildPagingUpdatePageTable, h_process) == 0x48);
    assert!(offset_of!(DxgkBuildPagingUpdatePageTable, update_mode) == 0x50);
    assert!(size_of::<DxgkBuildPagingUpdatePageTable>() == 0x68);
};

/// WDDM 2.4 `DXGKARG_CREATEHWQUEUE` subset (`+0x00`: `hHwQueue` in/out, `+0x08`: `PrivateDriverDataSize`, `+0x10`: `pPrivateDriverData`, `+0x18`: `hHwQueueProgressFence`, `+0x28`: `HwQueueProgressFenceGPUVirtualAddress`).
#[repr(C)]
pub struct DxgkArgCreateHwQueue {
    pub h_hw_queue: Pvoid,
    pub private_driver_data_size: u32,
    pub flags: u32,
    pub p_private_driver_data: Pvoid,
    pub h_hw_queue_progress_fence: Pvoid,
    pub hw_queue_progress_fence_cpu_va: Pvoid,
    pub hw_queue_progress_fence_gpu_va: u64,
}

/// WDDM 2.4 `DXGKARG_SUBMITCOMMANDTOHWQUEUE` verified in `621.47` (`0x140e09d77..0x140e09dac`):
/// `+0x00`: `hHwQueue`, `+0x08`: `DmaBufferVirtualAddress`, `+0x10`: `DmaBufferSize`, `+0x20`: `DmaBufferPrivateData`.
#[repr(C)]
pub struct DxgkArgSubmitCommandToHwQueue {
    pub h_hw_queue: Pvoid,
    pub dma_buffer_virtual_address: u64,
    pub dma_buffer_size: u32,
    pub _pad0: u32,
    pub dma_buffer_private_data_size: u32,
    pub _pad1: u32,
    pub dma_buffer_private_data: Pvoid,
    pub hw_queue_progress_fence_id: u64,
}

/// Exact x64 WDK `DXGKARG_SIGNALMONITOREDFENCE` (`d3dkmddi.h:5731`, `0x50` B).
#[repr(C)]
pub struct DxgkArgSignalMonitoredFence {
    pub kernel_submission_type: u32,
    pub _pad0: u32,
    pub p_dma_buffer: Pvoid,
    pub dma_buffer_gpu_va: u64,
    pub dma_size: u32,
    pub _pad1: u32,
    pub p_dma_buffer_private_data: Pvoid,
    pub dma_buffer_private_data_size: u32,
    pub multipass_offset: u32,
    pub monitored_fence_gpu_va: u64,
    pub monitored_fence_value: u64,
    pub monitored_fence_cpu_va: Pvoid,
    pub h_hw_queue: Pvoid,
}

const _: () = {
    assert!(offset_of!(DxgkArgSignalMonitoredFence, p_dma_buffer) == 0x08);
    assert!(offset_of!(DxgkArgSignalMonitoredFence, dma_size) == 0x18);
    assert!(offset_of!(DxgkArgSignalMonitoredFence, p_dma_buffer_private_data) == 0x20);
    assert!(offset_of!(DxgkArgSignalMonitoredFence, monitored_fence_gpu_va) == 0x30);
    assert!(offset_of!(DxgkArgSignalMonitoredFence, monitored_fence_value) == 0x38);
    assert!(offset_of!(DxgkArgSignalMonitoredFence, monitored_fence_cpu_va) == 0x40);
    assert!(size_of::<DxgkArgSignalMonitoredFence>() == 0x50);
};

/// Exact `0x608`-byte (1,544-byte) WDDM 3.3 `DRIVER_INITIALIZATION_DATA` verified from
/// `621.47` `nvlddmkm.sys` (`0x1461f0563`, `0x1461f2e10`, `0x1461f3f70`).
///
/// Allocated in NonPagedPool during `DriverEntry` to keep kernel stack frames well below 1,024 bytes.
#[repr(C)]
pub struct DriverInitializationData {
    /// `+0x000`: `DXGKDDI_INTERFACE_VERSION` (`0x11007` for WDDM 3.3 / `621.47`).
    pub version: u32,
    pub _pad0: u32,
    /// `+0x008` (slot 1): `DxgkDdiAddDevice`
    pub dxgk_ddi_add_device:
        Option<unsafe extern "system" fn(*mut DeviceObject, *mut Pvoid) -> NtStatusRaw>,
    /// `+0x010` (slot 2): `DxgkDdiStartDevice`
    pub dxgk_ddi_start_device: Option<
        unsafe extern "system" fn(
            Pvoid,
            *const DxgkStartInfo,
            *const DxgkInterface,
            *mut u32,
            *mut u32,
        ) -> NtStatusRaw,
    >,
    /// `+0x018` (slot 3): `DxgkDdiStopDevice`
    pub dxgk_ddi_stop_device: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x020` (slot 4): `DxgkDdiRemoveDevice`
    pub dxgk_ddi_remove_device: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x028` (slot 5): `DxgkDdiDispatchIoRequest`
    pub dxgk_ddi_dispatch_io_request:
        Option<unsafe extern "system" fn(Pvoid, u32, Pvoid) -> NtStatusRaw>,
    /// `+0x030` (slot 6): `DxgkDdiInterruptRoutine` (non-paged)
    pub dxgk_ddi_interrupt_routine: Option<unsafe extern "system" fn(Pvoid, u32) -> u8>,
    /// `+0x038` (slot 7): `DxgkDdiDpcRoutine` (non-paged)
    pub dxgk_ddi_dpc_routine: Option<unsafe extern "system" fn(Pvoid)>,
    /// `+0x040` (slot 8): `DxgkDdiQueryChildRelations` (`0x141988f00`)
    pub dxgk_ddi_query_child_relations:
        Option<unsafe extern "system" fn(Pvoid, Pvoid, u32) -> NtStatusRaw>,
    /// `+0x048` (slot 9): `DxgkDdiQueryChildStatus` (`0x141989240`)
    pub dxgk_ddi_query_child_status:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkChildStatus, u8) -> NtStatusRaw>,
    /// `+0x050` (slot 10): `DxgkDdiQueryDeviceDescriptor` (`0x141989600`)
    pub dxgk_ddi_query_device_descriptor:
        Option<unsafe extern "system" fn(Pvoid, u32, *mut DxgkDeviceDescriptor) -> NtStatusRaw>,
    /// `+0x058` (slot 11): `DxgkDdiSetPowerState` (`0x141989e80`)
    pub dxgk_ddi_set_power_state:
        Option<unsafe extern "system" fn(Pvoid, u32, u32, u32) -> NtStatusRaw>,
    /// `+0x060` (slot 12): `DxgkDdiNotifyAcpiEvent`
    pub _reserved_60: Pvoid,
    /// `+0x068` (slot 13): `DxgkDdiResetDevice` (non-paged)
    pub dxgk_ddi_reset_device: Option<unsafe extern "system" fn(Pvoid)>,
    /// `+0x070` (slot 14): `DxgkDdiUnload`
    pub dxgk_ddi_unload: Option<unsafe extern "system" fn()>,
    /// `+0x078..+0x080`: `QueryInterface`, `ControlEtwLogging` (2 slots)
    pub _reserved_78_88: [Pvoid; 2],
    /// `+0x088` (slot 17): `DxgkDdiQueryAdapterInfo` (`0x141890db0`)
    pub dxgk_ddi_query_adapter_info:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgQueryAdapterInfo) -> NtStatusRaw>,
    /// `+0x090` (slot 18): `DxgkDdiCreateDevice` (`0x14188a770`)
    pub dxgk_ddi_create_device:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgCreateDevice) -> NtStatusRaw>,
    /// `+0x098` (slot 19): `DxgkDdiCreateAllocation` (`0x141889f60`)
    pub dxgk_ddi_create_allocation: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0a0` (slot 20): `DxgkDdiDestroyAllocation` (`0x14188b710`)
    pub dxgk_ddi_destroy_allocation: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0a8` (slot 21): `DxgkDdiDescribeAllocation` (`0x14188b4b0`)
    pub dxgk_ddi_describe_allocation:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0b0` (slot 22): `DxgkDdiGetStandardAllocationDriverData` (`0x14188ea70`)
    pub dxgk_ddi_get_standard_allocation_driver_data:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0b8` (slot 23): `DxgkDdiAcquireSwizzlingRange`
    pub dxgk_ddi_acquire_swizzling_range:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0c0` (slot 24): `DxgkDdiReleaseSwizzlingRange`
    pub dxgk_ddi_release_swizzling_range:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0c8` (slot 25): `DxgkDdiPatch`
    pub dxgk_ddi_patch: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0d0` (slot 26): `DxgkDdiSubmitCommand` (non-paged)
    pub dxgk_ddi_submit_command:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgSubmitCommand) -> NtStatusRaw>,
    /// `+0x0d8` (slot 27): `DxgkDdiPreemptCommand` (non-paged)
    pub dxgk_ddi_preempt_command:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgPreemptCommand) -> NtStatusRaw>,
    /// `+0x0e0` (slot 28): `DxgkDdiBuildPagingBuffer`
    pub dxgk_ddi_build_paging_buffer:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0e8` (slot 29): `DxgkDdiSetPalette`
    pub dxgk_ddi_set_palette: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0f0` (slot 30): `DxgkDdiSetPointerPosition`
    pub dxgk_ddi_set_pointer_position:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x0f8` (slot 31): `DxgkDdiSetPointerShape`
    pub dxgk_ddi_set_pointer_shape: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x100` (slot 32): `DxgkDdiResetFromTimeout`
    pub dxgk_ddi_reset_from_timeout: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x108` (slot 33): `DxgkDdiRestartFromTimeout`
    pub dxgk_ddi_restart_from_timeout: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x110` (slot 34): `DxgkDdiEscape`
    pub dxgk_ddi_escape:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgEscape) -> NtStatusRaw>,
    /// `+0x118` (slot 35): `DxgkDdiCollectDbgInfo`
    pub dxgk_ddi_collect_dbg_info: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x120` (slot 36): `DxgkDdiQueryCurrentFence` (WDK `dispmprt.h`)
    pub dxgk_ddi_query_current_fence:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x128` (slot 37): `DxgkDdiIsSupportedVidPn`
    pub dxgk_ddi_is_supported_vid_pn:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgIsSupportedVidPn) -> NtStatusRaw>,
    /// `+0x130` (slot 38): `DxgkDdiRecommendFunctionalVidPn` (WDK `dispmprt.h`)
    pub dxgk_ddi_recommend_functional_vid_pn:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x138` (slot 39): `DxgkDdiEnumVidPnCofuncModality`
    pub dxgk_ddi_enum_vid_pn_cofunc_modality:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x140` (slot 40): `DxgkDdiSetVidPnSourceAddress` (non-paged)
    pub dxgk_ddi_set_vid_pn_source_address: Option<
        unsafe extern "system" fn(Pvoid, *const DxgkArgSetVidPnSourceAddress) -> NtStatusRaw,
    >,
    /// `+0x148` (slot 41): `DxgkDdiSetVidPnSourceVisibility`
    pub dxgk_ddi_set_vid_pn_source_visibility: Option<
        unsafe extern "system" fn(Pvoid, *const DxgkArgSetVidPnSourceVisibility) -> NtStatusRaw,
    >,
    /// `+0x150` (slot 42): `DxgkDdiCommitVidPn`
    pub dxgk_ddi_commit_vid_pn: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x158` (slot 43): `DxgkDdiUpdateActiveVidPnPresentPath`
    pub dxgk_ddi_update_active_vid_pn_present_path:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x160` (slot 44): `DxgkDdiRecommendMonitorModes` (WDK `dispmprt.h`)
    pub dxgk_ddi_recommend_monitor_modes:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x168` (slot 45): `DxgkDdiRecommendVidPnTopology` (WDK `dispmprt.h`)
    pub dxgk_ddi_recommend_vid_pn_topology:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x170` (slot 46): `DxgkDdiGetScanLine`
    pub dxgk_ddi_get_scan_line:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgGetScanLine) -> NtStatusRaw>,
    /// `+0x178` (slot 47): `DxgkDdiStopCapture`
    pub _reserved_178: Pvoid,
    /// `+0x180` (slot 48): `DxgkDdiControlInterrupt`
    pub dxgk_ddi_control_interrupt:
        Option<unsafe extern "system" fn(Pvoid, u32, u8) -> NtStatusRaw>,
    /// `+0x188` (slot 49): `DxgkDdiCreateOverlay`
    pub _reserved_188: Pvoid,
    /// `+0x190` (slot 50): `DxgkDdiDestroyDevice`
    pub dxgk_ddi_destroy_device: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x198` (slot 51): `DxgkDdiOpenAllocation`
    pub dxgk_ddi_open_allocation: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x1a0` (slot 52): `DxgkDdiCloseAllocation`
    pub dxgk_ddi_close_allocation: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x1a8` (slot 53): `DxgkDdiRender`
    pub dxgk_ddi_render: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x1b0` (slot 54): `DxgkDdiPresent`
    pub dxgk_ddi_present: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x1b8..+0x1c8`: `UpdateOverlay`, `FlipOverlay`, `DestroyOverlay` (3 slots)
    pub _reserved_1b8_1d0: [Pvoid; 3],
    /// `+0x1d0` (slot 58): `DxgkDdiCreateContext`
    pub dxgk_ddi_create_context:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgCreateContext) -> NtStatusRaw>,
    /// `+0x1d8` (slot 59): `DxgkDdiDestroyContext`
    pub dxgk_ddi_destroy_context: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x1e0..+0x228`: WDDM 1.1 slots (10 slots)
    pub _reserved_1e0_230: [Pvoid; 10],
    /// `+0x230` (slot 70): `DxgkDdiQueryVidPnHWCapability`
    pub dxgk_ddi_query_vid_pn_hw_capability:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x238` (slot 71): `DxgkDdiSetPowerComponentFState`
    pub _reserved_238: Pvoid,
    /// `+0x240` (slot 72): `DxgkDdiQueryDependentEngineGroup`
    pub dxgk_ddi_query_dependent_engine_group:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x248` (slot 73): `DxgkDdiQueryEngineStatus`
    pub dxgk_ddi_query_engine_status:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x250` (slot 74): `DxgkDdiResetEngine`
    pub dxgk_ddi_reset_engine: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x258` (slot 75): `DxgkDdiStopDeviceAndReleasePostDisplayOwnership`
    pub dxgk_ddi_stop_device_and_release_post_display_ownership:
        Option<unsafe extern "system" fn(Pvoid, u32, Pvoid) -> NtStatusRaw>,
    /// `+0x260` (slot 76): `DxgkDdiSystemDisplayEnable`
    pub dxgk_ddi_system_display_enable: Option<
        unsafe extern "system" fn(Pvoid, u32, Pvoid, *mut u32, *mut u32, *mut u32) -> NtStatusRaw,
    >,
    /// `+0x268` (slot 77): `DxgkDdiSystemDisplayWrite`
    pub dxgk_ddi_system_display_write:
        Option<unsafe extern "system" fn(Pvoid, Pvoid, u32, u32, u32, u32, u32)>,
    /// `+0x270` (slot 78): `DxgkDdiCancelCommand`
    pub dxgk_ddi_cancel_command: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x278` (slot 79): `DxgkDdiGetChildContainerId`
    pub dxgk_ddi_get_child_container_id:
        Option<unsafe extern "system" fn(Pvoid, u32, Pvoid) -> NtStatusRaw>,
    /// `+0x280..+0x288`: `PowerRuntimeControlRequest`, `SetVidPnMpo` (2 slots)
    pub _reserved_280_290: [Pvoid; 2],
    /// `+0x290` (slot 82): `DxgkDdiNotifySurpriseRemoval`
    pub dxgk_ddi_notify_surprise_removal:
        Option<unsafe extern "system" fn(Pvoid, u32) -> NtStatusRaw>,
    /// `+0x298` (slot 83): `DxgkDdiGetNodeMetadata`
    pub dxgk_ddi_get_node_metadata:
        Option<unsafe extern "system" fn(Pvoid, u32, Pvoid) -> NtStatusRaw>,
    /// `+0x2a0` (slot 84): `DxgkDdiSetPowerPState`
    pub _reserved_2a0: Pvoid,
    /// `+0x2a8` (slot 85): `DxgkDdiControlInterrupt2` (8-byte struct passed by value in `RDX`)
    pub dxgk_ddi_control_interrupt2:
        Option<unsafe extern "system" fn(Pvoid, DxgkArgControlInterrupt2) -> NtStatusRaw>,
    /// `+0x2b0` (slot 86): `DxgkDdiCheckMultiPlaneOverlaySupport`
    pub _reserved_2b0: Pvoid,
    /// `+0x2b8` (slot 87): `DxgkDdiCalibrateGpuClock` (mandatory in WDDM 2.0+)
    pub dxgk_ddi_calibrate_gpu_clock:
        Option<unsafe extern "system" fn(Pvoid, u32, u32, Pvoid) -> NtStatusRaw>,
    /// `+0x2c0..+0x2c8`: `FormatHistoryBuffer`, `RenderGdi` (2 slots)
    pub _reserved_2c0_2d0: [Pvoid; 2],
    /// `+0x2d0` (slot 90): `DxgkDdiSubmitCommandVirtual` (non-paged)
    pub dxgk_ddi_submit_command_virtual:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgSubmitCommandVirtual) -> NtStatusRaw>,
    /// `+0x2d8` (slot 91): `DxgkDdiSetRootPageTable`
    pub dxgk_ddi_set_root_page_table:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgSetRootPageTable)>,
    /// `+0x2e0` (slot 92): `DxgkDdiGetRootPageTableSize`
    pub dxgk_ddi_get_root_page_table_size:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgGetRootPageTableSize) -> usize>,
    /// `+0x2e8` (slot 93): `DxgkDdiMapCpuHostAperture`
    pub dxgk_ddi_map_cpu_host_aperture:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgMapCpuHostAperture) -> NtStatusRaw>,
    /// `+0x2f0` (slot 94): `DxgkDdiUnmapCpuHostAperture`
    pub dxgk_ddi_unmap_cpu_host_aperture:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgUnmapCpuHostAperture) -> NtStatusRaw>,
    /// `+0x2f8` (slot 95): `DxgkDdiCheckMultiPlaneOverlaySupport2`
    pub _reserved_2f8: Pvoid,
    /// `+0x300` (slot 96): `DxgkDdiCreateProcess`
    pub dxgk_ddi_create_process:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgCreateProcess) -> NtStatusRaw>,
    /// `+0x308` (slot 97): `DxgkDdiDestroyProcess`
    pub dxgk_ddi_destroy_process: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x310..+0x328`: `SetVidPnMpo2`, `Reserved1`, `Reserved2`, `PowerRuntimeSetDeviceHandle` (4 slots)
    pub _reserved_310_330: [Pvoid; 4],
    /// `+0x330` (slot 102): `DxgkDdiSetStablePowerState` (mandatory in WDDM 2.0+)
    pub dxgk_ddi_set_stable_power_state: Option<unsafe extern "system" fn(Pvoid, Pvoid)>,
    /// `+0x338` (slot 103): `DxgkDdiSetVideoProtectedRegion`
    pub _reserved_338: Pvoid,
    /// `+0x340` (slot 104): `DxgkDdiCheckMultiPlaneOverlaySupport3`
    pub dxgk_ddi_check_multi_plane_overlay_support3:
        Option<unsafe extern "system" fn(Pvoid, *mut vidpn::Planes) -> NtStatusRaw>,
    /// `+0x348` (slot 105): `DxgkDdiSetVidPnSourceAddressWithMultiPlaneOverlay3` (non-paged)
    pub dxgk_ddi_set_vid_pn_source_address_mpo3: Option<
        unsafe extern "system" fn(Pvoid, *mut DxgkArgSetVidPnSourceAddressMpo3) -> NtStatusRaw,
    >,
    /// `+0x350..+0x358`: `PostMultiPlaneOverlayPresent`, `ValidateUpdateAllocationProperty` (2 slots)
    pub _reserved_350_360: [Pvoid; 2],
    /// `+0x360` (slot 108): `DxgkDdiControlModeBehavior`
    pub dxgk_ddi_control_mode_behavior:
        Option<unsafe extern "system" fn(Pvoid, *mut [u32; 3]) -> NtStatusRaw>,
    /// `+0x368` (slot 109): `DxgkDdiUpdateMonitorLinkInfo`
    pub dxgk_ddi_update_monitor_link_info:
        Option<unsafe extern "system" fn(Pvoid, *mut [u32; 4]) -> NtStatusRaw>,
    /// `+0x370` (slot 110): `DxgkDdiCreateHwContext`
    pub dxgk_ddi_create_hw_context: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x378` (slot 111): `DxgkDdiDestroyHwContext`
    pub dxgk_ddi_destroy_hw_context: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x380` (slot 112): `DxgkDdiCreateHwQueue`
    pub dxgk_ddi_create_hw_queue:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgCreateHwQueue) -> NtStatusRaw>,
    /// `+0x388` (slot 113): `DxgkDdiDestroyHwQueue`
    pub dxgk_ddi_destroy_hw_queue: Option<unsafe extern "system" fn(Pvoid) -> NtStatusRaw>,
    /// `+0x390` (slot 114): `DxgkDdiSubmitCommandToHwQueue` (non-paged)
    pub dxgk_ddi_submit_command_to_hw_queue: Option<
        unsafe extern "system" fn(Pvoid, *const DxgkArgSubmitCommandToHwQueue) -> NtStatusRaw,
    >,
    /// `+0x398` (slot 115): `DxgkDdiSwitchToHwContextList`
    pub _reserved_398: Pvoid,
    /// `+0x3a0` (slot 116): `DxgkDdiResetHwEngine` (WDK `dispmprt.h`)
    pub dxgk_ddi_reset_hw_engine: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3a8..+0x3b0`: `CreatePeriodicFrameNotification`, `DestroyPeriodicFrameNotification` (2 slots)
    pub _reserved_3a8_3b8: [Pvoid; 2],
    /// `+0x3b8` (slot 119): `DxgkDdiSetTimingsFromVidPn` (mandatory in WDDM 2.2+)
    pub dxgk_ddi_set_timings_from_vid_pn:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3c0` (slot 120): `DxgkDdiSetTargetGamma`
    pub dxgk_ddi_set_target_gamma: Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3c8` (slot 121): `DxgkDdiSetTargetContentType`
    pub dxgk_ddi_set_target_content_type:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3d0` (slot 122): `DxgkDdiSetTargetAnalogCopyProtection`
    pub dxgk_ddi_set_target_analog_copy_protection:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3d8` (slot 123): `DxgkDdiSetTargetAdjustedColorimetry`
    pub dxgk_ddi_set_target_adjusted_colorimetry:
        Option<unsafe extern "system" fn(Pvoid, u32, Pvoid) -> NtStatusRaw>,
    /// `+0x3e0` (slot 124): `DxgkDdiDisplayDetectControl`
    pub dxgk_ddi_display_detect_control:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3e8` (slot 125): `DxgkDdiQueryConnectionChange`
    pub dxgk_ddi_query_connection_change:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3f0` (slot 126): `DxgkDdiExchangePreStartInfo`
    pub dxgk_ddi_exchange_pre_start_info:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x3f8` (slot 127): `DxgkDdiGetMultiPlaneOverlayCaps`
    pub dxgk_ddi_get_multi_plane_overlay_caps:
        Option<unsafe extern "system" fn(Pvoid, *mut [u32; 7]) -> NtStatusRaw>,
    /// `+0x400` (slot 128): `DxgkDdiGetPostCompositionCaps`
    pub dxgk_ddi_get_post_composition_caps:
        Option<unsafe extern "system" fn(Pvoid, *mut [u32; 3]) -> NtStatusRaw>,
    /// `+0x408..+0x478`: Remaining WDDM 2.3 to 2.4 slots (15 slots)
    pub _reserved_408_480: [Pvoid; 15],
    /// `+0x480` (slot 144): `DxgkDdiSignalMonitoredFence` (WDK `dispmprt.h`, non-paged)
    pub dxgk_ddi_signal_monitored_fence:
        Option<unsafe extern "system" fn(Pvoid, *mut DxgkArgSignalMonitoredFence) -> NtStatusRaw>,
    /// `+0x488` (slot 145): `DxgkDdiPresentToHwQueue` (WDK `dispmprt.h`)
    pub dxgk_ddi_present_to_hw_queue:
        Option<unsafe extern "system" fn(Pvoid, Pvoid) -> NtStatusRaw>,
    /// `+0x490..+0x4c0`: WDDM 2.5??????????????????2.6 slots (7 slots)
    pub _reserved_490_4c8: [Pvoid; 7],
    /// `+0x4c8` (slot 153): `DxgkDdiControlInterrupt3`
    pub dxgk_ddi_control_interrupt3:
        Option<unsafe extern "system" fn(Pvoid, *const DxgkArgControlInterrupt3) -> NtStatusRaw>,
    /// `+0x4d0..+0x608`: Remaining WDDM 2.9??????????????????3.3 DDI slots (39 slots)
    pub _reserved_4d0_608: [Pvoid; 39],
}

// Compile-time layout proofs verified 1:1 against WDK 10.0.28000.0 `km\dispmprt.h`.
const _: () = {
    assert!(size_of::<DriverInitializationData>() == DRIVER_INITIALIZATION_DATA_SIZE_WDDM3_3);
    assert!(offset_of!(DriverInitializationData, version) == 0x000);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_add_device) == 0x008);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_start_device) == 0x010);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_stop_device) == 0x018);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_remove_device) == 0x020);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_dispatch_io_request) == 0x028);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_interrupt_routine) == 0x030);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_dpc_routine) == 0x038);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_query_child_relations) == 0x040);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_query_child_status) == 0x048);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_query_device_descriptor) == 0x050);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_power_state) == 0x058);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_reset_device) == 0x068);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_unload) == 0x070);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_query_adapter_info) == 0x088);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_create_device) == 0x090);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_create_allocation) == 0x098);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_destroy_allocation) == 0x0a0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_describe_allocation) == 0x0a8);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_get_standard_allocation_driver_data
        ) == 0x0b0
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_acquire_swizzling_range) == 0x0b8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_release_swizzling_range) == 0x0c0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_patch) == 0x0c8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_submit_command) == 0x0d0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_preempt_command) == 0x0d8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_build_paging_buffer) == 0x0e0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_palette) == 0x0e8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_pointer_position) == 0x0f0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_pointer_shape) == 0x0f8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_reset_from_timeout) == 0x100);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_restart_from_timeout) == 0x108);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_escape) == 0x110);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_collect_dbg_info) == 0x118);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_query_current_fence) == 0x120);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_is_supported_vid_pn) == 0x128);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_recommend_functional_vid_pn
        ) == 0x130
    );
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_enum_vid_pn_cofunc_modality
        ) == 0x138
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_vid_pn_source_address) == 0x140);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_set_vid_pn_source_visibility
        ) == 0x148
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_commit_vid_pn) == 0x150);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_update_active_vid_pn_present_path
        ) == 0x158
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_recommend_monitor_modes) == 0x160);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_recommend_vid_pn_topology) == 0x168);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_get_scan_line) == 0x170);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_control_interrupt) == 0x180);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_destroy_device) == 0x190);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_open_allocation) == 0x198);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_close_allocation) == 0x1a0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_render) == 0x1a8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_present) == 0x1b0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_create_context) == 0x1d0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_destroy_context) == 0x1d8);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_query_vid_pn_hw_capability
        ) == 0x230
    );
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_stop_device_and_release_post_display_ownership
        ) == 0x258
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_system_display_enable) == 0x260);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_system_display_write) == 0x268);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_cancel_command) == 0x270);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_notify_surprise_removal) == 0x290);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_get_node_metadata) == 0x298);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_control_interrupt2) == 0x2a8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_calibrate_gpu_clock) == 0x2b8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_submit_command_virtual) == 0x2d0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_root_page_table) == 0x2d8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_get_root_page_table_size) == 0x2e0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_map_cpu_host_aperture) == 0x2e8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_unmap_cpu_host_aperture) == 0x2f0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_create_process) == 0x300);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_destroy_process) == 0x308);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_stable_power_state) == 0x330);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_set_vid_pn_source_address_mpo3
        ) == 0x348
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_create_hw_context) == 0x370);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_destroy_hw_context) == 0x378);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_create_hw_queue) == 0x380);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_destroy_hw_queue) == 0x388);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_submit_command_to_hw_queue
        ) == 0x390
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_reset_hw_engine) == 0x3a0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_timings_from_vid_pn) == 0x3b8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_target_gamma) == 0x3c0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_set_target_content_type) == 0x3c8);
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_set_target_analog_copy_protection
        ) == 0x3d0
    );
    assert!(
        offset_of!(
            DriverInitializationData,
            dxgk_ddi_set_target_adjusted_colorimetry
        ) == 0x3d8
    );
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_display_detect_control) == 0x3e0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_query_connection_change) == 0x3e8);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_exchange_pre_start_info) == 0x3f0);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_signal_monitored_fence) == 0x480);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_present_to_hw_queue) == 0x488);
    assert!(offset_of!(DriverInitializationData, dxgk_ddi_control_interrupt3) == 0x4c8);

    assert!(offset_of!(DxgkInterface, device_handle) == 0x08);
    assert!(offset_of!(DxgkInterface, dxgk_cb_get_device_information) == 0x18);
    assert!(offset_of!(DxgkInterface, dxgk_cb_queue_dpc) == 0x30);
    assert!(offset_of!(DxgkInterface, dxgk_cb_notify_interrupt) == 0x80);
    assert!(offset_of!(DxgkInterface, dxgk_cb_notify_dpc) == 0x88);
    assert!(offset_of!(DxgkDeviceInfo, translated_resource_list) == 0x20);
    assert!(offset_of!(DxgkArgSubmitCommandToHwQueue, dma_buffer_virtual_address) == 0x08);
    assert!(offset_of!(DxgkArgSubmitCommandToHwQueue, dma_buffer_size) == 0x10);
    assert!(offset_of!(DxgkArgSubmitCommandToHwQueue, dma_buffer_private_data) == 0x20);

    assert!(offset_of!(DxgkArgEscape, h_device) == 0x00);
    assert!(offset_of!(DxgkArgEscape, flags) == 0x08);
    assert!(offset_of!(DxgkArgEscape, private_driver_data) == 0x10);
    assert!(offset_of!(DxgkArgEscape, private_driver_data_size) == 0x18);
    assert!(offset_of!(DxgkArgEscape, h_context) == 0x20);

    assert!(offset_of!(DxgkArgQueryAdapterInfo, r#type) == 0x00);
    assert!(offset_of!(DxgkArgQueryAdapterInfo, input_data) == 0x08);
    assert!(offset_of!(DxgkArgQueryAdapterInfo, input_data_size) == 0x10);
    assert!(offset_of!(DxgkArgQueryAdapterInfo, output_data) == 0x18);
    assert!(offset_of!(DxgkArgQueryAdapterInfo, output_data_size) == 0x20);

    assert!(offset_of!(DxgkArgSubmitCommandVirtual, h_context) == 0x00);
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, submission_fence_id) == 0x28);
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, engine_ordinal) == 0x38);
    assert!(offset_of!(DxgkArgSubmitCommandVirtual, node_ordinal) == 0x3c);
};

impl DriverInitializationData {
    /// Initializes a zeroed NonPagedPool `DriverInitializationData` in-place (zero stack footprint).
    pub unsafe fn init_in_place(dst: *mut Self) {
        unsafe {
            core::ptr::write_bytes(dst, 0, 1);
            let table = &mut *dst;
            table.version = nv_win_abi::wddm::DXGKDDI_INTERFACE_VERSION_WDDM2_6;
            table.dxgk_ddi_add_device = Some(dxgk_ddi_add_device);
            table.dxgk_ddi_start_device = Some(dxgk_ddi_start_device);
            table.dxgk_ddi_stop_device = Some(dxgk_ddi_stop_device);
            table.dxgk_ddi_remove_device = Some(dxgk_ddi_remove_device);
            table.dxgk_ddi_dispatch_io_request = Some(dxgk_ddi_dispatch_io_request);
            table.dxgk_ddi_interrupt_routine = Some(dxgk_ddi_interrupt_routine);
            table.dxgk_ddi_dpc_routine = Some(dxgk_ddi_dpc_routine);
            table.dxgk_ddi_query_child_relations = Some(dxgk_ddi_query_child_relations);
            table.dxgk_ddi_query_child_status = Some(dxgk_ddi_query_child_status);
            table.dxgk_ddi_query_device_descriptor = Some(dxgk_ddi_query_device_descriptor);
            table.dxgk_ddi_set_power_state = Some(dxgk_ddi_set_power_state);
            table.dxgk_ddi_reset_device = Some(dxgk_ddi_reset_device);
            table.dxgk_ddi_unload = Some(dxgk_ddi_unload);
            table.dxgk_ddi_query_adapter_info = Some(dxgk_ddi_query_adapter_info);
            table.dxgk_ddi_create_device = Some(dxgk_ddi_create_device);
            table.dxgk_ddi_create_allocation = Some(dxgk_ddi_create_allocation);
            table.dxgk_ddi_destroy_allocation = Some(dxgk_ddi_destroy_allocation);
            table.dxgk_ddi_describe_allocation = Some(dxgk_ddi_describe_allocation);
            table.dxgk_ddi_get_standard_allocation_driver_data =
                Some(dxgk_ddi_get_standard_allocation_driver_data);
            table.dxgk_ddi_acquire_swizzling_range = Some(dxgk_ddi_acquire_swizzling_range);
            table.dxgk_ddi_release_swizzling_range = Some(dxgk_ddi_release_swizzling_range);
            table.dxgk_ddi_patch = Some(dxgk_ddi_patch);
            table.dxgk_ddi_submit_command = Some(dxgk_ddi_submit_command);
            table.dxgk_ddi_preempt_command = Some(dxgk_ddi_preempt_command);
            table.dxgk_ddi_build_paging_buffer = Some(dxgk_ddi_build_paging_buffer);
            table.dxgk_ddi_set_palette = Some(dxgk_ddi_set_palette);
            table.dxgk_ddi_set_pointer_position = Some(dxgk_ddi_set_pointer_position);
            table.dxgk_ddi_set_pointer_shape = Some(dxgk_ddi_set_pointer_shape);
            table.dxgk_ddi_reset_from_timeout = Some(dxgk_ddi_reset_from_timeout);
            table.dxgk_ddi_restart_from_timeout = Some(dxgk_ddi_restart_from_timeout);
            table.dxgk_ddi_escape = Some(dxgk_ddi_escape);
            table.dxgk_ddi_collect_dbg_info = Some(dxgk_ddi_collect_dbg_info);
            table.dxgk_ddi_query_current_fence = Some(dxgk_ddi_query_current_fence);
            table.dxgk_ddi_is_supported_vid_pn = Some(dxgk_ddi_is_supported_vid_pn);
            table.dxgk_ddi_recommend_functional_vid_pn = Some(dxgk_ddi_recommend_functional_vid_pn);
            table.dxgk_ddi_enum_vid_pn_cofunc_modality = Some(dxgk_ddi_enum_vid_pn_cofunc_modality);
            table.dxgk_ddi_set_vid_pn_source_address = Some(dxgk_ddi_set_vid_pn_source_address);
            table.dxgk_ddi_set_vid_pn_source_visibility =
                Some(dxgk_ddi_set_vid_pn_source_visibility);
            table.dxgk_ddi_commit_vid_pn = Some(dxgk_ddi_commit_vid_pn);
            table.dxgk_ddi_update_active_vid_pn_present_path =
                Some(dxgk_ddi_update_active_vid_pn_present_path);
            table.dxgk_ddi_recommend_monitor_modes = Some(dxgk_ddi_recommend_monitor_modes);
            table.dxgk_ddi_recommend_vid_pn_topology = Some(dxgk_ddi_recommend_vid_pn_topology);
            table.dxgk_ddi_get_scan_line = Some(dxgk_ddi_get_scan_line);
            table.dxgk_ddi_control_interrupt = Some(dxgk_ddi_control_interrupt);
            table.dxgk_ddi_destroy_device = Some(dxgk_ddi_destroy_device);
            table.dxgk_ddi_open_allocation = Some(dxgk_ddi_open_allocation);
            table.dxgk_ddi_close_allocation = Some(dxgk_ddi_close_allocation);
            table.dxgk_ddi_render = Some(dxgk_ddi_render);
            table.dxgk_ddi_present = Some(dxgk_ddi_present);
            table.dxgk_ddi_create_context = Some(dxgk_ddi_create_context);
            table.dxgk_ddi_destroy_context = Some(dxgk_ddi_destroy_context);
            table.dxgk_ddi_query_vid_pn_hw_capability = Some(dxgk_ddi_query_vid_pn_hw_capability);
            table.dxgk_ddi_query_dependent_engine_group =
                Some(dxgk_ddi_query_dependent_engine_group);
            table.dxgk_ddi_query_engine_status = Some(dxgk_ddi_query_engine_status);
            table.dxgk_ddi_reset_engine = Some(dxgk_ddi_reset_engine);
            table.dxgk_ddi_stop_device_and_release_post_display_ownership =
                Some(dxgk_ddi_stop_device_and_release_post_display_ownership);
            table.dxgk_ddi_system_display_enable = Some(dxgk_ddi_system_display_enable);
            table.dxgk_ddi_system_display_write = Some(dxgk_ddi_system_display_write);
            table.dxgk_ddi_cancel_command = Some(dxgk_ddi_cancel_command);
            table.dxgk_ddi_notify_surprise_removal = Some(dxgk_ddi_notify_surprise_removal);
            table.dxgk_ddi_get_node_metadata = Some(dxgk_ddi_get_node_metadata);
            table.dxgk_ddi_control_interrupt2 = Some(dxgk_ddi_control_interrupt2);
            table.dxgk_ddi_calibrate_gpu_clock = Some(dxgk_ddi_calibrate_gpu_clock);
            table.dxgk_ddi_submit_command_virtual = Some(dxgk_ddi_submit_command_virtual);
            table.dxgk_ddi_set_root_page_table = Some(dxgk_ddi_set_root_page_table);
            table.dxgk_ddi_get_root_page_table_size = Some(dxgk_ddi_get_root_page_table_size);
            table.dxgk_ddi_map_cpu_host_aperture = Some(dxgk_ddi_map_cpu_host_aperture);
            table.dxgk_ddi_unmap_cpu_host_aperture = Some(dxgk_ddi_unmap_cpu_host_aperture);
            table.dxgk_ddi_create_process = Some(dxgk_ddi_create_process);
            table.dxgk_ddi_destroy_process = Some(dxgk_ddi_destroy_process);
            table.dxgk_ddi_set_stable_power_state = Some(dxgk_ddi_set_stable_power_state);
            table.dxgk_ddi_set_vid_pn_source_address_mpo3 =
                Some(dxgk_ddi_set_vid_pn_source_address_mpo3);
            table.dxgk_ddi_create_hw_context = Some(dxgk_ddi_create_hw_context);
            table.dxgk_ddi_destroy_hw_context = Some(dxgk_ddi_destroy_hw_context);
            table.dxgk_ddi_create_hw_queue = Some(dxgk_ddi_create_hw_queue);
            table.dxgk_ddi_destroy_hw_queue = Some(dxgk_ddi_destroy_hw_queue);
            table.dxgk_ddi_submit_command_to_hw_queue = Some(dxgk_ddi_submit_command_to_hw_queue);
            table.dxgk_ddi_reset_hw_engine = Some(dxgk_ddi_reset_hw_engine);
            table.dxgk_ddi_set_timings_from_vid_pn = Some(dxgk_ddi_set_timings_from_vid_pn);
            table.dxgk_ddi_set_target_gamma = Some(dxgk_ddi_set_target_gamma);
            table.dxgk_ddi_set_target_content_type = Some(dxgk_ddi_set_target_content_type);
            table.dxgk_ddi_set_target_analog_copy_protection =
                Some(dxgk_ddi_set_target_analog_copy_protection);
            table.dxgk_ddi_check_multi_plane_overlay_support3 =
                Some(dxgk_ddi_check_multi_plane_overlay_support3);
            table.dxgk_ddi_control_mode_behavior = Some(dxgk_ddi_control_mode_behavior);
            table.dxgk_ddi_get_multi_plane_overlay_caps =
                Some(dxgk_ddi_get_multi_plane_overlay_caps);
            table.dxgk_ddi_get_post_composition_caps = Some(dxgk_ddi_get_post_composition_caps);
            table.dxgk_ddi_update_monitor_link_info = Some(dxgk_ddi_update_monitor_link_info);
            table.dxgk_ddi_get_child_container_id = Some(dxgk_ddi_get_child_container_id);
            table.dxgk_ddi_set_target_adjusted_colorimetry =
                Some(dxgk_ddi_set_target_adjusted_colorimetry);
            table.dxgk_ddi_display_detect_control = Some(dxgk_ddi_display_detect_control);
            table.dxgk_ddi_query_connection_change = Some(dxgk_ddi_query_connection_change);
            table.dxgk_ddi_exchange_pre_start_info = Some(dxgk_ddi_exchange_pre_start_info);
            table.dxgk_ddi_signal_monitored_fence = Some(dxgk_ddi_signal_monitored_fence);
            table.dxgk_ddi_present_to_hw_queue = Some(dxgk_ddi_present_to_hw_queue);
            table.dxgk_ddi_control_interrupt3 = Some(dxgk_ddi_control_interrupt3);
        }
    }
}

/// Sends an internal IOCTL to `\Device\DxgKrnl` requesting the 8-byte `pfnDxgkInitialize` pointer.
unsafe fn query_dxgkrnl_init_fn(
    dev_obj: *mut DeviceObject,
    ioctl_code: u32,
) -> Result<DxgkInitializeFn, NtStatus> {
    let mut pfn_raw: usize = 0;
    let mut event = KEvent::zeroed();
    let mut iosb = IoStatusBlock::default();
    unsafe { KeInitializeEvent(&mut event, 0, 0) };

    let irp = unsafe {
        IoBuildDeviceIoControlRequest(
            ioctl_code,
            dev_obj,
            core::ptr::null_mut(),
            0,
            (&mut pfn_raw as *mut usize).cast::<c_void>(),
            size_of::<usize>() as u32,
            1, // InternalDeviceIoControl
            &mut event,
            &mut iosb,
        )
    };
    if irp.is_null() {
        return Err(NtStatus::INSUFFICIENT_RESOURCES);
    }

    let call_st = unsafe { IofCallDriver(dev_obj, irp) };
    let final_st = if call_st == NtStatus::PENDING.raw() {
        unsafe {
            KeWaitForSingleObject(
                (&mut event as *mut KEvent).cast(),
                0,
                0,
                0,
                core::ptr::null(),
            );
        }
        NtStatus(iosb.status)
    } else {
        NtStatus(call_st)
    };

    if !final_st.is_success() {
        return Err(final_st);
    }
    if pfn_raw == 0 {
        return Err(NtStatus::UNSUCCESSFUL);
    }
    Ok(unsafe { core::mem::transmute::<usize, DxgkInitializeFn>(pfn_raw) })
}

/// Exact REA-verified `displib!DxgkInitialize` sequence (`0x1400e2b1c`).
pub unsafe fn dxgk_initialize(
    driver_object: *mut DriverObject,
    registry_path: *const UnicodeString,
    init_data: *mut DriverInitializationData,
) -> NtStatus {
    if driver_object.is_null() || registry_path.is_null() || init_data.is_null() {
        return NtStatus::INVALID_PARAMETER;
    }
    let version = unsafe { (*init_data).version };
    if !is_supported_dxgk_interface_version(version) {
        return NtStatus::REVISION_MISMATCH;
    }

    const DXGKRNL_NAME: [u16; 16] = [
        b'\\' as u16,
        b'D' as u16,
        b'e' as u16,
        b'v' as u16,
        b'i' as u16,
        b'c' as u16,
        b'e' as u16,
        b'\\' as u16,
        b'D' as u16,
        b'x' as u16,
        b'g' as u16,
        b'K' as u16,
        b'r' as u16,
        b'n' as u16,
        b'l' as u16,
        0,
    ];

    let mut dev_name = UnicodeString::empty();
    unsafe { RtlInitUnicodeString(&mut dev_name, DXGKRNL_NAME.as_ptr()) };

    let mut file_obj: *mut FileObject = core::ptr::null_mut();
    let mut dev_obj: *mut DeviceObject = core::ptr::null_mut();
    let st = unsafe {
        IoGetDeviceObjectPointer(
            &dev_name,
            0xC000_0000, // GENERIC_READ | GENERIC_WRITE
            &mut file_obj,
            &mut dev_obj,
        )
    };
    if st < 0 || dev_obj.is_null() {
        return NtStatus(st);
    }

    let pfn_res = match unsafe { query_dxgkrnl_init_fn(dev_obj, IOCTL_DXGK_INITIALIZE_V2) } {
        Err(NtStatus::INVALID_DEVICE_REQUEST) => unsafe {
            query_dxgkrnl_init_fn(dev_obj, IOCTL_DXGK_INITIALIZE_V1)
        },
        other => other,
    };

    unsafe { ObfDereferenceObject(file_obj.cast()) };

    match pfn_res {
        Ok(pfn) => NtStatus(unsafe { pfn(driver_object, registry_path, init_data) }),
        Err(err) => err,
    }
}

/// Allocates `DriverInitializationData` in NonPagedPool, populates it, runs `dxgk_initialize`,
/// hooks `\Device\NvAdminDevice`, and frees the init table.
pub unsafe fn initialize_miniport_driver(
    driver_object: *mut DriverObject,
    registry_path: *const UnicodeString,
) -> NtStatus {
    unsafe { klog::init() };
    let raw = unsafe {
        ExAllocatePool2(
            POOL_FLAG_NON_PAGED,
            size_of::<DriverInitializationData>(),
            NVWIN_POOL_TAG,
        )
    };
    if raw.is_null() {
        return NtStatus::INSUFFICIENT_RESOURCES;
    }

    let mut now = 0;
    unsafe { crate::nt::KeQuerySystemTimePrecise(&mut now) };
    stock_answers::note_load(now);
    let init_data = raw.cast::<DriverInitializationData>();
    unsafe { DriverInitializationData::init_in_place(init_data) };
    let ddi_ver = unsafe { (*init_data).version };
    let status = unsafe { dxgk_initialize(driver_object, registry_path, init_data) };
    klog::record(
        b"DxgkInit",
        u64::from(ddi_ver),
        u64::from(status.raw() as u32),
        0,
        0,
    );
    unsafe {
        DbgPrintEx(
            DPFLTR_IHVVIDEO_ID,
            DPFLTR_ERROR_LEVEL,
            c"[nvdriver_wddm] DriverEntry DxgkInitialize(ver=0x%x) -> 0x%08x\n"
                .as_ptr()
                .cast(),
            DXGKDDI_INTERFACE_VERSION_WDDM2_0,
            status.raw() as u32,
        );
    }
    unsafe { ExFreePoolWithTag(raw, NVWIN_POOL_TAG) };
    if status.is_success() {
        let hook_st = unsafe { hook_major_functions(driver_object) };
        klog::record(b"HookMJ", u64::from(hook_st.raw() as u32), 0, 0, 0);
    }
    status
}

unsafe extern "system" fn dxgk_ddi_add_device(
    physical_device_object: *mut DeviceObject,
    miniport_device_context: *mut Pvoid,
) -> NtStatusRaw {
    if physical_device_object.is_null() || miniport_device_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }

    let raw = unsafe {
        ExAllocatePool2(
            POOL_FLAG_NON_PAGED,
            size_of::<WddmAdapterContext>(),
            NVWIN_POOL_TAG,
        )
    };
    if raw.is_null() {
        return NtStatus::INSUFFICIENT_RESOURCES.raw();
    }

    let ctx = raw.cast::<WddmAdapterContext>();
    unsafe {
        core::ptr::write_bytes(ctx, 0, 1);
        let c = &mut *ctx;
        c.physical_device_object = physical_device_object;
        c.dxgk_interface = DxgkInterface::empty();
        c.state_lock = SpinLock::uninit();
        c.state_lock.init();
        c.bar0_map = MappedBar0::unmapped();
        c.bar1_pa = 0;
        c.bar1_size = 0;
        c.d3d_q_head = AtomicU32::new(0);
        c.d3d_q_tail = AtomicU32::new(0);
        c.gsp_session = GspRuntimeSession::alloc_uninit();
        c.hw_exec = HwExecManager::alloc_uninit(&raw const c.shared);
        c.adapter = GpuAdapter::new_added();
        c.rm_server.init_zeroed();
        c.wddm_state.init_zeroed();
        c.display.init_zeroed();
        c.surface_memory = allocation::Memory::new(None);
    }
    // The number of its control device is the number of the card.
    let card = match unsafe { open_door() } {
        Ok(card) => card,
        Err(status) => {
            klog::record(b"AddDevice", u64::from(status.raw() as u32), 0, 0, 0);
            unsafe { free_card(ctx) };
            return status.raw();
        }
    };
    let c = unsafe { &mut *ctx };
    c.adapter.card = card;
    c.rm_server.set_client_range(u32::from(card));
    unsafe { *miniport_device_context = raw };
    klog::record(b"AddDevice", 0, u64::from(card), 0, 0);
    NtStatus::SUCCESS.raw()
}

/// Before the start of a card. Those of one driver file are of one kind, see [`crate::hw_exec::join_cards`].
fn join_cards(ctx: &mut WddmAdapterContext, family: ArchFamily) -> NtStatus {
    let ga10x = matches!(
        family,
        ArchFamily::Turing | ArchFamily::Ampere | ArchFamily::Ada
    );
    if !ctx.joined && !crate::hw_exec::join_cards(ga10x) {
        // `OneKind`: the card, and its family.
        klog::record(b"OneKind", u64::from(ctx.adapter.card), family as u64, 0, 0);
        return NtStatus::NOT_SUPPORTED;
    }
    ctx.joined = true;
    if !ga10x && ctx.fills.is_none() {
        ctx.fills = crate::paging_fill::Fills::new();
        if ctx.fills.is_none() {
            return NtStatus::INSUFFICIENT_RESOURCES;
        }
    }
    NtStatus::SUCCESS
}

fn leave_cards(ctx: &mut WddmAdapterContext) {
    if core::mem::take(&mut ctx.joined) {
        crate::hw_exec::leave_cards();
    }
}

/// Gives back the memory of a card that does not run.
///
/// # Safety
/// PASSIVE_LEVEL. Nobody uses `ctx` any more.
unsafe fn free_card(ctx: *mut WddmAdapterContext) {
    let c = unsafe { &mut *ctx };
    if !c.hw_exec.is_null() {
        unsafe { HwExecManager::teardown_and_free(c.hw_exec, None, &mut c.bar0_map) };
        c.hw_exec = core::ptr::null_mut();
    }
    if !c.gsp_session.is_null() {
        unsafe { GspRuntimeSession::destroy(c.gsp_session) };
        c.gsp_session = core::ptr::null_mut();
    }
    c.adapter.remove();
    unsafe { c.bar0_map.unmap() };
    leave_cards(c);
    c.fills = None;
    unsafe { ExFreePoolWithTag(ctx.cast(), NVWIN_POOL_TAG) };
}

/// Records the GPU's PCI config state (Vendor/Device, Command/Status, PM cap offset, PMCSR)
/// via `DxgkCbReadDeviceSpace` and returns it. `a=0xffffffffffffffff` means config space was
/// unreadable.
#[inline(never)]
fn log_pci_cfg(tag: &[u8], ctx: &WddmAdapterContext) -> Option<PciCfgSnapshot> {
    let snap = unsafe {
        read_pci_cfg_snapshot(
            ctx.dxgk_interface.dxgk_cb_read_device_space,
            ctx.dxgk_interface.device_handle,
        )
    };
    match snap {
        Some(s) => klog::record(
            tag,
            u64::from(s.vendor_device),
            u64::from(s.command_status),
            u64::from(s.pm_cap_offset),
            u64::from(s.pmcsr),
        ),
        None => klog::record(tag, u64::MAX, 0, 0, 0),
    }
    snap
}

/// If config space is readable but PCI Command Memory Space Enable (bit 1) is clear, sets it
/// through `DxgkCbWriteDeviceSpace` and logs `PrbMemEn` (`a` = write NTSTATUS, `b` = old
/// Command, `c` = new Command) followed by a `PrbCfgM` re-read.
///
/// Observed live on an RTX 5090 behind a USB4/TB5 bridge: `PrbCfg b=0x00100404` (bus master
/// on, memory decode off, PMCSR D0), so every BAR0 read returned all-ones.
#[inline(never)]
fn ensure_memory_decode(ctx: &WddmAdapterContext, snap: Option<PciCfgSnapshot>) {
    let Some(s) = snap else {
        return;
    };
    let Some(new_cmd) = pci_cfg::memory_decode_fix(s.command_status) else {
        return;
    };
    let old_cmd = (s.command_status & 0xffff) as u16;
    let st = unsafe {
        write_pci_command(
            ctx.dxgk_interface.dxgk_cb_write_device_space,
            ctx.dxgk_interface.device_handle,
            new_cmd,
        )
    };
    klog::record(
        b"PrbMemEn",
        u64::from(st as u32),
        u64::from(old_cmd),
        u64::from(new_cmd),
        0,
    );
    let _ = log_pci_cfg(b"PrbCfgM", ctx);
}

/// Probes BAR0 and, when the GPU answers all-ones (`INSUFFICIENT_RESOURCES` = `0x1a`), records
/// why and tries to recover instead of failing immediately:
///
/// 1. `PrbCfg`: PCI config snapshot (is the function present, is Memory Space enabled, D-state);
///    if Memory Space Enable is clear, set it (`PrbMemEn`, `PrbCfgM`).
/// 2. Polls `PMC_BOOT_0` every 50 ms for up to 1 s (`PrbPoll`), then re-probes.
/// 3. One sanctioned `pci.sys` reset via `try_function_level_reset` (`PrbRst`), BAR0 remap,
///    `PrbCfg2` snapshot, final re-probe.
///
/// Motivation: bare-metal RTX 5090 behind a USB4/Thunderbolt 5 eGPU enclosure (hot-plugged,
/// not POSTed by system firmware) reaches `DxgkDdiStartDevice` with BAR0 returning
/// `0xffffffff`, while the VFIO bring-up path always received a host-prepared device.
///
/// # Safety
/// Must be called from `DxgkDdiStartDevice` at `PASSIVE_LEVEL` with `ctx.bar0_map` mapped and
/// `ctx.dxgk_interface` populated.
#[inline(never)]
unsafe fn probe_with_recovery(
    ctx: &mut WddmAdapterContext,
    bar0: PciResourceBar,
    bar1: PciResourceBar,
    bar2: PciResourceBar,
) -> Result<ProbedIdentity, nv_win_abi::NvStatus> {
    let first = ctx
        .adapter
        .start_with_bars_mmio(bar0, bar1, bar2, &ctx.bar0_map);
    match first {
        Ok(_) => return first,
        Err(e) if e != nv_win_abi::NvStatus::INSUFFICIENT_RESOURCES => return first,
        Err(_) => {}
    }

    // Step 1: explain the all-ones read, and re-enable MMIO decoding if it is off.
    let snap = log_pci_cfg(b"PrbCfg", ctx);
    ensure_memory_decode(ctx, snap);

    // Step 2: give a freshly hot-plugged device time to start decoding MMIO.
    let wait_50ms: i64 = -500_000;
    let mut polls: u32 = 0;
    while polls < 20 {
        unsafe { KeDelayExecutionThread(0, 0, &wait_50ms) };
        polls += 1;
        if ctx.bar0_map.read32(NV_PMC_BOOT_0) != u32::MAX {
            break;
        }
    }
    klog::record(
        b"PrbPoll",
        u64::from(polls),
        u64::from(ctx.bar0_map.read32(NV_PMC_BOOT_0)),
        0,
        0,
    );
    if let Ok(id) = ctx
        .adapter
        .start_with_bars_mmio(bar0, bar1, bar2, &ctx.bar0_map)
    {
        return Ok(id);
    }

    // Step 3: one sanctioned pci.sys reset (pci.sys saves/restores config and BARs).
    klog::record(b"PrbRst", 0, 0, 0, 0);
    unsafe { ctx.bar0_map.unmap() };
    let rst = unsafe { try_function_level_reset(ctx.physical_device_object) };
    klog::record(b"PrbRstSt", u64::from(rst as u32), 0, 0, 0);
    let wait_250ms: i64 = -2_500_000;
    unsafe { KeDelayExecutionThread(0, 0, &wait_250ms) };
    let Some(remapped) = (unsafe { MappedBar0::map(bar0) }) else {
        return Err(nv_win_abi::NvStatus::INSUFFICIENT_RESOURCES);
    };
    ctx.bar0_map = remapped;
    let snap2 = log_pci_cfg(b"PrbCfg2", ctx);
    ensure_memory_decode(ctx, snap2);
    ctx.adapter
        .start_with_bars_mmio(bar0, bar1, bar2, &ctx.bar0_map)
}

fn ga10x_card(ctx: &WddmAdapterContext) -> crate::ga10x::Card {
    crate::ga10x::Card {
        number: ctx.adapter.card,
        pci_bus: ctx.rm_server.gpu_id() >> 8,
        errors: &raw const ctx.shared.errors,
    }
}

/// `DxgkCbReadDeviceSpace` or `DxgkCbWriteDeviceSpace` as the start code of GA10x wants it.
unsafe fn device_space(callback: Pvoid) -> Option<crate::ga10x::os::DeviceSpaceFn> {
    (!callback.is_null()).then(|| unsafe {
        core::mem::transmute::<Pvoid, crate::ga10x::os::DeviceSpaceFn>(callback)
    })
}

/// TU10x, GA10x and AD10x: starts GSP-RM (FWSEC-FRTS, Booter Load) and takes over what the rest of the driver needs from it.
/// `gsp.ready` tells whether it runs.
///
/// # Safety
/// PASSIVE_LEVEL, BAR0 is mapped, and no GSP-RM runs on the card.
#[inline(never)]
unsafe fn start_ga10x(
    ctx: &mut WddmAdapterContext,
    gsp: &mut GspRuntimeSession,
    identity: ProbedIdentity,
) {
    let (bar0, bar1, bar2) = (ctx.adapter.bar0, ctx.adapter.bar1, ctx.adapter.bar2);
    let live = unsafe {
        crate::ga10x::boot_live(
            ga10x_card(ctx),
            &ctx.bar0_map,
            bar1,
            bar2,
            bar0,
            ctx.dxgk_interface.device_handle,
            device_space(ctx.dxgk_interface.dxgk_cb_read_device_space),
            device_space(ctx.dxgk_interface.dxgk_cb_write_device_space),
        )
    };
    match live {
        Ok(l) if l.is_gmc() => {
            gsp.ga10x = l;
            gsp.ga10x.fill_static(&mut gsp.static_info);
            gsp.internal_subdevice = gsp.static_info.internal_subdevice;
            gsp.ready = true;
            if gsp.static_info.fb_length != 0 {
                ctx.rm_server.set_vram_total(gsp.static_info.fb_length);
            }
            if let Some(uuid) = board_uuid(gsp, &mut ctx.bar0_map) {
                ctx.rm_server.set_board_uuid(uuid);
            }
            gsp.read_board(&mut ctx.bar0_map, ctx.adapter.card);
            if !ctx.hw_exec.is_null() {
                unsafe { (*ctx.hw_exec).identity = Some(identity) };
            }
            klog::record(b"G10ADMIT", 1, gsp.static_info.fb_length, 0, 0);
            ctx.surface_memory = surface_memory(gsp, &mut ctx.bar0_map);
            let bar1_size = ctx.adapter.bar1.size;
            let processors = nv_win_core::rmapi::board::board_of(ctx.adapter.card).graphics(8);
            ctx.shared
                .own
                .set(gsp.ga10x.vram_own(bar1_size, processors));
            let seg_base = ctx.shared.own.end();
            unsafe {
                ga10x_bar1_physical(
                    &ctx.shared.own,
                    &mut ctx.bar0_map,
                    ctx.adapter.bar1.physical_address,
                    ctx.adapter.bar1.size,
                    seg_base,
                )
            };
            crate::ga10x::log_temp(&ctx.bar0_map, 0);
            unsafe { gsp.ga10x.start_monitor(&ctx.bar0_map) };
            unsafe { klog::flush_to_file() };
        }
        Ok(mut l) => {
            // R580 fallback: the WDDM layer speaks the 6xx RM API only.
            unsafe { l.shutdown() };
            klog::record(b"G10ADMIT", 0, 580, 0, 0);
        }
        Err(e) => klog::record(b"G10ADMIT", 0, e as u64, 0, 0),
    }
}

unsafe extern "system" fn dxgk_ddi_start_device(
    miniport_device_context: Pvoid,
    dxgk_start_info: *const DxgkStartInfo,
    dxgk_interface: *const DxgkInterface,
    number_of_video_present_sources: *mut u32,
    number_of_children: *mut u32,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || dxgk_interface.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }

    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    ctx.dxgk_interface = unsafe { *dxgk_interface };
    ctx.handles = unsafe { allocation::Handles::load(dxgk_interface) };
    ctx.late_callbacks = unsafe { vidpn::late_callbacks(dxgk_interface) };
    ctx.reserve_range = unsafe { DxgkInterface::reserve_callback(dxgk_interface) };
    if !dxgk_start_info.is_null() {
        let si = unsafe { &*dxgk_start_info };
        ctx.adapter_luid =
            (u64::from(si.adapter_luid_high as u32) << 32) | u64::from(si.adapter_luid_low);
    }
    ctx.nodes.reset();
    for f in &ctx.last_completed_fence {
        f.store(0, Ordering::Release);
    }
    ctx.d3d_q_head.store(0, Ordering::Release);
    ctx.d3d_q_tail.store(0, Ordering::Release);
    ctx.roots.clear();
    ctx.waiting_n.store(0, Ordering::Release);
    unsafe { ctx.gsp_lock.init() };
    ctx.sleep = power::Sleep::default();
    if ctx.hw_exec.is_null() {
        // `DxgkDdiStopDevice` has taken it.
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit(&raw const ctx.shared) };
    }
    ctx.rm_server.init_zeroed();
    ctx.rm_server.set_client_range(u32::from(ctx.adapter.card));

    // Query translated PCI BAR resources via `DXGKRNL_INTERFACE::DxgkCbGetDeviceInformation` (`+0x18`).
    let mut dev_info = DxgkDeviceInfo {
        miniport_device_context: core::ptr::null_mut(),
        physical_device_object: core::ptr::null_mut(),
        device_registry_path: UnicodeString::empty(),
        translated_resource_list: core::ptr::null(),
        system_memory_size: 0,
        highest_physical_address: 0,
        agp_aperture_base: 0,
        agp_aperture_size: 0,
        docking_state: 0,
        _pad: 0,
    };
    if let Some(get_info) = ctx.dxgk_interface.dxgk_cb_get_device_information {
        let st = unsafe { get_info(ctx.dxgk_interface.device_handle, &mut dev_info) };
        klog::record(
            b"GetDevInf",
            u64::from(st as u32),
            dev_info.translated_resource_list as u64,
            0,
            0,
        );
        if st < 0 {
            return st;
        }
    }

    // The processor for `NV0000_CTRL_CMD_SYSTEM_GET_CPU_INFO`, sampled once at PASSIVE_LEVEL.
    let processors = unsafe { crate::nt::KeQueryActiveProcessorCountEx(u16::MAX) };
    let cr4: u64;
    unsafe {
        core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags))
    };
    let cpu = crate::cpu_sample::capture(processors, cr4 & 0x200 != 0, || {
        let mut frequency = 0i64;
        let ticks = unsafe { crate::nt::KeQueryPerformanceCounter(&mut frequency) };
        (ticks as u64, frequency as u64)
    });
    ctx.rm_server
        .set_host_info(cpu, dev_info.system_memory_size);

    let (bar0, bar1, bar2) =
        unsafe { extract_all_bars_from_cm_resource_list(dev_info.translated_resource_list) };
    ctx.message_interrupt =
        unsafe { crate::pci::has_message_interrupt(dev_info.translated_resource_list) };
    klog::record_u64x2(b"StartBAR0", bar0.physical_address, bar0.size);
    ctx.bar1_pa = bar1.physical_address;
    ctx.bar1_size = bar1.size;
    klog::record_u64x2(b"StartBAR1", bar1.physical_address, bar1.size);
    klog::record_u64x2(b"StartBAR2", bar2.physical_address, bar2.size);
    unsafe {
        DbgPrintEx(
            DPFLTR_IHVVIDEO_ID,
            DPFLTR_ERROR_LEVEL,
            c"[nvdriver_wddm] StartDevice BAR0=0x%llx(0x%llx) BAR1=0x%llx(0x%llx) BAR2=0x%llx(0x%llx)\n"
                .as_ptr()
                .cast(),
            bar0.physical_address,
            bar0.size,
            bar1.physical_address,
            bar1.size,
            bar2.physical_address,
            bar2.size,
        );
    }
    let Some(mapped) = (unsafe { MappedBar0::map(bar0) }) else {
        return NtStatus::INSUFFICIENT_RESOURCES.raw();
    };
    ctx.bar0_map = mapped;

    let identity = match unsafe { probe_with_recovery(ctx, bar0, bar1, bar2) } {
        Ok(id) => id,
        Err(nv_err) => {
            // What the card answered: a chip or a PCI ID that is not in the tables is refused here.
            let [boot0, boot42, pci_id] = [
                NV_PMC_BOOT_0,
                nv_win_core::gpu::chip_arch::NV_PMC_BOOT_42,
                nv_win_core::gpu::NV_PCFG_VENDOR_DEVICE,
            ]
            .map(|at| u64::from(ctx.bar0_map.read32(at)));
            klog::record(b"ProbeErr", u64::from(nv_err.0), boot0, boot42, pci_id);
            unsafe {
                DbgPrintEx(
                    DPFLTR_IHVVIDEO_ID,
                    DPFLTR_ERROR_LEVEL,
                    c"[nvdriver_wddm] StartDevice probe failed nv=0x%x\n"
                        .as_ptr()
                        .cast(),
                    nv_err.0,
                );
                ctx.bar0_map.unmap();
            }
            return NtStatus::from_nv_status(nv_err).raw();
        }
    };

    klog::record(
        b"ProbeOK",
        u64::from(identity.boot0),
        u64::from(identity.boot42),
        u64::from(identity.boot_id.chip_id),
        u64::from(identity.arch_family as u32),
    );
    let joined = join_cards(ctx, identity.arch_family);
    if !joined.is_success() {
        return joined.raw();
    }

    unsafe {
        DbgPrintEx(
            DPFLTR_IHVVIDEO_ID,
            DPFLTR_ERROR_LEVEL,
            c"[nvdriver_wddm] StartDevice probed boot0=0x%08x boot42=0x%08x chip_id=0x%x arch=%u\n"
                .as_ptr()
                .cast(),
            identity.boot0,
            identity.boot42,
            identity.boot_id.chip_id,
            identity.arch_family as u32,
        );
    }

    // Attempt live DriverStore GSP-RM boot (coherent DMA + FSP CoT + WPR2 + LibOS3 + R620 MCTP).
    // Pre-GSP GPUs or unstaged environments cleanly fall back to local RmServer mode.
    if !ctx.gsp_session.is_null() {
        let mut sbr_restart_pending = false;
        if identity.arch_family == nv_win_core::gpu::chip_arch::ArchFamily::Blackwell2 {
            // Wait up to 6 seconds for FSP GFW/ROM boot to finish (`THERM_FSP_BOOT_COMPLETE == 0xff`).
            // Right after a PCIe Secondary Bus Reset, FSP temporarily holds `WPR2_LO=0, WPR2_HI=0x0e00`
            // until FSP boot completes and clears WPR2 to `0x7ffffe00..0x0`.
            let mut waited_ms: u32 = 0;
            let mut fsp_done = ctx
                .bar0_map
                .read32(nv_win_core::gpu::fsp::THERM_FSP_BOOT_COMPLETE);
            let wait_50ms: i64 = -500_000;
            while (fsp_done & 0xff) != nv_win_core::gpu::fsp::FSP_BOOT_SUCCESS && waited_ms < 6_000
            {
                unsafe { crate::nt::KeDelayExecutionThread(0, 0, &wait_50ms) };
                waited_ms += 50;
                fsp_done = ctx
                    .bar0_map
                    .read32(nv_win_core::gpu::fsp::THERM_FSP_BOOT_COMPLETE);
            }
            let wpr_lo = ctx
                .bar0_map
                .read32(nv_win_core::gpu::gsp_boot::NV_PFB_PRI_MMU_WPR2_ADDR_LO);
            let wpr_hi = ctx
                .bar0_map
                .read32(nv_win_core::gpu::gsp_boot::NV_PFB_PRI_MMU_WPR2_ADDR_HI);
            klog::record(
                b"FspWait",
                u64::from(waited_ms),
                u64::from(fsp_done),
                u64::from(wpr_lo),
                u64::from(wpr_hi),
            );

            // If FSP boot is complete AND WPR2 is still latched from a prior abnormal GSP shutdown,
            // invoke Windows `pci.sys`'s sanctioned `GUID_DEVICE_RESET_INTERFACE_STANDARD` V2 reset
            // to clear WPR2 cleanly without rebooting the VM.
            if (fsp_done & 0xff) == nv_win_core::gpu::fsp::FSP_BOOT_SUCCESS
                && nv_win_core::gpu::gsp_boot::is_wpr2_up(&ctx.bar0_map)
            {
                klog::record(b"FlrTrig", u64::from(wpr_lo), u64::from(wpr_hi), 0, 0);
                unsafe { ctx.bar0_map.unmap() };
                let flr_st = unsafe { try_function_level_reset(ctx.physical_device_object) };
                if flr_st == crate::nt::STATUS_PENDING {
                    // Async `SecondaryBusReset` causes Windows PnP to immediately Stop/Remove/Start
                    // this device stack onto the freshly reset GPU; skip GSP boot on the dying instance.
                    klog::record(b"FlrPend", u64::from(flr_st as u32), 0, 0, 0);
                    sbr_restart_pending = true;
                } else {
                    let wait_250ms: i64 = -2_500_000;
                    unsafe { crate::nt::KeDelayExecutionThread(0, 0, &wait_250ms) };
                    if let Some(remapped) = unsafe { MappedBar0::map(bar0) } {
                        ctx.bar0_map = remapped;
                        let mut post_ms: u32 = 0;
                        let mut post_fsp = ctx
                            .bar0_map
                            .read32(nv_win_core::gpu::fsp::THERM_FSP_BOOT_COMPLETE);
                        while (post_fsp & 0xff) != nv_win_core::gpu::fsp::FSP_BOOT_SUCCESS
                            && post_ms < 6_000
                        {
                            unsafe { crate::nt::KeDelayExecutionThread(0, 0, &wait_50ms) };
                            post_ms += 50;
                            post_fsp = ctx
                                .bar0_map
                                .read32(nv_win_core::gpu::fsp::THERM_FSP_BOOT_COMPLETE);
                        }
                        klog::record(
                            b"FlrPost",
                            u64::from(flr_st as u32),
                            u64::from(post_fsp),
                            u64::from(
                                ctx.bar0_map.read32(
                                    nv_win_core::gpu::gsp_boot::NV_PFB_PRI_MMU_WPR2_ADDR_LO,
                                ),
                            ),
                            u64::from(
                                ctx.bar0_map.read32(
                                    nv_win_core::gpu::gsp_boot::NV_PFB_PRI_MMU_WPR2_ADDR_HI,
                                ),
                            ),
                        );
                    }
                }
            }
        }
        if !sbr_restart_pending {
            let pci_bus = if !dev_info.translated_resource_list.is_null() {
                let rl = unsafe { &*dev_info.translated_resource_list };
                if rl.count > 0 {
                    rl.list[0].bus_number
                } else {
                    0
                }
            } else {
                0
            };
            if pci_bus != 0 {
                ctx.rm_server.set_gpu_id(pci_bus << 8);
                ctx.rm_server.set_mainboard(crate::pci::mainboard(pci_bus));
            }
            let gsp = unsafe { &mut *ctx.gsp_session };
            let mut gsp_res = unsafe {
                gsp.try_start_live(&mut ctx.bar0_map, identity, bar0, bar1, bar2, pci_bus)
            };
            let mut flr_restart_pending = false;
            // If GB202 GSP boot failed (e.g. prior FECS/GR fault left GPU dirty even with WPR2 clear),
            // trigger sanctioned PCIe FLR/SBR via pci.sys and retry GSP boot once. Do NOT trigger FLR
            // or poll Blackwell FSP registers on non-Blackwell2 GPUs where try_start_live cleanly
            // returns NOT_SUPPORTED for local/Pre-GSP fallback.
            if identity.arch_family == nv_win_core::gpu::chip_arch::ArchFamily::Blackwell2
                && !gsp.ready
                && gsp_res.is_err()
                && gsp_res != Err(nv_win_abi::NvStatus::NOT_SUPPORTED)
            {
                klog::record(b"GspFlr", 1, 0, 0, 0);
                unsafe { ctx.bar0_map.unmap() };
                let flr_st = unsafe { try_function_level_reset(ctx.physical_device_object) };
                if flr_st == crate::nt::STATUS_PENDING {
                    flr_restart_pending = true;
                    klog::record(b"FlrPend", u64::from(flr_st as u32), 1, 0, 0);
                } else {
                    let wait_250ms: i64 = -2_500_000;
                    let wait_50ms: i64 = -500_000;
                    unsafe { crate::nt::KeDelayExecutionThread(0, 0, &wait_250ms) };
                    if let Some(remapped) = unsafe { MappedBar0::map(bar0) } {
                        ctx.bar0_map = remapped;
                        let mut post_ms: u32 = 0;
                        while (ctx
                            .bar0_map
                            .read32(nv_win_core::gpu::fsp::THERM_FSP_BOOT_COMPLETE)
                            & 0xff)
                            != nv_win_core::gpu::fsp::FSP_BOOT_SUCCESS
                            && post_ms < 6_000
                        {
                            unsafe { crate::nt::KeDelayExecutionThread(0, 0, &wait_50ms) };
                            post_ms += 50;
                        }
                        gsp_res = unsafe {
                            gsp.try_start_live(
                                &mut ctx.bar0_map,
                                identity,
                                bar0,
                                bar1,
                                bar2,
                                pci_bus,
                            )
                        };
                    }
                }
            }
            if gsp.ready && gsp.static_info.fb_length != 0 {
                ctx.rm_server.set_vram_total(gsp.static_info.fb_length);
            } else {
                // Probe VRAM size from BAR0: prefer NV_USABLE_FB_SIZE_IN_MB (0x1183a4, Ampere+/GB202),
                // then NV_PFB_PRI_MMU_LOCAL_MEMORY_RANGE (0x100ce0, Turing+ / Open-IOV vGPU),
                // falling back to legacy NV_PFB_CSTATUS (0x10020c, bits [31:20]) so non-GB202 GPUs
                // and vGPUs report exact VRAM rather than the 32 GiB GB202 default.
                let usable_mb = ctx.bar0_map.read32(0x0011_83a4);
                let lmr = ctx.bar0_map.read32(0x0010_0ce0);
                let cstatus = ctx.bar0_map.read32(0x0010_020c);
                let lmr_bytes = if lmr != 0 && lmr != u32::MAX {
                    let mag = u64::from((lmr >> 4) & 0x3f);
                    let scale = (lmr & 0xf).min(20);
                    let ecc = (lmr >> 30) & 1;
                    let raw = mag.checked_shl(scale + 20).unwrap_or(0);
                    if ecc != 0 {
                        (raw / 16) * 15
                    } else {
                        raw
                    }
                } else {
                    0
                };
                let cstatus_bytes = if cstatus != u32::MAX {
                    u64::from(cstatus & 0xfff0_0000)
                } else {
                    0
                };
                let probed_bytes =
                    if usable_mb >= 64 && usable_mb != u32::MAX && usable_mb <= 512 * 1024 {
                        u64::from(usable_mb) << 20
                    } else if lmr_bytes >= (64u64 << 20) && lmr_bytes <= (512u64 << 30) {
                        lmr_bytes
                    } else if cstatus_bytes >= (64u64 << 20) {
                        cstatus_bytes
                    } else {
                        0
                    };
                klog::record(
                    b"VramPrb",
                    u64::from(usable_mb),
                    u64::from(lmr),
                    probed_bytes >> 20,
                    u64::from(cstatus),
                );
                if probed_bytes >= (64u64 << 20) {
                    ctx.rm_server.set_vram_total(probed_bytes);
                }
            }
            // VRAM segment: the unreserved frame buffer from address 0, as GSP-RM reports it.
            // Klog "VramSeg" (MiB): a = segment size, b = region count, c = end of the first
            // region, d = BAR1 size.
            {
                let regions: &[nv_win_core::gpu::gsp_rpc::FbRegion] = if gsp.ready {
                    let n = (gsp.static_info.fb_region_count as usize)
                        .min(gsp.static_info.fb_regions.len());
                    &gsp.static_info.fb_regions[..n]
                } else {
                    &[]
                };
                ctx.vram_segment_size = nv_win_core::gpu::vram_layout::vram_segment_size(
                    ctx.adapter.bar1.size,
                    regions,
                );
                let first_end = regions.first().map_or(0, |r| r.limit.wrapping_add(1));
                klog::record(
                    b"VramSeg",
                    ctx.vram_segment_size >> 20,
                    regions.len() as u64,
                    first_end >> 20,
                    ctx.adapter.bar1.size >> 20,
                );
            }
            // Ensure GB202 BAR1 is in PHYSICAL VID_MEM mode (base 0) so CPU BAR1 writes
            // (D3DKMTLock2 on Segment 1) land 1:1 at the exact VRAM offset mapped by GPU PTEs.
            let b1_lo_before = ctx.bar0_map.read32(0x00b8_0f60);
            if gsp.ready && b1_lo_before != u32::MAX && (b1_lo_before & 0x200) != 0 {
                ctx.bar0_map.write32(0x00b8_0f60, 0);
                ctx.bar0_map.write32(0x00b8_0f64, 0);
                let mut spins = 0u32;
                while (ctx.bar0_map.read32(0x00b8_0f60) & 0x3) != 0 && spins < 10_000 {
                    core::hint::spin_loop();
                    spins += 1;
                }
            }
            let b1_lo_after = ctx.bar0_map.read32(0x00b8_0f60);
            let (mut b1_orig, mut b1_rd) = (0u32, 0u32);
            if gsp.ready && bar1.physical_address != 0 {
                let p = unsafe {
                    crate::nt::MmMapIoSpaceEx(
                        bar1.physical_address + 0x0010_0000,
                        0x1000,
                        crate::nt::PAGE_READWRITE | crate::nt::PAGE_NOCACHE,
                    )
                };
                if !p.is_null() {
                    let u = p.cast::<u32>();
                    b1_orig = unsafe { core::ptr::read_volatile(u) };
                    unsafe { core::ptr::write_volatile(u, 0x1234_5678) };
                    b1_rd = unsafe { core::ptr::read_volatile(u) };
                    unsafe { core::ptr::write_volatile(u, b1_orig) };
                    unsafe { crate::nt::MmUnmapIoSpace(p, 0x1000) };
                }
            }
            klog::record(
                b"Bar1Cfg",
                u64::from(b1_lo_before),
                u64::from(b1_lo_after),
                u64::from(b1_orig),
                u64::from(b1_rd),
            );
            klog::record(
                b"GspDone",
                u64::from(gsp.ready),
                u64::from(gsp_res.err().map_or(0u32, |e| e.0)),
                u64::from(pci_bus),
                u64::from(b1_lo_after),
            );
            unsafe {
                DbgPrintEx(
                    DPFLTR_IHVVIDEO_ID,
                    DPFLTR_ERROR_LEVEL,
                    c"[nvdriver_wddm] StartDevice GSP ready=%u res=0x%x\n"
                        .as_ptr()
                        .cast(),
                    u32::from(gsp.ready),
                    gsp_res.err().map_or(0u32, |e| e.0),
                );
            }
            // Without a live GSP-RM the adapter must not be admitted: DriverCaps / PhysicalAdapterCaps
            // still advertise GpuMmu + a dedicated paging node, and VidMm then bugchecks 0x7E in
            // `VIDMM_GLOBAL::InitPagingProcessVaSpace` on every boot (observed [O] on GA106 10de:2504,
            // issue #55). Fail StartDevice so PnP reports a clean Code 10 and dxgkrnl calls
            // `DxgkDdiRemoveDevice`, which tears the session, adapter and BAR0 mapping down.
            if !nv_win_core::gpu::gsp_boot::start_device_admissible(gsp.ready, flr_restart_pending)
            {
                // GA10x and AD10x (issue #2): boot GSP-RM through FWSEC-FRTS + Booter Load. The chips in
                // `ga10x_admit` go on to WDDM; on the others only the outcome is recorded and GSP-RM unloaded again.
                if crate::ga10x::starts_gsp(identity.arch_family, identity.boot_id.implementation) {
                    if !crate::ga10x::admit_chip(
                        identity.arch_family,
                        identity.boot_id.implementation,
                    ) {
                        let rc = unsafe {
                            crate::ga10x::boot_probe(
                                ga10x_card(ctx),
                                &ctx.bar0_map,
                                bar1,
                                bar2,
                                bar0,
                                ctx.dxgk_interface.device_handle,
                                device_space(ctx.dxgk_interface.dxgk_cb_read_device_space),
                                device_space(ctx.dxgk_interface.dxgk_cb_write_device_space),
                            )
                        };
                        klog::record(b"G10probe", rc as u64, 0, 0, 0);
                    } else if crate::ga10x::admit_marker_claim(ctx.rm_server.gpu_id() >> 8) {
                        unsafe { start_ga10x(ctx, gsp, identity) };
                    } else {
                        klog::record(b"G10ADMIT", 0, 0x10c, 0, 0); // lock left by a start that crashed
                    }
                }
                if gsp.ready {
                    // GA10x admitted: carry on with StartDevice.
                } else {
                    klog::record(
                        b"GspNoAdm",
                        u64::from(gsp_res.err().map_or(0u32, |e| e.0)),
                        u64::from(identity.boot_id.chip_id),
                        0,
                        0,
                    );
                    unsafe { klog::flush_to_file() };
                    return NtStatus::NOT_SUPPORTED.raw();
                }
            }
        }
    }

    // Known now that GSP-RM runs.
    ctx.rm_server
        .set_segment_bytes(unsafe { memory_for_windows(ctx) });
    vidpn::open(ctx);
    unsafe { card_runs(ctx) };
    unsafe { start_hw_completion_poller(ctx) };

    let (sources, children) = vidpn::counts(ctx).unwrap_or((1, 1));
    if !number_of_video_present_sources.is_null() {
        unsafe { *number_of_video_present_sources = sources };
    }
    if !number_of_children.is_null() {
        unsafe { *number_of_children = children };
    }
    unsafe { klog::flush_to_file() };
    NtStatus::SUCCESS.raw()
}

/// Asks GSP-RM what the memory system can do with compressed surfaces. Klog "MemSys": status, the switches (byte 0 "one to one",
/// byte 2 raw mode), size and shift of a compression page, and the level 2 caches.
#[inline(never)]
fn surface_memory(gsp: &mut GspRuntimeSession, bar0: &mut MappedBar0) -> allocation::Memory {
    /// `NV2080_CTRL_CMD_INTERNAL_MEMSYS_GET_STATIC_CONFIG`
    const MEMSYS_GET_STATIC_CONFIG: u32 = 0x2080_0a1c;
    let mut config = [0u8; 0x28];
    let status = gsp
        .forward_rm_control_live(bar0, MEMSYS_GET_STATIC_CONFIG, &mut config)
        .unwrap_or_else(|status| status);
    let word = |at: usize| u64::from_le_bytes(config[at..at + 8].try_into().unwrap());
    klog::record(
        b"MemSys",
        u64::from(status.0),
        word(0),
        word(0x14),
        word(0x20),
    );
    allocation::Memory::new((status == NvStatus::OK).then_some(&config))
}

/// Takes the channels off the card and ends GSP-RM. Jobs that wait for a channel stay where they are.
///
/// # Safety
/// PASSIVE_LEVEL, BAR0 is mapped, and Windows calls nothing else meanwhile.
unsafe fn stop_hardware(ctx: &mut WddmAdapterContext) {
    unsafe { ctx.interrupts.disable(&mut ctx.bar0_map) };
    unsafe { stop_hw_completion_poller(ctx) };
    ended::finish(ctx);
    vidpn::close(ctx);
    // Wait for in-flight escapes / admin IOCTLs to finish their GSP RPCs before teardown.
    let _gsp_guard = GspLockGuard::acquire(&ctx.gsp_lock);
    if !ctx.hw_exec.is_null() {
        let gsp_opt = if ctx.gsp_session.is_null() {
            None
        } else {
            Some(unsafe { &mut *ctx.gsp_session })
        };
        unsafe { HwExecManager::teardown_and_free(ctx.hw_exec, gsp_opt, &mut ctx.bar0_map) };
        ctx.hw_exec = core::ptr::null_mut();
    }
    if !ctx.gsp_session.is_null() {
        unsafe { (*ctx.gsp_session).stop_live(&mut ctx.bar0_map) };
    }
}

unsafe extern "system" fn dxgk_ddi_stop_device(miniport_device_context: Pvoid) -> NtStatusRaw {
    klog::record(b"StopDevice", 0, 0, 0, 0);
    if miniport_device_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx_ptr = miniport_device_context.cast::<WddmAdapterContext>();
    card_stops(ctx_ptr);
    let ctx = unsafe { &mut *ctx_ptr };
    unsafe { stop_hardware(ctx) };
    // Leave `nodes` intact until StartDevice resets them.
    for f in &ctx.last_completed_fence {
        f.store(0, Ordering::Release);
    }
    ctx.d3d_q_head.store(0, Ordering::Release);
    ctx.d3d_q_tail.store(0, Ordering::Release);
    ctx.adapter.stop();
    unsafe { ctx.bar0_map.unmap() };
    leave_cards(ctx);
    unsafe { klog::flush_to_file() };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_remove_device(miniport_device_context: Pvoid) -> NtStatusRaw {
    klog::record(b"RemoveDevice", 0, 0, 0, 0);
    crate::admin::log_open();
    unsafe { klog::flush_to_file() };
    if miniport_device_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx_ptr = miniport_device_context.cast::<WddmAdapterContext>();
    card_stops(ctx_ptr);
    let ctx = unsafe { &mut *ctx_ptr };
    unsafe { ctx.interrupts.disable(&mut ctx.bar0_map) };
    unsafe { stop_hw_completion_poller(ctx) };
    let card = ctx.adapter.card;
    unsafe { free_card(ctx_ptr) };
    unsafe { close_door(card) };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_dispatch_io_request(
    _miniport_device_context: Pvoid,
    _vid_pn_source_id: u32,
    _video_request_packet: Pvoid,
) -> NtStatusRaw {
    NtStatus::NOT_SUPPORTED.raw()
}

unsafe extern "system" fn dxgk_ddi_query_child_relations(
    miniport_device_context: Pvoid,
    child_relations: Pvoid,
    child_relations_size: u32,
) -> NtStatusRaw {
    // Exact x64 WDK `sizeof(DXGK_CHILD_DESCRIPTOR) == 0x1c` (28 B).
    // `StartDevice` reports `*number_of_children = 1`, so `dxgkrnl` allocates `2 * 0x1c = 0x38` B
    // (1 child descriptor + 1 zero-terminated `TypeUninitialized` sentinel).
    const CHILD_DESC_SIZE: usize = 0x1c;
    if miniport_device_context.is_null()
        || child_relations.is_null()
        || (child_relations_size as usize) < CHILD_DESC_SIZE * 2
    {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let buf = unsafe {
        core::slice::from_raw_parts_mut(child_relations.cast::<u8>(), child_relations_size as usize)
    };
    for b in buf.iter_mut() {
        *b = core::hint::black_box(0);
    }
    if let Some(screens) = unsafe {
        (*miniport_device_context.cast::<WddmAdapterContext>())
            .screens
            .get()
    } {
        vidpn::children(screens, buf);
        klog::record(b"ChildRel", u64::from(child_relations_size), 1, 0, 0);
        return NtStatus::SUCCESS.raw();
    }
    // Entry 0: TypeVideoOutput (1), DisplayPortExternal (10), MOA_NONE (1),
    // HpdAwarenessPolled (3), AcpiUid = 0, ChildUid = 0x100.
    buf[0x00..0x04].copy_from_slice(&1u32.to_le_bytes()); // ChildDeviceType = TypeVideoOutput
    buf[0x04..0x08].copy_from_slice(&10u32.to_le_bytes()); // InterfaceTechnology = DisplayPortExternal
    buf[0x08..0x0c].copy_from_slice(&1u32.to_le_bytes()); // MonitorOrientationAwareness = D3DKMDT_MOA_NONE
    buf[0x0c] = 0; // SupportsSdtvModes = FALSE
    buf[0x10..0x14].copy_from_slice(&3u32.to_le_bytes()); // HpdAwareness = HpdAwarenessPolled
    buf[0x14..0x18].copy_from_slice(&0u32.to_le_bytes()); // AcpiUid = 0
    buf[0x18..0x1c].copy_from_slice(&0x100u32.to_le_bytes()); // ChildUid = 0x100
    klog::record(b"ChildRel", u64::from(child_relations_size), 0, 0, 0);
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_query_child_status(
    miniport_device_context: Pvoid,
    child_status: *mut DxgkChildStatus,
    _non_destructive_only: u8,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || child_status.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    let uid = unsafe { (*child_status).child_uid };
    let connected = match unsafe { ctx.screens.get() } {
        Some(screens) => vidpn::is_connected(screens, uid),
        None => ctx
            .display
            .heads
            .iter()
            .any(|h| h.target_uid == uid && h.connected),
    };
    unsafe { (*child_status).value = u8::from(connected) };
    klog::record(b"ChildStat", u64::from(uid), u64::from(connected), 0, 0);
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_query_device_descriptor(
    miniport_device_context: Pvoid,
    _child_uid: u32,
    descriptor: *mut DxgkDeviceDescriptor,
) -> NtStatusRaw {
    klog::record(b"QDevDesc", u64::from(_child_uid), 0, 0, 0);
    if miniport_device_context.is_null() || descriptor.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    let desc = unsafe { &*descriptor };
    if desc.descriptor_buffer.is_null() || desc.descriptor_length == 0 {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let out = unsafe {
        core::slice::from_raw_parts_mut(
            desc.descriptor_buffer.cast::<u8>(),
            desc.descriptor_length as usize,
        )
    };
    if let Some(screens) = unsafe { ctx.screens.get() } {
        return vidpn::edid(screens, _child_uid, desc.descriptor_offset as usize, out);
    }
    match ctx.display.read_edid(desc.descriptor_offset as usize, out) {
        Ok(_) => NtStatus::SUCCESS.raw(),
        Err(e) => NtStatus::from_nv_status(e).raw(),
    }
}

unsafe extern "system" fn dxgk_ddi_recommend_functional_vid_pn(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    klog::record(b"RecVidPn", 0, 0, 0, 0);
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    if !unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() }
        .screens
        .is_empty()
    {
        return vidpn::YOU_CHOOSE;
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_is_supported_vid_pn(
    miniport_device_context: Pvoid,
    args: *mut DxgkArgIsSupportedVidPn,
) -> NtStatusRaw {
    klog::record(b"IsSupVPn", 0, 0, 0, 0);
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    let supported = unsafe { ctx.screens.get() }.is_none_or(|screens| {
        vidpn::is_supported(ctx, screens, unsafe { (*args).h_desired_vid_pn })
    });
    unsafe { (*args).is_vid_pn_supported = u8::from(supported) };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_recommend_monitor_modes(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    match unsafe { ctx.screens.get() } {
        Some(screens) => unsafe { vidpn::monitor_modes(screens, args) },
        None => NtStatus::SUCCESS.raw(),
    }
}

unsafe extern "system" fn dxgk_ddi_enum_vid_pn_cofunc_modality(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    let Some(screens) = (unsafe { ctx.screens.get() }) else {
        return NtStatus::SUCCESS.raw();
    };
    // DXGKARG_ENUMVIDPNCOFUNCMODALITY: the VidPn, the kind of the pivot, its source and its target.
    let vidpn = unsafe { args.cast::<Pvoid>().read() };
    let [kind, source, target] = unsafe { args.cast::<u8>().add(8).cast::<[u32; 3]>().read() };
    let status = vidpn::modality(ctx, screens, vidpn, (kind, source, target));
    klog::record(
        b"Cofunc",
        u64::from(kind),
        u64::from(source),
        u64::from(target),
        u64::from(status as u32),
    );
    status
}

unsafe extern "system" fn dxgk_ddi_set_vid_pn_source_address(
    miniport_device_context: Pvoid,
    args: *const DxgkArgSetVidPnSourceAddress,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let arg = unsafe { &*args };
    let adapter = miniport_device_context.cast::<WddmAdapterContext>();
    if !unsafe { &(*adapter).screens }.is_empty() {
        let flags = unsafe { args.cast::<u8>().add(0x228).cast::<u32>().read() };
        let (source, segment) = (arg.vid_pn_source_id, arg.primary_segment);
        let now = flags & 2 != 0;
        unsafe {
            vidpn::show(
                adapter,
                source,
                segment,
                arg.primary_address,
                arg.h_allocation,
                now,
            )
        };
        return NtStatus::SUCCESS.raw();
    }
    let ctx = unsafe { &mut *adapter };
    NtStatus::from_nv_status(
        ctx.display.flip_primary(
            arg.vid_pn_source_id,
            arg.primary_segment,
            ctx.segments
                .gpu_pa(arg.primary_segment, arg.primary_address),
            1,
            Some(&mut ctx.bar0_map),
        ),
    )
    .raw()
}

unsafe extern "system" fn dxgk_ddi_set_vid_pn_source_address_mpo3(
    miniport_device_context: Pvoid,
    args: *mut DxgkArgSetVidPnSourceAddressMpo3,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let arg = unsafe { &mut *args };
    let adapter = miniport_device_context.cast::<WddmAdapterContext>();
    if !unsafe { &(*adapter).screens }.is_empty() {
        unsafe { vidpn::show_planes(adapter, arg) };
        return NtStatus::SUCCESS.raw();
    }
    let ctx = unsafe { &mut *adapter };
    NtStatus::from_nv_status(ctx.display.flip_primary(
        arg.vid_pn_source_id,
        2,
        0,
        arg.plane_count,
        Some(&mut ctx.bar0_map),
    ))
    .raw()
}

unsafe extern "system" fn dxgk_ddi_set_vid_pn_source_visibility(
    miniport_device_context: Pvoid,
    args: *const DxgkArgSetVidPnSourceVisibility,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    if let Some(screens) = unsafe { ctx.screens.get() } {
        klog::record(
            b"Visible",
            u64::from(arg.vid_pn_source_id),
            u64::from(arg.visible),
            0,
            0,
        );
        if arg.visible == 0 {
            screens.blank(&mut ctx.bar0_map, arg.vid_pn_source_id);
        } else {
            screens.show_again(&mut ctx.bar0_map, arg.vid_pn_source_id);
        }
        return NtStatus::SUCCESS.raw();
    }
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    NtStatus::from_nv_status(
        ctx.display
            .set_visibility(arg.vid_pn_source_id, arg.visible != 0),
    )
    .raw()
}

unsafe extern "system" fn dxgk_ddi_commit_vid_pn(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    if !ctx.screens.is_empty() {
        let vidpn = unsafe { args.cast::<Pvoid>().read() };
        klog::record(b"CommitVp", 0, 0, 0, 0);
        return if vidpn::commit(ctx, vidpn) {
            NtStatus::SUCCESS.raw()
        } else {
            NtStatus::UNSUCCESSFUL.raw()
        };
    }
    let _gsp_guard = GspLockGuard::acquire(&ctx.gsp_lock);
    NtStatus::from_nv_status(ctx.display.commit_mode(0, DisplayMode::UHD_4K_60)).raw()
}

unsafe extern "system" fn dxgk_ddi_update_active_vid_pn_present_path(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_get_scan_line(
    miniport_device_context: Pvoid,
    args: *mut DxgkArgGetScanLine,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &mut *args };
    if let Some(screens) = unsafe { ctx.screens.get() } {
        let line = screens.line(&ctx.bar0_map, arg.vid_pn_target_id);
        let (line, blank) = line.unwrap_or((0, true));
        arg.scan_line = line;
        arg.in_vertical_blank = u8::from(blank);
        return NtStatus::SUCCESS.raw();
    }
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    match ctx.display.get_scanline(arg.vid_pn_target_id) {
        Ok((sl, vb)) => {
            arg.scan_line = sl;
            arg.in_vertical_blank = u8::from(vb);
            NtStatus::SUCCESS.raw()
        }
        Err(e) => NtStatus::from_nv_status(e).raw(),
    }
}

/// Windows wants to hear of each picture (`DXGK_INTERRUPT_CRTC_VSYNC`), or no more.
fn report_pictures(ctx: &mut WddmAdapterContext, kind: u32, source: Option<u32>, on: bool) {
    if let (3, Some(screens)) = (kind, unsafe { ctx.screens.get() }) {
        screens.notify(&mut ctx.bar0_map, source, on);
    }
}

unsafe extern "system" fn dxgk_ddi_control_interrupt2(
    miniport_device_context: Pvoid,
    arg: DxgkArgControlInterrupt2,
) -> NtStatusRaw {
    klog::record(
        b"CtrlInt2",
        arg.interrupt_type as u64,
        arg.interrupt_state as u64,
        0,
        0,
    );
    if miniport_device_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let enable = arg.interrupt_state != 0;
    report_pictures(ctx, arg.interrupt_type, None, arg.interrupt_state == 0);
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    let _ = ctx.display.control_vsync(0, enable);
    NtStatus::from_nv_status(ctx.wddm_state.control_interrupt(arg.interrupt_type, enable)).raw()
}

unsafe extern "system" fn dxgk_ddi_control_interrupt3(
    miniport_device_context: Pvoid,
    args: *const DxgkArgControlInterrupt3,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    let enable = arg.interrupt_state != 0;
    let on = arg.interrupt_state == 0;
    report_pictures(ctx, arg.interrupt_type, Some(arg.vid_pn_source_id), on);
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    let _ = ctx.display.control_vsync(arg.vid_pn_source_id, enable);
    NtStatus::from_nv_status(ctx.wddm_state.control_interrupt(arg.interrupt_type, enable)).raw()
}

unsafe extern "system" fn dxgk_ddi_set_power_state(
    miniport_device_context: Pvoid,
    hardware_uid: u32,
    device_power_state: u32,
    action_type: u32,
) -> NtStatusRaw {
    klog::record(
        b"SetPwr",
        u64::from(hardware_uid),
        u64::from(device_power_state),
        u64::from(action_type),
        0,
    );
    if miniport_device_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    if !unsafe { power::set(ctx, hardware_uid, device_power_state, action_type) } {
        return NtStatus::UNSUCCESSFUL.raw();
    }
    NtStatus::from_nv_status(ctx.wddm_state.set_power_state(device_power_state)).raw()
}

unsafe extern "system" fn dxgk_ddi_reset_device(_miniport_device_context: Pvoid) {}
unsafe extern "system" fn dxgk_ddi_query_dependent_engine_group(
    _miniport_device_context: Pvoid,
    p_args: Pvoid,
) -> NtStatusRaw {
    if !p_args.is_null() {
        // DXGKARG_QUERYDEPENDENTENGINEGROUP: +0x00 NodeOrdinal, +0x04 EngineOrdinal, +0x08 DependentNodeOrdinalMask
        let w = p_args.cast::<u32>();
        let node = unsafe { *w.add(0) };
        unsafe { *w.add(2) = 1u32.checked_shl(node).unwrap_or(0) };
    }
    NtStatus::SUCCESS.raw()
}
/// Windows asks this when a job runs longer than its time limit and the device of the program allows that
/// (`D3DKMT_CREATEDEVICEFLAGS::DisableGpuTimeout`, as CUDA sets it). "Responsive" lets the job go on. The stock driver has no
/// limit for compute jobs either. A channel that GSP-RM has given up is the business of the completion poller.
unsafe extern "system" fn dxgk_ddi_query_engine_status(
    _miniport_device_context: Pvoid,
    p_args: Pvoid,
) -> NtStatusRaw {
    if !p_args.is_null() {
        // DXGKARG_QUERYENGINESTATUS: +0x00 NodeOrdinal, +0x04 EngineOrdinal, +0x08 EngineStatus (bit 0 = Responsive)
        let w = p_args.cast::<u32>();
        unsafe { *w.add(2) = 1 };
    }
    NtStatus::SUCCESS.raw()
}
/// Stops everything that runs on one node. When a channel cannot be made again this fails, and Windows resets the whole card
/// ([`dxgk_ddi_reset_from_timeout`]).
unsafe extern "system" fn dxgk_ddi_reset_engine(
    miniport_device_context: Pvoid,
    p_args: Pvoid,
) -> NtStatusRaw {
    // DXGKARG_RESETENGINE: +0x00 NodeOrdinal, +0x04 EngineOrdinal, +0x08 LastAbortedFenceId
    if p_args.is_null() {
        return NtStatus::SUCCESS.raw();
    }
    let w = p_args.cast::<u32>();
    let node = unsafe { *w.add(0) };
    let eng = unsafe { *w.add(1) };
    let mut last_fence = 0u32;
    let mut hung = crate::hw_exec::ChannelMask::default();
    let mut rebuilt = true;
    if !miniport_device_context.is_null() {
        let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
        // Windows asked for a preemption just before, and answers it itself after the reset. A report of ours would then come for
        // a request that nobody knows.
        if let Some(pending) = ctx.nodes.preemptions.get(node as usize) {
            pending.fence.store(0, Ordering::Release);
        }
        if !ctx.hw_exec.is_null() {
            let hw = unsafe { &*ctx.hw_exec };
            // Before the loop below overwrites their semaphores.
            hung = hw.hung_channels();
            let in_hand = |ch: &crate::hw_exec::HwChannel| {
                let fifo = ctx.nodes.fifo.get(node as usize);
                switch::place(ch) == Place::OnCard
                    || fifo.is_some_and(|fifo| fifo.has(ch.context_handle))
            };
            for (i, ch) in hw.slots().iter().enumerate() {
                if ch.in_use && ch.node_ordinal == node && !in_hand(ch) {
                    // Windows has taken its jobs back before, and it is not on the card.
                    hung[i / 64] &= !(1 << (i % 64));
                } else if ch.in_use && ch.node_ordinal == node {
                    let sub = ch.submitted_fence.load(Ordering::Acquire);
                    let sem_va = ch.sem_cpu_va.load(Ordering::Acquire);
                    if sub == 0 {
                        continue;
                    }
                    if sem_va != 0 {
                        unsafe { core::ptr::write_volatile(sem_va as *mut u32, sub) };
                    }
                    ch.notified_fence.store(sub, Ordering::Release);
                    last_fence = raise_watermark(last_fence, sub).unwrap_or(last_fence);
                }
            }
            if (node as usize) < NODES {
                let sub_max = ctx.nodes.submitted[node as usize].load(Ordering::Acquire);
                last_fence = raise_watermark(last_fence, sub_max).unwrap_or(last_fence);
                raise(&ctx.nodes.notified[node as usize], last_fence);
            }
        }
        rebuilt = unsafe { rebuild_hung_channels(ctx, &hung, Some(node)) };
    }
    unsafe { *w.add(2) = last_fence };
    // `ResetEng`: node, engine, last fence that is taken back, channels << 1 | whether all of them are there again.
    klog::record(
        b"ResetEng",
        u64::from(node),
        u64::from(eng),
        u64::from(last_fence),
        u64::from(ones(&hung)) << 1 | u64::from(rebuilt),
    );
    if rebuilt {
        NtStatus::SUCCESS.raw()
    } else {
        NtStatus::UNSUCCESSFUL.raw()
    }
}

fn ones(mask: &[u64]) -> u32 {
    mask.iter().map(|word| word.count_ones()).sum()
}

/// Reporting the fences of hung work done is not enough: the GPU would keep running it (or stay stuck on it), so the
/// next submission of that context hangs again or the system freezes. Tears the stuck channels down in GSP-RM and gives
/// their contexts fresh ones; with `only_node`, those of that node. `hung` is from `hung_channels`. True when every one
/// of them has a channel again.
#[inline(never)]
unsafe fn rebuild_hung_channels(
    ctx: &mut WddmAdapterContext,
    hung: &crate::hw_exec::ChannelMask,
    only_node: Option<u32>,
) -> bool {
    if ones(hung) == 0 {
        return true;
    }
    // Both reset DDIs run at PASSIVE_LEVEL, which GSP RPCs require; check anyway.
    if ctx.hw_exec.is_null()
        || ctx.gsp_session.is_null()
        || unsafe { crate::nt::KeGetCurrentIrql() } != 0
    {
        return false;
    }
    let mut all = true;
    let _gsp_guard = GspLockGuard::acquire(&ctx.gsp_lock);
    let hw = unsafe { &mut *ctx.hw_exec };
    let gsp = unsafe { &mut *ctx.gsp_session };
    // A fresh channel takes a free place, never one that is still to come here.
    for i in (0..hw.channels.len()).filter(|i| hung[i / 64] >> (i % 64) & 1 != 0) {
        let ch = &hw.channels[i];
        let (ctx_h, node, va_idx) = (ch.context_handle, ch.node_ordinal, ch.vaspace_idx);
        if only_node.is_some_and(|n| n != node) {
            continue;
        }
        let ok = unsafe { hw.rebuild_channel(gsp, &mut ctx.bar0_map, ctx_h, node, va_idx) };
        ctx.nodes.lose(ctx_h);
        all &= ok;
        if ok {
            count(&ctx.resets.last_rebuilt);
        }
        // Klog "TdrRebld": a = context, b = node, c = 1 if a fresh channel is ready.
        klog::record(
            b"TdrRebld",
            u64::from(ctx_h),
            u64::from(node),
            u64::from(ok),
            va_idx as u64,
        );
    }
    gsp.drain_events_to_klog(&mut ctx.bar0_map);
    all
}

unsafe extern "system" fn dxgk_ddi_unload() {
    klog::record(b"Unload", 0, 0, 0, 0);
    unsafe { klog::flush_to_file() };
    unsafe { close_all_doors() };
}

/// The current and highest clocks last published of card number `card`, 0 = not known.
fn reported_clocks(
    card: u8,
) -> (
    nv_win_core::gpu::clk_pmumon::ReportedClocks,
    nv_win_core::gpu::clk_pmumon::ReportedClocks,
) {
    use nv_win_core::gpu::clk_pmumon;
    (
        clk_pmumon::reported(card, clk_pmumon::ReportedClocks::default()),
        clk_pmumon::reported_max(card),
    )
}

/// Reads the clocks again when the last ones are older than a tenth of a second: `nvidia-smi` and monitoring tools ask for the
/// private data of the adapter and find them there.
///
/// # Safety
/// PASSIVE_LEVEL with none of our locks held. `ctx` is a started adapter.
#[inline(never)]
unsafe fn read_clocks(ctx: *mut WddmAdapterContext) {
    const FRESH_US: u64 = 100_000;
    let now = crate::nt::qpc_us();
    if now.saturating_sub(unsafe { (*ctx).clocks_us.load(Ordering::Relaxed) }) < FRESH_US {
        return;
    }
    // Somebody else may have the session for long, and old clocks are good enough then.
    let Some(_owner) = GspLockGuard::acquire_timeout(unsafe { &(*ctx).gsp_lock }, 1_000) else {
        return;
    };
    let ctx = unsafe { &mut *ctx };
    let Some(session) = unsafe { ctx.gsp_session.as_mut() }.filter(|s| s.ready) else {
        return;
    };
    ctx.clocks_us.store(now, Ordering::Relaxed);
    if let Ok(sample) = session.clk_sample_latest(&mut ctx.bar0_map) {
        nv_win_core::gpu::clk_pmumon::publish(ctx.adapter.card, &sample);
    }
}

/// Start and end of the memory segment for video memory. GA10x: it starts at GSP-RM's free heap, not in the VRAM it reserves
/// below it, and ends below the part it keeps at the top.
unsafe fn video_segment(ctx: &WddmAdapterContext) -> (u64, u64) {
    let (base, limit) = unsafe { ctx.gsp_session.as_ref() }
        .filter(|g| g.ga10x.is_up())
        .map_or((0, 0), |g| {
            (ctx.shared.own.end(), g.ga10x.vram_heap_limit())
        });
    let end =
        nv_win_core::gpu::vram_layout::segment_end_below_heap_limit(ctx.vram_segment_size, limit);
    (base, end)
}

/// Base and size of the segment behind [`video_segment`]: the video memory that the processor does not see, on a PC without
/// Resizable BAR.
unsafe fn hidden_segment(ctx: &WddmAdapterContext) -> Option<(u64, u64)> {
    let g = unsafe { ctx.gsp_session.as_ref() }.filter(|g| g.ga10x.is_up())?;
    ga10x_seg3_range(
        ctx.shared.own.end(),
        g.ga10x.vram_heap_limit(),
        ctx.adapter.bar1.size,
    )
}

/// Bytes of the video memory that Windows hands out.
unsafe fn memory_for_windows(ctx: &WddmAdapterContext) -> u64 {
    let (base, end) = unsafe { video_segment(ctx) };
    end.saturating_sub(base) + unsafe { hidden_segment(ctx) }.map_or(0, |(_, size)| size)
}

/// Puts the version of Windows into the private data of an adapter ([`private_facts::os_version`]).
#[inline(never)]
unsafe fn fill_os_version(out: &mut [u8]) {
    // SAFETY: zero is valid for every scalar and the service pack array.
    let mut version: crate::nt::OsVersionInfoEx = unsafe { core::mem::zeroed() };
    version.size = private_facts::OS_VERSION_BYTES as u32;
    if unsafe { crate::nt::KeGetCurrentIrql() } == 0
        && unsafe { crate::nt::RtlGetVersion(&mut version) } == 0
    {
        let bytes = (&raw const version).cast::<[u8; private_facts::OS_VERSION_BYTES]>();
        private_facts::os_version(unsafe { &*bytes }, out);
    }
}

unsafe extern "system" fn dxgk_ddi_query_adapter_info(
    miniport_device_context: Pvoid,
    query: *mut DxgkArgQueryAdapterInfo,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || query.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    let q = unsafe { &mut *query };
    let status = match QueryAdapterInfoType::from_raw(q.r#type) {
        Some(QueryAdapterInfoType::UmDriverPrivate) => {
            let valid_size = matches!(
                q.output_data_size as usize,
                UMDRIVERPRIVATE_SIZE_621 | UMDRIVERPRIVATE_SIZE_582 | UMDRIVERPRIVATE_COMPACT_SIZE
            );
            if q.output_data.is_null() || !valid_size {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                // On live Windows dxgkrnl, D3DKMTQueryAdapterInfo(UMDRIVERPRIVATE) passes the
                // caller's NVDA/NV** header in pInputData while pOutputData starts zeroed.
                if !q.input_data.is_null() && q.input_data_size >= 0x10 && out.len() >= 0x10 {
                    let inp =
                        unsafe { core::slice::from_raw_parts(q.input_data.cast::<u8>(), 0x10) };
                    out[..0x10].copy_from_slice(inp);
                }
                let before = if unsafe { crate::nt::KeGetCurrentIrql() } == 0 {
                    unsafe { read_clocks(miniport_device_context.cast()) };
                    unsafe { crate::displays::adapters_before(ctx.rm_server.gpu_id() >> 8) }
                } else {
                    0
                };
                match fill_umdriver_private_with_vram(
                    ctx.adapter.identity,
                    1 + before,
                    ctx.rm_server.gpu_id(),
                    ctx.rm_server.vram_total_override(),
                    out,
                ) {
                    Ok(()) => {
                        ctx.rm_server.fill_host_words(out);
                        ctx.rm_server.fill_info(
                            ctx.adapter.identity,
                            ctx.rm_server.complete_link(crate::pci::link(&ctx.bar0_map)),
                            out,
                        );
                        private_facts::adapter_number(before, out);
                        unsafe { fill_os_version(out) };
                        private_facts::display_formats(out);
                        ctx.cuda.name(out);
                        let video = unsafe { memory_for_windows(ctx) };
                        private_facts::memory_segments(
                            ctx.rm_server.coherent_aperture(),
                            video,
                            out,
                        );
                        private_facts::memory_sizes(
                            ctx.rm_server.vram_total_override(),
                            video,
                            ctx.rm_server.coherent_aperture() / 2,
                            out,
                        );
                        // The whole video memory is visible to the CPU (resizable BAR): Vulkan then offers memory that is
                        // both DEVICE_LOCAL and HOST_VISIBLE. nvoglv64 takes the size from here: with less than the video
                        // memory that memory is a heap of its own. The stock driver has the window of 8 GiB less 32 MiB here
                        // on an RTX 4060 and an RTX 3050 6GB.
                        let all_visible = ctx.bar1_pa != 0
                            && ctx.bar1_size >= ctx.rm_server.vram_total_override().max(1 << 30);
                        if out.len() >= 0xcdd8 && all_visible {
                            let visible = ctx.bar1_size - (32 << 20);
                            out[0xcdd0..0xcdd8].copy_from_slice(&visible.to_le_bytes());
                        }
                        if out.len() >= 0xccb4 && ctx.adapter_luid != 0 {
                            out[0xccac..0xccb4].copy_from_slice(&ctx.adapter_luid.to_le_bytes());
                        }
                        NtStatus::SUCCESS.raw()
                    }
                    Err(nv_err) => NtStatus::from_nv_status(nv_err).raw(),
                }
            }
        }
        Some(QueryAdapterInfoType::DriverCaps) => {
            if q.output_data.is_null() || q.output_data_size == 0 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                match fill_driver_caps_baseline(out) {
                    Ok(()) => {
                        // GpuEngineTopology.NbAsymetricProcessingNodes
                        out[0x4c..0x50].copy_from_slice(
                            &nv_win_core::rmapi::video::node_count(ctx.adapter.identity)
                                .to_le_bytes(),
                        );
                        if !ctx.screens.is_empty() {
                            // MaxPointerWidth, MaxPointerHeight and PointerCaps, all three kinds as 621.47 says (14195e228);
                            // and the card is not only there to render for another one.
                            let most = nv_win_core::gpu::display::pointer::MOST.to_le_bytes();
                            out[0x18..0x1c].copy_from_slice(&most);
                            out[0x1c..0x20].copy_from_slice(&most);
                            out[0x20..0x24].copy_from_slice(&7u32.to_le_bytes());
                            out[0x21f] = 0;
                            // ColorTransformCaps: both kinds of gamma ramp, Gamma_Rgb256x3x16 and Gamma_Dxgi1.
                            out[0x30] = 3;
                            // FlipCaps: FlipOnVSyncMmIo, FlipImmediateMmIo, FlipIndependent and DdiPresentForIFlip; and SupportDirectFlip:
                            // the pictures of a program that fills the screen go there without a copy. 621.47 14195e2ee has
                            // FlipOnVSyncWithNoWait as well, which wants flips in command buffers.
                            out[0x3c] = 0x3a;
                            out[0x21b] = 1;
                            // SupportMultiPlaneOverlay with one plane (MaxOverlayPlanes): only then Windows asks
                            // `DxgkDdiCheckMultiPlaneOverlaySupport3`. SupportMultiPlaneOverlayImmediateFlip, and
                            // MaxQueuedMultiPlaneOverlayFlipVSync.
                            out[0x21c] = 1;
                            out[0x220] = 1;
                            out[0x239] = 1;
                            out[0x23c] = 1;
                            out[0x240] |= 1; // SupportContextlessPresent
                        }
                        klog::record(
                            b"DrvCaps",
                            out.len() as u64,
                            u64::from(u32::from_le_bytes(out[0x4c..0x50].try_into().unwrap())),
                            u64::from(u32::from_le_bytes(out[0x48..0x4c].try_into().unwrap())),
                            u64::from(u32::from_le_bytes(out[0x150..0x154].try_into().unwrap())),
                        );
                        NtStatus::SUCCESS.raw()
                    }
                    Err(nv_err) => NtStatus::from_nv_status(nv_err).raw(),
                }
            }
        }
        Some(QueryAdapterInfoType::NumPowerComponents) => {
            if q.output_data.is_null() || q.output_data_size < 4 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                unsafe { *q.output_data.cast::<u32>() = 0 };
                NtStatus::SUCCESS.raw()
            }
        }
        Some(
            QueryAdapterInfoType::QuerySegment
            | QueryAdapterInfoType::QuerySegment2
            | QueryAdapterInfoType::QuerySegment3
            | QueryAdapterInfoType::QuerySegment4,
        ) => {
            if q.output_data.is_null() || q.output_data_size < 0x28 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                // Save caller-provided pSegmentDescriptor (+0x08) and stride (+0x20) before writing header.
                let desc_ptr = u64::from_le_bytes(out[0x08..0x10].try_into().unwrap()) as *mut u8;
                let in_stride = u64::from_le_bytes(out[0x20..0x28].try_into().unwrap());
                klog::record_u64x2(b"Seg4Arg", desc_ptr as u64, in_stride);
                // GA10x: VRAM past the BAR1 window becomes segment 3 (not CPU-visible), so the whole heap is usable.
                let seg3 = unsafe { hidden_segment(ctx) };
                match fill_query_segment4_header(out) {
                    Ok(()) => {
                        if seg3.is_some() {
                            out[0x00..0x04].copy_from_slice(&3u32.to_le_bytes());
                        }
                        let stride =
                            u64::from_le_bytes(out[0x20..0x28].try_into().unwrap()) as usize;
                        if !desc_ptr.is_null() && stride >= 0x58 {
                            let (vram_base, segment_end) = unsafe { video_segment(ctx) };
                            ctx.segments.first.store(vram_base, Ordering::Relaxed);
                            let s0 = unsafe { core::slice::from_raw_parts_mut(desc_ptr, stride) };
                            let _ = fill_segment_descriptor4_at(
                                0,
                                ctx.adapter.bar1.physical_address,
                                ctx.adapter.bar1.size,
                                vram_base,
                                segment_end,
                                s0,
                            );
                            if crate::hw_exec::is_ampere() {
                                s0[1] |= 0x08; // Use64KBPages (0x800)
                            }
                            if !ctx.screens.is_empty() {
                                s0[1] |= 0x04; // DirectFlip (0x400)
                            }
                            let s1 = unsafe {
                                core::slice::from_raw_parts_mut(desc_ptr.add(stride), stride)
                            };
                            let _ = fill_segment_descriptor4_at(
                                1,
                                ctx.adapter.bar1.physical_address,
                                ctx.adapter.bar1.size,
                                0,
                                ctx.vram_segment_size,
                                s1,
                            );
                            if let Some((b3, n3)) = seg3 {
                                let s2 = unsafe {
                                    core::slice::from_raw_parts_mut(
                                        desc_ptr.add(2 * stride),
                                        stride,
                                    )
                                };
                                s2.fill(0);
                                // LocalBudgetGroup (0x80000) only: VRAM the CPU cannot reach through BAR1.
                                // Use64KBPages (0x800), also set on segment 0 below.
                                s2[0x00..0x04].copy_from_slice(&0x0008_0800u32.to_le_bytes());
                                s2[1] |= s0[1] & 0x04;
                                s2[0x08..0x10].copy_from_slice(&b3.to_le_bytes());
                                s2[0x10..0x18].copy_from_slice(&n3.to_le_bytes());
                                ctx.segments.rest.store(b3, Ordering::Relaxed);
                                klog::record(b"G10seg2", 0x0008_0800, n3, b3, 0);
                            }
                            for (tag, sd) in
                                [(b"G10seg0".as_slice(), &*s0), (b"G10seg1".as_slice(), &*s1)]
                            {
                                klog::record(
                                    tag,
                                    u64::from_le_bytes(sd[0x00..0x08].try_into().unwrap()),
                                    u64::from_le_bytes(sd[0x10..0x18].try_into().unwrap()),
                                    u64::from_le_bytes(sd[0x18..0x20].try_into().unwrap()),
                                    u64::from_le_bytes(sd[0x28..0x30].try_into().unwrap()),
                                );
                            }
                            klog::record_u64x2(
                                b"G10bar1",
                                ctx.adapter.bar1.physical_address,
                                ctx.adapter.bar1.size,
                            );
                        }
                        NtStatus::SUCCESS.raw()
                    }
                    Err(nv_err) => NtStatus::from_nv_status(nv_err).raw(),
                }
            }
        }
        Some(QueryAdapterInfoType::GpuMmuCaps) => {
            if q.output_data.is_null() || q.output_data_size == 0 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                match fill_gpu_mmu_caps(ctx.adapter.identity, out) {
                    Ok(()) => {
                        if crate::hw_exec::is_ampere() {
                            // GA10x: 64 KiB pages for VRAM. DualPteSupported (bit 7), and the 64 KiB leaf table
                            // (32 entries) as a whole 4 KiB page so its address is a page number.
                            // LargePageSupported (bit 6): an entry of level 1 may be a page of 2 MiB.
                            // ZeroInPteSupported (bit 2): ranges that read as zero, see `mmu_unmapped`.
                            out[0x00] |= 0xc4;
                            out[0x0c..0x10].copy_from_slice(&0x1000u32.to_le_bytes());
                        }
                        NtStatus::SUCCESS.raw()
                    }
                    Err(nv_err) => NtStatus::from_nv_status(nv_err).raw(),
                }
            }
        }
        Some(QueryAdapterInfoType::PageTableLevelDesc) => {
            if q.output_data.is_null() || q.output_data_size < 0x14 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let level_index = if !q.input_data.is_null() && q.input_data_size >= 2 {
                    unsafe { *q.input_data.cast::<u16>() }
                } else {
                    0
                };
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                match fill_page_table_level_desc_ex(
                    level_index,
                    // Not on GA10x: the driver itself looks up the lists of each submission in these tables, and
                    // from VRAM that took 18 us more per job. No program ran faster for it.
                    LEAF_PAGE_TABLES_IN_VRAM && !crate::hw_exec::is_ampere(),
                    out,
                ) {
                    Ok(()) => {
                        let seg = u32::from_le_bytes(out[4..8].try_into().unwrap());
                        klog::record(b"PtSeg", u64::from(level_index), u64::from(seg), 0, 0);
                        NtStatus::SUCCESS.raw()
                    }
                    Err(nv_err) => NtStatus::from_nv_status(nv_err).raw(),
                }
            }
        }
        Some(QueryAdapterInfoType::PhysicalAdapterCaps) => {
            if q.output_data.is_null() || q.output_data_size < 0x14 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                let in_handle = u64::from_le_bytes(out[0x08..0x10].try_into().unwrap());
                let dev_handle = ctx.dxgk_interface.device_handle as u64;
                klog::record_u64x2(b"PhysAdpH", in_handle, dev_handle);
                out.fill(0);
                // +0x00: NumExecutionNodes (must match DRIVERCAPS NbAsymetricProcessingNodes),
                // +0x02: PagingNodeIndex = 2
                let nodes = nv_win_core::rmapi::video::node_count(ctx.adapter.identity) as u16;
                out[0x00..0x02].copy_from_slice(&nodes.to_le_bytes());
                out[0x02..0x04].copy_from_slice(&2u16.to_le_bytes());
                // +0x08: DxgkPhysicalAdapterHandle = DXGKRNL_INTERFACE.DeviceHandle
                out[0x08..0x10].copy_from_slice(&dev_handle.to_le_bytes());
                // +0x10: Flags = GpuMmuSupported (bit 1 = 0x2)
                out[0x10..0x14].copy_from_slice(&0x2u32.to_le_bytes());
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::DisplayDriverCapsExt) => {
            if q.output_data.is_null() || q.output_data_size < 4 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                // VirtualModeSupport (bit 1), as 621.47 says: DWM may scale a smaller desktop itself, to the mode of the monitor.
                let ext = if ctx.screens.is_empty() { 0 } else { 2 };
                unsafe { *q.output_data.cast::<u32>() = ext };
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::QueryColorimetryOverrides) => {
            if q.output_data.is_null() || q.output_data_size == 0 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                // Zeroed DXGK_COLORIMETRY signals "no EDID colorimetry overrides".
                out.fill(0);
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::NodePerfData) => {
            if q.output_data.is_null() || q.output_data_size < 0x20 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                out.fill(0);
                // DXGK_NODE_PERFDATA: Frequency / MaxFrequency / MaxFrequencyOC (Hz)
                let (hz, max_hz) = if crate::hw_exec::is_ampere() {
                    let (now, max) = reported_clocks(ctx.adapter.card);
                    (u64::from(now.gr_khz) * 1000, u64::from(max.gr_khz) * 1000)
                } else {
                    (2_407_000_000, 2_407_000_000)
                };
                out[0x00..0x08].copy_from_slice(&hz.to_le_bytes());
                out[0x08..0x10].copy_from_slice(&max_hz.to_le_bytes());
                out[0x10..0x18].copy_from_slice(&max_hz.to_le_bytes());
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::AdapterPerfData) => {
            // Packed `#pragma pack(push, 1)` in `d3dkmdt.h:1493..2501` -> `sizeof(DXGK_ADAPTER_PERFDATA) == 0x35`.
            if q.output_data.is_null() || q.output_data_size < 0x35 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let mut temp_deci_c: u32 = 0;
                let (mut fan_rpm, mut power_permille) = (0u32, 73u32);
                let (mut mem_hz, mut mem_max_hz) = (14_000_000_000u64, 14_000_000_000u64);
                if crate::hw_exec::is_ampere() {
                    // The T.Limit query below is for GB202; GA10x has its sensor in BAR0.
                    temp_deci_c = crate::ga10x::temp_deci_c(&ctx.bar0_map).unwrap_or(0);
                    let card = ctx.adapter.card;
                    let (now, max) = reported_clocks(card);
                    mem_hz = u64::from(now.mem_khz) * 1000;
                    mem_max_hz = u64::from(max.mem_khz) * 1000;
                    let ctx_mut =
                        unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
                    // Periodic polling: repeat the last power and fan reading if the GSP is busy.
                    if let Some(_g) = GspLockGuard::acquire_timeout(&ctx_mut.gsp_lock, 20_000) {
                        if !ctx_mut.gsp_session.is_null() {
                            let gsp = unsafe { &mut *ctx_mut.gsp_session };
                            let (mw, rpm) = gsp.power_and_fan(&mut ctx_mut.bar0_map);
                            board_info::publish_reading(card, mw, rpm);
                        }
                    }
                    let (mw, rpm) = board_info::last_reading(card);
                    let (limit_mw, _) = board_info::published_limits(card);
                    power_permille = board_info::power_permille(mw, limit_mw);
                    fan_rpm = rpm;
                } else if !ctx.gsp_session.is_null() {
                    const THERM_BUF_LEN: usize = 0xcfc;
                    let raw = unsafe {
                        ExAllocatePool2(POOL_FLAG_NON_PAGED, THERM_BUF_LEN, NVWIN_POOL_TAG)
                    };
                    if !raw.is_null() {
                        let ctx_mut =
                            unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
                        let scratch = unsafe {
                            core::slice::from_raw_parts_mut(raw.cast::<u8>(), THERM_BUF_LEN)
                        };
                        // Periodic perf polling: skip the temperature if the GSP is busy.
                        if let Some(gsp_guard) =
                            GspLockGuard::acquire_timeout(&ctx_mut.gsp_lock, 20_000)
                        {
                            if !ctx_mut.gsp_session.is_null() {
                                let gsp = unsafe { &mut *ctx_mut.gsp_session };
                                if let Some(t) = unsafe {
                                    gsp.query_live_temp_deci_c(&mut ctx_mut.bar0_map, scratch)
                                } {
                                    temp_deci_c = t;
                                }
                            }
                            drop(gsp_guard);
                        }
                        unsafe { ExFreePoolWithTag(raw, NVWIN_POOL_TAG) };
                    }
                }
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                out.fill(0);
                // DXGK_ADAPTER_PERFDATA (d3dkmdt.h, 0x38 B):
                // +0x00 MemoryFrequency, +0x08 MaxMemoryFrequency, +0x10 MaxMemoryFrequencyOC,
                // +0x28 FanRPM, +0x2c Power (0.1%), +0x30 Temperature (0.1 C)
                out[0x00..0x08].copy_from_slice(&mem_hz.to_le_bytes());
                out[0x08..0x10].copy_from_slice(&mem_max_hz.to_le_bytes());
                out[0x10..0x18].copy_from_slice(&mem_max_hz.to_le_bytes());
                out[0x28..0x2c].copy_from_slice(&fan_rpm.to_le_bytes());
                out[0x2c..0x30].copy_from_slice(&power_permille.to_le_bytes());
                out[0x30..0x34].copy_from_slice(&temp_deci_c.to_le_bytes());
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::AdapterPerfDataCaps) => {
            if q.output_data.is_null() || q.output_data_size < 0x1c {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                out.fill(0);
                // DXGK_ADAPTER_PERFDATACAPS (d3dkmdt.h, 0x1c B). The stock driver leaves the two bandwidths at 0.
                let (fan_rpm, (temp_max, temp_warn)) = if crate::hw_exec::is_ampere() {
                    // The temperatures of nvidia-smi on an RTX 3060 if GSP-RM has not named them.
                    let board = nv_win_core::rmapi::board::board(ctx.adapter.identity);
                    (
                        board_info::published_limits(ctx.adapter.card).1,
                        board.temperatures().unwrap_or((950, 930)),
                    )
                } else {
                    (3200, (900, 880))
                };
                out[0x10..0x14].copy_from_slice(&fan_rpm.to_le_bytes());
                out[0x14..0x18].copy_from_slice(&temp_max.to_le_bytes());
                out[0x18..0x1c].copy_from_slice(&temp_warn.to_le_bytes());
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::GpuVersion) => {
            if q.output_data.is_null() || q.output_data_size < 0x80 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                let out = unsafe {
                    core::slice::from_raw_parts_mut(
                        q.output_data.cast::<u8>(),
                        q.output_data_size as usize,
                    )
                };
                out.fill(0);
                // DXGK_GPUVERSION: BiosVersion[32] (UTF-16LE @ +0x00), GpuArchitecture[32] (@ +0x40)
                let bios = board_info::published_vbios(ctx.adapter.card)
                    .map_or(*b"98.02.2E.00.01", board_info::format_vbios);
                for (i, &b) in bios.iter().enumerate() {
                    out[i * 2] = b;
                }
                let arch_str: &[u8] = match ctx.adapter.identity.map(|id| id.arch_family) {
                    Some(ArchFamily::Turing) => b"Turing",
                    Some(ArchFamily::Ampere) => b"Ampere",
                    Some(ArchFamily::Ada) => b"Ada",
                    Some(ArchFamily::Hopper) => b"Hopper",
                    Some(ArchFamily::Volta) => b"Volta",
                    Some(ArchFamily::Pascal) => b"Pascal",
                    Some(ArchFamily::Maxwell1) | Some(ArchFamily::Maxwell2) => b"Maxwell",
                    _ => b"Blackwell",
                };
                for (i, &b) in arch_str.iter().enumerate() {
                    out[0x40 + i * 2] = b;
                }
                NtStatus::SUCCESS.raw()
            }
        }
        Some(QueryAdapterInfoType::WddmDeviceCaps) => {
            if q.output_data.is_null() || q.output_data_size < 4 {
                NtStatus::INVALID_PARAMETER.raw()
            } else {
                // Match DXGK_DRIVERCAPS.WDDMVersion (DXGKDDI_WDDMv2_4 = 0x2400).
                unsafe { *q.output_data.cast::<u32>() = 0x2400 };
                NtStatus::SUCCESS.raw()
            }
        }
        // `DXGKQAITYPE_DISPLAYID_DESCRIPTOR`: the monitors only have an EDID. Windows refuses `NOT_SUPPORTED` here.
        _ if q.r#type == 20 && vidpn::counts(ctx).is_some() => vidpn::NO_EDID,
        _ => NtStatus::NOT_SUPPORTED.raw(),
    };
    if q.r#type != 24 && q.r#type != 25 {
        let _ = (
            b"QAI",
            u64::from(q.r#type),
            u64::from(q.input_data_size),
            u64::from(q.output_data_size),
            u64::from(status as u32),
        );
    }
    unsafe {
        DbgPrintEx(
            DPFLTR_IHVVIDEO_ID,
            DPFLTR_ERROR_LEVEL,
            c"[nvdriver_wddm] QueryAdapterInfo(type=%u, out=%u) -> 0x%08x\n"
                .as_ptr()
                .cast(),
            q.r#type,
            q.output_data_size,
            status as u32,
        );
    }
    // GA10x bring-up: every query and the first 32 output bytes, written through to disk so the
    // record survives a VidMm bugcheck.
    // 24 and 25 (performance data) come many times a second while a monitor runs and would fill the log.
    let g10 = unsafe { ctx.gsp_session.as_ref() }.is_some_and(|g| g.ga10x.is_up());
    if g10 && !matches!(q.r#type, 24 | 25) {
        let mut w = [0u64; 4];
        if !q.output_data.is_null() {
            let n = (q.output_data_size as usize).min(32);
            let o = unsafe { core::slice::from_raw_parts(q.output_data.cast::<u8>(), n) };
            for (k, c) in o.chunks(8).enumerate() {
                let mut b = [0u8; 8];
                b[..c.len()].copy_from_slice(c);
                w[k] = u64::from_le_bytes(b);
            }
        }
        klog::record(
            b"G10QAI",
            u64::from(q.r#type) << 32 | u64::from(status as u32),
            w[0],
            w[1],
            0,
        );
        klog::record(b"G10QAIb", u64::from(q.output_data_size), w[2], w[3], 0);
        unsafe { klog::flush_to_file() };
    }
    status
}

unsafe extern "system" fn dxgk_ddi_create_device(
    miniport_device_context: Pvoid,
    args: *mut DxgkArgCreateDevice,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let adapter_ptr = miniport_device_context.cast::<WddmAdapterContext>();
    let ctx = unsafe { &mut *adapter_ptr };
    let arg = unsafe { &mut *args };
    let handle = match ctx.wddm_state.create_device(arg.flags) {
        Ok(h) => h,
        Err(nv_err) => return NtStatus::from_nv_status(nv_err).raw(),
    };
    let raw = unsafe {
        ExAllocatePool2(
            POOL_FLAG_NON_PAGED,
            size_of::<WddmDeviceWrapper>(),
            NVWIN_POOL_TAG,
        )
    };
    if raw.is_null() {
        let _ = ctx.wddm_state.destroy_device(handle);
        return NtStatus::INSUFFICIENT_RESOURCES.raw();
    }
    unsafe {
        let w = raw.cast::<WddmDeviceWrapper>();
        (*w).adapter = adapter_ptr;
        (*w).handle = handle;
        (*w).asked_rm = AtomicU32::new(0);
        (*w).cuda_limit = nv_win_core::rmapi::cuda_limit::Wishes::new();
        arg.h_device = raw;
    }
    klog::record(b"CreateDev", u64::from(handle), u64::from(arg.flags), 0, 0);
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_destroy_device(h_device: Pvoid) -> NtStatusRaw {
    if h_device.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let w = unsafe { &*h_device.cast::<WddmDeviceWrapper>() };
    if !w.adapter.is_null() {
        let ctx = unsafe { &mut *w.adapter };
        if w.asked_rm.load(Ordering::Acquire) != 0 {
            let _gsp = GspLockGuard::acquire(&ctx.gsp_lock);
            ctx.rm_server.device_gone(h_device as u64);
            unsafe { cuda_limit::device_gone(w.adapter, &w.cuda_limit) };
        }
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.destroy_device(w.handle);
    }
    unsafe { ExFreePoolWithTag(h_device, NVWIN_POOL_TAG) };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_create_allocation(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &mut *args.cast::<DxgkArgCreateAllocation>() };
    if arg.num_allocations == 0 || arg.p_allocation_info.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    match unsafe { allocation::create(ctx, arg) } {
        Ok(()) => NtStatus::SUCCESS.raw(),
        Err(e) => e.raw(),
    }
}

unsafe extern "system" fn dxgk_ddi_destroy_allocation(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args.cast::<DxgkArgDestroyAllocation>() };
    if arg.num_allocations > 0 && !arg.p_allocation_list.is_null() {
        let list = unsafe {
            core::slice::from_raw_parts(arg.p_allocation_list, arg.num_allocations as usize)
        };
        for &h in list {
            unsafe { allocation::release(ctx, h) };
        }
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_describe_allocation(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    unsafe { allocation::describe(&mut *args.cast::<DxgkArgDescribeAllocation>()) };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_open_allocation(h_device: Pvoid, args: Pvoid) -> NtStatusRaw {
    if h_device.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let device = unsafe { &*h_device.cast::<WddmDeviceWrapper>() };
    unsafe {
        allocation::open(
            &(*device.adapter).handles,
            &(*device.adapter).surface_memory,
            &*args.cast::<DxgkArgOpenAllocation>(),
        )
    };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_render(h_context: Pvoid, args: Pvoid) -> NtStatusRaw {
    if h_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_present(h_context: Pvoid, args: Pvoid) -> NtStatusRaw {
    if args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    unsafe { present::present(h_context, args) }
}

unsafe extern "system" fn dxgk_ddi_present_to_hw_queue(
    h_hw_queue: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if h_hw_queue.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_create_process(
    miniport_device_context: Pvoid,
    args: *mut DxgkArgCreateProcess,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let adapter_ptr = miniport_device_context.cast::<WddmAdapterContext>();
    let ctx = unsafe { &mut *adapter_ptr };
    let family = ctx
        .adapter
        .identity
        .map_or(ArchFamily::Blackwell2, |id| id.arch_family);
    let handle = {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        match ctx.wddm_state.create_process(family) {
            Ok(h) => h,
            Err(e) => return NtStatus::from_nv_status(e).raw(),
        }
    };
    let raw = unsafe {
        ExAllocatePool2(
            POOL_FLAG_NON_PAGED,
            size_of::<WddmProcessWrapper>(),
            NVWIN_POOL_TAG,
        )
    };
    if raw.is_null() {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.destroy_process(handle);
        return NtStatus::INSUFFICIENT_RESOURCES.raw();
    }
    unsafe {
        let w = raw.cast::<WddmProcessWrapper>();
        (*w).adapter = adapter_ptr;
        (*w).handle = handle;
        (*args).h_kmd_process = raw;
    }
    let flags = unsafe { (*args).flags };
    // Every address space has the driver's own mappings. NVIDIA's libraries ask for anything below 2^40, so Windows has to
    // know that these addresses are taken.
    if let Some(callback) = ctx.reserve_range {
        let process = unsafe { (*args).h_dxgk_process } as u64;
        let mut window = Reservation::driver_window(process);
        let status = unsafe { callback(ctx.dxgk_interface.device_handle, &mut window) };
        if status < 0 {
            klog::record(b"VaWindow", status as u64, process, u64::from(flags), 0);
        }
    }
    if let Some(fills) = &ctx.fills {
        fills.note_process_created(raw as usize, flags);
    }
    klog::record(
        b"CreateProc",
        u64::from(handle),
        0,
        u64::from(flags),
        raw as u64,
    );
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_destroy_process(
    miniport_device_context: Pvoid,
    h_kmd_process: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || h_kmd_process.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let w = unsafe { &*h_kmd_process.cast::<WddmProcessWrapper>() };
    if let Some(fills) = &ctx.fills {
        fills.note_process_destroyed(h_kmd_process as usize);
    }
    {
        let _gsp = GspLockGuard::acquire(&ctx.gsp_lock);
        ctx.rm_server.release_process_clients(h_kmd_process as u64);
    }
    {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.destroy_process(w.handle);
    }
    unsafe { ExFreePoolWithTag(h_kmd_process, NVWIN_POOL_TAG) };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_get_root_page_table_size(
    miniport_device_context: Pvoid,
    args: *mut DxgkArgGetRootPageTableSize,
) -> usize {
    if miniport_device_context.is_null() || args.is_null() {
        return 0x1000;
    }
    let n_pte = unsafe { (*args).number_of_pte };
    let sz = ((n_pte as usize).saturating_mul(8)).max(0x1000);
    klog::record(b"RootPtSz", sz as u64, u64::from(n_pte), 0, 0);
    sz
}

#[repr(C)]
struct SyncNotifyCtx {
    dxgk_interface: *const DxgkInterface,
    nodes: *const nodes::Nodes,
    stats: *const stats::Stats,
    data: DxgkArgCbNotifyInterruptData,
}

unsafe extern "system" fn sync_notify_dma_completed(context: Pvoid) -> u8 {
    if context.is_null() {
        return 0;
    }
    let s = unsafe { &mut *context.cast::<SyncNotifyCtx>() };
    let (nodes, stats) = unsafe { (&*s.nodes, &*s.stats) };
    if matches!(s.data.interrupt_type, 1 | INTERRUPT_DMA_PAGE_FAULTED) {
        let node = if s.data.interrupt_type == 1 {
            s.data.node_ordinal as usize
        } else {
            s.data.payload_tail[3] as u32 as usize
        };
        let fence = s.data.submission_fence_id;
        if node < NODES {
            let prev = nodes.notified[node].load(Ordering::Acquire);
            if prev != 0 && !fence_after(fence, prev) {
                return 0;
            }
            let sub_max = nodes.submitted[node].load(Ordering::Acquire);
            if sub_max != 0 && fence_after(fence, sub_max) {
                return 0;
            }
            nodes.notified[node].store(fence, Ordering::Release);
            count(&stats.notifies);
        }
    } else if s.data.interrupt_type == 2 {
        // DXGK_INTERRUPT_DMA_PREEMPTED:
        // +0x08 submission_fence_id = PreemptionFenceId
        // +0x0c node_ordinal        = LastCompletedFenceId
        // +0x10 engine_ordinal      = NodeOrdinal
        let node = s.data.engine_ordinal as usize;
        if node < NODES {
            // Only real completions raise this: naming a fence `dxgkrnl` took back is BUGCHECK 0x119. What is behind it
            // does not run now (`preemption_step`) and comes again.
            s.data.node_ordinal = nodes.notified[node].load(Ordering::Acquire);
        }
    }
    let iface = unsafe { &*s.dxgk_interface };
    if let Some(notify) = iface.dxgk_cb_notify_interrupt {
        unsafe { notify(iface.device_handle, &s.data) };
    }
    if let Some(queue_dpc) = iface.dxgk_cb_queue_dpc {
        let _ = unsafe { queue_dpc(iface.device_handle) };
    }
    1
}

/// Poller side: reports the finished packets at the front of a node's queue, or the failed one there. True when there were some.
unsafe fn report_next(ctx: &WddmAdapterContext, node: usize) -> bool {
    let prev = ctx.nodes.notified[node].load(Ordering::Acquire);
    let limit = ctx.nodes.submitted[node].load(Ordering::Acquire);
    let on_card = |context| switch::on_card(ctx, context);
    let Some(f) = ctx.nodes.fifo[node].drain(prev, limit, crate::nt::qpc_us(), on_card) else {
        return false;
    };
    count(&ctx.stats.reported);
    if let Some(fault) = f.fault {
        // `DmaFault`: node << 32 | fence, GPU address, error number of GSP-RM.
        klog::record(
            b"DmaFault",
            (node as u64) << 32 | u64::from(f.fence),
            fault.address,
            u64::from(fault.code),
            0,
        );
    }
    unsafe { notify_dma_finished_sync(ctx, f.fence, node as u32, f.engine, f.fault) };
    true
}

/// Poller side: reports each node's finished packets in submission order.
/// Returns true while any packet is still waiting to be reported.
unsafe fn report_finished_packets(ctx: &WddmAdapterContext) -> bool {
    let mut pending = false;
    for (node, fifo) in ctx.nodes.fifo.iter().enumerate() {
        if fifo.is_empty() {
            continue;
        }
        unsafe { report_next(ctx, node) };
        // `FenHeld` (first 32): node, oldest unfinished fence, younger fence that is already done.
        static HELD_LOGGED: AtomicU32 = AtomicU32::new(0);
        static HELD_LAST: [AtomicU32; NODES] = [const { AtomicU32::new(0) }; NODES];
        if HELD_LOGGED.load(Ordering::Relaxed) < 32 {
            if let Some((oldest, done)) = fifo.held_back() {
                if HELD_LAST[node].swap(done, Ordering::Relaxed) != done {
                    HELD_LOGGED.fetch_add(1, Ordering::Relaxed);
                    klog::record(
                        b"FenHeld",
                        node as u64,
                        u64::from(oldest),
                        u64::from(done),
                        0,
                    );
                }
            }
        }
        pending |= !fifo.is_empty();
    }
    pending
}

/// Goes on with the requests of Windows for a node, and answers those whose node has drained or has no program on the card
/// any more. Returns true while any is still pending.
unsafe fn flush_pending_preemptions(ctx: &mut WddmAdapterContext, now_us: u64) -> bool {
    use submit_fence::{Stage, Step, PATIENCE_US};
    let mut pending = false;
    for node in 0..NODES {
        let waiting = &ctx.nodes.preemptions[node];
        let fence = waiting.fence.load(Ordering::Acquire);
        if fence == 0 {
            continue;
        }
        let stage = waiting.stage();
        let waited = now_us.saturating_sub(waiting.since_us.load(Ordering::Acquire));
        let can_leave =
            stage == Stage::Open && waited >= PATIENCE_US && switch::can_leave(ctx, node);
        match submit_fence::preemption_step(stage, ctx.nodes.busy(node), waited, can_leave) {
            Step::Report => {}
            Step::Wait => {
                pending = true;
                continue;
            }
            Step::TakeOff => {
                unsafe { switch::take_off(ctx, node, fence) };
                pending = true;
                continue;
            }
        }
        // A reset of the node answers for Windows itself.
        if waiting
            .fence
            .compare_exchange(fence, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            pending = true;
            continue;
        }
        if stage == Stage::Off {
            unsafe { switch::give_back(ctx, node) };
        }
        let waiting = &ctx.nodes.preemptions[node];
        let eng = waiting.engine.load(Ordering::Acquire);
        let last_done = ctx.nodes.notified[node].load(Ordering::Acquire);
        if waited > 100_000 {
            // `PreWait`: preemption fence, node, last fence completed, time it waited for the running jobs in us.
            klog::record(
                b"PreWait",
                u64::from(fence),
                node as u64,
                u64::from(last_done),
                waited,
            );
        }
        unsafe { notify_dma_preempted_sync(ctx, fence, node as u32, eng, last_done) };
    }
    pending
}

#[inline(never)]
unsafe fn notify_dma_completed_sync(
    ctx: &WddmAdapterContext,
    fence_id: u32,
    node_ordinal: u32,
    engine_ordinal: u32,
) {
    unsafe { notify_dma_finished_sync(ctx, fence_id, node_ordinal, engine_ordinal, None) };
}

/// Reports `fence_id` as completed, or as failed with `fault`.
#[inline(never)]
unsafe fn notify_dma_finished_sync(
    ctx: &WddmAdapterContext,
    fence_id: u32,
    node_ordinal: u32,
    engine_ordinal: u32,
    fault: Option<nv_win_core::gpu::submit_fence::Fault>,
) {
    if (node_ordinal as usize) < NODES {
        let prev = ctx.nodes.notified[node_ordinal as usize].load(Ordering::Acquire);
        if fence_id <= prev && prev.wrapping_sub(fence_id) < 0x8000_0000 {
            return;
        }
    }
    if (node_ordinal as usize) < ctx.last_completed_fence.len() {
        raise(&ctx.last_completed_fence[node_ordinal as usize], fence_id);
    }
    let Some(sync_exec) = ctx.dxgk_interface.dxgk_cb_synchronize_execution else {
        return;
    };
    let mut payload = SyncNotifyCtx {
        dxgk_interface: &ctx.dxgk_interface,
        nodes: &ctx.nodes,
        stats: &ctx.stats,
        data: match fault {
            Some(fault) => page_fault_data(fence_id, node_ordinal, engine_ordinal, fault),
            None => DxgkArgCbNotifyInterruptData {
                interrupt_type: 1, // DXGK_INTERRUPT_DMA_COMPLETED
                _pad0: 0,
                submission_fence_id: fence_id,
                node_ordinal,
                engine_ordinal,
                _pad1: 0,
                payload_tail: [0; 7],
            },
        },
    };
    let mut ret: u8 = 0;
    unsafe {
        let _ = sync_exec(
            ctx.dxgk_interface.device_handle,
            sync_notify_dma_completed,
            (&mut payload as *mut SyncNotifyCtx).cast(),
            0,
            &mut ret,
        );
    }
}

/// How long a channel with pending work may stand still (no semaphore of its group moves) before the driver gives it up
/// although GSP-RM reports no error. A job may take that long, so this is only here for a PC whose own GPU watchdog
/// (TDR) is off: there a job that never ends would freeze the desktop. The nodes for CUDA have no such limit.
const GIVE_UP_US: u64 = 60_000_000;
/// While a channel stands still, the error reports of GSP-RM are read this often.
const READ_ERRORS_US: u64 = 20_000;
/// How often the poller looks whether a monitor has come or gone.
const HEAR_US: u64 = 250_000;
/// Nothing has finished for this long: the job is a long one, and the poller sleeps between two looks.
const LONG_JOB_US: u64 = 3_000;
/// The poller stays awake this long after the last job.
const BURST_US: u64 = 1_000;
/// Both of them when interrupts report the end of a job.
const INTERRUPT_SPIN_US: u64 = 100;
/// The watch looks at the channels at most this often; the poller itself spins on GA10x.
const STUCK_WATCH_US: u64 = 1_000;

/// Stuck-work watch of one channel slot: the sum of the semaphores of its group as last seen, and when that changed.
struct StuckWatch {
    seen: AtomicU64,
    since_us: AtomicU64,
}

/// How long this channel has had pending work without any progress, in us. A long queue that keeps moving does
/// not stand still, however long it takes to drain.
fn standing_still_us(
    w: &StuckWatch,
    ch: &crate::hw_exec::HwChannel,
    sem_va: u64,
    now_us: u64,
) -> u64 {
    let read = |va: u64| u64::from(unsafe { core::ptr::read_volatile(va as *const u64) } as u32);
    let mut sum = read(sem_va);
    for sib in &ch.siblings {
        let sv = sib.sem_cpu_va.load(Ordering::Acquire);
        if sv != 0 {
            sum = sum.wrapping_add(read(sv));
        }
    }
    let since = w.since_us.load(Ordering::Relaxed);
    if since == 0 || w.seen.swap(sum, Ordering::Relaxed) != sum {
        w.seen.store(sum, Ordering::Relaxed);
        w.since_us.store(now_us, Ordering::Relaxed);
        return 0;
    }
    now_us.saturating_sub(since)
}

/// The last job of a channel that has ended, with all that its group did for it, when that is news.
fn newly_ended(ch: &crate::hw_exec::HwChannel, sem_va: u64) -> Option<u32> {
    let read = |va: u64| unsafe { core::ptr::read_volatile(va as *const u64) } as u32;
    let sub = ch.submitted_fence.load(Ordering::Acquire);
    let not = ch.notified_fence.load(Ordering::Acquire);
    let cur = read(sem_va);
    let group_done = ch.siblings.iter().all(|sibling| {
        let target = sibling.submitted_fence.load(Ordering::Acquire);
        let va = sibling.sem_cpu_va.load(Ordering::Acquire);
        target == 0 || va == 0 || read(va).wrapping_sub(target) < 0x8000_0000
    });
    let done = if cur.wrapping_sub(sub) < 0x8000_0000 {
        sub
    } else {
        cur
    };
    let news = cur != not
        && cur.wrapping_sub(not) < 0x8000_0000
        && group_done
        && fence_after(done, not)
        && ch
            .notified_fence
            .compare_exchange(not, done, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
    if news && done == sub {
        ch.stall_fence.store(0, Ordering::Release);
    }
    news.then_some(done)
}

/// Publishes the fences of a dead channel from the CPU, so that the driver does not wait for them any more. The work was
/// not executed: the packet it stopped at is reported as failed (`NodeFifo::fail_context`), which stops the device.
fn release_dead_channel(ch: &crate::hw_exec::HwChannel, sem_va: u64, sub: u32) {
    for sib in &ch.siblings {
        let (sv, target) = (
            sib.sem_cpu_va.load(Ordering::Acquire),
            sib.submitted_fence.load(Ordering::Acquire),
        );
        if sv != 0 && target != 0 {
            unsafe { core::ptr::write_volatile(sv as *mut u64, u64::from(target)) };
        }
    }
    unsafe { core::ptr::write_volatile(sem_va as *mut u64, u64::from(sub)) };
}

/// Klog `VidDone` for the first 64 finished jobs of the video engines: node << 32 | fence, time since the submission in
/// us, idle state of the engine's falcon (0 = nothing running), context.
fn log_video_done(
    bar0: &mut crate::pci::MappedBar0,
    identity: Option<nv_win_core::gpu::ProbedIdentity>,
    ch: &crate::hw_exec::HwChannel,
    fence: u32,
    now_us: u64,
) {
    use nv_win_core::gpu::MmioAccess;
    static LOGGED: AtomicU32 = AtomicU32::new(0);
    let Some(engine) = nv_win_core::rmapi::video::engine(identity, ch.node_ordinal) else {
        return;
    };
    if LOGGED.fetch_add(1, Ordering::Relaxed) >= 64 {
        return;
    }
    let falcon = match engine.role {
        0x13..=0x15 => 0x1c_8000 + engine.instance * 0x4000,
        0x1a => 0x84_8000,
        _ => 0x84_4000,
    };
    klog::record(
        b"VidDone",
        u64::from(ch.node_ordinal) << 32 | u64::from(fence),
        now_us.saturating_sub(ch.pending_since_us.load(Ordering::Acquire)),
        u64::from(bar0.read32(falcon + 0x4c)),
        u64::from(ch.context_handle),
    );
}

/// Hands a job of the queue to its channel, or reports that it is lost.
///
/// # Safety
/// The completion poller only. `item` is a job in `ctx`, and `hw_exec` is there.
#[inline(never)]
unsafe fn run_queued_job(ctx: &mut WddmAdapterContext, item: *const PendingD3dSub) {
    let item = unsafe { &*item };
    if item.turn != ctx.nodes.turn(item.node_ord) {
        // Windows has taken it back and sends it again.
        return;
    }
    let fifo = ctx.nodes.fifo.get(item.node_ord as usize);
    if fifo.is_some() {
        let prev = ctx.nodes.notified[item.node_ord as usize].load(Ordering::Acquire);
        if prev != 0 && !fence_after(item.fence_id, prev) {
            // A reset has taken it back.
            return;
        }
    }
    let hw = unsafe { &mut *ctx.hw_exec };
    let inline = &item.inline_gp[..(item.inline_n as usize).min(item.inline_gp.len())];
    let done_now = if let Some(ch_idx) = hw.find_channel(item.ch) {
        if let Some(fifo) = fifo {
            fifo.mark_on_gpu(item.fence_id, crate::nt::qpc_us());
        }
        if item.in_memory || inline.is_empty() {
            let fits = hw.room_for(ch_idx, &item.counts()) != Room::Never;
            let done = if fits {
                unsafe {
                    hw.submit_d3d_async(
                        &mut ctx.bar0_map,
                        ch_idx,
                        &item.job,
                        inline,
                        item.fence_id,
                        item.eng_ord,
                        ctx.bar1_pa,
                        ctx.bar1_size,
                    )
                }
            } else {
                // `ListBig`: a list is longer than the ring of its channel. Context, node << 32 | fence, first and second list.
                klog::record(
                    b"ListBig",
                    u64::from(item.ch),
                    u64::from(item.node_ord) << 32 | u64::from(item.fence_id),
                    u64::from(item.counts()[0]),
                    u64::from(item.counts()[1]),
                );
                None
            };
            if done.is_none() {
                ctx.nodes.lost(item.fence_id, item.node_ord);
            }
            done == Some(true)
        } else {
            let bar0 = &mut ctx.bar0_map;
            crate::hw_exec::flush_before_job(bar0);
            unsafe {
                hw.submit_async(
                    bar0,
                    ch_idx,
                    inline,
                    &item.inline_lists,
                    item.fence_id,
                    item.eng_ord,
                    0,
                )
            }
        }
    } else {
        // No channel for this context: the work cannot run. `D3dNoCh`: context, node << 32 | fence.
        klog::record(
            b"D3dNoCh",
            u64::from(item.ch),
            u64::from(item.node_ord) << 32 | u64::from(item.fence_id),
            u64::from(item.in_memory),
            inline.len() as u64,
        );
        let work = item.in_memory || !inline.is_empty();
        if work {
            ctx.nodes.lost(item.fence_id, item.node_ord);
        }
        !work
    };
    if done_now {
        count(&ctx.stats.queued);
        if let Some(fifo) = ctx.nodes.fifo.get(item.node_ord as usize) {
            // The ones before it in the ring have ended as well, and nobody else looks at a channel without open jobs.
            fifo.mark_context_done_to(item.ch, item.fence_id, crate::nt::qpc_us());
        }
        ctx.nodes.done(item.fence_id, item.node_ord);
    }
}

/// Dedicated PASSIVE_LEVEL kernel thread that polls asynchronous GPU channel semaphores
/// and notifies `dxgkrnl` via `DxgkCbNotifyInterrupt(DXGK_INTERRUPT_DMA_COMPLETED)` as soon
/// as hardware completes each submission. Keeps `DxgkDdiSubmitCommandVirtual` non-blocking
/// so `GR0` and `COPY0` can pipeline concurrently without deadlocking `dxgmms2`.
/// Clock tick requested while the completion poller runs: 0.5 ms (100 ns units).
const POLLER_TIMER_RES_100NS: u32 = 5_000;

unsafe extern "system" fn hw_completion_poller(start_ctx: Pvoid) {
    if start_ctx.is_null() {
        unsafe { PsTerminateSystemThread(0) };
        return;
    }
    let ctx = unsafe { &mut *(start_ctx.cast::<WddmAdapterContext>()) };
    // The poller's 100 us / 1 ms sleeps below are rounded up to the system clock tick, which is
    // 15.6 ms unless someone raised it. Every GPU completion is reported from this thread, so
    // each CPU<->GPU round trip cost up to a full tick (llama.cpp generation measured at
    // ~31 ms/token = two ticks). Request a 0.5 ms tick for as long as the poller runs.
    let timer_res = unsafe { crate::nt::ExSetTimerResolution(POLLER_TIMER_RES_100NS, 1) };
    klog::record(b"PollTmr", u64::from(timer_res), 0, 0, 0);
    // Sleeping while work is in flight is only cheap with a tick of 1 ms or less (see below).
    // Not on GA10x: there a 0.5 ms sleep per poll cost CUDA launch throughput 3x (RTX 3060: 12.7 us a
    // kernel instead of 4.0).
    let fine_tick = !crate::hw_exec::is_ampere() && submit_fence::poller_can_sleep(timer_res);
    let mut stat_t0_us = crate::nt::qpc_us();
    // What the busy channels showed at the last look, and since when it has not changed.
    let mut marks_seen = 0u64;
    let mut moved_us = 0u64;
    let mut boost_done = false;
    let mut next_watch_us = 0u64;
    let mut next_errors_us = 0u64;
    let mut read_errors = false;
    let mut next_hear_us = 0u64;
    let mut urgent = false;
    let mut clk = ClkLogState::default();
    let mut load = clock_boost::Load::default();
    while ctx.poller_stop.load(Ordering::Acquire) == 0 {
        let mut any_pending = false;
        let mut some_off = false;
        let mut cuda = false;
        let mut marks = 0u64;
        if !ctx.hw_exec.is_null() {
            let hw = unsafe { &*ctx.hw_exec };
            hw.poller_epoch.fetch_add(1, Ordering::AcqRel);
            let now_us = crate::nt::qpc_us();
            let watch = now_us >= next_watch_us;
            if watch {
                next_watch_us = now_us + STUCK_WATCH_US;
            }
            if read_errors && now_us >= next_errors_us && !ctx.gsp_session.is_null() {
                if let Some(_g) = GspLockGuard::try_acquire(&ctx.gsp_lock) {
                    unsafe { &mut *ctx.gsp_session }.drain_events_to_klog(&mut ctx.bar0_map);
                    next_errors_us = now_us + READ_ERRORS_US;
                    read_errors = false;
                }
            }
            for (ch_idx, ch) in hw.slots().iter().enumerate() {
                let sem_va = ch.sem_cpu_va.load(Ordering::Acquire);
                if sem_va == 0 {
                    ctx.stuck[ch_idx].since_us.store(0, Ordering::Relaxed);
                    continue;
                }
                if switch::place(ch) != Place::OnCard {
                    // It stands still, and that is not its fault.
                    some_off = true;
                    ctx.stuck[ch_idx].since_us.store(0, Ordering::Relaxed);
                    continue;
                }
                let sub = ch.submitted_fence.load(Ordering::Acquire);
                let not = ch.notified_fence.load(Ordering::Acquire);
                if sub == not || sub.wrapping_sub(not) >= 0x8000_0000 {
                    ctx.stuck[ch_idx].since_us.store(0, Ordering::Relaxed);
                } else {
                    any_pending = true;
                    cuda |= cuda_nodes::may_take_hours(ch.node_ordinal);
                    let still_us = if watch {
                        standing_still_us(&ctx.stuck[ch_idx], ch, sem_va, now_us)
                    } else {
                        0
                    };
                    read_errors |= still_us >= READ_ERRORS_US;
                    unsafe { ended::look_after(start_ctx.cast(), ch_idx, ch, still_us) };
                    let fault = if watch {
                        ch.failure(&ctx.shared.errors)
                    } else {
                        None
                    };
                    let too_long =
                        still_us > GIVE_UP_US && !cuda_nodes::may_take_hours(ch.node_ordinal);
                    if let Some(fault) = fault.or_else(|| too_long.then(Default::default)) {
                        if let Some(fifo) = ctx.nodes.fifo.get(ch.node_ordinal as usize) {
                            fifo.fail_context(ch.context_handle, fault);
                        }
                        release_dead_channel(ch, sem_va, sub);
                        ctx.stuck[ch_idx].since_us.store(0, Ordering::Relaxed);
                        klog::record(
                            b"HwRel",
                            u64::from(ch.node_ordinal),
                            u64::from(sub),
                            u64::from(not),
                            u64::from(ch.context_handle),
                        );
                    }
                    let cur = unsafe { core::ptr::read_volatile(sem_va as *const u64) } as u32;
                    marks = marks
                        .rotate_left(7)
                        .wrapping_add(u64::from(sub) << 32 | u64::from(cur));
                    if let Some(done) = newly_ended(ch, sem_va) {
                        count(&ctx.stats.channel);
                        log_video_done(&mut ctx.bar0_map, hw.identity, ch, done, now_us);
                        // Reported by `report_finished_packets`, in the node's submission order.
                        if let Some(fifo) = ctx.nodes.fifo.get(ch.node_ordinal as usize) {
                            fifo.mark_context_done_to(ch.context_handle, done, crate::nt::qpc_us());
                        }
                    } else {
                        let since = ch.pending_since_us.load(Ordering::Acquire);
                        if now_us.saturating_sub(since) > 500_000
                            && ch.hung_logged.swap(1, Ordering::AcqRel) == 0
                        {
                            klog::record(
                                b"HwHung",
                                u64::from(ch.node_ordinal),
                                u64::from(sub),
                                u64::from(cur),
                                u64::from(ch.stall_fence.load(Ordering::Acquire)),
                            );
                            klog::record_u64x2(
                                b"HwSgp",
                                ch.stall_gp0.load(Ordering::Acquire),
                                ch.stall_gp1.load(Ordering::Acquire),
                            );
                            klog::record_u64x2(
                                b"HwHgp0",
                                ch.last_gp0.load(Ordering::Acquire),
                                ch.last_gp1.load(Ordering::Acquire),
                            );
                            klog::record_u64x2(
                                b"HwHgp1",
                                ch.last_gp2.load(Ordering::Acquire),
                                ch.pb0_ring_base
                                    | (u64::from(ch.stall_gp_count.load(Ordering::Acquire)) << 48),
                            );
                            let s0_sub = ch.siblings[0].submitted_fence.load(Ordering::Acquire);
                            let s0_va = ch.siblings[0].sem_cpu_va.load(Ordering::Acquire);
                            let s0_cur = if s0_va != 0 {
                                (unsafe { core::ptr::read_volatile(s0_va as *const u64) }) as u32
                            } else {
                                0
                            };
                            let s1_sub = ch.siblings[1].submitted_fence.load(Ordering::Acquire);
                            let s1_va = ch.siblings[1].sem_cpu_va.load(Ordering::Acquire);
                            let s1_cur = if s1_va != 0 {
                                (unsafe { core::ptr::read_volatile(s1_va as *const u64) }) as u32
                            } else {
                                0
                            };
                            klog::record(
                                b"HwHsib",
                                u64::from(s0_sub),
                                u64::from(s0_cur),
                                u64::from(s1_sub),
                                u64::from(s1_cur),
                            );
                            unsafe {
                                hw.log_hang(&mut ctx.bar0_map, ch_idx, ctx.bar1_pa, ctx.bar1_size)
                            };
                            // Only try the lock: channel teardown holds it while waiting for this thread.
                            if !ctx.gsp_session.is_null() {
                                if let Some(_g) = GspLockGuard::try_acquire(&ctx.gsp_lock) {
                                    unsafe { &mut *ctx.gsp_session }
                                        .drain_events_to_klog(&mut ctx.bar0_map);
                                }
                            }
                        }
                    }
                }
            }
        }
        if some_off {
            unsafe { switch::bring_back(ctx) };
        }
        any_pending |= unsafe { report_finished_packets(ctx) };
        // Jobs that waited for their channel go first, then the queue.
        any_pending |= unsafe { opening::serve(ctx) };
        while !ctx.hw_exec.is_null() {
            let head = ctx.d3d_q_head.load(Ordering::Acquire);
            let tail = ctx.d3d_q_tail.load(Ordering::Acquire);
            if head == tail {
                break;
            }
            any_pending = true;
            if !unsafe { opening::take(ctx, (head & 63) as usize) } {
                break;
            }
            ctx.d3d_q_head
                .store(head.wrapping_add(1), Ordering::Release);
        }
        {
            let flush_now_us = crate::nt::qpc_us();
            if unsafe { report_finished_packets(ctx) } {
                any_pending = true;
            }
            if unsafe { flush_pending_preemptions(ctx, flush_now_us) } {
                any_pending = true;
            }
            count(&ctx.stats.polls);
            let stat_elapsed_us = flush_now_us.saturating_sub(stat_t0_us);
            if stat_elapsed_us >= 1_000_000 {
                ctx.stats.flush(&ctx.nodes, stat_elapsed_us / 1000);
                stat_t0_us = flush_now_us;
            }
        }
        if !boost_done {
            boost_done = unsafe { boost_clocks_once(ctx) };
        }
        let now_us = crate::nt::qpc_us();
        if now_us >= next_hear_us && !ctx.screens.is_empty() {
            next_hear_us = now_us + HEAR_US;
            vidpn::hear(ctx);
        }
        unsafe { boost_under_load(ctx, any_pending, cuda, &mut load) };
        unsafe { clk_tick(ctx, any_pending, &mut clk) };
        // With interrupts the poller only spins for a moment, as a job that small ends before a sleeping thread is
        // awake again. It runs before ordinary threads then: they would hold up every program that waits for the GPU.
        let interrupts = ctx.interrupts.working();
        if interrupts && !urgent {
            urgent = true;
            unsafe { crate::nt::KeSetPriorityThread(crate::nt::PsGetCurrentThread(), 24) };
        }
        let (long_us, burst_us) = if interrupts {
            (INTERRUPT_SPIN_US, INTERRUPT_SPIN_US)
        } else {
            (LONG_JOB_US, BURST_US)
        };
        // Low-latency bounded spin (up to 50 us) when work is in flight so D3D12/DirectML
        // avoids 15.6 ms Windows timer-tick quantization; yield cleanly when idle.
        if any_pending {
            // With the fine tick requested above in effect, sleep one tick instead: that costs at
            // most ~0.5 ms of completion latency. Measured on RTX 5090 (USB4 eGPU), llama.cpp
            // gemma3 4B: same speed as spinning (pp512 ~21.5k, tg128 181.5 t/s) while process
            // System drops from one full core to 0-6% during token generation. (The spin never
            // lasted 50 us: KeQueryUnbiasedInterruptTime only advances once per clock tick, so
            // each spin ran until the next tick.) Without the fine tick, keep the bounded spin.
            let now_us = crate::nt::qpc_us();
            if marks != marks_seen {
                marks_seen = marks;
                moved_us = now_us;
            }
            if fine_tick {
                let interval: i64 = -1_000;
                unsafe { KeDelayExecutionThread(0, 0, &interval) };
            } else if now_us.saturating_sub(moved_us) > long_us
                && (interrupts || submit_fence::poller_can_sleep(timer_res))
            {
                // A long job: half a millisecond at its end does not matter, and the processor core is free
                // meanwhile. New work ends the sleep, and so does the interrupt at the end of the job.
                ctx.shared.wake.sleep(5_000);
            } else {
                // Look again at once: programs wait for the end of a short job, and often several jobs on
                // different engines wait for each other.
                core::hint::spin_loop();
            }
        } else if crate::nt::qpc_us().saturating_sub(moved_us) < burst_us {
            // The next job of a burst comes soon, and waking this thread up takes longer than a small job.
            core::hint::spin_loop();
        } else {
            unsafe { ahead::prepare(ctx, moved_us) };
            ctx.shared.wake.sleep(10_000); // 1 ms, or until work is submitted
        }
    }
    unsafe { crate::nt::ExSetTimerResolution(0, 0) };
    unsafe { PsTerminateSystemThread(0) };
}

unsafe fn start_hw_completion_poller(ctx: &mut WddmAdapterContext) {
    if !ctx.poller_thread.is_null() {
        return;
    }
    ctx.poller_stop.store(0, Ordering::Release);
    ctx.shared.wake.prepare();
    let mut th: Handle = core::ptr::null_mut();
    let st = unsafe {
        PsCreateSystemThread(
            &mut th,
            0x001F_03FF, // THREAD_ALL_ACCESS
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            hw_completion_poller,
            (ctx as *mut WddmAdapterContext).cast(),
        )
    };
    if st >= 0 && !th.is_null() {
        let mut obj: Pvoid = core::ptr::null_mut();
        let rst = unsafe {
            ObReferenceObjectByHandle(
                th,
                0x0010_0000, // SYNCHRONIZE
                core::ptr::null_mut(),
                0, // KernelMode
                &mut obj,
                core::ptr::null_mut(),
            )
        };
        let _ = unsafe { ZwClose(th) };
        if rst >= 0 && !obj.is_null() {
            ctx.poller_thread = obj;
        }
    }
}

unsafe fn stop_hw_completion_poller(ctx: &mut WddmAdapterContext) {
    if ctx.poller_thread.is_null() {
        return;
    }
    ctx.poller_stop.store(1, Ordering::Release);
    let _ = unsafe { KeWaitForSingleObject(ctx.poller_thread, 0, 0, 0, core::ptr::null()) };
    unsafe { ObfDereferenceObject(ctx.poller_thread) };
    ctx.poller_thread = core::ptr::null_mut();
}

/// GA10x: GSP-RM leaves BAR1 in virtual mode (`NV_PBUS_BAR1_BLOCK` 0x1704 = MODE_VIRTUAL | its own BAR1 instance),
/// with nothing mapped where WDDM's segment 0 sits, so CPU access to VRAM allocations went nowhere (a BAR1 test
/// write read back 0). Segment 0 is described as a 1:1 BAR1 window (CPU address = BAR1 + VRAM offset), so BAR1 is
/// switched to MODE_PHYSICAL (BAR1 offset = VRAM offset), then checked both ways against PRAMIN at the start of the
/// segment (free heap, never RM's reserved VRAM). If the check fails the old mode is put back. Logs `G10bar1m`
/// (old 0x1704, new 0x1704, word read through PRAMIN after a BAR1 write, word read through BAR1 after a PRAMIN write).
#[inline(never)]
unsafe fn ga10x_bar1_physical(
    own: &crate::hw_exec::OwnMemory,
    bar0: &mut MappedBar0,
    bar1_phys: u64,
    bar1_size: u64,
    seg_base: u64,
) {
    let old = bar0.read32(0x1704);
    if bar1_phys == 0 || seg_base == 0 || seg_base + 0x1000 > bar1_size {
        klog::record(b"G10bar1m", u64::from(old), u64::MAX, seg_base, bar1_size);
        return;
    }
    if old & 0x8000_0000 != 0 {
        bar0.write32(0x1704, 0);
    }
    let new = bar0.read32(0x1704);
    // PRAMIN window onto the test word (VRAM `seg_base`)
    let win_old = bar0.read32(0x1700);
    bar0.write32(0x1700, (seg_base >> 16) as u32);
    let _ = bar0.read32(0x1700);
    let pramin = 0x0070_0000 + (seg_base & 0xffff) as u32;
    let saved = bar0.read32(pramin);
    let (mut via_pramin, mut via_bar1) = (0u32, 0u32);
    let p = unsafe {
        crate::nt::MmMapIoSpaceEx(
            bar1_phys + seg_base,
            0x1000,
            crate::nt::PAGE_READWRITE | crate::nt::PAGE_NOCACHE,
        )
    };
    if !p.is_null() {
        let u = p.cast::<u32>();
        unsafe { core::ptr::write_volatile(u, 0x6a10_b1a1) };
        let _ = unsafe { core::ptr::read_volatile(u) };
        via_pramin = bar0.read32(pramin);
        bar0.write32(pramin, 0x6a10_b1a2);
        let _ = bar0.read32(pramin);
        via_bar1 = unsafe { core::ptr::read_volatile(u) };
        unsafe { crate::nt::MmUnmapIoSpace(p, 0x1000) };
    }
    bar0.write32(pramin, saved);
    bar0.write32(0x1700, win_old);
    let ok = via_pramin == 0x6a10_b1a1 && via_bar1 == 0x6a10_b1a2;
    if ok {
        own.window.store(bar1_phys, Ordering::Relaxed);
    }
    if !ok && old & 0x8000_0000 != 0 {
        bar0.write32(0x1704, old);
    }
    klog::record(
        b"G10bar1m",
        u64::from(old),
        u64::from(bar0.read32(0x1704)) | u64::from(new) << 32,
        u64::from(via_pramin),
        u64::from(via_bar1) | u64::from(ok) << 32,
    );
}

/// GA10x segment 3: `(base, size)` from the end of the CPU-visible segment (`bar1_size`, at least `seg1_base`) to
/// the end of GSP-RM's client heap (`heap_limit` inclusive), both on 2 MiB. None when that leaves under 64 MiB.
fn ga10x_seg3_range(seg1_base: u64, heap_limit: u64, bar1_size: u64) -> Option<(u64, u64)> {
    const M2: u64 = 0x20_0000;
    let base = (bar1_size.max(seg1_base) + M2 - 1) & !(M2 - 1);
    let end = heap_limit.checked_add(1)? & !(M2 - 1);
    (heap_limit != 0 && end > base && end - base >= 64 << 20).then(|| (base, end - base))
}

unsafe extern "system" fn dxgk_ddi_set_root_page_table(
    miniport_device_context: Pvoid,
    args: *const DxgkArgSetRootPageTable,
) {
    if miniport_device_context.is_null() || args.is_null() {
        return;
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    let _dirty = MarkPtDirty(&raw const ctx.bar0_map);
    let (ctx_h, node_ord, process, lazy, wish) = if arg.h_context.is_null() {
        (0u32, 0u32, 0, false, ChannelWish::default())
    } else {
        let cw = unsafe { &*arg.h_context.cast::<WddmContextWrapper>() };
        (cw.handle, cw.node_ordinal, cw.process, cw.lazy, cw.wish)
    };
    let ap = if ctx.segments.is_vram(arg.segment_id) {
        Aperture::Video
    } else {
        Aperture::SystemCoherent
    };
    let root_pa = ctx.segments.gpu_pa(arg.segment_id, arg.segment_offset);
    {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx
            .wddm_state
            .set_root_page_table(ctx_h, root_pa, ap, Some(&mut ctx.bar0_map));
    }
    klog::record(
        b"SetRootPT",
        u64::from(ctx_h),
        u64::from(arg.segment_id),
        root_pa,
        u64::from(arg.num_entries),
    );
    // At PASSIVE_LEVEL (outside state_lock): bind Blackwell PD4->PD3->WDDM PD2 into live GSP-RM
    // and ensure this WDDM context owns a scheduled GB202 hardware channel (Node 0 or Node 1).
    if !ctx.hw_exec.is_null() && !ctx.gsp_session.is_null() && root_pa != 0 {
        let root = opening::Root::new(ctx_h, node_ord, process, root_pa, ap).with_wish(wish);
        if ctx_h != 0 && ctx_h == ctx.paging_ctx.load(Ordering::Relaxed) {
            ctx.sleep.paging = Some(root);
        }
        if lazy && !unsafe { (*ctx.hw_exec).has_channel(ctx_h) } {
            let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
            if ctx.roots.leave(root) {
                return;
            }
        }
        let ptr = miniport_device_context.cast::<WddmAdapterContext>();
        let _gsp_guard = GspLockGuard::acquire(unsafe { &(*ptr).gsp_lock });
        let ctx = unsafe { &mut *ptr };
        let open = unsafe { open_context(ctx, &root) };
        if lazy {
            let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
            ctx.roots.opened(ctx_h, open);
        }
    }
}

/// Binds the page tables of a context and makes its channel. True when there is one.
///
/// # Safety
/// PASSIVE_LEVEL. The caller owns `gsp_lock`.
#[inline(never)]
unsafe fn open_context(ctx: &mut WddmAdapterContext, root: &opening::Root) -> bool {
    let (ctx_h, node_ord, process) = (root.context, root.node, root.process);
    let (root_pa, ap) = (root.address, root.aperture);
    let _dirty = MarkPtDirty(&raw const ctx.bar0_map);
    {
        let root_host_pa = root_host_pa_for(ctx, root_pa, ap);
        let hw = unsafe { &mut *ctx.hw_exec };
        let gsp = unsafe { &mut *ctx.gsp_session };
        // GA10x: the golden GR context comes before the first GR channel; without it no GR channel is built.
        let gr_node = ctx_h != 0 && nv_win_core::rmapi::video::is_graphics(node_ord);
        if gr_node && !unsafe { hw.ensure_golden_ctx(gsp, &mut ctx.bar0_map) } {
            klog::record(b"GoldNone", u64::from(ctx_h), u64::from(node_ord), 0, 0);
            return false;
        }
        for attempt in 1..=3u64 {
            let Some(va_idx) = (unsafe {
                hw.bind_vaspace_live(gsp, &mut ctx.bar0_map, root_pa, ap, root_host_pa)
            }) else {
                break;
            };
            if ctx_h == 0 || node_ord >= nv_win_core::rmapi::video::node_count(ctx.adapter.identity)
            {
                break;
            }
            let bar0 = &mut ctx.bar0_map;
            let _ =
                unsafe { hw.ensure_channel_live(gsp, bar0, ctx_h, node_ord, va_idx, root.wish) };
            if !hw.self_test_failed {
                if let Some(i) = hw.find_channel(ctx_h) {
                    hw.channels[i].process = process;
                }
                break;
            }
            // The channel never ran; work given to it would never finish. Build a new one.
            unsafe { hw.destroy_channel(Some(&mut *gsp), &mut ctx.bar0_map, ctx_h) };
            klog::record(
                b"HwRetry",
                u64::from(ctx_h),
                u64::from(node_ord),
                attempt,
                0,
            );
        }
        hw.find_channel(ctx_h).is_some()
    }
}

unsafe extern "system" fn dxgk_ddi_map_cpu_host_aperture(
    miniport_device_context: Pvoid,
    args: *const DxgkArgMapCpuHostAperture,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    let first_page = if arg.p_cpu_host_aperture_pages.is_null() {
        0
    } else {
        unsafe { *arg.p_cpu_host_aperture_pages }
    };
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    NtStatus::from_nv_status(ctx.wddm_state.map_cpu_host_aperture(
        arg.h_allocation as u32,
        u64::from(first_page),
        arg.number_of_pages,
    ))
    .raw()
}

unsafe extern "system" fn dxgk_ddi_unmap_cpu_host_aperture(
    miniport_device_context: Pvoid,
    args: *const DxgkArgUnmapCpuHostAperture,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    let first_page = if arg.p_cpu_host_aperture_pages.is_null() {
        0
    } else {
        unsafe { *arg.p_cpu_host_aperture_pages }
    };
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    let _ = ctx
        .wddm_state
        .unmap_cpu_host_aperture(u64::from(first_page));
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_create_hw_queue(
    h_context: Pvoid,
    args: *mut DxgkArgCreateHwQueue,
) -> NtStatusRaw {
    if h_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let cw = unsafe { &*h_context.cast::<WddmContextWrapper>() };
    if cw.adapter.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *cw.adapter };
    let arg = unsafe { &mut *args };
    let handle = {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        match ctx
            .wddm_state
            .create_hw_queue(cw.handle, arg.hw_queue_progress_fence_gpu_va)
        {
            Ok(h) => h,
            Err(e) => return NtStatus::from_nv_status(e).raw(),
        }
    };
    let raw = unsafe {
        ExAllocatePool2(
            POOL_FLAG_NON_PAGED,
            size_of::<WddmHwQueueWrapper>(),
            NVWIN_POOL_TAG,
        )
    };
    if raw.is_null() {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.destroy_hw_queue(handle);
        return NtStatus::INSUFFICIENT_RESOURCES.raw();
    }
    unsafe {
        let w = raw.cast::<WddmHwQueueWrapper>();
        (*w).adapter = cw.adapter;
        (*w).handle = handle;
        arg.h_hw_queue = raw;
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_destroy_hw_queue(h_hw_queue: Pvoid) -> NtStatusRaw {
    if h_hw_queue.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let w = unsafe { &*h_hw_queue.cast::<WddmHwQueueWrapper>() };
    if !w.adapter.is_null() {
        let ctx = unsafe { &mut *w.adapter };
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.destroy_hw_queue(w.handle);
    }
    unsafe { ExFreePoolWithTag(h_hw_queue, NVWIN_POOL_TAG) };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_submit_command_to_hw_queue(
    miniport_device_context: Pvoid,
    args: *const DxgkArgSubmitCommandToHwQueue,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    let hwq_h = if arg.h_hw_queue.is_null() {
        0
    } else {
        unsafe { (*arg.h_hw_queue.cast::<WddmHwQueueWrapper>()).handle }
    };
    let family = ctx
        .adapter
        .identity
        .map_or(ArchFamily::Blackwell2, |id| id.arch_family);
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    let res = ctx.wddm_state.submit_gpfifo_work(
        family,
        hwq_h,
        0,
        arg.dma_buffer_virtual_address,
        arg.dma_buffer_size,
        arg.hw_queue_progress_fence_id as u32,
        arg.hw_queue_progress_fence_id,
        true,
        Some(&mut ctx.bar0_map),
    );
    match res {
        Ok(_) => NtStatus::SUCCESS.raw(),
        Err(e) => NtStatus::from_nv_status(e).raw(),
    }
}

unsafe extern "system" fn dxgk_ddi_signal_monitored_fence(
    h_context: Pvoid,
    args: *mut DxgkArgSignalMonitoredFence,
) -> NtStatusRaw {
    if h_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let cw = unsafe { &*h_context.cast::<WddmContextWrapper>() };
    if cw.adapter.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *cw.adapter };
    let arg = unsafe { &*args };
    if !arg.monitored_fence_cpu_va.is_null() {
        unsafe {
            core::ptr::write_volatile(
                arg.monitored_fence_cpu_va.cast::<u64>(),
                arg.monitored_fence_value,
            );
        }
    }
    {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx
            .wddm_state
            .signal_monitored_fence(arg.monitored_fence_value);
    }
    NtStatus::SUCCESS.raw()
}

/// `DXGKARG_GETSTANDARDALLOCATIONDRIVERDATA`.
#[repr(C)]
pub struct DxgkArgGetStandardAllocationDriverData {
    /// `D3DKMDT_STANDARDALLOCATION_TYPE`.
    pub kind: u32,
    /// Structure of the kind.
    pub request: Pvoid,
    pub allocation_data: Pvoid,
    pub allocation_size: u32,
    pub resource_data: Pvoid,
    pub resource_size: u32,
    pub adapter: u32,
}

const _: () = {
    assert!(offset_of!(DxgkArgGetStandardAllocationDriverData, request) == 8);
    assert!(offset_of!(DxgkArgGetStandardAllocationDriverData, allocation_size) == 0x18);
    assert!(offset_of!(DxgkArgGetStandardAllocationDriverData, adapter) == 0x2c);
    assert!(size_of::<DxgkArgGetStandardAllocationDriverData>() == 0x30);
};

unsafe extern "system" fn dxgk_ddi_get_standard_allocation_driver_data(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    unsafe { allocation::standard(&mut *args.cast()) }.raw()
}

unsafe extern "system" fn dxgk_ddi_create_context(
    h_device: Pvoid,
    args: *mut DxgkArgCreateContext,
) -> NtStatusRaw {
    if h_device.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let dev = unsafe { &*h_device.cast::<WddmDeviceWrapper>() };
    if dev.adapter.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *dev.adapter };
    let arg = unsafe { &mut *args };
    let handle = {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        match ctx
            .wddm_state
            .create_context(dev.handle, arg.node_ordinal, arg.engine_affinity)
        {
            Ok(h) => h,
            Err(nv_err) => return NtStatus::from_nv_status(nv_err).raw(),
        }
    };
    let raw = unsafe {
        ExAllocatePool2(
            POOL_FLAG_NON_PAGED,
            size_of::<WddmContextWrapper>(),
            NVWIN_POOL_TAG,
        )
    };
    if raw.is_null() {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.destroy_context(handle);
        return NtStatus::INSUFFICIENT_RESOURCES.raw();
    }
    // The system paging context sets SystemContext (bit 0) and VirtualAddressing (bit 2) on WDDM 2.7;
    // it still needs a DMA buffer and allocation list (upstream PR #56).
    let is_user_va = (arg.flags & 0x4) != 0 && (arg.flags & 0x1) == 0;
    if (arg.flags & 0x1) != 0 {
        // The system paging context: paging buffers with no hContext run on its channel.
        ctx.paging_ctx.store(handle, Ordering::Relaxed);
    }
    unsafe {
        let w = raw.cast::<WddmContextWrapper>();
        (*w).adapter = dev.adapter;
        (*w).handle = handle;
        (*w).node_ordinal = arg.node_ordinal;
        (*w).process = crate::process_exit::current_process();
        (*w).lazy = is_user_va;
        (*w).wish = ChannelWish::default();
        arg.h_context = raw;
        if !arg.private_driver_data.is_null() && arg.private_driver_data_size >= 0x0db4 {
            let pdata = core::slice::from_raw_parts_mut(
                arg.private_driver_data.cast::<u8>(),
                arg.private_driver_data_size as usize,
            );
            let magic = u32::from_le_bytes(pdata[0..4].try_into().unwrap());
            let sub_magic = u32::from_le_bytes(pdata[0x0c..0x10].try_into().unwrap());
            if magic == nv_win_abi::wddm::NVL_ESC_SIGNATURE {
                (*w).wish = ChannelWish::read(pdata);
                // Stock 621.47 sets both for every context on every node. NVENC gives up without the first one, ray tracing without
                // the second one.
                pdata[0x0d7c..0x0d80].copy_from_slice(&1u32.to_le_bytes());
                pdata[0x0d90..0x0d98]
                    .copy_from_slice(&nv_win_core::mmu::RAY_TRACING_PAGE.to_le_bytes());
            }
            // Direct3D ("NVDX"), Vulkan and OpenGL ("NVGL"). CUDA brings its entries in the data of its jobs.
            if magic == nv_win_abi::wddm::NVL_ESC_SIGNATURE
                && matches!(sub_magic, 0x4e56_4458 | 0x4e56_474c)
            {
                crate::hw_exec::channel_answer(arg.node_ordinal).write(pdata);
            }
            if magic == nv_win_abi::wddm::NVL_ESC_SIGNATURE && sub_magic == 0x4e56_4458 {
                pdata[0x0d70..0x0d74].copy_from_slice(&handle.to_le_bytes());
                pdata[0x0d74..0x0d78].copy_from_slice(&1u32.to_le_bytes());
            }
        }
        // A program that presents by copy has the kernel write the copy (`DxgkDdiPresent`), and that needs a DMA buffer. Windows
        // makes it with the first present. It has to be in a segment: VidMm maps the allocation behind it, and there is
        // none for memory outside of the segments. Segment 2 is system memory.
        let presents = is_user_va && arg.node_ordinal == 0;
        arg.context_info = DxgkContextInfo {
            dma_buffer_size: if is_user_va && !presents { 0 } else { 0x10000 },
            dma_buffer_segment_set: if presents { 0b10 } else { 0 },
            dma_buffer_private_data_size: 0x4000,
            allocation_list_size: if is_user_va { 0 } else { 0x200 },
            patch_location_list_size: 0,
            reserved: 0,
            caps: 1, // NoPatchingRequired
            paging_companion_node_id: 0,
        };
    }
    ctx.cuda.context_made(arg.node_ordinal);
    klog::record(
        b"CreateCtx",
        u64::from(handle),
        u64::from(arg.node_ordinal),
        u64::from(arg.flags),
        u64::from(arg.private_driver_data_size),
    );
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_destroy_context(h_context: Pvoid) -> NtStatusRaw {
    if h_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let w = unsafe { &*h_context.cast::<WddmContextWrapper>() };
    klog::record(
        b"DestrCtx",
        u64::from(w.handle),
        u64::from(w.node_ordinal),
        0,
        0,
    );
    if !w.adapter.is_null() {
        let ctx = unsafe { &mut *w.adapter };
        ctx.cuda.context_gone(w.node_ordinal);
        ctx.sleep.forget(w.handle);
        if !ctx.hw_exec.is_null() {
            let _gsp_guard = GspLockGuard::acquire(&ctx.gsp_lock);
            {
                let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
                ctx.roots.forget(w.handle);
            }
            let gsp_opt = if ctx.gsp_session.is_null() {
                None
            } else {
                Some(unsafe { &mut *ctx.gsp_session })
            };
            unsafe { (*ctx.hw_exec).destroy_channel(gsp_opt, &mut ctx.bar0_map, w.handle) };
            for fifo in &ctx.nodes.fifo {
                fifo.mark_context_gone(w.handle);
            }
        }
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.destroy_context(w.handle);
    }
    unsafe { ExFreePoolWithTag(h_context, NVWIN_POOL_TAG) };
    NtStatus::SUCCESS.raw()
}

/// Copy-engine methods per paging operation: at most this many chunks of 1 GiB.
const PG_CHUNK: u64 = 1 << 30;
const PG_MAX_CHUNKS: usize = 16;
const PG_MAX_WORDS: usize = PG_MAX_CHUNKS * 12;
/// AMPERE_DMA_COPY_B LAUNCH_DMA: NON_PIPELINED (2) | FLUSH (bit 2) | SRC/DST PITCH (bits 7, 8), virtual addresses.
const PG_LAUNCH: u32 = 2 | 1 << 2 | 1 << 7 | 1 << 8;

/// TRANSFER_VIRTUAL as copy-engine methods (subchannel 4): per 1 GiB chunk OFFSET_IN/OUT (0x400..0x40c),
/// LINE_LENGTH_IN (0x418), LAUNCH_DMA (0x300). Returns the word count (0 for size 0 or over 16 GiB).
fn paging_copy_methods(w: &mut [u32; PG_MAX_WORDS], src: u64, dst: u64, size: u64) -> usize {
    if size == 0 || size > PG_CHUNK * PG_MAX_CHUNKS as u64 {
        return 0;
    }
    let mut n = 0;
    let mut off = 0u64;
    while off < size {
        let len = (size - off).min(PG_CHUNK);
        let (s, d) = (src + off, dst + off);
        for v in [
            0x2004_8100,
            (s >> 32) as u32,
            s as u32,
            (d >> 32) as u32,
            d as u32,
            0x2001_8106,
            len as u32,
            0x2001_80c0,
            PG_LAUNCH,
        ] {
            w[n] = v;
            n += 1;
        }
        off += len;
    }
    n
}

/// FILL_VIRTUAL as copy-engine methods: remap with every destination component CONST_A (SET_REMAP_CONST_A 0x700 =
/// pattern, SET_REMAP_COMPONENTS 0x708 = DST_X CONST_A | COMPONENT_SIZE FOUR | one component), LINE_LENGTH_IN in
/// 4-byte components, LAUNCH_DMA | REMAP_ENABLE (bit 10). The size is rounded down to 4 bytes.
fn paging_fill_methods(w: &mut [u32; PG_MAX_WORDS], dst: u64, size: u64, pattern: u32) -> usize {
    let size = size & !3;
    if size == 0 || size > PG_CHUNK * PG_MAX_CHUNKS as u64 {
        return 0;
    }
    let mut n = 0;
    for v in [0x2002_81c0, pattern, 0, 0x2001_81c2, 4 | 3 << 16] {
        w[n] = v;
        n += 1;
    }
    let mut off = 0u64;
    while off < size {
        let len = (size - off).min(PG_CHUNK);
        let d = dst + off;
        for v in [
            0x2004_8100,
            (d >> 32) as u32,
            d as u32,
            (d >> 32) as u32,
            d as u32,
            0x2001_8106,
            (len / 4) as u32,
            0x2001_80c0,
            PG_LAUNCH | 1 << 10,
        ] {
            w[n] = v;
            n += 1;
        }
        off += len;
    }
    n
}

/// Appends `words` to the paging buffer and advances `pDmaBuffer` (the paging context's SubmitCommandVirtual runs
/// them). STATUS_GRAPHICS_INSUFFICIENT_DMA_BUFFER when they do not fit (VidMm submits and calls again).
unsafe fn paging_emit(
    arg: &mut DxgkArgBuildPagingBuffer,
    words: &[u32],
) -> Result<(), NtStatusRaw> {
    if words.is_empty() || arg.p_dma_buffer.is_null() {
        return Ok(());
    }
    let bytes = words.len() * 4;
    if (arg.dma_size as usize) < bytes {
        return Err(0xC01E_0001u32 as NtStatusRaw);
    }
    let p = arg.p_dma_buffer.cast::<u32>();
    for (i, &v) in words.iter().enumerate() {
        unsafe { core::ptr::write_volatile(p.add(i), v) };
    }
    arg.p_dma_buffer = unsafe { arg.p_dma_buffer.cast::<u8>().add(bytes).cast() };
    arg.dma_size -= bytes as u32;
    Ok(())
}

/// Counts the 64 KiB PTEs VidMm hands over. Klog "Pt64" for the first 8: VA of the update, physical address,
/// index; "Pt64Err" (first 8) for a page that is not 64 KiB aligned, which is written as invalid.
fn note_64k_pte(first_va: u64, pa: u64, idx: usize) {
    static SEEN: AtomicU32 = AtomicU32::new(0);
    static BAD: AtomicU32 = AtomicU32::new(0);
    let n = SEEN.load(Ordering::Relaxed);
    if n < 8 {
        SEEN.store(n + 1, Ordering::Relaxed);
        klog::record(b"Pt64", first_va, pa, idx as u64, 0);
    }
    if pa & 0xffff != 0 && BAD.load(Ordering::Relaxed) < 8 {
        BAD.fetch_add(1, Ordering::Relaxed);
        klog::record(b"Pt64Err", first_va, pa, idx as u64, 0);
    }
}

/// `PgKind`: the first 32 updates with a kind of their own (depth, compressed): the kind << 32 | number of entries, GPU
/// address, what the library asked for with the mapping, the flags of the update (8: pages of 64 KiB) << 32 | level.
#[inline(never)]
fn note_kind(kind: u8, upd: &DxgkBuildPagingUpdatePageTable) {
    static LOGGED: AtomicU32 = AtomicU32::new(0);
    if LOGGED.load(Ordering::Relaxed) < 32 {
        LOGGED.fetch_add(1, Ordering::Relaxed);
        klog::record(
            b"PgKind",
            u64::from(kind) << 32 | u64::from(upd.num_page_table_entries),
            upd.first_pte_virtual_address,
            upd.driver_protection,
            u64::from(upd.flags) << 32 | u64::from(upd.page_table_level),
        );
    }
}

/// `DXGK_PTE`: an entry of level 1 that is a page of 2 MiB, not a table.
const PTE_LARGE_PAGE: u64 = 0x400;

/// `Large`: the first pages of 2 MiB (GPU address, physical address, index), and each one that could not be written
/// (`LargeErr`).
fn note_large_page(written: bool, va: u64, pa: u64, idx: usize) {
    static LOGGED: AtomicU32 = AtomicU32::new(0);
    if LOGGED.fetch_add(1, Ordering::Relaxed) < 4 || !written {
        let name: &[u8] = if written { b"Large" } else { b"LargeErr" };
        klog::record(name, va, pa, idx as u64, 0);
    }
}

/// Marks the page tables of the card as changed when it goes out of scope.
struct MarkPtDirty(*const MappedBar0);

impl Drop for MarkPtDirty {
    fn drop(&mut self) {
        // SAFETY: the adapter outlives the paging call that made this.
        unsafe { &*self.0 }.note_changed_pages();
    }
}

/// VIRTUAL_FILL as copy-engine methods, with a stack frame of its own.
#[inline(never)]
unsafe fn emit_fill(
    arg: &mut DxgkArgBuildPagingBuffer,
    dst: u64,
    size: u64,
    pattern: u32,
) -> Result<(), NtStatusRaw> {
    let mut w = [0u32; PG_MAX_WORDS];
    let n = paging_fill_methods(&mut w, dst, size, pattern);
    unsafe { paging_emit(arg, &w[..n]) }
}

/// TRANSFER_VIRTUAL as copy-engine methods, with a stack frame of its own.
#[inline(never)]
unsafe fn emit_copy(
    arg: &mut DxgkArgBuildPagingBuffer,
    src: u64,
    dst: u64,
    size: u64,
) -> Result<(), NtStatusRaw> {
    let mut w = [0u32; PG_MAX_WORDS];
    let n = paging_copy_methods(&mut w, src, dst, size);
    unsafe { paging_emit(arg, &w[..n]) }
}

unsafe extern "system" fn dxgk_ddi_build_paging_buffer(
    miniport_device_context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &mut *args.cast::<DxgkArgBuildPagingBuffer>() };
    // DXGK_OPERATION_FLUSH_TLB is the one operation that changes nothing.
    let _dirty = (arg.operation != 12).then(|| MarkPtDirty(&raw const ctx.bar0_map));
    match arg.operation {
        11 => {
            // DXGK_OPERATION_UPDATE_PAGE_TABLE: write native Blackwell Ver3 PDEs/dual-PDE0s/PTEs.
            let upd = unsafe {
                &*(arg
                    .payload
                    .as_ptr()
                    .cast::<DxgkBuildPagingUpdatePageTable>())
            };
            let pt_cpu = upd.page_table_address_lo as *mut u8;
            let repeat = (upd.flags & 1) != 0;
            // Use64KBPages (bit 3): a level-0 update of a 64 KiB page table (GA10x only, see GpuMmuCaps).
            let use_64k = (upd.flags & 8) != 0;
            let windows = ctx
                .fills
                .as_ref()
                .is_some_and(|f| f.is_system_process(upd.h_process as usize));
            let l2 = unsafe { allocation::l2_cached(upd.h_allocation, windows) };
            // The kind of the page of entry `i`.
            let kind = |i: usize, bytes: u64, local: bool| {
                let entry = if repeat { 0 } else { i };
                let pages = PoolPages::of_entry(upd.allocation_offset_in_bytes, entry, bytes);
                let protection = upd.driver_protection;
                let kind = unsafe {
                    allocation::page_kind(upd.h_allocation, windows, pages, protection, local)
                };
                if kind != 6 {
                    note_kind(kind, upd);
                }
                kind
            };
            if upd.update_mode == 0 && !pt_cpu.is_null() && !upd.p_page_table_entries.is_null() {
                let count = upd.num_page_table_entries as usize;
                let start = upd.start_index as usize;
                let mut i = 0usize;
                while i < count {
                    let src = unsafe { *upd.p_page_table_entries.add(if repeat { 0 } else { i }) };
                    let valid = (src.flags & 1) != 0 && (src.flags & 2) == 0;
                    // GA10x: what the processor writes does not reach the L2 cache of the card. So system memory is only
                    // cached there when the library asked for it. With all of it cached, a reused push buffer ran old
                    // bytes, and the copy engines hung (13 Dec).
                    let cached = ctx.segments.is_vram(((src.flags >> 5) & 0x1f) as u32)
                        || if crate::hw_exec::is_ampere() {
                            l2
                        } else {
                            src.flags & 4 != 0
                        };
                    let ro = (src.flags & 8) != 0;
                    let seg = ((src.flags >> 5) & 0x1f) as u32;
                    let ap = if ctx.segments.is_vram(seg) {
                        Aperture::Video
                    } else {
                        Aperture::SystemCoherent
                    };
                    let pa = ctx.segments.gpu_pa(seg, src.page_address << 12);
                    let idx = start + i;
                    // the first video-memory PTEs VidMm hands over: shows whether its addresses include segment 0's
                    // BaseAddress (GA10x moves it past GSP-RM's reserved VRAM).
                    if valid && ctx.segments.is_vram(seg) {
                        static VID_PTE_LOGS: core::sync::atomic::AtomicU32 =
                            core::sync::atomic::AtomicU32::new(0);
                        if VID_PTE_LOGS.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 4 {
                            klog::record(
                                b"VidPte",
                                pa,
                                u64::from(upd.page_table_level),
                                idx as u64,
                                src.page_address << 12,
                            );
                        }
                    }
                    match upd.page_table_level {
                        0 if idx < wddm_leaf_entries(use_64k) => {
                            if valid && use_64k {
                                note_64k_pte(upd.first_pte_virtual_address, pa, idx);
                            }
                            let page = if use_64k {
                                nv_win_core::mmu::K64
                            } else {
                                nv_win_core::mmu::K4
                            };
                            let val = if valid && !(use_64k && pa & 0xffff != 0) {
                                crate::hw_exec::mmu_page(
                                    Pte {
                                        address: pa,
                                        aperture: ap,
                                        protection: if ro {
                                            Protection::ReadOnly
                                        } else {
                                            Protection::ReadWriteAtomic
                                        },
                                        cached,
                                        access_counters_disabled: true,
                                    },
                                    page,
                                    kind(i, page, ap == Aperture::Video),
                                    ctx.surface_memory.lines,
                                )
                                .unwrap_or(0)
                            } else {
                                crate::hw_exec::mmu_unmapped(src.flags, 0)
                            };
                            unsafe {
                                core::ptr::write_volatile(pt_cpu.cast::<u64>().add(idx), val)
                            };
                        }
                        1 if idx < 256 => {
                            // The 64 KiB page table comes in its own list (DualPteSupported). A page of 2 MiB may come in
                            // either one, and takes the place of the 64 KiB table.
                            let list = upd.p_page_table_entries_64kb;
                            let listed = (!list.is_null() && crate::hw_exec::is_ampere())
                                .then(|| unsafe { *list.add(if repeat { 0 } else { i }) });
                            let wide = listed.filter(|b| b.flags & 3 == 1);
                            let is_large = |e: &DxgkPte| e.flags & PTE_LARGE_PAGE != 0;
                            let large = if valid && is_large(&src) {
                                Some(src)
                            } else {
                                wide.filter(is_large)
                            };
                            let table = |e: DxgkPte| {
                                let seg = ((e.flags >> 5) & 0x1f) as u32;
                                let vram = ctx.segments.is_vram(seg);
                                let ap = if vram {
                                    Aperture::Video
                                } else {
                                    Aperture::SystemCoherent
                                };
                                (ctx.segments.gpu_pa(seg, e.page_address << 12), ap, !vram)
                            };
                            let big = wide.filter(|_| large.is_none()).map(table);
                            let small = (valid && !is_large(&src)).then_some((pa, ap, !cached));
                            let [mut lo, hi] = crate::hw_exec::mmu_dual_pde0(big, small)
                                .unwrap_or([crate::hw_exec::mmu_pde_invalid(); 2]);
                            if wide.is_none() && !valid {
                                // Neither list maps anything: 2 MiB that fault, or that read as zero.
                                let zero = listed.filter(|b| b.flags & 3 == 3).unwrap_or(src);
                                lo = crate::hw_exec::mmu_unmapped(zero.flags, lo);
                            }
                            if let Some(e) = large {
                                let (address, aperture, _) = table(e);
                                let page = Pte {
                                    address,
                                    aperture,
                                    protection: if e.flags & 8 != 0 {
                                        Protection::ReadOnly
                                    } else {
                                        Protection::ReadWriteAtomic
                                    },
                                    cached: aperture == Aperture::Video,
                                    access_counters_disabled: false,
                                };
                                let pte = nv_win_core::mmu::encode_page_v2(
                                    page,
                                    nv_win_core::mmu::M2,
                                    kind(i, nv_win_core::mmu::M2, aperture == Aperture::Video),
                                    ctx.surface_memory.lines,
                                );
                                let va = upd
                                    .first_pte_virtual_address
                                    .wrapping_add(i as u64 * nv_win_core::mmu::M2);
                                note_large_page(pte.is_ok(), va, address, idx);
                                lo = pte.unwrap_or(0);
                                if let Some(fills) = &ctx.fills {
                                    let process = upd.h_process as usize;
                                    unsafe { fills.note_large_update(process, va, &e) };
                                }
                            }
                            // The GPU may be at work in this address space: at no moment may the entry be empty. A
                            // page counts before the table behind it.
                            let at = if lo & 1 != 0 {
                                [(0, lo), (1, hi)]
                            } else {
                                [(1, hi), (0, lo)]
                            };
                            for (word, value) in at {
                                unsafe {
                                    let entry = pt_cpu.cast::<u64>().add(idx * 2 + word);
                                    core::ptr::write_volatile(entry, value);
                                }
                            }
                        }
                        2 | 3 if idx < 512 => {
                            // Never clobber KMD's private PD2[3] entry at level 3.
                            if upd.page_table_level == 3 && idx == 3 {
                                i += 1;
                                continue;
                            }
                            let val = if valid {
                                crate::hw_exec::mmu_pde(pa, ap, !cached)
                                    .unwrap_or(crate::hw_exec::mmu_pde_invalid())
                            } else {
                                crate::hw_exec::mmu_unmapped(
                                    src.flags,
                                    crate::hw_exec::mmu_pde_invalid(),
                                )
                            };
                            unsafe {
                                core::ptr::write_volatile(pt_cpu.cast::<u64>().add(idx), val)
                            };
                        }
                        _ => {}
                    }
                    i += 1;
                }
                if let (0, false, Some(fills)) = (upd.page_table_level, use_64k, &ctx.fills) {
                    // Shadow paging-process PTEs so VIRTUAL_FILL can find the VRAM behind them.
                    let _ = unsafe {
                        fills.note_leaf_update(
                            upd.h_process as usize,
                            upd.first_pte_virtual_address,
                            upd.p_page_table_entries,
                            count,
                            repeat,
                        )
                    };
                }
                if upd.page_table_level == 3 && !ctx.hw_exec.is_null() {
                    // The root may live in host memory or in VRAM (seen through BAR1). Key the
                    // address space by the same GPU-side address `SetRootPageTable` reports: the
                    // host physical address, or the framebuffer offset (= segment offset, since
                    // BAR1 runs in physical mode at base 0) for a VRAM root.
                    let host_pa = unsafe { MmGetPhysicalAddress(pt_cpu.cast()) };
                    let (key, ap) = root_key_from_host_pa(ctx, host_pa);
                    // Under the GSP lock: another thread may be binding an address space right now, and both
                    // could take the same free `vaspaces` slot. "RootWait" (first 16): the lock was busy.
                    static ROOT_WAITS: AtomicU32 = AtomicU32::new(0);
                    let _gsp_guard = match GspLockGuard::try_acquire(&ctx.gsp_lock) {
                        Some(g) => g,
                        None => {
                            let n = ROOT_WAITS.fetch_add(1, Ordering::Relaxed);
                            if n < 16 || n.is_power_of_two() {
                                klog::record(b"RootWait", key, u64::from(n) + 1, 0, 0);
                            }
                            GspLockGuard::acquire(&ctx.gsp_lock)
                        }
                    };
                    unsafe { (*ctx.hw_exec).patch_wddm_pd2(key, host_pa, ap, pt_cpu) };
                }
                core::sync::atomic::fence(Ordering::SeqCst);
                if count > 0 {
                    let s0 = unsafe { *upd.p_page_table_entries };
                    if upd.page_table_level == 0
                        && upd.first_pte_virtual_address == 0x0000_0002_0260_0000
                        && (s0.flags & 1) != 0
                        && !ctx.hw_exec.is_null()
                    {
                        unsafe { (*ctx.hw_exec).last_ce_pb_pa = s0.page_address << 12 };
                    }
                }
            }
        }
        12 => {
            // DXGK_OPERATION_FLUSH_TLB: synchronous Blackwell GB202 MMU TLB + L2 sysmem flush.
            crate::hw_exec::flush_tlb_gb202(&mut ctx.bar0_map);
        }
        9 => {
            // DXGK_OPERATION_VIRTUAL_FILL: write the pattern into the VRAM behind the paging-process
            // VA range (see `paging_fill`). Klog "PgFill": a = dest GPU VA, b = size,
            // c = bytes filled, d = pattern. "PgFillX" (only if anything was skipped):
            // a = dest VA, b = bytes not mapped in the shadow, c = bytes in system memory.
            let fv = unsafe { &*(arg.payload.as_ptr().cast::<DxgkBuildPagingFillVirtual>()) };
            unsafe {
                allocation::moved(
                    &ctx.resident,
                    fv.h_allocation,
                    fv.allocation_offset_in_bytes,
                    true,
                )
            };
            if crate::hw_exec::is_ampere() {
                // GA10x: VRAM past the 256 MiB BAR1 window is not CPU-reachable, so fill on the copy engine
                // (methods run by the paging context's channel in SubmitCommandVirtual).
                let (dst, size, pat) = (
                    fv.destination_virtual_address,
                    fv.fill_size_in_bytes,
                    fv.fill_pattern,
                );
                klog::record(
                    b"PgFill",
                    dst,
                    size,
                    u64::from(pat),
                    u64::from(arg.dma_size),
                );
                if let Err(st) = unsafe { emit_fill(arg, dst, size, pat) } {
                    return st;
                }
            } else if let Some(fills) = &ctx.fills {
                let r = unsafe {
                    fills.execute(
                        ctx.bar1_pa,
                        ctx.bar1_size,
                        fv.destination_virtual_address,
                        fv.fill_size_in_bytes,
                        fv.fill_pattern,
                    )
                };
                if r.unmapped != 0 || r.sysmem != 0 {
                    klog::record(
                        b"PgFillX",
                        fv.destination_virtual_address,
                        r.unmapped,
                        r.sysmem,
                        0,
                    );
                }
            }
        }
        8 => {
            let tv = unsafe {
                &*(arg
                    .payload
                    .as_ptr()
                    .cast::<DxgkBuildPagingTransferVirtual>())
            };
            let (src, dst, size) = (
                tv.source_virtual_address,
                tv.destination_virtual_address,
                tv.transfer_size_in_bytes,
            );
            // DXGK_MEMORY_TRANSFER_DIRECTION: 0 to system memory, 1 to video memory, 2 stays where it is.
            if tv.transfer_direction <= 1 {
                unsafe {
                    allocation::moved(
                        &ctx.resident,
                        tv.h_allocation,
                        tv.allocation_offset_in_bytes,
                        tv.transfer_direction == 1,
                    )
                };
            }
            klog::record(
                b"PgXfer",
                src,
                dst,
                size,
                u64::from(tv.transfer_direction) | u64::from(arg.dma_size) << 32,
            );
            if !crate::hw_exec::is_ampere() {
                return NtStatus::SUCCESS.raw();
            }
            if let Err(st) = unsafe { emit_copy(arg, src, dst, size) } {
                return st;
            }
        }
        // DXGK_OPERATION_DISCARD_CONTENT: the first field is the allocation. It arrives hundreds of times per process, so it
        // is not logged (it used to push everything else out of the ring).
        2 => unsafe {
            let h = arg.payload.as_ptr().cast::<Pvoid>().read();
            allocation::moved(&ctx.resident, h, 0, false);
        },
        // Any other paging operation is not executed. Klog "BuildPg": a = operation.
        _ => klog::record(
            b"BuildPg",
            u64::from(arg.operation),
            u64::from(arg.dma_size),
            0,
            0,
        ),
    }
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    let _ = ctx
        .wddm_state
        .build_paging_op(arg.operation, 0, 0, 0, Aperture::Video, None);
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_submit_command(
    miniport_device_context: Pvoid,
    args: *const DxgkArgSubmitCommand,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    let stat_t0_us = crate::nt::qpc_us();
    let fence_id = arg.submission_fence_id;
    let node_ord = arg.node_ordinal;
    let eng_ord = arg.engine_ordinal;
    ctx.nodes.take(fence_id, 0, node_ord, eng_ord, 0);
    klog::record(
        b"Submit",
        u64::from(fence_id),
        u64::from(node_ord),
        u64::from(arg.dma_buffer_size),
        u64::from(arg.flags),
    );
    {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.submit_command(0, fence_id, false);
    }
    // Paging buffer work (CPU-virtual page table updates) already completed in BuildPagingBuffer.
    // Report it after this DDI returns (see `Nodes::done`), never from inside it.
    ctx.nodes.done(fence_id, node_ord);
    ctx.stats.submitted(stat_t0_us);
    ctx.shared.wake.wake();
    NtStatus::SUCCESS.raw()
}

/// Requests the highest P-state from GSP-RM until cleared (`request_perf_boost`), once, from the
/// completion poller (PASSIVE_LEVEL system thread) as soon as GSP-RM is ready. Returns `true`
/// when done (or when there is no GSP session), `false` to retry on the next iteration.
///
/// The boost is never cleared. Measured on RTX 5090 (GSP-RM 620.67.01, USB4 eGPU, llama.cpp
/// gemma3 4B Q4_K_M): with it, pp512 ~21.9k t/s and tg128 ~181 t/s at ~280 W under load and
/// ~68 W idle in P0. Variants that were tried and rejected: a timed boost (5 s, renewed) stays
/// at low clocks (~32 t/s); clearing at idle and boosting again on work never reaches full
/// clocks again (~35 to 58 t/s); a PFM vPstate request to lower idle power caps GPCCLK at the
/// 2407 MHz rated boost clock or lower.
///
/// Klog "BoostOn": a = NV status, b = 1 if the control reached GSP-RM.
unsafe fn boost_clocks_once(ctx: &mut WddmAdapterContext) -> bool {
    if ctx.gsp_session.is_null() {
        return true;
    }
    let Some(_g) = GspLockGuard::acquire_timeout(&ctx.gsp_lock, 200) else {
        return false;
    };
    let gsp = unsafe { &mut *ctx.gsp_session };
    if !gsp.ready {
        return false;
    }
    // GA10x and AD10x: GSP-RM lowers the clocks at idle by itself, as with the stock driver, and `boost_under_load`
    // raises them. A boost without an end keeps an idle card in P0 (RTX 3050: 16 W, not 4 W).
    let (sent, status) = if crate::hw_exec::is_ampere() {
        (0u64, 0)
    } else {
        match gsp.request_perf_boost(
            &mut ctx.bar0_map,
            PERF_BOOST_CMD_BOOST_TO_MAX | PERF_BOOST_CUDA,
            PERF_BOOST_DURATION_INFINITE,
        ) {
            Ok(s) => (1u64, s.0),
            Err(e) => (0u64, e.0),
        }
    };
    ctx.boost[1].store(status, Ordering::Release);
    ctx.boost[0].store(1, Ordering::Release);
    klog::record(b"BoostOn", u64::from(status), sent, 0, 0);
    if crate::hw_exec::is_ampere() {
        // Fixed for the board, so once is enough. "ClkMax": graphics, memory and video kHz, 0 = not known.
        let m = gsp.max_clocks(&mut ctx.bar0_map).unwrap_or_default();
        nv_win_core::gpu::clk_pmumon::publish_max(ctx.adapter.card, m);
        klog::record(
            b"ClkMax",
            u64::from(m.gr_khz),
            u64::from(m.mem_khz),
            u64::from(m.video_khz),
            0,
        );
        let (limit_mw, fan_max_rpm) = gsp.power_and_fan_limits(&mut ctx.bar0_map);
        board_info::publish_limits(ctx.adapter.card, limit_mw, fan_max_rpm);
        klog::record(b"PwrMax", u64::from(limit_mw), u64::from(fan_max_rpm), 0, 0);
        // From here on the end of a job wakes the poller.
        let vectors = if ctx.message_interrupt {
            gsp.notification_vectors(&mut ctx.bar0_map)
        } else {
            None
        };
        match vectors {
            Some(bits) => unsafe {
                let bits = if ctx.screens.is_empty() {
                    bits
                } else {
                    bits.with(nv_win_core::gpu::display::evo::VECTOR)
                };
                let context = (&raw const ctx.shared.wake).cast_mut().cast();
                ctx.interrupts
                    .enable(&mut ctx.bar0_map, bits, true, job_done, context);
            },
            None => klog::record(b"IntrNo", u64::from(ctx.message_interrupt), 0, 0, 0),
        }
    }
    true
}

/// Asks GSP-RM for its highest clocks when work goes on after a pause (`clock_boost`). `working`: there is work on the card
/// now, `cuda`: some of it is for CUDA.
///
/// # Safety
/// PASSIVE_LEVEL, from the poller only.
unsafe fn boost_under_load(
    ctx: &mut WddmAdapterContext,
    working: bool,
    cuda: bool,
    load: &mut clock_boost::Load,
) {
    let now = crate::nt::qpc_us();
    if !load.note(now, working, cuda)
        || !clock_boost::due(now, ctx.boosted_us.load(Ordering::Relaxed))
    {
        return;
    }
    // While somebody else has the session, the load is looked at again soon.
    let ptr: *mut WddmAdapterContext = ctx;
    if let Some(_owner) = GspLockGuard::try_acquire(unsafe { &(*ptr).gsp_lock }) {
        unsafe { boost_clocks(ptr) };
    }
}

/// GA10x and AD10x: asks GSP-RM for its highest clocks for a moment, unless it has just been asked.
///
/// # Safety
/// PASSIVE_LEVEL. The caller owns `gsp_lock`.
unsafe fn boost_clocks(ptr: *mut WddmAdapterContext) {
    let ctx = unsafe { &mut *ptr };
    let began = crate::nt::qpc_us();
    if !crate::hw_exec::is_ampere()
        || !clock_boost::due(began, ctx.boosted_us.load(Ordering::Relaxed))
    {
        return;
    }
    let Some(session) = (unsafe { ctx.gsp_session.as_mut() }).filter(|s| s.ready) else {
        return;
    };
    let answer =
        session.request_perf_boost(&mut ctx.bar0_map, clock_boost::FLAGS, clock_boost::SECONDS);
    let done = crate::nt::qpc_us();
    ctx.boosted_us.store(done, Ordering::Relaxed);
    let status = answer.unwrap_or_else(|e| e).0;
    let times = ctx.boosts.fetch_add(1, Ordering::Relaxed) + 1;
    if times.is_power_of_two() || status != 0 {
        // `Boost`: NV status, how long the answer took in us, how often so far.
        klog::record(
            b"Boost",
            u64::from(status),
            done - began,
            u64::from(times),
            0,
        );
    }
}

/// DISPATCH_LEVEL, after the interrupt of a finished job.
unsafe extern "system" fn job_done(_: *mut crate::nt::KDpc, wake: Pvoid, _: Pvoid, _: Pvoid) {
    // SAFETY: that of the card whose interrupt it is. It takes no interrupts any more when it goes.
    unsafe { &*wake.cast::<Wake>() }.wake();
}

/// Timing of the clock sampler and its "Clk" klog line.
#[derive(Default)]
struct ClkLogState {
    /// Last time a sample was taken.
    last_us: u64,
    /// Last time a sample was logged.
    logged_us: u64,
    /// Last time the poller saw work in flight.
    busy_us: u64,
}

/// Samples the real clocks from the PMU (`clk_sample_latest`) every second while the GPU is busy
/// and for 10 s after, every 5 s when idle, and publishes them (`clk_pmumon::publish`) for the
/// clocks reported to NVML / nvidia-smi: when [`read_clocks`] cannot ask GSP-RM, it has these. Every
/// sample is logged while active, one every 30 s when idle.
///
/// Klog "Clk": a = programmed GPC MHz, b = DRAM MHz, c = active GPC MHz,
/// d = P-state mask (`0x1` = P0 ... `0x100` = P8) << 16 | NVD MHz; a domain the firmware does not
/// sample reads `0xffff`. "ClkErr": a = NV status of the sample control.
unsafe fn clk_tick(ctx: &mut WddmAdapterContext, busy: bool, st: &mut ClkLogState) {
    use nv_win_core::gpu::clk_pmumon::{self, ClkSample};
    if ctx.gsp_session.is_null() {
        return;
    }
    let now = crate::nt::qpc_us();
    if busy {
        st.busy_us = now;
    }
    let active = st.busy_us != 0 && now.saturating_sub(st.busy_us) < 10_000_000;
    let period = if active { 1_000_000 } else { 5_000_000 };
    if st.last_us != 0 && now.saturating_sub(st.last_us) < period {
        return;
    }
    let Some(_g) = GspLockGuard::acquire_timeout(&ctx.gsp_lock, 200) else {
        return;
    };
    let gsp = unsafe { &mut *ctx.gsp_session };
    if !gsp.ready {
        return;
    }
    st.last_us = now;
    ctx.clocks_us.store(now, Ordering::Relaxed);
    let sample = match gsp.clk_sample_latest(&mut ctx.bar0_map) {
        Ok(s) => s,
        Err(e) => {
            klog::record(b"ClkErr", u64::from(e.0), 0, 0, 0);
            return;
        }
    };
    clk_pmumon::publish(ctx.adapter.card, &sample);
    if !active && st.logged_us != 0 && now.saturating_sub(st.logged_us) < 30_000_000 {
        return;
    }
    st.logged_us = now;
    let ps = gsp.current_pstate_mask(&mut ctx.bar0_map);
    let mhz = |khz: u32| u64::from(ClkSample::mhz(khz).unwrap_or(0xffff));
    klog::record(
        b"Clk",
        mhz(sample.gpc_khz),
        mhz(sample.dram_khz),
        mhz(sample.active_gpc_khz),
        (u64::from(ps) << 16) | (mhz(sample.nvd_khz) & 0xffff),
    );
}

/// Appends one-line status summaries to the klog (called right before a live read):
/// "TdrSum": a = resets since load, b = channels stuck at the last reset, c = channels rebuilt.
/// "FillSum": a = VIRTUAL_FILL requests, b = MiB requested, c = MiB filled, d = MiB skipped.
/// "BoostSum": a = 1 once the startup clock boost was requested, d = its NV status.
pub fn log_status_summary(ctx: &WddmAdapterContext) {
    klog::record(
        b"TdrSum",
        u64::from(ctx.resets.count.load(Ordering::Acquire)),
        u64::from(ctx.resets.last_hung.load(Ordering::Acquire)),
        u64::from(ctx.resets.last_rebuilt.load(Ordering::Acquire)),
        0,
    );
    if let Some(screens) = unsafe { ctx.screens.get() } {
        screens.log(&ctx.bar0_map);
    }
    let [fills, asked, done, skipped] = ctx.fills.as_ref().map_or([0; 4], |f| f.totals());
    klog::record(b"FillSum", fills, asked >> 20, done >> 20, skipped >> 20);
    klog::record(
        b"BoostSum",
        u64::from(ctx.boost[0].load(Ordering::Acquire)),
        0,
        0,
        u64::from(ctx.boost[1].load(Ordering::Acquire)),
    );
}

/// The board's UUID from GSP-RM. Klog `Uuid`: status, its two halves as bytes in order.
#[inline(never)]
fn board_uuid(
    gsp: &mut crate::gsp_session::GspRuntimeSession,
    bar0: &mut crate::pci::MappedBar0,
) -> Option<[u8; 16]> {
    use nv_win_abi::NvStatus;
    use nv_win_core::rmapi::controls::cmd::NV2080_CTRL_CMD_GPU_GET_GID_INFO;
    let (client, subdevice) = (gsp.static_info.internal_client, gsp.internal_subdevice);
    // Index, flags (2 = binary SHA-1), length, data.
    let mut p = [0u8; 268];
    p[4] = 2;
    let st = gsp
        .forward_rm_control_obj_live(
            bar0,
            client,
            subdevice,
            NV2080_CTRL_CMD_GPU_GET_GID_INFO,
            &mut p,
        )
        .unwrap_or_else(|e| e);
    let uuid: [u8; 16] = p[12..28].try_into().ok()?;
    let half = |at: usize| u64::from_be_bytes(uuid[at..at + 8].try_into().unwrap());
    klog::record(b"Uuid", u64::from(st.0), half(0), half(8), 0);
    (st == NvStatus::OK && uuid != [0; 16]).then_some(uuid)
}

/// Maps the CPU physical address of a WDDM root page table to the GPU-side key used for
/// `HwVaSpace` lookup: `(host_pa, SystemCoherent)` for host memory, or `(fb_offset, Video)` when
/// `host_pa` falls inside BAR1 (VRAM root; BAR1 is in physical mode at base 0).
fn root_key_from_host_pa(ctx: &WddmAdapterContext, host_pa: u64) -> (u64, Aperture) {
    if ctx.bar1_pa != 0 && host_pa >= ctx.bar1_pa && host_pa - ctx.bar1_pa < ctx.bar1_size {
        (host_pa - ctx.bar1_pa, Aperture::Video)
    } else {
        (host_pa, Aperture::SystemCoherent)
    }
}

/// Inverse of [`root_key_from_host_pa`]: CPU physical address of a root given its GPU-side
/// address and aperture.
fn root_host_pa_for(ctx: &WddmAdapterContext, gpu_pa: u64, ap: Aperture) -> u64 {
    if ap == Aperture::Video {
        ctx.bar1_pa.saturating_add(gpu_pa)
    } else {
        gpu_pa
    }
}

/// Place the two lowest GPU page-table levels (leaf `PT_4K` and dual `PD0`) in the CPU-visible
/// VRAM segment instead of host memory (see `fill_page_table_level_desc_ex`). On a USB4/TB eGPU
/// every GMMU TLB miss otherwise reads them across the link. Set to `false` to restore the
/// previous all-host-memory layout. Klog "PtSeg": a = level, b = segment id reported.
const LEAF_PAGE_TABLES_IN_VRAM: bool = true;

/// How long `DxgkDdiSubmitCommandVirtual` busy-waits for its own work to finish before
/// returning. Was 200 us: the DDI then blocked dxgkrnl's submission thread for up to 200 us per
/// packet, so the GPU idled between back-to-back packets (llama.cpp generation measured at a
/// rock-steady ~25 ms/token). Completions are reported by `hw_completion_poller` regardless
/// (see `Nodes::done`), so the spin bought nothing but latency.
const SUBMIT_FAST_SPIN_US: u64 = 0;

/// `DXGK_SUBMITCOMMANDFLAGS::Resubmission`: Windows had taken this packet back.
const RESUBMISSION: u32 = 1 << 7;

unsafe extern "system" fn dxgk_ddi_submit_command_virtual(
    miniport_device_context: Pvoid,
    args: *const DxgkArgSubmitCommandVirtual,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    let stat_t0_us = crate::nt::qpc_us();
    let ch = if arg.h_context.is_null() {
        0
    } else {
        unsafe { (*arg.h_context.cast::<WddmContextWrapper>()).handle }
    };
    let fence_id = arg.submission_fence_id;
    let node_ord = arg.node_ordinal;
    let eng_ord = arg.engine_ordinal;
    let mark = arg.dma_buffer_private_data as u64;
    if arg.flags & RESUBMISSION != 0 {
        if let Some(again) = ctx.nodes.take_again(fence_id, ch, node_ord, eng_ord, mark) {
            // The GPU has it, or had it. Nothing is handed over a second time.
            {
                let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
                let _ = ctx.wddm_state.submit_command(ch, fence_id, true);
            }
            switch::came_again(ctx, again);
            ctx.stats.submitted(stat_t0_us);
            return NtStatus::SUCCESS.raw();
        }
    }
    ctx.nodes.take(fence_id, ch, node_ord, eng_ord, mark);
    // The paging context: its DMA buffer holds the copy-engine methods BuildPagingBuffer wrote for TRANSFER/FILL
    // (page table updates were already done by the CPU there). Run it on the paging channel and wait.
    let ga10x_paging =
        ch != 0 && ch == ctx.paging_ctx.load(Ordering::Relaxed) && crate::hw_exec::is_ampere();
    {
        // First 64 submissions per driver load: `SubV` ctx, node<<32|fence, dma VA, size<<32|priv size.
        static SUBV_LOGGED: AtomicU32 = AtomicU32::new(0);
        if !ga10x_paging && SUBV_LOGGED.fetch_add(1, Ordering::Relaxed) < 64 {
            klog::record(
                b"SubV",
                u64::from(ch),
                u64::from(node_ord) << 32 | u64::from(fence_id),
                arg.dma_buffer_virtual_address,
                u64::from(arg.dma_buffer_size) << 32
                    | u64::from(arg.dma_buffer_umd_private_data_size),
            );
            let pn = arg.dma_buffer_private_data_size as usize;
            if !arg.dma_buffer_private_data.is_null() && pn >= 0x28 {
                let pd = arg.dma_buffer_private_data.cast::<u8>();
                let rd = |o: usize| unsafe { core::ptr::read_unaligned(pd.add(o).cast::<u64>()) };
                // `SubVp`: priv[0x20] (D3D GPFIFO VA), priv[0x08] (off at +0x0c), nonzero u64s from
                // +0x354 << 32 | first nonzero offset, priv[0x18] (D3D GPFIFO count).
                let (mut nz, mut first) = (0u64, 0u64);
                let mut o = 0x354usize;
                while o + 8 <= pn {
                    if rd(o) != 0 {
                        if nz == 0 {
                            first = o as u64;
                        }
                        nz += 1;
                    }
                    o += 8;
                }
                klog::record(
                    b"SubVp",
                    if pn >= 0x28 { rd(0x20) } else { 0 },
                    rd(8),
                    nz << 32 | first,
                    rd(0x18),
                );
            }
        }
    }
    if ga10x_paging
        && arg.dma_buffer_size != 0
        && arg.dma_buffer_virtual_address != 0
        && !ctx.hw_exec.is_null()
    {
        let hw = unsafe { &mut *ctx.hw_exec };
        let _ = unsafe {
            hw.run_paging(
                &mut ctx.bar0_map,
                ch,
                arg.dma_buffer_virtual_address,
                arg.dma_buffer_size,
            )
        };
        // The copy engine may have written page tables.
        ctx.bar0_map.note_changed_pages();
    }
    if ga10x_paging {
        // Done synchronously above: never hand paging work to the async path (its semaphore now holds paging
        // fences), and keep the channel's fence counters level so the poller reports nothing for it. The
        // completion itself is deferred to the poller (dxgkrnl queues the packet only after this DDI returns).
        if !ctx.hw_exec.is_null() {
            unsafe { (*ctx.hw_exec).paging_fence_done(ch, fence_id) };
        }
        ctx.nodes.done(fence_id, node_ord);
        ctx.shared.wake.wake();
        return NtStatus::SUCCESS.raw();
    }

    // Decode pre-encoded 64-bit Blackwell GPFIFO entries from nvcuda64.dll's NVDA private data.
    // CRITICAL: use `dma_buffer_umd_private_data_size` (actual UMD payload copied by dxgkrnl),
    // NOT `dma_buffer_private_data_size` (full reusable 0x400 kernel buffer with stale tail bytes!).
    let mut gp_entries = [0u64; 64];
    let mut gp_lists = JobLists::default();
    let mut gp_count = 0usize;
    let mut job = JobInMemory::NONE;
    let mut in_memory = false;
    // Entries in `gp_entries` that come behind the first list in memory.
    let mut ends = 0usize;
    let umd_priv_sz = if arg.dma_buffer_umd_private_data_size != 0 {
        arg.dma_buffer_umd_private_data_size
            .min(arg.dma_buffer_private_data_size)
    } else {
        arg.dma_buffer_private_data_size
    };
    if !arg.dma_buffer_private_data.is_null() && umd_priv_sz >= 0x10 {
        let pdata = unsafe {
            core::slice::from_raw_parts(
                arg.dma_buffer_private_data.cast::<u8>(),
                umd_priv_sz as usize,
            )
        };
        let magic = u32::from_le_bytes(pdata[0..4].try_into().unwrap());
        if magic == nv_win_abi::wddm::NVL_ESC_SIGNATURE {
            let off = u32::from_le_bytes(pdata[0x0c..0x10].try_into().unwrap()) as usize;
            // An address at 20h: the entries are in memory of the GPU, and what follows 354h is old (621.47 140e3c72a).
            let resident = pdata.get(0x20..0x28).is_some_and(|b| b != [0; 8]);
            if (off == 0x30 || (off == JobLists::NAMED && !resident)) && off + 8 <= pdata.len() {
                gp_lists = JobLists::read(pdata, off, crate::hw_exec::is_ampere(), &mut gp_entries);
                gp_count = gp_lists.total();
                if off != JobLists::NAMED {
                    // This data has no lists. `submit_async` looks at the pushbuffers.
                    gp_lists.counts = [0; JOB_LISTS];
                }
            }
            if gp_count == 0 && (off == 0x180 || off == 0x354) {
                // Nodes 3 and 4 have the graphics group and the compute queues of a program.
                let queue = crate::hw_exec::is_ampere() && (node_ord == 3 || node_ord == 4);
                let table = off == JobLists::NAMED;
                ends = job.read(pdata, table, queue, &mut gp_entries);
                in_memory = ends != 0 || !job.is_empty();
                static LOGGED: AtomicU32 = AtomicU32::new(0);
                if job.left != 0 && LOGGED.fetch_add(1, Ordering::Relaxed) < 8 {
                    // `JobLeft`: context, node << 32 | fence, how much of the job nobody runs, its flags.
                    klog::record(
                        b"JobLeft",
                        u64::from(ch),
                        (u64::from(node_ord) << 32) | u64::from(fence_id),
                        u64::from(job.left),
                        pdata.get(0x28).map_or(0, |&flags| u64::from(flags)),
                    );
                }
            } else if gp_count == 0 {
                // Unknown/D3D11/DWM NVDA layout: log and complete cleanly without slamming
                // non-GPFIFO metadata into the GB202 host engine.
                klog::record(
                    b"SubOth",
                    u64::from(ch),
                    (u64::from(node_ord) << 32) | u64::from(fence_id),
                    off as u64,
                    u64::from(umd_priv_sz),
                );
            }
        }
    }
    if gp_lists.lost {
        klog::record(
            b"SubGp",
            u64::from(ch),
            (u64::from(node_ord) << 32) | u64::from(fence_id),
            gp_count as u64,
            u64::from_le_bytes(gp_lists.counts),
        );
    }
    // The DMA buffer of a present (`present.rs`) is the work itself. It goes behind the jobs of its context in the queue.
    let presents = gp_count == 0
        && !in_memory
        && arg.dma_buffer_size != 0
        && !arg.dma_buffer_private_data.is_null()
        && umd_priv_sz as usize >= size_of_val(&present::MARK)
        && unsafe {
            arg.dma_buffer_private_data
                .cast::<[u32; 4]>()
                .read_unaligned()
        } == present::MARK;
    if presents {
        match nv_win_core::channels::GpEntry::encode(
            nv_win_core::channels::HostFormat::Turing,
            arg.dma_buffer_virtual_address,
            arg.dma_buffer_size,
            false,
        ) {
            Ok(entry) => {
                gp_entries[0] = entry.0;
                gp_lists.counts[0] = 1;
                gp_count = 1;
            }
            Err(_) => klog::record(
                b"PresVa",
                u64::from(ch),
                u64::from(fence_id),
                arg.dma_buffer_virtual_address,
                u64::from(arg.dma_buffer_size),
            ),
        }
    }
    // The context has no channel yet, or jobs that waited for it: this one goes to the poller, behind them.
    let waits = (gp_count > 0 || in_memory) && {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        ctx.roots.has_to_wait(ch)
    };
    let channel = if ctx.hw_exec.is_null() {
        None
    } else {
        unsafe { (*ctx.hw_exec).find_channel(ch) }
    };
    let queued = !ctx.hw_exec.is_null()
        && (waits || presents || in_memory || {
            let counts = inline_counts(&gp_lists.counts, gp_count as u32);
            unsafe { opening::has_to_queue(ctx, ch, channel, &counts) }
        });
    if gp_count > 0 && !queued {
        // TLB (and on GB202 L2) flush right before the doorbell, so freshly written PTEs/pushbuffers are visible.
        crate::hw_exec::flush_before_job(&mut ctx.bar0_map);
    }

    let mut completed_now = true;
    if queued {
        let head = ctx.d3d_q_head.load(Ordering::Acquire);
        let tail = ctx.d3d_q_tail.load(Ordering::Acquire);
        if tail.wrapping_sub(head) < 64 {
            let slot = &mut ctx.d3d_q[(tail & 63) as usize];
            slot.ch = ch;
            slot.node_ord = node_ord;
            slot.eng_ord = eng_ord;
            slot.fence_id = fence_id;
            slot.in_memory = in_memory;
            slot.job = job;
            slot.waits = waits;
            slot.turn = ctx.nodes.turn(node_ord);
            let inline = if in_memory { ends } else { gp_count };
            slot.inline_n = inline as u32;
            slot.inline_lists = gp_lists.counts;
            slot.inline_gp[..inline].copy_from_slice(&gp_entries[..inline]);
            ctx.d3d_q_tail
                .store(tail.wrapping_add(1), Ordering::Release);
            completed_now = false;
        } else {
            // Work lost: no room for it.
            klog::record(
                b"D3dQFull",
                u64::from(ch),
                u64::from(node_ord),
                u64::from(fence_id),
                0,
            );
            if gp_count > 0 || in_memory {
                ctx.nodes.lost(fence_id, node_ord);
                completed_now = false;
            }
            if waits {
                let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
                ctx.roots.served(ch);
            }
        }
    } else if !ctx.hw_exec.is_null() {
        let hw = unsafe { &mut *ctx.hw_exec };
        if let Some(ch_idx) = channel {
            let in_flight = hw.channels[ch_idx].has_open_jobs();
            if gp_count > 0 || in_flight {
                if let Some(fifo) = ctx.nodes.fifo.get(node_ord as usize) {
                    fifo.mark_on_gpu(fence_id, crate::nt::qpc_us());
                }
                completed_now = unsafe {
                    hw.submit_async(
                        &mut ctx.bar0_map,
                        ch_idx,
                        &gp_entries[..gp_count],
                        &gp_lists.counts,
                        fence_id,
                        eng_ord,
                        SUBMIT_FAST_SPIN_US,
                    )
                };
                if completed_now {
                    // The channel is idle, so its earlier packets are done too.
                    if let Some(fifo) = ctx.nodes.fifo.get(node_ord as usize) {
                        fifo.mark_context_done_to(ch, fence_id, crate::nt::qpc_us());
                    }
                }
            }
        } else {
            klog::record(
                b"HwNoCh",
                u64::from(ch),
                u64::from(node_ord),
                u64::from(fence_id),
                gp_count as u64,
            );
            if gp_count > 0 {
                ctx.nodes.lost(fence_id, node_ord);
                completed_now = false;
            }
        }
    }

    {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.submit_command(ch, fence_id, true);
    }
    // Fast path: hardware already finished within 200 us -> deferred report (poller, ~100 us);
    // otherwise the background completion poller notifies DIRQL as soon as sem_dma advances.
    if completed_now {
        // Reported by `hw_completion_poller` once this DDI has returned.
        ctx.nodes.done(fence_id, node_ord);
    }
    ctx.stats.submitted(stat_t0_us);
    ctx.shared.wake.wake();
    NtStatus::SUCCESS.raw()
}

#[inline(never)]
unsafe fn notify_dma_preempted_sync(
    ctx: &WddmAdapterContext,
    preemption_fence_id: u32,
    node_ordinal: u32,
    engine_ordinal: u32,
    last_completed_fence_id: u32,
) {
    let Some(sync_exec) = ctx.dxgk_interface.dxgk_cb_synchronize_execution else {
        return;
    };
    let mut payload = SyncNotifyCtx {
        dxgk_interface: &ctx.dxgk_interface,
        nodes: &ctx.nodes,
        stats: &ctx.stats,
        data: DxgkArgCbNotifyInterruptData {
            interrupt_type: 2, // DXGK_INTERRUPT_DMA_PREEMPTED
            _pad0: 0,
            // WDK DmaPreempted layout: +0x08 PreemptionFenceId, +0x0C LastCompletedFenceId,
            // +0x10 NodeOrdinal, +0x14 EngineOrdinal.
            submission_fence_id: preemption_fence_id,
            node_ordinal: last_completed_fence_id,
            engine_ordinal: node_ordinal,
            _pad1: engine_ordinal,
            payload_tail: [0; 7],
        },
    };
    let mut ret: u8 = 0;
    unsafe {
        let _ = sync_exec(
            ctx.dxgk_interface.device_handle,
            sync_notify_dma_completed,
            (&mut payload as *mut SyncNotifyCtx).cast(),
            0,
            &mut ret,
        );
    }
}
unsafe extern "system" fn dxgk_ddi_preempt_command(
    miniport_device_context: Pvoid,
    args: *const DxgkArgPreemptCommand,
) -> NtStatusRaw {
    if miniport_device_context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let arg = unsafe { &*args };
    let fence = arg.preemption_fence_id;
    let node_ord = arg.node_ordinal;
    let eng_ord = arg.engine_ordinal;
    // Two programs with long kernels on one node take turns many times a second: only the first requests are logged. `StatP`
    // counts all of them, and `PreWait` names each one that waited for long.
    static LOGGED: AtomicU32 = AtomicU32::new(0);
    let log = LOGGED.load(Ordering::Relaxed) < 64;
    if log {
        LOGGED.fetch_add(1, Ordering::Relaxed);
        klog::record(
            b"Preempt",
            u64::from(fence),
            u64::from(node_ord),
            u64::from(eng_ord),
            u64::from(arg.flags),
        );
    }
    let st = {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        ctx.wddm_state.preempt_command(fence)
    };
    // Reporting DMA_PREEMPTED while work is still running makes dxgkrnl drop and resubmit those packets
    // under new fence IDs; the old fence then completes later and BUGCHECK 0x119 Arg1=1 follows
    // (reported fence Arg2 below dxgkrnl's queue head Arg3: seen as 0x2/0x3 and 0x33/0x36).
    // So when work is in flight, `hw_completion_poller` reports the preemption only once every
    // submitted fence on the node has been reported complete, or its programs are off the card (`switch`).
    let node = node_ord as usize;
    let poller_live = !ctx.hw_exec.is_null() && !ctx.poller_thread.is_null();
    if node < NODES && poller_live && ctx.nodes.busy(node) {
        ctx.nodes.preemptions[node].begin(fence, eng_ord, crate::nt::qpc_us());
        ctx.shared.wake.wake();
        if log {
            klog::record(b"PreDefer", u64::from(fence), u64::from(node_ord), 0, 0);
        }
    } else {
        let last_done = if node < NODES {
            ctx.nodes.notified[node].load(Ordering::Acquire)
        } else {
            0
        };
        unsafe { notify_dma_preempted_sync(ctx, fence, node_ord, eng_ord, last_done) };
    }
    NtStatus::from_nv_status(st).raw()
}

unsafe extern "system" fn dxgk_ddi_control_interrupt(
    miniport_device_context: Pvoid,
    interrupt_type: u32,
    enable: u8,
) -> NtStatusRaw {
    klog::record(
        b"CtrlInt",
        u64::from(interrupt_type),
        u64::from(enable),
        0,
        0,
    );
    if miniport_device_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    NtStatus::from_nv_status(
        ctx.wddm_state
            .control_interrupt(interrupt_type, enable != 0),
    )
    .raw()
}

/// Escapes logged so far (`Esc` klog lines; first 512 per boot, then failures only).
static ESC_LOGGED: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" fn dxgk_ddi_escape(
    miniport_device_context: Pvoid,
    escape: *const DxgkArgEscape,
) -> NtStatusRaw {
    let st = unsafe { escape_with_peers(miniport_device_context, escape) };
    if !escape.is_null() {
        let esc = unsafe { &*escape };
        let n = esc.private_driver_data_size as usize;
        let mut w = [0u32; 4]; // escape id (+0x10), RM status (+0x2c), RM cmd (+0x38), word +0x34
        if !esc.private_driver_data.is_null() {
            let b = esc.private_driver_data.cast::<u8>();
            for (i, off) in [0x10usize, 0x2c, 0x38, 0x34].iter().enumerate() {
                if n >= *off + 4 {
                    w[i] = unsafe { core::ptr::read_unaligned(b.add(*off).cast::<u32>()) };
                }
            }
        }
        let failed = st != NtStatus::SUCCESS.raw();
        // +0x2c = 1: NVL_ESC_STATUS_SUCCESS
        let fail = (failed || (n >= 0x30 && w[1] != 1)) && !stock_answers::is_usual(w[0], failed);
        if ESC_LOGGED.fetch_add(1, Ordering::Relaxed) < 512 || fail {
            klog::record(
                if fail { b"EscF" } else { b"Esc" },
                u64::from(st as u32) << 32 | n as u64,
                u64::from(w[0]) << 32 | u64::from(w[1]),
                u64::from(w[2]) << 32 | u64::from(w[3]),
                0,
            );
            if fail {
                unsafe { klog::flush_to_file() };
            }
        }
    }
    st
}

/// The adapter and the packet of an escape, when it has both.
unsafe fn escape_packet<'a>(
    miniport_device_context: Pvoid,
    escape: *const DxgkArgEscape,
) -> Option<(&'a mut WddmAdapterContext, &'a mut [u8])> {
    let esc = unsafe { escape.as_ref() }?;
    let ctx = unsafe {
        miniport_device_context
            .cast::<WddmAdapterContext>()
            .as_mut()
    }?;
    if esc.private_driver_data.is_null() || esc.private_driver_data_size == 0 {
        return None;
    }
    let packet = unsafe {
        core::slice::from_raw_parts_mut(
            esc.private_driver_data.cast::<u8>(),
            esc.private_driver_data_size as usize,
        )
    };
    Some((ctx, packet))
}

/// `D3DDDI_ESCAPEFLAGS::VirtualMachineData`: the packet comes from a program in a virtual machine, like that of WSL 2.
const ESCAPE_FROM_VM: u32 = 0x20;

/// Who sends an escape. Windows' own threads run the packets of a virtual machine: its RM clients belong to the process on
/// this side that stands for the program, and go with it (`DxgkDdiDestroyProcess`).
fn escape_caller(esc: &DxgkArgEscape) -> Caller {
    let process = if esc.flags & ESCAPE_FROM_VM != 0 {
        esc.h_kmd_process_handle as u64
    } else {
        crate::process_exit::current_process()
    };
    Caller {
        process,
        device: esc.h_device as u64,
    }
}

/// Logs that a program got no RM client, and who has the most of them.
fn log_full_table(ctx: &mut WddmAdapterContext, packet: &[u8]) {
    let word = |at: usize| {
        packet
            .get(at..at + 4)
            .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let root = matches!(word(0x3c), 0 | 1 | 0x41);
    // The status is in one of two places: see `RmServer::handle_alloc_inline`.
    let full = [0x44, 0x4c].map(|at| word(at) == NvStatus::INSUFFICIENT_RESOURCES.0);
    if word(0x10) == 0x0500_002a && root && full != [false; 2] {
        let (used, process, most) = {
            let _gsp = GspLockGuard::acquire(&ctx.gsp_lock);
            ctx.rm_server.client_census()
        };
        klog::record(b"RmFull", used as u64, process, most as u64, 0);
    }
}

/// [`run_escape`] with the answers of the other images of this driver.
unsafe fn escape_with_peers(
    miniport_device_context: Pvoid,
    escape: *const DxgkArgEscape,
) -> NtStatusRaw {
    if let Some((_, packet)) = unsafe { escape_packet(miniport_device_context, escape) }
        && unsafe { (*escape).flags } & ESCAPE_FROM_VM != 0
        && let Some(status) = nv_win_core::gpu::gsp_pointer_controls::packet_with_address(packet)
    {
        // The addresses of a virtual machine mean nothing on this side.
        packet[status..status + 4].copy_from_slice(&NvStatus::INVALID_POINTER.0.to_le_bytes());
        packet[0x2c..0x30].copy_from_slice(&NVL_ESC_STATUS_SUCCESS.to_le_bytes());
        return NtStatus::SUCCESS.raw();
    }
    let theirs = unsafe { escape_packet(miniport_device_context, escape) }.and_then(
        |(ctx, packet)| unsafe {
            let esc = &*escape;
            if packet.get(0x12..0x14) == Some(&[0, 5])
                && let Some(device) = esc.h_device.cast::<WddmDeviceWrapper>().as_ref()
            {
                device.asked_rm.store(1, Ordering::Release);
            }
            crate::peers::before(ctx, packet, escape_caller(esc))
        },
    );
    let status = theirs.unwrap_or_else(|| unsafe { run_escape(miniport_device_context, escape) });
    if status == NtStatus::SUCCESS.raw()
        && let Some((ctx, packet)) = unsafe { escape_packet(miniport_device_context, escape) }
    {
        if theirs.is_none() {
            unsafe { crate::peers::after(ctx, packet) };
        }
        log_full_table(ctx, packet);
        stock_answers::finish(packet);
    }
    status
}

/// What the program learns after the copies from and to its memory.
fn pointer_status(copied: bool) -> NvStatus {
    if copied {
        NvStatus::OK
    } else {
        NvStatus::INVALID_POINTER
    }
}

/// The question of `nvidia-smi` who uses the card, as an inline RM control. False: something else is asked.
unsafe fn answer_who_uses_the_card(ctx: &WddmAdapterContext, packet: &mut [u8]) -> bool {
    use nv_win_core::rmapi::programs;
    const PARAMS: usize = 0x44;
    let word = |at: usize| u32::from_le_bytes(packet[at..at + 4].try_into().unwrap());
    if packet.len() < PARAMS + programs::BYTES
        || [word(0x10), word(0x38), word(0x3c)]
            != [0x0500_002b, programs::CMD, programs::BYTES as u32]
    {
        return false;
    }
    let Some(hw) = (unsafe { ctx.hw_exec.as_ref() }) else {
        return false;
    };
    let owners = hw.slots().iter().filter(|c| c.in_use).map(|c| c.process);
    let status = programs::answer(&mut packet[PARAMS..PARAMS + programs::BYTES], owners);
    packet[0x40..0x44].copy_from_slice(&status.0.to_le_bytes());
    packet[0x2c..0x30].copy_from_slice(&NVL_ESC_STATUS_SUCCESS.to_le_bytes());
    true
}

/// The controls of [`stock_answers::caps_table`], whose packet has the size of the table and an address for it. False: something
/// else is asked.
unsafe fn answer_caps_table(packet: &mut [u8]) -> bool {
    let word = |at: usize| u32::from_le_bytes(packet[at..at + 4].try_into().unwrap());
    if packet.len() != 0x54 || word(0x10) != 0x0500_002b {
        return false;
    }
    let Some(table) = stock_answers::caps_table(word(0x38)) else {
        return false;
    };
    let to = u64::from(word(0x50)) << 32 | u64::from(word(0x4c));
    let status = if word(0x44) as usize == table.len() {
        pointer_status(unsafe { copy_to_user(to, table) })
    } else {
        NvStatus::INVALID_ARGUMENT
    };
    packet[0x40..0x44].copy_from_slice(&status.0.to_le_bytes());
    packet[0x2c..0x30].copy_from_slice(&NVL_ESC_STATUS_SUCCESS.to_le_bytes());
    true
}

/// How busy the card is, asked from GSP-RM.
unsafe fn read_load(ctx: &mut WddmAdapterContext) -> Option<load::Load> {
    let _owner = GspLockGuard::acquire(&ctx.gsp_lock);
    let session = unsafe { ctx.gsp_session.as_mut() }.filter(|session| session.ready)?;
    session.read_load(&mut ctx.bar0_map)
}

/// The controls of [`lists`], which bring the address of a list. False: something else is asked.
unsafe fn answer_list(ctx: &mut WddmAdapterContext, packet: &mut [u8]) -> bool {
    const PARAMS: usize = 0x44;
    let word = |at: usize| u32::from_le_bytes(packet[at..at + 4].try_into().unwrap());
    if packet.len() <= PARAMS || word(0x10) != 0x0500_002b {
        return false;
    }
    let cmd = word(0x38);
    let card = lists::Card {
        rated: nv_win_core::rmapi::board::board(ctx.adapter.identity).rated(),
        bios: board_info::published_vbios(ctx.adapter.card),
        load: (cmd == lists::LOADS)
            .then(|| unsafe { read_load(ctx) })
            .flatten(),
    };
    let Some(list) = lists::find(cmd, &packet[PARAMS..], &card) else {
        return false;
    };
    let mut entries = [0u8; lists::MOST];
    let entries = &mut entries[..list.bytes];
    let mut status = pointer_status(unsafe { copy_from_user(list.address, entries) });
    if status == NvStatus::OK {
        status = lists::answer(cmd, &mut packet[PARAMS..], entries, &card);
    }
    if status == NvStatus::OK {
        status = pointer_status(unsafe { copy_to_user(list.address, entries) });
    }
    packet[0x40..0x44].copy_from_slice(&status.0.to_le_bytes());
    packet[0x2c..0x30].copy_from_slice(&NVL_ESC_STATUS_SUCCESS.to_le_bytes());
    true
}

/// Answers an escape for our own adapter.
pub(crate) unsafe fn run_escape(
    miniport_device_context: Pvoid,
    escape: *const DxgkArgEscape,
) -> NtStatusRaw {
    let status = unsafe { run_packet(miniport_device_context, escape) };
    if status == NtStatus::SUCCESS.raw()
        && let Some((ctx, packet)) = unsafe { escape_packet(miniport_device_context, escape) }
    {
        gpu_time::fill_pairs(&ctx.bar0_map, packet);
        stock_answers::memory_info(packet, || stock_answers::Memory {
            board: ctx.rm_server.vram_total(),
            usable: unsafe { memory_for_windows(ctx) },
            used: ctx.resident.load(Ordering::Relaxed),
            system: ctx.rm_server.system_memory(),
        });
    }
    status
}

unsafe fn run_packet(miniport_device_context: Pvoid, escape: *const DxgkArgEscape) -> NtStatusRaw {
    if miniport_device_context.is_null() || escape.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let esc = unsafe { &*escape };
    if esc.private_driver_data.is_null() || esc.private_driver_data_size == 0 {
        return NtStatus::INVALID_PARAMETER.raw();
    }

    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let buf = unsafe {
        core::slice::from_raw_parts_mut(
            esc.private_driver_data.cast::<u8>(),
            esc.private_driver_data_size as usize,
        )
    };
    if unsafe {
        answer_who_uses_the_card(ctx, buf)
            || answer_caps_table(buf)
            || answer_list(ctx, buf)
            || pstates::answer(ctx, buf)
            || cuda_limit::answer(ctx, esc, buf)
    } {
        return NtStatus::SUCCESS.raw();
    }
    // Handle pointer-bearing `NV2080_CTRL_CMD_GR_GET_INFO` (`0x2080_1201`) at PASSIVE_LEVEL
    // before raising to DISPATCH_LEVEL (for both RM_CONTROL 0x0500_0024 and RM_CONTROL_INLINE 0x0500_002b).
    if buf.len() >= 0x50 {
        let eid = u32::from_le_bytes(buf[0x10..0x14].try_into().unwrap());
        let (gr_cnt, gr_uptr, status_off) = if eid == 0x0500_002b && buf.len() >= 0x54 {
            let cmd = u32::from_le_bytes(buf[0x38..0x3c].try_into().unwrap());
            let psize = u32::from_le_bytes(buf[0x3c..0x40].try_into().unwrap()) as usize;
            if cmd == 0x2080_1201 && psize >= 16 {
                let cnt = u32::from_le_bytes(buf[0x44..0x48].try_into().unwrap()) as usize;
                let uptr = u64::from_le_bytes(buf[0x4c..0x54].try_into().unwrap());
                (cnt, uptr, 0x40usize)
            } else {
                (0, 0, 0)
            }
        } else if eid == 0x0500_0024 && buf.len() >= 0x50 {
            let cmd = u32::from_le_bytes(buf[0x38..0x3c].try_into().unwrap());
            let params_uptr = u64::from_le_bytes(buf[0x40..0x48].try_into().unwrap());
            let psize = u32::from_le_bytes(buf[0x48..0x4c].try_into().unwrap()) as usize;
            if cmd == 0x2080_1201
                && psize >= 16
                && params_uptr >= 0x10000
                && params_uptr < 0x0000_7fff_ffff_0000
            {
                let mut hdr16 = [0u8; 16];
                unsafe { copy_from_user(params_uptr, &mut hdr16) };
                let cnt = u32::from_le_bytes(hdr16[0..4].try_into().unwrap()) as usize;
                let uptr = u64::from_le_bytes(hdr16[8..16].try_into().unwrap());
                (cnt, uptr, 0x4cusize)
            } else {
                (0, 0, 0)
            }
        } else {
            (0, 0, 0)
        };
        if gr_cnt > 0 && gr_cnt <= 64 && gr_uptr >= 0x10000 && gr_uptr < 0x0000_7fff_ffff_0000 {
            let bytes = gr_cnt * 8;
            let ep = unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, bytes, NVWIN_POOL_TAG) };
            if !ep.is_null() {
                let eslice = unsafe { core::slice::from_raw_parts_mut(ep.cast::<u8>(), bytes) };
                let answered = unsafe { copy_from_user(gr_uptr, eslice) } && {
                    nv_win_core::rmapi::fill_gr_info_entries(ctx.adapter.identity, eslice);
                    unsafe { copy_to_user(gr_uptr, eslice) }
                };
                unsafe { ExFreePoolWithTag(ep, NVWIN_POOL_TAG) };
                let status = pointer_status(answered);
                buf[status_off..status_off + 4].copy_from_slice(&status.0.to_le_bytes());
                buf[0x2c..0x30].copy_from_slice(&NVL_ESC_STATUS_SUCCESS.to_le_bytes());
                return NtStatus::SUCCESS.raw();
            }
        }
    }
    // Handle pointer-bearing `NV2080_CTRL_CMD_BUS_GET_INFO` (`0x2080_1802`) and
    // `NV2080_CTRL_CMD_CLK_GET_INFO` (`0x2080_1002`) at PASSIVE_LEVEL for D3DKMTEscape callers
    // (such as `nvml.dll` / `nvidia-smi` / `nvcuda64.dll`).
    if buf.len() >= 0x50 {
        let eid = u32::from_le_bytes(buf[0x10..0x14].try_into().unwrap());
        let (esc_cmd, hdr16, status_off) = if eid == 0x0500_002b && buf.len() >= 0x54 {
            let cmd = u32::from_le_bytes(buf[0x38..0x3c].try_into().unwrap());
            let psize = u32::from_le_bytes(buf[0x3c..0x40].try_into().unwrap()) as usize;
            if (cmd == 0x2080_1802 || cmd == 0x2080_1002) && psize >= 16 {
                let mut h = [0u8; 16];
                h.copy_from_slice(&buf[0x44..0x54]);
                (cmd, h, 0x40usize)
            } else {
                (0, [0u8; 16], 0)
            }
        } else if eid == 0x0500_0024 && buf.len() >= 0x50 {
            let cmd = u32::from_le_bytes(buf[0x38..0x3c].try_into().unwrap());
            let params_uptr = u64::from_le_bytes(buf[0x40..0x48].try_into().unwrap());
            let psize = u32::from_le_bytes(buf[0x48..0x4c].try_into().unwrap()) as usize;
            if (cmd == 0x2080_1802 || cmd == 0x2080_1002)
                && psize >= 16
                && params_uptr >= 0x10000
                && params_uptr < 0x0000_7fff_ffff_0000
            {
                let mut h = [0u8; 16];
                unsafe { copy_from_user(params_uptr, &mut h) };
                (cmd, h, 0x4cusize)
            } else {
                (0, [0u8; 16], 0)
            }
        } else {
            (0, [0u8; 16], 0)
        };
        if esc_cmd == 0x2080_1802 {
            let cnt = u32::from_le_bytes(hdr16[0..4].try_into().unwrap()) as usize;
            let uptr = u64::from_le_bytes(hdr16[8..16].try_into().unwrap());
            if cnt > 0 && cnt <= 52 && uptr >= 0x10000 && uptr < 0x0000_7fff_ffff_0000 {
                const BUS_V2_SIZE: usize = 4 + 52 * 8;
                let vp =
                    unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, BUS_V2_SIZE, NVWIN_POOL_TAG) };
                if !vp.is_null() {
                    let vslice =
                        unsafe { core::slice::from_raw_parts_mut(vp.cast::<u8>(), BUS_V2_SIZE) };
                    vslice.fill(0);
                    vslice[0..4].copy_from_slice(&(cnt as u32).to_le_bytes());
                    let readable = unsafe { copy_from_user(uptr, &mut vslice[4..4 + cnt * 8]) };
                    let mut rm_st = {
                        // PASSIVE_LEVEL only: never wait for `gsp_lock` while holding `state_lock`.
                        let _gsp_guard = GspLockGuard::acquire(&ctx.gsp_lock);
                        let gsp_ok = if !ctx.gsp_session.is_null() {
                            let gsp = unsafe { &mut *ctx.gsp_session };
                            if gsp.ready {
                                gsp.forward_rm_control_live(&mut ctx.bar0_map, 0x2080_1823, vslice)
                                    .ok()
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        gsp_ok.unwrap_or_else(|| {
                            ctx.rm_server.dispatch_control_params(
                                ctx.adapter.identity,
                                0,
                                0,
                                0x2080_1823,
                                vslice,
                            )
                        })
                    };
                    nv_win_core::rmapi::controls::finish_bus_info(
                        ctx.adapter.identity,
                        vslice,
                        ctx.rm_server.gpu_id(),
                        ctx.rm_server.complete_link(crate::pci::link(&ctx.bar0_map)),
                    );
                    if !readable || !unsafe { copy_to_user(uptr, &vslice[4..4 + cnt * 8]) } {
                        rm_st = NvStatus::INVALID_POINTER;
                    }
                    unsafe { ExFreePoolWithTag(vp, NVWIN_POOL_TAG) };
                    buf[status_off..status_off + 4].copy_from_slice(&rm_st.0.to_le_bytes());
                    buf[0x2c..0x30].copy_from_slice(&NVL_ESC_STATUS_SUCCESS.to_le_bytes());
                    return NtStatus::SUCCESS.raw();
                }
            }
        } else if esc_cmd == 0x2080_1002 {
            let cnt = u32::from_le_bytes(hdr16[4..8].try_into().unwrap()) as usize;
            let uptr = u64::from_le_bytes(hdr16[8..16].try_into().unwrap());
            if cnt > 0 && cnt <= 32 && uptr >= 0x10000 && uptr < 0x0000_7fff_ffff_0000 {
                let mut entry = [0u8; 28];
                let mut status = NvStatus::OK;
                for i in 0..cnt {
                    let ea = uptr.wrapping_add((i * 28) as u64);
                    if !unsafe { copy_from_user(ea, &mut entry) } {
                        status = NvStatus::INVALID_POINTER;
                        break;
                    }
                    let dom = u32::from_le_bytes(entry[4..8].try_into().unwrap());
                    let freq_khz: u32 = match dom {
                        0x0000_0020 | 0x0000_0040 => 14_000_000,
                        0x0000_0001 | 0x0000_0080 | 0x0001_0000 => 2_407_000,
                        _ => 1_500_000,
                    };
                    entry[8..12].copy_from_slice(&freq_khz.to_le_bytes());
                    entry[12..16].copy_from_slice(&freq_khz.to_le_bytes());
                    unsafe { copy_to_user(ea, &entry) };
                }
                buf[status_off..status_off + 4].copy_from_slice(&status.0.to_le_bytes());
                buf[0x2c..0x30].copy_from_slice(&NVL_ESC_STATUS_SUCCESS.to_le_bytes());
                return NtStatus::SUCCESS.raw();
            }
        }
    }
    // Generic PASSIVE_LEVEL user-pointer marshaling for out-of-line `NVL_ESC_RM_CONTROL`
    // (`0x0500_0024`, used by `nvEncodeAPI64.dll`, `nvcuvid.dll`, and legacy RM clients):
    // bounce `params` into an inline `0x0500_002b` buffer so live GSP-RM + local RM controls work.
    if buf.len() >= 0x50 {
        let eid = u32::from_le_bytes(buf[0x10..0x14].try_into().unwrap());
        if eid == 0x0500_0024 {
            let h_client = u32::from_le_bytes(buf[0x30..0x34].try_into().unwrap());
            let h_object = u32::from_le_bytes(buf[0x34..0x38].try_into().unwrap());
            let cmd = u32::from_le_bytes(buf[0x38..0x3c].try_into().unwrap());
            let params_uptr = u64::from_le_bytes(buf[0x40..0x48].try_into().unwrap());
            let psize = u32::from_le_bytes(buf[0x48..0x4c].try_into().unwrap()) as usize;
            let uptr_ok =
                psize == 0 || (params_uptr >= 0x10000 && params_uptr < 0x0000_7fff_ffff_0000);
            if psize <= 65536 && uptr_ok {
                let total = 0x44 + psize;
                let bp = unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, total, NVWIN_POOL_TAG) };
                if !bp.is_null() {
                    let bslice = unsafe { core::slice::from_raw_parts_mut(bp.cast::<u8>(), total) };
                    bslice[0..0x30].copy_from_slice(&buf[0..0x30]);
                    bslice[0x08..0x0c].copy_from_slice(&(total as u32).to_le_bytes());
                    bslice[0x10..0x14].copy_from_slice(&0x0500_002bu32.to_le_bytes());
                    bslice[0x30..0x34].copy_from_slice(&h_client.to_le_bytes());
                    bslice[0x34..0x38].copy_from_slice(&h_object.to_le_bytes());
                    bslice[0x38..0x3c].copy_from_slice(&cmd.to_le_bytes());
                    bslice[0x3c..0x40].copy_from_slice(&(psize as u32).to_le_bytes());
                    bslice[0x40..0x44].copy_from_slice(&0u32.to_le_bytes());
                    if !unsafe { copy_from_user(params_uptr, &mut bslice[0x44..total]) } {
                        unsafe { ExFreePoolWithTag(bp, NVWIN_POOL_TAG) };
                        buf[0x4c..0x50].copy_from_slice(&pointer_status(false).0.to_le_bytes());
                        buf[0x2c..0x30].copy_from_slice(&NVL_ESC_STATUS_SUCCESS.to_le_bytes());
                        return NtStatus::SUCCESS.raw();
                    }
                    let res = {
                        // PASSIVE_LEVEL only: never wait for `gsp_lock` while holding `state_lock`.
                        let _gsp_guard = GspLockGuard::acquire(&ctx.gsp_lock);
                        ctx.rm_server.note_use(h_client);
                        if !ctx.gsp_session.is_null() {
                            let gsp = unsafe { &mut *ctx.gsp_session };
                            unsafe {
                                gsp.dispatch_escape(
                                    &mut ctx.bar0_map,
                                    &mut ctx.rm_server,
                                    ctx.adapter.identity,
                                    bslice,
                                )
                            }
                        } else {
                            dispatch_escape(&mut ctx.rm_server, ctx.adapter.identity, bslice)
                        }
                    };
                    let mut rm_st = u32::from_le_bytes(bslice[0x40..0x44].try_into().unwrap());
                    if !unsafe { copy_to_user(params_uptr, &bslice[0x44..total]) } {
                        rm_st = pointer_status(false).0;
                    }
                    let esc_st = u32::from_le_bytes(bslice[0x2c..0x30].try_into().unwrap());
                    buf[0x4c..0x50].copy_from_slice(&rm_st.to_le_bytes());
                    buf[0x2c..0x30].copy_from_slice(&esc_st.to_le_bytes());
                    unsafe { ExFreePoolWithTag(bp, NVWIN_POOL_TAG) };
                    return match res {
                        Ok(_) => NtStatus::SUCCESS.raw(),
                        Err(nv_err) => NtStatus::from_nv_status(nv_err).raw(),
                    };
                }
            }
        }
    }
    // No `state_lock` here: escapes run at PASSIVE_LEVEL and GSP RPCs must not be issued at
    // DISPATCH_LEVEL. `gsp_lock` alone serializes `gsp_session` and `rm_server`.
    let (esc_id, esc_sub) = if buf.len() >= 0x30 {
        // NvlEscapeHeader: +0x00 sig, +0x04 ver, +0x08 size, +0x0c client_sig, +0x10 escape_id
        let eid = u32::from_le_bytes(buf[0x10..0x14].try_into().unwrap());
        let sub = match eid {
            0x0500_002b | 0x0500_0024 if buf.len() >= 0x3c => {
                u32::from_le_bytes(buf[0x38..0x3c].try_into().unwrap())
            }
            0x0500_0003 | 0x0500_0021 | 0x0500_002a if buf.len() >= 0x40 => {
                u32::from_le_bytes(buf[0x3c..0x40].try_into().unwrap())
            }
            _ => u32::from_le_bytes(buf[0x00..0x04].try_into().unwrap()),
        };
        (eid, sub)
    } else {
        (0, 0)
    };
    let caller = escape_caller(esc);
    let res = {
        let Some(_gsp_guard) = GspLockGuard::acquire_timeout(&ctx.gsp_lock, 5_000_000) else {
            klog::record(b"GspLkBsy", u64::from(esc_id), u64::from(esc_sub), 0, 0);
            return STATUS_DEVICE_BUSY;
        };
        ctx.rm_server
            .set_resident_bytes(ctx.resident.load(Ordering::Relaxed));
        // The requests for the resource manager name their client first.
        if esc_id >> 16 == 0x0500 && buf.len() >= 0x34 {
            let client = u32::from_le_bytes(buf[0x30..0x34].try_into().unwrap());
            ctx.rm_server.note_use(client);
        }
        if !ctx.gsp_session.is_null() {
            let gsp = unsafe { &mut *ctx.gsp_session };
            let bar0 = &mut ctx.bar0_map;
            ctx.rm_server.with_caller(caller, |server| unsafe {
                gsp.dispatch_escape(bar0, server, ctx.adapter.identity, buf)
            })
        } else {
            ctx.rm_server.with_caller(caller, |server| {
                dispatch_escape(server, ctx.adapter.identity, buf)
            })
        }
    };
    if let Err(nv_err) = res {
        klog::record(
            b"DgkEsErr",
            u64::from(esc_id),
            buf.len() as u64,
            u64::from(esc_sub),
            u64::from(nv_err.0),
        );
    }
    match res {
        Ok(_) => NtStatus::SUCCESS.raw(),
        Err(nv_err) => NtStatus::from_nv_status(nv_err).raw(),
    }
}

unsafe extern "system" fn dxgk_ddi_interrupt_routine(
    miniport_device_context: Pvoid,
    _message_number: u32,
) -> u8 {
    // A finished job wakes the poller, and only the poller reports: all DMA_COMPLETED notifications are
    // serialized at DIRQL through `notify_dma_completed_sync` (`DxgkCbSynchronizeExecution`) with monotonic
    // `Nodes::notified` tracking. Do not pop `wddm_state`'s synthetic queue here -- doing so at
    // DIRQL races with `state_lock` (DISPATCH_LEVEL) and can report a fence already notified via
    // `notify_dma_completed_sync`, triggering BUGCHECK 0x119 (Arg1=1, Arg2==Arg3).
    let ctx = miniport_device_context.cast::<WddmAdapterContext>();
    if ctx.is_null() {
        return 0;
    }
    // Only these two fields: other code may hold references to the rest of the adapter.
    let (interrupts, bar0) = unsafe {
        (
            &(*ctx).interrupts,
            &mut *core::ptr::addr_of_mut!((*ctx).bar0_map),
        )
    };
    let display = |bar0: &mut MappedBar0| unsafe { vidpn::interrupt(ctx, bar0) };
    u8::from(unsafe { interrupts.take(bar0, display) })
}

unsafe extern "system" fn dxgk_ddi_dpc_routine(miniport_device_context: Pvoid) {
    if miniport_device_context.is_null() {
        return;
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    {
        let _guard = unsafe { ctx.state_lock.lock_at_dpc() };
        if !ctx.gsp_session.is_null() {
            let gsp = unsafe { &mut *ctx.gsp_session };
            if gsp.ready {
                let _ = gsp.msgq_used(&ctx.bar0_map);
            }
        }
        ctx.wddm_state.record_dpc_completed();
    }
    if let Some(notify_dpc) = ctx.dxgk_interface.dxgk_cb_notify_dpc {
        unsafe { notify_dpc(ctx.dxgk_interface.device_handle) };
    }
}

unsafe extern "system" fn dxgk_ddi_reset_from_timeout(
    miniport_device_context: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    ctx.nodes.forget_preemptions();
    ctx.nodes.lose_all();
    // Find the contexts whose work is really stuck on the GPU before the loop below overwrites
    // their completion semaphores.
    let hung = unsafe { ctx.hw_exec.as_ref() }
        .map(HwExecManager::hung_channels)
        .unwrap_or_default();
    let n_hung = ones(&hung);
    // Klog "TdrRst": a = number of channels with work stuck on the GPU.
    klog::record(b"TdrRst", u64::from(n_hung), 0, 0, 0);
    let tdr_no = ctx.resets.count.fetch_add(1, Ordering::AcqRel);
    // "TdrNode": node << 32 | state of its oldest packet (0 waiting, 1 on the GPU, 2 done), that packet's fence
    // and context, last fence reported << 32 | last submitted.
    for (node, fifo) in ctx.nodes.fifo.iter().enumerate() {
        if let Some((fence, context, state)) = fifo.front() {
            klog::record(
                b"TdrNode",
                (node as u64) << 32 | u64::from(state),
                u64::from(fence),
                u64::from(context),
                u64::from(ctx.nodes.notified[node].load(Ordering::Acquire)) << 32
                    | u64::from(ctx.nodes.submitted[node].load(Ordering::Acquire)),
            );
        }
    }
    let resets = &ctx.resets;
    resets.last_hung.store(n_hung, Ordering::Release);
    resets.last_rebuilt.store(0, Ordering::Release);
    if !ctx.hw_exec.is_null() {
        let hw = unsafe { &*ctx.hw_exec };
        for ch in hw.slots() {
            let sub = ch.submitted_fence.load(Ordering::Acquire);
            if ch.has_open_jobs() {
                let sem_va = ch.sem_cpu_va.load(Ordering::Acquire);
                if sem_va != 0 {
                    unsafe { core::ptr::write_volatile(sem_va as *mut u32, sub) };
                }
                ch.notified_fence.store(sub, Ordering::Release);
                let eng = ch.engine_ordinal.load(Ordering::Acquire);
                unsafe { notify_dma_completed_sync(ctx, sub, ch.node_ordinal, eng) };
            }
        }
    }
    // Windows takes back everything that is still open. Jobs that wait for their channel must not run any more, and their fences
    // must not be reported: they would come after newer ones, which is bug check 0x119.
    for (notified, submitted) in ctx.nodes.notified.iter().zip(&ctx.nodes.submitted) {
        raise(notified, submitted.load(Ordering::Acquire));
    }
    unsafe { rebuild_hung_channels(ctx, &hung, None) };
    unsafe { klog::save_reset_log(tdr_no) };
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    NtStatus::from_nv_status(ctx.wddm_state.reset_from_timeout()).raw()
}

unsafe extern "system" fn dxgk_ddi_restart_from_timeout(
    miniport_device_context: Pvoid,
) -> NtStatusRaw {
    if miniport_device_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *miniport_device_context.cast::<WddmAdapterContext>() };
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    NtStatus::from_nv_status(ctx.wddm_state.restart_from_timeout()).raw()
}

unsafe extern "system" fn dxgk_ddi_acquire_swizzling_range(
    _adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::NOT_SUPPORTED.raw()
}

unsafe extern "system" fn dxgk_ddi_release_swizzling_range(
    _adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_patch(_adapter: Pvoid, _args: Pvoid) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_set_palette(_adapter: Pvoid, _args: Pvoid) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_set_pointer_position(
    context: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if !context.is_null() && !args.is_null() {
        unsafe { vidpn::pointer_place(&mut *context.cast(), &*args.cast()) };
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_set_pointer_shape(context: Pvoid, args: Pvoid) -> NtStatusRaw {
    if context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    unsafe { vidpn::pointer_shape(&mut *context.cast(), &*args.cast()) }
}

unsafe extern "system" fn dxgk_ddi_collect_dbg_info(_adapter: Pvoid, _args: Pvoid) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_query_current_fence(
    _adapter: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if !args.is_null() {
        unsafe { *args.cast::<u32>() = 0 };
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_recommend_vid_pn_topology(
    adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    let ctx = unsafe { adapter.cast::<WddmAdapterContext>().as_ref() };
    if ctx.is_some_and(|ctx| !ctx.screens.is_empty()) {
        return vidpn::YOU_CHOOSE_PATHS;
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_close_allocation(_device: Pvoid, _args: Pvoid) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_query_vid_pn_hw_capability(
    _adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    klog::record(b"VidPnHW", 0, 0, 0, 0);
    if !_args.is_null() {
        // D3DKMDT_VIDPN_HW_CAPABILITY: the display engine does nothing to the picture.
        unsafe { _args.cast::<u8>().add(0x10).cast::<u32>().write(0) };
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_stop_device_and_release_post_display_ownership(
    miniport_device_context: Pvoid,
    _target_id: u32,
    display_info: Pvoid,
) -> NtStatusRaw {
    if !display_info.is_null() {
        let out = unsafe { core::slice::from_raw_parts_mut(display_info.cast::<u8>(), 0x28) };
        for b in out.iter_mut() {
            *b = core::hint::black_box(0);
        }
    }
    unsafe { dxgk_ddi_stop_device(miniport_device_context) }
}

unsafe extern "system" fn dxgk_ddi_system_display_enable(
    _miniport_device_context: Pvoid,
    _target_id: u32,
    _flags: Pvoid,
    _width: *mut u32,
    _height: *mut u32,
    _color_format: *mut u32,
) -> NtStatusRaw {
    NtStatus::NOT_SUPPORTED.raw()
}

unsafe extern "system" fn dxgk_ddi_system_display_write(
    _miniport_device_context: Pvoid,
    _source: Pvoid,
    _source_width: u32,
    _source_height: u32,
    _source_stride: u32,
    _pos_x: u32,
    _pos_y: u32,
) {
}

unsafe extern "system" fn dxgk_ddi_cancel_command(_adapter: Pvoid, _args: Pvoid) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_notify_surprise_removal(
    miniport_device_context: Pvoid,
    _removal_type: u32,
) -> NtStatusRaw {
    if !miniport_device_context.is_null() {
        card_stops(miniport_device_context.cast::<WddmAdapterContext>());
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_get_node_metadata(
    adapter: Pvoid,
    node_ordinal_and_adapter_index: u32,
    node_metadata: Pvoid,
) -> NtStatusRaw {
    if node_metadata.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    // Exact x64 WDK `sizeof(DXGK_NODEMETADATA) == 0x4a`.
    let out = unsafe { core::slice::from_raw_parts_mut(node_metadata.cast::<u8>(), 0x4a) };
    let node_ordinal = node_ordinal_and_adapter_index & 0xffff;
    let identity = if adapter.is_null() {
        None
    } else {
        unsafe { &*adapter.cast::<WddmAdapterContext>() }
            .adapter
            .identity
    };
    let st = match fill_node_metadata(identity, node_ordinal, out) {
        Ok(()) => NtStatus::SUCCESS.raw(),
        Err(nv_err) => NtStatus::from_nv_status(nv_err).raw(),
    };
    klog::record(
        b"NodeMeta",
        u64::from(node_ordinal_and_adapter_index),
        u64::from(st as u32),
        0,
        0,
    );
    st
}

/// WDDM 2.4+ `DXGKARG_CREATEHWCONTEXT` (`0x28` B) for Hardware-Accelerated GPU Scheduling (HAGS).
#[repr(C)]
struct DxgkArgCreateHwContext {
    pub h_hw_context: Pvoid,
    pub node_ordinal: u32,
    pub engine_affinity: u32,
    pub flags: u32,
    pub private_driver_data_size: u32,
    pub p_private_driver_data: Pvoid,
    pub context_info_flags: u32,
    pub _pad: u32,
}

unsafe extern "system" fn dxgk_ddi_create_hw_context(device: Pvoid, args: Pvoid) -> NtStatusRaw {
    if device.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let dev = unsafe { &*device.cast::<WddmDeviceWrapper>() };
    if dev.adapter.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *dev.adapter };
    let arg = unsafe { &mut *args.cast::<DxgkArgCreateHwContext>() };
    let handle = {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        match ctx
            .wddm_state
            .create_context(dev.handle, arg.node_ordinal, arg.engine_affinity)
        {
            Ok(h) => h,
            Err(e) => return NtStatus::from_nv_status(e).raw(),
        }
    };
    let raw = unsafe {
        ExAllocatePool2(
            POOL_FLAG_NON_PAGED,
            size_of::<WddmContextWrapper>(),
            NVWIN_POOL_TAG,
        )
    };
    if raw.is_null() {
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.destroy_context(handle);
        return NtStatus::INSUFFICIENT_RESOURCES.raw();
    }
    unsafe {
        let cw = raw.cast::<WddmContextWrapper>();
        (*cw).adapter = dev.adapter;
        (*cw).handle = handle;
        (*cw).node_ordinal = arg.node_ordinal;
    }
    arg.h_hw_context = raw;
    klog::record(
        b"CrHwCtx",
        u64::from(handle),
        u64::from(arg.node_ordinal),
        u64::from(arg.flags),
        0,
    );
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_destroy_hw_context(h_hw_context: Pvoid) -> NtStatusRaw {
    if h_hw_context.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let cw = unsafe { &*h_hw_context.cast::<WddmContextWrapper>() };
    if !cw.adapter.is_null() {
        let ctx = unsafe { &mut *cw.adapter };
        let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
        let _ = ctx.wddm_state.destroy_context(cw.handle);
    }
    unsafe { ExFreePoolWithTag(h_hw_context, NVWIN_POOL_TAG) };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_reset_hw_engine(adapter: Pvoid, args: Pvoid) -> NtStatusRaw {
    if adapter.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *adapter.cast::<WddmAdapterContext>() };
    let node_ordinal = unsafe { *args.cast::<u32>() };
    let _guard = unsafe { ctx.state_lock.lock_raise_to_dpc() };
    let _ = ctx.wddm_state.reset_from_timeout();
    klog::record(b"RstHwEng", u64::from(node_ordinal), 0, 0, 0);
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_set_timings_from_vid_pn(
    adapter: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if adapter.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *adapter.cast::<WddmAdapterContext>() };
    if !ctx.screens.is_empty() {
        return unsafe { vidpn::set_timings(ctx, &mut *args.cast()) };
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_set_target_gamma(adapter: Pvoid, args: Pvoid) -> NtStatusRaw {
    if adapter.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    unsafe { vidpn::set_gamma(&mut *adapter.cast(), &*args.cast()) }
}

unsafe extern "system" fn dxgk_ddi_set_target_content_type(
    _adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_set_target_analog_copy_protection(
    _adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

/// `DxgkDdiCheckMultiPlaneOverlaySupport3`: may these surfaces go to the monitors as they are? Without this function Windows
/// copies the pictures of every program.
unsafe extern "system" fn dxgk_ddi_check_multi_plane_overlay_support3(
    context: Pvoid,
    args: *mut vidpn::Planes,
) -> NtStatusRaw {
    if context.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    unsafe { vidpn::check_planes(&mut *context.cast(), &mut *args) };
    NtStatus::SUCCESS.raw()
}

/// 1.0 as a `float`: nothing is scaled.
const AS_IT_IS: u32 = 0x3f80_0000;

/// `DxgkDdiGetMultiPlaneOverlayCaps`: source, planes, those for RGB and for YUV, what they can do, how much they stretch and
/// shrink. A head has one window here, which can change its picture at once (Immediate, bit 9).
unsafe extern "system" fn dxgk_ddi_get_multi_plane_overlay_caps(
    _context: Pvoid,
    caps: *mut [u32; 7],
) -> NtStatusRaw {
    const IMMEDIATE: u32 = 1 << 9;
    if let Some([_, can @ ..]) = unsafe { caps.as_mut() } {
        *can = [1, 1, 0, IMMEDIATE, AS_IT_IS, AS_IT_IS];
    }
    NtStatus::SUCCESS.raw()
}

/// 4.0 as a `float`. A larger picture needs no more of the scaler; this is what was tried.
const FOUR_TIMES: u32 = 0x4080_0000;

/// `DxgkDdiGetPostCompositionCaps`: source, how much the finished picture can be stretched and shrunk.
unsafe extern "system" fn dxgk_ddi_get_post_composition_caps(
    context: Pvoid,
    caps: *mut [u32; 3],
) -> NtStatusRaw {
    let scales = !context.is_null() && {
        let ctx = unsafe { &*context.cast::<WddmAdapterContext>() };
        unsafe { ctx.screens.get() }.is_some_and(|s| s.widest != 0)
    };
    if let Some([_, can @ ..]) = unsafe { caps.as_mut() } {
        *can = [if scales { FOUR_TIMES } else { AS_IT_IS }, AS_IT_IS];
    }
    NtStatus::SUCCESS.raw()
}

/// `DxgkDdiControlModeBehavior`: what is asked, what is done, what is not. No special behaviour of the modes is there.
unsafe extern "system" fn dxgk_ddi_control_mode_behavior(
    _context: Pvoid,
    behavior: *mut [u32; 3],
) -> NtStatusRaw {
    if let Some([asked, done, not_done]) = unsafe { behavior.as_mut() } {
        klog::record(b"ModeBeh", u64::from(*asked), 0, 0, 0);
        *done = 0;
        *not_done = *asked;
    }
    NtStatus::SUCCESS.raw()
}

/// `DxgkDdiUpdateMonitorLinkInfo`: target, hints of Windows, what the link can do, dithering. Only 8-bit RGB is there: no
/// capability and no dithering.
unsafe extern "system" fn dxgk_ddi_update_monitor_link_info(
    _context: Pvoid,
    info: *mut [u32; 4],
) -> NtStatusRaw {
    if let Some([target, hints, can, dithering]) = unsafe { info.as_mut() } {
        klog::record(
            b"LinkInfo",
            u64::from(*target),
            u64::from(*hints),
            u64::from(*can),
            0,
        );
        *can = 0;
        *dithering = 0;
    }
    NtStatus::SUCCESS.raw()
}

/// `DxgkDdiGetChildContainerId`: no id of our own, as the 621.47 driver answers for both an HDMI and a DisplayPort monitor
/// [T]. Windows gives up on a monitor when this function is missing.
unsafe extern "system" fn dxgk_ddi_get_child_container_id(
    _context: Pvoid,
    _child: u32,
    _id: Pvoid,
) -> NtStatusRaw {
    vidpn::NO_EDID
}

unsafe extern "system" fn dxgk_ddi_set_target_adjusted_colorimetry(
    _adapter: Pvoid,
    _target_id: u32,
    _adjusted_colorimetry: Pvoid,
) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_display_detect_control(
    adapter: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if adapter.is_null() || args.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &mut *adapter.cast::<WddmAdapterContext>() };
    if !ctx.screens.is_empty() {
        return vidpn::detect(ctx, unsafe { args.cast::<u32>().read() });
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_query_connection_change(
    adapter: Pvoid,
    args: Pvoid,
) -> NtStatusRaw {
    if !args.is_null() {
        let ctx = unsafe { adapter.cast::<WddmAdapterContext>().as_ref() };
        if let Some(screens) = ctx.and_then(|ctx| unsafe { ctx.screens.get() }) {
            unsafe { vidpn::next_change(screens, args.cast()) };
            return NtStatus::SUCCESS.raw();
        }
        let out = unsafe { core::slice::from_raw_parts_mut(args.cast::<u8>(), 24) };
        out.fill(0);
    }
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_exchange_pre_start_info(
    _adapter: Pvoid,
    _args: Pvoid,
) -> NtStatusRaw {
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_calibrate_gpu_clock(
    adapter: Pvoid,
    _node_ordinal: u32,
    _engine_ordinal: u32,
    clock_calibration: Pvoid,
) -> NtStatusRaw {
    if adapter.is_null() || clock_calibration.is_null() {
        return NtStatus::INVALID_PARAMETER.raw();
    }
    let ctx = unsafe { &*adapter.cast::<WddmAdapterContext>() };
    // DXGK_GPUCLOCKDATA: frequency, time of the card, time of the PC. The timer of the card counts ns.
    let times = [
        1_000_000_000,
        gpu_time::of_card(&ctx.bar0_map),
        gpu_time::counter(),
    ];
    unsafe { clock_calibration.cast::<[u64; 3]>().write_unaligned(times) };
    NtStatus::SUCCESS.raw()
}

unsafe extern "system" fn dxgk_ddi_set_stable_power_state(_adapter: Pvoid, _args: Pvoid) {}

#[cfg(test)]
#[path = "../../tests/miniport/turns.rs"]
mod turns;
