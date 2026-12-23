//! Ordinary VidMm allocation ownership. An OS ID, a dxgkrnl release
//! cookie, a backing allocation and a device opening have separate lives.
//! See 621.01 1418c3310, 1418d37b0, 1418cc7d0 and 140dfc400.

use super::*;
use core::ptr::{addr_of_mut, null_mut};
use nv_win_core::paging::{accounting, residency};
use nv_win_core::wddm_state::{allocation as model, AllocationInput, WddmAllocationEntry};

type Private = [u8; AllocationInput::PRIVATE_BYTES];

#[repr(C)]
pub(super) struct Request {
    pub id: u32,
    pub kind: u32,
    pub flags: u32,
}

#[repr(C)]
pub(super) struct Release {
    pub cookie: Pvoid,
    pub kind: u32,
    pad: u32,
}

type AcquireHandle = unsafe extern "system" fn(*const Request, *mut Pvoid) -> Pvoid;
type ReleaseHandle = unsafe extern "system" fn(Release);

#[derive(Clone, Copy, Default)]
#[repr(C)]
pub(super) struct Callbacks {
    pub acquire: Option<AcquireHandle>,
    pub release: Option<ReleaseHandle>,
}

#[repr(C)]
pub(super) struct Interface {
    pub prefix: DxgkInterfaceV2,
    pub handles: Callbacks,
}

#[repr(C)]
pub(super) struct Close {
    pub count: u32,
    pub pad: u32,
    pub list: *const Pvoid,
}

impl Callbacks {
    /// The prefix is always valid. 1419b1710 selects the later block
    /// from 5010h. Never form a reference to a truncated extension.
    pub(super) unsafe fn load(ptr: *const DxgkInterface) -> Self {
        if unsafe { (*ptr).version < 0x5010 || ((*ptr).size as usize) < size_of::<Interface>() } {
            return Self::default();
        }
        unsafe { (*ptr.cast::<Interface>()).handles }
    }
}

const _: () = {
    assert!(size_of::<Request>() == 12);
    assert!(offset_of!(Request, flags) == 8);
    assert!(size_of::<Release>() == 16);
    assert!(offset_of!(Release, kind) == 8);
    assert!(offset_of!(Interface, handles) == 0x120);
    assert!(offset_of!(Callbacks, release) == 8);
    assert!(size_of::<Interface>() == 0x130);
    assert!(offset_of!(Close, list) == 8);
    assert!(size_of::<Close>() == 16);
};

// Index by address solely to shorten nonpaged registry traversals.
// The bucket count imposes no allocation limit. Never follow a pointer
// supplied by a callback until the registry has established ownership.
const BUCKETS: usize = 256;
pub(super) struct Store {
    pub(super) bytes: accounting::Counters,
    buckets: [*mut Backing; BUCKETS],
    pub count: usize,
    devices: *mut WddmDeviceWrapper,
}

fn bucket(ptr: Pvoid) -> usize {
    ((ptr as usize >> 4) ^ (ptr as usize >> 13)) & (BUCKETS - 1)
}

pub(super) struct Device {
    mutex: crate::sync::DispatchMutex,
    queue: crate::sync::QueuedSpinLock,
    first: *mut Opening,
    last: *mut Opening,
    pub count: usize,
    reject_shared: bool,
    next: *mut WddmDeviceWrapper,
}

impl Device {
    pub(super) const fn new(flags: u32) -> Self {
        Self {
            mutex: crate::sync::DispatchMutex::uninit(),
            queue: crate::sync::QueuedSpinLock::uninit(),
            first: null_mut(),
            last: null_mut(),
            count: 0,
            reject_shared: flags & 2 != 0,
            next: null_mut(),
        }
    }
}

/// Assigned to VidMm only once construction and registration have
/// succeeded. The 0x28-byte usage hint is owned by this allocation.
pub(super) struct Backing {
    pub entry: WddmAllocationEntry,
    pub refs: model::References,
    pub usage_hint: [u64; 5],
    input: AllocationInput,
    metadata: model::Metadata,
    residency: residency::Resident,
    charge: accounting::Charge,
    rows: u32,
    // state_lock protects next. The resident mutex protects the
    // per-allocation list and retirement against a pinned concurrent Open.
    next: *mut Backing,
    mutex: crate::sync::DispatchMutex,
    retired: bool,
    first: *mut Opening,
    last: *mut Opening,
    pub count: usize,
}

