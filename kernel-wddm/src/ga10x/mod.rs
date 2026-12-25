//! GA10x (Ampere GA102..GA107) GSP-RM boot: FWSEC-FRTS from the VBIOS on the GSP falcon,
//! Booter Load on SEC2, the RISC-V bootloader and GSP-RM 580.178.04.
//!
//! `gsp.rs` and `dma.rs` are `nvdriver/src/nvidia/kernel/{ga10x_gsp,dma}.rs` at
//! `74cd12d2631706533562b1fe3e4d9d8f05469577`, with their `extern "C"` blocks replaced by the
//! Windows services in `os.rs`. Keeping them close to the Linux files keeps them comparable
//! with the sequence verified there on GA102 and GA106.
#![allow(dead_code, unused_imports, unused_variables, clippy::all)]

pub mod compat;
pub mod dma;
pub mod fw;
pub mod gsp;
pub mod os;

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

use nv_win_abi::wddm::PciResourceBar;

use crate::dxgk::{GspLock, GspLockGuard};
use crate::klog;
use crate::pci::MappedBar0;
pub use os::Card;
use os::{DeviceSpaceFn, Ga10xOs};

fn cfg32(o: &Ga10xOs, off: u32) -> u32 {
    let mut v = 0u32;
    let p = (o as *const Ga10xOs).cast_mut().cast::<c_void>();
    let _ = unsafe { os::nv_rs_ga10x_cfg_read32(p, off, &mut v) };
    v
}

