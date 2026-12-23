//! Clean-room RM server, `NvlEscapeHeader` dispatcher, `\\.\NvAdminDevice` unwrap,
//! core `NV0000`/`NV0080`/`NV2080` RM controls, and `KMTQAITYPE_UMDRIVERPRIVATE` serializer.
//! Mirrors `nvdriver/src/nvidia/src/rmapi/` with zero unsafe code.

mod allocation;
#[cfg(test)]
mod allocation_tests;
mod capabilities;
pub mod channel;
mod classes;
mod dma;
pub mod framebuffer;
pub mod groups;
pub mod guard;
mod identity;
pub mod memory;
pub use identity::ControlStorage;
mod packet;
pub mod process;
pub mod recovery;
pub mod runlist;
pub use packet::{check_admin_escape, check_kmt_escape, EscapeHandles};
mod va;
#[cfg(test)]
mod va_tests;
pub mod virtualization;
#[cfg(test)]
mod virtualization_tests;
/// DXGKDDI_WDDMVERSION for our registered, unlinked adapter.
/// This is distinct from the DDI registration interface number.
pub const WDDM_VERSION: u32 = 0x2600;

pub mod controls;
pub mod cpu;
pub mod engines;
pub mod escape_table;
pub mod gpu_info;
pub use controls::fill_gr_info_entries;

use crate::gpu::gsp_pointer_controls;
use crate::gpu::gsp_rpc::{func as gsp_func, GspAbiVersion, MSG_PAGE_BYTES, RPC_HEADER_BYTES};
use crate::gpu::gsp_transport::{
    recv_rpc_reassembled_620, send_rpc_fragmented_620, GspBootHost, RingIndices, PRIMARY_QUEUE_ID,
};
use crate::gpu::ProbedIdentity;
use nv_win_abi::wddm::{
    esc_id, CommonProcessAdapterInfo, EscapeCategory, EscapeHeader, KmdAdapterInfo, KmdCudaP2pCaps,
    KmdCudaSyncObj, KmdNvmlTelemetry, KmdNvmlUtilization, KmdVramMemoryInfo, NativeEscapeOp,
    NvAdminEnumAdapters, NvAdminIoctlHeader, NvlEscapeHeader, QueryGpuMmuCaps, RmAlloc21,
    RmAllocInlineHeader, RmControlInlineHeader, RmDupObject, RmI2cAccess, RmShare,
    RmVidHeapControl, NVL_ESC_HEADER_BYTES, NVL_ESC_KMD_SIGNATURE, NVL_ESC_SIGNATURE,
    NVL_ESC_STATUS_SUCCESS, NVWIN_ESCAPE_MAGIC, UMDRIVERPRIVATE_COMPACT_SIZE,
    UMDRIVERPRIVATE_OFF_ADAPTER_ID, UMDRIVERPRIVATE_OFF_ARCH_ID, UMDRIVERPRIVATE_OFF_BOARD_ID_A,
    UMDRIVERPRIVATE_OFF_BOARD_ID_B, UMDRIVERPRIVATE_OFF_DRV_VER_621, UMDRIVERPRIVATE_OFF_GPU_COUNT,
    UMDRIVERPRIVATE_OFF_GPU_COUNT_621, UMDRIVERPRIVATE_OFF_GPU_IDS, UMDRIVERPRIVATE_OFF_PCI_DEV_ID,
    UMDRIVERPRIVATE_OFF_PCI_REV_ID, UMDRIVERPRIVATE_OFF_PCI_SUBSYS_ID,
    UMDRIVERPRIVATE_OFF_PCI_VEN_DEV_ID, UMDRIVERPRIVATE_OFF_STATUS, UMDRIVERPRIVATE_SIZE_582,
    UMDRIVERPRIVATE_SIZE_621, UMDRIVERPRIVATE_VERSION_1_4,
};
use nv_win_abi::{NvStatus, RmAlloc, RmControl, RmFree, Wire, DRIVER_VERSION};

/// Standard NVIDIA RM root/device/subdevice class IDs.
pub mod rm_class {
    pub const NV01_ROOT: u32 = 0x0000_0000;
    pub const NV01_ROOT_NON_PRIV: u32 = 0x0000_0001;
    pub const NV01_ROOT_CLIENT: u32 = 0x0000_0041;
    pub const NV01_DEVICE_0: u32 = 0x0000_0080;
    pub const NV20_SUBDEVICE_0: u32 = 0x0000_2080;
    pub const FERMI_VASPACE_A: u32 = 0x0000_90f1;
}

const MAX_CLIENTS: usize = 128;
const MAX_OBJECTS: usize = 1024;
/// Cursor for the separate legacy KMD query paths. Never a mapping authority.
const GPU_VA_BASE: u64 = 0x0000_0001_0000_0000;
/// Default reported VRAM size when identity is GB202 (RTX 5090 = 32 GiB).
const DEFAULT_VRAM_BYTES: u64 = 32u64 << 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RmClient {
    handle: u32,
    counter: u32,
}

