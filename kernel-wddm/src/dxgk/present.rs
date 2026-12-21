//! WDK 10.0.28000.0 x64 DXGKARG_PRESENT. The OS retains the argument
//! block, referenced arrays and device-specific openings throughout the DDI.
use super::*;
use nv_win_core::wddm_state::present::{
    finish, selection, valid_header, Operation, Selection, COPY_FLAGS, OVERLAY,
};

#[repr(C)]
struct Present {
    dma: Pvoid,
    dma_size: u32,
    dma_private: Pvoid,
    dma_private_size: u32,
    allocations: Pvoid,
    patches: Pvoid,
    patch_count: u32,
    progress: u32,
    color: u32,
    dst: [i32; 4],
    src: [i32; 4],
    rect_count: u32,
    rects: *const [i32; 4],
    interval: u32,
    flags: u32,
    segment: u32,
    physical: u64,
    reserved: u32,
    gpu_va: u64,
    sources: u32,
    destinations: u32,
    private_size: u32,
    private: *const u8,
}

#[repr(C)]
struct AllocationInfo {
    opening: Pvoid,
    gpu_va: u64,
    physical: u64,
    segment: u16,
    adapter: u16,
}

#[repr(C)]
struct Overlay {
    source: u32,
    count: u32,
    planes: *const Plane,
}

#[repr(C)]
struct Plane {
    layer: u32,
    enabled: i32,
    opening: Pvoid,
    segment: u32,
    physical: u64,
}

const _: () = {
    assert!(size_of::<Present>() == 0xa8);
    assert!(offset_of!(Present, allocations) == 0x20);
    assert!(offset_of!(Present, progress) == 0x34);
    assert!(offset_of!(Present, flags) == 0x6c);
    assert!(offset_of!(Present, private_size) == 0x98);
    assert!(offset_of!(Present, private) == 0xa0);
    assert!(size_of::<AllocationInfo>() == 0x20);
    assert!(size_of::<Plane>() == 0x20);
    assert!(offset_of!(Plane, enabled) == 4);
    assert!(offset_of!(Plane, opening) == 8);
    assert!(offset_of!(Overlay, planes) == 8);
};

// 14188357C..3651. No enabled planes is a valid empty presentation.
// An enabled plane with no allocation is a different outcome.
unsafe fn contextless(p: &Present) -> NtStatus {
    if p.flags & COPY_FLAGS != 0 || p.allocations.is_null() {
        return NtStatus::INVALID_HANDLE;
    }
    let opening = if p.flags & OVERLAY != 0 {
        // SAFETY: FlipWithMultiPlaneOverlay selects the overlay union arm.
        let overlay = unsafe { &*p.allocations.cast::<Overlay>() };
        if overlay.count != 0 && overlay.planes.is_null() {
            return NtStatus::INVALID_HANDLE;
        }
        let mut i = 0;
        loop {
            if i == overlay.count {
                return NtStatus::SUCCESS;
            }
            let plane = unsafe { overlay.planes.add(i as usize) };
            if unsafe { (*plane).enabled } != 0 {
                break unsafe { (*plane).opening };
            }
            i += 1;
        }
    } else {
        // Ordinary WDDM 2.x presents supply the reserved, source and
        // destination slots. Stop at the first populated slot.
        let slots = p.allocations.cast::<AllocationInfo>();
        let mut h = core::ptr::null_mut();
        for i in 0..3 {
            h = unsafe { (*slots.add(i)).opening };
            if !h.is_null() {
                break;
            }
        }
        h
    };
    // The same adapter profile advertises SupportContextlessPresent in
    // DriverCaps. No display-side provider is installed on this render path.
    if unsafe { allocation::present_adapter(opening) }.is_null() {
        return NtStatus::INVALID_HANDLE;
    }
    NtStatus::SUCCESS
}

unsafe fn software(p: &Present) -> NtStatus {
    if !p.allocations.is_null() {
        // SAFETY: the flags select the WDK allocation-list union arm.
        // Read only the slots that are present for this operation.
        match selection(p.flags) {
            Selection::FirstPlane => {
                let overlay = unsafe { &*p.allocations.cast::<Overlay>() };
                if overlay.count > 0
                    && (overlay.planes.is_null()
                        || !unsafe { allocation::permits_present((*overlay.planes).opening) })
                {
                    return NtStatus::INVALID_PARAMETER;
                }
            }
            Selection::Slots(indices) => {
                let slots = p.allocations.cast::<AllocationInfo>();
                for &i in indices {
                    if !unsafe { allocation::permits_present((*slots.add(i)).opening) } {
                        return NtStatus::INVALID_PARAMETER;
                    }
                }
            }
        }
    }
    // 14194CF52. PrivateDriverData is an input, distinct from the
    // per-DMA output area. Do not form a slice of an unchecked length.
    if p.private_size != 0 && !p.private.is_null() {
        if p.private_size < 16 {
            return NtStatus::INVALID_PARAMETER;
        }
        // SAFETY: Windows supplies PrivateDriverDataSize readable bytes.
        let header = unsafe { core::slice::from_raw_parts(p.private, 16) };
        if !valid_header(p.private_size, header) {
            return NtStatus::INVALID_PARAMETER;
        }
    }
    match Operation::select(p.flags) {
        Err(status) => status,
        Ok(Operation::Flip) => NtStatus::SUCCESS,
        // 14194DC2D..DC58. This miniport has no context copy engine
        // yet. Leave both cursors untouched and never report a copy.
        Ok(Operation::Blt | Operation::ColorFill) => NtStatus::INSUFFICIENT_RESOURCES,
    }
}

pub(super) unsafe fn ordinary(owner: Pvoid, args: Pvoid) -> NtStatus {
    let Some(p) = (unsafe { args.cast::<Present>().as_ref() }) else {
        return NtStatus::INVALID_HANDLE;
    };
    if owner.is_null() {
        return unsafe { contextless(p) };
    }
    // SAFETY: the context and its adapter remain live until DDI return.
    let c = unsafe { &*owner.cast::<WddmContextWrapper>() };
    if c.device == 0 || c.adapter.is_null() {
        return NtStatus::INVALID_HANDLE;
    }
    if !unsafe { (*c.adapter).access.running() } {
        return NtStatus::SUCCESS;
    }
    finish(unsafe { software(p) })
}

pub(super) unsafe fn queued(owner: Pvoid, args: Pvoid) -> NtStatus {
    let Some(q) = (unsafe { owner.cast::<WddmHwQueueWrapper>().as_ref() }) else {
        return NtStatus::INVALID_HANDLE;
    };
    if q.adapter.is_null() {
        return NtStatus::INVALID_HANDLE;
    }
    // Never retain a raw context address on the queue. Resolve the
    // original context handle while holding the registry lock.
    unsafe {
        let _guard = (*q.adapter).state_lock.lock_raise_to_dpc();
        if (*q.adapter).wddm_state.hw_queue_context(q.handle).is_none() {
            return NtStatus::INVALID_HANDLE;
        }
    }
    if args.is_null() {
        return NtStatus::INVALID_PARAMETER;
    }
    // 140E9F748 +E8 is the SW zero-return leaf 140006210. A bound SW
    // queue has the same result as the inactive path at 14188E12B.
    NtStatus::SUCCESS
}