/// Boots GSP-RM on a GA10x adapter, records the outcome in the klog, and tears it back
/// down. Returns 0 when GSP-RM sent `GSP_INIT_DONE` (and was then unloaded cleanly), else
/// the negative errno of the step that failed.
///
/// Milestone 1 of the GA106 port (issue #2): the adapter is still not admitted afterwards;
/// this proves the firmware chain (FWSEC-FRTS, Booter Load, GSP-RM) on Windows first.
///
/// # Safety
/// `bar0` must be the adapter's mapped BAR0; called at PASSIVE_LEVEL from StartDevice.
pub unsafe fn boot_live(
    card: Card,
    bar0: &MappedBar0,
    bar1: PciResourceBar,
    bar2: PciResourceBar,
    bar0_res: PciResourceBar,
    device_handle: *mut c_void,
    read_space: Option<DeviceSpaceFn>,
    write_space: Option<DeviceSpaceFn>,
) -> Result<Ga10xLive, i32> {
    // One card after the other: the profile below is that of the whole driver file.
    static BOOTING: GspLock = GspLock::new();
    let _alone = GspLockGuard::acquire(&BOOTING);
    log_temp(bar0, 2);
    let o = os::nv_rs_clock_store_alloc_typed::<Ga10xOs>();
    let Some(o) = o else { return Err(gsp::ENOMEM) };
    o.card = card;
    o.bar0 = bar0.base_ptr();
    o.bar0_len = bar0.mapped_len();
    o.device_handle = device_handle;
    o.read_space = read_space;
    o.write_space = write_space;
    let id = cfg32(o, 0x00);
    let sub = cfg32(o, 0x2c);
    let rev = cfg32(o, 0x08) & 0xff;
    let i = &mut o.info;
    i.bar[0] = bar0_res.physical_address;
    i.bar_len[0] = bar0_res.size;
    i.bar[1] = bar1.physical_address;
    i.bar_len[1] = bar1.size;
    i.bar[3] = bar2.physical_address;
    i.bar_len[3] = bar2.size;
    i.vendor = id as u16;
    i.device = (id >> 16) as u16;
    i.subsystem_vendor = sub as u16;
    i.subsystem_device = (sub >> 16) as u16;
    i.revision = rev as u8;
    i.page_size = 0x1000;
    i.max_user_va = 0x0000_7fff_ffff_0000;
    i.oor_arch = 0;
    // 2 = Hyper-V guest (tested), 4 = none. A bare-metal Windows with Hyper-V or VBS on runs in the root
    // partition: that is no guest either.
    let guest = in_hypervisor_guest();
    i.hypervisor_type = if guest { 2 } else { 4 };
    i.is_passthru = u8::from(guest);
    nv_win_core::rmapi::controls::set_board_pci_ids(card.number, id, sub);
    klog::record(
        b"G10start",
        u64::from(id),
        u64::from(sub),
        u64::from(rev),
        bar0.mapped_len() as u64,
    );
    klog::record_u64x2(b"G10bar1", bar1.physical_address, bar1.size);
    klog::record_u64x2(b"G10bar3", bar2.physical_address, bar2.size);

    let pci = (o as *mut Ga10xOs).cast::<c_void>();
    // GSP-RM 620.85.02 first (the RM API generation the rest of this driver speaks, over the
    // GMCAPI queues); 580.178.04 (verified on GA106) as the fallback.
    let dma32 = file_exists(b"\\SystemRoot\\Temp\\nvwin_ga10x_dma32");
    os::DMA32.store(dma32, core::sync::atomic::Ordering::Relaxed);
    klog::record(b"G10dma32", u64::from(dma32), 0, 0, 0);
    if file_exists(b"\\SystemRoot\\Temp\\nvwin_ga10x_prime580") {
        // Experiment: a complete 580 boot and unload before 620.
        nv_rs_core::profile::select(None);
        let p = unsafe { run_once(pci) }.map(|gsp| {
            unsafe {
                Ga10xLive {
                    hotplug: false,
                    gsp,
                    os: core::ptr::null_mut(),
                }
                .shutdown()
            };
        });
        klog::record(b"G10prime", p.err().map_or(0, |e| e as u64), 0, 0, 0);
    }
    let mut r = gmc_profile_index().map_or(Err(gsp::EOPNOTSUPP), |i| {
        nv_rs_core::profile::select(Some(i));
        klog::record(b"G10gmc", i as u64, 0, 0, 0);
        let r = unsafe { run_once(pci) };
        klog::record(
            b"G10gmcRc",
            r.as_ref().err().map_or(0, |&e| e as u64),
            0,
            0,
            0,
        );
        r
    });
    if r.is_err() {
        nv_rs_core::profile::select(None);
        r = unsafe { run_once(pci) };
    }
    unsafe { klog::flush_to_file() };
    match r {
        Ok(gsp) => Ok(Ga10xLive {
            hotplug: false,
            gsp,
            os: pci.cast(),
        }),
        Err(e) => {
            unsafe { os::nv_rs_clock_store_free(pci) };
            Err(e)
        }
    }
}

/// Boot test: [`boot_live`], then [`Ga10xLive::shutdown`]. Returns 0 or the boot's errno.
///
/// # Safety
/// As [`boot_live`].
pub unsafe fn boot_probe(
    card: Card,
    bar0: &MappedBar0,
    bar1: PciResourceBar,
    bar2: PciResourceBar,
    bar0_res: PciResourceBar,
    device_handle: *mut c_void,
    read_space: Option<DeviceSpaceFn>,
    write_space: Option<DeviceSpaceFn>,
) -> i32 {
    match unsafe {
        boot_live(
            card,
            bar0,
            bar1,
            bar2,
            bar0_res,
            device_handle,
            read_space,
            write_space,
        )
    } {
        Ok(mut live) => {
            unsafe { live.shutdown() };
            0
        }
        Err(e) => e,
    }
}

fn gmc_profile_index() -> Option<usize> {
    nv_rs_core::profile::PROFILES
        .iter()
        .position(|p| p.firmware.gsp_ga10x.starts_with(b"nvidia/620.85."))
}

/// A running GA10x GSP-RM session (nvdriver's Linux core) and the OS block it was booted with.
pub struct Ga10xLive {
    gsp: *mut gsp::Ga10xGsp,
    os: *mut Ga10xOs,
    /// A monitor has come or gone since [`Self::take_hotplug`].
    hotplug: bool,
}

