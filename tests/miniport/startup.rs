//! 621.01 14197D210, 1418B47F0 and 141934510. Stop and retry on the
//! same physical-device context, before any privileged instruction.
use super::*;
use crate::host::{fail_allocation, pool_balance};
use core::ptr::null;

fn params() -> (DxgkStartInfo, DxgkInterface) {
    let si = DxgkStartInfo {
        required_dma_queue_entry: 0,
        adapter_guid: [0; 16],
        adapter_luid_low: 7,
        adapter_luid_high: -1,
    };
    let mut os = DxgkInterface::empty();
    os.size = size_of::<DxgkInterface>() as u32;
    (si, os)
}

fn begin(ctx: &mut WddmAdapterContext) -> Result<bool, i32> {
    let (si, os) = params();
    let mut sources = 0;
    let mut children = 0;
    unsafe { admit_start(from_mut(ctx).cast(), &si, &os, &mut sources, &mut children) }
}

#[test]
fn start_requires_all_pointers_before_duplicate_check() {
    with_adapter(|ctx| {
        let (si, os) = params();
        let mut sources = 91;
        let mut children = 29;
        ctx.access.bind();
        ctx.adapter_luid = 300;
        let balance = pool_balance();
        for missing in 0..5 {
            let result = unsafe {
                admit_start(
                    if missing == 0 {
                        null_mut()
                    } else {
                        from_mut(ctx).cast()
                    },
                    if missing == 1 { null() } else { &si },
                    if missing == 2 { null() } else { &os },
                    if missing == 3 {
                        null_mut()
                    } else {
                        &mut sources
                    },
                    if missing == 4 {
                        null_mut()
                    } else {
                        &mut children
                    },
                )
            };
            assert_eq!(
                result,
                Err(NtStatus::INVALID_PARAMETER.raw()),
                "argument {missing}"
            );
        }
        assert_eq!((sources, children, ctx.adapter_luid), (91, 29, 300));
        assert_eq!(pool_balance(), balance);
        assert!(ctx.access.bound());
    });
}

#[test]
fn duplicate_start_leaves_interface_outputs_and_scheduler_intact() {
    with_adapter(|ctx| {
        let (si, os) = params();
        let mut sources = 91;
        let mut children = 29;
        ctx.access.bind();
        ctx.gp_sequences[0] = 100;
        ctx.adapter_luid = 300;
        let previous = ctx.dxgk_interface.size;
        let balance = pool_balance();
        assert_eq!(
            unsafe { admit_start(from_mut(ctx).cast(), &si, &os, &mut sources, &mut children) },
            Ok(false)
        );
        assert_eq!((sources, children, ctx.adapter_luid), (91, 29, 300));
        assert_eq!(ctx.gp_sequences[0], 100);
        assert_eq!(ctx.dxgk_interface.size, previous);
        assert!(ctx.access.bound());
        assert_eq!(pool_balance(), balance);
    });
}

#[test]
fn failed_construction_blocks_publication_and_can_retry() {
    for fail in [1, 2] {
        with_adapter(move |ctx| {
            let initial = pool_balance();
            fail_allocation(fail);
            assert_eq!(begin(ctx), Err(NtStatus::NO_MEMORY.raw()));
            assert!(ctx.hw_exec.is_null() && !ctx.access.bound());
            assert_eq!(pool_balance(), initial);
            assert_eq!(begin(ctx), Ok(true));
            assert_eq!(pool_balance(), initial + 2);
            assert_eq!(unsafe { dxgk_ddi_stop_device(from_mut(ctx).cast()) }, 0);
            unsafe { GspRuntimeSession::destroy(ctx.gsp_session) };
            assert_eq!(pool_balance(), initial);
        });
    }
}