#[repr(C)]
struct Links {
    prev: *mut Opening,
    next: *mut Opening,
}

#[repr(C)]
pub(super) struct Opening {
    pub id: u32,
    pub backing: *mut Backing,
    device: *mut WddmDeviceWrapper,
    mappings: [Pvoid; 2],
    pub flags: u32,
    claimed: bool,
    allocation: Links,
    device_links: Links,
    special: Links,
}

const CLEANED: u32 = 1 << 15;
const _: () = {
    assert!(size_of::<Opening>() == 0x60);
    assert!(offset_of!(Opening, backing) == 8);
    assert!(offset_of!(Opening, flags) == 0x28);
    assert!(offset_of!(Opening, allocation) == 0x30);
    assert!(offset_of!(Opening, device_links) == 0x40);
};

// SAFETY for pool helpers: only nonpaged records with no Rust drop
// glue and valid all-zero initial states are allocated here.
unsafe fn allocate<T>() -> *mut T {
    unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, size_of::<T>(), NVWIN_POOL_TAG).cast() }
}

unsafe fn free<T>(ptr: *mut T) {
    unsafe { ExFreePoolWithTag(ptr.cast(), NVWIN_POOL_TAG) }
}

// Construction/registration (1418cd3fe, 140dfba60). Populate in place
// so neither the mutex nor any address published to VidMm can move.
#[inline(never)]
pub(super) unsafe fn register(
    ctx: *mut WddmAdapterContext,
    a: *mut Backing,
    entry: WddmAllocationEntry,
    input: AllocationInput,
    p: &mut Private,
) {
    unsafe {
        addr_of_mut!((*a).input).write(input);
        addr_of_mut!((*a).entry).write(entry);
        addr_of_mut!((*a).metadata).write(model::Metadata::capture(p));
        addr_of_mut!((*a).charge).write(accounting::Charge::default());
        addr_of_mut!((*a).residency).write((*a).metadata.initial_residency());
        (*a).rows = u32::from_le_bytes(p[0x6a..0x6e].try_into().unwrap());
        (*a).metadata.publish(&(*a).input, p);
        (*a).mutex.init();
        addr_of_mut!((*a).refs).write(model::References::construction());
        let retained = (*a).refs.retain();
        debug_assert!(retained);
        let _guard = (*ctx).state_lock.lock_raise_to_dpc();
        let store = &mut (*ctx).allocations;
        let head = &mut store.buckets[bucket(a.cast())];
        (*a).next = *head;
        *head = a;
        store.count += 1;
    }
}

// A temporary pin covers the interval between registry lookup and
// publishing an opening. Success transfers this reference to H. On
// rejection the pin is released before the OS release list is drained.
struct Pin(*mut Backing, *mut WddmAdapterContext);
impl Drop for Pin {
    fn drop(&mut self) {
        unsafe {
            if (*self.0).refs.release() {
                // 140dfc3c0 -> 140dfecec. Unregister may precede the
                // last opening release. The pin retains its adapter via
                // the owning callback or device for this entire scope.
                if (*self.0).charge.active {
                    let _guard = (*self.1).state_lock.lock_raise_to_dpc();
                    (*self.0).charge.finalize(
                        (*self.0).input.size as u32,
                        &mut (*self.1).allocations.bytes,
                    );
                }
                free(self.0);
            }
        }
    }
}

unsafe fn lookup(ctx: *mut WddmAdapterContext, value: Pvoid) -> Option<Pin> {
    unsafe {
        let _guard = (*ctx).state_lock.lock_raise_to_dpc();
        let mut a = (*ctx).allocations.buckets[bucket(value)];
        while !a.is_null() {
            if a.cast() == value {
                return (*a).refs.retain().then(|| Pin(a, ctx));
            }
            a = (*a).next;
        }
        None
    }
}