// The session is only touched under the adapter's GSP lock.
unsafe impl Send for Ga10xLive {}

impl Ga10xLive {
    /// No session (all-zero memory is this too).
    pub const NONE: Self = Self {
        gsp: core::ptr::null_mut(),
        os: core::ptr::null_mut(),
        hotplug: false,
    };

    /// Whether a GA10x GSP-RM session is running.
    pub fn is_up(&self) -> bool {
        !self.gsp.is_null()
    }

    /// One RM RPC: the request is `buf[..tx_len]`, the reply payload replaces it.
    /// Returns `(rpc_result, reply bytes)`.
    pub fn rpc(
        &mut self,
        function: u32,
        buf: &mut [u8],
        tx_len: usize,
    ) -> Result<(u32, usize), i32> {
        if self.gsp.is_null() {
            return Err(-19);
        }
        unsafe { &mut *self.gsp }.rpc_inplace(function, buf, tx_len)
    }

    /// The session, for [`crate::dxgk`] to let it sleep.
    pub(crate) fn gsp(&mut self) -> Option<&mut gsp::Ga10xGsp> {
        unsafe { self.gsp.as_mut() }
    }

    /// Stops the thread that watches the temperature. PASSIVE_LEVEL.
    pub fn stop_monitor(&self) {
        if let Some(os) = unsafe { self.os.as_ref() } {
            unsafe { os.monitor.stop(os.card.pci_bus) };
        }
    }

    /// Handles the events GSP-RM has queued (Xid text, RC, MMU fault go to the klog as `G10t` / `G10ERR`).
    pub fn drain_events(&mut self) -> usize {
        if self.gsp.is_null() {
            return 0;
        }
        let g = unsafe { &mut *self.gsp };
        // Of GSP-RM's posted (client notifier) events only those about monitors matter: empty the ring here, or once it
        // holds 256 the drain stops reading the queue for good and RC / Xid / fault events are never seen.
        let (mut total, mut posted) = (0usize, 0u32);
        for _ in 0..8 {
            let n = g.drain_events();
            total += n;
            let mut popped = 0u32;
            while let Some(ev) = g.take_posted_event() {
                self.hotplug |= ev.event == crate::screens::HOTPLUG;
                if posted < 4 {
                    klog::record(
                        b"G10post",
                        u64::from(ev.event),
                        u64::from(ev.notify_index),
                        u64::from(ev.data),
                        u64::from(ev.status),
                    );
                }
                popped += 1;
                posted += 1;
            }
            if n == 0 && popped == 0 {
                break;
            }
        }
        if total != 0 || posted != 0 {
            klog::record(b"G10drn", total as u64, u64::from(posted), 0, 0);
        }
        total
    }

    /// Reads what GSP-RM has sent, if there is anything, and tells whether a monitor has come or gone since the last call.
    pub fn take_hotplug(&mut self) -> bool {
        if unsafe { self.gsp.as_ref() }.is_some_and(|g| g.has_pending_msgq()) {
            self.drain_events();
        }
        core::mem::take(&mut self.hotplug)
    }

    /// Whether GSP-RM uses the 6xx (GMCAPI) queues.
    pub fn is_gmc(&self) -> bool {
        !self.gsp.is_null() && unsafe { &*self.gsp }.is_gmc()
    }

    /// Stops GSP-RM (FWSEC-SB, Booter Unload) and frees the session. When firmware may still
    /// reach system memory the memory is leaked instead of freed under the GPU.
    ///
    /// # Safety
    /// Called once, at PASSIVE_LEVEL, with no RPC in flight.
    pub unsafe fn shutdown(&mut self) {
        self.stop_monitor();
        let this = core::mem::replace(self, Self::NONE);
        let Some(mut g) = (unsafe { gsp::Heap::from_raw(this.gsp) }) else {
            return;
        };
        let st = g.get().fini();
        klog::record(b"G10fini", u64::from(st.dma_closed), 0, 0, 0);
        unsafe { klog::flush_to_file() };
        if st.dma_closed {
            drop(g);
            unsafe { os::nv_rs_clock_store_free(this.os.cast()) };
        } else {
            let _ = g.into_raw();
        }
    }
}