#[test]
fn same_pdo_restart_restores_execution_and_preserves_session() {
    with_adapter(|ctx| {
        let initial = pool_balance();
        // Simulate the old AddDevice ownership, then the first StopDevice.
        ctx.gsp_session = unsafe { GspRuntimeSession::alloc_uninit() };
        ctx.hw_exec = unsafe { HwExecManager::alloc_uninit() };
        let session = ctx.gsp_session;
        assert_eq!(pool_balance(), initial + 2);
        for _ in 0..2 {
            ctx.access.bind();
            assert_eq!(unsafe { dxgk_ddi_stop_device(from_mut(ctx).cast()) }, 0);
            assert!(ctx.hw_exec.is_null() && !ctx.access.bound());
            assert_eq!(pool_balance(), initial + 1);
            ctx.gp_sequences[0] = 777;
            assert_eq!(begin(ctx), Ok(true));
            assert_eq!(ctx.gsp_session, session);
            assert!(!ctx.hw_exec.is_null());
            assert!(!ctx.access.bound());
            assert_eq!(ctx.adapter_luid, 0xffff_ffff_0000_0007);
            assert_eq!(ctx.gp_sequences[0], 0);
            assert_eq!(pool_balance(), initial + 2);
        }
        assert_eq!(unsafe { dxgk_ddi_stop_device(from_mut(ctx).cast()) }, 0);
        unsafe { GspRuntimeSession::destroy(ctx.gsp_session) };
        assert_eq!(pool_balance(), initial);
    });
}

#[test]
fn stop_with_no_register_mapping_cannot_revoke_firmware_dma() {
    with_adapter(|ctx| {
        let initial = pool_balance();
        let session = unsafe { GspRuntimeSession::alloc_uninit() };
        ctx.gsp_session = session;
        assert!(!session.is_null());
        unsafe {
            (*session).shm_dma = crate::dma::DmaAllocation::alloc_coherent(4096, u64::MAX);
            (*session).fsp_sent = true;
        }
        assert_eq!(pool_balance(), initial + 2);
        for _ in 0..2 {
            assert_eq!(unsafe { dxgk_ddi_stop_device(from_mut(ctx).cast()) }, 0);
            assert!(unsafe { (*session).fsp_sent && (*session).shm_dma.is_some() });
            assert_eq!(pool_balance(), initial + 2);
            assert_eq!(begin(ctx), Err(NtStatus::INSUFFICIENT_RESOURCES.raw()));
            assert!(!ctx.access.bound() && ctx.hw_exec.is_null());
        }
        // No device in this fixture. Explicitly withdraw mock ownership.
        unsafe {
            (*session).fsp_sent = false;
            GspRuntimeSession::destroy(session);
        }
        assert_eq!(pool_balance(), initial);
    });
}

#[test]
fn worker_creation_error_reaches_startup() {
    with_adapter(|ctx| {
        let status = NtStatus::NO_MEMORY.raw();
        crate::host::worker::fail_create(status);
        assert_eq!(unsafe { start_hw_completion_poller(ctx) }, status);
        assert!(!ctx.access.bound());
    });
}

#[test]
fn real_worker_entry_starts_stops_and_rearms_on_same_adapter() {
    use crate::host::worker::calls;
    with_adapter(|ctx| {
        let initial = pool_balance();
        for _ in 0..3 {
            assert_eq!(begin(ctx), Ok(true));
            let status = unsafe { start_hw_completion_poller(ctx) };
            let start = calls();
            // No adapter users are published before entry has signaled.
            let before = ctx.access.bound();
            let stop = unsafe { dxgk_ddi_stop_device(from_mut(ctx).cast()) };
            assert_eq!((status, before, stop), (0, false, 0));
            assert_eq!(start, ["create", "wait", "ready"]);
            assert_eq!(calls(), ["join", "close"]);
            assert_eq!(pool_balance(), initial + 1);
            assert_eq!(unsafe { dxgk_ddi_stop_device(from_mut(ctx).cast()) }, 0);
            assert!(calls().is_empty());
        }
        unsafe { GspRuntimeSession::destroy(ctx.gsp_session) };
        assert_eq!(pool_balance(), initial);
    });
}