/// Operation 9, ordinary local allocations. The backing and per-allocation
/// mutex stay live through the manager transaction. Null has its own
/// sixteen-byte remap layout and no accounting owner.
#[inline(never)]
pub(super) unsafe fn fill(
    ctx: *mut WddmAdapterContext,
    q: &mut DxgkArgBuildPagingBuffer,
    fv: &DxgkBuildPagingFillVirtual,
) -> Result<(), NtStatusRaw> {
    let request = paging::fill::Request {
        offset: fv.allocation_offset_in_bytes,
        bytes: fv.fill_size_in_bytes,
        dst: fv.destination_virtual_address,
        pattern: fv.fill_pattern,
        progress: q.multipass_offset,
    };
    // SAFETY: VidMm retains the adapter and the request. Only a validated
    // registration can yield an object, even on a late paging call.
    unsafe {
        let enabled = (*ctx).access.active_phase();
        if fv.h_allocation.is_null() {
            let plan = request.ordinary(None, enabled);
            build_page_dma(&mut *ctx, q, plan.command, None)?;
            q.multipass_offset = plan.progress;
            return Ok(());
        }
        let pin = lookup(ctx, fv.h_allocation).ok_or(NtStatus::INVALID_PARAMETER.raw())?;
        let a = pin.0;
        let _guard = (*a).mutex.acquire().ok_or(NtStatus::UNSUCCESSFUL.raw())?;
        if (*a).retired {
            return Err(NtStatus::INVALID_PARAMETER.raw());
        }
        let surface = (*a)
            .metadata
            .fill_surface(&(*a).input)
            .map_err(|e| e.raw())?;
        let plan = request.ordinary(Some(surface), enabled);
        let charge =
            plan.account
                .then_some((&mut (*a).charge, accounting::Mode::Fill, surface.size));
        build_page_dma(&mut *ctx, q, plan.command, charge)?;
        q.multipass_offset = plan.progress;
        Ok(())
    }
}

/// Operation 2, 14194adb5 -> 1419945f0. Only a registered allocation
/// can supply a live handle. This adapter has one physical member,
/// no capture object and no secondary notification provider.
pub(super) unsafe fn discard(
    ctx: *mut WddmAdapterContext,
    q: &DxgkArgBuildPagingBuffer,
) -> Result<(), NtStatus> {
    unsafe {
        let value = q.payload[0] as Pvoid;
        if value.is_null() || !(*ctx).access.active_phase() {
            return Ok(());
        }
        let Some(pin) = lookup(ctx, value) else {
            return Ok(());
        };
        let system = q
            .h_system_context
            .cast::<WddmContextWrapper>()
            .as_ref()
            .ok_or(NtStatus::INVALID_PARAMETER)?;
        if system.adapter != ctx || system.physical_adapter != 0 {
            return Err(NtStatus::INVALID_PARAMETER);
        }
        let a = pin.0;
        let _guard = (*a).mutex.acquire().ok_or(NtStatus::UNSUCCESSFUL)?;
        if (*a).retired {
            return Ok(());
        }
        charge(ctx, a, accounting::Mode::Discard);
        (*a).residency
            .discard(0, |resident, pair| resident.address = pair);
        Ok(())
    }
}

/// Residency accounting of operation 8, 1419ac30f..1419ac3c3. Only the call
/// that starts at the beginning of the allocation counts, before any copy is
/// built. A repeated call finds the charge already in the right state.
pub(super) unsafe fn account_transfer(
    ctx: *mut WddmAdapterContext,
    q: &DxgkArgBuildPagingBuffer,
    tv: &DxgkBuildPagingTransferVirtual,
) {
    if q.multipass_offset != 0 || tv.allocation_offset_in_bytes != 0 || tv.h_allocation.is_null() {
        return;
    }
    // WDK DXGK_MEMORY_TRANSFER_DIRECTION. A local copy changes nothing.
    let mode = match tv.transfer_direction {
        0 => accounting::Mode::Outgoing,
        1 => accounting::Mode::Incoming,
        _ => return,
    };
    // SAFETY: VidMm retains the adapter during the callback. The pin keeps
    // the registered allocation alive and its mutex serializes the charge.
    unsafe {
        let Some(pin) = lookup(ctx, tv.h_allocation) else {
            return;
        };
        let a = pin.0;
        let Some(_guard) = (*a).mutex.acquire() else {
            return;
        };
        if !(*a).retired {
            charge(ctx, a, mode);
        }
    }
}