unsafe fn run_once(pci: *mut c_void) -> Result<*mut gsp::Ga10xGsp, i32> {
    let Some(state) = gsp::alloc_state() else {
        return Err(gsp::ENOMEM);
    };
    match gsp::boot(state, pci, 0) {
        Ok(g) => {
            klog::record(b"G10UP", 0, 0, 0, 0);
            Ok(g.into_raw())
        }
        Err(f) => {
            klog::record(
                b"G10FAIL",
                f.error as u64,
                u64::from(f.dma_leaked),
                u64::from(f.launch_reached),
                u64::from(f.retained.is_some()),
            );
            if let Some(mut g) = f.retained {
                let st = g.get().fini();
                klog::record(b"G10fini", u64::from(st.dma_closed), 1, 0, 0);
                if !st.dma_closed {
                    let _ = g.into_raw();
                }
            }
            Err(f.error)
        }
    }
}

impl Ga10xLive {
    /// Start of GSP-RM's free client heap (the largest unprotected FB region past its reserved part). 0 when GSP-RM
    /// is down or reported nothing.
    pub fn vram_heap_base(&self) -> u64 {
        if self.gsp.is_null() {
            return 0;
        }
        unsafe { &*self.gsp }.static_gmc.heap_base
    }

    /// Last byte of GSP-RM's free client heap (inclusive). 0 when GSP-RM is down or reported nothing.
    pub fn vram_heap_limit(&self) -> u64 {
        if self.gsp.is_null() {
            return 0;
        }
        unsafe { &*self.gsp }.static_gmc.heap_limit
    }

    /// VRAM that the driver keeps for itself, on 2 MiB: base and size. It is the start of GSP-RM's free client heap.
    /// (0, 0) when GSP-RM is down or reported nothing.
    ///
    /// The context buffers of the graphics engine grow with the number of its `processors`: on an RTX 4090 (128 of them) the
    /// attributes of the vertices take 34 MiB, and the stopped shaders of one CUDA program 32 MiB.
    pub fn vram_own(&self, bar1_size: u64, processors: u32) -> (u64, u64) {
        let heap = self.vram_heap_base();
        if heap == 0 {
            return (0, 0);
        }
        // Without Resizable BAR the CPU sees 256 MiB of VRAM, and Windows needs most of them.
        let (small, large) = if bar1_size >= 1 << 30 {
            // 1/128 of the memory of the card: room for the images of 40 contexts and more.
            let share = unsafe { &*self.gsp }.static_gmc.fb_length / 128;
            (share.clamp(48 << 20, 128 << 20) & !0x1f_ffff, 256 << 20)
        } else {
            (32 << 20, 64 << 20)
        };
        let size = if processors > 64 { large } else { small };
        ((heap + 0x1f_ffff) & !0x1f_ffff, size)
    }

    /// Copies what the WDDM layer reads from GSP-RM's static info (VRAM size, BAR PDE bases,
    /// GSP-RM's internal client/device/subdevice handles).
    pub fn fill_static(&self, out: &mut nv_win_core::gpu::gsp_rpc::GspStaticConfigInfo) {
        if self.gsp.is_null() {
            return;
        }
        let s = &unsafe { &*self.gsp }.static_gmc;
        out.fb_length = s.fb_length;
        out.bar1_pde_base = s.bar1_pde;
        out.bar2_pde_base = s.bar2_pde;
        out.internal_client = s.client;
        out.internal_device = s.device;
        out.internal_subdevice = s.subdevice;
        klog::record(
            b"G10si",
            s.fb_length,
            s.bar1_pde,
            u64::from(s.client),
            u64::from(s.subdevice),
        );
    }
}