#[test]
fn worker_initialization_failure_is_joined_before_cleanup() {
    use crate::host::worker::calls;
    with_adapter(|ctx| {
        // No execution manager, so entry signals the second notification.
        let status = unsafe { start_hw_completion_poller(ctx) };
        let cleanup = unsafe { stop_runtime(from_mut(ctx)) };
        assert_eq!(status, NtStatus::INSUFFICIENT_RESOURCES.raw());
        assert_eq!(cleanup, 0);
        assert_eq!(calls(), ["create", "wait", "stop", "join", "close"]);
        assert!(!ctx.access.bound() && !ctx.poller.owned());
    });
}

#[test]
fn failed_handshake_before_entry_still_requires_join() {
    use crate::host::worker::{calls, fail_once};
    with_adapter(|ctx| {
        let initial = pool_balance();
        assert_eq!(begin(ctx), Ok(true));
        let failure = NtStatus::UNSUCCESSFUL.raw();
        fail_once(failure, 0, 0);
        let status = unsafe { start_hw_completion_poller(ctx) };
        let cleanup = unsafe { stop_runtime(from_mut(ctx)) };
        assert_eq!((status, cleanup), (failure, 0));
        assert_eq!(
            calls(),
            ["create", "wait", "wait", "ready", "join", "close"]
        );
        assert!(!ctx.poller.owned() && !ctx.access.bound());
        unsafe { GspRuntimeSession::destroy(ctx.gsp_session) };
        assert_eq!(pool_balance(), initial);
    });
}

#[test]
fn failed_join_or_close_holds_all_owners_until_retry() {
    use crate::host::worker::{calls, fail_once};
    for fail_join in [true, false] {
        with_adapter(move |ctx| {
            let initial = pool_balance();
            assert_eq!(begin(ctx), Ok(true));
            let failure = NtStatus::INVALID_PARAMETER.raw();
            if fail_join {
                fail_once(0, failure, 0);
            } else {
                fail_once(0, 0, failure);
            }
            let manager = ctx.hw_exec;
            let session = ctx.gsp_session;
            let status = unsafe { start_hw_completion_poller(ctx) };
            let first = unsafe { dxgk_ddi_stop_device(from_mut(ctx).cast()) };
            let first_calls = calls();
            let retained = ctx.poller.owned()
                && ctx.hw_exec == manager
                && ctx.gsp_session == session
                && pool_balance() == initial + 2;
            let rejected = begin(ctx);
            let second = unsafe { dxgk_ddi_stop_device(from_mut(ctx).cast()) };
            assert_eq!((status, first, second), (0, failure, 0));
            assert!(retained);
            assert_eq!(rejected, Err(NtStatus::INSUFFICIENT_RESOURCES.raw()));
            if fail_join {
                assert_eq!(first_calls, ["create", "wait", "ready", "join"]);
            } else {
                assert_eq!(first_calls, ["create", "wait", "ready", "join", "close"]);
            }
            assert_eq!(calls(), ["join", "close"]);
            assert!(!ctx.poller.owned() && !ctx.access.bound());
            assert!(ctx.hw_exec.is_null());
            unsafe { GspRuntimeSession::destroy(session) };
            assert_eq!(pool_balance(), initial);
        });
    }
}

#[test]
fn worker_failure_unwinds_registration_before_output_publication() {
    use crate::host::worker::{calls, fail_create};
    with_adapter(|ctx| {
        let initial = pool_balance();
        for marked in [0, 1] {
            assert_eq!(begin(ctx), Ok(true));
            let session = ctx.gsp_session;
            ctx.marked_objects.store(marked, Ordering::Release);
            ctx.rm_server.register_gpu(0x600, 0x9000_0000).unwrap();
            ctx.rm_server.attach_gpu();
            let mut sources = 13;
            let mut children = 29;
            let failure = NtStatus::NO_MEMORY.raw();
            fail_create(failure);
            let status = unsafe { finish_start(from_mut(ctx), 0, &mut sources, &mut children) };
            assert_eq!(calls(), ["create"]);
            assert_eq!(
                status,
                if marked == 0 {
                    failure
                } else {
                    NtStatus::UNSUCCESSFUL.raw()
                }
            );
            assert_eq!((sources, children), (13, 29));
            assert_eq!(ctx.gsp_session, session);
            assert!(ctx.hw_exec.is_null());
            assert!(!ctx.access.bound() && !ctx.poller.owned());
            assert_eq!(ctx.rm_server.gpu_id(), u32::MAX);
            assert_eq!(pool_balance(), initial + 1);
        }
        let retained = ctx.gsp_session;
        fail_allocation(1);
        assert_eq!(begin(ctx), Err(NtStatus::NO_MEMORY.raw()));
        assert_eq!(ctx.gsp_session, retained);
        assert_eq!(pool_balance(), initial + 1);
        unsafe { GspRuntimeSession::destroy(retained) };
        assert_eq!(pool_balance(), initial);
    });
}