/// The caller holds the mutex of `a`.
unsafe fn charge(ctx: *mut WddmAdapterContext, a: *mut Backing, mode: accounting::Mode) {
    // SAFETY: state_lock serializes the adapter counters.
    unsafe {
        let _state = (*ctx).state_lock.lock_raise_to_dpc();
        (*a).charge.update(
            mode,
            (*a).input.size as u32,
            &mut (*ctx).allocations.bytes,
            None,
        );
    }
}

/// Operation 15 on the current single-member profile. VidMm owns the
/// context and paging arguments for this PASSIVE_LEVEL callback. Resolve
/// the allocation through the registry before touching its contents.
pub(super) unsafe fn notify(
    ctx: *mut WddmAdapterContext,
    q: &mut DxgkArgBuildPagingBuffer,
) -> Result<(), NtStatus> {
    unsafe {
        let system = q
            .h_system_context
            .cast::<WddmContextWrapper>()
            .as_ref()
            .ok_or(NtStatus::INVALID_PARAMETER)?;
        if system.adapter != ctx || system.physical_adapter != 0 {
            return Err(NtStatus::INVALID_PARAMETER);
        }
        let pin = lookup(ctx, q.payload[0] as Pvoid).ok_or(NtStatus::INVALID_PARAMETER)?;
        let a = pin.0;
        let _guard = (*a).mutex.acquire().ok_or(NtStatus::UNSUCCESSFUL)?;
        if (*a).retired {
            return Err(NtStatus::INVALID_PARAMETER);
        }
        // No pending B+208 object is installed on this profile. The
        // association walk is a separate service, never silently skip it.
        if (*a).count != 0 {
            return Err(NtStatus::NOT_SUPPORTED);
        }
        let request = residency::Request {
            segment: q.payload[1] as u32,
            offset: q.payload[2],
            resident: q.payload[3] & 1 != 0,
        };
        let input = (*a).metadata.residency_input(&(*a).input);
        (*a).residency
            .ordinary(request, &mut q.multipass_offset, input, (*a).input.flags)
    }
}

#[cfg(test)]
pub(super) unsafe fn registration(
    ctx: *mut WddmAdapterContext,
    value: Pvoid,
) -> Option<residency::Resident> {
    unsafe {
        let pin = lookup(ctx, value)?;
        let _guard = (*pin.0).mutex.acquire()?;
        Some((*pin.0).residency)
    }
}

// Destroy first processes the unclosed associations. The final
// construction release follows unregistration. Neither frees an H.
pub(super) unsafe fn retire(ctx: *mut WddmAdapterContext, value: Pvoid) {
    unsafe {
        let Some(pin) = lookup(ctx, value) else {
            return;
        };
        let a = pin.0;
        {
            let Some(_guard) = (*a).mutex.acquire() else {
                return;
            };
            if (*a).retired {
                return;
            }
            (*a).retired = true;
            let mut h = (*a).first;
            while !h.is_null() {
                (*h).flags |= CLEANED;
                h = (*h).allocation.next;
            }
            let _lock = (*ctx).state_lock.lock_raise_to_dpc();
            let store = &mut (*ctx).allocations;
            let mut pos = &mut store.buckets[bucket(value)];
            while *pos != a {
                pos = &mut (**pos).next;
            }
            *pos = (*a).next;
            store.count -= 1;
        }
        // This thread still holds the temporary lookup pin.
        let registration = (*a).refs.release();
        let construction = (*a).refs.release();
        debug_assert!(!registration && !construction);
    }
}