impl RmClient {
    const EMPTY: Self = Self {
        handle: 0,
        counter: 0,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RmObjectEntry {
    in_use: bool,
    depth: u8,
    subdevice_index: u32,
    channel_cursor: channel::Cursor,
    engine: Option<channel::Route>,
    channel_child: Option<channel::Object>,
    h_client: u32,
    h_parent: u32,
    h_object: u32,
    class_id: u32,
    device: va::Device,
    va: Option<va::Reference>,
    memory: Option<memory::objects::Reference>,
}

impl RmObjectEntry {
    const fn empty() -> Self {
        Self {
            depth: 0,
            subdevice_index: 0,
            channel_cursor: channel::Cursor::NEW,
            engine: None,
            channel_child: None,
            in_use: false,
            h_client: 0,
            h_parent: 0,
            h_object: 0,
            class_id: 0,
            device: va::Device::EMPTY,
            va: None,
            memory: None,
        }
    }
}

/// Stateful `#![no_std]` RM client/object/DMA handle server for Windows escape dispatch.
pub struct RmServer {
    pub recovery: recovery::RecoveryCounters,
    pub engines: engines::EngineInventory,
    pub system_memory_bytes: u64,
    pub host_bridge: crate::gpu::pci_inventory::Bridge,
    cpu: cpu::CpuInfo,
    next_client_handle: u32,
    next_gpu_va: u64,
    vram_total: u64,
    vram_used: u64,
    /// Bytes of WDDM allocations now in video memory, `+0x4928` in 621.47.
    resident_bytes: u64,
    registration: identity::Registration,
    control_storage: Option<ControlStorage>,
    clocks: Option<ClockTelemetry>,
    wide_memory: Option<WideMemoryFields>,
    base_private: Option<BasePrivateFields>,
    process_policy: Option<ProcessPolicy>,
    clients: [RmClient; MAX_CLIENTS],
    objects: [RmObjectEntry; MAX_OBJECTS],
    heap_owners: [Option<memory::objects::Owner>; MAX_OBJECTS],
    spaces: va::Spaces,
}

/// 1400f5d35..1400f5d86 and 140123200/260. Only a zero PCI *key*
/// takes the page number of the first translated range. A domain
/// whose low 16 bits vanish can yield the valid public ID zero.
pub fn registered_gpu_id(key: u64, first_address: u64) -> u32 {
    if key == 0 {
        (first_address >> 12) as u32
    } else {
        (((key >> 32) as u32) << 16) | (key as u32 & 0xffff)
    }
}

impl RmServer {
    pub const fn new() -> Self {
        Self {
            recovery: recovery::RecoveryCounters::new(),
            engines: engines::EngineInventory::EMPTY,
            system_memory_bytes: 0,
            host_bridge: crate::gpu::pci_inventory::Bridge::EMPTY,
            cpu: cpu::CpuInfo::EMPTY,
            next_client_handle: 0xC1D0_0001,
            next_gpu_va: GPU_VA_BASE,
            vram_total: DEFAULT_VRAM_BYTES,
            vram_used: 0,
            resident_bytes: 0,
            registration: identity::Registration::active(0x0100),
            control_storage: Some(Self::standalone_storage),
            clocks: None,
            wide_memory: None,
            base_private: None,
            process_policy: None,
            clients: [RmClient::EMPTY; MAX_CLIENTS],
            objects: [RmObjectEntry::empty(); MAX_OBJECTS],
            heap_owners: [const { None }; MAX_OBJECTS],
            spaces: va::Spaces::new(),
        }
    }

    /// Initializes a zero-filled `RmServer` in-place with zero stack allocation.
    pub fn init_zeroed(&mut self) {
        self.recovery.clear();
        self.engines = engines::EngineInventory::EMPTY;
        self.system_memory_bytes = 0;
        self.host_bridge = crate::gpu::pci_inventory::Bridge::EMPTY;
        self.cpu = cpu::CpuInfo::EMPTY;
        self.next_client_handle = 0xC1D0_0001;
        self.next_gpu_va = GPU_VA_BASE;
        self.vram_total = DEFAULT_VRAM_BYTES;
        self.vram_used = 0;
        self.resident_bytes = 0;
        self.registration = identity::Registration::EMPTY;
        self.clocks = None;
        self.wide_memory = None;
        self.base_private = None;
        self.process_policy = None;
    }

    /// Set once for the lifetime of a kernel owner, outside control dispatch.
    pub fn set_control_storage(&mut self, storage: ControlStorage) {
        self.control_storage = Some(storage);
    }

    /// Supply a standalone active identity for wire-only callers.
    /// The miniport uses register_gpu to preserve the full PCI key.
    pub fn set_gpu_id(&mut self, gpu_id: u32) {
        self.registration = identity::Registration::active(gpu_id);
    }

    /// Begin a new PCI registration before starting the device. Reusing an
    /// adapter context must never expose the previous GPU's status or UUID.
    pub fn register_gpu(&mut self, key: u64, first_address: u64) -> Result<(), NvStatus> {
        let next = identity::Registration::probe(key, first_address);
        // 14010fab0 checks for a duplicate before accepting a vacant
        // slot. This server represents the adapter's single local owner.
        if self.registration.id == next.id || next.id == u32::MAX {
            return Err(NvStatus(0x17));
        }
        self.registration = next;
        Ok(())
    }

    pub fn device_groups(&self) -> &groups::DeviceGroups {
        &self.registration.groups
    }
    pub fn device_groups_mut(&mut self) -> &mut groups::DeviceGroups {
        &mut self.registration.groups
    }

    /// Bind an object independently of the membership table and status
    /// record. The association is retried if the group arrives later.
    pub fn attach_instance(&mut self, instance: u32) {
        self.registration.attach(instance);
    }

    /// Publish the per-GPU classification only for the attached instance.
    /// Detach and replacement both discard it, including on startup failure.
    pub fn set_virtualization(&mut self, device: virtualization::Device) {
        if self.registration.attached() {
            self.registration.virtualization = Some(device);
        }
    }

    /// Update the residency total that `KMD_GET_VRAM_MEMORY_INFO` reports.
    pub fn set_resident_bytes(&mut self, bytes: u64) {
        self.resident_bytes = bytes;
    }

    /// An allocator is published only for the attached GPU. Its query
    /// runs separately for each dynamic field and owns its locking.
    pub fn set_heap_query(&mut self, query: Option<framebuffer::Query>) {
        if self.registration.attached() {
            self.registration.heap_query = query;
        }
    }

    pub fn set_gpu_properties(&mut self, properties: groups::GpuProperties) {
        self.registration.properties = properties;
    }

    pub fn attach_gpu(&mut self) {
        self.attach_instance(0);
    }

    pub fn detach_gpu(&mut self) {
        self.registration.detach();
    }

    pub fn complete_gpu_init(&mut self, status: NvStatus, uuid: [u8; 16]) {
        self.registration.complete(status, uuid);
    }

    pub fn unregister_gpu(&mut self) {
        self.drain_heap();
        self.registration.remove();
    }

    #[inline(never)]
    pub fn write_private(
        &self,
        identity: Option<ProbedIdentity>,
        adapter_id: u32,
        out: &mut [u8],
    ) -> Result<(), NvStatus> {
        self.write_private_with_runlist(
            identity,
            adapter_id,
            &runlist::Policy::new(crate::settings::Runlist::default()),
            out,
        )
    }

    #[inline(never)]
    pub fn write_private_with_runlist(
        &self,
        identity: Option<ProbedIdentity>,
        adapter_id: u32,
        policy: &runlist::Policy,
        out: &mut [u8],
    ) -> Result<(), NvStatus> {
        fill_umdriver_private_with_inventory(
            identity,
            adapter_id,
            self.gpu_id(),
            &self.cpu,
            &self.engines,
            self.system_memory_bytes,
            out,
        )?;
        self.host_bridge.write_private(out);
        policy.publish(out);
        // 621.01 VFIO. 275h and 2080014ah raw bytes occur exactly once
        // at this offset in the full 621.01 private reply.
        if out.len() == UMDRIVERPRIVATE_SIZE_621 {
            if let Some(uuid) = self.registration.uuid() {
                out[0x15cb..0x15db].copy_from_slice(uuid);
            }
        }
        if let Some(clocks) = self.clocks {
            clocks.write(out);
        }
        if let Some(wide_memory) = self.wide_memory {
            wide_memory.write(out);
        }
        if let Some(base_private) = self.base_private {
            base_private.write(out);
        }
        if let Some(process_policy) = self.process_policy {
            process_policy.write(out);
        }
        Ok(())
    }

    pub fn set_clock_telemetry(&mut self, clocks: Option<ClockTelemetry>) {
        self.clocks = clocks;
    }

    pub fn clock_telemetry(&self) -> Option<ClockTelemetry> {
        self.clocks
    }

    pub fn set_wide_memory(&mut self, wide_memory: Option<WideMemoryFields>) {
        self.wide_memory = wide_memory;
    }

    pub fn wide_memory(&self) -> Option<WideMemoryFields> {
        self.wide_memory
    }

    pub fn set_base_private(&mut self, base_private: Option<BasePrivateFields>) {
        self.base_private = base_private;
    }

    pub fn base_private(&self) -> Option<BasePrivateFields> {
        self.base_private
    }

    pub fn set_process_policy(&mut self, process_policy: Option<ProcessPolicy>) {
        self.process_policy = process_policy;
    }

    pub fn process_policy(&self) -> Option<ProcessPolicy> {
        self.process_policy
    }

    pub fn set_cpu_info(&mut self, cpu: cpu::CpuInfo) {
        self.cpu = cpu;
    }

    pub fn cpu_info(&self) -> &cpu::CpuInfo {
        &self.cpu
    }

    pub const fn gpu_id(&self) -> u32 {
        self.registration.id
    }

    /// Updates total usable VRAM reported by live GSP-RM `GspStaticConfigInfo::fb_length`.
    pub fn set_vram_total(&mut self, bytes: u64) {
        if bytes != 0 {
            self.vram_total = bytes;
        }
    }

    pub const fn vram_total(&self) -> u64 {
        self.vram_total
    }

    fn has_client(&self, h_client: u32) -> bool {
        h_client != 0 && self.clients.iter().any(|c| c.handle == h_client)
    }

    fn alloc_root(&mut self, requested: u32) -> Result<u32, NvStatus> {
        if self.has_client(requested) {
            return Err(NvStatus::STATE_IN_USE);
        }
        // Exhaustion must never invalidate another live client's references.
        let slot = self
            .clients
            .iter()
            .position(|c| c.handle == 0)
            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
        let mut handle = requested;
        if handle == 0 {
            loop {
                handle = self.next_client_handle;
                self.next_client_handle = self.next_client_handle.wrapping_add(1);
                if handle != 0 && !self.has_client(handle) {
                    break;
                }
            }
        }
        self.clients[slot] = RmClient { handle, counter: 0 };
        Ok(handle)
    }

    fn alloc_object(
        &mut self,
        h_root: u32,
        h_parent: u32,
        h_new: u32,
        class_id: u32,
    ) -> Result<u32, NvStatus> {
        self.allocate_with_input(h_root, h_parent, h_new, class_id, None)
    }

    fn allocate_with_input(
        &mut self,
        h_root: u32,
        h_parent: u32,
        mut h_new: u32,
        class_id: u32,
        input: Option<&[u8]>,
    ) -> Result<u32, NvStatus> {
        self.allocate_selected(h_root, h_parent, &mut h_new, class_id, input)
    }

    fn allocate_selected(
        &mut self,
        h_root: u32,
        h_parent: u32,
        h_new: &mut u32,
        class_id: u32,
        input: Option<&[u8]>,
    ) -> Result<u32, NvStatus> {
        if matches!(
            class_id,
            rm_class::NV01_ROOT | rm_class::NV01_ROOT_NON_PRIV | rm_class::NV01_ROOT_CLIENT
        ) {
            *h_new = self.alloc_root(*h_new)?;
            return Ok(*h_new);
        }
        if class_id == 0x70 {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        if class_id == 2 {
            let params = input.ok_or(NvStatus::INVALID_ARGUMENT)?;
            let status = self.context_allocation(h_root, h_parent, h_new, class_id, params);
            return if status == NvStatus::OK {
                Ok(*h_new)
            } else {
                Err(status)
            };
        }
        self.check_class(h_root, h_parent, *h_new, class_id)?;
        let index = self.insert_object(h_root, h_parent, *h_new, class_id)?;
        *h_new = self.objects[index].h_object;
        if class_id == rm_class::NV20_SUBDEVICE_0 {
            // 1402D7AB0. On the single-member path 1401842A0 takes
            // the first member, retaining the caller's ordinal. Handle
            // selection precedes construction. Exclude the new slot from
            // the allocating client's walk of existing children.
            let ordinal = input
                .and_then(|p| p.get(..4))
                .map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()));
            if ordinal >= 8 {
                self.release_object(index);
                return Err(NvStatus::INVALID_CLASS);
            }
            if self
                .subdevice(h_root, h_parent, ordinal, Some(index))
                .is_some()
            {
                self.release_object(index);
                return Err(NvStatus::INSUFFICIENT_RESOURCES);
            }
            self.objects[index].subdevice_index = ordinal;
        }
        if let Err(status) = self.register_channel_resource(index, input) {
            self.release_object(index);
            return Err(status);
        }
        self.finish_object(index)
    }

    #[cfg(test)]
    fn alloc_reference(
        &mut self,
        client: u32,
        parent: u32,
        handle: u32,
        class: u32,
    ) -> Result<u32, NvStatus> {
        let index = self.insert_object(client, parent, handle, class)?;
        self.finish_object(index)
    }

    // 14027adf0 initializes the ordinary client search interval. 14027ac80
    // advances even on collision. Only explicit requests use +78's range
    // exclusion set by the derived constructor at 1401cde99.
    fn select_handle(&mut self, client: u32, requested: u32) -> Result<u32, NvStatus> {
        let i = self
            .clients
            .iter()
            .position(|c| c.handle == client && client != 0)
            .ok_or(NvStatus::INVALID_CLIENT)?;
        if requested != 0 {
            if requested == client || (0xc9f0_0000..=0xc9f7_ffff).contains(&requested) {
                return Err(NvStatus::INVALID_OBJECT_HANDLE);
            }
            if self.has_object(client, requested) {
                return Err(NvStatus(0x19));
            }
            return Ok(requested);
        }
        // At most MAX_OBJECTS handles and the client's own handle are
        // occupied. One more distinct candidate must be free.
        const COUNT: u32 = 0x8_0000;
        const {
            assert!(MAX_OBJECTS + 2 <= COUNT as usize);
        }
        for _ in 0..MAX_OBJECTS + 2 {
            let cursor = self.clients[i].counter;
            self.clients[i].counter = cursor.wrapping_add(1);
            let handle = 0xcaf0_0000 + cursor % COUNT;
            if !self.has_object(client, handle) {
                return Ok(handle);
            }
        }
        Err(NvStatus::INSUFFICIENT_RESOURCES)
    }

    fn insert_object(
        &mut self,
        client: u32,
        parent: u32,
        object: u32,
        class: u32,
    ) -> Result<usize, NvStatus> {
        if !self.has_client(client) {
            return Err(NvStatus::INVALID_CLIENT);
        }
        // 1402c5d22 performs ordinary parent lookup before consuming a
        // candidate. The later zero substitution is after this lookup.
        let depth = if parent == client {
            1
        } else {
            self.objects[self.object_index(client, parent)?].depth + 1
        };
        let object = self.select_handle(client, object)?;
        let index = self
            .objects
            .iter()
            .position(|o| !o.in_use)
            .ok_or(NvStatus::INSUFFICIENT_RESOURCES)?;
        self.objects[index] = RmObjectEntry {
            in_use: true,
            depth,
            h_client: client,
            h_parent: parent,
            h_object: object,
            class_id: class,
            ..RmObjectEntry::empty()
        };
        Ok(index)
    }

    // The stock check occurs after construction. Unwind the new object's
    // own reference without disturbing existing children of a sibling.
    fn finish_object(&mut self, index: usize) -> Result<u32, NvStatus> {
        if self.objects[index].depth >= 7 {
            self.release_object(index);
            return Err(NvStatus(0x16));
        }
        Ok(self.objects[index].h_object)
    }

    fn release_object(&mut self, index: usize) {
        self.release_memory(index);
        if let Some(r) = self.objects[index].va {
            // Device +1A8 remains populated through release (1408491B0).
            self.spaces.release(r);
        }
        self.objects[index] = RmObjectEntry::empty();
    }

    #[inline(never)]
    fn free_object(&mut self, h_root: u32, h_object: u32) -> NvStatus {
        if !self.has_client(h_root) {
            return NvStatus::INVALID_CLIENT;
        }
        if h_object != h_root && !self.has_object(h_root, h_object) {
            return NvStatus::OBJECT_NOT_FOUND;
        }
        // 14026f8e0 collects children before the requested reference. Walk
        // back through parents instead of recursing on the kernel stack.
        // insert_object requires a live parent and a unique handle.
        let mut handle = h_object;
        loop {
            if let Some(child) = self
                .objects
                .iter()
                .find(|o| o.in_use && o.h_client == h_root && o.h_parent == handle)
            {
                handle = child.h_object;
                continue;
            }
            if handle == h_root {
                for c in &mut self.clients {
                    if c.handle == h_root {
                        *c = RmClient::EMPTY;
                        break;
                    }
                }
                break;
            }
            let Ok(index) = self.object_index(h_root, handle) else {
                return NvStatus::OBJECT_NOT_FOUND;
            };
            let parent = self.objects[index].h_parent;
            self.release_object(index);
            if handle == h_object {
                break;
            }
            handle = parent;
        }
        NvStatus::OK
    }

    fn dup_object(&mut self, dup: &mut RmDupObject) -> NvStatus {
        if !self.has_client(dup.h_client) || !self.has_client(dup.h_client_src) {
            return NvStatus::INVALID_CLIENT;
        }
        let Ok(src) = self.object_index(dup.h_client_src, dup.h_object_src) else {
            return NvStatus::OBJECT_NOT_FOUND;
        };
        if !self.has_object(dup.h_client, dup.h_parent) {
            return NvStatus::OBJECT_NOT_FOUND;
        }
        let class = self.objects[src].class_id;
        if class == rm_class::FERMI_VASPACE_A {
            if let Err(e) = self.device_index(dup.h_client, dup.h_parent) {
                return e;
            }
            if self.objects[src].va.is_none() {
                return NvStatus::INVALID_ARGUMENT;
            }
        }
        let dst = match self.insert_object(dup.h_client, dup.h_parent, dup.h_object, class) {
            Ok(dst) => dst,
            Err(e) => return e,
        };
        // 1405659ba retains the source VA independently of the source
        // handle. The destination can subsequently outlive the source.
        if let Some(r) = self.objects[src].va {
            match self.spaces.retain(r) {
                Ok(r) => self.objects[dst].va = Some(r),
                Err(e) => {
                    self.release_object(dst);
                    return e;
                }
            }
        }
        self.objects[dst].memory = self.objects[src].memory;
        self.objects[dst].device = self.objects[src].device;
        match self.finish_object(dst) {
            Ok(h) => {
                dup.h_object = h;
                NvStatus::OK
            }
            Err(e) => e,
        }
    }

    fn has_object(&self, h_client: u32, h_object: u32) -> bool {
        h_object == h_client
            || self
                .objects
                .iter()
                .any(|o| o.in_use && o.h_client == h_client && o.h_object == h_object)
    }

    fn handle_control(&self, ctrl: &RmControl) -> NvStatus {
        if !self.has_client(ctrl.h_client) {
            return NvStatus::INVALID_CLIENT;
        }
        if !self.has_object(ctrl.h_client, ctrl.h_object) {
            return NvStatus::OBJECT_NOT_FOUND;
        }
        NvStatus::NOT_SUPPORTED
    }

    #[inline(never)]
    fn handle_kmd_adapter_info(
        &self,
        identity: Option<ProbedIdentity>,
        payload: &mut [u8],
    ) -> Result<(), NvStatus> {
        if payload.len() != KmdAdapterInfo::SIZE {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        // Live-verified [O] on RTX 5090 stock 621.01:
        // +0x00 = decimal driver version (e.g. 62147 = 621.47 * 100)
        // +0x10 = ASCII branch string ("r620_97-3\0")
        // +0x50 = ASCII product name ("NVIDIA GeForce RTX 5090\0")
        payload.fill(0);
        payload[0x00..0x04].copy_from_slice(&62147u32.to_le_bytes());
        const BRANCH: &[u8] = b"r620_97-3\0";
        payload[0x10..0x10 + BRANCH.len()].copy_from_slice(BRANCH);
        let name: &[u8] = match identity.map(|id| id.arch_family) {
            Some(crate::gpu::chip_arch::ArchFamily::Volta) => b"NVIDIA Tesla V100-SXM2-32GB\0",
            Some(crate::gpu::chip_arch::ArchFamily::Hopper) => b"NVIDIA H100\0",
            Some(crate::gpu::chip_arch::ArchFamily::Ada) => b"NVIDIA GeForce RTX 4090\0",
            _ => b"NVIDIA GeForce RTX 5090\0",
        };
        let n = name.len().min(64);
        payload[0x50..0x50 + n].copy_from_slice(&name[..n]);
        Ok(())
    }

    // The wire-only server has no Windows pool. The miniport uses
    // rm_pool::initialize on zeroed storage and installs its own provider.
    #[inline(never)]
    fn standalone_storage(size: usize, visit: &mut dyn FnMut(&mut [u8]) -> NvStatus) -> NvStatus {
        if size == 0x404 {
            visit(&mut [0; 0x404])
        } else {
            identity::local_storage(size, visit)
        }
    }

    #[inline(never)]
    fn heap_info(&mut self, identity: Option<ProbedIdentity>, b: &mut memory::Packet) -> NvStatus {
        let Some(storage) = self.control_storage else {
            return NvStatus(0x51);
        };
        storage(0x404, &mut |raw| {
            let Ok(buffer) = raw.try_into() else {
                return NvStatus(0x51);
            };
            memory::info(b, buffer, |request| match request {
                memory::Info::Control {
                    client,
                    object,
                    command,
                    parameters,
                } => self.dispatch_control_params(identity, client, object, command, parameters),
                memory::Info::Temporary {
                    client,
                    device,
                    handle,
                } => match self.alloc_object(client, device, 0, rm_class::NV20_SUBDEVICE_0) {
                    Ok(h) => {
                        *handle = h;
                        NvStatus::OK
                    }
                    Err(status) => status,
                },
                memory::Info::Release { client, handle } => self.free_object(client, handle),
            })
        })
    }

    // 1402DB180 resolves the supplied reference before checking which
    // property to return. Selector one writes only the low DWORD.
    fn object_property(&self, client: u32, data: &mut [u8]) -> NvStatus {
        let object = u32::from_le_bytes(data[..4].try_into().unwrap());
        let (parent, class) = if object == client {
            (0, rm_class::NV01_ROOT_CLIENT)
        } else {
            match self.object_index(client, object) {
                Ok(i) => (self.objects[i].h_parent, self.objects[i].class_id),
                Err(s) => return s,
            }
        };
        match u32::from_le_bytes(data[4..8].try_into().unwrap()) {
            1 => data[8..12].copy_from_slice(&parent.to_le_bytes()),
            2 => data[8..16].copy_from_slice(&u64::from(class).to_le_bytes()),
            _ => return NvStatus::INVALID_ARGUMENT,
        }
        NvStatus::OK
    }

    fn subdevice(
        &self,
        client: u32,
        device: u32,
        ordinal: u32,
        constructing: Option<usize>,
    ) -> Option<&RmObjectEntry> {
        self.objects.iter().enumerate().find_map(|(i, o)| {
            (Some(i) != constructing
                && o.in_use
                && o.h_client == client
                && o.h_parent == device
                && o.class_id == rm_class::NV20_SUBDEVICE_0
                && o.subdevice_index == ordinal)
                .then_some(o)
        })
    }

    // 140428F40 and 1402D87F0, single physical member. Only a child
    // of this particular Device can be borrowed for the control.
    fn get_subdevice(&self, client: u32, device: u32, data: &mut [u8]) -> NvStatus {
        if !self.objects.iter().any(|o| {
            o.in_use
                && o.h_client == client
                && o.h_object == device
                && o.class_id == rm_class::NV01_DEVICE_0
        }) {
            return NvStatus::INVALID_ARGUMENT;
        }
        let ordinal = u32::from_le_bytes(data[..4].try_into().unwrap());
        let Some(sub) = self.subdevice(client, device, ordinal, None) else {
            return NvStatus::OBJECT_NOT_FOUND;
        };
        data[4..8].copy_from_slice(&sub.h_object.to_le_bytes());
        NvStatus::OK
    }

    #[inline(never)]
    fn handle_vid_heap_control(
        &mut self,
        identity: Option<ProbedIdentity>,
        payload: &mut [u8],
    ) -> Result<(), NvStatus> {
        if payload.len() != RmVidHeapControl::SIZE {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let request: &mut memory::Packet =
            payload.try_into().map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        self.heap_request(identity, request, self.heap_source());
        Ok(())
    }

    fn heap_request(
        &mut self,
        identity: Option<ProbedIdentity>,
        request: &mut memory::Packet,
        source: Option<(u32, memory::objects::Constructor)>,
    ) -> NvStatus {
        let status = match memory::operation(request) {
            Err(status) => status,
            Ok(2) => memory::allocate(request, |allocation| {
                self.heap_allocation(allocation, source)
            }),
            Ok(3) => memory::free(request, |client, handle| self.free_object(client, handle)),
            Ok(5) => self.heap_info(identity, request),
            Ok(_) => NvStatus::NOT_SUPPORTED,
        };
        request[0x14..0x18].copy_from_slice(&status.0.to_le_bytes());
        status
    }

    #[inline(never)]
    fn handle_i2c_access(&self, payload: &mut [u8]) -> Result<(), NvStatus> {
        let mut req = RmI2cAccess::decode(payload).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        req.status = if !self.has_client(req.h_client) {
            NvStatus::INVALID_CLIENT.0
        } else {
            NvStatus::NOT_SUPPORTED.0
        };
        req.encode(payload)
            .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        Ok(())
    }

    #[inline(never)]
    fn handle_alloc_inline(
        &mut self,
        identity: Option<ProbedIdentity>,
        payload: &mut [u8],
        format: packet::Inline,
    ) -> Result<NvStatus, NvStatus> {
        let h = RmAllocInlineHeader::decode(&payload[..RmAllocInlineHeader::SIZE])
            .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        let params = &mut payload[format.parameters..];
        let result = if h.class == 0x70 {
            let mut selected = h.h_new;
            let status = self.virtual_allocation(h.h_root, h.h_parent, &mut selected, params);
            if status == NvStatus::OK {
                Ok(selected)
            } else {
                Err(status)
            }
        } else if capabilities::gb202(identity)
            && matches!(h.class, rm_class::NV01_DEVICE_0 | rm_class::FERMI_VASPACE_A)
        {
            self.alloc_va_object(h.h_root, h.h_parent, h.h_new, h.class, params)
        } else {
            self.allocate_with_input(
                h.h_root,
                h.h_parent,
                h.h_new,
                h.class,
                capabilities::gb202(identity).then_some(params),
            )
        };
        // 1418c4af6..4bb7 preserves hRoot and hParent, including zeros.
        // The status location moves in the extended form. Never overwrite
        // its marker, requested rights or the optional four-byte prefix.
        let status = match result {
            Ok(handle) => {
                if h.class == rm_class::NV01_ROOT_CLIENT && params.len() >= 4 {
                    params[..4].copy_from_slice(&handle.to_le_bytes());
                }
                if h.h_new == 0 || h.class == rm_class::NV01_ROOT_CLIENT {
                    payload[8..12].copy_from_slice(&handle.to_le_bytes());
                }
                NvStatus::OK
            }
            Err(status) => status,
        };
        payload[format.status..format.status + 4].copy_from_slice(&status.0.to_le_bytes());
        Ok(status)
    }

    /// Dispatches one RM control command (`NVOS54` or inline) against a caller-marshaled parameter
    /// slice after validating `(h_client, h_object)`.
    #[inline(never)]
    pub fn dispatch_control_params(
        &mut self,
        identity: Option<ProbedIdentity>,
        h_client: u32,
        h_object: u32,
        cmd: u32,
        params: &mut [u8],
    ) -> NvStatus {
        if h_client != 0 && !self.has_client(h_client) {
            return NvStatus::INVALID_CLIENT;
        }
        if h_client != 0 && !self.has_object(h_client, h_object) {
            return NvStatus::OBJECT_NOT_FOUND;
        }
        if cmd == controls::cmd::NV2080_CTRL_CMD_FB_GET_INFO_V2
            && capabilities::gb202(identity)
            && self.registration.attached()
        {
            if let Some(query) = self.registration.heap_query {
                return controls::indexed_gb202(
                    cmd,
                    self.gpu_id(),
                    params,
                    Some((query, h_client, h_object)),
                );
            }
        }
        if h_client != 0 && capabilities::gb202(identity) {
            match (cmd, params.len()) {
                (memory::legacy::BIND, 4) => {
                    return self.bind_context(
                        h_client,
                        h_object,
                        u32::from_le_bytes(params[..4].try_into().unwrap()),
                    )
                }
                (0xd02, 16) if h_object == h_client => {
                    return self.object_property(h_client, params)
                }
                (0x800293, 8) => return self.get_subdevice(h_client, h_object, params),
                _ => {}
            }
        }
        if matches!(
            cmd,
            controls::cmd::NV0080_CTRL_CMD_DMA_ADV_SCHED_GET_VA_CAPS
                | controls::cmd::NV0080_CTRL_CMD_DMA_GET_CAPS
        ) {
            // A KMT escape with no client names the miniport's private Device
            // (seed ff020000h, 14197f032: flags 38h, base 0, no page selector).
            // Its objects are not in this table and its implicit space reports
            // the default lower bound and page.
            if h_client == 0 {
                return dma::control(identity, cmd, params, None);
            }
            return dma::control(identity, cmd, params, Some((self, h_client, h_object)));
        }
        if cmd == channel::GET_CLASS_ENGINE_ID && capabilities::gb202(identity) {
            return self.channel_binding(h_client, h_object, params);
        }
        if cmd == controls::cmd::NV2080_CTRL_CMD_GPU_GET_ENGINES_V2 {
            return self.engines.write(params);
        }
        if cmd == controls::cmd::NV0000_CTRL_CMD_SYSTEM_GET_CPU_INFO {
            return self.cpu.write_control(params);
        }
        controls::dispatch_registered(
            identity,
            &self.registration,
            self.control_storage,
            cmd,
            params,
        )
    }

    #[inline(never)]
    fn handle_control_inline(
        &mut self,
        identity: Option<ProbedIdentity>,
        payload: &mut [u8],
    ) -> Result<(), NvStatus> {
        if payload.len() < RmControlInlineHeader::SIZE {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let mut hdr = RmControlInlineHeader::decode(&payload[..RmControlInlineHeader::SIZE])
            .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        let need = RmControlInlineHeader::SIZE
            .checked_add(hdr.params_size as usize)
            .ok_or(NvStatus::INVALID_ARGUMENT)?;
        if need > payload.len() {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let inline_params = &mut payload[RmControlInlineHeader::SIZE..need];
        hdr.status = self
            .dispatch_control_params(identity, hdr.h_client, hdr.h_object, hdr.cmd, inline_params)
            .0;
        hdr.encode(&mut payload[..RmControlInlineHeader::SIZE])
            .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        Ok(())
    }

    #[inline(never)]
    fn handle_kmd_or_common_escape(
        &mut self,
        escape_id: u32,
        identity: Option<ProbedIdentity>,
        payload: &mut [u8],
    ) -> Result<(), NvStatus> {
        let chip_id = identity.map_or(0x1b2, |id| id.boot_id.chip_id);
        match escape_id {
            esc_id::KMD_GET_VRAM_MEMORY_INFO => {
                if payload.len() < KmdVramMemoryInfo::SIZE {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                // Live-verified [O] on RTX 5090 stock 621.01 (KiB counters):
                let total_kb = (self.vram_total >> 10) as u32;
                let reserved_kb = 420u32 * 1024;
                let usable_kb = total_kb.saturating_sub(reserved_kb);
                // 621.47 1418cb608..1418cb62a: usable minus the resident WDDM allocations.
                // RM heap objects are not part of it.
                let used_kb = u32::try_from(self.resident_bytes >> 10).unwrap_or(u32::MAX);
                let free_kb = usable_kb.saturating_sub(used_kb);
                let mem = KmdVramMemoryInfo {
                    total_vram_kb: total_kb,
                    usable_vram_kb: usable_kb,
                    free_vram_kb: free_kb,
                    reserved0: 0,
                    shared_sysmem_kb: 8 * 1024 * 1024, // 8 GiB baseline shared sysmem
                    reserved1: [0; 4],
                };
                mem.encode(&mut payload[..KmdVramMemoryInfo::SIZE])
                    .map_err(|_| NvStatus::INVALID_ARGUMENT)
            }
            esc_id::KMD_QUERY_FEATURE_MASK => {
                if payload.len() < 4 {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                payload[0..4]
                    .copy_from_slice(&controls::SYSTEM_FEATURES_UNLOCKED_MASK.to_le_bytes());
                Ok(())
            }
            esc_id::KMD_GET_REGISTRY_DWORD => {
                // `0x0100_0077` (0x3c B, NVDX) maps the GPU USERMODE PTIMER MMIO page into
                // user-mode VA at `buf+0x34..0x3c` (`payload[4..12]`). Returning NOT_SUPPORTED
                // cleanly triggers `nvwgf2umx`'s NULL-safe fallback instead of dereferencing
                // an invalid pointer at `+0x400`/`+0x410` during `ExecuteCommandLists`.
                if payload.len() >= 12 {
                    payload[4..12].fill(0);
                }
                Ok(())
            }
            esc_id::KMD_QUERY_REBAR_STATE | esc_id::KMD_QUERY_WDDM_CAPS => {
                if payload.len() < 4 {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                payload[0..4].copy_from_slice(&1u32.to_le_bytes());
                Ok(())
            }
            esc_id::KMD_QUERY_NVENC_CAPS => {
                if payload.len() < 4 {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                payload[0..4].copy_from_slice(&controls::NVENC_SESSIONS_UNLIMITED.to_le_bytes());
                Ok(())
            }
            esc_id::KMD_QUERY_TCC_MODE | esc_id::KMD_NVML_QUERY_POWER_STATE => {
                payload.fill(0);
                if !payload.is_empty() {
                    payload[0] = 1; // D0 / WDDM active
                }
                Ok(())
            }
            esc_id::KMD_CUDA_INIT_ADAPTER
            | esc_id::KMD_CUDA_QUERY_GPU_VA_CAPS
            | esc_id::KMD_CUDA_FREE_SYNC_OBJ
            | esc_id::KMD_CUDA_SET_CONTEXT_ATTR
            | esc_id::KMD_CUDA_QUERY_ENGINE_CAPS
            | esc_id::KMD_CUDA_RESERVE_VA
            | esc_id::KMD_CUDA_BATCH_MAP_OP
            | esc_id::KMD_CUDA_GET_STATIC_TOPOLOGY
            | esc_id::KMD_CUDA_REGISTER_RESOURCE
            | esc_id::KMD_CUDA_UNREGISTER_RESOURCE
            | esc_id::KMD_CUDA_ACQUIRE_CONTEXT
            | esc_id::KMD_CUDA_RELEASE_CONTEXT
            | esc_id::COMMON_QUERY_EVENT_STATE => {
                if payload.len() >= 4 {
                    payload[0..4].copy_from_slice(&1u32.to_le_bytes());
                }
                Ok(())
            }
            esc_id::KMD_CUDA_GET_API_VERSION => {
                if payload.len() < 4 {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                payload[0..4].copy_from_slice(&12080u32.to_le_bytes()); // CUDA 12.8
                Ok(())
            }
            esc_id::KMD_CUDA_ALLOC_SYNC_OBJ => {
                if payload.len() < KmdCudaSyncObj::SIZE {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                let va = self.next_gpu_va;
                self.next_gpu_va = self.next_gpu_va.wrapping_add(0x1000);
                let sync = KmdCudaSyncObj {
                    sync_handle: 0x5100_0001,
                    flags: 1,
                    fence_gpu_va: va,
                    initial_value: 0,
                };
                sync.encode(&mut payload[..KmdCudaSyncObj::SIZE])
                    .map_err(|_| NvStatus::INVALID_ARGUMENT)
            }
            esc_id::KMD_CUDA_GET_P2P_CAPS => {
                if payload.len() < KmdCudaP2pCaps::SIZE {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                let mut req = KmdCudaP2pCaps::decode(&payload[..KmdCudaP2pCaps::SIZE])
                    .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
                req.p2p_caps_mask = controls::P2P_CAPS_UNLOCKED_MASK;
                req.encode(&mut payload[..KmdCudaP2pCaps::SIZE])
                    .map_err(|_| NvStatus::INVALID_ARGUMENT)
            }
            esc_id::KMD_NVML_GET_TELEMETRY => {
                if payload.len() < KmdNvmlTelemetry::SIZE {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                let tel = KmdNvmlTelemetry {
                    temp_c: 38,
                    power_mw: 42_000,
                    fan_pct: 30,
                    sm_clock_mhz: if chip_id == 0x1b2 { 2407 } else { 1530 },
                    mem_clock_mhz: if chip_id == 0x1b2 { 14000 } else { 877 },
                    power_limit_mw: if chip_id == 0x1b2 { 575_000 } else { 300_000 },
                    pcie_gen: if chip_id == 0x1b2 { 5 } else { 3 },
                    pcie_width: 16,
                    vram_used_mb: (self.vram_used >> 20) as u32,
                    vram_total_mb: (self.vram_total >> 20) as u32,
                    pstate: 0,
                    ecc_errors: 0,
                    reserved: [0; 6],
                };
                tel.encode(&mut payload[..KmdNvmlTelemetry::SIZE])
                    .map_err(|_| NvStatus::INVALID_ARGUMENT)
            }
            esc_id::KMD_NVML_GET_UTILIZATION => {
                if payload.len() < KmdNvmlUtilization::SIZE {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                let util = KmdNvmlUtilization {
                    gpu_pct: 1,
                    mem_pct: 0,
                    enc_pct: 0,
                    dec_pct: 0,
                    nvenc_sessions_max: controls::NVENC_SESSIONS_UNLIMITED,
                    status: NvStatus::OK.0,
                    reserved: [0; 2],
                };
                util.encode(&mut payload[..KmdNvmlUtilization::SIZE])
                    .map_err(|_| NvStatus::INVALID_ARGUMENT)
            }
            esc_id::COMMON_GET_PROCESS_ADAPTER_INFO => {
                if payload.len() < CommonProcessAdapterInfo::SIZE {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                let info = CommonProcessAdapterInfo {
                    adapter_id: 1,
                    gpu_id: self.gpu_id(),
                    chip_id,
                    wddm_version: 0x3300,
                    flags: controls::SYSTEM_FEATURES_UNLOCKED_MASK,
                    reserved: [0; 38],
                };
                info.encode(&mut payload[..CommonProcessAdapterInfo::SIZE])
                    .map_err(|_| NvStatus::INVALID_ARGUMENT)
            }
            esc_id::KMD_QUERY_REGISTRY => {
                // `nvoglv64.dll` (`0x240` B, min `0x140` B) queries optional driver registry
                // overrides; leave the output value zeroed so the UMD uses clean defaults.
                if payload.len() < 0x110 {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                Ok(())
            }
            esc_id::KMD_GET_DEVICE_CONTEXT_HANDLE => {
                // `nvoglv64.dll` (`0x180a6755f` / `0x180a6c06a`, `0x38` B = `0x30` hdr + `8` B)
                // reads the 64-bit KMD device/context handle from payload `+0x00..+0x08`.
                if payload.len() < 8 {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                let cookie = 0x0000_0001_0000_0000u64 | u64::from(self.next_client_handle);
                self.next_client_handle = self.next_client_handle.wrapping_add(1).max(0xc100_0001);
                payload[0..8].copy_from_slice(&cookie.to_le_bytes());
                Ok(())
            }
            // 0x0100_000f: KMD_GET_NODE_LIST (0x31c B total, 0x2ec B payload, used by `nvcuvid.dll` +0x6a6f).
            // Layout: payload[i*24..] = { engine_type: u32, reserved: u32, flags: u32, ... }, payload[0x2e8..0x2ec] = node_count.
            0x0100_000f => {
                if payload.len() >= 0x2ec {
                    // 1=3D/GR0, 11=CE/Copy, 19..21=NVENC0..2, 26/31=NVDEC0..1, 22=OFA0
                    const NODE_TYPES: [u32; 8] = [1, 11, 19, 20, 21, 26, 31, 22];
                    payload[..0x2ec].fill(0);
                    for (i, &etype) in NODE_TYPES.iter().enumerate() {
                        let off = i * 24;
                        payload[off..off + 4].copy_from_slice(&etype.to_le_bytes());
                        payload[off + 8..off + 12].copy_from_slice(&1u32.to_le_bytes());
                    }
                    payload[0x2e8..0x2ec].copy_from_slice(&(NODE_TYPES.len() as u32).to_le_bytes());
                }
                Ok(())
            }
            // 0x0100_0128: KMD_NVENC_QUERY_UNLIMITED_SESSIONS (0x31 B, 1-byte bool at +0x30).
            // Always return 1 (unlocked: bypasses GeForce consumer concurrent NVENC session cap).
            0x0100_0128 => {
                if !payload.is_empty() {
                    payload[0] = 1;
                }
                Ok(())
            }
            // 0x0100_0119: KMD_NVENC_SESSION_RESERVE (0x38 B) / 0x0100_013f: KMD_NVENC_SESSION_RELEASE (0x44 B)
            // / 0x0100_0089: KMD_VIDEO_CTX_INIT (0x34 B).
            0x0100_0119 => {
                if payload.len() >= 4 {
                    payload[0..4].copy_from_slice(&1u32.to_le_bytes());
                }
                Ok(())
            }
            0x0100_013f | 0x0100_0089 => Ok(()),
            // 0x0100_0021: KMD_QUERY_RESET_COUNT (0x38 B, 8-byte payload {is_lost=0, reset_count=0}).
            0x0100_0021 | 0x0100_007c | 0x0100_0088 => {
                payload.fill(0);
                Ok(())
            }
            esc_id::KMD_QUERY_CAPS_69
            | esc_id::KMD_QUERY_GL_CAPS_A7
            | esc_id::KMD_QUERY_GL_CAPS_124 => {
                if payload.len() < 0x10 {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                Ok(())
            }
            esc_id::KMD_QUERY_GL_FEATURE => {
                if payload.len() < 0x78 {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                Ok(())
            }
            esc_id::KMD_CUDA_QUERY_UVA_RANGE => {
                // `nvcuda64.dll` (`0x1804c5b75` / `0x1804df83e`, `0x45` B = `0x30` hdr + 21 B):
                // payload[0] = valid (1), payload[5..13] = va_start, payload[13..21] = va_end.
                if payload.len() < 0x15 {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                payload.fill(0);
                payload[0] = 1;
                payload[5..13].copy_from_slice(&0x0000_0100_0000_0000u64.to_le_bytes());
                payload[13..21].copy_from_slice(&0x0000_7000_0000_0000u64.to_le_bytes());
                Ok(())
            }
            esc_id::KMD_CUDA_QUERY_VA_162 => {
                // `nvcuda64.dll` (`0x1804c70a3`, `0x50` B = `0x30` hdr + `0x20` B):
                // writes 64-bit GPU VA/handle to payload[0x18..0x20].
                if payload.len() < 0x20 {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                let va = self.next_gpu_va;
                self.next_gpu_va = self.next_gpu_va.wrapping_add(0x0020_0000);
                payload[0x18..0x20].copy_from_slice(&va.to_le_bytes());
                Ok(())
            }
            esc_id::KMD_CUDA_QUERY_CTX_ID => {
                if payload.len() < 4 {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                payload[0..4].copy_from_slice(&1u32.to_le_bytes());
                Ok(())
            }
            esc_id::KMD_D3D_SET_CTX_PROP
            | esc_id::KMD_D3D_QUERY_152
            | esc_id::KMD_D3D_QUERY_06B => {
                if payload.len() < 0x0c {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                Ok(())
            }
            esc_id::KMD_CUDA_SET_CTX_PARAM => {
                if payload.len() < 4 {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                Ok(())
            }
            esc_id::COMMON_QUERY_CONTEXT_CHANNEL => {
                // `nvdxgdmal64.dll` (`0x7d` B, `0x18000acdf`): returns channel/context ID at `+0x34`
                // (`payload[0x04..0x08]`) and 64-bit notifier/handle token at `+0x50` (`payload[0x20..0x28]`).
                if payload.len() < 0x28 {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                payload[0x04..0x08].copy_from_slice(&1u32.to_le_bytes());
                payload[0x20..0x28].copy_from_slice(&0u64.to_le_bytes());
                // Command/DMA buffer size in bytes at +0x6c (payload[0x3c..0x40]), checked >= 0x100 by nvwgf2umx.
                if payload.len() >= 0x40 {
                    payload[0x3c..0x40].copy_from_slice(&0x10000u32.to_le_bytes());
                }
                if payload.len() >= 0x44 {
                    payload[0x40..0x44].copy_from_slice(&0x4000u32.to_le_bytes());
                }
                Ok(())
            }
            esc_id::COMMON_DRS_QUERY => {
                // `nvoglv64.dll` (`0xac` B, `"NVDX"`): optional DRS/profile setting query.
                if payload.len() < 0x7c {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                Ok(())
            }
            _ => Err(NvStatus::NOT_SUPPORTED),
        }
    }

    #[inline(never)]
    fn handle_share(&self, payload: &mut [u8]) -> Result<(), NvStatus> {
        let mut req = RmShare::decode(payload).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        req.status = if !self.has_client(req.h_client) {
            NvStatus::INVALID_CLIENT.0
        } else if !self.has_object(req.h_client, req.h_object) {
            NvStatus::OBJECT_NOT_FOUND.0
        } else {
            NvStatus::OK.0
        };
        req.encode(payload)
            .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        Ok(())
    }

    /// Dispatches an REA-verified 48-byte `NvlEscapeHeader` packet in-place.
    pub fn dispatch_nvl_escape(
        &mut self,
        identity: Option<ProbedIdentity>,
        buf: &mut [u8],
    ) -> Result<usize, NvStatus> {
        self.dispatch_nvl_mode(identity, buf, 1)
    }

    // Raw packets have no DXGKARG_ESCAPE. The WDK entry points check
    // caller handles before entering pointer or GSP paths.
    fn dispatch_nvl_mode(
        &mut self,
        identity: Option<ProbedIdentity>,
        buf: &mut [u8],
        mode: i8,
    ) -> Result<usize, NvStatus> {
        let (hdr, format) = packet::prepare(buf, mode, None)?;
        let total_size = buf.len();
        let mut alloc_failed = false;
        let payload = &mut buf[NVL_ESC_HEADER_BYTES..];
        match hdr.escape_id {
            esc_id::KMD_QUERY_RECOVERY_STATS => return self.recovery.query(self.gpu_id(), buf),
            esc_id::KMD_ADAPTER_INFO => self.handle_kmd_adapter_info(identity, payload)?,
            esc_id::KMD_GET_REGISTRY_DWORD => {
                if payload.len() < 12 {
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                if hdr.client_signature == 0x4E56_4458 || hdr.client_signature == 0x4E56_474C {
                    // `nvwgf2umx` ("NVDX") uses `0x0100_0077` to map USERMODE PTIMER MMIO
                    // at `buf+0x34..0x3c` (`payload[4..12]`); returning NULL triggers its clean
                    // fallback in `ExecuteCommandLists`.
                    payload[4..12].fill(0);
                } else {
                    // `nvcuda64` ("NV**") expects non-zero status/value at `payload[4..8]`.
                    payload[4..8].copy_from_slice(&1u32.to_le_bytes());
                    payload[8..12].copy_from_slice(&NvStatus::OK.0.to_le_bytes());
                }
            }
            0x0100_000f => {
                if payload.len() >= 0x2ec {
                    const NODE_TYPES: [u32; 8] = [1, 11, 19, 20, 21, 26, 31, 22];
                    payload[..0x2ec].fill(0);
                    for (i, &etype) in NODE_TYPES.iter().enumerate() {
                        let off = i * 24;
                        payload[off..off + 4].copy_from_slice(&etype.to_le_bytes());
                        payload[off + 8..off + 12].copy_from_slice(&1u32.to_le_bytes());
                    }
                    payload[0x2e8..0x2ec].copy_from_slice(&(NODE_TYPES.len() as u32).to_le_bytes());
                }
            }
            0x0100_0128 => {
                if !payload.is_empty() {
                    payload[0] = 1;
                }
            }
            0x0100_0119 => {
                if payload.len() >= 4 {
                    payload[0..4].copy_from_slice(&1u32.to_le_bytes());
                }
            }
            0x0100_013f | 0x0100_0089 => {}
            0x0100_0021 | 0x0100_007c | 0x0100_0088 => {
                payload.fill(0);
            }
            esc_id::KMD_QUERY_REGISTRY
            | esc_id::KMD_GET_DRIVER_VERSION
            | esc_id::KMD_QUERY_FEATURE_MASK
            | esc_id::KMD_GET_DEVICE_CONTEXT_HANDLE
            | esc_id::KMD_QUERY_CAPS_69
            | esc_id::KMD_QUERY_GL_CAPS_A7
            | esc_id::KMD_QUERY_GL_CAPS_124
            | esc_id::KMD_QUERY_GL_FEATURE
            | esc_id::KMD_QUERY_REBAR_STATE
            | esc_id::KMD_D3D_SET_CTX_PROP
            | esc_id::KMD_D3D_QUERY_152
            | esc_id::KMD_D3D_QUERY_06B
            | esc_id::KMD_QUERY_NVENC_CAPS
            | esc_id::KMD_CUDA_QUERY_UVA_RANGE
            | esc_id::KMD_QUERY_WDDM_CAPS
            | esc_id::KMD_QUERY_TCC_MODE
            | esc_id::KMD_CUDA_INIT_ADAPTER
            | esc_id::KMD_CUDA_QUERY_GPU_VA_CAPS
            | esc_id::KMD_CUDA_ALLOC_SYNC_OBJ
            | esc_id::KMD_CUDA_FREE_SYNC_OBJ
            | esc_id::KMD_CUDA_SET_CONTEXT_ATTR
            | esc_id::KMD_CUDA_QUERY_ENGINE_CAPS
            | esc_id::KMD_CUDA_RESERVE_VA
            | esc_id::KMD_CUDA_BATCH_MAP_OP
            | esc_id::KMD_CUDA_GET_API_VERSION
            | esc_id::KMD_CUDA_QUERY_VA_162
            | esc_id::KMD_CUDA_GET_STATIC_TOPOLOGY
            | esc_id::KMD_CUDA_REGISTER_RESOURCE
            | esc_id::KMD_CUDA_UNREGISTER_RESOURCE
            | esc_id::KMD_CUDA_GET_P2P_CAPS
            | esc_id::KMD_CUDA_ACQUIRE_CONTEXT
            | esc_id::KMD_CUDA_RELEASE_CONTEXT
            | esc_id::KMD_CUDA_QUERY_CTX_ID
            | esc_id::KMD_CUDA_SET_CTX_PARAM
            | esc_id::KMD_NVML_QUERY_POWER_STATE
            | esc_id::KMD_NVML_GET_TELEMETRY
            | esc_id::KMD_NVML_GET_UTILIZATION
            | esc_id::COMMON_QUERY_CONTEXT_CHANNEL
            | esc_id::COMMON_DRS_QUERY
            | esc_id::COMMON_QUERY_EVENT_STATE
            | esc_id::COMMON_GET_PROCESS_ADAPTER_INFO => {
                self.handle_kmd_or_common_escape(hdr.escape_id, identity, payload)?
            }
            esc_id::RM_ALLOC_NVOS21 => {
                // `nvcuda64.dll` sends 32B `RmAlloc21` (NVOS21), while `621.01` `nvml.dll`
                // sends 48B `RmAlloc` (NVOS64 layout) under the same `0x05000003` opcode.
                if payload.len() == RmAlloc::SIZE {
                    let mut req =
                        RmAlloc::decode(payload).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
                    match self.alloc_object(req.h_root, req.h_parent, req.h_new, req.class) {
                        Ok(h) => {
                            req.h_new = h;
                            req.status = NvStatus::OK.0;
                        }
                        Err(st) => req.status = st.0,
                    }
                    alloc_failed = req.status != 0;
                    req.encode(payload)
                        .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
                } else {
                    let mut req =
                        RmAlloc21::decode(payload).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
                    match self.alloc_object(req.h_root, req.h_parent, req.h_new, req.class) {
                        Ok(h) => {
                            // NVOS21 copies back a generated handle only for a root.
                            if req.class == rm_class::NV01_ROOT_CLIENT {
                                req.h_new = h;
                            }
                            req.status = NvStatus::OK.0;
                        }
                        Err(st) => req.status = st.0,
                    }
                    alloc_failed = req.status != 0;
                    req.encode(payload)
                        .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
                }
            }
            esc_id::RM_FREE => {
                let mut req = RmFree::decode(payload).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
                req.status = self.free_object(req.h_root, req.h_object).0;
                req.encode(payload)
                    .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
            }
            esc_id::RM_VID_HEAP_CONTROL => {
                // 1418C3FD7 checks the section before entering RM.
                if hdr.client_signature == 0x4e56_474c {
                    packet::reply(buf, -10);
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                self.handle_vid_heap_control(identity, payload)?;
            }
            esc_id::RM_I2C_ACCESS => self.handle_i2c_access(payload)?,
            id @ (esc_id::RM_ALLOC_MEMORY
            | esc_id::RM_ALLOC_MEMORY64
            | esc_id::RM_IDLE_CHANNELS
            | esc_id::RM_MAP_MEMORY
            | esc_id::RM_UNMAP_MEMORY
            | esc_id::RM_MAP_MEMORY_DMA
            | esc_id::RM_UNMAP_MEMORY_DMA) => {
                if hdr.client_signature == 0x4e56_474c
                    && matches!(
                        id,
                        esc_id::RM_MAP_MEMORY | esc_id::RM_UNMAP_MEMORY | esc_id::RM_IDLE_CHANNELS
                    )
                {
                    packet::reply(buf, -10);
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                if id == esc_id::RM_ALLOC_MEMORY64 && total_size != 0x60 {
                    packet::reply(buf, -1);
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                self.memory_escape(id, payload)?;
            }
            id @ (esc_id::RM_ALLOC_OBJECT
            | esc_id::RM_ALLOC_CONTEXT_DMA2
            | esc_id::RM_BIND_CONTEXT_DMA) => {
                if hdr.client_signature == 0x4e56_474c && id != esc_id::RM_ALLOC_CONTEXT_DMA2 {
                    packet::reply(buf, -10);
                    return Err(NvStatus::INVALID_ARGUMENT);
                }
                self.legacy_escape(identity, id, payload)?;
            }
            esc_id::RM_CONTROL => {
                let mut req = RmControl::decode(payload).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
                req.status = self.handle_control(&req).0;
                req.encode(payload)
                    .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
            }
            esc_id::RM_DUP_OBJECT => {
                let mut req =
                    RmDupObject::decode(payload).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
                req.status = self.dup_object(&mut req).0;
                req.encode(payload)
                    .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
            }
            esc_id::RM_ALLOC_INLINE => {
                alloc_failed = self.handle_alloc_inline(
                    identity,
                    payload,
                    format.ok_or(NvStatus::INVALID_ARGUMENT)?,
                )? != NvStatus::OK;
            }
            esc_id::RM_CONTROL_INLINE => self.handle_control_inline(identity, payload)?,
            esc_id::RM_SHARE => self.handle_share(payload)?,
            id => {
                if let Some(desc) = escape_table::lookup_stock_escape(id) {
                    if total_size < desc.min_size as usize {
                        return Err(NvStatus::INVALID_ARGUMENT);
                    }
                    // Registered stock nvlddmkm.sys escape (666-entry table 0x140e9dd38):
                    // preserve caller-initialized input/output buffer and report success.
                } else {
                    return match hdr.category() {
                        EscapeCategory::Kmd | EscapeCategory::Common | EscapeCategory::Rm => {
                            Err(NvStatus::NOT_SUPPORTED)
                        }
                        EscapeCategory::Unknown(_) => Err(NvStatus::INVALID_ARGUMENT),
                    };
                }
            }
        }
        if alloc_failed {
            packet::reply(buf, -1);
            return Ok(total_size);
        }
        buf[0x2c..0x30].copy_from_slice(&NVL_ESC_STATUS_SUCCESS.to_le_bytes());
        Ok(total_size)
    }

    /// Dispatches `\\.\NvAdminDevice` `DeviceIoControl(0x08DE0004)` (`IOCTL_NV_ADMIN_ENUM_ADAPTERS`,
    /// `0x88` B) observed live `[O]` on RTX 5090 stock `621.01`:
    /// - `mode == 1` (WDDM): returns `adapter_count = 1`, `adapter_ids[0] = 0x0100`
    /// - `mode == 2` (TCC): returns `adapter_count = 0`
    #[inline(never)]
    pub fn dispatch_admin_enum_adapters(&self, buf: &mut [u8]) -> Result<usize, NvStatus> {
        if buf.len() < NvAdminEnumAdapters::SIZE {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        let mut req = NvAdminEnumAdapters::decode(&buf[..NvAdminEnumAdapters::SIZE])
            .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        req.adapter_ids = [0; 32];
        if req.mode == 1 && self.registration.attached() {
            req.adapter_count = 1;
            req.adapter_ids[0] = self.gpu_id();
        } else {
            req.adapter_count = 0;
        }
        req.encode(&mut buf[..NvAdminEnumAdapters::SIZE])
            .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
        Ok(NvAdminEnumAdapters::SIZE)
    }

    /// Unwraps a `\\.\NvAdminDevice` `DeviceIoControl(0x08DE0008)` buffer (`12B prefix + NvlEscapeHeader + payload`).
    pub fn dispatch_admin_ioctl(
        &mut self,
        identity: Option<ProbedIdentity>,
        buf: &mut [u8],
    ) -> Result<usize, NvStatus> {
        self.dispatch_admin_mode(identity, buf, 1)
    }

    pub fn dispatch_admin_mode(
        &mut self,
        identity: Option<ProbedIdentity>,
        buf: &mut [u8],
        mode: i8,
    ) -> Result<usize, NvStatus> {
        if check_admin_escape(buf, buf.len(), mode).map_err(|_| NvStatus::INVALID_ARGUMENT)? {
            let n = u32::from_le_bytes(buf[8..12].try_into().unwrap()) as usize;
            let start = NvAdminIoctlHeader::SIZE;
            self.dispatch_nvl_mode(identity, &mut buf[start..start + n], mode)?;
        }
        Ok(buf.len())
    }
}

impl Default for RmServer {
    fn default() -> Self {
        Self::new()
    }
}

/// Finish a successful, cleared full KMT reply for a started R620 GB202.
/// 621.01 0x141975c54 writes the current process, even when the lookup
/// at 0x141979c30 finds no registrations. The port has no record producer.
/// The main writer already cleared four 0x34-byte slots. The independent
/// policy DWORD at +0x7d47 is outside the process header and slots.
pub fn fill_private_empty_process_table(
    identity: Option<ProbedIdentity>,
    pid: u32,
    out: &mut [u8],
) {
    if out.len() == UMDRIVERPRIVATE_SIZE_621 && identity.is_some() && capabilities::gb202(identity)
    {
        out[0x7c6f..0x7c73].copy_from_slice(&pid.to_le_bytes());
        out[0x7c73..0x7c77].fill(0);
    }
}

/// Populates a `KMTQAITYPE_UMDRIVERPRIVATE` (`Type = 0`) buffer supporting BOTH
/// R620 (`621.01`/`621.47`, `0xCDF8` B), R580 (`582.78`, `0xC115` B), and compact (`0x040D` B) UMDs
/// (`nvwgf2umx.dll`, `nvoglv64.dll`, `nvd3dumx.dll`, `nvcuda64.dll`), aligned with live `[O]` `621.01`.
pub fn fill_umdriver_private(
    identity: Option<ProbedIdentity>,
    adapter_id: u32,
    gpu_id: u32,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    fill_umdriver_private_with_cpu(identity, adapter_id, gpu_id, &cpu::CpuInfo::EMPTY, out)
}

pub fn fill_umdriver_private_with_cpu(
    identity: Option<ProbedIdentity>,
    adapter_id: u32,
    gpu_id: u32,
    cpu: &cpu::CpuInfo,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    fill_umdriver_private_with_inventory(
        identity,
        adapter_id,
        gpu_id,
        cpu,
        &engines::EngineInventory::EMPTY,
        0,
        out,
    )
}

pub fn fill_umdriver_private_with_inventory(
    identity: Option<ProbedIdentity>,
    adapter_id: u32,
    gpu_id: u32,
    cpu: &cpu::CpuInfo,
    engines: &engines::EngineInventory,
    system_memory_bytes: u64,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    let valid_size = matches!(
        out.len(),
        UMDRIVERPRIVATE_SIZE_621 | UMDRIVERPRIVATE_SIZE_582 | UMDRIVERPRIVATE_COMPACT_SIZE
    );
    if !valid_size {
        return Err(NvStatus::INVALID_ARGUMENT);
    }

    let (arch_id, impl_id, rev_id, pci_dev_id) = match identity {
        Some(id) => {
            let dev = match id.arch_family {
                crate::gpu::chip_arch::ArchFamily::Volta => 0x1db5u32,
                crate::gpu::chip_arch::ArchFamily::Hopper => 0x2330u32,
                crate::gpu::chip_arch::ArchFamily::Ada => 0x2684u32,
                _ => 0x2b85u32,
            };
            (
                id.boot_id.architecture,
                id.boot_id.implementation,
                (id.boot_id.major_rev << 4) | (id.boot_id.minor_rev & 0xf),
                dev,
            )
        }
        None => (0x1b0, 0x2, 0xa1, 0x2b85),
    };

    // Live-verified [O] compact 0x040D format does not require an NVDA/NV** input header.
    if out.len() == UMDRIVERPRIVATE_COMPACT_SIZE {
        out.fill(0);
        out[0x00..0x04].copy_from_slice(&NVL_ESC_SIGNATURE.to_le_bytes());
        out[0x04..0x08].copy_from_slice(&UMDRIVERPRIVATE_VERSION_1_4.to_le_bytes());
        out[0x08..0x0C].copy_from_slice(&(UMDRIVERPRIVATE_COMPACT_SIZE as u32).to_le_bytes());
        out[0x0C..0x10].copy_from_slice(&NVL_ESC_KMD_SIGNATURE.to_le_bytes());
        out[0x10..0x14].copy_from_slice(&2u32.to_le_bytes());
        // Same public IDs as GET_ENGINES_V2. Each word starts unaligned.
        let [low, high] = engines.mask();
        out[0x1c..0x24].copy_from_slice(&low.to_le_bytes());
        out[0x24..0x2c].copy_from_slice(&high.to_le_bytes());
        out[0x34..0x38].copy_from_slice(&pci_dev_id.to_le_bytes());
        out[0x38..0x3c].copy_from_slice(&arch_id.to_le_bytes());
        out[0x3c..0x40].copy_from_slice(&impl_id.to_le_bytes());
        // Compact 0x040D UMDRIVERPRIVATE class list parsed by `nvcuvid.dll` (`+0x3424`/`+0x35a00`)
        // for both `cuvidGetDecoderCaps` (NVDEC) and `nvEncodeAPI64.dll` (NVENC):
        // `+0xE9` = class count, `+0xED..` = RM class IDs.
        const COMPACT_CLASSES: [u32; 17] = [
            0x0000_0080, // NV01_DEVICE_0
            0x0000_2080, // NV20_SUBDEVICE_0
            0x0000_90f1, // FERMI_VASPACE_A
            0x0000_503b, // NV50_P2P (unlocked)
            0x0000_a0bc, // NVENC_SW_SESSION (unlocked)
            0x0000_c96f, // HOPPER_CHANNEL_GPFIFO_A (sets [rbx+88h] in nvcuvid+0x35cf6)
            0x0000_ca6f, // BLACKWELL_CHANNEL_GPFIFO_B
            0x0000_cab5, // BLACKWELL_DMA_COPY_B
            0x0000_cd97, // BLACKWELL_A (3D)
            0x0000_cec0, // BLACKWELL_COMPUTE_B
            0x0000_ceb0, // BLACKWELL_NVDEC (GB202)
            0x0000_ceb7, // BLACKWELL_NVENC (GB202)
            0x0000_ced0, // BLACKWELL_NVJPG (GB202)
            0x0000_cefa, // BLACKWELL_OFA (GB202)
            0x0000_cdb0, // ADA_NVDEC fallback
            0x0000_c9b7, // ADA_NVENC fallback
            0x0000_cdfa, // ADA_OFA fallback
        ];
        // 0x141958103 uses the same ordered cache as the full reply.
        if capabilities::gb202(identity) {
            let status = classes::write_list(classes::GB202, &mut out[0xe9..]);
            return if status == NvStatus::OK {
                Ok(())
            } else {
                Err(status)
            };
        }
        out[0x00e9..0x00ed].copy_from_slice(&(COMPACT_CLASSES.len() as u32).to_le_bytes());
        for (i, &cls) in COMPACT_CLASSES.iter().enumerate() {
            let off = 0x00ed + i * 4;
            out[off..off + 4].copy_from_slice(&cls.to_le_bytes());
        }
        return Ok(());
    }

    // The KMT response is selected by the outer buffer length. The input
    // signature belongs to the UMD and is overwritten, including for NVDX.
    // 621.01 0x1419561fe, 621.47 0x14196330e, 582.78 0x141a2563e.
    // This serializer implements the returned bytes only. Stock's internal
    // per-adapter accounting for the incoming +0x14 flag is separate.
    out[0x14..].fill(0);
    if out.len() == UMDRIVERPRIVATE_SIZE_621 {
        // 0x141969689..69b and 0x141950568..571.
        let [caps, mhz] = cpu.adapter_words();
        out[0x40..0x44].copy_from_slice(&caps.to_le_bytes());
        out[0x44..0x48].copy_from_slice(&mhz.to_le_bytes());
        // 621.01 0x14196963e..64b. Truncate to whole MiB before rounding
        // to an eight-MiB multiple. The source is DXGK_DEVICE_INFO +0x28.
        let mib = ((system_memory_bytes >> 20) as u32).wrapping_add(7) & !7;
        out[0x48..0x4c].copy_from_slice(&mib.to_le_bytes());
        // 0x1419b4642 aliases both selectors to the same descriptor.
        // Convert its Size to MiB without the +0x48 reporting round-up.
        if let Some(bytes) = coherent_aperture_bytes(identity, system_memory_bytes) {
            let size = ((bytes >> 20) as u32).to_le_bytes();
            out[0x4c..0x50].copy_from_slice(&size);
            out[0x50..0x54].copy_from_slice(&size);
        }
        // 0x1419506ec..701, same inventory as the compact reply.
        let [low, high] = engines.mask();
        out[0x1d3..0x1db].copy_from_slice(&low.to_le_bytes());
        out[0x1db..0x1e3].copy_from_slice(&high.to_le_bytes());
    }
    let out_len = out.len() as u32;
    out[0x00..0x04].copy_from_slice(&NVL_ESC_SIGNATURE.to_le_bytes());
    out[0x04..0x08].copy_from_slice(&UMDRIVERPRIVATE_VERSION_1_4.to_le_bytes());
    out[0x08..0x0C].copy_from_slice(&out_len.to_le_bytes());
    // Both full layouts use NVKM and status 1.
    out[0x0C..0x10].copy_from_slice(&NVL_ESC_KMD_SIGNATURE.to_le_bytes());
    out[UMDRIVERPRIVATE_OFF_STATUS..UMDRIVERPRIVATE_OFF_STATUS + 4]
        .copy_from_slice(&1u32.to_le_bytes());

    // `+0x001C` is the 0-based WDDM GPU adapter index (`0..31`), used directly by
    // `nvoglv64.dll` (`DrvPresentBuffers+0xaf50`) to index its 32-entry adapter table.
    let gpu_instance = adapter_id.saturating_sub(1).min(31);
    out[UMDRIVERPRIVATE_OFF_ADAPTER_ID..UMDRIVERPRIVATE_OFF_ADAPTER_ID + 4]
        .copy_from_slice(&gpu_instance.to_le_bytes());
    out[UMDRIVERPRIVATE_OFF_PCI_DEV_ID..UMDRIVERPRIVATE_OFF_PCI_DEV_ID + 4]
        .copy_from_slice(&pci_dev_id.to_le_bytes());
    out[UMDRIVERPRIVATE_OFF_PCI_SUBSYS_ID..UMDRIVERPRIVATE_OFF_PCI_SUBSYS_ID + 4]
        .copy_from_slice(&0x1761_19dau32.to_le_bytes());
    out[UMDRIVERPRIVATE_OFF_PCI_REV_ID..UMDRIVERPRIVATE_OFF_PCI_REV_ID + 4]
        .copy_from_slice(&rev_id.to_le_bytes());
    let ven_dev = (pci_dev_id << 16) | 0x10de;
    out[UMDRIVERPRIVATE_OFF_PCI_VEN_DEV_ID..UMDRIVERPRIVATE_OFF_PCI_VEN_DEV_ID + 4]
        .copy_from_slice(&ven_dev.to_le_bytes());
    out[UMDRIVERPRIVATE_OFF_ARCH_ID..UMDRIVERPRIVATE_OFF_ARCH_ID + 4]
        .copy_from_slice(&arch_id.to_le_bytes());
    out[UMDRIVERPRIVATE_OFF_ARCH_ID + 4..UMDRIVERPRIVATE_OFF_ARCH_ID + 8]
        .copy_from_slice(&impl_id.to_le_bytes());
    out[UMDRIVERPRIVATE_OFF_ARCH_ID + 8..UMDRIVERPRIVATE_OFF_ARCH_ID + 12]
        .copy_from_slice(&rev_id.to_le_bytes());

    // Live NVML clock telemetry in kHz (verified via REA on `nvml.dll +0x11a8a3..+0x11a8b5`):
    // +0x00A8 = Graphics/SM clock (kHz), +0x00AC = Memory clock (kHz), +0x00B0 = Video clock (kHz).
    if out.len() >= 0x00b4 {
        // 2407/14001/1950 MHz is the captured GB202 triple. A missing identity keeps
        // that row. Volta, Hopper and Ada already have their own triple. Other
        // chip_specs rows were inheriting the capture and are not measured.
        let (gr_khz, mem_khz, vid_khz) = match identity.map(|id| id.arch_family) {
            Some(crate::gpu::chip_arch::ArchFamily::Volta) => {
                (1_530_000u32, 877_000u32, 1_350_000u32)
            }
            Some(crate::gpu::chip_arch::ArchFamily::Hopper) => {
                (1_980_000u32, 2_619_000u32, 1_650_000u32)
            }
            Some(crate::gpu::chip_arch::ArchFamily::Ada) => {
                (2_520_000u32, 10_501_000u32, 1_950_000u32)
            }
            Some(crate::gpu::chip_arch::ArchFamily::Blackwell2) | None => {
                (2_407_000u32, 14_001_000u32, 1_950_000u32)
            }
            Some(_) => (0, 0, 0),
        };
        out[0x00a8..0x00ac].copy_from_slice(&gr_khz.to_le_bytes());
        out[0x00ac..0x00b0].copy_from_slice(&mem_khz.to_le_bytes());
        out[0x00b0..0x00b4].copy_from_slice(&vid_khz.to_le_bytes());
    }

    // The live 621.01 GB202 profile is a single physical device with no
    // linked GPU group. Keep the legacy 582 format and other chips separate.
    let single_gb202 = out.len() == UMDRIVERPRIVATE_SIZE_621
        && (arch_id, impl_id, pci_dev_id) == (0x1b0, 2, 0x2b85);
    if out.len() >= UMDRIVERPRIVATE_OFF_BOARD_ID_B + 4 {
        // Cached `NV2080_CTRL_GR_INFO[63]` table at `+0x01EB..+0x03E3` (63 * 8B `(index, data)`),
        // read directly by `nvoglv64.dll` (`0x180a79e0d`) to serve `NV2080_CTRL_CMD_GR_GET_INFO`.
        {
            const GR_CACHE_OFF: usize = 0x01eb;
            const GR_CACHE_COUNT: usize = 63;
            for i in 0..GR_CACHE_COUNT {
                let off = GR_CACHE_OFF + i * 8;
                out[off..off + 4].copy_from_slice(&(i as u32).to_le_bytes());
                out[off + 4..off + 8].copy_from_slice(&0u32.to_le_bytes());
            }
            fill_gr_info_entries(
                identity,
                &mut out[GR_CACHE_OFF..GR_CACHE_OFF + GR_CACHE_COUNT * 8],
            );
        }
        // Cached `NV2080_CTRL_FB_INFO[69]` table at `+0x11AB..+0x13D3` (69 * 8B `(index, data)`),
        // exact indices and values verified against stock nvlddmkm.sys (621.01) on RTX 5090 / GB202.
        {
            const FB_CACHE_OFF: usize = 0x11ab;
            const FB_CACHE_COUNT: usize = 69;
            if single_gb202 && capabilities::gb202(identity) {
                capabilities::write_private(out);
            }
            let vram_kb: u32 = match identity.map(|id| id.arch_family) {
                Some(crate::gpu::chip_arch::ArchFamily::Ada) => 24 * 1024 * 1024,
                Some(crate::gpu::chip_arch::ArchFamily::Hopper) => 80 * 1024 * 1024,
                Some(crate::gpu::chip_arch::ArchFamily::Volta) => 32 * 1024 * 1024,
                _ => capabilities::GB202_RAM_KIB,
            };
            for i in 0..FB_CACHE_COUNT {
                let off = FB_CACHE_OFF + i * 8;
                let idx = i as u32;
                let val = capabilities::fb_entry(idx, vram_kb);
                out[off..off + 4].copy_from_slice(&idx.to_le_bytes());
                out[off + 4..off + 8].copy_from_slice(&val.to_le_bytes());
            }
        }
        let pci_bus = (gpu_id >> 8) & 0xff;
        // No stateless UUID. The live serializer uses the registered
        // adapter's firmware identity after writing the common fields.
        out[0x15cb..0x15db].fill(0);
        // WDDM DDI version checked at `+0x1763` by `621.01` `nvcuda64.dll` (`cmp eax, 0x2900`).
        out[0x1763..0x1767].copy_from_slice(&0x3200u32.to_le_bytes());
        out[0x18a3..0x18a7].copy_from_slice(&0u32.to_le_bytes());
        out[0x18a7..0x18ab].copy_from_slice(&pci_bus.to_le_bytes());
        out[0x18ab..0x18af].copy_from_slice(&0u32.to_le_bytes());
        // 0x141956562..594 gates +3df8 independently of the physical
        // count at +3dfc (0x1419566fb..718). The former drives the UMD's
        // pair selection loops at 0x18021b4fb. +3e04 is an independent
        // eight-element array (0x141956816..843), not a PCI identifier.
        out[UMDRIVERPRIVATE_OFF_GPU_COUNT..UMDRIVERPRIVATE_OFF_GPU_COUNT + 4]
            .copy_from_slice(&u32::from(!single_gb202).to_le_bytes());
        out[UMDRIVERPRIVATE_OFF_GPU_COUNT_621..UMDRIVERPRIVATE_OFF_GPU_COUNT_621 + 4]
            .copy_from_slice(&1u32.to_le_bytes());
        if single_gb202 {
            out[UMDRIVERPRIVATE_OFF_GPU_IDS..UMDRIVERPRIVATE_OFF_GPU_IDS + 32].fill(0);
        } else {
            out[UMDRIVERPRIVATE_OFF_GPU_IDS..UMDRIVERPRIVATE_OFF_GPU_IDS + 4]
                .copy_from_slice(&gpu_id.to_le_bytes());
        }
        out[UMDRIVERPRIVATE_OFF_BOARD_ID_A..UMDRIVERPRIVATE_OFF_BOARD_ID_A + 4]
            .copy_from_slice(&gpu_id.to_le_bytes());
        out[UMDRIVERPRIVATE_OFF_BOARD_ID_B..UMDRIVERPRIVATE_OFF_BOARD_ID_B + 4]
            .copy_from_slice(&gpu_id.to_le_bytes());
        if out.len() >= 0x3e8c {
            out[0x3e84..0x3e88].copy_from_slice(&pci_bus.to_le_bytes());
            out[0x3e88..0x3e8c].copy_from_slice(&0u32.to_le_bytes());
        }
        // Cached `NV2080_CTRL_GR_GET_ZCULL_INFO` table at `+0x6fcb..+0x6ff3`,
        // read by `nvwgf2umx.dll` (`0xac6d2b`) during D3D12/D3D11 2D render-target
        // & depth-stencil creation (non-zero SubregionWidthAlignPixels/HeightAlignPixels
        // at `+0x6feb`/`+0x6fef` prevent div-by-zero in ZCull subregion setup).
        // 0x14196ccf0 derives two capability banks from class membership.
        // 0x141956c8e gates the GR property block on a graphics winner.
        let graphics = if single_gb202 && capabilities::gb202(identity) {
            classes::apply_features(classes::GB202, &mut out[0x58..0x78])
        } else {
            true
        };
        if out.len() >= GrZcullSection::END && graphics {
            // Exact NV2080_CTRL_GR_GET_ZCULL_INFO_PARAMS order verified in nvwgf2umx.dll (+0xac6d2b)
            // and live on GB202 (controls.rs GB202_ZCULL_INFO):
            const GB202_ZCULL_SLOT0: [u32; 10] = [
                0x0550, // widthAlignPixels (1360)
                0x0020, // heightAlignPixels (32)
                0x2a80, // pixelSquaresByAliquots (10880)
                0x1400, // aliquotTotal (5120)
                0x0160, // zcullRegionByteMultiplier (352)
                0x0180, // zcullRegionHeaderSize (384)
                0x0900, // zcullSubregionHeaderSize (2304)
                0x0010, // subregionCount (16)
                0x0550, // subregionWidthAlignPixels (1360)
                0x0040, // subregionHeightAlignPixels (64)
            ];
            let _ = GrZcullSection {
                header_3b40: 0,
                header_3b44: 0,
                subdevice_count: 1,
            }
            .write(out, |i| (i == 0).then_some(GB202_ZCULL_SLOT0));
        }
        if out.len() >= 0x7803 {
            write_node_table(&mut out[0x7327..0x7803]);
        }
    }
    if out.len() >= UMDRIVERPRIVATE_SIZE_621 {
        // Total local VRAM in bytes at `+0xb968` (`nvdxgdmal64.dll` `0x180004095` -> `cuDeviceTotalMem_v2`).
        let vram_bytes: u64 = match identity.map(|id| id.arch_family) {
            Some(crate::gpu::chip_arch::ArchFamily::Ada) => 24u64 * 1024 * 1024 * 1024,
            Some(crate::gpu::chip_arch::ArchFamily::Hopper) => 80u64 * 1024 * 1024 * 1024,
            Some(crate::gpu::chip_arch::ArchFamily::Volta) => 32u64 * 1024 * 1024 * 1024,
            _ => 32_607u64 * 1024 * 1024, // 32607 MiB matching live RTX 5090 usable VRAM
        };
        let sysmem_budget = if single_gb202 && capabilities::gb202(identity) {
            system_aperture_budget(system_memory_bytes).unwrap_or(0)
        } else {
            16u64 << 30
        };
        MemorySizes {
            local_total: vram_bytes,
            local_base: vram_bytes,
            local_reserved: 0,
            aperture_budget: sysmem_budget,
            limit_minus_one: None,
        }
        .write(out);
        if single_gb202 {
            write_engine_attachments(&mut out[0x1cdb..0x3df2], engines);
        } else {
            // Existing compatibility profile for other architectures.
            for node_i in 0..8usize {
                let off = 0x1d02 + node_i * 0x110;
                out[off..off + 4].copy_from_slice(&0x0000_0180u32.to_le_bytes());
            }
        }
        // Supported GPU RM class list at `+0xb998` (count) and `+0xb99c` (class IDs),
        // exact 140-entry list verified against stock nvlddmkm.sys (621.01) on RTX 5090 / GB202.
        let classes: &[u32] = match identity.map(|id| id.arch_family) {
            Some(crate::gpu::chip_arch::ArchFamily::Volta) => {
                &[0xc3c0, 0xc397, 0xc3b5, 0xc36f, 0x90f1, 0x2080, 0x0080]
            }
            Some(crate::gpu::chip_arch::ArchFamily::Hopper) => {
                &[0xcbc0, 0xcb97, 0xc8b5, 0xc86f, 0x90f1, 0x2080, 0x0080]
            }
            Some(crate::gpu::chip_arch::ArchFamily::Ada) => {
                &[0xc9c0, 0xc997, 0xc8b5, 0xc86f, 0x90f1, 0x2080, 0x0080]
            }
            _ => classes::GB202,
        };
        let status = classes::write_list(classes, &mut out[0xb998..0xbcbc]);
        if status != NvStatus::OK {
            return Err(status);
        }
        // Internal shader binary ISA arch at `+0x1893` (0x9004 = Blackwell GB202).
        let shader_isa_id: u32 = match identity.map(|id| id.arch_family) {
            Some(crate::gpu::chip_arch::ArchFamily::Volta) => 0x7000,
            Some(crate::gpu::chip_arch::ArchFamily::Ada) => 0x9000,
            Some(crate::gpu::chip_arch::ArchFamily::Hopper) => 0x9001,
            _ => 0x9004,
        };
        // Cached `NV2080_CTRL_BUS_INFO` table (`0x34` = 52 entries of `(index: u32, data: u32)`)
        // at `+0x13d3..+0x1573`, exact values verified against stock nvlddmkm.sys (621.01).
        for idx in 0u32..52u32 {
            let off = 0x13d3 + (idx as usize) * 8;
            let val = capabilities::bus_entry(idx, gpu_id);
            out[off..off + 4].copy_from_slice(&idx.to_le_bytes());
            out[off + 4..off + 8].copy_from_slice(&val.to_le_bytes());
        }
        out[0x1893..0x1897].copy_from_slice(&shader_isa_id.to_le_bytes());
        // +0x189f: exact stock 621.01 flags (bit 31 CacheCoherent = 0 for discrete GPU).
        out[0x189f..0x18a3].copy_from_slice(&0x0640_0600u32.to_le_bytes());
        // 621.01 14195713a unconditionally sets +0xcc90 = 1 on the reaching path.
        out[0xcc90..0xcc94].copy_from_slice(&1u32.to_le_bytes());
        out[0xcc9c..0xcca0].copy_from_slice(&1u32.to_le_bytes());
        out[0xcca0..0xcca4].copy_from_slice(&5u32.to_le_bytes());
        out[0xcca4..0xcca8].copy_from_slice(&1u32.to_le_bytes());
        out[0xcca8..0xccac].copy_from_slice(&1u32.to_le_bytes());
        out[0xccb4..0xccb8].copy_from_slice(&1u32.to_le_bytes());
        out[0xccbc..0xccc0].copy_from_slice(&1u32.to_le_bytes());
        out[0xccc0..0xccc4].copy_from_slice(&1u32.to_le_bytes());
        // Both require the same upstream adapter capability
        // (0x1419564e6..526), absent in both 621.01 GB202 captures.
        for offset in [0xccd4, 0xccd8] {
            out[offset..offset + 4].copy_from_slice(&u32::from(!single_gb202).to_le_bytes());
        }
        out[0xcce8..0xccec].copy_from_slice(&1u32.to_le_bytes());
        out[0xccec..0xccf0].copy_from_slice(&1u32.to_le_bytes());
        out[0xccf4..0xccf8].copy_from_slice(&1u32.to_le_bytes());
        // UTF-16LE adapter name at `+0xccf8` (`nvdxgdmal64.dll` `0x180003b5a`, max 63 chars).
        let name: &[u8] = match identity.map(|id| id.arch_family) {
            Some(crate::gpu::chip_arch::ArchFamily::Volta) => b"NVIDIA Tesla V100-SXM2-32GB",
            Some(crate::gpu::chip_arch::ArchFamily::Hopper) => b"NVIDIA H100",
            Some(crate::gpu::chip_arch::ArchFamily::Ada) => b"NVIDIA GeForce RTX 4090",
            _ => b"NVIDIA GeForce RTX 5090",
        };
        for (i, &b) in name.iter().take(63).enumerate() {
            let off = 0xccf8 + i * 2;
            out[off] = b;
            out[off + 1] = 0;
        }
        // ASCII chip name at `+0xcd78` (verified against stock 621.01 qai_ump_stock.bin).
        const CHIP_STR: &[u8] = b"GB202-A\0";
        out[0xcd78..0xcd78 + CHIP_STR.len()].copy_from_slice(CHIP_STR);
    }
    if out.len() >= UMDRIVERPRIVATE_OFF_DRV_VER_621 + 4 {
        out[UMDRIVERPRIVATE_OFF_DRV_VER_621..UMDRIVERPRIVATE_OFF_DRV_VER_621 + 4]
            .copy_from_slice(&62147u32.to_le_bytes());
    }
    Ok(())
}

/// Populates exact WDK `DXGK_GPUMMUCAPS` (`DXGKQAITYPE_GPUMMUCAPS = 13`, `0x18` B).
/// Uses 4-level 47-bit (`9+9+8+9+12`) CPU-virtual page tables matching native Blackwell (`GB202`)
/// `GMMU_FMT_VERSION_3` (`PD2 -> PD1 -> dual PD0 (256x16B) -> PT_4K (512x8B)`), wrapped under
/// static per-process `PD4[0] -> PD3[0] -> WDDM PD2`.
pub fn fill_gpu_mmu_caps(
    _identity: Option<ProbedIdentity>,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    if out.len() < QueryGpuMmuCaps::SIZE {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let mmu = QueryGpuMmuCaps {
        // 621.01 0x141952705..728 clears bit 5 for GPU_PHYSICAL
        // updates ordered by paging commands. Our stores and invalidates
        // run on the CPU. Require VidMm to suspend every context sharing
        // the address space while changing translations (WDK bit 5).
        // ReadOnly | ZeroInPte | ExplicitInvalidation | CacheCoherent
        // | PageTableUpdateRequireAddressSpaceIdle | LargePageSupported (2 MiB)
        // | DualPteSupported (64 KiB).
        flags: 0xfd,
        page_table_update_mode: 0, // DXGK_PAGETABLEUPDATE_CPU_VIRTUAL
        va_bit_count: 47,
        leaf_page_table_size_64k: 0x1000,
        page_table_level_count: 4,
        legacy_behaviors: 0,
    };
    mmu.encode(&mut out[..QueryGpuMmuCaps::SIZE])
        .map_err(|_| NvStatus::INVALID_ARGUMENT)
}

/// Populates exact WDK `DXGK_PAGE_TABLE_LEVEL_DESC` (`DXGKQAITYPE_PAGETABLELEVELDESC = 14`, `0x14` B)
/// matching native Blackwell `GMMU_FMT_VERSION_3` 47-bit hierarchy in implicit system memory (`SegmentId = 0`):
/// - Level 0 (`PT_4K`): 9 index bits (`[20:12]`, 512 x 8 B = 4 KiB)
/// - Level 1 (`PD0` dual PDE): 8 index bits (`[28:21]`, 256 x 16 B = 4 KiB)
/// - Level 2 (`PD1`): 9 index bits (`[37:29]`, 512 x 8 B = 4 KiB)
/// - Level 3 (`PD2` root): 9 index bits (`[46:38]`, 512 x 8 B = 4 KiB)
pub fn fill_page_table_level_desc(level_index: u16, out: &mut [u8]) -> Result<(), NvStatus> {
    if out.len() < 0x14 || level_index >= 4 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    out.fill(0);
    let idx_bits: u32 = if level_index == 1 { 8 } else { 9 };
    // +0x00: PageTableIndexBitCount (9, 8, 9, 9 + 12 = 47 VA bits)
    out[0x00..0x04].copy_from_slice(&idx_bits.to_le_bytes());
    // +0x04: PageTableSegmentId = 0 (implicit CPU-accessible system memory segment)
    out[0x04..0x08].copy_from_slice(&0u32.to_le_bytes());
    // +0x08: PagingProcessPageTableSegmentId = 0 (implicit system memory segment)
    out[0x08..0x0c].copy_from_slice(&0u32.to_le_bytes());
    // +0x0c: PageTableSizeInBytes = 4096 (512*8B or 256*16B)
    out[0x0c..0x10].copy_from_slice(&0x1000u32.to_le_bytes());
    // +0x10: PageTableAlignmentInBytes = 4096
    out[0x10..0x14].copy_from_slice(&0x1000u32.to_le_bytes());
    Ok(())
}

/// Populates WDDM 2.7 / 3.0 / 3.2 extended capability structs (`HwSch`, `WorkGraphs`, `Paravirt`).
/// Live-verified `[O]` on RTX 5090 stock `621.01`: `KMTQAITYPE_WDDM_2_7_CAPS` returns `0x0000_000b`.
pub fn fill_wddm_ext_caps(out: &mut [u8]) -> Result<(), NvStatus> {
    if out.len() < 4 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    out.fill(0);
    out[0..4].copy_from_slice(&0x0000_000bu32.to_le_bytes());
    Ok(())
}

/// Current GB202 software profile. Ordinals are local to this subset.
/// Keep role, physical source and descriptor flags together for public
/// metadata, private attachments and RM channel creation.
#[derive(Clone, Copy)]
struct EngineNode {
    id: u32,
    kind: u32,
    name: &'static [u8],
    flags: u32,
    attachment: u32,
    source: u8,
}

impl EngineNode {
    const fn base(id: u32, kind: u32, name: &'static [u8], flags: u32, attachment: u32) -> Self {
        Self {
            id,
            kind,
            name,
            flags,
            attachment,
            source: 0,
        }
    }

    fn physical_role(self) -> u32 {
        if matches!(self.id, 0xe..=0x10 | 0x1d) {
            NODES[self.source as usize].id
        } else {
            self.id
        }
    }
}

// Descriptor +04 and +30 before the paging selector. The two ordinary
// copy roles are assigned engines by the live inventory separately.
const BASE_NODES: [EngineNode; 5] = [
    EngineNode::base(1, 1, b"", 0x1418a, 0x1b4),
    EngineNode::base(0xb, 6, b"", 0x1420a, 0x1b0),
    EngineNode::base(0xc, 6, b"", 0x1420a, 0x1b0),
    EngineNode::base(0x17, 0, b"Graphics_1", 0x1018a, 0x1b4),
    EngineNode::base(0x18, 0, b"Compute_1", 0x1018a, 0x1a4),
];

const COPY_ALIASES: crate::scheduler::topology::CopyAliases = {
    use crate::scheduler::topology::{CopyAliases, CopySource};
    let mut sources = [CopySource {
        ordinal: u32::MAX,
        flags: 0,
        attachment: 0,
    }; 3];
    let mut i = 0;
    while i < BASE_NODES.len() {
        let node = BASE_NODES[i];
        if matches!(node.id, 0xb..=0xd) {
            sources[(node.id - 0xb) as usize] = CopySource {
                ordinal: i as u32,
                flags: node.flags,
                attachment: node.attachment,
            };
        }
        i += 1;
    }
    // 621.01 single GB202 software schedule: cap50, A+C2C.bit7
    // clear, A+4AC8.bit0 set. No linked-adapter pruning.
    match CopyAliases::select(BASE_NODES.len() as u32, sources, true, false, true) {
        Some(plan) => plan,
        None => panic!("GB202 descriptor table exceeds WDDM capacity"),
    }
};

pub(crate) const NODE_COUNT: usize = BASE_NODES.len() + COPY_ALIASES.count();
const NODES: [EngineNode; NODE_COUNT] = {
    let mut nodes = [BASE_NODES[0]; NODE_COUNT];
    let mut i = 0;
    while i < BASE_NODES.len() {
        nodes[i] = BASE_NODES[i];
        i += 1;
    }
    while let Some(alias) = COPY_ALIASES.get(i - BASE_NODES.len()) {
        nodes[i] = EngineNode {
            id: alias.role,
            flags: alias.flags,
            attachment: alias.attachment,
            source: alias.source as u8,
            ..BASE_NODES[alias.source as usize]
        };
        i += 1;
    }
    nodes
};

/// The compact GB202 software profile has capabilities 25 and 50.
/// Derive paging from the same order as the UMD and public metadata.
/// Adding a preferred descriptor changes the lookup before fallback.
pub const PAGING: crate::scheduler::query::Paging = {
    let mut i = 0;
    let mut roles = [0; NODES.len()];
    let mut preferred = u32::MAX;
    while i < NODES.len() {
        roles[i] = NODES[i].id;
        if roles[i] == 0x1d {
            preferred = i as u32;
        }
        i += 1;
    }
    match crate::scheduler::query::Paging::select(
        &roles,
        preferred,
        (1 << 25) | (1 << 50),
        WDDM_VERSION,
    ) {
        Some(choice) => choice,
        None => panic!("GB202 topology requires a paging engine"),
    }
};

/// 1419a9830 obtains the descriptor type for the caller and every
/// dependent node from the active inventory.
pub fn dependent_nodes(ordinal: u32) -> Option<u64> {
    crate::scheduler::query::dependent_mask(&NODES.each_ref().map(|n| n.id), ordinal)
}

/// Use the same engine identity for context creation, metadata and
/// the UMD table. This exposes the current logical subset only.
pub fn context_descriptor(
    ordinal: u32,
    caps: crate::scheduler::capabilities::Capabilities,
) -> Option<(u32, u32)> {
    let node = NODES.get(ordinal as usize)?;
    // 141945350 inherits bit 6 from the source. Requests still match
    // the distinct logical role.
    Some((node.id, caps.context_flags(node.physical_role())?))
}

/// Maps a logical WDDM node ordinal to the 621.01 `SignalMonitoredFence` engine mode
/// (`queue + 0xe24`) by its engine role ID (`NODES[ordinal].id`), never a hardcoded ordinal.
pub fn monitored_fence_mode(ordinal: u32) -> crate::scheduler::monitored_fence::Mode {
    use crate::scheduler::monitored_fence::Mode;
    match NODES.get(ordinal as usize).map(|n| n.id) {
        Some(0x18) => Mode::Compute,
        Some(0x1d) => Mode::Paging,
        Some(0xb..=0x10) => Mode::Copy,
        _ => Mode::Graphics3D,
    }
}

/// Both virtual selectors use the same logical node table. In
/// particular, do not substitute a graphics ordinal for a missing role.
pub fn role_ordinal(role: u32) -> Option<u32> {
    NODES
        .iter()
        .position(|node| node.id == role)
        .map(|i| i as u32)
}

/// Physical scheduling consumes the same +04 word exported to the UMD.
/// The compact GB202 descriptors all have zero in the +08 option word.
pub fn schedule_descriptor(ordinal: u32) -> Option<(u32, u32)> {
    let node = NODES.get(ordinal as usize)?;
    Some((PAGING.flags(ordinal, node.flags), 0))
}

/// Resolved engine used by all three channel allocation messages.
/// Node ordinals are local to the advertised topology, engine IDs are
/// public RM values. A graphics copy child uses a separate GR partner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelEngine {
    Graphics,
    Copy(u32),
}

impl ChannelEngine {
    pub fn id(self) -> u32 {
        match self {
            Self::Graphics => 1,
            Self::Copy(id) => id,
        }
    }
}

pub fn channel_engine(
    ordinal: u32,
    inventory: Option<&engines::EngineInventory>,
) -> Option<ChannelEngine> {
    let role = NODES.get(ordinal as usize)?.physical_role();
    match role {
        1 | 0x16..=0x18 | 0x24 => Some(ChannelEngine::Graphics),
        0x0b..=0x0d => Some(ChannelEngine::Copy(inventory?.copy_map()?.ordinary(role)?)),
        _ => None,
    }
}

/// The parallel attachment area contains two bitmaps, one byte per
/// ordinal and 31 records (0x141956a38..c87). Do not compact the records
/// or copy stock ordinals. The UMD looks them up via the ID-to-ordinal
/// map it built from +7327 (0x18021b4a7, 0x18022a445).
fn write_engine_attachments(area: &mut [u8], engines: &engines::EngineInventory) {
    area.fill(0);
    let mut mask = 0u32;
    for (ordinal, node) in NODES.iter().enumerate() {
        // Complete nonzero DWORDs observed under software scheduling.
        // 0x141956af3..b1e ties record bit 5 to the first bitmap.
        let Some(route) = channel_engine(ordinal as u32, Some(engines)) else {
            continue;
        };
        let engine = match route {
            ChannelEngine::Graphics => {
                let Some(partner) = engines.gr_partners().map(|g| g.primary) else {
                    continue;
                };
                if !engines.registered(engines::internal_id(partner)) {
                    continue;
                }
                partner
            }
            ChannelEngine::Copy(id) => id,
        };
        area[8 + ordinal] = node.source;
        let flags = node.attachment;
        if flags & 0x20 != 0 {
            mask |= 1 << ordinal;
        }
        let offset = 8 + 31 + ordinal * 0x110;
        let entry = &mut area[offset..offset + 0x110];
        entry[..4].copy_from_slice(&flags.to_le_bytes());
        entry[8..12].copy_from_slice(&2u32.to_le_bytes());
        entry[12..16].copy_from_slice(&engine.to_le_bytes());
    }
    area[..4].copy_from_slice(&mask.to_le_bytes());
}

/// GB202 R620 with hardware queues off. QueryAdapterInfo(0) on 621.01
/// uses role-based records including the cloned copy roles. Use engine IDs for
/// lookup, as nvwgf2umx does at 0x18021b4a7. Clear unused rows as well.
fn write_node_table(table: &mut [u8]) {
    table.fill(0);
    for (index, (node, row)) in NODES
        .iter()
        .zip(table.as_chunks_mut::<0x28>().0.iter_mut())
        .enumerate()
    {
        row[..4].copy_from_slice(&node.id.to_le_bytes());
        row[4] = 1;
        // 0x1419443b7..c0, bit 7 in the source node flags.
        row[0x0c] = u8::from(node.flags & 0x80 != 0);
        // The software branch uses four levels on this adapter.
        row[0x14] = 4;
        // 0x1419443cd..f5, per-node bit 14 under adapter bit 45.
        row[0x18] = u8::from(PAGING.flags(index as u32, node.flags) & 0x4000 != 0);
    }
    table[0x4d8..0x4dc].copy_from_slice(&crate::wddm_state::SCHEDULER_NODES.to_le_bytes());
}

/// Packed WDK DXGK_NODEMETADATA. The caller has separated the adapter
/// index. Invalid ordinals fail before any output write (0x141944236).
pub fn fill_node_metadata(node_ordinal: u32, out: &mut [u8]) -> Result<(), NvStatus> {
    let node = NODES
        .get(node_ordinal as usize)
        .ok_or(NvStatus::INVALID_ARGUMENT)?;
    let data = out.get_mut(..0x4a).ok_or(NvStatus::INVALID_ARGUMENT)?;
    data.fill(0);
    data[..4].copy_from_slice(&node.kind.to_le_bytes());
    for (dst, &c) in data[4..0x44].iter_mut().step_by(2).zip(node.name) {
        *dst = c;
    }
    data[0x48] = 1;
    Ok(())
}

/// Follow the native single-device +108, +10, +380 route through
/// 141969569, 14196bd43 and 1418b2752. Use the same BUS index 0
/// provider as the adapter private snapshot. Other GPU profiles and
/// the virtual RM path require their own initializers.
pub fn native_preemption(
    identity: ProbedIdentity,
    settings: crate::settings::PreemptionSettings,
) -> crate::scheduler::capabilities::Capabilities {
    native_preemption_for_model(identity, settings, WDDM_VERSION)
}

/// 1418B35CD reads the adapter model, independent of the callback
/// provider's model used for page descriptors.
pub fn native_preemption_for_model(
    identity: ProbedIdentity,
    settings: crate::settings::PreemptionSettings,
    model: u32,
) -> crate::scheduler::capabilities::Capabilities {
    let mut caps = crate::scheduler::capabilities::Capabilities::default();
    if capabilities::gb202(Some(identity)) {
        caps.update_architecture(
            identity.boot_id.architecture,
            identity.boot_id.implementation,
        );
        caps.update(settings, model, capabilities::bus_entry(0, 0), false, 0);
    }
    caps
}

/// Populates exact x64 WDK `DXGK_DRIVERCAPS` (`DXGKQAITYPE_DRIVERCAPS = 1`, `0x23c..0x250` B).
/// Offsets compiler-verified against WDK `10.0.28000.0\shared\d3dkmddi.h`.
pub fn fill_driver_caps_baseline(out: &mut [u8]) -> Result<(), NvStatus> {
    fill_driver_caps(
        out,
        crate::scheduler::capabilities::Capabilities::default(),
        None,
    )
}

pub fn fill_driver_caps(
    out: &mut [u8],
    caps: crate::scheduler::capabilities::Capabilities,
    type_one_flags: Option<u32>,
) -> Result<(), NvStatus> {
    fill_driver_caps_for_model(out, caps, type_one_flags, WDDM_VERSION)
}

/// 1419512AF. Report the same negotiated value as WDDMDEVICECAPS.
pub fn fill_driver_caps_for_model(
    out: &mut [u8],
    caps: crate::scheduler::capabilities::Capabilities,
    type_one_flags: Option<u32>,
    model: u32,
) -> Result<(), NvStatus> {
    if out.len() < 0x154 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    out.fill(0);
    // +0x000: HighestAcceptableAddress (48-bit positive physical address ceiling)
    out[0x000..0x008].copy_from_slice(&0x0000_FFFF_FFFF_FFFFu64.to_le_bytes());
    // +0x008: MaxAllocationListSlotId (exact stock nvlddmkm.sys 0x14195109b = 0x428)
    out[0x008..0x00C].copy_from_slice(&0x428u32.to_le_bytes());
    // +0x010: ApertureSegmentCommitLimit (8 GiB shared system memory commit ceiling)
    out[0x010..0x018].copy_from_slice(&0x0000_0002_0000_0000u64.to_le_bytes());
    // +0x018: MaxPointerWidth / +0x01c: MaxPointerHeight / +0x020: PointerCaps (Monochrome|Color)
    out[0x018..0x01C].copy_from_slice(&64u32.to_le_bytes());
    out[0x01C..0x020].copy_from_slice(&64u32.to_le_bytes());
    out[0x020..0x024].copy_from_slice(&0x7u32.to_le_bytes());
    // +0x038: MaxQueuedFlipOnVSync = 1, +0x03c: FlipCaps (exact stock 0x1419511de..0x1419511ff = 0x3b)
    out[0x038..0x03C].copy_from_slice(&1u32.to_le_bytes());
    out[0x03C..0x040].copy_from_slice(&0x3bu32.to_le_bytes());
    // +0x040: SchedulingCaps (matches stock nvlddmkm.sys 0x14195125d = 0x4f)
    out[0x040..0x044].copy_from_slice(&0x4fu32.to_le_bytes());
    // +0x044: MemoryManagementCaps (OutOfOrderLock|DedicatedPaging|Paging|CrossAdapter|VA|GpuMmu|CrossAdapterTexture = 0x77)
    out[0x044..0x048].copy_from_slice(&0x0000_0077u32.to_le_bytes());
    // 141951275 reads the same selection as physical adapter query 15.
    out[0x048..0x04C].copy_from_slice(&crate::wddm_state::PAGING_NODE.to_le_bytes());
    // +0x04c: GpuEngineTopology.NbAsymetricProcessingNodes
    out[0x04C..0x050].copy_from_slice(&crate::wddm_state::SCHEDULER_NODES.to_le_bytes());
    // +0x150: WDDMVersion
    out[0x150..0x154].copy_from_slice(&model.to_le_bytes());
    if out.len() >= 0x218 {
        // 141951702 checks both the capability and a live, mapped
        // role-1 descriptor. Missing descriptor => DMA boundary.
        let (graphics, compute) = caps.granularity(type_one_flags);
        out[0x210..0x214].copy_from_slice(&graphics.to_le_bytes());
        out[0x214..0x218].copy_from_slice(&compute.to_le_bytes());
    }
    if out.len() >= 0x220 {
        // Exact stock nvlddmkm.sys 0x1419516f4..0x14195178b:
        // +0x218 SupportNonVGA, +0x219 SupportSmoothRotation, +0x21a SupportPerEngineTDR,
        // +0x21b SupportDirectFlip, +0x21f HybridDiscrete
        // (+0x21d SupportRuntimePowerManagement requires DxgkDdiSetPowerComponentFState -> Subsystem 7)
        out[0x218] = 1;
        out[0x219] = 1;
        out[0x21a] = 1;
        out[0x21b] = 1;
        out[0x21f] = 1;
    }
    if out.len() >= 0x239 {
        // +0x238: SupportSurpriseRemoval = TRUE
        out[0x238] = 1;
    }
    if out.len() >= 0x244 {
        // +0x240: MiscCaps = SupportContextlessPresent (0x1) | NoHybridDiscreteDListDllSupport (0x20)
        out[0x240..0x244].copy_from_slice(&0x1u32.to_le_bytes());
    }
    Ok(())
}

/// Populates exact x64 WDK `DXGK_QUERYSEGMENTOUT4` (`DXGKQAITYPE_QUERYSEGMENT4 = 11`, `0x28` B)
/// header. Keep both queries consistent with the 621.01 default at
/// 0x141955ba9..be0 and 0x1419518f0. Segment IDs start at one.
pub fn fill_query_segment4_header(out: &mut [u8]) -> Result<(), NvStatus> {
    if out.len() < 0x28 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    fill_segment_header(out)
}

/// Types 2, 5 and 11 share these first 0x20 bytes. Only type 11
/// has a stride after the paging buffer fields.
pub fn fill_segment_header(out: &mut [u8]) -> Result<(), NvStatus> {
    if out.len() < 0x20 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    // 141955ba7 publishes count only on the discovery pass. The
    // descriptor pointer and caller-supplied stride survive both passes.
    if out[8..16] == [0; 8] {
        out[0..4].copy_from_slice(&crate::segments::COUNT.to_le_bytes());
    }
    out[0x10..0x14].copy_from_slice(&crate::segments::APERTURE.to_le_bytes());
    out[0x14..0x18].copy_from_slice(&crate::paging::DMA_SIZE.to_le_bytes());
    out[0x18..0x1c].copy_from_slice(&(crate::paging::PRIVATE_SIZE as u32).to_le_bytes());
    Ok(())
}

/// 621.01 P03 QAI `NodePerfData` (`1419551f0`): exact `0x2C`-byte output,
/// clearing only `[0x00..0x24)` and preserving `MaxTransitionLatency` (`[0x24..0x2C)`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NodePerfData {
    pub current_khz: u32,
    pub max_khz: u32,
    pub voltage_uv: u32,
    pub voltage_max_uv: u32,
}

impl NodePerfData {
    pub const SIZE: usize = 0x2c;
    pub const CLEAR_LEN: usize = 0x24;

    pub fn encode(self, out: &mut [u8]) -> Result<(), NvStatus> {
        if out.len() != Self::SIZE {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        out[..Self::CLEAR_LEN].fill(0);
        let cur_hz = u64::from(self.current_khz) * 1_000;
        let max_hz = u64::from(self.max_khz) * 1_000;
        let cur_mv = self.voltage_uv / 1_000;
        let max_mv = self.voltage_max_uv / 1_000;
        out[0x00..0x08].copy_from_slice(&cur_hz.to_le_bytes());
        out[0x08..0x10].copy_from_slice(&max_hz.to_le_bytes());
        out[0x10..0x18].copy_from_slice(&max_hz.to_le_bytes());
        out[0x18..0x1c].copy_from_slice(&cur_mv.to_le_bytes());
        out[0x1c..0x20].copy_from_slice(&max_mv.to_le_bytes());
        out[0x20..0x24].copy_from_slice(&max_mv.to_le_bytes());
        Ok(())
    }
}

/// 621.01 P03 QAI `AdapterPerfData` (`141953090`): exact `0x35`-byte packed output,
/// clearing all 53 bytes after validation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AdapterPerfData {
    pub memory_khz: u32,
    pub memory_max_khz: u32,
    pub fan_rpm: u32,
    pub power_deci_pct: u32,
    pub temp_deci_c: u32,
}

impl AdapterPerfData {
    pub const SIZE: usize = 0x35;

    /// `1419536d2`: `floor((raw * 1000 mod 2^32) / reference)`, zero if `reference == 0`.
    pub const fn scale_power_deci_pct(raw: u32, reference: u32) -> u32 {
        match raw.wrapping_mul(1_000).checked_div(reference) {
            Some(v) => v,
            None => 0,
        }
    }

    /// `141953a3e`: Q8 Celsius to deci-Celsius `(raw * 10 mod 2^32) >> 8`.
    pub const fn scale_temp_q8_deci_c(raw_q8: u32) -> u32 {
        raw_q8.wrapping_mul(10) >> 8
    }

    pub fn encode(self, out: &mut [u8]) -> Result<(), NvStatus> {
        if out.len() != Self::SIZE {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        out.fill(0);
        let cur_hz = u64::from(self.memory_khz) * 1_000;
        let max_hz = u64::from(self.memory_max_khz) * 1_000;
        out[0x00..0x08].copy_from_slice(&cur_hz.to_le_bytes());
        out[0x08..0x10].copy_from_slice(&max_hz.to_le_bytes());
        out[0x10..0x18].copy_from_slice(&max_hz.to_le_bytes());
        out[0x28..0x2c].copy_from_slice(&self.fan_rpm.to_le_bytes());
        out[0x2c..0x30].copy_from_slice(&self.power_deci_pct.to_le_bytes());
        out[0x30..0x34].copy_from_slice(&self.temp_deci_c.to_le_bytes());
        Ok(())
    }
}

/// 621.01 UMDRIVERPRIVATE A12 (`141955c60`): GR context header (`+0x6fc3`,
/// `+0x6fc7`) and up to 8 ZCULL slots (`+0x6fcb + 0x28*i`, `0x2080_1206`).
/// Zero-fills the entire `0x148`-byte region `[+0x6fc3, +0x710b)`, writes both
/// cached header DWORDs unconditionally before checking `subdevice_count`, and
/// continues across per-slot query failures with sticky `INSUFFICIENT_RESOURCES`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GrZcullSection {
    pub header_3b40: u32,
    pub header_3b44: u32,
    pub subdevice_count: u32,
}

impl GrZcullSection {
    pub const START: usize = 0x6fc3;
    pub const SIZE: usize = 0x148;
    pub const END: usize = Self::START + Self::SIZE; // 0x710b
    pub const SLOTS_START: usize = 0x6fcb;
    pub const SLOT_STRIDE: usize = 0x28;
    pub const MAX_SLOTS: usize = 8;

    pub fn write(
        self,
        out: &mut [u8],
        mut query: impl FnMut(usize) -> Option<[u32; 10]>,
    ) -> Result<(), NvStatus> {
        if out.len() < Self::END {
            return Err(NvStatus::INVALID_ARGUMENT);
        }
        out[Self::START..Self::END].fill(0);
        out[0x6fc3..0x6fc7].copy_from_slice(&self.header_3b40.to_le_bytes());
        out[0x6fc7..0x6fcb].copy_from_slice(&self.header_3b44.to_le_bytes());
        let mut status = Ok(());
        let count = (self.subdevice_count as usize).min(Self::MAX_SLOTS);
        for i in 0..count {
            if let Some(words) = query(i) {
                let base = Self::SLOTS_START + i * Self::SLOT_STRIDE;
                for (w, val) in words.iter().enumerate() {
                    let off = base + w * 4;
                    out[off..off + 4].copy_from_slice(&val.to_le_bytes());
                }
            } else {
                status = Err(NvStatus::INSUFFICIENT_RESOURCES);
            }
        }
        status
    }
}

/// 621.01 UMDRIVERPRIVATE A32 (`1419564e6..526`): normalized DWORD adapter
/// flags at `+0xccd4` and `+0xccd8` from capability bit 68 (second QWORD bit 4)
/// and `adapter+0x1224a`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdapterFeatureFlags {
    /// Capability bit 68 (`(cap_qword1 >> 4) & 1 != 0`).
    pub cap68: bool,
    /// `adapter+0x1224a` secondary gate for `+0xccd8`.
    pub flag_1224a: bool,
}

impl AdapterFeatureFlags {
    pub const fn pair(self) -> (u32, u32) {
        let ccd4 = if self.cap68 { 1 } else { 0 };
        let ccd8 = if self.flag_1224a && self.cap68 { 1 } else { 0 };
        (ccd4, ccd8)
    }

    pub fn write(self, out: &mut [u8]) {
        if out.len() < UMDRIVERPRIVATE_SIZE_621 {
            return;
        }
        let (ccd4, ccd8) = self.pair();
        out[0xccd4..0xccd8].copy_from_slice(&ccd4.to_le_bytes());
        out[0xccd8..0xccdc].copy_from_slice(&ccd8.to_le_bytes());
    }
}

/// 621.01 UMDRIVERPRIVATE A14 (`14195775e..875`): conditional pair at
/// `+0x731f` and `+0x7323` preceding the node table (`+0x7327`). Uses cached
/// `adapter+0x21130` when global bit 2, `out+0x14 != 0`, and `v2a8()` all hold;
/// otherwise falls back to RM `0x2080_0102` (`+8`/`+0x10`) and preserves
/// initialized zeros on RM failure without failing the outer reply.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreNodePair {
    pub global_bit2: bool,
    pub out_plus14_nonzero: bool,
    pub v2a8_ready: bool,
    pub cached_21130: u64,
}

impl PreNodePair {
    pub const fn uses_cache(self) -> bool {
        self.global_bit2 && self.out_plus14_nonzero && self.v2a8_ready
    }

    pub fn write(self, out: &mut [u8], rm_20800102: impl FnOnce() -> Option<(u32, u32)>) {
        if out.len() < 0x7327 {
            return;
        }
        let pair = if self.uses_cache() {
            Some((self.cached_21130 as u32, (self.cached_21130 >> 32) as u32))
        } else {
            rm_20800102()
        };
        if let Some((lo, hi)) = pair {
            out[0x731f..0x7323].copy_from_slice(&lo.to_le_bytes());
            out[0x7323..0x7327].copy_from_slice(&hi.to_le_bytes());
        }
    }
}

/// 621.01 UMDRIVERPRIVATE A28/A29 (`141976050`, `141957328..457`):
/// lazy cached descriptor payload (`+0xbce8` length DWORD, `+0xbcec..+0xcc8a` `0xf9e`-byte
/// capacity). Keeps zero vendor data; models exact lazy-init, oversize/alloc/fetch failure
/// cleanup, zero-length preservation, and bounded copy/zeroing semantics with synthetic buffers.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CachedPrivateBlob {
    pub populated: bool,
    pub len: u32,
}

impl CachedPrivateBlob {
    pub const LEN_OFFSET: usize = 0xbce8;
    pub const DATA_OFFSET: usize = 0xbcec;
    pub const MAX_LEN: usize = 0x0f9e;
    pub const STATUS_INSUFFICIENT_RESOURCES: u32 = 0xC000_009A;

    /// `141976050`: lazily queries size, validates `<= 0xf9e`, allocates, and fetches payload.
    /// Idempotent when `self.populated` is already true. Cleans up and clears `len = 0` on
    /// oversize, allocation failure, or fetch failure.
    pub fn populate(
        &mut self,
        backing: &mut [u8],
        query_size: impl FnOnce() -> Result<u32, u32>,
        alloc_ok: bool,
        fetch: impl FnOnce(&mut [u8]) -> Result<(), u32>,
    ) -> Result<(), u32> {
        if self.populated {
            return Ok(());
        }
        let size = query_size()?;
        if size as usize > Self::MAX_LEN || size as usize > backing.len() || !alloc_ok {
            self.len = 0;
            return Err(Self::STATUS_INSUFFICIENT_RESOURCES);
        }
        if let Err(err) = fetch(&mut backing[..size as usize]) {
            self.populated = false;
            self.len = 0;
            return Err(err);
        }
        self.populated = true;
        self.len = size;
        Ok(())
    }

    /// `141957328..457`: publishes length at `+0xbce8` and payload at `+0xbcec..+0xcc8a`.
    /// Skips publication if `!self.populated`. When `self.len == 0`, leaves `+0xbcec..`
    /// untouched. When `self.len > 0xf9e` or `backing` is shorter, zeroes all `0xf9e` bytes.
    pub fn publish(self, backing: Option<&[u8]>, out: &mut [u8]) {
        if out.len() < UMDRIVERPRIVATE_SIZE_621 || !self.populated {
            return;
        }
        out[Self::LEN_OFFSET..Self::LEN_OFFSET + 4].copy_from_slice(&self.len.to_le_bytes());
        let len = self.len as usize;
        if len == 0 {
            return;
        }
        let dst = &mut out[Self::DATA_OFFSET..Self::DATA_OFFSET + Self::MAX_LEN];
        match backing {
            Some(src) if len <= Self::MAX_LEN && len <= src.len() => {
                dst[..len].copy_from_slice(&src[..len]);
            }
            _ => {
                dst.fill(0);
            }
        }
    }
}

/// 621.01 UMDRIVERPRIVATE A20 (`141975c6c..ca5`):
/// reads registry key `EnableGR1374` (`14195a0e0`), defaulting to `0` on negative status,
/// and updates bit 0 of `u32[reply + 0x7d47]` (`process_table + 0xd8`) while preserving bits `1..=31`.
/// When `has_process_owner` (`adapter + 0x930 != 0`) is false, leaves `reply + 0x7d47` untouched.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ProcessPolicy {
    pub has_process_owner: bool,
    pub query_status: i32,
    pub enable_gr1374_raw: u32,
}

impl ProcessPolicy {
    pub const OFFSET: usize = 0x7d47;

    pub fn write(self, out: &mut [u8]) {
        if out.len() < UMDRIVERPRIVATE_SIZE_621 || !self.has_process_owner {
            return;
        }
        let effective = if self.query_status >= 0 {
            self.enable_gr1374_raw
        } else {
            0
        };
        let cur = u32::from_le_bytes([
            out[Self::OFFSET],
            out[Self::OFFSET + 1],
            out[Self::OFFSET + 2],
            out[Self::OFFSET + 3],
        ]);
        let next = (cur & !1) | u32::from(effective != 0);
        out[Self::OFFSET..Self::OFFSET + 4].copy_from_slice(&next.to_le_bytes());
    }
}

/// 621.01 UMDRIVERPRIVATE A21/A22 (`1419579e7..ad0`) display source & record enumeration:
/// - Skips all callbacks when `display_present` is false.
/// - Invokes `enumerate_sources(&mut out[0x9e4b..0xadcf])`, reads count at `+0xadcb`, clamps to `0..=16`.
/// - For each `i in 0..count.min(16)`, copies key `u32[+0x9e5b + i * 0xf8]` into
///   `u32[+0x7d4b + i * 0x210]` and invokes `expand_record(i, &mut out[+0x7d4b + i * 0x210..+0x210])`,
///   continuing across partial failures.
/// - Unconditionally invokes `finalize(&mut out[0xaddb..])` even when `count == 0`.
pub struct DisplayPrivateEnumeration;

impl DisplayPrivateEnumeration {
    pub const MAX_RECORDS: usize = 16;
    pub const DEST_BASE: usize = 0x7d4b;
    pub const DEST_STRIDE: usize = 0x210;
    pub const SRC_BASE: usize = 0x9e4b;
    pub const SRC_KEY_BASE: usize = 0x9e5b;
    pub const SRC_STRIDE: usize = 0xf8;
    pub const COUNT_OFFSET: usize = 0xadcb;
    pub const FINAL_OFFSET: usize = 0xaddb;

    pub fn run(
        display_present: bool,
        out: &mut [u8],
        mut enumerate_sources: impl FnMut(&mut [u8]) -> bool,
        mut expand_record: impl FnMut(usize, &mut [u8]) -> bool,
        mut finalize: impl FnMut(&mut [u8]),
    ) -> usize {
        if out.len() < UMDRIVERPRIVATE_SIZE_621 || !display_present {
            return 0;
        }
        let _ = enumerate_sources(&mut out[Self::SRC_BASE..Self::COUNT_OFFSET + 4]);
        let raw_count = u32::from_le_bytes([
            out[Self::COUNT_OFFSET],
            out[Self::COUNT_OFFSET + 1],
            out[Self::COUNT_OFFSET + 2],
            out[Self::COUNT_OFFSET + 3],
        ]) as usize;
        let count = raw_count.min(Self::MAX_RECORDS);
        for i in 0..count {
            let key_off = Self::SRC_KEY_BASE + i * Self::SRC_STRIDE;
            let dst_off = Self::DEST_BASE + i * Self::DEST_STRIDE;
            let key = [
                out[key_off],
                out[key_off + 1],
                out[key_off + 2],
                out[key_off + 3],
            ];
            out[dst_off..dst_off + 4].copy_from_slice(&key);
            let _ = expand_record(i, &mut out[dst_off..dst_off + Self::DEST_STRIDE]);
        }
        finalize(&mut out[Self::FINAL_OFFSET..]);
        count
    }
}

/// 621.01 UMDRIVERPRIVATE A03/A06/A07 base serializer (`141950510`, destination `reply + 0x20`):
/// - `14195066a..682`: splits `cache+0x1824` into `reply+0x00ec` (`& !0xf`) and `reply+0x00f0` (`& 0xf`).
/// - `141950756..76c`, `141950d0b..ed1`: merges selected bits from `cache+0x04`, `cache+0x1874`,
///   `cache+0x1878`, and `cache+0x188c` into `reply+0x189f` (`dst+0x187f`) and `reply+0x18b7`
///   (`dst+0x1897`), preserving untouched bits, and writes `reply+0x18af`/`reply+0x18b3`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BasePrivateFields {
    pub cache_1824: u32,
    pub flags_04: u32,
    pub flags_1874: u32,
    pub byte_1878: u8,
    pub byte_188c: u8,
}

impl BasePrivateFields {
    const MASK_189F_FROM_04_SHR5: u32 = 0x0000_00fc; // bits 2,3,4,5,6,7
    const MASK_189F_FROM_04_SHL5: u32 = 0x1e00_0000; // bits 25,26,27,28

    /// Computes the merged DWORD at `reply+0x189f` (`dst+0x187f`), preserving untouched bits.
    pub const fn merge_189f(self, existing: u32) -> u32 {
        let mut v = existing;
        // bits 0..=1 from cache+0x1874
        v = (v & !0x3) | (self.flags_1874 & 0x3);
        // bits 2..=7 from flags_04 >> 5
        v = (v & !Self::MASK_189F_FROM_04_SHR5)
            | ((self.flags_04 >> 5) & Self::MASK_189F_FROM_04_SHR5);
        // bit 8 from byte_188c bit 0
        v = (v & !0x100) | (((self.byte_188c as u32) << 8) & 0x100);
        // bit 9 from flags_04 >> 4
        v = (v & !0x200) | ((self.flags_04 >> 4) & 0x200);
        // bit 14 from byte_1878 != 0
        v = if self.byte_1878 != 0 {
            v | 0x4000
        } else {
            v & !0x4000
        };
        // bit 19 from flags_04 << 3
        v = (v & !0x8_0000) | ((self.flags_04 << 3) & 0x8_0000);
        // bit 21 from flags_04 << 4
        v = (v & !0x20_0000) | ((self.flags_04 << 4) & 0x20_0000);
        // bits 25..=28 from flags_04 << 5
        v = (v & !Self::MASK_189F_FROM_04_SHL5)
            | ((self.flags_04 << 5) & Self::MASK_189F_FROM_04_SHL5);
        v
    }

    /// Computes the merged DWORD at `reply+0x18b7` (`dst+0x1897`), preserving untouched bits.
    pub const fn merge_18b7(self, existing: u32) -> u32 {
        (existing & !0xe) | ((self.flags_04 >> 3) & 0xe)
    }

    pub fn write(self, out: &mut [u8]) {
        if out.len() < UMDRIVERPRIVATE_SIZE_621 {
            return;
        }
        out[0x00ec..0x00f0].copy_from_slice(&(self.cache_1824 & !0xf).to_le_bytes());
        out[0x00f0..0x00f4].copy_from_slice(&(self.cache_1824 & 0xf).to_le_bytes());
        let cur_189f = u32::from_le_bytes([out[0x189f], out[0x18a0], out[0x18a1], out[0x18a2]]);
        out[0x189f..0x18a3].copy_from_slice(&self.merge_189f(cur_189f).to_le_bytes());
        out[0x18af..0x18b3].copy_from_slice(&(self.flags_04 & 1).to_le_bytes());
        out[0x18b3..0x18b7].copy_from_slice(&((self.flags_04 >> 2) & 1).to_le_bytes());
        let cur_18b7 = u32::from_le_bytes([out[0x18b7], out[0x18b8], out[0x18b9], out[0x18ba]]);
        out[0x18b7..0x18bb].copy_from_slice(&self.merge_18b7(cur_18b7).to_le_bytes());
    }
}

/// 621.01 UMDRIVERPRIVATE A34 (`1419563a0..3e2`, `141956da8..feb`):
/// unconditional 64-bit fields at `+0xcdd0`, `+0xcdd8`, `+0xcde0` plus
/// cap-bit-36-gated `+0xb988` (`min(candidate, align_up(floor(q * 20 / 100), 1 MiB))`)
/// and `+0xb990` (`if p_flag { q } else { 0 }`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WideMemoryFields {
    pub cap36: bool,
    pub p_flag: bool,
    pub q_val: u64,
    pub field_4650: u64,
    pub segment_v230: u64,
    pub field_d010: u64,
    pub field_3c88: u64,
}

impl WideMemoryFields {
    /// `141956e62..f79`: `align_up(floor((q * 20 mod 2^64) / 100), 0x10_0000)`.
    pub const fn aligned_cap(q_val: u64) -> u64 {
        let raw = q_val.wrapping_mul(20) / 100;
        raw.wrapping_add(0x000f_ffff) & !0x000f_ffff
    }

    pub const fn b988(self) -> u64 {
        if !self.cap36 {
            return 0;
        }
        let candidate = if self.p_flag {
            self.q_val
        } else {
            self.field_4650.wrapping_sub(self.segment_v230)
        };
        let cap = Self::aligned_cap(self.q_val);
        if candidate < cap {
            candidate
        } else {
            cap
        }
    }

    pub const fn b990(self) -> u64 {
        if self.p_flag {
            self.q_val
        } else {
            0
        }
    }

    pub fn write(self, out: &mut [u8]) {
        if out.len() < UMDRIVERPRIVATE_SIZE_621 {
            return;
        }
        out[0xb988..0xb990].copy_from_slice(&self.b988().to_le_bytes());
        out[0xb990..0xb998].copy_from_slice(&self.b990().to_le_bytes());
        out[0xcdd0..0xcdd8].copy_from_slice(&self.segment_v230.to_le_bytes());
        out[0xcdd8..0xcde0].copy_from_slice(&self.field_d010.to_le_bytes());
        out[0xcde0..0xcde8].copy_from_slice(&self.field_3c88.to_le_bytes());
    }
}

/// 621.01 141956cad..141956daf (A24) and 141957045..141957075 (A26).
/// Writes the four QWORD memory sizes at +b968/+b970/+b978/+b980 and
/// projects their low DWORDs into +bcc4/+bcc8/+bccc/+bcd0 without saturation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemorySizes {
    pub local_total: u64,
    pub local_base: u64,
    pub local_reserved: u64,
    pub aperture_budget: u64,
    /// Optional `adapter+0xd548` source; when present, `+b980` stores
    /// `value.wrapping_add(1)` and `+bcd0` stores its low DWORD.
    pub limit_minus_one: Option<u64>,
}

impl MemorySizes {
    pub fn write(self, out: &mut [u8]) {
        if out.len() < UMDRIVERPRIVATE_SIZE_621 {
            return;
        }
        let local_available = if self.local_base > self.local_reserved {
            self.local_base.wrapping_sub(self.local_reserved)
        } else {
            0
        };
        let extra = self.limit_minus_one.map_or(0, |v| v.wrapping_add(1));
        out[0xb968..0xb970].copy_from_slice(&self.local_total.to_le_bytes());
        out[0xb970..0xb978].copy_from_slice(&local_available.to_le_bytes());
        out[0xb978..0xb980].copy_from_slice(&self.aperture_budget.to_le_bytes());
        out[0xb980..0xb988].copy_from_slice(&extra.to_le_bytes());
        out[0xbcc4..0xbcc8].copy_from_slice(&(self.local_total as u32).to_le_bytes());
        out[0xbcc8..0xbccc].copy_from_slice(&(local_available as u32).to_le_bytes());
        out[0xbccc..0xbcd0].copy_from_slice(&(self.aperture_budget as u32).to_le_bytes());
        out[0xbcd0..0xbcd4].copy_from_slice(&(extra as u32).to_le_bytes());
    }
}

/// 621.01 UMDRIVERPRIVATE A27 (`14195707c..09e`, `14195757e..58b`),
/// A30 (`14195713a..221`), and A35 (`141957bca..c68`) selectors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PrivateSelectors {
    /// Capability bit 78 (second qword bit 14) gating `+0xbcd8`.
    pub cap78: bool,
    /// `adapter+0x3b58`: shift input (`& 63`) for `+0xbcd8` and raw DWORD at `+0xbce0`.
    pub field_3b58: u32,
    /// `adapter+0x3b5c`: raw DWORD at `+0xbce4`.
    pub field_3b5c: u32,
    /// Raw EAX from `adapter.v1d8().v3f8()` written to `+0xcc8c` without normalization.
    pub v3f8_raw: u32,
    /// `adapter+0x1224a` outer gate for final selector `+0xcde8`.
    pub flag_1224a: bool,
    /// `adapter+0xd564` model threshold (`>= 0x2900`) for `+0xcde8`.
    pub model_d564: u32,
    /// `adapter+0xbe6e` secondary byte for `+0xcde8`.
    pub flag_be6e: bool,
}

impl PrivateSelectors {
    /// Final A35 selector truth table at `141957c19..c5d`.
    pub const fn final_selector(self) -> u32 {
        if !self.flag_1224a {
            0
        } else if self.model_d564 >= 0x2900 || self.flag_be6e {
            2
        } else {
            1
        }
    }

    pub fn write(self, out: &mut [u8]) {
        if out.len() < UMDRIVERPRIVATE_SIZE_621 {
            return;
        }
        if self.cap78 {
            let mask = 1u64 << (self.field_3b58 & 63);
            out[0xbcd8..0xbce0].copy_from_slice(&mask.to_le_bytes());
        }
        out[0xbce0..0xbce4].copy_from_slice(&self.field_3b58.to_le_bytes());
        out[0xbce4..0xbce8].copy_from_slice(&self.field_3b5c.to_le_bytes());
        out[0xcc90..0xcc94].copy_from_slice(&1u32.to_le_bytes());
        out[0xcc8c..0xcc90].copy_from_slice(&self.v3f8_raw.to_le_bytes());
        out[0xcde8..0xcdec].copy_from_slice(&self.final_selector().to_le_bytes());
    }

    /// 621.01 141952252..28d: post-helper override for adapter types 4 and 5
    /// on the full 0xcdf8 reply. Clears bit 22 of +189f and zeroes +cc8c while
    /// preserving +cc90.
    pub fn apply_adapter_type_override(adapter_type: u32, out: &mut [u8]) {
        if out.len() != UMDRIVERPRIVATE_SIZE_621 || !matches!(adapter_type, 4 | 5) {
            return;
        }
        let flags = u32::from_le_bytes(out[0x189f..0x18a3].try_into().unwrap());
        out[0x189f..0x18a3].copy_from_slice(&(flags & !0x0040_0000).to_le_bytes());
        out[0xcc8c..0xcc90].copy_from_slice(&0u32.to_le_bytes());
    }
}

/// 621.01 UMDRIVERPRIVATE A18 (`14195636c..47b`, `14195791b..9e2`) conditional
/// flag block at `+0x7c53`, `+0x7c57`, and `+0x7c5b..+0x7c6f`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConditionalFlags {
    pub model_d564: u32,
    pub request_flags24: u32,
}

impl ConditionalFlags {
    pub const fn pair(self) -> (u32, u32) {
        let ccc8 = if self.model_d564 >= 0x2200 && (self.request_flags24 & 1) != 0 {
            1
        } else {
            0
        };
        let cccc = if self.model_d564 >= 0x2400 {
            (self.request_flags24 >> 1) & 1
        } else {
            0
        };
        (ccc8, cccc)
    }

    pub fn write(
        self,
        out: &mut [u8],
        provider: Option<impl FnOnce(bool) -> (u32, u32, u8, [u8; 20])>,
    ) {
        if out.len() < UMDRIVERPRIVATE_SIZE_621 {
            return;
        }
        let (ccc8, cccc) = self.pair();
        out[0xccc8..0xcccc].copy_from_slice(&ccc8.to_le_bytes());
        out[0xcccc..0xccd0].copy_from_slice(&cccc.to_le_bytes());
        out[0x7c53..0x7c6f].fill(0);
        let Some(query) = provider else {
            return;
        };
        let (value_7c53, t, r, record) = query(ccc8 != 0 || cccc != 0);
        out[0x7c53..0x7c57].copy_from_slice(&value_7c53.to_le_bytes());
        let flags = u32::from(t == 1) | (u32::from(r) << 1);
        out[0x7c57..0x7c5b].copy_from_slice(&flags.to_le_bytes());
        out[0x7c5b..0x7c6f].copy_from_slice(&record);
    }
}

/// 621.01 UMDRIVERPRIVATE A01 (`+a8/+ac/+b0`) and A02 (`+b4..+d7`) clock and
/// performance-row serializer (`14194e550`, `141956654..1419566c5`).
/// Index 0 = public selector 1, index 1 = public selector 4, index 2 = public selector 8.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DomainClockInput {
    pub enabled: bool,
    /// Scaling factor from `0x2080_9064` (`+0xc`); applied as `floor(raw * factor / 100)`.
    pub factor: u32,
    /// Current clock (kHz) from snapshot (already scaled) or RM (`20801037`/`20809004`).
    pub current_raw: u32,
    pub current_from_snapshot: bool,
    /// Raw performance rows 1 and 2 from `0x2080_a028`.
    pub row1_raw: u32,
    pub row2_raw: u32,
    /// Optional raw row 3 from `0x2080_a026`; `None` falls back to `row1_raw` (`14194f789`).
    pub row3_raw: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ClockTelemetry {
    pub domains: [DomainClockInput; 3],
    /// Optional selector-4 cap from `0x2080_a06e` (`u32::MAX` = uncapped).
    pub selector4_cap: u32,
}

impl ClockTelemetry {
    const fn scale(raw: u32, factor: u32) -> u32 {
        ((raw as u64).wrapping_mul(factor as u64) / 100) as u32
    }

    pub fn write(self, out: &mut [u8]) {
        if out.len() < 0x00d8 {
            return;
        }
        for (idx, d) in self.domains.iter().enumerate() {
            let off = idx * 4;
            if !d.enabled {
                for base in [0x00a8, 0x00b4, 0x00c0, 0x00cc] {
                    out[base + off..base + off + 4].copy_from_slice(&0u32.to_le_bytes());
                }
                continue;
            }
            let current = if d.current_from_snapshot {
                d.current_raw
            } else {
                Self::scale(d.current_raw, d.factor)
            };
            let cap = if idx == 1 {
                self.selector4_cap
            } else {
                u32::MAX
            };
            let r1 = Self::scale(d.row1_raw.min(cap), d.factor);
            let r2 = Self::scale(d.row2_raw.min(cap), d.factor);
            let r3 = Self::scale(d.row3_raw.unwrap_or(d.row1_raw).min(cap), d.factor);
            // 141956657..1419566c5 writes +a8 -> +b4 -> +c0 -> +cc per selector.
            out[0x00a8 + off..0x00ac + off].copy_from_slice(&current.to_le_bytes());
            out[0x00b4 + off..0x00b8 + off].copy_from_slice(&r1.to_le_bytes());
            out[0x00c0 + off..0x00c4 + off].copy_from_slice(&r2.to_le_bytes());
            out[0x00cc + off..0x00d0 + off].copy_from_slice(&r3.to_le_bytes());
        }
    }
}

// 621.01 0x1419b3620, 0x1419b69b8. Apply the floor before page
// alignment. A missing physical memory sample cannot establish a budget.
fn system_aperture_budget(system_bytes: u64) -> Option<u64> {
    (system_bytes != 0).then_some((system_bytes >> 1).max(64 << 20) & !0xfff)
}

/// R620 discrete adapter profile with one coherent aperture, no separate
/// reserved-memory segment and no overrides. The private selectors and
/// the VidMm segment must all describe the same physical-memory budget.
pub fn coherent_aperture_bytes(identity: Option<ProbedIdentity>, system_bytes: u64) -> Option<u64> {
    if identity?.gsp_abi != GspAbiVersion::R620 {
        return None;
    }
    // 621.01 0x1419b3620, 0x1419b69b8, 0x1419b48a8. Page-align the
    // half budgets independently, before the policy bit 8 merge at
    // 0x1419b6ccf. They always fit because each is at most 2^63 - 4096.
    system_aperture_budget(system_bytes).map(|half| half * 2)
}

struct SegmentDescription {
    flags: u32,
    size: u64,
    limit: u64,
    cpu: u64,
}

fn segment_description(
    seg_index: u32,
    bar1_phys: u64,
    bar1_size: u64,
    coherent_bytes: Option<u64>,
) -> Result<SegmentDescription, NvStatus> {
    use crate::segments;
    if seg_index >= segments::COUNT {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let (flags, size, limit, cpu) = match seg_index + 1 {
        segments::APERTURE => {
            // Aperture, CacheCoherent, PreservedDuringStandby and
            // NonLocalBudgetGroup. 1419b3e52..7a, 1419b5c6c..77.
            let bytes = segments::aperture_bytes(coherent_bytes);
            (0x0010_0091u32, bytes, bytes, 0)
        }
        segments::LOCAL => {
            let visible = bar1_phys != 0 && bar1_size >= 1 << 20;
            // LocalBudgetGroup (0x0008_0000) | Use64KBPages (0x0000_0800)
            let flags = 0x0008_0800 | if visible { 4 } else { 0 };
            (
                flags,
                segments::local_bytes(bar1_size),
                0,
                if visible { bar1_phys } else { 0 },
            )
        }
        _ => return Err(NvStatus::INVALID_ARGUMENT),
    };
    Ok(SegmentDescription {
        flags,
        size,
        limit,
        cpu,
    })
}

/// 621.01 V200 at 1419b5ea0 and V208 at 1419b5a10. The bank table
/// pointer is caller-owned even when the bank count becomes zero.
pub fn fill_legacy_segment(
    seg_index: u32,
    bar1_phys: u64,
    bar1_size: u64,
    coherent_bytes: Option<u64>,
    version3: bool,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    let (stride, base, flag_offset, mask) = if version3 {
        (0x48, 8, 0, 0x7ff)
    } else {
        (0x38, 0, 0x30, 0x3ff)
    };
    if out.len() < stride {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let d = segment_description(seg_index, bar1_phys, bar1_size, coherent_bytes)?;
    out[base..base + 8].fill(0);
    out[base + 8..base + 16].copy_from_slice(&d.cpu.to_le_bytes());
    out[base + 16..base + 24].copy_from_slice(&d.size.to_le_bytes());
    out[base + 24..base + 28].fill(0);
    out[base + 40..base + 48].copy_from_slice(&d.limit.to_le_bytes());
    if version3 {
        out[0x38..0x40].fill(0);
    }
    let dest = &mut out[flag_offset..flag_offset + 4];
    let saved = u32::from_le_bytes(dest[..].try_into().unwrap());
    dest.copy_from_slice(&((saved & !mask) | (d.flags & mask)).to_le_bytes());
    Ok(())
}

/// 621.01 1419b5bd0, WDDM 2.x descriptor export for the two
/// ordinary ranges. The input index is zero-based. Keep reserved bits,
/// fields belonging to inactive capabilities and stride padding intact.
pub fn fill_segment_descriptor4(
    seg_index: u32,
    bar1_phys: u64,
    bar1_size: u64,
    coherent_bytes: Option<u64>,
    out: &mut [u8],
) -> Result<(), NvStatus> {
    if out.len() < 0x58 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let SegmentDescription {
        flags,
        size,
        limit,
        cpu,
    } = segment_description(seg_index, bar1_phys, bar1_size, coherent_bytes)?;
    // 1419b5c1a..5d52 owns bits 0..13, 16..20 on this interface.
    let saved = u32::from_le_bytes(out[0..4].try_into().unwrap());
    out[..4].copy_from_slice(&((saved & !0x001f_3fff) | flags).to_le_bytes());
    out[8..16].fill(0);
    out[0x10..0x18].copy_from_slice(&size.to_le_bytes());
    out[0x18..0x20].copy_from_slice(&limit.to_le_bytes());
    out[0x20..0x28].fill(0);
    out[0x28..0x30].copy_from_slice(&cpu.to_le_bytes());
    // Absent an RM 2080133c result, both ranges have zero exclusions.
    out[0x38..0x3c].fill(0);
    Ok(())
}

/// Stateless/top-level escape entry point for `DxgkDdiEscape` (dispatches both `NVDA` and `NVWN`).
/// Live GSP-RM RPC transport hook used by `RmServer` when GSP-RM is online.
pub trait GspRpcForwarder {
    /// Sends an RPC `function` with in/out `payload` over the GSP-RM ring and returns
    /// the RPC's `NvStatus` result, updating `payload` in-place with the reply bytes.
    fn forward_rpc(&mut self, function: u32, payload: &mut [u8]) -> Result<NvStatus, NvStatus>;
}

/// Concrete `#![forbid(unsafe_code)]` GSP-RM ring forwarder built over `send_rpc_fragmented_620`
/// and `recv_rpc_reassembled_620` (`CONTINUATION_RECORD` `0x47` capable).
pub struct GspRingForwarder<'a, H: GspBootHost> {
    pub host: &'a mut H,
    pub indices: &'a mut RingIndices,
    pub cmdq_ring: &'a mut [u8],
    pub msgq_ring: &'a mut [u8],
    pub scratch: &'a mut [u8],
    pub max_rpc_bytes: usize,
    pub max_poll_iters: u32,
}

impl<H: GspBootHost> GspRpcForwarder for GspRingForwarder<'_, H> {
    #[inline(never)]
    fn forward_rpc(&mut self, function: u32, payload: &mut [u8]) -> Result<NvStatus, NvStatus> {
        let max_chunk = self
            .max_rpc_bytes
            .max(RPC_HEADER_BYTES + 64)
            .min(MSG_PAGE_BYTES.saturating_sub(0x38));
        let (start_seq, _pkts) = send_rpc_fragmented_620(
            self.host,
            self.indices,
            PRIMARY_QUEUE_ID,
            self.cmdq_ring,
            self.scratch,
            function,
            payload,
            0,
            max_chunk,
        )?;
        self.host.step_device(self.cmdq_ring, self.msgq_ring);
        for _ in 0..self.max_poll_iters.max(1) {
            match recv_rpc_reassembled_620(
                self.host,
                self.indices,
                PRIMARY_QUEUE_ID,
                self.msgq_ring,
                self.scratch,
                function,
                start_seq,
                payload,
            ) {
                Ok((st, _n)) => return Ok(st),
                Err(NvStatus::TIMEOUT) => {
                    self.host.step_device(self.cmdq_ring, self.msgq_ring);
                }
                Err(e) => return Err(e),
            }
        }
        Err(NvStatus::TIMEOUT)
    }
}

/// Dispatches an REA-verified 48-byte `NvlEscapeHeader` packet in-place, optionally forwarding
/// flat `RM_ALLOC`, `RM_CONTROL` and `RM_FREE` calls over live GSP-RM.
#[inline(never)]
pub fn dispatch_nvl_escape_with_gsp(
    server: &mut RmServer,
    identity: Option<ProbedIdentity>,
    mut gsp: Option<&mut dyn GspRpcForwarder>,
    buf: &mut [u8],
) -> Result<usize, NvStatus> {
    if buf.len() < NVL_ESC_HEADER_BYTES {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let hdr = NvlEscapeHeader::decode(&buf[..NVL_ESC_HEADER_BYTES])
        .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
    let total_size = buf.len();

    let abi = identity.map_or(GspAbiVersion::R620, |id| id.gsp_abi);

    // First execute local state/unlock handling so client/object tables remain authoritative.
    let written = server.dispatch_nvl_escape(identity, buf)?;
    if buf[0x2c..0x30] != NVL_ESC_STATUS_SUCCESS.to_le_bytes() {
        return Ok(written);
    }

    // If a live GSP-RM ring is online, forward supported flat RPCs while keeping pointer controls
    // (`gsp_pointer_controls::holds_user_pointer`) strictly CPU-RM local.
    if let Some(ref mut fwd) = gsp {
        let payload = &mut buf[NVL_ESC_HEADER_BYTES..total_size];
        match hdr.escape_id {
            esc_id::RM_ALLOC_INLINE => {
                if payload.len() >= RmAllocInlineHeader::SIZE {
                    let st = fwd.forward_rpc(gsp_func::GSP_RM_ALLOC, payload)?;
                    if let Ok(mut ah) =
                        RmAllocInlineHeader::decode(&payload[..RmAllocInlineHeader::SIZE])
                    {
                        ah.status = st.0;
                        let _ = ah.encode(&mut payload[..RmAllocInlineHeader::SIZE]);
                    }
                }
            }
            esc_id::RM_CONTROL_INLINE => {
                if payload.len() >= RmControlInlineHeader::SIZE {
                    if let Ok(mut ch) =
                        RmControlInlineHeader::decode(&payload[..RmControlInlineHeader::SIZE])
                    {
                        // Only forward flat controls when local unlock controls returned NOT_SUPPORTED
                        // or when the control is flat and not pointer-bearing.
                        let local_answered = ch.status == NvStatus::OK.0;
                        if !local_answered && gsp_pointer_controls::forwards_flat(abi, ch.cmd) {
                            let need = RmControlInlineHeader::SIZE + ch.params_size as usize;
                            if need <= payload.len() {
                                let st = fwd.forward_rpc(
                                    gsp_func::GSP_RM_CONTROL,
                                    &mut payload[RmControlInlineHeader::SIZE..need],
                                )?;
                                ch.status = st.0;
                                let _ = ch.encode(&mut payload[..RmControlInlineHeader::SIZE]);
                            }
                        }
                    }
                }
            }
            esc_id::RM_FREE => {
                let _ = fwd.forward_rpc(gsp_func::FREE, payload)?;
            }
            // 1B and 1C are CPU mappings. GPU mappings also go through
            // the resource provider, which owns the actual RPC format.
            _ => {}
        }
    }
    Ok(written)
}

/// Top-level WDDM `DxgkDdiEscape` dispatcher with optional live GSP-RM RPC forwarding.
pub fn dispatch_escape_with_gsp(
    server: &mut RmServer,
    identity: Option<ProbedIdentity>,
    gsp: Option<&mut dyn GspRpcForwarder>,
    buf: &mut [u8],
) -> Result<usize, NvStatus> {
    if buf.len() < 4 {
        return Err(NvStatus::INVALID_ARGUMENT);
    }
    let sig = u32::from_le_bytes(buf[0..4].try_into().unwrap());
    if sig == NVL_ESC_SIGNATURE {
        dispatch_nvl_escape_with_gsp(server, identity, gsp, buf)
    } else if sig == NVWIN_ESCAPE_MAGIC {
        dispatch_native_escape(identity, buf)
    } else {
        Err(NvStatus::NOT_SUPPORTED)
    }
}

pub fn dispatch_escape(
    server: &mut RmServer,
    identity: Option<ProbedIdentity>,
    buf: &mut [u8],
) -> Result<usize, NvStatus> {
    dispatch_escape_with_gsp(server, identity, None, buf)
}

/// Dispatches an internal `nvdriver-windows` diagnostic escape buffer in-place.
pub fn dispatch_native_escape(
    identity: Option<ProbedIdentity>,
    buf: &mut [u8],
) -> Result<usize, NvStatus> {
    if buf.len() < EscapeHeader::SIZE {
        return Err(NvStatus::INVALID_ARGUMENT);
    }

    let mut hdr =
        EscapeHeader::decode(&buf[..EscapeHeader::SIZE]).map_err(|_| NvStatus::INVALID_ARGUMENT)?;
    if hdr.magic != NVWIN_ESCAPE_MAGIC {
        return Err(NvStatus::NOT_SUPPORTED);
    }

    let op = NativeEscapeOp::from_raw(hdr.op).ok_or(NvStatus::NOT_SUPPORTED)?;
    let payload = &mut buf[EscapeHeader::SIZE..];

    let written = match op {
        NativeEscapeOp::QueryVersion => {
            let n = DRIVER_VERSION.len().min(payload.len());
            payload[..n].copy_from_slice(&DRIVER_VERSION[..n]);
            hdr.payload_size = n as u32;
            hdr.status = NvStatus::OK.0;
            n
        }
        NativeEscapeOp::QueryChipIdentity => {
            if payload.len() < 16 {
                return Err(NvStatus::INVALID_ARGUMENT);
            }
            let Some(id) = identity else {
                hdr.status = NvStatus::OBJECT_NOT_FOUND.0;
                hdr.payload_size = 0;
                hdr.encode(&mut buf[..EscapeHeader::SIZE])
                    .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
                return Ok(EscapeHeader::SIZE);
            };
            payload[0..4].copy_from_slice(&id.boot0.to_le_bytes());
            payload[4..8].copy_from_slice(&id.boot42.to_le_bytes());
            payload[8..12].copy_from_slice(&id.boot_id.chip_id.to_le_bytes());
            payload[12..16].copy_from_slice(&(id.arch_family as u32).to_le_bytes());
            hdr.payload_size = 16;
            hdr.status = NvStatus::OK.0;
            16
        }
        NativeEscapeOp::RmAlloc | NativeEscapeOp::RmControl | NativeEscapeOp::RmFree => {
            hdr.payload_size = 0;
            hdr.status = NvStatus::NOT_SUPPORTED.0;
            0
        }
    };

    hdr.encode(&mut buf[..EscapeHeader::SIZE])
        .map_err(|_| NvStatus::INVALID_ARGUMENT)?;
    Ok(EscapeHeader::SIZE + written)
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::gpu::chip_arch::{ArchFamily, BootId};
    use crate::gpu::gsp_boot::GspAbiVersion;
    use nv_win_abi::wddm::{NVL_ESC_CLIENT_SIGNATURE, NVL_ESC_VERSION_1_2};
    use std::vec;

    #[test]
    fn rm_server_alloc_dup_control_free_over_admin_ioctl() {
        let mut srv = RmServer::new();

        // 1. AllocRoot via 0x05000003 wrapped in 12B NvAdminIoctlHeader (0x5c bytes)
        let mut alloc_root_buf = [0u8; 0x5c];
        NvAdminIoctlHeader {
            adapter_id: 1,
            flags: 0,
            escape_size: 0x50,
        }
        .encode(&mut alloc_root_buf[..12])
        .unwrap();
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: 0x50,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_ALLOC_NVOS21,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut alloc_root_buf[12..12 + 0x30])
        .unwrap();
        RmAlloc21 {
            h_root: 0,
            h_parent: 0,
            h_new: 0,
            class: rm_class::NV01_ROOT_CLIENT,
            params: 0,
            status: 0,
            _pad: 0,
        }
        .encode(&mut alloc_root_buf[12 + 0x30..0x5c])
        .unwrap();

        let written = srv.dispatch_admin_ioctl(None, &mut alloc_root_buf).unwrap();
        assert_eq!(written, 0x5c);
        let root_resp = RmAlloc21::decode(&alloc_root_buf[12 + 0x30..0x5c]).unwrap();
        assert_eq!(root_resp.status, NvStatus::OK.0);
        assert_eq!(root_resp.h_root, 0);
        let h_client = root_resp.h_new;
        assert_ne!(h_client, 0);

        // 2. Alloc NV01_DEVICE_0 via the 48-byte form of 0x05000003
        let mut alloc_dev_buf = [0u8; 0x60];
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: 0x60,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_ALLOC_NVOS21,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut alloc_dev_buf[..0x30])
        .unwrap();
        RmAlloc {
            h_root: h_client,
            h_parent: h_client,
            h_new: 0x1001,
            class: rm_class::NV01_DEVICE_0,
            params: 0,
            rights: 0,
            params_size: 0,
            flags: 0,
            status: 0,
        }
        .encode(&mut alloc_dev_buf[0x30..0x60])
        .unwrap();

        srv.dispatch_nvl_escape(None, &mut alloc_dev_buf).unwrap();
        let dev_resp = RmAlloc::decode(&alloc_dev_buf[0x30..0x60]).unwrap();
        assert_eq!(dev_resp.status, NvStatus::OK.0);

        // 3. Free client root via 0x0500000c (NVOS00)
        let mut free_buf = [0u8; 0x40];
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: 0x40,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id: esc_id::RM_FREE,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
        .encode(&mut free_buf[..0x30])
        .unwrap();
        RmFree {
            h_root: h_client,
            h_parent: h_client,
            h_object: h_client,
            status: 0,
        }
        .encode(&mut free_buf[0x30..0x40])
        .unwrap();
        srv.dispatch_nvl_escape(None, &mut free_buf).unwrap();
        let free_resp = RmFree::decode(&free_buf[0x30..0x40]).unwrap();
        assert_eq!(free_resp.status, NvStatus::OK.0);
    }

    #[test]
    fn private_query_rebuilds_full_output_for_every_caller() {
        for size in [UMDRIVERPRIVATE_SIZE_621, UMDRIVERPRIVATE_SIZE_582] {
            let mut clean = vec![0; size];
            fill_umdriver_private(None, 1, 0x600, &mut clean).unwrap();
            for (signature, client) in [
                (NVL_ESC_SIGNATURE, 0x4e56_4458u32),
                (NVL_ESC_SIGNATURE, NVL_ESC_CLIENT_SIGNATURE),
                (NVL_ESC_SIGNATURE, 0x4e56_474c),
                (0, 0),
                (0xa5a5_a5a5, 0xa5a5_a5a5),
            ] {
                let mut reply = vec![0xa5; size];
                for (word, value) in reply.as_chunks_mut::<4>().0.iter_mut().zip([
                    signature,
                    0x10004,
                    size as u32,
                    client,
                    1,
                    0,
                ]) {
                    word.copy_from_slice(&value.to_le_bytes());
                }
                fill_umdriver_private(None, 1, 0x600, &mut reply).unwrap();
                assert_eq!(reply.iter().zip(&clean).position(|(a, b)| a != b), None);
                assert_eq!(&reply[0x0c..0x10], &NVL_ESC_KMD_SIGNATURE.to_le_bytes());
                assert_eq!(&reply[0x10..0x14], &1u32.to_le_bytes());
            }
            for bad in [size - 1, size + 1] {
                let mut out = vec![0x5a; bad];
                assert_eq!(
                    fill_umdriver_private(None, 1, 0x600, &mut out),
                    Err(NvStatus::INVALID_ARGUMENT)
                );
                assert!(out.iter().all(|b| *b == 0x5a));
            }
        }
    }

    #[test]
    fn private_process_table_is_per_query_and_only_in_the_full_gb202_reply() {
        let boot42 = (0x1b2 << 20) | (0xa << 16) | (0x1 << 12);
        let id = ProbedIdentity {
            boot0: 0,
            boot42,
            boot_id: BootId::decode(0, boot42),
            arch_family: ArchFamily::Blackwell2,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: Some("gsp_ga10x.bin"),
        };
        let mut out = vec![0x5a; UMDRIVERPRIVATE_SIZE_621];
        for pid in [0xfedc_0014, 0x1234_0014, 4] {
            fill_umdriver_private(Some(id), 1, 0x600, &mut out).unwrap();
            out[0x7c6e] = 0x71;
            out[0x7d47..0x7d4b].fill(0x39);
            fill_private_empty_process_table(Some(id), pid, &mut out);
            assert_eq!(out[0x7c6e], 0x71);
            assert_eq!(&out[0x7c6f..0x7c73], &pid.to_le_bytes());
            assert!(out[0x7c73..0x7d47].iter().all(|&b| b == 0));
            assert_eq!(&out[0x7d47..0x7d4b], &[0x39; 4]);
        }
        let mut other = id;
        other.boot_id.chip_id = 0x192;
        for (identity, len) in [
            (None, UMDRIVERPRIVATE_SIZE_621),
            (Some(other), UMDRIVERPRIVATE_SIZE_621),
            (Some(id), UMDRIVERPRIVATE_SIZE_582),
            (Some(id), UMDRIVERPRIVATE_COMPACT_SIZE),
        ] {
            out.fill(0x7e);
            fill_private_empty_process_table(identity, 37, &mut out[..len]);
            assert!(out.iter().all(|&b| b == 0x7e));
        }
    }

    #[test]
    fn fills_umdriver_private_for_gb202() {
        let boot42 = (0x1b2 << 20) | (0xa << 16) | (0x1 << 12);
        let id = ProbedIdentity {
            boot0: 0,
            boot42,
            boot_id: BootId::decode(0, boot42),
            arch_family: ArchFamily::Blackwell2,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: Some("gsp_ga10x.bin"),
        };
        let mut out = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
        out[0..4].copy_from_slice(&NVL_ESC_SIGNATURE.to_le_bytes());
        out[0x0c..0x10].copy_from_slice(&NVL_ESC_CLIENT_SIGNATURE.to_le_bytes());

        fill_umdriver_private(Some(id), 1, 0x0100, &mut out).unwrap();
        assert_eq!(u32::from_le_bytes(out[0x1c..0x20].try_into().unwrap()), 0);
        assert_eq!(&out[0x3df8..0x3dfc], &0u32.to_le_bytes());
        assert_eq!(&out[0x3dfc..0x3e00], &1u32.to_le_bytes());
        assert_eq!(&out[0x3e04..0x3e24], &[0; 32]);
        for pos in [0x3e24, 0x3e44] {
            assert_eq!(&out[pos..pos + 4], &0x100u32.to_le_bytes());
        }
        assert_eq!(&out[0xccd4..0xccdc], &[0; 8]);
        assert_eq!(&out[0x20..0x24], &3u32.to_le_bytes());
        assert_eq!(&out[0x24..0x28], &512u32.to_le_bytes());
        assert_eq!(&out[0x20..0x24], &out[0x13d7..0x13db]);
        assert_eq!(&out[0x24..0x28], &out[0x1207..0x120b]);
        for (command, len, start, count) in [
            (0x20801823, 0x1a4, 0x13d3, 52usize),
            (0x20801303, 0x404, 0x11ab, 69usize),
        ] {
            let mut params = vec![0xa5; len];
            params[..4].copy_from_slice(&(count as u32).to_le_bytes());
            for i in 0..count {
                params[4 + i * 8..8 + i * 8].copy_from_slice(&(i as u32).to_le_bytes());
            }
            assert_eq!(
                controls::dispatch_rm_control(Some(id), command, &mut params),
                NvStatus::OK
            );
            assert_eq!(&params[4..4 + 8 * count], &out[start..start + 8 * count]);
            assert!(params[4 + 8 * count..].iter().all(|&x| x == 0xa5));
        }
        assert_eq!(&out[0x100..0x104], &2u32.to_le_bytes());
        assert_eq!(&out[0x124..0x12c], &[0, 0, 0, 0xb, 0x81, 0x10, 6, 0x20]);
        let mut legacy = vec![0; UMDRIVERPRIVATE_SIZE_582];
        fill_umdriver_private(Some(id), 1, 0x0100, &mut legacy).unwrap();
        assert_eq!(&legacy[0x20..0x28], &[0; 8]);
        assert_eq!(&legacy[0xfc..0x104], &[0; 8]);
        assert_eq!(&legacy[0x124..0x143], &[0; 31]);
    }

    fn copy_inventory(ids: &[u32], partners: [u32; 2]) -> engines::EngineInventory {
        let bits = ids.iter().fold(0u64, |b, &x| b | (1 << x));
        let mut inv = engines::EngineInventory::from_compact_mask([bits, 0]).unwrap();
        inv.discover_associations(|cmd, p| {
            assert_eq!(cmd, 0x2080_0147);
            let id = partners[p[8] as usize];
            if id != 0 {
                p[12] = 1;
                p[16..20].copy_from_slice(&id.to_le_bytes());
            }
            Ok(NvStatus::OK)
        });
        inv
    }

    #[test]
    fn compact_copy_nodes_and_private_attachments_use_the_same_survivors() {
        let inv = copy_inventory(&[1, 9, 10, 14, 52, 58], [10, 14]);
        let mut area = [0xab; 0x2117];
        write_engine_attachments(&mut area, &inv);
        for (ordinal, engine) in [(1, 9), (2, 52), (5, 9), (6, 52), (7, 52), (8, 52)] {
            let route = channel_engine(ordinal, Some(&inv)).unwrap();
            assert_eq!(route, ChannelEngine::Copy(engine));
            let off = 39 + ordinal as usize * 0x110 + 12;
            assert_eq!(area[off..off + 4], route.id().to_le_bytes());
        }
        assert_eq!(inv.copy_map().unwrap().ordinary(13), Some(58));
        assert_eq!(channel_engine(0, Some(&inv)), Some(ChannelEngine::Graphics));
        assert_eq!(area[51..55], 10u32.to_le_bytes());
        assert_eq!(channel_engine(u32::MAX, Some(&inv)), None);
    }

    #[test]
    fn no_copy_route_before_discovery_or_when_all_engines_are_reserved() {
        let inv = copy_inventory(&[1, 9, 14], [9, 14]);
        for inventory in [None, Some(&engines::EngineInventory::EMPTY), Some(&inv)] {
            assert_eq!(channel_engine(1, inventory), None);
            assert_eq!(channel_engine(2, inventory), None);
        }
        let mut area = [0xab; 0x2117];
        write_engine_attachments(&mut area, &inv);
        assert_eq!(area[0] & 6, 0);
        assert!(area[39 + 0x110..39 + 3 * 0x110].iter().all(|&b| b == 0));
    }

    #[test]
    fn gb202_attachments_follow_the_same_ordinal_mapping_and_clear_unused_slots() {
        let mut area = vec![0xa5; 0x2118];
        let inv = copy_inventory(&[1, 9, 13, 14], [9, 0]);
        write_engine_attachments(&mut area[..0x2117], &inv);
        assert_eq!(&area[..4], &0x1ffu32.to_le_bytes());
        assert_eq!(&area[4..13], &[0; 9]);
        assert_eq!(&area[13..17], &[1, 2, 2, 2]);
        assert_eq!(&area[17..39], &[0; 22]);
        let expected: [(u32, u32); 9] = [
            (0x1b4, 9),
            (0x1b0, 13),
            (0x1b0, 14),
            (0x1b4, 9),
            (0x1a4, 9),
            (0x1a2, 13),
            (0x1b0, 14),
            (0x1b0, 14),
            (0x1b0, 14),
        ];
        for (i, entry) in area[39..0x2117].as_chunks::<0x110>().0.iter().enumerate() {
            let mut reference = [0; 0x110];
            if let Some(&(flags, engine)) = expected.get(i) {
                reference[..4].copy_from_slice(&flags.to_le_bytes());
                reference[8] = 2;
                reference[12..16].copy_from_slice(&engine.to_le_bytes());
            }
            assert_eq!(*entry, reference);
        }
        assert_eq!(area[0x2117], 0xa5);
    }

    fn make_nvl_hdr(escape_id: u32, size: u32) -> NvlEscapeHeader {
        NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size,
            client_signature: NVL_ESC_CLIENT_SIGNATURE,
            escape_id,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        }
    }

    #[test]
    fn wave5_full_rm_0500_and_kmd_adapter_info_escapes() {
        let mut srv = RmServer::new();
        let boot42 = (0x1b2 << 20) | (0xa << 16) | (0x1 << 12);
        let gb202 = ProbedIdentity {
            boot0: 0,
            boot42,
            boot_id: BootId::decode(0, boot42),
            arch_family: ArchFamily::Blackwell2,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: Some("gsp_ga10x.bin"),
        };

        // 1. 0x01000001 KMD_ADAPTER_INFO (0xc0 B over D3DKMTEscape)
        let mut kmd_buf = [0u8; 0xc0];
        make_nvl_hdr(esc_id::KMD_ADAPTER_INFO, 0xc0)
            .encode(&mut kmd_buf[..0x30])
            .unwrap();
        assert_eq!(
            srv.dispatch_nvl_escape(Some(gb202), &mut kmd_buf).unwrap(),
            0xc0
        );
        assert_eq!(
            u32::from_le_bytes(kmd_buf[0x2c..0x30].try_into().unwrap()),
            NVL_ESC_STATUS_SUCCESS
        );
        let kmd_info = KmdAdapterInfo::decode(&kmd_buf[0x30..0xc0]).unwrap();
        assert_eq!(kmd_info.driver_version_num, 62147);
        assert!(kmd_info.branch_name.starts_with(b"r620_97-3\0"));
        assert!(kmd_info
            .adapter_name
            .starts_with(b"NVIDIA GeForce RTX 5090\0"));

        // 2. 0x0500002a RM_ALLOC_INLINE for NV01_ROOT_CLIENT (0x4c B = 0x30 + 0x18 + 4)
        let mut alloc_inline = [0u8; 0x4c];
        make_nvl_hdr(esc_id::RM_ALLOC_INLINE, 0x4c)
            .encode(&mut alloc_inline[..0x30])
            .unwrap();
        RmAllocInlineHeader {
            h_root: 0,
            h_parent: 0,
            h_new: 0,
            class: rm_class::NV01_ROOT_CLIENT,
            params_size: 4,
            status: 0,
        }
        .encode(&mut alloc_inline[0x30..0x48])
        .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut alloc_inline)
            .unwrap();
        let h_client = u32::from_le_bytes(alloc_inline[0x48..0x4c].try_into().unwrap());
        assert_ne!(h_client, 0);

        // 3. Parameterless Device allocation.
        use nv_win_abi::wddm::{RmAllocContextDma2, RmAllocObject, RmBindContextDma};
        let mut object = [0u8; 0x44];
        make_nvl_hdr(esc_id::RM_ALLOC_OBJECT, 0x44)
            .encode(&mut object[..0x30])
            .unwrap();
        let create = RmAllocObject {
            h_client,
            h_parent: h_client,
            h_new: 0x1001,
            class: rm_class::NV01_DEVICE_0,
            status: 0,
        };
        create.encode(&mut object[0x30..]).unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut object).unwrap();
        assert_eq!(RmAllocObject::decode(&object[0x30..]).unwrap(), create);
        assert!(srv.has_object(h_client, 0x1001));

        // 4. 0x05000010 RM_VID_HEAP_CONTROL (0xe8 B)
        let mut heap_buf = [0u8; 0xe8];
        make_nvl_hdr(esc_id::RM_VID_HEAP_CONTROL, 0xe8)
            .encode(&mut heap_buf[..0x30])
            .unwrap();
        heap_buf[0x30..0x34].copy_from_slice(&h_client.to_le_bytes());
        heap_buf[0x38..0x3c].copy_from_slice(&2u32.to_le_bytes()); // ALLOC_SIZE
        heap_buf[0x68..0x70].copy_from_slice(&(0x10_0000u64).to_le_bytes());
        srv.dispatch_nvl_escape(Some(gb202), &mut heap_buf).unwrap();
        let heap_resp = RmVidHeapControl::decode(&heap_buf[0x30..0xe8]).unwrap();
        // The parent is zero. The attribute word at +38 is not a size.
        assert_eq!(heap_resp.status, NvStatus::OBJECT_NOT_FOUND.0);
        assert_eq!((heap_resp.total, heap_resp.free), (0, 0));
        assert_eq!(srv.vram_used, 0);

        // 5. No synthetic DMA address or reference for a failed mapping.
        use nv_win_abi::wddm::RmMapMemoryDma;
        let mut map_buf = [0; 0x70];
        make_nvl_hdr(esc_id::RM_MAP_MEMORY_DMA, 0x70)
            .encode(&mut map_buf[..0x30])
            .unwrap();
        let mut request = RmMapMemoryDma {
            h_client,
            h_device: 0x1001,
            h_dma: 0x4001,
            h_memory: 0x3001,
            length: 0x10000,
            dma_offset: 0x1000,
            ..Default::default()
        };
        request.encode(&mut map_buf[0x30..]).unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut map_buf).unwrap();
        request.status = NvStatus::OBJECT_NOT_FOUND.0;
        assert_eq!(RmMapMemoryDma::decode(&map_buf[0x30..]).unwrap(), request);
        assert!(!srv.has_object(h_client, 0x3001));
        // Independent input for the following context and share fixtures.
        srv.alloc_reference(h_client, 0x1001, 0x3001, 0x40).unwrap();

        // 6. 0x0500001d ALLOC_CONTEXT_DMA2 + 0x0500001e BIND_CONTEXT_DMA + 0x0500002c SHARE
        let mut ctx_buf = [0u8; 0x68];
        make_nvl_hdr(esc_id::RM_ALLOC_CONTEXT_DMA2, 0x68)
            .encode(&mut ctx_buf[..0x30])
            .unwrap();
        RmAllocContextDma2 {
            h_client,
            h_sub_device: 0,
            h_object_new: 0x5001,
            h_class: 0x0002,
            flags: 0,
            selector: 0,
            h_memory: 0x3001,
            _pad0: 0,
            offset: 0,
            limit: 0x1_0000,
            status: 0,
            _pad1: 0,
        }
        .encode(&mut ctx_buf[0x30..0x68])
        .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut ctx_buf).unwrap();
        assert_eq!(
            RmAllocContextDma2::decode(&ctx_buf[0x30..0x68])
                .unwrap()
                .status,
            0x29
        );

        assert!(!srv.has_object(h_client, 0x5001));
        let mut bind_buf = [0u8; 0x40];
        make_nvl_hdr(esc_id::RM_BIND_CONTEXT_DMA, 0x40)
            .encode(&mut bind_buf[..0x30])
            .unwrap();
        RmBindContextDma {
            h_client,
            h_channel: 0x6001,
            h_ctx_dma: 0x5001,
            status: 0,
        }
        .encode(&mut bind_buf[0x30..0x40])
        .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut bind_buf).unwrap();
        assert_eq!(
            RmBindContextDma::decode(&bind_buf[0x30..0x40])
                .unwrap()
                .status,
            NvStatus::OBJECT_NOT_FOUND.0
        );

        let mut share_buf = [0u8; 0x48];
        make_nvl_hdr(esc_id::RM_SHARE, 0x48)
            .encode(&mut share_buf[..0x30])
            .unwrap();
        RmShare {
            h_client,
            h_object: 0x3001,
            share_policy: 1,
            status: 0,
            _pad: 0,
        }
        .encode(&mut share_buf[0x30..0x48])
        .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut share_buf)
            .unwrap();
        assert_eq!(
            RmShare::decode(&share_buf[0x30..0x48]).unwrap().status,
            NvStatus::OK.0
        );
    }

    #[test]
    fn wave6_rm_controls_for_gb202_and_gv100_preserve_unlocks() {
        use controls::{
            cmd, NVENC_SESSIONS_UNLIMITED, P2P_CAPS_UNLOCKED_MASK, SYSTEM_FEATURES_UNLOCKED_MASK,
        };

        let mut srv = RmServer::new();
        let gb202_boot42 = (0x1b2 << 20) | (0xa << 16) | (0x1 << 12);
        let gb202 = ProbedIdentity {
            boot0: 0,
            boot42: gb202_boot42,
            boot_id: BootId::decode(0, gb202_boot42),
            arch_family: ArchFamily::Blackwell2,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: Some("gsp_ga10x.bin"),
        };
        let gv100_boot0 = (0x140 << 20) | (0xa << 4) | 0x1;
        let gv100_boot42 = (0x140 << 20) | (0xa << 16) | (0x1 << 12);
        let gv100 = ProbedIdentity {
            boot0: gv100_boot0,
            boot42: gv100_boot42,
            boot_id: BootId::decode(gv100_boot0, gv100_boot42),
            arch_family: ArchFamily::Volta,
            gsp_abi: GspAbiVersion::R580,
            gsp_firmware: None,
        };

        // Allocate client via 0x0500002a RM_ALLOC_INLINE
        let mut root = [0u8; 0x4c];
        make_nvl_hdr(esc_id::RM_ALLOC_INLINE, 0x4c)
            .encode(&mut root[..0x30])
            .unwrap();
        RmAllocInlineHeader {
            h_root: 0,
            h_parent: 0,
            h_new: 0,
            class: rm_class::NV01_ROOT_CLIENT,
            params_size: 4,
            status: 0,
        }
        .encode(&mut root[0x30..0x48])
        .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut root).unwrap();
        let h_client = u32::from_le_bytes(root[0x48..0x4c].try_into().unwrap());

        let run_ctrl = |srv: &mut RmServer, id: ProbedIdentity, c: u32, params: &mut [u8]| {
            let total = 0x30 + RmControlInlineHeader::SIZE + params.len();
            let mut pkt = vec![0u8; total];
            make_nvl_hdr(esc_id::RM_CONTROL_INLINE, total as u32)
                .encode(&mut pkt[..0x30])
                .unwrap();
            RmControlInlineHeader {
                h_client,
                h_object: h_client,
                cmd: c,
                params_size: params.len() as u32,
                status: 0,
            }
            .encode(&mut pkt[0x30..0x44])
            .unwrap();
            pkt[0x44..total].copy_from_slice(params);
            srv.dispatch_nvl_escape(Some(id), &mut pkt).unwrap();
            let rsp = RmControlInlineHeader::decode(&pkt[0x30..0x44]).unwrap();
            assert_eq!(rsp.status, NvStatus::OK.0);
            params.copy_from_slice(&pkt[0x44..total]);
        };

        // 1. Unlocked P2P + system features
        let mut p2p = [0u8; 16];
        run_ctrl(
            &mut srv,
            gb202,
            cmd::NV0000_CTRL_CMD_SYSTEM_GET_P2P_CAPS_V2,
            &mut p2p,
        );
        assert_eq!(
            u32::from_le_bytes(p2p[8..12].try_into().unwrap()),
            P2P_CAPS_UNLOCKED_MASK
        );

        let mut feat = [0u8; 4];
        run_ctrl(
            &mut srv,
            gb202,
            cmd::NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,
            &mut feat,
        );
        assert_eq!(u32::from_le_bytes(feat), SYSTEM_FEATURES_UNLOCKED_MASK);

        // 2. GB202 (RTX 5090): Arch, GR (170 SMs, CC 12.0), FB (32 GiB + ReBAR), GPU_INFO (unlimited NVENC + unpriv profiling), GSP=1
        let mut arch = [0u8; 12];
        run_ctrl(
            &mut srv,
            gb202,
            cmd::NV2080_CTRL_CMD_MC_GET_ARCH_INFO,
            &mut arch,
        );
        assert_eq!(u32::from_le_bytes(arch[0..4].try_into().unwrap()), 0x1b0);
        assert_eq!(u32::from_le_bytes(arch[4..8].try_into().unwrap()), 0x2);

        let mut gr = [0u8; 4 + 3 * 8];
        gr[0..4].copy_from_slice(&3u32.to_le_bytes());
        gr[4..8].copy_from_slice(&0x22u32.to_le_bytes()); // SM_COUNT (exact stock 621.01 index 0x22)
        gr[12..16].copy_from_slice(&0x0cu32.to_le_bytes()); // SM_VERSION (0x0a04 on GB202)
        gr[20..24].copy_from_slice(&0x07u32.to_le_bytes()); // SHADER_PIPE_COUNT (11 GPCs)
        run_ctrl(
            &mut srv,
            gb202,
            cmd::NV2080_CTRL_CMD_GR_GET_INFO_V2,
            &mut gr,
        );
        assert_eq!(u32::from_le_bytes(gr[8..12].try_into().unwrap()), 170);
        assert_eq!(u32::from_le_bytes(gr[16..20].try_into().unwrap()), 0x0a04);
        assert_eq!(u32::from_le_bytes(gr[24..28].try_into().unwrap()), 11);

        let mut gpu_info = [0u8; 4 + 2 * 8];
        gpu_info[0..4].copy_from_slice(&2u32.to_le_bytes());
        gpu_info[4..8].copy_from_slice(&0x14u32.to_le_bytes()); // NVENC sessions
        gpu_info[12..16].copy_from_slice(&0x15u32.to_le_bytes()); // unpriv profiling
        run_ctrl(
            &mut srv,
            gb202,
            cmd::NV2080_CTRL_CMD_GPU_GET_INFO_V2,
            &mut gpu_info,
        );
        assert_eq!(
            u32::from_le_bytes(gpu_info[8..12].try_into().unwrap()),
            NVENC_SESSIONS_UNLIMITED
        );
        assert_eq!(u32::from_le_bytes(gpu_info[16..20].try_into().unwrap()), 1);

        let mut gsp_gb202 = [0u8; 4];
        run_ctrl(
            &mut srv,
            gb202,
            cmd::NV2080_CTRL_CMD_GSP_GET_FEATURES,
            &mut gsp_gb202,
        );
        assert_eq!(u32::from_le_bytes(gsp_gb202), 1);

        // 3. GV100 (Tesla V100): Pre-GSP=0, 80 SMs, CC 7.0, 4096-bit HBM2 bus, thermal 38 C
        let mut gsp_gv100 = [0u8; 4];
        run_ctrl(
            &mut srv,
            gv100,
            cmd::NV2080_CTRL_CMD_GSP_GET_FEATURES,
            &mut gsp_gv100,
        );
        assert_eq!(u32::from_le_bytes(gsp_gv100), 0);

        let mut fb_gv100 = [0u8; 4 + 16];
        fb_gv100[0..4].copy_from_slice(&2u32.to_le_bytes());
        fb_gv100[4..8].copy_from_slice(&0x05u32.to_le_bytes()); // BUS_WIDTH
        fb_gv100[12..16].copy_from_slice(&0x07u32.to_le_bytes()); // RAM_SIZE (KiB, PR #824)
        run_ctrl(
            &mut srv,
            gv100,
            cmd::NV2080_CTRL_CMD_FB_GET_INFO_V2,
            &mut fb_gv100,
        );
        assert_eq!(
            u32::from_le_bytes(fb_gv100[8..12].try_into().unwrap()),
            4096
        );
        assert_eq!(
            u32::from_le_bytes(fb_gv100[16..20].try_into().unwrap()),
            32 * 1024 * 1024
        );

        // ZCull (0x2080_1206/1208), PM mode (0x2080_1207), Clock (0x2080_1001/9009/9064), and Perf/LGC (0x2080_e0af)
        let mut zinfo = [0u8; 40];
        run_ctrl(&mut srv, gb202, 0x2080_1206, &mut zinfo);
        assert_eq!(u32::from_le_bytes(zinfo[0..4].try_into().unwrap()), 0x550);
        let mut pm_mode = [0u8; 24];
        run_ctrl(&mut srv, gb202, 0x2080_1207, &mut pm_mode);
        let mut zbind = [0u8; 24];
        zbind[0x10..0x14].copy_from_slice(&2u32.to_le_bytes()); // SEPARATE_BUFFER
        run_ctrl(&mut srv, gb202, 0x2080_1208, &mut zbind);
        let mut clk_dom = [0u8; 8];
        run_ctrl(&mut srv, gb202, 0x2080_1001, &mut clk_dom);
        assert_ne!(u32::from_le_bytes(clk_dom[0..4].try_into().unwrap()), 0);
        let mut clk_pub = [0u8; 0x208];
        clk_pub[4..8].copy_from_slice(&3u32.to_le_bytes());
        clk_pub[8..12].copy_from_slice(&1u32.to_le_bytes()); // graphics
        clk_pub[24..28].copy_from_slice(&4u32.to_le_bytes()); // memory
        clk_pub[40..44].copy_from_slice(&8u32.to_le_bytes()); // video
        run_ctrl(&mut srv, gb202, 0x2080_9064, &mut clk_pub);
        // Stride 0x10: +0 public selector, +4 mapped RM selector, +8 flags, +c scaling factor (100)
        assert_eq!(
            u32::from_le_bytes(clk_pub[12..16].try_into().unwrap()),
            0x1000
        );
        assert_eq!(u32::from_le_bytes(clk_pub[20..24].try_into().unwrap()), 100);
        assert_eq!(
            u32::from_le_bytes(clk_pub[28..32].try_into().unwrap()),
            0x10
        );
        assert_eq!(u32::from_le_bytes(clk_pub[36..40].try_into().unwrap()), 100);
        assert_eq!(
            u32::from_le_bytes(clk_pub[44..48].try_into().unwrap()),
            0x10_0000
        );
        assert_eq!(u32::from_le_bytes(clk_pub[52..56].try_into().unwrap()), 100);

        let mut rm_dom = [0u8; 8];
        run_ctrl(&mut srv, gb202, 0x2080_9001, &mut rm_dom);
        assert_eq!(
            u32::from_le_bytes(rm_dom[0..4].try_into().unwrap()),
            0x0010_1010
        );

        let mut clk_cur = [0u8; 0x608];
        clk_cur[4..8].copy_from_slice(&3u32.to_le_bytes());
        clk_cur[8 + 4..8 + 8].copy_from_slice(&0x1000u32.to_le_bytes());
        clk_cur[8 + 0x30 + 4..8 + 0x30 + 8].copy_from_slice(&0x10u32.to_le_bytes());
        clk_cur[8 + 0x60 + 4..8 + 0x60 + 8].copy_from_slice(&0x10_0000u32.to_le_bytes());
        run_ctrl(&mut srv, gb202, 0x2080_9004, &mut clk_cur);
        assert_eq!(
            u32::from_le_bytes(clk_cur[8 + 8..8 + 12].try_into().unwrap()),
            2_407_000
        );
        assert_eq!(
            u32::from_le_bytes(clk_cur[8 + 0x30 + 8..8 + 0x30 + 12].try_into().unwrap()),
            14_001_000
        );
        assert_eq!(
            u32::from_le_bytes(clk_cur[8 + 0x60 + 8..8 + 0x60 + 12].try_into().unwrap()),
            1_950_000
        );
        let mut lgc = [0u8; 16];
        run_ctrl(&mut srv, gb202, 0x2080_e0af, &mut lgc);

        // Datacenter/Tesla 582.99 + 621.14 + Linux PR #797 controls:
        // P2P matrix (0x0000_0293), VPState 0x400 (0x2080_2080), NVLink (0x2080_3003), ECC (0x2080_3402), MIG (0x2080_3701)
        let mut p2p_mat = [0u8; 0x80];
        p2p_mat[0..4].copy_from_slice(&1u32.to_le_bytes());
        p2p_mat[4..8].copy_from_slice(&1u32.to_le_bytes());
        run_ctrl(&mut srv, gb202, 0x0000_0293, &mut p2p_mat);
        assert_eq!(
            u32::from_le_bytes(p2p_mat[0x48..0x4c].try_into().unwrap()),
            0x7
        );
        let mut vp = [0u8; 16];
        vp[0..4].copy_from_slice(&0x400u32.to_le_bytes()); // TURBO_BOOST (PR #797)
        run_ctrl(&mut srv, gb202, 0x2080_2080, &mut vp);
        assert_eq!(u32::from_le_bytes(vp[8..12].try_into().unwrap()), 2_407_000);
        for c in [
            0x0000_027c,
            0x0080_028a,
            0x2080_2081,
            0x2080_3003,
            0x2080_3402,
            0x2080_3701,
        ] {
            let mut b = [0u8; 16];
            run_ctrl(&mut srv, gb202, c, &mut b);
        }

        // Linux nvdriver PR #838: NV_MEMORY_MAPPER (0x00fe) queue submit & admission bounds
        let mut mm_ok = [0u8; 8];
        mm_ok[0..4].copy_from_slice(&4u32.to_le_bytes());
        run_ctrl(&mut srv, gb202, 0x00fe_0101, &mut mm_ok);
        assert_eq!(u32::from_le_bytes(mm_ok[4..8].try_into().unwrap()), 4);
        let mut mm_oob = [0u8; 8];
        mm_oob[0..4].copy_from_slice(&512u32.to_le_bytes());
        assert_eq!(
            controls::dispatch_rm_control_with_gpu_id(
                Some(gb202),
                0x0600,
                0x00fe_0101,
                &mut mm_oob
            ),
            NvStatus::INVALID_ARGUMENT
        );
        let mut mm_rz = [0u8; 4];
        mm_rz[0..4].copy_from_slice(&1024u32.to_le_bytes());
        run_ctrl(&mut srv, gb202, 0x00fe_0102, &mut mm_rz);

        // Linux nvdriver PR #795: 0x2080_1213 returns NV_OK + 0 for fused/out-of-range GPCs
        let mut tpc = [0u8; 8];
        tpc[0..4].copy_from_slice(&11u32.to_le_bytes()); // GB202 fused GPC11
        run_ctrl(&mut srv, gb202, 0x2080_1213, &mut tpc);
        assert_eq!(u32::from_le_bytes(tpc[4..8].try_into().unwrap()), 0);
        tpc[0..4].copy_from_slice(&0u32.to_le_bytes()); // active GPC0
        run_ctrl(&mut srv, gb202, 0x2080_1213, &mut tpc);
        assert_eq!(u32::from_le_bytes(tpc[4..8].try_into().unwrap()), 0x00ff);

        let mut therm = [0u8; 8];
        run_ctrl(
            &mut srv,
            gv100,
            cmd::NV2080_CTRL_CMD_THERMAL_GET_TEMPERATURE,
            &mut therm,
        );
        assert_eq!(u32::from_le_bytes(therm[4..8].try_into().unwrap()), 38);
    }

    #[test]
    fn wave8_gsp_ring_forwarding_handles_fragmentation_and_pointer_interception() {
        use crate::gpu::gsp_rpc::{
            pack_message_620, unpack_message_620, ContinuationSplitter, RpcHeader,
            MSG_ELEM_HDR_620_NO_ENC, NVDM_TYPE_RM_RPC, NV_PGSP_CMDQ_TAIL_0, NV_PGSP_MSGQ_TAIL_0,
            NV_PGSP_QUEUE_HEAD_0, NV_PGSP_QUEUE_TAIL_0,
        };
        use crate::gpu::gsp_transport::{read_ring_pages, write_ring_pages};
        use crate::gpu::MmioAccess;

        struct MockGspRpcHost {
            cmdq_head: u32,
            cmdq_tail: u32,
            msgq_head: u32,
            msgq_tail: u32,
            ring_pages: u32,
            forwarded_funcs: std::vec::Vec<u32>,
        }

        impl MmioAccess for MockGspRpcHost {
            fn read32(&self, offset: u32) -> u32 {
                match offset {
                    NV_PGSP_QUEUE_HEAD_0 => self.cmdq_head,
                    NV_PGSP_CMDQ_TAIL_0 => self.cmdq_tail,
                    NV_PGSP_QUEUE_TAIL_0 => self.msgq_head,
                    NV_PGSP_MSGQ_TAIL_0 => self.msgq_tail,
                    _ => 0,
                }
            }
            fn write32(&mut self, offset: u32, value: u32) {
                match offset {
                    NV_PGSP_QUEUE_HEAD_0 => self.cmdq_head = value,
                    NV_PGSP_MSGQ_TAIL_0 => self.msgq_tail = value,
                    _ => {}
                }
            }
        }

        impl GspBootHost for MockGspRpcHost {
            fn step_device(&mut self, cmdq_ring: &[u8], msgq_ring: &mut [u8]) {
                let mut tmp = vec![0u8; MSG_PAGE_BYTES];
                let mut reasm_buf = vec![0u8; 4096];
                let mut total_len = 0usize;
                let mut orig_func = 0u32;
                let mut orig_seq = 0u32;
                let mut saw_any = false;

                while self.cmdq_tail != self.cmdq_head {
                    read_ring_pages(cmdq_ring, self.ring_pages, self.cmdq_tail, 1, &mut tmp)
                        .unwrap();
                    let (_t, rpc, pl) = unpack_message_620(&tmp, false).unwrap();
                    self.cmdq_tail = self.cmdq_tail.wrapping_add(1);
                    if !saw_any {
                        orig_func = rpc.function;
                        orig_seq = rpc.sequence;
                        saw_any = true;
                    }
                    reasm_buf[total_len..total_len + pl.len()].copy_from_slice(pl);
                    total_len += pl.len();
                }

                if saw_any {
                    self.forwarded_funcs.push(orig_func);
                    if orig_func == gsp_func::GSP_RM_CONTROL && total_len >= 4 {
                        reasm_buf[0..4].copy_from_slice(&0xCAFE_BABEu32.to_le_bytes());
                    }
                    let mut splitter = ContinuationSplitter::new(
                        orig_func,
                        &reasm_buf[..total_len],
                        orig_seq,
                        0,
                        128,
                    )
                    .unwrap();
                    while let Some((mut rhdr, chunk)) = splitter.next_chunk() {
                        rhdr.rpc_result = NvStatus::OK.0;
                        let mut pkt = vec![0u8; MSG_PAGE_BYTES];
                        let (n, _) =
                            pack_message_620(&mut pkt, NVDM_TYPE_RM_RPC, &rhdr, chunk, false, None)
                                .unwrap();
                        self.msgq_head =
                            write_ring_pages(msgq_ring, self.ring_pages, self.msgq_head, &pkt[..n])
                                .unwrap();
                    }
                }
            }
        }

        let mut srv = RmServer::new();
        let boot42 = (0x1b2 << 20) | (0xa << 16) | (0x1 << 12);
        let gb202 = ProbedIdentity {
            boot0: 0,
            boot42,
            boot_id: BootId::decode(0, boot42),
            arch_family: ArchFamily::Blackwell2,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: Some("gsp_ga10x.bin"),
        };

        let mut host = MockGspRpcHost {
            cmdq_head: 0,
            cmdq_tail: 0,
            msgq_head: 0,
            msgq_tail: 0,
            ring_pages: 16,
            forwarded_funcs: vec![],
        };
        let mut indices = RingIndices::new(16);
        let mut cmdq = vec![0u8; 16 * MSG_PAGE_BYTES];
        let mut msgq = vec![0u8; 16 * MSG_PAGE_BYTES];
        let mut scratch = vec![0u8; MSG_PAGE_BYTES];

        let mut fwd = GspRingForwarder {
            host: &mut host,
            indices: &mut indices,
            cmdq_ring: &mut cmdq,
            msgq_ring: &mut msgq,
            scratch: &mut scratch,
            max_rpc_bytes: 128, // Force multi-packet CONTINUATION_RECORD fragmentation!
            max_poll_iters: 16,
        };

        // 1. Alloc client root -> forwards GSP_RM_ALLOC (0x67)
        let mut root = [0u8; 0x4c];
        make_nvl_hdr(esc_id::RM_ALLOC_INLINE, 0x4c)
            .encode(&mut root[..0x30])
            .unwrap();
        RmAllocInlineHeader {
            h_root: 0,
            h_parent: 0,
            h_new: 0,
            class: rm_class::NV01_ROOT_CLIENT,
            params_size: 4,
            status: 0,
        }
        .encode(&mut root[0x30..0x48])
        .unwrap();
        dispatch_escape_with_gsp(&mut srv, Some(gb202), Some(&mut fwd), &mut root).unwrap();
        let h_client = u32::from_le_bytes(root[0x48..0x4c].try_into().unwrap());
        assert_ne!(h_client, 0);

        // 2. Flat control (`0x2080_0199`, 256B -> fragmented!) not handled locally forwards to GSP.
        let flat_len = 0x30 + RmControlInlineHeader::SIZE + 256;
        let mut flat_ctrl = vec![0u8; flat_len];
        make_nvl_hdr(esc_id::RM_CONTROL_INLINE, flat_len as u32)
            .encode(&mut flat_ctrl[..0x30])
            .unwrap();
        RmControlInlineHeader {
            h_client,
            h_object: h_client,
            cmd: 0x2080_0199,
            params_size: 256,
            status: 0,
        }
        .encode(&mut flat_ctrl[0x30..0x44])
        .unwrap();
        dispatch_escape_with_gsp(&mut srv, Some(gb202), Some(&mut fwd), &mut flat_ctrl).unwrap();
        let rsp_hdr = RmControlInlineHeader::decode(&flat_ctrl[0x30..0x44]).unwrap();
        assert_eq!(rsp_hdr.status, NvStatus::OK.0);
        assert_eq!(
            u32::from_le_bytes(flat_ctrl[0x44..0x48].try_into().unwrap()),
            0xCAFE_BABE
        );

        // 3. Pointer control (`0x2080_0122` GPU_EXEC_REG_OPS) must NOT be forwarded flat to GSP!
        let before_count = fwd.host.forwarded_funcs.len();
        let ptr_len = 0x30 + RmControlInlineHeader::SIZE + 32;
        let mut ptr_ctrl = vec![0u8; ptr_len];
        make_nvl_hdr(esc_id::RM_CONTROL_INLINE, ptr_len as u32)
            .encode(&mut ptr_ctrl[..0x30])
            .unwrap();
        RmControlInlineHeader {
            h_client,
            h_object: h_client,
            cmd: 0x2080_0122,
            params_size: 32,
            status: 0,
        }
        .encode(&mut ptr_ctrl[0x30..0x44])
        .unwrap();
        dispatch_escape_with_gsp(&mut srv, Some(gb202), Some(&mut fwd), &mut ptr_ctrl).unwrap();
        assert_eq!(fwd.host.forwarded_funcs.len(), before_count);

        // 4. RM_FREE forwards `func::FREE` (0x0a)
        let mut free_pkt = [0u8; 0x40];
        make_nvl_hdr(esc_id::RM_FREE, 0x40)
            .encode(&mut free_pkt[..0x30])
            .unwrap();
        RmFree {
            h_root: h_client,
            h_parent: h_client,
            h_object: h_client,
            status: 0,
        }
        .encode(&mut free_pkt[0x30..0x40])
        .unwrap();
        dispatch_escape_with_gsp(&mut srv, Some(gb202), Some(&mut fwd), &mut free_pkt).unwrap();

        assert_eq!(
            fwd.host.forwarded_funcs,
            vec![
                gsp_func::GSP_RM_ALLOC,
                gsp_func::GSP_RM_CONTROL,
                gsp_func::FREE
            ]
        );
        let _ = (MSG_ELEM_HDR_620_NO_ENC, RpcHeader::request(0, 0, 0, 0));
    }

    #[test]
    fn wave10_replay_nvidia_smi_nvml_and_cuda_kernel_lifecycle() {
        use controls::{cmd, NVENC_SESSIONS_UNLIMITED, P2P_CAPS_UNLOCKED_MASK};

        let mut srv = RmServer::new();
        let fixture_uuid = [0x39; 16];
        srv.register_gpu(0x600, 0x9000_0000).unwrap();
        srv.attach_gpu();
        srv.complete_gpu_init(NvStatus::OK, fixture_uuid);
        let boot42 = (0x1b2 << 20) | (0xa << 16) | (0x1 << 12);
        let gb202 = ProbedIdentity {
            boot0: 0,
            boot42,
            boot_id: BootId::decode(0, boot42),
            arch_family: ArchFamily::Blackwell2,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: Some("gsp_ga10x.bin"),
        };

        // --- Part 1: nvidia-smi -q / nvmlInit_v2 replay ---
        let mut mem_pkt = [0u8; 0x54];
        make_nvl_hdr(esc_id::KMD_GET_VRAM_MEMORY_INFO, 0x54)
            .encode(&mut mem_pkt[..0x30])
            .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut mem_pkt).unwrap();
        let mem = KmdVramMemoryInfo::decode(&mem_pkt[0x30..0x54]).unwrap();
        assert_eq!(mem.total_vram_kb, 32 * 1024 * 1024);
        assert!(mem.usable_vram_kb < mem.total_vram_kb);
        assert_eq!(mem.free_vram_kb, mem.usable_vram_kb);
        // The values of a stock RTX 2060 SUPER capture: 0x7d1800 - 0x6d832c KiB in use.
        srv.set_resident_bytes(0xf_94d4 << 10);
        srv.dispatch_nvl_escape(Some(gb202), &mut mem_pkt).unwrap();
        let mem = KmdVramMemoryInfo::decode(&mem_pkt[0x30..0x54]).unwrap();
        assert_eq!(mem.usable_vram_kb - mem.free_vram_kb, 0xf_94d4);

        let mut tel_pkt = [0u8; 0x78];
        make_nvl_hdr(esc_id::KMD_NVML_GET_TELEMETRY, 0x78)
            .encode(&mut tel_pkt[..0x30])
            .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut tel_pkt).unwrap();
        let tel = KmdNvmlTelemetry::decode(&tel_pkt[0x30..0x78]).unwrap();
        assert_eq!(tel.temp_c, 38);
        assert_eq!(tel.vram_total_mb, 32768);
        assert_eq!(tel.pcie_gen, 5);

        let mut util_pkt = [0u8; 0x50];
        make_nvl_hdr(esc_id::KMD_NVML_GET_UTILIZATION, 0x50)
            .encode(&mut util_pkt[..0x30])
            .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut util_pkt).unwrap();
        let util = KmdNvmlUtilization::decode(&util_pkt[0x30..0x50]).unwrap();
        assert_eq!(util.nvenc_sessions_max, NVENC_SESSIONS_UNLIMITED);

        // --- Part 2: cuInit -> cuCtxCreate -> cuMemAlloc -> cuLaunchKernel -> cuCtxSynchronize ---
        let mut proc_pkt = [0u8; 0xdc];
        make_nvl_hdr(esc_id::COMMON_GET_PROCESS_ADAPTER_INFO, 0xdc)
            .encode(&mut proc_pkt[..0x30])
            .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut proc_pkt).unwrap();
        let pinfo = CommonProcessAdapterInfo::decode(&proc_pkt[0x30..0xdc]).unwrap();
        assert_eq!(pinfo.chip_id, 0x1b2);

        let mut p2p_pkt = [0u8; 0x38];
        make_nvl_hdr(esc_id::KMD_CUDA_GET_P2P_CAPS, 0x38)
            .encode(&mut p2p_pkt[..0x30])
            .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut p2p_pkt).unwrap();
        assert_eq!(
            KmdCudaP2pCaps::decode(&p2p_pkt[0x30..0x38])
                .unwrap()
                .p2p_caps_mask,
            P2P_CAPS_UNLOCKED_MASK
        );

        let mut sync_pkt = [0u8; 0x48];
        make_nvl_hdr(esc_id::KMD_CUDA_ALLOC_SYNC_OBJ, 0x48)
            .encode(&mut sync_pkt[..0x30])
            .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut sync_pkt).unwrap();
        let sync = KmdCudaSyncObj::decode(&sync_pkt[0x30..0x48]).unwrap();
        assert_ne!(sync.fence_gpu_va, 0);

        // Allocate root client + query UUID, Clocks, Power, NVLink 5.0, GMMU Ver3
        let mut root = [0u8; 0x4c];
        make_nvl_hdr(esc_id::RM_ALLOC_INLINE, 0x4c)
            .encode(&mut root[..0x30])
            .unwrap();
        RmAllocInlineHeader {
            h_root: 0,
            h_parent: 0,
            h_new: 0,
            class: rm_class::NV01_ROOT_CLIENT,
            params_size: 4,
            status: 0,
        }
        .encode(&mut root[0x30..0x48])
        .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut root).unwrap();
        let h_client = u32::from_le_bytes(root[0x48..0x4c].try_into().unwrap());

        for (c, len) in [
            (cmd::NV2080_CTRL_CMD_GPU_GET_GID_INFO, 268usize),
            (cmd::NV2080_CTRL_CMD_CLK_GET_INFO, 12),
            (cmd::NV2080_CTRL_CMD_PMGR_PWR_MONITOR_GET_STATUS, 12),
            (cmd::NV2080_CTRL_CMD_FAN_COOLER_GET_STATUS, 8),
            (cmd::NV2080_CTRL_CMD_NVLINK_GET_NVLINK_CAPS, 48),
            (cmd::NV2080_CTRL_CMD_BUS_GET_PCIE_SUPPORTED_GPU_ATOMICS, 4),
            (cmd::NV90F1_CTRL_CMD_VASPACE_GET_GMMU_FORMAT, 4),
        ] {
            let total = 0x30 + RmControlInlineHeader::SIZE + len;
            let mut pkt = vec![0u8; total];
            make_nvl_hdr(esc_id::RM_CONTROL_INLINE, total as u32)
                .encode(&mut pkt[..0x30])
                .unwrap();
            RmControlInlineHeader {
                h_client,
                h_object: h_client,
                cmd: c,
                params_size: len as u32,
                status: 0,
            }
            .encode(&mut pkt[0x30..0x44])
            .unwrap();
            if c == cmd::NV2080_CTRL_CMD_GPU_GET_GID_INFO {
                pkt[0x48..0x4c].copy_from_slice(&2u32.to_le_bytes());
            }
            srv.dispatch_nvl_escape(Some(gb202), &mut pkt).unwrap();
            if c == cmd::NV2080_CTRL_CMD_GPU_GET_GID_INFO {
                assert_eq!(pkt[0x4c..0x50], 16u32.to_le_bytes());
                assert_eq!(pkt[0x50..0x60], fixture_uuid);
            }
            let rsp = RmControlInlineHeader::decode(&pkt[0x30..0x44]).unwrap();
            assert_eq!(rsp.status, NvStatus::OK.0, "control {c:#x} failed");
        }
    }

    #[test]
    fn wave12_umd_handshakes_d3d12_vulkan_cuda_nvenc_dual_r620_and_r580() {
        let gb202_boot42 = (0x1b2 << 20) | (0xa << 16) | (0x1 << 12);
        let gb202 = ProbedIdentity {
            boot0: 0,
            boot42: gb202_boot42,
            boot_id: BootId::decode(0, gb202_boot42),
            arch_family: ArchFamily::Blackwell2,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: Some("gsp_ga10x.bin"),
        };
        let gv100_boot0 = (0x140 << 20) | (0xa << 4) | 0x1;
        let gv100_boot42 = (0x140 << 20) | (0xa << 16) | (0x1 << 12);
        let gv100 = ProbedIdentity {
            boot0: gv100_boot0,
            boot42: gv100_boot42,
            boot_id: BootId::decode(gv100_boot0, gv100_boot42),
            arch_family: ArchFamily::Volta,
            gsp_abi: GspAbiVersion::R580,
            gsp_firmware: None,
        };

        // 1. D3D12 (nvwgf2umx.dll) / Vulkan (nvoglv64.dll) R620 0xCDF8 handshake
        let mut r620_buf = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
        r620_buf[0..4].copy_from_slice(&NVL_ESC_SIGNATURE.to_le_bytes());
        r620_buf[0x0c..0x10].copy_from_slice(&NVL_ESC_CLIENT_SIGNATURE.to_le_bytes());
        fill_umdriver_private(Some(gb202), 1, 0x0100, &mut r620_buf).unwrap();
        assert_eq!(
            u32::from_le_bytes(r620_buf[0x08..0x0c].try_into().unwrap()) as usize,
            UMDRIVERPRIVATE_SIZE_621
        );
        assert_eq!(
            u32::from_le_bytes(r620_buf[0x1c..0x20].try_into().unwrap()),
            0
        );

        // 2. R580 (582.78) 0xC115 handshake on GV100
        let mut r580_buf = vec![0u8; UMDRIVERPRIVATE_SIZE_582];
        r580_buf[0..4].copy_from_slice(&NVL_ESC_SIGNATURE.to_le_bytes());
        r580_buf[0x0c..0x10].copy_from_slice(&NVL_ESC_CLIENT_SIGNATURE.to_le_bytes());
        fill_umdriver_private(Some(gv100), 1, 0x0100, &mut r580_buf).unwrap();
        assert_eq!(
            u32::from_le_bytes(r580_buf[0x08..0x0c].try_into().unwrap()) as usize,
            UMDRIVERPRIVATE_SIZE_582
        );
        assert_eq!(
            u32::from_le_bytes(r580_buf[0x1c..0x20].try_into().unwrap()),
            0
        );

        // 3. QueryAdapterInfo GpuMmuCaps (exact WDK 0x18B 4-level 47-bit for GB202) + PageTableLevelDesc + DriverCaps + Segment4 + NodeMetadata
        let mut mmu_raw = [0u8; QueryGpuMmuCaps::SIZE];
        fill_gpu_mmu_caps(Some(gb202), &mut mmu_raw).unwrap();
        let mmu_gb = QueryGpuMmuCaps::decode(&mmu_raw).unwrap();
        assert_eq!(mmu_gb.page_table_update_mode, 0);
        assert_eq!(mmu_gb.flags, 0xfd);
        assert_eq!(mmu_gb.leaf_page_table_size_64k, 0x1000);
        assert_eq!(
            (mmu_gb.va_bit_count, mmu_gb.page_table_level_count),
            (47, 4)
        );

        let mut pt_raw = [0u8; 0x14];
        fill_page_table_level_desc(0, &mut pt_raw).unwrap();
        assert_eq!(u32::from_le_bytes(pt_raw[0..4].try_into().unwrap()), 9);
        assert_eq!(
            u32::from_le_bytes(pt_raw[12..16].try_into().unwrap()),
            0x1000
        );

        let mut caps_raw = [0u8; 0x250];
        fill_driver_caps_baseline(&mut caps_raw).unwrap();
        assert_eq!(&caps_raw[0x48..0x4c], &PAGING.ordinal.to_le_bytes());
        assert_eq!(
            u32::from_le_bytes(caps_raw[0x44..0x48].try_into().unwrap()),
            0x77
        );
        assert_eq!(
            u32::from_le_bytes(caps_raw[0x4c..0x50].try_into().unwrap()),
            9
        );
        assert_eq!(
            u32::from_le_bytes(caps_raw[0x150..0x154].try_into().unwrap()),
            0x2600
        );

        let mut seg_hdr = [0u8; 0x28];
        fill_query_segment4_header(&mut seg_hdr).unwrap();
        assert_eq!(&seg_hdr[0x14..0x1c], &[0, 0, 2, 0, 0x90, 0x11, 0, 0]);
        assert_eq!(u32::from_le_bytes(seg_hdr[0..4].try_into().unwrap()), 2);
        assert_eq!(
            u64::from_le_bytes(seg_hdr[0x20..0x28].try_into().unwrap()),
            0
        );
        let mut seg0 = [0u8; 0x60];
        fill_segment_descriptor4(1, 0x3828_0000_0000, 32u64 << 30, None, &mut seg0).unwrap();
        assert_eq!(
            u64::from_le_bytes(seg0[0x28..0x30].try_into().unwrap()),
            0x3828_0000_0000
        );

        let mut node_raw = [0u8; 0x4a];
        fill_node_metadata(0, &mut node_raw).unwrap();
        assert_eq!(u32::from_le_bytes(node_raw[0..4].try_into().unwrap()), 1); // 3D
        assert_eq!(node_raw[0x48], 1); // GpuMmuSupported
        fill_node_metadata(3, &mut node_raw).unwrap();
        assert_eq!(u32::from_le_bytes(node_raw[0..4].try_into().unwrap()), 0); // OTHER
    }

    #[test]
    fn paging_uses_the_declared_aperture_on_both_query_passes() {
        let mut header = [0u8; 0x28];
        for stride in [0x58u64, 0x60, 0x68] {
            for pointer in [0u64, 0x1234_5678] {
                header[8..16].copy_from_slice(&pointer.to_le_bytes());
                header[32..40].copy_from_slice(&stride.to_le_bytes());
                fill_query_segment4_header(&mut header).unwrap();
                assert_eq!(&header[8..16], &pointer.to_le_bytes());
                assert_eq!(&header[32..40], &stride.to_le_bytes());
                let u32_at = |i: usize| u32::from_le_bytes(header[i..i + 4].try_into().unwrap());
                let id = u32_at(0x10);
                assert!((1..=u32_at(0)).contains(&id));
                let mut desc = [0u8; 0x68];
                fill_segment_descriptor4(id - 1, 0, 0, None, &mut desc[..stride as usize]).unwrap();
                assert_eq!(
                    u32::from_le_bytes(desc[..4].try_into().unwrap()) & 0x100011,
                    0x100011
                );
                assert_eq!(u32_at(0x14), crate::paging::DMA_SIZE);
                assert_eq!(u32_at(0x18), crate::paging::PRIVATE_SIZE as u32);
            }
        }
    }

    #[test]
    fn coherent_segment_and_both_private_selectors_use_raw_capacity() {
        let boot42 = (0x1b2 << 20) | (0xa << 16) | (1 << 12);
        let identity = Some(ProbedIdentity {
            boot0: 0,
            boot42,
            boot_id: BootId::decode(0, boot42),
            arch_family: ArchFamily::Blackwell2,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: Some("gsp_ga10x.bin"),
        });
        assert_eq!(coherent_aperture_bytes(None, 1 << 30), None);
        assert_eq!(coherent_aperture_bytes(identity, 0), None);
        let mut full = vec![0; UMDRIVERPRIVATE_SIZE_621];
        let server = RmServer::new();
        for (raw, expected) in [
            (64 << 20, 128u64 << 20),
            ((1u64 << 30) + 8191, 1 << 30),
            ((1 << 30) + 8192, (1 << 30) + 8192),
            (17_109_008_384, 17_109_008_384),
            ((13 << 30) - 4096, (13 << 30) - 8192),
            (u64::MAX, u64::MAX - 8191),
        ] {
            let size = coherent_aperture_bytes(identity, raw);
            assert_eq!(size, Some(expected));
            let mut descriptor = [0xcc; 0x68];
            fill_segment_descriptor4(0, 0, 0, size, &mut descriptor).unwrap();
            for i in [0x10, 0x18] {
                assert_eq!(descriptor[i..i + 8], expected.to_le_bytes());
            }
            fill_umdriver_private_with_inventory(
                identity,
                1,
                0,
                server.cpu_info(),
                &server.engines,
                raw,
                &mut full,
            )
            .unwrap();
            for i in [0x4c, 0x50] {
                assert_eq!(full[i..i + 4], ((expected >> 20) as u32).to_le_bytes());
            }
            assert_eq!(full[0x54..0x58], [0; 4]);
            assert_eq!(full[0xb978..0xb980], (expected / 2).to_le_bytes());
            assert_eq!(full[0xbccc..0xbcd0], ((expected / 2) as u32).to_le_bytes());
            assert_eq!(
                full[0xbcc4..0xbcc8],
                ((32_607u64 << 20) as u32).to_le_bytes()
            );
            assert_eq!(
                full[0xbcc8..0xbccc],
                ((32_607u64 << 20) as u32).to_le_bytes()
            );
        }
    }

    #[test]
    fn memory_sizes_project_low_dwords_and_guard_differences() {
        let mut out = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
        // 4 GiB boundary truncation and guarded difference X <= Y -> 0.
        MemorySizes {
            local_total: (1u64 << 32) - 1,
            local_base: 100,
            local_reserved: 100,
            aperture_budget: 1u64 << 32,
            limit_minus_one: Some(u64::MAX),
        }
        .write(&mut out);
        assert_eq!(out[0xb968..0xb970], ((1u64 << 32) - 1).to_le_bytes());
        assert_eq!(out[0xb970..0xb978], 0u64.to_le_bytes());
        assert_eq!(out[0xb978..0xb980], (1u64 << 32).to_le_bytes());
        assert_eq!(out[0xb980..0xb988], 0u64.to_le_bytes());
        assert_eq!(out[0xbcc4..0xbcc8], 0xffff_ffffu32.to_le_bytes());
        assert_eq!(out[0xbcc8..0xbccc], 0u32.to_le_bytes());
        assert_eq!(out[0xbccc..0xbcd0], 0u32.to_le_bytes());
        assert_eq!(out[0xbcd0..0xbcd4], 0u32.to_le_bytes());

        // 4 GiB + 1 truncation, X > Y difference, and non-wrapping +1 at +b980.
        MemorySizes {
            local_total: 32_607u64 << 20,
            local_base: (1u64 << 32) + 50,
            local_reserved: 49,
            aperture_budget: (1u64 << 32) + 1,
            limit_minus_one: Some(0x1_0000_0000u64),
        }
        .write(&mut out);
        assert_eq!(out[0xb970..0xb978], ((1u64 << 32) + 1).to_le_bytes());
        assert_eq!(out[0xb980..0xb988], 0x1_0000_0001u64.to_le_bytes());
        assert_eq!(out[0xbcc4..0xbcc8], 0xf5f0_0000u32.to_le_bytes());
        assert_eq!(out[0xbcc8..0xbccc], 1u32.to_le_bytes());
        assert_eq!(out[0xbccc..0xbcd0], 1u32.to_le_bytes());
        assert_eq!(out[0xbcd0..0xbcd4], 1u32.to_le_bytes());
    }

    #[test]
    fn private_selectors_match_a27_a30_and_a35_truth_tables() {
        let mut out = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
        // A27 disabled keeps +bcd8 zero while still writing +bce0/+bce4.
        let s = PrivateSelectors {
            cap78: false,
            field_3b58: 66,
            field_3b5c: 0x1234_5678,
            v3f8_raw: 0x0000_0007,
            flag_1224a: false,
            model_d564: 0x3200,
            flag_be6e: true,
        };
        s.write(&mut out);
        assert_eq!(out[0xbcd8..0xbce0], 0u64.to_le_bytes());
        assert_eq!(out[0xbce0..0xbce4], 66u32.to_le_bytes());
        assert_eq!(out[0xbce4..0xbce8], 0x1234_5678u32.to_le_bytes());
        assert_eq!(out[0xcc8c..0xcc90], 7u32.to_le_bytes());
        assert_eq!(out[0xcc90..0xcc94], 1u32.to_le_bytes());
        assert_eq!(out[0xcde8..0xcdec], 0u32.to_le_bytes());

        // A27 enabled wraps shift count mod 64 (66 & 63 == 2 -> 4).
        let mut enabled = s;
        enabled.cap78 = true;
        enabled.write(&mut out);
        assert_eq!(out[0xbcd8..0xbce0], 4u64.to_le_bytes());

        // Full A35 truth table.
        for (flag_1224a, model_d564, flag_be6e, expected) in [
            (false, 0x2000, false, 0u32),
            (false, 0x2900, true, 0),
            (true, 0x28ff, false, 1),
            (true, 0x28ff, true, 2),
            (true, 0x2900, false, 2),
            (true, 0x3200, true, 2),
        ] {
            let sel = PrivateSelectors {
                flag_1224a,
                model_d564,
                flag_be6e,
                ..enabled
            };
            sel.write(&mut out);
            assert_eq!(out[0xcde8..0xcdec], expected.to_le_bytes());
        }

        // A30 late clear: only adapter types 4 and 5 clear +189f bit 22 and +cc8c.
        out[0x189f..0x18a3].copy_from_slice(&0x0640_0600u32.to_le_bytes());
        enabled.write(&mut out);
        PrivateSelectors::apply_adapter_type_override(1, &mut out);
        assert_eq!(out[0x189f..0x18a3], 0x0640_0600u32.to_le_bytes());
        assert_eq!(out[0xcc8c..0xcc90], 7u32.to_le_bytes());
        assert_eq!(out[0xcc90..0xcc94], 1u32.to_le_bytes());
        for adapter_type in [4u32, 5u32] {
            out[0x189f..0x18a3].copy_from_slice(&0x0640_0600u32.to_le_bytes());
            enabled.write(&mut out);
            PrivateSelectors::apply_adapter_type_override(adapter_type, &mut out);
            assert_eq!(out[0x189f..0x18a3], 0x0600_0600u32.to_le_bytes());
            assert_eq!(out[0xcc8c..0xcc90], 0u32.to_le_bytes());
            assert_eq!(out[0xcc90..0xcc94], 1u32.to_le_bytes());
        }
    }

    #[test]
    fn conditional_flags_a18_match_thresholds_and_bit_composition() {
        let mut out = vec![0xffu8; UMDRIVERPRIVATE_SIZE_621];
        // Null global pointer zeroes +7c53/+7c57/+7c5b..+7c6f.
        ConditionalFlags {
            model_d564: 0x21ff,
            request_flags24: 3,
        }
        .write(&mut out, None::<fn(bool) -> (u32, u32, u8, [u8; 20])>);
        assert_eq!(out[0xccc8..0xcccc], 0u32.to_le_bytes());
        assert_eq!(out[0xcccc..0xccd0], 0u32.to_le_bytes());
        assert!(out[0x7c53..0x7c6f].iter().all(|&b| b == 0));

        // 0x2200 enables +ccc8 only; t == 2 does not set bit 0; r = 3 shifts raw << 1.
        let mut saw_b = false;
        ConditionalFlags {
            model_d564: 0x23ff,
            request_flags24: 3,
        }
        .write(
            &mut out,
            Some(|b| {
                saw_b = b;
                (0xabcd, 2, 3, [0x5a; 20])
            }),
        );
        assert!(saw_b);
        assert_eq!(out[0xccc8..0xcccc], 1u32.to_le_bytes());
        assert_eq!(out[0xcccc..0xccd0], 0u32.to_le_bytes());
        assert_eq!(out[0x7c53..0x7c57], 0xabcdu32.to_le_bytes());
        assert_eq!(out[0x7c57..0x7c5b], 6u32.to_le_bytes());
        assert_eq!(&out[0x7c5b..0x7c6f], &[0x5a; 20]);

        // 0x2400 enables +cccc; t == 1 sets bit 0.
        ConditionalFlags {
            model_d564: 0x2400,
            request_flags24: 2,
        }
        .write(
            &mut out,
            Some(|b: bool| {
                assert!(b);
                (9, 1, 1, [0x11; 20])
            }),
        );
        assert_eq!(out[0xccc8..0xcccc], 0u32.to_le_bytes());
        assert_eq!(out[0xcccc..0xccd0], 1u32.to_le_bytes());
        assert_eq!(out[0x7c57..0x7c5b], 3u32.to_le_bytes());
    }

    #[test]
    fn clock_telemetry_a01_a02_scales_caps_and_falls_back_row3() {
        let mut out = vec![0xffu8; 0x00d8];
        ClockTelemetry {
            domains: [
                // Selector 1: snapshot bypasses scaling; row3 falls back to row1.
                DomainClockInput {
                    enabled: true,
                    factor: 150,
                    current_raw: 195_000,
                    current_from_snapshot: true,
                    row1_raw: 2_000_000,
                    row2_raw: 2_400_001,
                    row3_raw: None,
                },
                // Selector 4: RM path scales; selector4_cap clamps all 3 rows before scaling.
                DomainClockInput {
                    enabled: true,
                    factor: 200,
                    current_raw: 202_500,
                    current_from_snapshot: false,
                    row1_raw: 7_500_000,
                    row2_raw: 6_000_000,
                    row3_raw: Some(8_000_000),
                },
                // Selector 8: disabled -> all four outputs zeroed.
                DomainClockInput {
                    enabled: false,
                    factor: 100,
                    current_raw: 600_000,
                    current_from_snapshot: false,
                    row1_raw: 1_950_000,
                    row2_raw: 1_950_000,
                    row3_raw: Some(1_950_000),
                },
            ],
            selector4_cap: 7_000_000,
        }
        .write(&mut out);

        // Selector 1 (+a8, +b4, +c0, +cc)
        assert_eq!(out[0x00a8..0x00ac], 195_000u32.to_le_bytes());
        assert_eq!(out[0x00b4..0x00b8], 3_000_000u32.to_le_bytes());
        assert_eq!(out[0x00c0..0x00c4], 3_600_001u32.to_le_bytes());
        assert_eq!(out[0x00cc..0x00d0], 3_000_000u32.to_le_bytes());
        // Selector 4 (+ac, +b8, +c4, +d0)
        assert_eq!(out[0x00ac..0x00b0], 405_000u32.to_le_bytes());
        assert_eq!(out[0x00b8..0x00bc], 14_000_000u32.to_le_bytes());
        assert_eq!(out[0x00c4..0x00c8], 12_000_000u32.to_le_bytes());
        assert_eq!(out[0x00d0..0x00d4], 14_000_000u32.to_le_bytes());
        // Selector 8 (+b0, +bc, +c8, +d4)
        for off in [0x00b0, 0x00bc, 0x00c8, 0x00d4] {
            assert_eq!(out[off..off + 4], 0u32.to_le_bytes());
        }
    }

    #[test]
    fn rm_server_publishes_clock_telemetry_in_private_buffer() {
        let mut srv = std::boxed::Box::new(RmServer::new());
        srv.set_clock_telemetry(Some(ClockTelemetry {
            domains: [
                DomainClockInput {
                    enabled: true,
                    factor: 100,
                    current_raw: 2_407_000,
                    current_from_snapshot: true,
                    row1_raw: 2_407_000,
                    row2_raw: 2_520_000,
                    row3_raw: Some(2_600_000),
                },
                DomainClockInput::default(),
                DomainClockInput::default(),
            ],
            selector4_cap: u32::MAX,
        }));
        assert!(srv.clock_telemetry().is_some());
        let mut out = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
        srv.write_private(None, 1, &mut out).unwrap();
        assert_eq!(out[0x00a8..0x00ac], 2_407_000u32.to_le_bytes());
        assert_eq!(out[0x00b4..0x00b8], 2_407_000u32.to_le_bytes());
        assert_eq!(out[0x00c0..0x00c4], 2_520_000u32.to_le_bytes());
        assert_eq!(out[0x00cc..0x00d0], 2_600_000u32.to_le_bytes());
        srv.init_zeroed();
        assert!(srv.clock_telemetry().is_none());
    }

    #[test]
    fn gb202_software_node_pairs_match_stock_by_engine_id() {
        let mut private = vec![0xa5; 0x4dc];
        assert_eq!((PAGING.ordinal, PAGING.mirror), (5, Some(5)));
        write_node_table(&mut private);
        assert_eq!(&private[0x4d8..], &9u32.to_le_bytes());
        assert!(private[9 * 40..0x4d8].iter().all(|&b| b == 0));
        let rows: [([u32; 10], u32, &str); 9] = [
            ([1, 1, 0, 1, 0, 4, 1, 0, 0, 0], 1, ""),
            ([11, 1, 0, 0, 0, 4, 1, 0, 0, 0], 6, ""),
            ([12, 1, 0, 0, 0, 4, 1, 0, 0, 0], 6, ""),
            ([23, 1, 0, 1, 0, 4, 0, 0, 0, 0], 0, "Graphics_1"),
            ([24, 1, 0, 1, 0, 4, 0, 0, 0, 0], 0, "Compute_1"),
            ([29, 1, 0, 0, 0, 4, 0, 0, 0, 0], 6, ""),
            ([14, 1, 0, 0, 0, 4, 1, 0, 0, 0], 6, ""),
            ([15, 1, 0, 0, 0, 4, 1, 0, 0, 0], 6, ""),
            ([16, 1, 0, 0, 0, 4, 1, 0, 0, 0], 6, ""),
        ];
        for (i, (row, kind, name)) in rows.into_iter().enumerate() {
            let start = 40 * i;
            for (index, value) in row.into_iter().enumerate() {
                let pos = start + 4 * index;
                assert_eq!(&private[pos..pos + 4], &value.to_le_bytes());
            }
            let mut actual = [0x55; 0x4b];
            fill_node_metadata(i as u32, &mut actual).unwrap();
            let mut expected = [0; 0x4b];
            expected[..4].copy_from_slice(&kind.to_le_bytes());
            for (k, c) in name.encode_utf16().enumerate() {
                expected[4 + 2 * k..6 + 2 * k].copy_from_slice(&c.to_le_bytes());
            }
            expected[0x48] = 1;
            expected[0x4a] = 0x55;
            assert_eq!(actual, expected);
        }
        let mut guard = [0x55; 0x4a];
        assert_eq!(
            fill_node_metadata(9, &mut guard),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            fill_node_metadata(u32::MAX, &mut guard),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(
            fill_node_metadata(0, &mut guard[..0x49]),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(guard, [0x55; 0x4a]);
    }

    #[test]
    fn wave14_live_rtx5090_621_wire_parity_regression() {
        use controls::cmd;
        let srv = RmServer::new();
        let gb202_boot42 = (0x1b2 << 20) | (0xa << 16) | (0x1 << 12);
        let gb202 = ProbedIdentity {
            boot0: 0,
            boot42: gb202_boot42,
            boot_id: BootId::decode(0, gb202_boot42),
            arch_family: ArchFamily::Blackwell2,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: Some("gsp_ga10x.bin"),
        };

        // 1. \\.\NvAdminDevice IOCTL 0x08DE0004 (WDDM mode=1 -> 1 adapter; TCC mode=2 -> 0)
        let mut enum_buf = [0u8; NvAdminEnumAdapters::SIZE];
        enum_buf[0..4].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(
            srv.dispatch_admin_enum_adapters(&mut enum_buf).unwrap(),
            0x88
        );
        let e1 = NvAdminEnumAdapters::decode(&enum_buf).unwrap();
        assert_eq!(
            (e1.mode, e1.adapter_count, e1.adapter_ids[0]),
            (1, 1, 0x0100)
        );

        enum_buf.fill(0);
        enum_buf[0..4].copy_from_slice(&2u32.to_le_bytes());
        srv.dispatch_admin_enum_adapters(&mut enum_buf).unwrap();
        let e2 = NvAdminEnumAdapters::decode(&enum_buf).unwrap();
        assert_eq!((e2.mode, e2.adapter_count), (2, 0));

        // 2. UMDRIVERPRIVATE 0xCDF8 (NVKM signature, PCI IDs, board_id, drv ver) & 0x040D compact
        let mut u621 = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
        u621[0..4].copy_from_slice(&NVL_ESC_SIGNATURE.to_le_bytes());
        u621[0x0c..0x10].copy_from_slice(&NVL_ESC_CLIENT_SIGNATURE.to_le_bytes());
        fill_umdriver_private(Some(gb202), 1, 0x0600, &mut u621).unwrap();
        assert_eq!(
            u32::from_le_bytes(u621[0x0c..0x10].try_into().unwrap()),
            NVL_ESC_KMD_SIGNATURE
        );
        assert_eq!(
            u32::from_le_bytes(u621[0x30..0x34].try_into().unwrap()),
            0x2b85
        );
        assert_eq!(
            u32::from_le_bytes(u621[0x3c..0x40].try_into().unwrap()),
            0x2b85_10de
        );
        assert_eq!(
            u32::from_le_bytes(u621[0xec..0xf0].try_into().unwrap()),
            0x1b0
        );
        assert_eq!(
            u32::from_le_bytes(u621[0x3e24..0x3e28].try_into().unwrap()),
            0x0600
        );
        assert_eq!(
            u32::from_le_bytes(u621[0xbcc0..0xbcc4].try_into().unwrap()),
            62147
        );

        let mut u40d = vec![0u8; UMDRIVERPRIVATE_COMPACT_SIZE];
        fill_umdriver_private(Some(gb202), 1, 0x0600, &mut u40d).unwrap();
        assert_eq!(
            u32::from_le_bytes(u40d[0x34..0x38].try_into().unwrap()),
            0x2b85
        );
        assert_eq!(
            u32::from_le_bytes(u40d[0x38..0x3c].try_into().unwrap()),
            0x1b0
        );
        assert_eq!(
            u32::from_le_bytes(u40d[0x3c..0x40].try_into().unwrap()),
            0x2
        );

        // 3. Live-verified R620 RM control wire formats
        let mut short_name = [0u8; 64];
        assert_eq!(
            controls::dispatch_rm_control(
                Some(gb202),
                cmd::NV2080_CTRL_CMD_GPU_GET_SHORT_NAME_STRING,
                &mut short_name
            ),
            NvStatus::OK
        );
        assert!(short_name.starts_with(b"GB202-A\0"));

        let mut arch = [0u8; 16];
        assert_eq!(
            controls::dispatch_rm_control(
                Some(gb202),
                cmd::NV2080_CTRL_CMD_MC_GET_ARCH_INFO,
                &mut arch
            ),
            NvStatus::OK
        );
        assert_eq!(u32::from_le_bytes(arch[0..4].try_into().unwrap()), 0x1b0);
        assert_eq!(u32::from_le_bytes(arch[4..8].try_into().unwrap()), 0x2);
        assert_eq!(u32::from_le_bytes(arch[8..12].try_into().unwrap()), 0xa1);
        assert_eq!(u32::from_le_bytes(arch[12..16].try_into().unwrap()), 0x1);

        let mut pci = [0u8; 16];
        assert_eq!(
            controls::dispatch_rm_control(
                Some(gb202),
                cmd::NV2080_CTRL_CMD_BUS_GET_PCI_INFO,
                &mut pci
            ),
            NvStatus::OK
        );
        assert_eq!(u32::from_le_bytes(pci[12..16].try_into().unwrap()), 0x2b85);

        let mut bars = [0u8; 200];
        assert_eq!(
            controls::dispatch_rm_control(
                Some(gb202),
                cmd::NV2080_CTRL_CMD_BUS_GET_PCI_BAR_INFO,
                &mut bars
            ),
            NvStatus::OK
        );
        assert_eq!(u32::from_le_bytes(bars[0..4].try_into().unwrap()), 4);
        assert_eq!(u32::from_le_bytes(bars[0x0c..0x10].try_into().unwrap()), 64);
        assert_eq!(
            u32::from_le_bytes(bars[0x24..0x28].try_into().unwrap()),
            32768
        );

        let mut pstate = [0u8; 4];
        assert_eq!(
            controls::dispatch_rm_control(
                Some(gb202),
                cmd::NV2080_CTRL_CMD_PERF_GET_CURRENT_PSTATE,
                &mut pstate
            ),
            NvStatus::OK
        );
        assert_eq!(u32::from_le_bytes(pstate), 0x0000_0001); // Bitmask 1 << 0 (P0)

        let mut registered = identity::Registration::active(0x100);
        registered.complete(NvStatus::OK, [0x3f; 16]);
        let mut gid = [0u8; 268];
        gid[4..8].copy_from_slice(&1u32.to_le_bytes()); // ASCII format
        assert_eq!(
            controls::dispatch_registered(
                Some(gb202),
                &registered,
                None,
                cmd::NV2080_CTRL_CMD_GPU_GET_GID_INFO,
                &mut gid
            ),
            NvStatus::OK
        );
        assert_eq!(u32::from_le_bytes(gid[8..12].try_into().unwrap()), 41);
        assert!(gid[0x0c..].starts_with(b"GPU-"));

        let mut probed = [0u8; 384];
        assert_eq!(
            controls::dispatch_rm_control(
                Some(gb202),
                cmd::NV0000_CTRL_CMD_GPU_GET_PROBED_IDS,
                &mut probed
            ),
            NvStatus::OK
        );
        assert_eq!(
            u32::from_le_bytes(probed[32 * 4..33 * 4].try_into().unwrap()),
            u32::MAX
        );

        let mut idv2 = [0u8; 32];
        idv2[..4].copy_from_slice(&probed[..4]);
        assert_eq!(
            controls::dispatch_rm_control(
                Some(gb202),
                cmd::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2,
                &mut idv2
            ),
            NvStatus::OK
        );
        assert_eq!(
            u32::from_le_bytes(idv2[0x1c..0x20].try_into().unwrap()),
            u32::MAX
        );
    }

    #[test]
    fn wave16_live_umd_cuda_vulkan_nvml_parity() {
        use controls::cmd;
        let mut srv = RmServer::new();
        srv.set_gpu_id(0x0600);
        let gb202_boot42 = (0x1b2 << 20) | (0xa << 16) | (0x1 << 12);
        let gb202 = ProbedIdentity {
            boot0: 0,
            boot42: gb202_boot42,
            boot_id: BootId::decode(0, gb202_boot42),
            arch_family: ArchFamily::Blackwell2,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: Some("gsp_ga10x.bin"),
        };

        // 1. UMDRIVERPRIVATE (0xCDF8) Wave 16 CUDA/NVML fields
        let mut u621 = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
        fill_umdriver_private(Some(gb202), 1, 0x0600, &mut u621).unwrap();
        assert_eq!(
            u32::from_le_bytes(u621[0x00f0..0x00f4].try_into().unwrap()),
            0x2
        );
        assert_eq!(
            u32::from_le_bytes(u621[0x13d7..0x13db].try_into().unwrap()),
            3
        ); // PCIe
        assert_eq!(
            u32::from_le_bytes(u621[0x144f..0x1453].try_into().unwrap()),
            6
        ); // PCI bus 6
        assert_eq!(
            u32::from_le_bytes(u621[0x1763..0x1767].try_into().unwrap()),
            0x3200
        );
        assert_eq!(
            u32::from_le_bytes(u621[0x18a7..0x18ab].try_into().unwrap()),
            6
        );
        assert_eq!(
            u32::from_le_bytes(u621[0x3e84..0x3e88].try_into().unwrap()),
            6
        );
        assert_eq!(
            u64::from_le_bytes(u621[0xb968..0xb970].try_into().unwrap()),
            32_607u64 * 1024 * 1024
        );
        assert_eq!(
            u32::from_le_bytes(u621[0xb998..0xb99c].try_into().unwrap()),
            140
        );
        assert_eq!(
            u32::from_le_bytes(u621[0xb99c..0xb9a0].try_into().unwrap()),
            0x000f
        );
        // UTF-16LE adapter name at +0xccf8 & ASCII chip string at +0xcd78
        assert_eq!(
            u16::from_le_bytes(u621[0xccf8..0xccfa].try_into().unwrap()),
            b'N' as u16
        );
        assert!(u621[0xcd78..].starts_with(b"GB202-A\0"));

        let mk_hdr = |eid: u32, sz: usize, sig: u32| NvlEscapeHeader {
            signature: NVL_ESC_SIGNATURE,
            version: NVL_ESC_VERSION_1_2,
            size: sz as u32,
            client_signature: sig,
            escape_id: eid,
            reserved0: [0; 3],
            context_id: 0,
            reserved1: [0; 3],
        };

        // 2. Exercise all four client signatures with the live-verified
        // 0xc0-byte adapter query. 0100002b is a 0x54-byte counter query.
        for client_sig in [
            NVL_ESC_CLIENT_SIGNATURE,
            0x4E56_4458,
            0x4E56_474C,
            0x4E56_4350,
        ] {
            let mut esc = vec![0u8; 0xc0];
            mk_hdr(esc_id::KMD_ADAPTER_INFO, esc.len(), client_sig)
                .encode(&mut esc[..NVL_ESC_HEADER_BYTES])
                .unwrap();
            srv.dispatch_nvl_escape(Some(gb202), &mut esc).unwrap();
            assert_eq!(esc[44..48], NVL_ESC_STATUS_SUCCESS.to_le_bytes());
            assert_eq!(esc[12..16], client_sig.to_le_bytes());
        }

        // 3. Wave 16 CUDA & Vulkan KMD/Common escapes
        // 0x0100_0113 KMD_CUDA_QUERY_UVA_RANGE (0x45 B)
        let mut uva = vec![0u8; 0x45];
        mk_hdr(
            esc_id::KMD_CUDA_QUERY_UVA_RANGE,
            0x45,
            NVL_ESC_CLIENT_SIGNATURE,
        )
        .encode(&mut uva[..NVL_ESC_HEADER_BYTES])
        .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut uva).unwrap();
        assert_eq!(uva[NVL_ESC_HEADER_BYTES], 1);
        assert_eq!(
            u64::from_le_bytes(
                uva[NVL_ESC_HEADER_BYTES + 5..NVL_ESC_HEADER_BYTES + 13]
                    .try_into()
                    .unwrap()
            ),
            0x0000_0100_0000_0000
        );

        // 0x0100_0057 KMD_GET_DEVICE_CONTEXT_HANDLE (0x38 B)
        let mut devctx = vec![0u8; 0x38];
        mk_hdr(
            esc_id::KMD_GET_DEVICE_CONTEXT_HANDLE,
            0x38,
            NVL_ESC_CLIENT_SIGNATURE,
        )
        .encode(&mut devctx[..NVL_ESC_HEADER_BYTES])
        .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut devctx).unwrap();
        assert_ne!(
            u64::from_le_bytes(
                devctx[NVL_ESC_HEADER_BYTES..NVL_ESC_HEADER_BYTES + 8]
                    .try_into()
                    .unwrap()
            ),
            0
        );

        // Vulkan/CUDA query escapes succeed cleanly
        for (eid, sz) in [
            (esc_id::KMD_QUERY_REGISTRY, 0x140usize),
            (esc_id::KMD_QUERY_CAPS_69, 0x40),
            (esc_id::KMD_QUERY_GL_FEATURE, 0xa8),
            (esc_id::KMD_CUDA_QUERY_VA_162, 0x50),
            (esc_id::KMD_CUDA_QUERY_CTX_ID, 0x34),
            (esc_id::KMD_CUDA_SET_CTX_PARAM, 0x34),
            (esc_id::COMMON_DRS_QUERY, 0xac),
        ] {
            let mut buf = vec![0u8; sz];
            mk_hdr(eid, sz, NVL_ESC_CLIENT_SIGNATURE)
                .encode(&mut buf[..NVL_ESC_HEADER_BYTES])
                .unwrap();
            assert_eq!(srv.dispatch_nvl_escape(Some(gb202), &mut buf).unwrap(), sz);
        }

        // 4. NV00DE_RUSD (0x00de) alloc succeeds; NVOS33-layout 0x0500_001B map returns NOT_SUPPORTED
        let h_client = srv
            .alloc_object(0, 0, 0, rm_class::NV01_ROOT_CLIENT)
            .unwrap();
        srv.alloc_object(h_client, h_client, 0x1001, rm_class::NV01_DEVICE_0)
            .unwrap();
        srv.alloc_object(h_client, 0x1001, 0x1003, rm_class::NV20_SUBDEVICE_0)
            .unwrap();
        srv.alloc_object(h_client, 0x1003, 0x1002, 0x00de).unwrap();
        use nv_win_abi::wddm::RmMapMemory;
        let mut map_buf = vec![0u8; NVL_ESC_HEADER_BYTES + RmMapMemory::SIZE];
        mk_hdr(
            esc_id::RM_MAP_MEMORY,
            map_buf.len(),
            NVL_ESC_CLIENT_SIGNATURE,
        )
        .encode(&mut map_buf[..NVL_ESC_HEADER_BYTES])
        .unwrap();
        RmMapMemory {
            h_client,
            h_device: 0x1001,
            h_memory: 0x1002,
            length: 0xc70,
            flags: 1,
            ..Default::default()
        }
        .encode(&mut map_buf[NVL_ESC_HEADER_BYTES..])
        .unwrap();
        srv.dispatch_nvl_escape(Some(gb202), &mut map_buf).unwrap();
        let result = RmMapMemory::decode(&map_buf[NVL_ESC_HEADER_BYTES..]).unwrap();
        assert_eq!(result.status, NvStatus::NOT_SUPPORTED.0);

        // 5. NV0000 attach controls & 0x2080_0406 timer correlation & 0x0000_0101 pointer preservation
        let mut attach = [0xffu8; 132];
        attach[..4].copy_from_slice(&0x600u32.to_le_bytes());
        for c in [
            cmd::NV0000_CTRL_CMD_GPU_ATTACH_IDS,
            cmd::NV0000_CTRL_CMD_GPU_DETACH_IDS,
            0x0000_021b,
            0x0000_0279,
            0x0000_0289,
            0x0000_0290,
        ] {
            assert_eq!(
                controls::dispatch_rm_control_with_gpu_id(Some(gb202), 0x0600, c, &mut attach),
                NvStatus::OK
            );
        }
        let mut corr = [0u8; 32];
        corr[1] = 1;
        assert_eq!(
            controls::dispatch_rm_control_with_gpu_id(Some(gb202), 0x0600, 0x2080_0406, &mut corr),
            NvStatus::OK
        );
        assert_ne!(u64::from_le_bytes(corr[8..16].try_into().unwrap()), 0);
        assert_ne!(u64::from_le_bytes(corr[16..24].try_into().unwrap()), 0);
        let mut classlist = [0u8; 16];
        classlist[8..16].copy_from_slice(&0x0000_7ff0_1234_5678u64.to_le_bytes());
        assert_eq!(
            controls::dispatch_rm_control_with_gpu_id(
                Some(gb202),
                0x0600,
                0x0000_0101,
                &mut classlist
            ),
            NvStatus::OK
        );
        assert_eq!(
            u64::from_le_bytes(classlist[8..16].try_into().unwrap()),
            0x0000_7ff0_1234_5678
        );
    }

    #[test]
    fn umd_nvml_clocks_stay_on_the_captured_gb202() {
        let boot42 = (0xa << 16) | (0x1 << 12);
        let mk = |family: ArchFamily| ProbedIdentity {
            boot0: 0,
            boot42,
            boot_id: BootId::decode(0, boot42),
            arch_family: family,
            gsp_abi: GspAbiVersion::R620,
            gsp_firmware: None,
        };
        let clocks = |id: Option<ProbedIdentity>| {
            let mut out = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
            fill_umdriver_private(id, 1, 0x0600, &mut out).unwrap();
            (
                u32::from_le_bytes(out[0x00a8..0x00ac].try_into().unwrap()),
                u32::from_le_bytes(out[0x00ac..0x00b0].try_into().unwrap()),
                u32::from_le_bytes(out[0x00b0..0x00b4].try_into().unwrap()),
            )
        };
        let captured = (2_407_000u32, 14_001_000u32, 1_950_000u32);
        assert_eq!(clocks(None), captured);
        assert_eq!(clocks(Some(mk(ArchFamily::Blackwell2))), captured);
        assert_eq!(
            clocks(Some(mk(ArchFamily::Volta))),
            (1_530_000, 877_000, 1_350_000)
        );
        assert_eq!(
            clocks(Some(mk(ArchFamily::Hopper))),
            (1_980_000, 2_619_000, 1_650_000)
        );
        assert_eq!(
            clocks(Some(mk(ArchFamily::Ada))),
            (2_520_000, 10_501_000, 1_950_000)
        );
        for family in [
            ArchFamily::Ampere,
            ArchFamily::Turing,
            ArchFamily::Pascal,
            ArchFamily::Maxwell1,
            ArchFamily::Maxwell2,
            ArchFamily::Blackwell1,
            ArchFamily::Rubin,
        ] {
            assert_eq!(clocks(Some(mk(family))), (0, 0, 0), "{family:?}");
        }
    }

    #[test]
    fn gr_zcull_section_clears_bounds_writes_header_and_continues_after_slot_failure() {
        let mut out = vec![0xa5u8; UMDRIVERPRIVATE_SIZE_621];
        let mut calls = 0usize;
        assert_eq!(
            GrZcullSection {
                header_3b40: 0x1122_3344,
                header_3b44: 0x5566_7788,
                subdevice_count: 0,
            }
            .write(&mut out, |_| {
                calls += 1;
                Some([1; 10])
            }),
            Ok(())
        );
        assert_eq!(calls, 0);
        // Neighbors outside [0x6fc3, 0x710b) untouched.
        assert_eq!(out[GrZcullSection::START - 1], 0xa5);
        assert_eq!(out[GrZcullSection::END], 0xa5);
        assert_eq!(
            u32::from_le_bytes(out[0x6fc3..0x6fc7].try_into().unwrap()),
            0x1122_3344
        );
        assert_eq!(
            u32::from_le_bytes(out[0x6fc7..0x6fcb].try_into().unwrap()),
            0x5566_7788
        );
        assert!(out[GrZcullSection::SLOTS_START..GrZcullSection::END]
            .iter()
            .all(|&b| b == 0));

        // Partial failure on slot 1: sticky INSUFFICIENT_RESOURCES, slot 2 still queried and written.
        let mut visited = [false; 3];
        let res = GrZcullSection {
            header_3b40: 0xaaaa_0001,
            header_3b44: 0xbbbb_0002,
            subdevice_count: 3,
        }
        .write(&mut out, |i| {
            visited[i] = true;
            match i {
                0 => Some([0x10; 10]),
                1 => None,
                2 => Some([0x30; 10]),
                _ => None,
            }
        });
        assert_eq!(res, Err(NvStatus::INSUFFICIENT_RESOURCES));
        assert_eq!(visited, [true, true, true]);
        assert_eq!(
            u32::from_le_bytes(out[0x6fc3..0x6fc7].try_into().unwrap()),
            0xaaaa_0001
        );
        assert_eq!(
            u32::from_le_bytes(out[0x6fc7..0x6fcb].try_into().unwrap()),
            0xbbbb_0002
        );
        assert_eq!(
            u32::from_le_bytes(out[0x6fcb..0x6fcf].try_into().unwrap()),
            0x10
        );
        assert!(out[0x6fcb + 0x28..0x6fcb + 0x50].iter().all(|&b| b == 0));
        assert_eq!(
            u32::from_le_bytes(out[0x6fcb + 0x50..0x6fcb + 0x54].try_into().unwrap()),
            0x30
        );
    }

    #[test]
    fn adapter_feature_flags_and_pre_node_pair_match_a32_and_a14_truth_tables() {
        for cap68 in [false, true] {
            for flag_1224a in [false, true] {
                let mut out = vec![0xffu8; UMDRIVERPRIVATE_SIZE_621];
                AdapterFeatureFlags { cap68, flag_1224a }.write(&mut out);
                let ccd4 = u32::from_le_bytes(out[0xccd4..0xccd8].try_into().unwrap());
                let ccd8 = u32::from_le_bytes(out[0xccd8..0xccdc].try_into().unwrap());
                assert_eq!(ccd4, u32::from(cap68));
                assert_eq!(ccd8, u32::from(cap68 && flag_1224a));
            }
        }

        // A14 cached path: skips RM fallback and writes +731f / +7323 without touching +731b.
        let mut out = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
        out[0x731b..0x731f].copy_from_slice(&0xdead_beefu32.to_le_bytes());
        let mut rm_called = false;
        PreNodePair {
            global_bit2: true,
            out_plus14_nonzero: true,
            v2a8_ready: true,
            cached_21130: 0x2222_3333_4444_5555,
        }
        .write(&mut out, || {
            rm_called = true;
            Some((1, 2))
        });
        assert!(!rm_called);
        assert_eq!(
            u32::from_le_bytes(out[0x731b..0x731f].try_into().unwrap()),
            0xdead_beef
        );
        assert_eq!(
            u32::from_le_bytes(out[0x731f..0x7323].try_into().unwrap()),
            0x4444_5555
        );
        assert_eq!(
            u32::from_le_bytes(out[0x7323..0x7327].try_into().unwrap()),
            0x2222_3333
        );

        // A14 RM fallback success and failure (each missing gate forces RM fallback).
        for (g, p14, v2a8) in [
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            let mut out = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
            PreNodePair {
                global_bit2: g,
                out_plus14_nonzero: p14,
                v2a8_ready: v2a8,
                cached_21130: 0x9999_8888_7777_6666,
            }
            .write(&mut out, || Some((0xaaaa_1111, 0xbbbb_2222)));
            assert_eq!(
                u32::from_le_bytes(out[0x731f..0x7323].try_into().unwrap()),
                0xaaaa_1111
            );
            assert_eq!(
                u32::from_le_bytes(out[0x7323..0x7327].try_into().unwrap()),
                0xbbbb_2222
            );

            // RM failure preserves initialized zero.
            let mut zero_out = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
            PreNodePair {
                global_bit2: g,
                out_plus14_nonzero: p14,
                v2a8_ready: v2a8,
                cached_21130: 0x9999_8888_7777_6666,
            }
            .write(&mut zero_out, || None);
            assert_eq!(
                u32::from_le_bytes(zero_out[0x731f..0x7323].try_into().unwrap()),
                0
            );
            assert_eq!(
                u32::from_le_bytes(zero_out[0x7323..0x7327].try_into().unwrap()),
                0
            );
        }
    }

    #[test]
    fn node_and_adapter_perf_data_match_p03_exact_sizes_and_scaling() {
        let mut short = [0u8; 0x20];
        assert_eq!(
            NodePerfData::default().encode(&mut short),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        let mut node_buf = [0xa5u8; NodePerfData::SIZE];
        let latency = 0xfeed_face_cafe_babeu64;
        node_buf[0x24..0x2c].copy_from_slice(&latency.to_le_bytes());
        assert_eq!(
            NodePerfData {
                current_khz: 2_407_000,
                max_khz: 3_090_000,
                voltage_uv: 950_999,
                voltage_max_uv: 1_075_500,
            }
            .encode(&mut node_buf),
            Ok(())
        );
        assert_eq!(
            u64::from_le_bytes(node_buf[0x00..0x08].try_into().unwrap()),
            2_407_000_000
        );
        assert_eq!(
            u64::from_le_bytes(node_buf[0x08..0x10].try_into().unwrap()),
            3_090_000_000
        );
        assert_eq!(
            u64::from_le_bytes(node_buf[0x10..0x18].try_into().unwrap()),
            3_090_000_000
        );
        assert_eq!(
            u32::from_le_bytes(node_buf[0x18..0x1c].try_into().unwrap()),
            950
        );
        assert_eq!(
            u32::from_le_bytes(node_buf[0x1c..0x20].try_into().unwrap()),
            1_075
        );
        assert_eq!(
            u32::from_le_bytes(node_buf[0x20..0x24].try_into().unwrap()),
            1_075
        );
        assert_eq!(
            u64::from_le_bytes(node_buf[0x24..0x2c].try_into().unwrap()),
            latency
        );

        let mut bad_adp = [0u8; 0x38];
        assert_eq!(
            AdapterPerfData::default().encode(&mut bad_adp),
            Err(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(AdapterPerfData::scale_power_deci_pct(150_000, 0), 0);
        assert_eq!(AdapterPerfData::scale_power_deci_pct(150_000, 575_000), 260);
        assert_eq!(AdapterPerfData::scale_temp_q8_deci_c(65 << 8), 650);
        let mut adp_buf = [0xa5u8; AdapterPerfData::SIZE];
        assert_eq!(
            AdapterPerfData {
                memory_khz: 14_001_000,
                memory_max_khz: 14_001_000,
                fan_rpm: 1_850,
                power_deci_pct: AdapterPerfData::scale_power_deci_pct(150_000, 575_000),
                temp_deci_c: AdapterPerfData::scale_temp_q8_deci_c(65 << 8),
            }
            .encode(&mut adp_buf),
            Ok(())
        );
        assert_eq!(
            u64::from_le_bytes(adp_buf[0x00..0x08].try_into().unwrap()),
            14_001_000_000
        );
        assert_eq!(
            u32::from_le_bytes(adp_buf[0x28..0x2c].try_into().unwrap()),
            1_850
        );
        assert_eq!(
            u32::from_le_bytes(adp_buf[0x2c..0x30].try_into().unwrap()),
            260
        );
        assert_eq!(
            u32::from_le_bytes(adp_buf[0x30..0x34].try_into().unwrap()),
            650
        );
        assert_eq!(adp_buf[0x34], 0);
    }

    #[test]
    fn wide_memory_fields_match_a34_cap_alignment_and_unconditional_stores() {
        let mut out = vec![0xffu8; UMDRIVERPRIVATE_SIZE_621];
        // cap36 clear zeroes +b988 while writing unconditional +cdd0/+cdd8/+cde0.
        WideMemoryFields {
            cap36: false,
            p_flag: true,
            q_val: 100 << 20,
            field_4650: 50 << 20,
            segment_v230: 0x1122_3344_5566_7788,
            field_d010: 0x99aa_bbcc_ddee_ff00,
            field_3c88: 0x0102_0304_0506_0708,
        }
        .write(&mut out);
        assert_eq!(
            u64::from_le_bytes(out[0xb988..0xb990].try_into().unwrap()),
            0
        );
        assert_eq!(
            u64::from_le_bytes(out[0xb990..0xb998].try_into().unwrap()),
            100 << 20
        );
        assert_eq!(
            u64::from_le_bytes(out[0xcdd0..0xcdd8].try_into().unwrap()),
            0x1122_3344_5566_7788
        );
        assert_eq!(
            u64::from_le_bytes(out[0xcdd8..0xcde0].try_into().unwrap()),
            0x99aa_bbcc_ddee_ff00
        );
        assert_eq!(
            u64::from_le_bytes(out[0xcde0..0xcde8].try_into().unwrap()),
            0x0102_0304_0506_0708
        );

        // Unaligned candidate < aligned cap is preserved unaligned.
        let q = (10 << 20) + 5; // 20% = 2 MiB + 1 -> align_up(1 MiB) = 3 MiB
        assert_eq!(WideMemoryFields::aligned_cap(q), 3 << 20);
        let unaligned_cand = (2 << 20) + 0x1234;
        let w = WideMemoryFields {
            cap36: true,
            p_flag: false,
            q_val: q,
            field_4650: unaligned_cand + 0x4000,
            segment_v230: 0x4000,
            field_d010: 0,
            field_3c88: 0,
        };
        assert_eq!(w.b988(), unaligned_cand);
        assert_eq!(w.b990(), 0);

        // Candidate >= cap clamps to aligned cap; q == 0 yields 0.
        assert_eq!(
            WideMemoryFields {
                cap36: true,
                p_flag: true,
                q_val: q,
                ..Default::default()
            }
            .b988(),
            3 << 20
        );
        assert_eq!(
            WideMemoryFields {
                cap36: true,
                p_flag: false,
                q_val: 0,
                field_4650: 100,
                segment_v230: 200, // wrapping underflow still >= 0 cap -> 0
                ..Default::default()
            }
            .b988(),
            0
        );
    }

    #[test]
    fn rm_server_publishes_wide_memory_fields_in_private_buffer() {
        let mut srv = std::boxed::Box::new(RmServer::new());
        let fields = WideMemoryFields {
            cap36: true,
            p_flag: true,
            q_val: 0x0000_0001_0000_0000,
            field_4650: 0x0000_0008_0000_0000,
            segment_v230: 0x0000_0007_f000_0000,
            field_d010: 0x0000_0000_0100_0000,
            field_3c88: 0x0000_0000_0020_0000,
        };
        srv.set_wide_memory(Some(fields));
        assert_eq!(srv.wide_memory(), Some(fields));

        let mut out = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
        srv.write_private(None, 1, &mut out).unwrap();
        assert_eq!(out[0xb988..0xb990], fields.b988().to_le_bytes());
        assert_eq!(out[0xb990..0xb998], fields.b990().to_le_bytes());
        assert_eq!(out[0xcdd0..0xcdd8], fields.segment_v230.to_le_bytes());
        assert_eq!(out[0xcdd8..0xcde0], fields.field_d010.to_le_bytes());
        assert_eq!(out[0xcde0..0xcde8], fields.field_3c88.to_le_bytes());

        srv.init_zeroed();
        assert!(srv.wide_memory().is_none());
    }

    #[test]
    fn base_private_fields_match_a03_split_and_a06_a07_bitfield_merges() {
        let mut srv = std::boxed::Box::new(RmServer::new());
        let fields = BasePrivateFields {
            cache_1824: 0x1234_567b,
            flags_04: 0x00ff_ffff,
            flags_1874: 0x2,
            byte_1878: 7,
            byte_188c: 1,
        };
        let mut baseline = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
        srv.write_private(None, 1, &mut baseline).unwrap();
        let pre_189f = u32::from_le_bytes([
            baseline[0x189f],
            baseline[0x18a0],
            baseline[0x18a1],
            baseline[0x18a2],
        ]);
        let pre_18b7 = u32::from_le_bytes([
            baseline[0x18b7],
            baseline[0x18b8],
            baseline[0x18b9],
            baseline[0x18ba],
        ]);

        srv.set_base_private(Some(fields));
        assert_eq!(srv.base_private(), Some(fields));

        let mut out = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
        srv.write_private(None, 1, &mut out).unwrap();
        assert_eq!(out[0x00ec..0x00f0], 0x1234_5670u32.to_le_bytes());
        assert_eq!(out[0x00f0..0x00f4], 0x0000_000bu32.to_le_bytes());
        assert_eq!(out[0x18af..0x18b3], 1u32.to_le_bytes());
        assert_eq!(out[0x18b3..0x18b7], 1u32.to_le_bytes());
        assert_eq!(
            out[0x189f..0x18a3],
            fields.merge_189f(pre_189f).to_le_bytes()
        );
        assert_eq!(
            out[0x18b7..0x18bb],
            fields.merge_18b7(pre_18b7).to_le_bytes()
        );

        // Independent one-bit-at-a-time mapping assertions (verified against 141950d0b..ed1):
        // flags_1874 bits 0..1 -> +0x189f bits 0..1
        assert_eq!(
            BasePrivateFields {
                flags_1874: 0x1,
                ..Default::default()
            }
            .merge_189f(0),
            0x0000_0001
        );
        assert_eq!(
            BasePrivateFields {
                flags_1874: 0x2,
                ..Default::default()
            }
            .merge_189f(0),
            0x0000_0002
        );
        // flags_04 >> 5 -> +0x189f bits 2..7 (src bits 7..12)
        for src_bit in 7u32..=12 {
            let expected = 1u32 << (src_bit - 5);
            assert_eq!(
                BasePrivateFields {
                    flags_04: 1u32 << src_bit,
                    ..Default::default()
                }
                .merge_189f(0),
                expected
            );
        }
        // byte_188c bit 0 -> +0x189f bit 8; flags_04 bit 13 -> bit 9; byte_1878 != 0 -> bit 14
        assert_eq!(
            BasePrivateFields {
                byte_188c: 1,
                ..Default::default()
            }
            .merge_189f(0),
            0x0000_0100
        );
        assert_eq!(
            BasePrivateFields {
                flags_04: 1 << 13,
                ..Default::default()
            }
            .merge_189f(0),
            0x0000_0200
        );
        assert_eq!(
            BasePrivateFields {
                byte_1878: 7,
                ..Default::default()
            }
            .merge_189f(0),
            0x0000_4000
        );
        // flags_04 bit 16 -> +0x189f bit 19; bit 17 -> bit 21; bits 20..23 -> bits 25..28
        for (src_bit, dst_bit) in [(16, 19), (17, 21), (20, 25), (21, 26), (22, 27), (23, 28)] {
            assert_eq!(
                BasePrivateFields {
                    flags_04: 1u32 << src_bit,
                    ..Default::default()
                }
                .merge_189f(0),
                1u32 << dst_bit
            );
        }
        // flags_04 >> 3 -> +0x18b7 bits 1..3 (src bits 4..6)
        for (src_bit, dst_bit) in [(4, 1), (5, 2), (6, 3)] {
            assert_eq!(
                BasePrivateFields {
                    flags_04: 1u32 << src_bit,
                    ..Default::default()
                }
                .merge_18b7(0),
                1u32 << dst_bit
            );
        }

        // Verify untouched bits in +0x189f and +0x18b7 are preserved.
        let untouched_189f = 0xe1d7_bc00u32;
        assert_eq!(
            BasePrivateFields::default().merge_189f(untouched_189f),
            untouched_189f
        );
        assert_eq!(
            BasePrivateFields::default().merge_18b7(0xffff_fff1),
            0xffff_fff1
        );

        srv.init_zeroed();
        assert!(srv.base_private().is_none());
    }

    #[test]
    fn process_policy_and_display_enumeration_match_a20_a21_a22_contracts() {
        // A20: preserves bits 1..31, defaults to 0 on negative status, skips when owner absent.
        let mut out = vec![0u8; UMDRIVERPRIVATE_SIZE_621];
        out[ProcessPolicy::OFFSET..ProcessPolicy::OFFSET + 4]
            .copy_from_slice(&0xaaaa_aaa0u32.to_le_bytes());
        ProcessPolicy {
            has_process_owner: false,
            query_status: 0,
            enable_gr1374_raw: 1,
        }
        .write(&mut out);
        assert_eq!(
            out[ProcessPolicy::OFFSET..ProcessPolicy::OFFSET + 4],
            0xaaaa_aaa0u32.to_le_bytes()
        );
        ProcessPolicy {
            has_process_owner: true,
            query_status: 0,
            enable_gr1374_raw: 5,
        }
        .write(&mut out);
        assert_eq!(
            out[ProcessPolicy::OFFSET..ProcessPolicy::OFFSET + 4],
            0xaaaa_aaa1u32.to_le_bytes()
        );
        ProcessPolicy {
            has_process_owner: true,
            query_status: -1,
            enable_gr1374_raw: 1,
        }
        .write(&mut out);
        assert_eq!(
            out[ProcessPolicy::OFFSET..ProcessPolicy::OFFSET + 4],
            0xaaaa_aaa0u32.to_le_bytes()
        );

        // RmServer wiring for A20.
        let mut srv = std::boxed::Box::new(RmServer::new());
        srv.set_process_policy(Some(ProcessPolicy {
            has_process_owner: true,
            query_status: 0,
            enable_gr1374_raw: 1,
        }));
        srv.write_private(None, 1, &mut out).unwrap();
        assert_eq!(out[ProcessPolicy::OFFSET] & 1, 1);
        srv.init_zeroed();
        assert!(srv.process_policy().is_none());

        // A21/A22: null display skips all callbacks.
        assert_eq!(
            DisplayPrivateEnumeration::run(
                false,
                &mut out,
                |_| panic!(),
                |_, _| panic!(),
                |_| panic!()
            ),
            0
        );
        // Zero count still invokes finalize at +0xaddb.
        let mut finalized = false;
        assert_eq!(
            DisplayPrivateEnumeration::run(
                true,
                &mut out,
                |src| {
                    let c_off = DisplayPrivateEnumeration::COUNT_OFFSET
                        - DisplayPrivateEnumeration::SRC_BASE;
                    src[c_off..c_off + 4].copy_from_slice(&0u32.to_le_bytes());
                    true
                },
                |_, _| panic!(),
                |tail| {
                    tail[0] = 0x77;
                    finalized = true;
                }
            ),
            0
        );
        assert!(finalized);
        assert_eq!(out[DisplayPrivateEnumeration::FINAL_OFFSET], 0x77);

        // Count > 16 clamps to 16; partial failure on record 1 continues to record 2..15.
        let mut expanded = 0usize;
        let count = DisplayPrivateEnumeration::run(
            true,
            &mut out,
            |src| {
                for i in 0..16usize {
                    let k = 0x10 + i * DisplayPrivateEnumeration::SRC_STRIDE;
                    src[k..k + 4].copy_from_slice(&(0x100u32 + i as u32).to_le_bytes());
                }
                let c_off =
                    DisplayPrivateEnumeration::COUNT_OFFSET - DisplayPrivateEnumeration::SRC_BASE;
                src[c_off..c_off + 4].copy_from_slice(&20u32.to_le_bytes());
                true
            },
            |i, rec| {
                expanded += 1;
                let key = u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]);
                assert_eq!(key, 0x100 + i as u32);
                rec[4] = i as u8;
                i != 1 // fail record 1, must still expand 2..15
            },
            |_| {},
        );
        assert_eq!(count, 16);
        assert_eq!(expanded, 16);
        assert_eq!(
            out[DisplayPrivateEnumeration::DEST_BASE + 15 * 0x210 + 4],
            15
        );
    }

    #[test]
    fn cached_private_blob_matches_a28_a29_lazy_init_bounds_and_failure_cleanup() {
        let mut backing = vec![0u8; CachedPrivateBlob::MAX_LEN];
        let mut blob = CachedPrivateBlob::default();
        let mut out = vec![0xa5u8; UMDRIVERPRIVATE_SIZE_621];

        // Unpopulated blob skips both length and payload writes.
        blob.publish(Some(&backing), &mut out);
        assert_eq!(out[CachedPrivateBlob::LEN_OFFSET], 0xa5);

        // Size query failure propagates status and leaves unpopulated.
        assert_eq!(
            blob.populate(&mut backing, || Err(0xC01E_051D), true, |_| panic!()),
            Err(0xC01E_051D)
        );
        assert!(!blob.populated);

        // Oversize (> 0xf9e) and allocation failure return STATUS_INSUFFICIENT_RESOURCES.
        assert_eq!(
            blob.populate(
                &mut backing,
                || Ok((CachedPrivateBlob::MAX_LEN + 1) as u32),
                true,
                |_| panic!()
            ),
            Err(CachedPrivateBlob::STATUS_INSUFFICIENT_RESOURCES)
        );
        assert_eq!(
            blob.populate(&mut backing, || Ok(16), false, |_| panic!()),
            Err(CachedPrivateBlob::STATUS_INSUFFICIENT_RESOURCES)
        );

        // Fetch failure cleans up populated/len and propagates status.
        assert_eq!(
            blob.populate(&mut backing, || Ok(16), true, |_| Err(0xC01E_051E)),
            Err(0xC01E_051E)
        );
        assert!(!blob.populated);
        assert_eq!(blob.len, 0);

        // Successful synthetic populate + idempotent second call.
        blob.populate(
            &mut backing,
            || Ok(6),
            true,
            |dst| {
                dst.copy_from_slice(&[1, 2, 3, 4, 5, 6]);
                Ok(())
            },
        )
        .unwrap();
        blob.populate(&mut backing, || panic!(), false, |_| panic!())
            .unwrap();
        blob.publish(Some(&backing), &mut out);
        assert_eq!(
            out[CachedPrivateBlob::LEN_OFFSET..CachedPrivateBlob::LEN_OFFSET + 4],
            6u32.to_le_bytes()
        );
        assert_eq!(
            &out[CachedPrivateBlob::DATA_OFFSET..CachedPrivateBlob::DATA_OFFSET + 6],
            &[1, 2, 3, 4, 5, 6]
        );
        assert_eq!(out[CachedPrivateBlob::DATA_OFFSET + 6], 0xa5);

        // Zero-length populated blob writes 0 length and leaves payload untouched.
        let zero_blob = CachedPrivateBlob {
            populated: true,
            len: 0,
        };
        zero_blob.publish(Some(&backing), &mut out);
        assert_eq!(
            out[CachedPrivateBlob::LEN_OFFSET..CachedPrivateBlob::LEN_OFFSET + 4],
            0u32.to_le_bytes()
        );
        assert_eq!(out[CachedPrivateBlob::DATA_OFFSET], 1);

        // Missing backing or oversize length zeroes all 0xf9e payload bytes.
        let bad_blob = CachedPrivateBlob {
            populated: true,
            len: (CachedPrivateBlob::MAX_LEN + 1) as u32,
        };
        bad_blob.publish(Some(&backing), &mut out);
        assert!(out[CachedPrivateBlob::DATA_OFFSET
            ..CachedPrivateBlob::DATA_OFFSET + CachedPrivateBlob::MAX_LEN]
            .iter()
            .all(|&b| b == 0));
    }
}

#[cfg(test)]
mod channel_tests;