const fn utf16z<const N: usize>(s: &[u8]) -> [u16; N] {
    let mut o = [0u16; N];
    let mut i = 0;
    while i < s.len() && i + 1 < N {
        o[i] = s[i] as u16;
        i += 1;
    }
    o
}

/// Opens or creates `path` (`\\SystemRoot\\...`); `None` when that fails.
fn zw_open(path: &[u8], access: u32, disposition: u32) -> Option<crate::nt::Handle> {
    use crate::nt::{
        Handle, IoStatusBlock, ObjectAttributes, RtlInitUnicodeString, UnicodeString, ZwCreateFile,
        FILE_ATTRIBUTE_NORMAL, FILE_NON_DIRECTORY_FILE, FILE_SHARE_READ,
        FILE_SYNCHRONOUS_IO_NONALERT, OBJ_CASE_INSENSITIVE, OBJ_KERNEL_HANDLE,
    };
    let wide: [u16; 64] = utf16z(path);
    let mut ustr = UnicodeString::empty();
    unsafe { RtlInitUnicodeString(&mut ustr, wide.as_ptr()) };
    let mut oa = ObjectAttributes {
        length: core::mem::size_of::<ObjectAttributes>() as u32,
        root_directory: core::ptr::null_mut(),
        object_name: &mut ustr,
        attributes: OBJ_CASE_INSENSITIVE | OBJ_KERNEL_HANDLE,
        security_descriptor: core::ptr::null_mut(),
        security_quality_of_service: core::ptr::null_mut(),
    };
    let mut handle: Handle = core::ptr::null_mut();
    let mut iosb = IoStatusBlock::default();
    let st = unsafe {
        ZwCreateFile(
            &mut handle,
            access,
            &mut oa,
            &mut iosb,
            core::ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ,
            disposition,
            FILE_SYNCHRONOUS_IO_NONALERT | FILE_NON_DIRECTORY_FILE,
            core::ptr::null_mut(),
            0,
        )
    };
    (st >= 0 && !handle.is_null()).then_some(handle)
}

fn file_exists(path: &[u8]) -> bool {
    const FILE_OPEN: u32 = 1;
    const GENERIC_READ: u32 = 0x8000_0000;
    zw_open(path, GENERIC_READ, FILE_OPEN)
        .map(|h| unsafe { crate::nt::ZwClose(h) })
        .is_some()
}

/// One whole LibOS log buffer to `\\SystemRoot\\Temp\\nvwin_libos_<tag><index>.bin`.
fn save_libos_log(tag: u8, index: u8, bytes: &[u8]) {
    use crate::nt::{IoStatusBlock, ZwClose, ZwWriteFile, FILE_OVERWRITE_IF, GENERIC_WRITE};
    let mut path = *b"\\SystemRoot\\Temp\\nvwin_libos_xx.bin";
    let n = path.len();
    path[n - 6] = tag;
    path[n - 5] = b'0' + index;
    let Some(h) = zw_open(&path, GENERIC_WRITE, FILE_OVERWRITE_IF) else {
        return;
    };
    let mut iosb = IoStatusBlock::default();
    let offset = 0i64;
    unsafe {
        let _ = ZwWriteFile(
            h,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            &mut iosb,
            bytes.as_ptr().cast_mut().cast(),
            bytes.len() as u32,
            &offset,
            core::ptr::null(),
        );
        ZwClose(h);
    }
}

/// True when this build starts GSP-RM on the chip ([`nv_win_core::gpu::ga10x_admit::starts_gsp`]).
pub fn starts_gsp(family: nv_win_core::gpu::chip_arch::ArchFamily, implementation: u32) -> bool {
    let test_build = cfg!(feature = "ga10x-admit");
    nv_win_core::gpu::ga10x_admit::starts_gsp(family, implementation, test_build)
}

/// True when this build may bring the adapter up for WDDM (`nv_win_core::gpu::ga10x_admit`), or any chip of the
/// two families in `ga10x-admit` test builds.
pub fn admit_chip(family: nv_win_core::gpu::chip_arch::ArchFamily, implementation: u32) -> bool {
    cfg!(feature = "ga10x-admit") || nv_win_core::gpu::ga10x_admit::admitted(family, implementation)
}