pub(super) unsafe fn describe(ctx: *mut WddmAdapterContext, arg: &mut DxgkArgDescribeAllocation) {
    let Some(pin) = (unsafe { lookup(ctx, arg.h_allocation) }) else {
        return;
    };
    // Only immutable surface state is read. The argument end at +24
    // (private attributes, flags, rotation) is caller-owned.
    let d = unsafe {
        let a = pin.0;
        let alternate = ((*a).input.flags & ((1 << 26) | (1 << 52)) != 0).then_some((*a).rows);
        (*a).metadata
            .surface
            .describe(alternate, (*ctx).model.provider())
    };
    arg.width = d.width;
    arg.height = d.height;
    arg.format = d.format;
    arg.multisample_method = d.multisample;
    arg.refresh_rate = d.refresh;
}

// The registry alone uses the adapter lock. Per-device membership
// follows D.V58 then D+50, inside A+260 when publishing a new H.
// No pageable input, pool operation, callback or wait under the spinlock.
pub(super) unsafe fn add_device(d: *mut WddmDeviceWrapper) {
    unsafe {
        (*d).opens.queue.init();
        (*d).opens.mutex.init();
        let ctx = (*d).adapter;
        let _guard = (*ctx).state_lock.lock_raise_to_dpc();
        (*d).opens.next = (*ctx).allocations.devices;
        (*ctx).allocations.devices = d;
    }
}

unsafe fn link(
    d: *mut WddmDeviceWrapper,
    pin: Pin,
    h: *mut Opening,
    mode: u32,
) -> Result<(), NtStatus> {
    unsafe {
        let a = pin.0;
        let Some(_guard) = (*a).mutex.acquire() else {
            return Err(NtStatus::NO_MEMORY);
        };
        if (*a).retired {
            return Err(NtStatus::INVALID_PARAMETER);
        }
        let Some(_device) = (*d).opens.mutex.acquire() else {
            return Err(NtStatus::NO_MEMORY);
        };
        (*h).allocation.prev = (*a).last;
        if (*a).last.is_null() {
            (*a).first = h;
        } else {
            (*(*a).last).allocation.next = h;
        }
        (*a).last = h;
        (*a).count += 1;
        let mut handle = core::mem::MaybeUninit::uninit();
        let _lock = (*d).opens.queue.acquire(&mut handle);
        let dev = addr_of_mut!((*d).opens);
        (*h).device_links.prev = (*dev).last;
        if (*dev).last.is_null() {
            (*dev).first = h;
        } else {
            (*(*dev).last).device_links.next = h;
        }
        (*dev).last = h;
        (*dev).count += 1;
        // 1418d3bbe..bd1 sets the low two bits only once H is on
        // both lists. Keep the mutation serialized with retirement.
        (*h).flags |= mode;
        core::mem::forget(pin);
        Ok(())
    }
}

// Validate membership without dereferencing a stale or cross-device
// caller value. A claimed H continues to own its backing through unlink.
unsafe fn close_one(d: *mut WddmDeviceWrapper, value: Pvoid, sweep: bool) -> bool {
    unsafe {
        let h = {
            // Readers traverse under the passive device mutex. Keep
            // the potentially long membership check out of the DPC lock.
            let Some(_guard) = (*d).opens.mutex.acquire() else {
                return false;
            };
            let mut h = (*d).opens.first;
            while !h.is_null() && h.cast() != value {
                h = (*h).device_links.next;
            }
            if h.is_null() || (*h).claimed {
                return false;
            }
            (*h).claimed = true;
            h
        };
        let a = (*h).backing;
        {
            let Some(_guard) = (*a).mutex.acquire() else {
                if let Some(_lock) = (*d).opens.mutex.acquire() {
                    (*h).claimed = false;
                }
                return false;
            };
            // D.V178 records ordinary finalization once. D.V180's
            // ordinary sweep goes directly to unlink and destruction.
            if !sweep && (*h).flags & CLEANED == 0 {
                (*h).flags |= CLEANED;
            }
            let x = &(*h).allocation;
            if x.prev.is_null() {
                (*a).first = x.next
            } else {
                (*x.prev).allocation.next = x.next
            }
            if x.next.is_null() {
                (*a).last = x.prev
            } else {
                (*x.next).allocation.prev = x.prev
            }
            (*a).count -= 1;
        }
        {
            let Some(_guard) = (*d).opens.mutex.acquire() else {
                return false;
            };
            let mut handle = core::mem::MaybeUninit::uninit();
            let _queue = (*d).opens.queue.acquire(&mut handle);
            let dev = addr_of_mut!((*d).opens);
            let x = &(*h).device_links;
            if x.prev.is_null() {
                (*dev).first = x.next
            } else {
                (*x.prev).device_links.next = x.next
            }
            if x.next.is_null() {
                (*dev).last = x.prev
            } else {
                (*x.next).device_links.prev = x.prev
            }
            (*dev).count -= 1;
        }
        (*h).mappings = [null_mut(); 2];
        drop(Pin(a, (*d).adapter));
        free(h);
        true
    }
}