#[test]
fn startup_transaction_distinguishes_setup_failure_from_worker_readiness() {
    use crate::host::worker::calls;
    with_adapter(|ctx| {
        let initial = pool_balance();
        let mut sources = 42;
        let mut children = 100;
        assert_eq!(begin(ctx), Ok(true));
        let failure = NtStatus::REVISION_MISMATCH.raw();
        assert_eq!(
            unsafe { finish_start(from_mut(ctx), failure, &mut sources, &mut children) },
            failure
        );
        assert!(calls().is_empty());
        assert_eq!((sources, children), (42, 100));
        assert_eq!(pool_balance(), initial + 1);
        assert_eq!(begin(ctx), Ok(true));
        let ptr = from_mut(ctx);
        let status = unsafe { finish_start(ptr, 0, &mut sources, &mut children) };
        let bound = unsafe { (*ptr).access.bound() };
        let stop = unsafe { dxgk_ddi_stop_device(ptr.cast()) };
        assert_eq!((status, bound, stop), (0, true, 0));
        assert_eq!((sources, children), (1, 1));
        assert_eq!(calls(), ["create", "wait", "ready", "join", "close"]);
        assert!(!ctx.access.bound() && !ctx.poller.owned());
        unsafe { GspRuntimeSession::destroy(ctx.gsp_session) };
        assert_eq!(pool_balance(), initial);
    });
}

#[test]
fn stop_preserves_the_adapter_when_a_directory_cannot_be_released() {
    with_adapter(|ctx| {
        let initial = pool_balance();
        let manager = unsafe { HwExecManager::alloc_uninit() };
        assert!(!manager.is_null());
        ctx.hw_exec = manager;
        unsafe {
            (*manager).vaspaces[0].in_use = true;
            (*manager).vaspaces[0].gsp_vaspace_handle = 345;
            (*manager).vaspaces[0].kmd_pd0_dma =
                crate::dma::DmaAllocation::alloc_coherent(4096, u64::MAX);
        }
        assert_eq!(pool_balance(), initial + 2);
        let result = unsafe { dxgk_ddi_stop_device(from_mut(ctx).cast()) };
        assert_eq!(pool_balance(), initial + 2, "Stop released a live VA");
        assert_eq!(ctx.hw_exec, manager);
        assert!(result < 0 && !ctx.access.bound());
        assert_eq!(begin(ctx), Err(NtStatus::INSUFFICIENT_RESOURCES.raw()));
        // Remove the mock RM reference. No GPU uses these host allocations.
        unsafe {
            (*manager).vaspaces[0].gsp_vaspace_handle = 0;
        }
        assert_eq!(unsafe { dxgk_ddi_stop_device(from_mut(ctx).cast()) }, 0);
        assert!(ctx.hw_exec.is_null());
        assert_eq!(pool_balance(), initial);
    });
}