/// True in a virtual machine; false on bare metal, also when Windows itself is Hyper-V's root partition.
pub(crate) fn in_hypervisor_guest() -> bool {
    use core::arch::x86_64::__cpuid;
    let present = __cpuid(1).ecx & (1 << 31) != 0;
    let (vendor, partition_flags) = if present {
        let v = __cpuid(0x4000_0000);
        let flags = if v.eax >= 0x4000_0003 {
            __cpuid(0x4000_0003).ebx
        } else {
            0
        };
        ([v.ebx, v.ecx, v.edx], flags)
    } else {
        ([0; 3], 0)
    };
    nv_win_core::gpu::ga10x_admit::is_guest(present, vendor, partition_flags)
}

/// `\SystemRoot\Temp\nvwin_ga10x_admit_<bus>.lock`, the PCI bus of the card in two hex digits. Another card can be starting right
/// now, so each one has a file of its own.
fn admit_lock_path(bus: u32) -> [u16; 48] {
    const PATH: [u16; 48] = utf16z(b"\\SystemRoot\\Temp\\nvwin_ga10x_admit_00.lock");
    const DIGITS: usize = b"\\SystemRoot\\Temp\\nvwin_ga10x_admit_".len();
    let mut path = PATH;
    for (slot, shift) in path[DIGITS..DIGITS + 2].iter_mut().zip([4, 0]) {
        *slot = u16::from(b"0123456789abcdef"[(bus >> shift & 15) as usize]);
    }
    path
}

/// Deletes the crash guard's lock file (PASSIVE_LEVEL). No-op in `ga10x-admit` test builds, where the test
/// harness does that.
fn admit_marker_clear(bus: u32) {
    use crate::nt::{
        ObjectAttributes, RtlInitUnicodeString, UnicodeString, ZwDeleteFile, OBJ_CASE_INSENSITIVE,
        OBJ_KERNEL_HANDLE,
    };
    if cfg!(feature = "ga10x-admit") {
        return;
    }
    let path = admit_lock_path(bus);
    let mut ustr = UnicodeString::empty();
    unsafe { RtlInitUnicodeString(&mut ustr, path.as_ptr()) };
    let mut oa = ObjectAttributes {
        length: core::mem::size_of::<ObjectAttributes>() as u32,
        root_directory: core::ptr::null_mut(),
        object_name: &mut ustr,
        attributes: OBJ_CASE_INSENSITIVE | OBJ_KERNEL_HANDLE,
        security_descriptor: core::ptr::null_mut(),
        security_quality_of_service: core::ptr::null_mut(),
    };
    let st = unsafe { ZwDeleteFile(&mut oa) };
    klog::record(b"G10unlk", st as u32 as u64, 0, 0, 0);
}