pub(super) unsafe fn close(d: *mut WddmDeviceWrapper, arg: *const Close) {
    unsafe {
        if d.is_null() || arg.is_null() || (*d).adapter.is_null() || (*arg).list.is_null() {
            return;
        }
        for i in 0..(*arg).count as usize {
            let value = *(*arg).list.add(i);
            if !value.is_null() {
                close_one(d, value, false);
            }
        }
    }
}

// VidMm has quiesced callbacks on this device. 141928a47 processes
// ordinary heads in insertion order, including already precleaned H.
pub(super) unsafe fn remove_device(d: *mut WddmDeviceWrapper) -> bool {
    unsafe {
        let ctx = (*d).adapter;
        while !(*d).opens.first.is_null() {
            if !close_one(d, (*d).opens.first.cast(), true) {
                return false;
            }
        }
        let _lock = (*ctx).state_lock.lock_raise_to_dpc();
        let mut pos = &mut (*ctx).allocations.devices;
        while !(*pos).is_null() {
            if *pos == d {
                *pos = (*d).opens.next;
                break;
            }
            pos = &mut (**pos).opens.next;
        }
        true
    }
}

// Adapter removal is serialized with all VidMm callbacks. Retain
// normal destroy semantics even if VidMm left residual records.
pub(super) unsafe fn drain(ctx: *mut WddmAdapterContext) {
    unsafe {
        while !(*ctx).allocations.devices.is_null() {
            let d = (*ctx).allocations.devices;
            dxgk_ddi_destroy_device(d.cast());
            if (*ctx).allocations.devices == d {
                return;
            }
        }
        for i in 0..BUCKETS {
            while !(*ctx).allocations.buckets[i].is_null() {
                let a = (*ctx).allocations.buckets[i];
                retire(ctx, a.cast());
                if (*ctx).allocations.buckets[i] == a {
                    return;
                }
            }
        }
    }
}

#[repr(C)]
struct Acquired {
    record: Release,
    prev: *mut Acquired,
    next: *mut Acquired,
}
const _: () = assert!(size_of::<Acquired>() == 0x20);

struct Batch {
    callbacks: Callbacks,
    first: *mut Acquired,
    last: *mut Acquired,
    published: *mut Pvoid,
}

impl Batch {
    unsafe fn new(callbacks: Callbacks, n: usize) -> Result<Self, NtStatus> {
        // The x64 count is a u32. Keep the allocation attempt for zero
        // entries without issuing a forbidden zero-length pool request.
        let bytes = (n * size_of::<Pvoid>()).max(1);
        let published = unsafe { ExAllocatePool2(POOL_FLAG_NON_PAGED, bytes, NVWIN_POOL_TAG) };
        if published.is_null() {
            return Err(NtStatus::NO_MEMORY);
        }
        Ok(Self {
            callbacks,
            first: null_mut(),
            last: null_mut(),
            published: published.cast(),
        })
    }