#[test]
fn completion_scan_requires_the_same_guard_as_withdrawal() {
    with_adapter(|ctx| {
        let initial = pool_balance();
        let ptr = from_mut(ctx);
        let manager = unsafe { HwExecManager::alloc_uninit() };
        assert!(!manager.is_null());
        ctx.hw_exec = manager;
        let value = 7u64;
        let ch = unsafe { &(*manager).channels[0] };
        ch.sem_cpu_va
            .store((&raw const value) as u64, Ordering::Release);
        ch.submitted_fence.store(7, Ordering::Release);
        let guard = GspLockGuard::acquire(&ctx.gsp_lock);
        assert!(!unsafe { scan_channel_fences(ptr) });
        assert_eq!(ch.notified_fence.load(Ordering::Acquire), None);
        drop(guard);
        assert!(unsafe { scan_channel_fences(ptr) });
        assert_eq!(ch.notified_fence.load(Ordering::Acquire), Some(7));
        let guard = GspLockGuard::acquire(&ctx.gsp_lock);
        ch.sem_cpu_va.store(0, Ordering::Release);
        drop(guard);
        assert!(!unsafe { scan_channel_fences(ptr) });
        assert_eq!(unsafe { dxgk_ddi_stop_device(ptr.cast()) }, 0);
        assert_eq!(pool_balance(), initial);
    });
}

#[test]
fn physical_heap_preserves_sibling_and_rolls_back_each_nonpaged_failure() {
    use super::rm_pool::Buffer;
    use nv_win_core::rmapi::framebuffer::{Field, Heap};
    let before = pool_balance();
    let mut heap: Heap<Buffer, 2> = Heap::EMPTY;
    assert_eq!(heap.register(0, 65, false, Buffer::nonpaged), Some(0));
    let first = *heap.counters();
    assert_eq!(first, [2, 65, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    let existing = pool_balance();
    assert_eq!(existing, before + 8);
    for k in 1..=9 {
        fail_allocation(k);
        assert_eq!(heap.register(1 << 26, 2048, true, Buffer::nonpaged), None);
        assert_eq!(heap.layout(1), None);
        assert_eq!(*heap.counters(), first);
        assert_eq!(heap.ordinary_kib(Field::Available), Some(65 * 64));
        assert_eq!(pool_balance(), existing);
    }
    assert_eq!(
        heap.register(1 << 26, 2048, true, Buffer::nonpaged),
        Some(1)
    );
    assert_eq!(pool_balance(), existing + 9);
    assert_eq!(
        *heap.counters(),
        [66, 2113, 66, 64, 2048, 64, 32, 32, 1024, 1024, 32, 32]
    );
    assert_eq!(heap.ordinary_kib(Field::Length), Some(2048 * 64));
    assert_eq!(heap.ordinary_kib(Field::Base), Some(1 << 16));
    assert_eq!(heap.ordinary_kib(Field::Capacity), Some(2113 * 64));
    assert_eq!(heap.register(1 << 28, 10, true, Buffer::nonpaged), None);
    assert!(heap.release_last());
    assert_eq!(*heap.counters(), first);
    assert_eq!(pool_balance(), existing);
    assert!(heap.release_last());
    assert!(!heap.release_last());
    assert_eq!(heap.ordinary_kib(Field::Capacity), None);
    assert_eq!(*heap.counters(), [0; 12]);
    assert_eq!(pool_balance(), before);
}

#[test]
fn startup_uses_the_advertised_paging_ordinal_for_all_its_members() {
    use nv_win_core::{scheduler::TrackingConfig, wddm_state::PAGING_NODE};
    with_adapter(|ctx| {
        let cfg = TrackingConfig::resolve(32, 1, Some(3), Some(37));
        assert!(configure_tracking(ctx, cfg));
        for (i, records) in ctx.tracking.iter().enumerate() {
            let selected = (i / 8) as u32 == PAGING_NODE;
            assert_eq!(records.capacity(), if selected { 64 } else { 37 });
        }
        assert!(configure_tracking(
            ctx,
            TrackingConfig::resolve(32, 0, None, None)
        ));
        assert!(ctx.tracking.iter().all(|lane| lane.capacity() == 32));
        assert!(!configure_tracking(
            ctx,
            TrackingConfig::resolve(0, 0, None, None)
        ));
    });
}