/// Crash guard of the card on PCI bus `bus`: creates its lock file and returns `false` if there is one
/// already. A start that crashes the system leaves the file behind, so the next start refuses the adapter
/// instead of crashing again. The file goes away after 60 s of running, on a clean stop, and after one
/// refused start (the start after that tries again); in `ga10x-admit` test builds only by hand.
/// Without a file there is no guard, but a full disk does not cost the card.
pub fn admit_marker_claim(bus: u32) -> bool {
    use crate::nt::{
        Handle, IoStatusBlock, ObjectAttributes, RtlInitUnicodeString, UnicodeString, ZwClose,
        ZwCreateFile, ZwFlushBuffersFile, FILE_ATTRIBUTE_NORMAL, FILE_NON_DIRECTORY_FILE,
        FILE_SYNCHRONOUS_IO_NONALERT, GENERIC_WRITE, OBJ_CASE_INSENSITIVE, OBJ_KERNEL_HANDLE,
    };
    const FILE_CREATE: u32 = 2;
    const FILE_WRITE_THROUGH: u32 = 2;
    let path = admit_lock_path(bus);
    let mut ustr = UnicodeString::empty();
    unsafe { RtlInitUnicodeString(&mut ustr, path.as_ptr()) };
    let mut oa = ObjectAttributes {
        length: core::mem::size_of::<ObjectAttributes>() as u32,
        root_directory: core::ptr::null_mut(),
        object_name: &mut ustr,
        attributes: OBJ_CASE_INSENSITIVE | OBJ_KERNEL_HANDLE,
        security_descriptor: core::ptr::null_mut(),
        security_quality_of_service: core::ptr::null_mut(),
    };
    let mut handle: Handle = core::ptr::null_mut();
    let mut iosb = IoStatusBlock::default();
    let st = unsafe {
        ZwCreateFile(
            &mut handle,
            GENERIC_WRITE,
            &mut oa,
            &mut iosb,
            core::ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            0,
            FILE_CREATE,
            FILE_SYNCHRONOUS_IO_NONALERT | FILE_NON_DIRECTORY_FILE | FILE_WRITE_THROUGH,
            core::ptr::null_mut(),
            0,
        )
    };
    klog::record(b"G10lock", st as u32 as u64, 0, 0, 0);
    if st == nv_win_abi::NtStatus::OBJECT_NAME_COLLISION.raw() {
        admit_marker_clear(bus);
        return false;
    }
    if st >= 0 {
        // On the disk before the card is touched: a crash comes without a warning.
        unsafe {
            ZwFlushBuffersFile(handle, &mut iosb);
            ZwClose(handle);
        }
    }
    true
}

// ---- GA10x bring-up monitor: GPU temperature + periodic log flush ----------------------------

/// `NV_THERM_TEMP1_SENSOR_TSENSE(0)`: valid when bit 30 is set; bits 16:3 hold signed 1/32 degC
/// (Linux nvdriver `thermal_power.rs` `decode_tsense_turing`, from 580.178.04 `_nv059300rm`).
const THERM_TSENSE0: usize = 0x2_0460;

/// The monitor of one card. Zero-valid: it does not run.
pub(crate) struct Monitor {
    bar0: AtomicPtr<u8>,
    stop: AtomicBool,
    thread: AtomicPtr<c_void>,
}

/// Decodes a raw TSENSE word to hundredths of a degree C, `None` when the sensor is not valid. Either of the
/// bits 30:29 makes it valid: a TU106 sets bit 29 only (`0x20001b50`, 27.3 degC).
pub const fn tsense_centi_c(raw: u32) -> Option<i64> {
    if raw & 0x6000_0000 == 0 || raw == u32::MAX || raw >> 16 == 0xbadf {
        return None;
    }
    let fixed = (((raw << 15) as i32) >> 18) as i64; // 1/32 degC
    Some(fixed * 100 / 32)
}

/// The GPU temperature in tenths of a degree C from the on-die sensor, `None` when it is not valid.
pub fn temp_deci_c(bar0: &MappedBar0) -> Option<u32> {
    let base = bar0.base_ptr();
    if base.is_null() {
        return None;
    }
    let raw = unsafe { core::ptr::read_volatile(base.add(THERM_TSENSE0).cast::<u32>()) };
    tsense_centi_c(raw).map(|c| (c.max(0) / 10) as u32)
}

/// Reads and logs the GPU temperature once (`G10temp`: raw, centi-degC or -1).
pub fn log_temp(bar0: &MappedBar0, tag: u64) {
    let base = bar0.base_ptr();
    if base.is_null() {
        return;
    }
    let raw = unsafe { core::ptr::read_volatile(base.add(THERM_TSENSE0).cast::<u32>()) };
    klog::record(
        b"G10temp",
        u64::from(raw),
        tsense_centi_c(raw).map_or(u64::MAX, |c| c as u64),
        tag,
        0,
    );
}