    // 1418c3310. The driver pointer returned by dxgkrnl and the output
    // release cookie can be entirely different. Only queue a successful
    // acquisition and do so even when later validation rejects the item.
    unsafe fn resolve(&mut self, id: u32) -> Result<Pvoid, NtStatus> {
        unsafe {
            let node = allocate::<Acquired>();
            if node.is_null() {
                return Err(NtStatus::INVALID_PARAMETER);
            }
            (*node).record.kind = 1;
            let req = Request {
                id,
                kind: 1,
                flags: 0,
            };
            let ptr = match (self.callbacks.acquire, self.callbacks.release) {
                (Some(acquire), Some(_)) => acquire(&req, addr_of_mut!((*node).record.cookie)),
                _ => null_mut(),
            };
            if ptr.is_null() {
                free(node);
                return Err(NtStatus::INVALID_PARAMETER);
            }
            (*node).prev = self.last;
            if self.last.is_null() {
                self.first = node;
            } else {
                (*self.last).next = node;
            }
            self.last = node;
            Ok(ptr)
        }
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        // 1418d4372, 1418c2050. No storage borrowed from the adapter
        // or a backing and no locks held across release callbacks.
        unsafe {
            free(self.published);
            let mut node = self.first;
            while !node.is_null() {
                let next = (*node).next;
                if let Some(release) = self.callbacks.release {
                    release(addr_of_mut!((*node).record).read());
                }
                free(node);
                node = next;
            }
        }
    }
}

#[inline(never)]
unsafe fn open_one(
    d: *mut WddmDeviceWrapper,
    batch: &mut Batch,
    item: *mut DxgkOpenAllocationInfo,
    slot: usize,
    mode: u32,
    rebuild: bool,
) -> Result<(), NtStatus> {
    unsafe {
        let id = (*item).h_allocation;
        let value = batch.resolve(id)?;
        let pin = lookup((*d).adapter, value).ok_or(NtStatus::INVALID_PARAMETER)?;
        let a = pin.0;
        model::validate_mode((*a).input.flags, mode)?;
        let data = (*item).p_private_driver_data;
        if data.is_null() || (*item).private_driver_data_size as usize != size_of::<Private>() {
            return Err(NtStatus::INVALID_PARAMETER);
        }
        model::validate_private(&*data.cast::<Private>(), (*d).opens.reject_shared)?;
        if rebuild {
            // Take a coherent snapshot while pinned. Drop the mutex before
            // allocating H or entering link, which acquires it again.
            let cached = {
                let _guard = (*a).mutex.acquire().ok_or(NtStatus::UNSUCCESSFUL)?;
                (*a).residency.cached
            };
            (*a).metadata
                .reopen(&(*a).input, cached, &mut *data.cast::<Private>());
        }
        let h = allocate::<Opening>();
        if h.is_null() {
            return Err(NtStatus::NO_MEMORY);
        }
        (*h).id = id;
        (*h).backing = a;
        (*h).device = d;
        (*h).flags = 0x3ffc;
        *batch.published.add(slot) = h.cast();
        (*item).h_device_specific_allocation = h.cast();
        if let Err(e) = link(d, pin, h, mode) {
            *batch.published.add(slot) = null_mut();
            (*item).h_device_specific_allocation = null_mut();
            free(h);
            return Err(e);
        }
        Ok(())
    }
}

pub(super) unsafe fn open(
    d: *mut WddmDeviceWrapper,
    arg: *const DxgkArgOpenAllocation,
) -> Result<(), NtStatus> {
    unsafe {
        let ctx = (*d).adapter;
        let list = (*arg).p_open_allocation;
        if list.is_null() || ctx.is_null() {
            return Err(NtStatus::INVALID_PARAMETER);
        }
        let n = (*arg).num_allocations as usize;
        if !(*ctx).access.running() {
            // 141882c57. A zero-length WDK list grants no write access.
            if n != 0 {
                (*list).h_device_specific_allocation = null_mut();
            }
            return Err(NtStatus::NO_MEMORY);
        }
        let mode = (*arg).subresource_index;
        let rebuild = (*arg).flags & 1 != 0;
        let mut batch = Batch::new((*ctx).handles, n)?;
        for i in 0..n {
            if let Err(status) = open_one(d, &mut batch, list.add(i), i, mode, rebuild) {
                // 1418d4229. Only outputs published by this batch
                // are ours to undo. Keep the first error.
                for j in 0..i {
                    close_one(d, *batch.published.add(j), false);
                    (*list.add(j)).h_device_specific_allocation = null_mut();
                }
                return Err(status);
            }
        }
        Ok(())
    }
}