unsafe extern "system" fn monitor_thread(os: *mut c_void) {
    // SAFETY: `Monitor::stop` waits for this thread before the block goes.
    let Ga10xOs { monitor, card, .. } = unsafe { &*os.cast::<Ga10xOs>() };
    let mut tick: u32 = 0;
    while !monitor.stop.load(Ordering::Acquire) {
        if tick % 20 == 0 {
            let base = monitor.bar0.load(Ordering::Acquire);
            if !base.is_null() {
                let raw =
                    unsafe { core::ptr::read_volatile(base.add(THERM_TSENSE0).cast::<u32>()) };
                let c = tsense_centi_c(raw);
                klog::record(
                    b"G10temp",
                    u64::from(raw),
                    c.map_or(u64::MAX, |c| c as u64),
                    1,
                    0,
                );
                unsafe { klog::flush_to_file() };
            }
        }
        if tick == 120 {
            admit_marker_clear(card.pci_bus); // 60 s up: this start did not crash
        }
        tick = tick.wrapping_add(1);
        let interval: i64 = -5_000_000; // 500 ms
        unsafe { crate::nt::KeDelayExecutionThread(0, 0, &interval) };
    }
    unsafe { crate::nt::PsTerminateSystemThread(0) };
}

impl Ga10xLive {
    /// Starts the monitor (temperature + log flush every 10 s) of the card on `bar0`. Idempotent.
    ///
    /// # Safety
    /// PASSIVE_LEVEL. The session is up.
    pub unsafe fn start_monitor(&self, bar0: &MappedBar0) {
        use crate::nt::{Handle, ObReferenceObjectByHandle, PsCreateSystemThread, ZwClose};
        let Some(os) = (unsafe { self.os.as_ref() }) else {
            return;
        };
        let monitor = &os.monitor;
        if !monitor.thread.load(Ordering::Acquire).is_null() || bar0.base_ptr().is_null() {
            return;
        }
        monitor.stop.store(false, Ordering::Release);
        monitor.bar0.store(bar0.base_ptr(), Ordering::Release);
        let mut th: Handle = core::ptr::null_mut();
        let st = unsafe {
            PsCreateSystemThread(
                &mut th,
                0x001F_03FF,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
                monitor_thread,
                self.os.cast(),
            )
        };
        if st < 0 || th.is_null() {
            monitor.bar0.store(core::ptr::null_mut(), Ordering::Release);
            klog::record(b"G10mon", 0, st as u32 as u64, 0, 0);
            return;
        }
        let mut obj: *mut c_void = core::ptr::null_mut();
        let rst = unsafe {
            ObReferenceObjectByHandle(
                th,
                0x0010_0000,
                core::ptr::null_mut(),
                0,
                &mut obj,
                core::ptr::null_mut(),
            )
        };
        let _ = unsafe { ZwClose(th) };
        if rst >= 0 && !obj.is_null() {
            monitor.thread.store(obj, Ordering::Release);
        } else {
            // Cannot wait for it later: stop it now and give it time to leave.
            monitor.stop.store(true, Ordering::Release);
            monitor.bar0.store(core::ptr::null_mut(), Ordering::Release);
            let wait: i64 = -20_000_000;
            unsafe { crate::nt::KeDelayExecutionThread(0, 0, &wait) };
        }
        klog::record(b"G10mon", 1, rst as u32 as u64, 0, 0);
    }
}

impl Monitor {
    /// Stops the monitor and waits for its thread. Must run before BAR0 is unmapped (PASSIVE_LEVEL).
    unsafe fn stop(&self, pci_bus: u32) {
        let t = self.thread.swap(core::ptr::null_mut(), Ordering::AcqRel);
        self.stop.store(true, Ordering::Release);
        if !t.is_null() {
            admit_marker_clear(pci_bus);
            let _ = unsafe { crate::nt::KeWaitForSingleObject(t, 0, 0, 0, core::ptr::null()) };
            unsafe { crate::nt::ObfDereferenceObject(t) };
        }
        self.bar0.store(core::ptr::null_mut(), Ordering::Release);
    }
}
