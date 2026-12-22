//! Exercise the same volatile accessors, queue and dispatcher as the KMD
//! with BAR and coherent allocations backed only by the host test heap.
use super::*;

struct Fixture {
    session: *mut GspRuntimeSession,
    bar: MappedBar0,
}
impl Fixture {
    fn new() -> Self {
        Self::with_bar(0x112000)
    }
    fn with_bar(size: u32) -> Self {
        let session = unsafe { GspRuntimeSession::alloc_uninit() };
        assert!(!session.is_null());
        let bar = unsafe {
            MappedBar0::map(PciResourceBar {
                bar_index: 0,
                flags: 0,
                physical_address: 0x1000,
                size: size.into(),
            })
        }
        .unwrap();
        let fixture = Self { session, bar };
        let s = unsafe { &mut *fixture.session };
        s.shm_dma = unsafe {
            DmaAllocation::alloc_coherent(s.queues.total_bytes() as usize, DEFAULT_DMA_MAX_PHYS)
        };
        assert!(s.shm_dma.is_some());
        fixture
    }
    fn page(&mut self, slot: u32) -> &mut [u8] {
        let s = unsafe { &mut *self.session };
        let off = s.queues.msgq_entry(slot) as usize;
        let mem = unsafe { s.shm_dma.as_mut().unwrap().as_bytes_mut() };
        &mut mem[off..off + MSG_PAGE_BYTES]
    }
    fn inject(&mut self, slot: u32, seq: u32) {
        let rpc = RpcHeader::request(func::GSP_RM_CONTROL, 1, seq, 0);
        pack_message_620(
            self.page(slot),
            NVDM_TYPE_RM_RPC,
            &rpc,
            &[0xcd],
            false,
            None,
        )
        .unwrap();
    }
    fn receive(&mut self) -> Result<Option<Msg620>, NvStatus> {
        unsafe { &mut *self.session }.recv_msg_620(&mut self.bar, 0)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        unsafe {
            self.bar.unmap();
            GspRuntimeSession::destroy(self.session);
        }
    }
}

#[test]
fn stale_then_fresh_releases_both_dma_slots_in_one_call() {
    let mut f = Fixture::new();
    f.inject(0, 1);
    f.inject(1, 2);
    f.page(0)[..4].copy_from_slice(&MCTP_MAGIC_SEEN.to_le_bytes());
    f.bar.write32(NV_PGSP_QUEUE_TAIL_0, 2);
    assert!(matches!(f.receive(),Ok(Some(Msg620::Rpc(h,1)))if h.sequence==2));
    assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), 2);
    assert_eq!(&f.page(1)[..4], &MCTP_MAGIC_SEEN.to_le_bytes());
}

#[test]
fn bad_rpc_body_does_not_steal_the_next_completion() {
    let mut f = Fixture::new();
    f.inject(0, 7);
    f.inject(1, 8);
    f.page(0)[MSG_ELEM_HDR_620_NO_ENC + 4] ^= 1;
    f.bar.write32(NV_PGSP_QUEUE_TAIL_0, 2);
    assert!(matches!(f.receive(), Err(NvStatus::INVALID_DATA)));
    assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), 1);
    assert_eq!(&f.page(0)[..4], &MCTP_MAGIC_SEEN.to_le_bytes());
    assert!(matches!(f.receive(),Ok(Some(Msg620::Rpc(h,1)))if h.sequence==8));
}

#[test]
fn malformed_transport_releases_one_unmarked_page() {
    let mut f = Fixture::new();
    f.inject(0, 0);
    f.page(0)[4..8].fill(0);
    f.bar.write32(NV_PGSP_QUEUE_TAIL_0, 1);
    assert!(matches!(f.receive(), Err(NvStatus(0x3a))));
    assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), 1);
    assert_eq!(
        &f.page(0)[..4],
        &nv_win_core::gpu::gsp_rpc::MCTP_MAGIC.to_le_bytes()
    );
}

#[test]
fn two_turns_publish_all_63_slots_and_do_not_overwrite_an_unread_page() {
    let mut f = Fixture::new();
    let s = unsafe { &mut *f.session };
    let cap = s.queues.command_count;
    assert_eq!(cap, 63);
    for seq in 0..cap {
        assert_eq!(
            s.push_rpc(Some(&mut f.bar), func::GSP_RM_CONTROL, &[seq as u8]),
            Ok(seq)
        );
    }
    assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), cap);
    f.bar.write32(NV_PGSP_CMDQ_TAIL_0, 0xffffeeee);
    assert_eq!(
        s.push_rpc(Some(&mut f.bar), func::GSP_RM_CONTROL, &[0xff]),
        Err(NvStatus(3))
    );
    assert_eq!(s.rpc_seq, cap + 1);
    assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), cap);
    let first = s.queues.cmdq_entry(0) as usize;
    let mem = unsafe { s.shm_dma.as_ref().unwrap().as_bytes() };
    assert_eq!(mem[first + MSG_ELEM_HDR_620_NO_ENC + RPC_HEADER_BYTES], 0);
    f.bar.write32(NV_PGSP_CMDQ_TAIL_0, cap);
    for seq in cap + 1..=2 * cap {
        assert_eq!(
            s.push_rpc(Some(&mut f.bar), func::GSP_RM_CONTROL, &[seq as u8]),
            Ok(seq)
        );
    }
    assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), 2 * cap);
}

// Synthetic plaintext GSP messages, with no PCI or firmware access.
// Exercise the same queue, caller buffer and result as the miniport.
const METHOD: u32 = 0x906f_0102;
fn control_exchange(
    cmd: u32,
    rm: u32,
    flags: u32,
    returned: u32,
    transport: u32,
) -> (Result<NvStatus, NvStatus>, [u8; 16], [u32; 10]) {
    const H: usize = 0x28;
    let mut f = Fixture::new();
    let mut body = [0u8; H + 16];
    for (i, v) in [11, 22, cmd, rm, returned, flags, 0x800, 0]
        .iter()
        .enumerate()
    {
        body[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
    }
    body[H..].fill(0xcc);
    let first = body.len();
    let mut r = RpcHeader::request(func::GSP_RM_CONTROL, first as u32, 0, 0);
    r.rpc_result = transport;
    pack_message_620(f.page(0), NVDM_TYPE_RM_RPC, &r, &body[..first], false, None).unwrap();
    f.bar.write32(NV_PGSP_QUEUE_TAIL_0, 1);
    let s = unsafe { &mut *f.session };
    s.ready = true;
    let mut arg = [0x5a; 16];
    let status = s.forward_rm_control_obj_live(&mut f.bar, 11, 22, cmd, &mut arg);
    let start = s.queues.cmdq_entry(0) as usize + MSG_ELEM_HDR_620_NO_ENC + RPC_HEADER_BYTES;
    let mem = unsafe { s.shm_dma.as_mut().unwrap().as_bytes_mut() };
    let header = core::array::from_fn(|i| {
        u32::from_le_bytes(mem[start + i * 4..start + i * 4 + 4].try_into().unwrap())
    });
    (status, arg, header)
}

#[test]
fn failed_inline_control_preserves_the_input_without_return_data() {
    let (result, data, _) = control_exchange(METHOD, 0x56, 2, 16, 0);
    assert_eq!((result, data), (Ok(NvStatus(0x56)), [0x5a; 16]));
}

#[test]
fn failed_segmented_control_checks_the_same_return_bit() {
    for flags in [0, 1, 2, 3] {
        long_control(false, 0, 0, 0x57, flags);
    }
}

#[test]
fn error_copyback_method_has_an_explicit_request_bit() {
    for (cmd, expected) in [(METHOD, 0), (0x0073_0108, 1), (0xa084_0105, 1)] {
        let (result, data, header) = control_exchange(cmd, 0x56, 1, 16, 0);
        assert_eq!((result, data), (Ok(NvStatus(0x56)), [0xcc; 16]));
        assert_eq!(header, [11, 22, cmd, 0, 16, expected, 0, 0, 0, 0]);
    }
}

#[test]
fn flat_copyback_uses_the_complete_request_extent() {
    let (result, data, _) = control_exchange(METHOD, 0, 0, 4, 0);
    assert_eq!((result, data), (Ok(NvStatus::OK), [0xcc; 16]));
}

#[test]
fn generic_control_uses_transport_status_before_method_copyback() {
    for (raw, want) in [
        (0x56, 0x56),
        (0xff10_0009, 0xff10_0009),
        (0xff00_0000, 0xffff),
        (u32::MAX, 0xffff),
    ] {
        let (result, data, _) = control_exchange(METHOD, 0, 1, 16, raw);
        assert_eq!((result, data), (Ok(NvStatus(want)), [0x5a; 16]));
    }
}

#[test]
fn failed_rpc_send_consumes_the_sequence_and_keeps_the_ring_cursor() {
    let mut f = Fixture::new();
    let s = unsafe { &mut *f.session };
    for n in 0..s.queues.command_count {
        assert_eq!(
            s.push_rpc(Some(&mut f.bar), func::GSP_RM_CONTROL, &[1]),
            Ok(n)
        );
    }
    let head = f.bar.read32(NV_PGSP_QUEUE_HEAD_0);
    s.rpc_seq = u32::MAX;
    assert_eq!(
        s.push_rpc(Some(&mut f.bar), func::GSP_RM_CONTROL, &[1]),
        Err(NvStatus(3))
    );
    assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), head);
    assert_eq!(s.rpc_seq, 0);
}

fn expect_fragments(len: usize) {
    let mut f = Fixture::new();
    let s = unsafe { &mut *f.session };
    s.rpc_seq = u32::MAX;
    for (i, b) in s.wire_buf[..len].iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    let result = s.push_wire_rpc(Some(&mut f.bar), func::GSP_RM_CONTROL, len);
    assert_eq!(result, Ok(u32::MAX));
    let mut page = 0;
    let mut pos = 0;
    let mut seq = u32::MAX;
    let mem = unsafe { s.shm_dma.as_ref().unwrap().as_bytes() };
    const BODY: usize = 0x10000 - 0x18 - 0x20;
    while pos < len {
        let take = (len - pos).min(BODY);
        let start = s.queues.cmdq_entry(page) as usize + 0x18;
        let h = RpcHeader::decode(&mem[start..start + 0x20]).unwrap();
        let (op, status) = if pos == 0 {
            (func::GSP_RM_CONTROL, u32::MAX)
        } else {
            (0x47, 0)
        };
        assert_eq!(
            (h.function, h.length, h.sequence),
            (op, take as u32 + 0x20, seq)
        );
        assert_eq!(
            (h.rpc_result, h.rpc_result_private, h.cpu_rm_gfid),
            (status, status, 0)
        );
        assert!(mem[start + 0x20..start + 0x20 + take] == s.wire_buf[pos..pos + take]);
        seq = seq.wrapping_add(1);
        page += ((take + 0x38) as u32).div_ceil(4096);
        pos += take;
    }
    assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), page);
    assert_eq!(s.rpc_seq, seq);
}

#[test]
fn command_capacity_includes_exact_transport_and_rpc_headers() {
    for len in [1, 61440, 61441, 65479, 65480, 65481, 130960, 130961, 131072] {
        expect_fragments(len);
    }
}

#[test]
fn continuation_headers_have_fresh_status_and_no_primary_gfid() {
    use nv_win_core::gpu::gsp_rpc::ContinuationSplitter;
    let mut chunks = ContinuationSplitter::new(0x4c, &[1; 45], u32::MAX, 33, 64).unwrap();
    let (a, _) = chunks.next_chunk().unwrap();
    let (b, _) = chunks.next_chunk().unwrap();
    assert_eq!(
        (a.cpu_rm_gfid, a.rpc_result, a.sequence),
        (33, u32::MAX, u32::MAX)
    );
    assert_eq!(
        (
            b.function,
            b.sequence,
            b.cpu_rm_gfid,
            b.rpc_result,
            b.rpc_result_private
        ),
        (0x47, 0, 0, 0, 0)
    );
    assert!(chunks.next_chunk().is_none());
}

// A full-size response spans sixteen data pages. The terminal
// continuation is the only source for the final transport result.
fn long_control(early: bool, first_result: u32, last_result: u32, method_result: u32, flags: u32) {
    let mut f = Fixture::new();
    const N: usize = 65_456;
    const PREFIX: usize = 65_480;
    let mut reply = std::vec![0xcc;0x28+N];
    for (i, value) in [11, 22, METHOD, method_result, N as u32, flags, 0, 0, 0, 0]
        .into_iter()
        .enumerate()
    {
        reply[4 * i..4 * i + 4].copy_from_slice(&value.to_le_bytes());
    }
    let seq = u32::MAX;
    let mut h = RpcHeader::request(0x4c, PREFIX as u32, seq, 0);
    h.rpc_result = first_result;
    let mut pages = std::vec![0u8;65536];
    let (_, count) = pack_message_620(
        &mut pages,
        NVDM_TYPE_RM_RPC,
        &h,
        &reply[..PREFIX],
        false,
        None,
    )
    .unwrap();
    assert_eq!(count, 16);
    for slot in 0..count {
        let o = slot as usize * 4096;
        f.page(slot).copy_from_slice(&pages[o..o + 4096]);
    }
    let mut slot = count;
    if early {
        let mut stale = RpcHeader::request(0x47, 16, 1, 0);
        stale.rpc_result = 0;
        pack_message_620(
            f.page(slot),
            NVDM_TYPE_RM_RPC,
            &stale,
            &[0x4d; 16],
            false,
            None,
        )
        .unwrap();
        slot += 1;
    }
    let mut part = RpcHeader::request(0x47, 16, 0, 0);
    part.rpc_result = last_result;
    pack_message_620(
        f.page(slot),
        NVDM_TYPE_RM_RPC,
        &part,
        &reply[PREFIX..],
        false,
        None,
    )
    .unwrap();
    f.bar.write32(NV_PGSP_QUEUE_TAIL_0, slot + 1);
    let s = unsafe { &mut *f.session };
    s.ready = true;
    s.rpc_seq = seq;
    let mut params = std::vec![0x84;N];
    let st = s.forward_rm_control_obj_live(&mut f.bar, 11, 22, METHOD, &mut params);
    let want = match last_result {
        0 => method_result,
        0xff00_0000..=u32::MAX => 0xffff,
        other => other,
    };
    assert_eq!(st, Ok(NvStatus(want)));
    let result_byte = if last_result == 0 && (method_result == 0 || flags & 1 != 0) {
        0xcc
    } else {
        0x84
    };
    assert!(params.iter().all(|x| *x == result_byte));
    assert_eq!(s.rpc_seq, 1);
    assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), slot + 1);
}

#[test]
fn expected_wrapped_continuation_cannot_be_replaced_by_a_future_sequence() {
    long_control(true, 0, 0, 0, 0);
}

#[test]
fn segmented_transport_returns_final_result_before_control_copyback() {
    for (first, last) in [(0, 0x51), (0, 0xff10_0009), (0xffff, 0), (0x56, 0x65)] {
        long_control(false, first, last, 0, 0);
    }
}

impl Fixture {
    fn inject_init(&mut self, slot: u32, sequence: u64, status: u32, data: &[u8]) {
        let hdr = GmcApiHeader::response(gmcapi_cmd::GSP_INIT, data.len() as u32, sequence, status);
        pack_gmcapi_620(self.page(slot), &hdr, data).unwrap();
    }

    fn wait_init(&mut self, count: u32, expected: u32) -> Result<(), NvStatus> {
        self.bar.write32(NV_PGSP_QUEUE_TAIL_0, count);
        let s = unsafe { &mut *self.session };
        s.phase = BootPhase::RegistrySent;
        s.wait_for_init(&mut self.bar, expected, 5000)
    }
}

#[test]
fn init_reply_must_match_both_command_and_the_entire_sequence() {
    let mut f = Fixture::new();
    f.inject_init(0, 0x1_0000_0002, 0, &0x0100_0000_0000_0ff0u64.to_le_bytes());
    f.inject_init(1, 1, 0x42, &[]);
    f.inject_init(2, 2, 0, &0x0abc_0010_0000_0ff0u64.to_le_bytes());
    assert_eq!(f.wait_init(3, 2), Ok(()));
    let s = unsafe { &*f.session };
    assert_eq!(s.static_info.internal_client, 0x0abc0010);
    assert!(s.ready);
    assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), 3);
}

#[test]
fn init_event_does_not_replace_the_command_reply() {
    let mut f = Fixture::new();
    let mut rpc = RpcHeader::request(event::GSP_INIT_DONE, 0, 5, 0);
    rpc.rpc_result = 0;
    pack_message_620(f.page(0), NVDM_TYPE_RM_RPC, &rpc, &[], false, None).unwrap();
    f.inject_init(1, 7, 0x42, &[]);
    assert_eq!(f.wait_init(2, 7), Err(NvStatus(0x42)));
    assert!(!unsafe { (*f.session).ready });
}

#[test]
fn init_reply_decoder_errors_do_not_publish_readiness() {
    for (record, status) in [
        (0x0000_0000_6000_0001u64, 0x24),
        (0x0000_0001_2000_0001, 0x5b),
        (0x0000_0001_0001_0ff0, 0x1f),
    ] {
        let mut f = Fixture::new();
        f.inject_init(0, 7, 0, &record.to_le_bytes());
        assert_eq!(f.wait_init(1, 7), Err(NvStatus(status)));
        assert!(!unsafe { (*f.session).ready });
    }
}

#[test]
fn init_correlates_despite_missing_diagnostic_response_bit() {
    let mut f = Fixture::new();
    let mut hdr = GmcApiHeader::request(gmcapi_cmd::GSP_INIT, 0, 7, 0x1d);
    hdr.command |= 0x8000_0000;
    pack_gmcapi_620(f.page(0), &hdr, &[]).unwrap();
    f.inject_init(1, 7, 0x42, &[]);
    assert_eq!(f.wait_init(2, 7), Err(NvStatus(0x1d)));
    assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), 1);
}

#[test]
fn init_enforces_request_capacity_before_command_status() {
    let mut f = Fixture::new();
    let hdr = GmcApiHeader::response(gmcapi_cmd::GSP_INIT, 0xc001, 7, 0x42);
    pack_gmcapi_620(f.page(0), &hdr, &[]).unwrap();
    assert_eq!(f.wait_init(1, 7), Err(NvStatus(0x9e)));
    assert!(!unsafe { (*f.session).ready });
}

#[test]
fn init_never_decodes_a_truncated_reply_as_success() {
    let mut f = Fixture::new();
    let hdr = GmcApiHeader::response(gmcapi_cmd::GSP_INIT, 8, 7, 0);
    pack_gmcapi_620(f.page(0), &hdr, &[]).unwrap();
    assert!(f.wait_init(1, 7).is_err());
    assert!(!unsafe { (*f.session).ready });
}

impl Fixture {
    fn inject_legacy_event(&mut self, slot: u32, function: u32, result: u32) {
        // A valid older protocol stream targeting a word in the fake BAR.
        let words = [4u32, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x200, 0x1234_5678];
        let payload = words
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<std::vec::Vec<_>>();
        let mut rpc = RpcHeader::request(function, payload.len() as u32, 37, 0);
        rpc.rpc_result = result;
        pack_message_620(
            self.page(slot),
            NVDM_TYPE_RM_RPC,
            &rpc,
            &payload,
            false,
            None,
        )
        .unwrap();
    }
}

#[test]
fn init_unmatched_legacy_event_failure_is_diagnostic() {
    let mut f = Fixture::new();
    f.inject_legacy_event(0, event::GSP_INIT_DONE, 0x1d);
    f.inject_init(1, 9, 0x42, &[]);
    assert_eq!(f.wait_init(2, 9), Err(NvStatus(0x42)));
    assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), 2);
}

#[test]
fn init_r620_does_not_run_the_older_cpu_sequencer() {
    let mut f = Fixture::new();
    f.inject_legacy_event(0, event::GSP_RUN_CPU_SEQUENCER, 0);
    f.inject_init(1, 9, 0x42, &[]);
    assert_eq!(f.wait_init(2, 9), Err(NvStatus(0x42)));
    assert_eq!(f.bar.read32(0x200), 0);
}

#[test]
fn init_r620_rpc_waits_also_leave_legacy_cpu_events_inert() {
    let mut f = Fixture::new();
    f.inject_legacy_event(0, event::GSP_RUN_CPU_SEQUENCER, 0);
    let mut rpc = RpcHeader::request(func::GSP_RM_CONTROL, 0, 0, 0);
    rpc.rpc_result = 0;
    pack_message_620(f.page(1), NVDM_TYPE_RM_RPC, &rpc, &[], false, None).unwrap();
    f.bar.write32(NV_PGSP_QUEUE_TAIL_0, 2);
    let s = unsafe { &mut *f.session };
    s.ready = true;
    assert_eq!(
        s.send_live_rpc(&mut f.bar, func::GSP_RM_CONTROL, &mut [], 5000),
        Ok(NvStatus::OK)
    );
    assert_eq!(f.bar.read32(0x200), 0);
}

#[test]
fn r620_init_error_keeps_ordered_external_effects_and_pinned_dma() {
    let mut f = Fixture::new();
    let stream = [
        0x300b_0000_0000_0210_u64,
        0x1807_0000_0000_0210,
        0x0000_0001_2000_1050,
        0x0000_0001_0000_0042,
        0x0000_0abc_0000_0ff0,
        0x0000_0000_6000_0001,
        0x2e0d_0000_0000_0210,
    ]
    .into_iter()
    .flat_map(u64::to_le_bytes)
    .collect::<std::vec::Vec<_>>();
    f.inject_init(0, 4, 0, &stream);
    let s = unsafe { &mut *f.session };
    s.ucodes_radix3_dma = unsafe { DmaAllocation::alloc_coherent(4096, DEFAULT_DMA_MAX_PHYS) };
    assert!(s.ucodes_radix3_dma.is_some());
    assert_eq!(f.wait_init(1, 4), Err(NvStatus(0x24)));
    let s = unsafe { &*f.session };
    assert!(!s.ready);
    assert!(s.ucodes_radix3_dma.is_some());
    assert_eq!(s.sizing_unit, 0x0000_0001_0000_0042);
    assert_eq!(s.interfaces.version(), 0x1807_0000);
    assert_eq!(s.interfaces.secondary(0xa0), Some(0x1807));
    assert_eq!(s.config.info().internal_client, 0xabc);
    assert_eq!(s.static_info.internal_client, 0);
}

#[test]
fn r620_init_success_replaces_stale_config_and_retires_dma() {
    let mut f = Fixture::new();
    f.inject_init(
        0,
        u32::MAX as u64,
        0,
        &0x0123_4567_0000_0ff2u64.to_le_bytes(),
    );
    let s = unsafe { &mut *f.session };
    s.config
        .decode(&0x0100_0000_0000_0ff0u64.to_le_bytes(), |_| {})
        .unwrap();
    s.static_info = s.config.info();
    s.ucodes_radix3_dma = unsafe { DmaAllocation::alloc_coherent(4096, DEFAULT_DMA_MAX_PHYS) };
    assert!(s.ucodes_radix3_dma.is_some());
    s.wait_for_init(&mut f.bar, u32::MAX, 0)
        .expect_err("queue is empty");
    assert!(!s.ready);
    assert!(s.ucodes_radix3_dma.is_some());
    assert_eq!(f.wait_init(1, u32::MAX), Ok(()));
    let s = unsafe { &*f.session };
    assert_eq!(s.internal_subdevice, 0x0123_4567);
    assert_eq!(s.static_info.internal_client, 0);
    assert!(s.ucodes_radix3_dma.is_none());
    assert!(s.ready);
    assert_eq!(s.phase, BootPhase::Ready);
}

#[test]
fn r620_init_completion_precedes_sampled_timeout() {
    let mut f = Fixture::new();
    f.inject_init(0, 5, 0x42, &[]);
    f.bar.write32(NV_PGSP_QUEUE_TAIL_0, 1);
    let s = unsafe { &mut *f.session };
    assert_eq!(s.wait_for_init(&mut f.bar, 5, 0), Err(NvStatus(0x42)));
}

#[test]
fn firmware_can_fill_all_127_rx_slots_then_wrap_without_touching_tx() {
    let mut f = Fixture::new();
    let layout = unsafe { &*f.session }.queues;
    assert_eq!((layout.command_count, layout.message_count), (63, 127));
    let last_tx = layout.cmdq_entry(62) as usize;
    (unsafe { (*f.session).shm_dma.as_mut().unwrap().as_bytes_mut() })
        [last_tx..last_tx + MSG_PAGE_BYTES]
        .fill(0x5d);
    for slot in 0..127 {
        f.inject(slot, slot + 1);
    }
    f.bar.write32(NV_PGSP_QUEUE_TAIL_0, 127);
    for seq in 1..=127 {
        assert!(matches!(f.receive(),Ok(Some(Msg620::Rpc(h,1))) if h.sequence==seq));
        assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), seq);
    }
    f.inject(0, 128);
    f.bar.write32(NV_PGSP_QUEUE_TAIL_0, 128);
    assert!(matches!(f.receive(),Ok(Some(Msg620::Rpc(h,1))) if h.sequence==128));
    assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), 128);
    let bytes = unsafe { (*f.session).shm_dma.as_mut().unwrap().as_bytes_mut() };
    assert!(bytes[last_tx..last_tx + MSG_PAGE_BYTES]
        .iter()
        .all(|&x| x == 0x5d));
}

#[test]
fn uuid_requires_a_complete_ready_reply_and_nonzero_bytes() {
    for (marker, malformed) in [(0u8, false), (0x6a, true), (0xc7, false)] {
        let mut f = Fixture::new();
        let mut bytes = [marker; 32];
        bytes[..8].copy_from_slice(&0x0000_0010_3000_2002u64.to_le_bytes());
        bytes[24..].copy_from_slice(&0x0000_0000_6000_0001u64.to_le_bytes());
        f.inject_init(0, 7, 0, &bytes[..if malformed { 32 } else { 24 }]);
        assert_eq!(
            f.wait_init(1, 7),
            if malformed {
                Err(NvStatus(0x24))
            } else {
                Ok(())
            }
        );
        let s = unsafe { &mut *f.session };
        assert_eq!(s.config.uuid(), (marker != 0).then_some([marker; 16]));
        assert_eq!(
            s.ordinary_uuid(),
            (!malformed && marker != 0).then_some([marker; 16])
        );
        s.ready = false;
        assert_eq!(s.ordinary_uuid(), None);
    }
}

// Synthetic replies exercise the real command queue and channel constructor.
// No successful schedule or completion is injected. At each allocation boundary
// the final request is rejected and only its accepted ancestors may be freed.
// Host-only allocation provider. The resource is admitted here, then
// resolved through the same local route and cursor as the miniport.
#[derive(Default)]
struct ServiceChildren {
    padding: Option<(DmaAllocation, crate::hw_exec::primary::Padding)>,
    parent: u32,
    calls: std::vec::Vec<u32>,
    fail: usize,
    child: Option<nv_win_core::rmapi::channel::Object>,
    copy: Option<nv_win_core::rmapi::channel::Object>,
}
impl crate::hw_exec::primary::Children for ServiceChildren {
    fn create(&mut self, client: u32, parent: u32, class: u32) -> Result<u32, NvStatus> {
        assert_eq!((client, parent, class), (123, self.parent, 0x5080));
        self.calls.push(class);
        if self.fail == 1 {
            return Err(NvStatus(0x56));
        }
        Ok(parent + 2)
    }
    fn query(&mut self, client: u32, parent: u32, cmd: u32, p: &mut [u8; 16]) -> NvStatus {
        assert_eq!((client, parent, cmd), (123, self.parent, 0x906f0101));
        let h = u32::from_le_bytes(p[..4].try_into().unwrap());
        assert_eq!(p[4..], [0; 12]);
        self.calls.push(h);
        if self.fail == self.calls.len() {
            return NvStatus(0x56);
        }
        nv_win_core::rmapi::channel::query(client, p, |n| {
            if n == parent + 1 {
                self.copy
            } else if n == parent + 2 {
                self.child
            } else {
                None
            }
        })
    }
    fn release(&mut self, client: u32, parent: u32, h: u32) -> NvStatus {
        assert_eq!((client, parent, h), (123, self.parent, self.parent + 2));
        self.calls.push(0xffff);
        if self.fail == 4 {
            NvStatus(0x56)
        } else {
            NvStatus::OK
        }
    }
}

const SERVICE_CAPS: u64 = (1 << 25) | (1 << 43) | (1 << 45);

fn cold_scheduler(table: &mut DmaAllocation) -> crate::hw_exec::primary::SchedulerTable {
    scheduler_with_caps(table, SERVICE_CAPS)
}

fn scheduler_with_profile(
    table: &mut DmaAllocation,
    nodes: u32,
    preferred: u32,
    caps: u64,
) -> crate::hw_exec::primary::SchedulerTable {
    use nv_win_core::scheduler::{
        query::Paging,
        semaphore::{Layout, Topology},
    };
    let mut layout = Layout::default();
    layout
        .initialize(
            Topology {
                nodes,
                engines: 1,
                members: 1,
            },
            16384,
            caps,
            None,
        )
        .unwrap();
    let roles = [0x1d; 32];
    let paging = Paging::select(&roles[..nodes as usize], preferred, caps, 0x3200).unwrap();
    let cpu = core::ptr::NonNull::new(table.as_mut_ptr()).unwrap();
    unsafe {
        crate::hw_exec::primary::SchedulerTable::initialize_cold(layout, paging, cpu, table.size())
    }
    .unwrap()
}

fn scheduler_with_caps(
    table: &mut DmaAllocation,
    caps: u64,
) -> crate::hw_exec::primary::SchedulerTable {
    scheduler_with_profile(table, 21, 16, caps)
}

fn paging_view(
    s: &GspRuntimeSession,
    owner: &mut ServiceChildren,
    scheduler: crate::hw_exec::primary::SchedulerTable,
) -> crate::hw_exec::primary::Surface {
    use crate::hw_exec::primary::Surface;
    use nv_win_core::{
        rmapi::channel::{Cursor, Route},
        scheduler::copy::{Channel, Engine},
    };
    let engines = s.r620_engines.as_ref().unwrap();
    let route = Route::group(13).unwrap();
    let mut cursor = Cursor::NEW;
    owner.copy = Some(
        cursor
            .assign(route.registration(0xcab5, engines).unwrap(), |_| false)
            .unwrap(),
    );
    owner.child = Some(
        cursor
            .assign(route.registration(0x5080, engines).unwrap(), |_| false)
            .unwrap(),
    );
    let engine = Engine {
        role: 0x1d,
        class: 0xcab5,
        flags: 0x1020e,
        bits: SERVICE_CAPS,
        preferred: true,
        cap66: true,
    };
    let channel = Channel {
        node: 16,
        member: 0,
        flags: 0xed,
        registered_base: 0x30000000,
        mapped_bytes: 65536,
        reserved_target: 0x15000000,
        reserved_count: 96,
        tracking_base: None,
    };
    // This coherent host allocation stands in for the adapter-owned
    // 8 KiB mapping. The private VA is synthetic and held until FREE.
    let (_, pad) = owner.padding.get_or_insert_with(|| {
        let mut storage =
            unsafe { DmaAllocation::alloc_coherent(0x2000, DEFAULT_DMA_MAX_PHYS) }.unwrap();
        let cpu = core::ptr::NonNull::new(storage.as_mut_ptr()).unwrap();
        let pad = unsafe { crate::hw_exec::primary::Padding::initialize_cold(cpu, storage.size()) }
            .unwrap();
        (storage, pad)
    });
    let padding = unsafe { pad.mapped_at(123, 234, 345, 0x15000000) }.unwrap();
    Surface {
        children: core::ptr::NonNull::from(owner),
        engine,
        channel,
        scheduler,
        padding,
    }
}

fn install_surface(
    hw: &mut crate::hw_exec::HwExecManager,
    s: &GspRuntimeSession,
    owner: &mut ServiceChildren,
    table: &mut DmaAllocation,
    mdl: bool,
    page_kind: nv_win_core::wddm_state::PagingQueueKind,
) {
    let view = paging_view(s, owner, cold_scheduler(table));
    use crate::dma::physical::tests as backing;
    hw.physical = if mdl {
        backing::legacy::provider()
    } else {
        backing::provider()
    };
    unsafe { hw.install_paging_surface(0, 123, 234, view, page_kind) }.unwrap();
    check_provider(mdl, false);
}

// The mock RM has acknowledged 90F1 and SET_PAGE_DIRECTORY.
// DMA for the upper levels is needed only by the readback tests.
fn bound_directory(va: &mut crate::hw_exec::HwVaSpace, handle: u32) {
    va.in_use = true;
    va.record_directory(123, 234, handle);
    va.root_pd2_pa = 0x1234000 + u64::from(handle - 345) * 4096;
    va.root_ap = nv_win_core::mmu::Aperture::SystemCoherent;
    va.pd_bound = true;
}

#[test]
fn inactive_directories_cannot_supply_an_alias_or_reserve_a_queue() {
    use crate::dma::physical::tests as backing;
    use crate::hw_exec::HwExecManager;
    use nv_win_core::rmapi::engines::EngineInventory;
    use nv_win_core::scheduler::copy::primary::Failure;
    use nv_win_core::wddm_state::PagingQueueKind;
    for detached in [false, true] {
        let mut f = Fixture::new();
        let s = unsafe { &mut *f.session };
        s.r620_engines = Some(EngineInventory::from_compact_mask([0x6202, 0]).unwrap());
        s.static_info.internal_client = 123;
        s.static_info.internal_device = 234;
        s.ready = true;
        let mut owner = ServiceChildren::default();
        let mut table =
            unsafe { DmaAllocation::alloc_coherent(65536, DEFAULT_DMA_MAX_PHYS) }.unwrap();
        let manager = unsafe { HwExecManager::alloc_uninit() };
        assert!(!manager.is_null());
        let hw = unsafe { &mut *manager };
        let va = &mut hw.vaspaces[0];
        bound_directory(va, 345);
        va.kmd_pd1_dma = unsafe { DmaAllocation::alloc_coherent(4096, DEFAULT_DMA_MAX_PHYS) };
        va.kmd_pd0_dma = Some(private_pd0());
        assert!(hw.private_pde(0).is_some());
        if detached {
            hw.reclaim_directory(0, 1, Some(s), &mut f.bar);
            assert_eq!(hw.vaspaces[0].root_pd2_pa, 0);
        } else {
            hw.vaspaces[0].pd_bound = false;
        }
        assert!(hw.vaspaces[0].in_use);
        hw.physical = backing::provider();
        let kind = PagingQueueKind::from_policy(true, false);
        let view = paging_view(s, &mut owner, cold_scheduler(&mut table));
        let pde = hw.private_pde(0);
        let entrance = unsafe { hw.install_paging_surface(0, 123, 234, view, kind) };
        assert_eq!(
            (pde, entrance),
            (None, Err(Failure::Ownership)),
            "detached={detached}"
        );
        backing::expect("");
        let next = hw.next_rm_handle;
        assert!(unsafe { hw.ensure_channel_live(s, &mut f.bar, 11, 0, 0, 0) }.is_none());
        assert_eq!(hw.next_rm_handle, next);
        assert_eq!(queue_pages(hw), 0);
        assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), 0);
        // Unavailable for use still means eligible for original-owner FREE.
        release_directory_replies(hw, &mut f, |_| {});
        unsafe {
            core::ptr::drop_in_place(manager);
            ExFreePoolWithTag(manager.cast(), NVWIN_POOL_TAG);
        }
    }
}

#[test]
fn paging_surface_rejects_a_different_directory_owner_before_allocation() {
    use crate::dma::physical::tests as backing;
    use crate::hw_exec::HwExecManager;
    use nv_win_core::rmapi::engines::EngineInventory;
    use nv_win_core::scheduler::copy::primary::Failure;
    use nv_win_core::wddm_state::PagingQueueKind;
    let f = Fixture::new();
    let s = unsafe { &mut *f.session };
    s.r620_engines = Some(EngineInventory::from_compact_mask([0x6202, 0]).unwrap());
    let mut owner = ServiceChildren::default();
    let mut table = unsafe { DmaAllocation::alloc_coherent(65536, DEFAULT_DMA_MAX_PHYS) }.unwrap();
    let manager = unsafe { HwExecManager::alloc_uninit() };
    assert!(!manager.is_null());
    let hw = unsafe { &mut *manager };
    bound_directory(&mut hw.vaspaces[0], 345);
    hw.physical = backing::provider();
    let kind = PagingQueueKind::from_policy(true, false);
    // The preferred engine profile requires cap45. A different
    // layout can resolve +520 but has no dedicated +538 rows.
    let mut short = unsafe { DmaAllocation::alloc_coherent(65536, DEFAULT_DMA_MAX_PHYS) }.unwrap();
    let missing = scheduler_with_caps(&mut short, SERVICE_CAPS & !(1 << 45));
    let view = paging_view(s, &mut owner, missing);
    assert_eq!(
        unsafe { hw.install_paging_surface(0, 123, 234, view, kind) },
        Err(Failure::Mapping)
    );
    backing::expect("");
    let scheduler = cold_scheduler(&mut table);
    // Out-of-range physical selection must fail before any cold stores.
    {
        use nv_win_core::scheduler::{
            query::Paging,
            semaphore::{Layout, Topology},
        };
        let mut untouched =
            unsafe { DmaAllocation::alloc_coherent(65536, DEFAULT_DMA_MAX_PHYS) }.unwrap();
        unsafe { untouched.as_mut_ptr().write_bytes(0x5a, untouched.size()) };
        let mut layout = Layout::default();
        layout
            .initialize(
                Topology {
                    nodes: 17,
                    engines: 1,
                    members: 1,
                },
                16384,
                SERVICE_CAPS,
                None,
            )
            .unwrap();
        let paging21 = Paging::select(&[0x1d; 21], 17, SERVICE_CAPS, 0x3200).unwrap();
        let cpu = core::ptr::NonNull::new(untouched.as_mut_ptr()).unwrap();
        assert!(matches!(
            unsafe {
                crate::hw_exec::primary::SchedulerTable::initialize_cold(
                    layout,
                    paging21,
                    cpu,
                    untouched.size(),
                )
            },
            Err(Failure::Mapping)
        ));
        assert!(unsafe { untouched.as_bytes() }.iter().all(|&b| b == 0x5a));
    }
    // 21 physical nodes, preferred 16. A row inside this allocation can
    // belong to another engine, including the compact logical ordinal.
    for node in [
        nv_win_core::wddm_state::PAGING_NODE,
        2,
        12,
        15,
        17,
        21,
        u32::MAX,
    ] {
        let mut view = paging_view(s, &mut owner, scheduler.clone());
        view.channel.node = node;
        assert_eq!(
            unsafe { hw.install_paging_surface(0, 123, 234, view, kind) },
            Err(Failure::Ownership),
            "physical node {node}"
        );
        assert!(hw.queue_mapping(0).is_none());
        backing::expect("");
    }
    // 17 physical nodes, preferred 12: reject compact logical 5 and 21-node 16.
    let mut table17 =
        unsafe { DmaAllocation::alloc_coherent(65536, DEFAULT_DMA_MAX_PHYS) }.unwrap();
    let scheduler17 = scheduler_with_profile(&mut table17, 17, 12, SERVICE_CAPS);
    for node in [nv_win_core::wddm_state::PAGING_NODE, 2, 11, 16, 17] {
        let mut view = paging_view(s, &mut owner, scheduler17.clone());
        view.channel.node = node;
        assert_eq!(
            unsafe { hw.install_paging_surface(0, 123, 234, view, kind) },
            Err(Failure::Ownership),
            "17-node physical node {node}"
        );
        assert!(hw.queue_mapping(0).is_none());
        backing::expect("");
    }
    // The repeated descriptor starts at offset zero of a separate
    // 8 KiB object. A shifted target still passes alignment checks.
    let mut shifted = paging_view(s, &mut owner, scheduler.clone());
    shifted.channel.reserved_target += 4;
    assert_eq!(
        unsafe { hw.install_paging_surface(0, 123, 234, shifted, kind) },
        Err(Failure::Mapping)
    );
    backing::expect("");
    for (client, device, handle) in [(1, 234, 345), (123, 2, 345), (123, 234, 3)] {
        let mut view = paging_view(s, &mut owner, scheduler.clone());
        let (_, pad) = owner.padding.as_ref().unwrap();
        view.padding = unsafe { pad.mapped_at(client, device, handle, 0x15000000) }.unwrap();
        assert_eq!(
            unsafe { hw.install_paging_surface(0, 123, 234, view, kind) },
            Err(Failure::Ownership)
        );
        backing::expect("");
    }
    for address in [0x2fffe004, 0x30000000, 0x3000fffc] {
        let mut view = paging_view(s, &mut owner, scheduler.clone());
        let (_, pad) = owner.padding.as_ref().unwrap();
        view.padding = unsafe { pad.mapped_at(123, 234, 345, address) }.unwrap();
        view.channel.reserved_target = address;
        assert_eq!(
            unsafe { hw.install_paging_surface(0, 123, 234, view, kind) },
            Err(Failure::Mapping)
        );
        backing::expect("");
    }
    // Simulate an already-closed gate on another node. Neither a
    // rejected nor a successful registration may reopen it.
    unsafe {
        table
            .as_mut_ptr()
            .add(0x3f0)
            .cast::<u32>()
            .write_volatile(0xf00d)
    };
    for (client, device) in [(456, 234), (123, 0), (123, 567)] {
        hw.vaspaces[0].record_directory(client, device, 345);
        let view = paging_view(s, &mut owner, scheduler.clone());
        assert_eq!(
            unsafe { hw.install_paging_surface(0, 123, 234, view, kind) },
            Err(Failure::Ownership)
        );
        assert!(hw.queue_mapping(0).is_none());
        backing::expect("");
    }
    hw.vaspaces[0].record_directory(123, 234, 345);
    let view = paging_view(s, &mut owner, scheduler);
    unsafe { hw.install_paging_surface(0, 123, 234, view, kind) }.unwrap();
    assert_eq!(
        unsafe { table.as_ptr().add(0x3f0).cast::<u32>().read_volatile() },
        0xf00d
    );
    backing::expect("CMOA");
    unsafe {
        core::ptr::drop_in_place(manager);
        ExFreePoolWithTag(manager.cast(), NVWIN_POOL_TAG);
    }
    backing::expect("CMOAFLUD");
}

#[test]
fn production_paging_provider_acquires_maps_submits_and_tears_down() {
    use crate::dma::physical::tests as backing;
    use crate::hw_exec::HwExecManager;
    use nv_win_core::fifo::NV_VIRTUAL_FUNCTION_DOORBELL_BAR0 as BELL;
    use nv_win_core::gpu::gsp_rpc::{FreePayload, RmAllocHeader, RmControlHeader};
    use nv_win_core::rmapi::engines::EngineInventory;
    use nv_win_core::scheduler::copy::primary::Failure;
    use nv_win_core::wddm_state::{PagingQueueKind, PAGING_NODE};

    let before = crate::host::pool_balance();
    let mut f = Fixture::with_bar(0x1000000);
    let mut msg_slot = 0u32;
    let push_reply = |f: &mut Fixture, msg_slot: &mut u32, function: u32, payload: &[u8]| {
        let mut rpc = RpcHeader::request(function, payload.len() as u32, *msg_slot, 0);
        rpc.rpc_result = 0;
        pack_message_620(
            f.page(*msg_slot),
            NVDM_TYPE_RM_RPC,
            &rpc,
            payload,
            false,
            None,
        )
        .unwrap();
        *msg_slot += 1;
        crate::host::script_reply_tail(Some(*msg_slot));
    };
    let s = unsafe { &mut *f.session };
    s.static_info.internal_client = 123;
    s.static_info.internal_device = 234;
    s.r620_engines = Some(EngineInventory::from_compact_mask([0x6202, 0]).unwrap());
    s.ready = true;

    let manager = unsafe { HwExecManager::alloc_uninit() };
    assert!(!manager.is_null());
    let hw = unsafe { &mut *manager };
    hw.physical = backing::provider();
    for (slot, handle) in [(0usize, 345u32), (1usize, 346u32)] {
        bound_directory(&mut hw.vaspaces[slot], handle);
        hw.vaspaces[slot].kmd_pd1_dma =
            unsafe { DmaAllocation::alloc_coherent(4096, DEFAULT_DMA_MAX_PHYS) };
        hw.vaspaces[slot].kmd_pd0_dma = Some(private_pd0());
    }

    let kind = PagingQueueKind::from_policy(true, false);
    // Without discovered GR-copy associations, channel_engine cannot resolve PAGING_NODE.
    assert_eq!(
        unsafe { hw.ensure_paging_surface(0, s, kind) },
        Err(Failure::Unsupported)
    );
    assert!(hw.adapter_scheduler_dma().is_none());
    backing::expect("");

    let mut inventory = EngineInventory::from_compact_mask([0x6202, 0]).unwrap();
    inventory.discover_associations(|_, p| {
        if p[8] == 0 {
            p[12] = 1;
            p[16] = 9;
        }
        Ok(NvStatus::OK)
    });
    s.r620_engines = Some(inventory);
    unsafe { hw.ensure_paging_surface(0, s, kind) }.unwrap();
    backing::expect("CMOA");

    // Verify adapter-wide scheduler (9 nodes, selected ordinal 5) and padding aliases.
    let sched_ptr = hw.adapter_scheduler_dma().unwrap().as_ptr();
    let pad_ptr = hw.adapter_padding_dma().unwrap().as_ptr();
    assert_eq!(hw.adapter_scheduler_dma().unwrap().size(), 65536);
    assert_eq!(hw.adapter_padding_dma().unwrap().size(), 0x2000);
    // 9-node table: d[0] completion at 5*32 = 0xa0, d[2] gate at 288+144+5*16 = 0x200.
    assert_eq!(
        unsafe { sched_ptr.add(0xa0).cast::<u32>().read_volatile() },
        0
    );
    assert_eq!(
        unsafe { sched_ptr.add(0x200).cast::<u32>().read_volatile() },
        0xfeed
    );
    assert_eq!(
        unsafe { pad_ptr.add(0x1f60).cast::<u32>().read_volatile() },
        0x2001_0002
    );
    // PD0[200] holds the 16 scheduler pages (0..16) and 2 padding pages (32..34).
    let leaf0 = hw.vaspaces[0].kmd_gr_pts[200].as_ref().unwrap();
    let ptes0 = unsafe { core::slice::from_raw_parts(leaf0.as_ptr().cast::<u64>(), 512) };
    assert!(ptes0[0..16].iter().all(|&p| p & 1 != 0));
    assert!(ptes0[16..32].iter().all(|&p| p == 0));
    assert!(ptes0[32..34].iter().all(|&p| p & 1 != 0));
    assert!(ptes0[34..].iter().all(|&p| p == 0));

    // Modify another row's gate (node 0 gate at 288+144 = 0x1b0); idempotent call preserves it.
    unsafe {
        hw.adapter_scheduler_dma()
            .unwrap()
            .as_ptr()
            .cast_mut()
            .add(0x1b0)
            .cast::<u32>()
            .write_volatile(0xf00d);
    }
    unsafe { hw.ensure_paging_surface(0, s, kind) }.unwrap();
    assert_eq!(
        unsafe { sched_ptr.add(0x1b0).cast::<u32>().read_volatile() },
        0xf00d
    );
    backing::expect("CMOA");

    // Enqueue standard GSP replies for one paging channel creation.
    let push_create = |f: &mut Fixture, msg_slot: &mut u32, group: u32, enable_status: u32| {
        let ch = group + 1;
        for i in 0..5u32 {
            let mut body = [0u8; 64];
            let (function, len) = if i < 3 {
                let h = RmAllocHeader {
                    client: 123,
                    parent: if i == 0 { 234 } else { group + i - 1 },
                    object: group + i,
                    class: [0xa06c, 0xca6f, 0xcab5][i as usize],
                    status: 0,
                    params_size: 0,
                };
                (func::GSP_RM_ALLOC, h.encode(&[], &mut body).unwrap())
            } else if i == 3 {
                let h = RmControlHeader::request(123, ch, 0xc36f0108, 4, 0);
                (
                    func::GSP_RM_CONTROL,
                    h.encode(&0x400d0007u32.to_le_bytes(), &mut body).unwrap(),
                )
            } else {
                let mut h = RmControlHeader::request(123, group, 0xa06c0101, 3, 0);
                h.status = enable_status;
                (
                    func::GSP_RM_CONTROL,
                    h.encode(&[1, 0, 0], &mut body).unwrap(),
                )
            };
            push_reply(f, msg_slot, function, &body[..len]);
        }
    };

    let group0 = hw.next_rm_handle;
    push_create(&mut f, &mut msg_slot, group0, 0);
    f.bar.write32(BELL, 0);
    let idx0 = unsafe { hw.ensure_channel_live(s, &mut f.bar, 11, PAGING_NODE, 0, 0) }.unwrap();
    assert_eq!(idx0, 0);
    assert!(hw.channels[0].ready);
    assert!(hw.channels[0].primary_bound());
    assert_eq!(f.bar.read32(BELL), 0x400d0007);
    let mapping0 = hw.queue_mapping(0).unwrap();
    let pb0 =
        unsafe { core::slice::from_raw_parts(mapping0.as_ptr().add(0x20080).cast::<u32>(), 4) };
    assert_eq!(pb0, &[0x20018000, 0xcab5, 0x2001a000, 1]);

    // Receipt reads only node 5 completion (0xa0), ignoring other rows.
    assert_eq!(hw.channels[0].primary_receipt(), Some(0));
    unsafe {
        sched_ptr
            .cast_mut()
            .add(0x180)
            .cast::<u32>()
            .write_volatile(7);
    }
    assert_eq!(hw.channels[0].primary_receipt(), Some(0));
    unsafe {
        sched_ptr
            .cast_mut()
            .add(0xa0)
            .cast::<u32>()
            .write_volatile(3);
    }
    assert_eq!(hw.channels[0].primary_receipt(), Some(3));

    // A second VA cannot install while a paging channel is still live.
    assert_eq!(
        unsafe { hw.ensure_paging_surface(1, s, kind) },
        Err(Failure::Ownership)
    );

    // Cleanly release channel 0 (STOP, FREE copy, local 5080 release, FREE channel, FREE group).
    let push_release = |f: &mut Fixture, msg_slot: &mut u32, group: u32| {
        let mut body = [0u8; 64];
        let stop = RmControlHeader::request(123, group + 1, 0xa06f0112, 1, 0);
        let n = stop.encode(&[0], &mut body).unwrap();
        push_reply(f, msg_slot, func::GSP_RM_CONTROL, &body[..n]);
        for (parent, object) in [(group + 1, group + 2), (group, group + 1), (234, group)] {
            let n = FreePayload {
                client: 123,
                parent,
                object,
                status: 0,
            }
            .encode(&mut body)
            .unwrap();
            push_reply(f, msg_slot, func::FREE, &body[..n]);
        }
    };
    push_release(&mut f, &mut msg_slot, group0);
    unsafe { hw.destroy_channel(Some(s), &mut f.bar, u64::MAX, 11) };
    assert!(!hw.channels[0].in_use);

    // Second VA now installs, reusing adapter backing without reseeding gate 0x1b0.
    unsafe { hw.ensure_paging_surface(1, s, kind) }.unwrap();
    assert_eq!(hw.adapter_scheduler_dma().unwrap().as_ptr(), sched_ptr);
    assert_eq!(hw.adapter_padding_dma().unwrap().as_ptr(), pad_ptr);
    assert_eq!(
        unsafe { sched_ptr.add(0x1b0).cast::<u32>().read_volatile() },
        0xf00d
    );

    // Failed group enable on VA 1 retains cold tracking seed and blocks readiness.
    let group1 = hw.next_rm_handle;
    push_create(&mut f, &mut msg_slot, group1, 0x56);
    f.bar.write32(BELL, 0);
    assert!(unsafe { hw.ensure_channel_live(s, &mut f.bar, 12, PAGING_NODE, 1, 0) }.is_none());
    // VA 0 still holds slot 0 until reclaimed, so VA 1 allocates channel slot 1.
    assert!(!hw.channels[0].in_use);
    assert!(hw.channels[1].in_use);
    assert!(!hw.channels[1].ready);
    assert!(hw.channels[1].primary_bound());
    assert_eq!(f.bar.read32(BELL), 0);
    let mapping1 = hw.queue_mapping(1).unwrap();
    assert_eq!(
        unsafe { mapping1.as_ptr().add(0x20040).cast::<u32>().read_volatile() },
        u32::MAX
    );

    // Full teardown releases channel 1 and both VA directories, then drops adapter provider.
    push_release(&mut f, &mut msg_slot, group1);
    for va_h in [345u32, 346u32] {
        let mut body = [0u8; 64];
        let n = FreePayload {
            client: 123,
            parent: 234,
            object: va_h,
            status: 0,
        }
        .encode(&mut body)
        .unwrap();
        push_reply(&mut f, &mut msg_slot, func::FREE, &body[..n]);
    }
    assert!(unsafe { HwExecManager::teardown_and_free(manager, Some(s), &mut f.bar) });
    crate::host::script_reply_tail(None);
    drop(f);
    assert_eq!(crate::host::pool_balance(), before);
}

fn check_provider(mdl: bool, closed: bool) {
    use crate::dma::physical::tests as backing;
    if mdl {
        backing::legacy::expect(if closed { "PMUF" } else { "PM" });
    } else {
        backing::expect(if closed { "CMOAFLUD" } else { "CMOA" });
    }
}

// Match get_or_create_vaspace: both halves of every unused dual PDE
// carry the Ver3 invalid sentinel. A zero-filled directory is different.
fn private_pd0() -> DmaAllocation {
    let mut pd = unsafe { DmaAllocation::alloc_coherent(4096, DEFAULT_DMA_MAX_PHYS) }.unwrap();
    for entry in unsafe { pd.as_bytes_mut() }.as_chunks_mut::<8>().0 {
        entry.copy_from_slice(&0x10u64.to_le_bytes());
    }
    pd
}

fn set_parent(hw: &mut crate::hw_exec::HwExecManager, slot: usize, words: [u64; 2]) {
    let pd = hw.vaspaces[0].kmd_pd0_dma.as_mut().unwrap();
    let dst = &mut unsafe { pd.as_bytes_mut() }[slot * 16..][..16];
    dst.copy_from_slice(words.map(u64::to_le_bytes).as_flattened());
}

fn queue_pages(hw: &crate::hw_exec::HwExecManager) -> usize {
    hw.vaspaces[0]
        .kmd_gr_pts
        .iter()
        .flatten()
        .map(|pt| {
            unsafe { pt.as_bytes() }
                .chunks_exact(8)
                .filter(|x| x[0] & 1 != 0)
                .count()
        })
        .sum()
}

// Synthetic pages, same count and three physical runs as the 621.01
// registered queue. Compare all bits, including neighbors in the same
// leaf. Filtering for valid entries loses their actual positions.
fn check_queue_words(hw: &crate::hw_exec::HwExecManager, flags: u64) {
    // First primary GP slot at FF_F800_0000h, separate from GR storage.
    let leaf = hw.vaspaces[0].kmd_gr_pts[192].as_ref().unwrap();
    let bytes = unsafe { leaf.as_bytes() };
    assert_eq!(bytes.len(), 4096);
    for (i, word) in bytes.chunks_exact(8).enumerate() {
        let run = match i {
            0..=6 => 0,
            7..=24 => 0x20000,
            _ => 1u64 << 36,
        };
        let expected = if i < 43 {
            ((0x1000 + i as u64 + run) << 12) | flags
        } else {
            0
        };
        assert_eq!(
            u64::from_le_bytes(word.try_into().unwrap()),
            expected,
            "primary leaf word {i}"
        );
    }
    assert_eq!(queue_pages(hw), 43);
}

fn check_queue_frames(hw: &crate::hw_exec::HwExecManager) {
    check_queue_words(hw, 0x08f);
}

fn check_copy_channel(node: u32, engine: Option<u32>, failed: usize, ids: &[u32]) {
    fail_copy_channel(node, engine, failed, ids, Construction::Refused);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Construction {
    Refused,
    OuterError,
    Invalid,
    WrongOwner(usize),
    Lost,
    Free(usize),
}
impl Construction {
    fn ambiguous(self) -> bool {
        !matches!(self, Self::Refused | Self::Free(_))
    }
}

fn fail_copy_channel(
    node: u32,
    engine: Option<u32>,
    failed: usize,
    ids: &[u32],
    fault: Construction,
) {
    use crate::hw_exec::HwExecManager;
    use nv_win_core::gpu::gsp_rpc::{
        unpack_message_620, FreePayload, RmAllocHeader, FREE_PAYLOAD_BYTES, RM_ALLOC_HEADER_BYTES,
    };
    use nv_win_core::rmapi::engines::EngineInventory;
    let mut f = Fixture::new();
    let manager = unsafe { HwExecManager::alloc_uninit() };
    assert!(!manager.is_null());
    let hw = unsafe { &mut *manager };
    let first = hw.next_rm_handle;
    let classes = [(0xa06c, 0x0c, 0x20), (0xca6f, 0x88, 0x178), (0xcab5, 4, 8)];
    let owner = |index: usize| {
        if index == 0 {
            234
        } else {
            first + index as u32 - 1
        }
    };
    let free = |index: usize| {
        let mut body = [0; FREE_PAYLOAD_BYTES];
        FreePayload {
            client: 123,
            parent: owner(index),
            object: first + index as u32,
            status: 0,
        }
        .encode(&mut body)
        .unwrap();
        body
    };
    let count = if engine.is_some() { 2 * failed + 1 } else { 0 };
    let issued = match fault {
        Construction::Refused => count,
        Construction::Free(index) => {
            assert!(index < failed);
            failed + 2 + index
        }
        _ => failed + 1,
    };
    let received = issued - usize::from(fault == Construction::Lost);
    for i in 0..received {
        let mut body = [0; RM_ALLOC_HEADER_BYTES];
        let (function, bytes) = if i <= failed {
            let header = RmAllocHeader {
                client: 123,
                parent: owner(i),
                object: first + i as u32,
                class: classes[i].0,
                status: if i == failed { 0x56 } else { 0 },
                params_size: 0,
            };
            (func::GSP_RM_ALLOC, header.encode(&[], &mut body).unwrap())
        } else {
            body[..FREE_PAYLOAD_BYTES].copy_from_slice(&free(count - i - 1));
            (func::FREE, FREE_PAYLOAD_BYTES)
        };
        let mut bytes = bytes;
        if i == failed {
            match fault {
                Construction::Invalid => bytes -= 1,
                Construction::WrongOwner(field) => body[4 * field] ^= 1,
                _ => {}
            }
        }
        let mut rpc = RpcHeader::request(function, bytes as u32, i as u32, 0);
        rpc.rpc_result = if i == failed && fault == Construction::OuterError
            || i > failed && fault == Construction::Free(i - failed - 1)
        {
            0x56
        } else {
            0
        };
        pack_message_620(
            f.page(i as u32),
            NVDM_TYPE_RM_RPC,
            &rpc,
            &body[..bytes],
            false,
            None,
        )
        .unwrap();
    }
    f.bar.write32(NV_PGSP_QUEUE_TAIL_0, received as u32);
    let s = unsafe { &mut *f.session };
    s.static_info.internal_client = 123;
    s.static_info.internal_device = 234;
    s.ready = true;
    if !ids.is_empty() {
        let mut inventory = EngineInventory::from_compact_mask([
            ids.iter().fold(0, |mask, &id| mask | 1u64 << id),
            0,
        ])
        .unwrap();
        inventory.discover_associations(|cmd, p| {
            assert_eq!(cmd, 0x2080_0147);
            if p[8] == 0 {
                p[12] = 1;
                p[16] = 9;
            }
            Ok(NvStatus::OK)
        });
        assert_eq!(inventory.gr_partners().unwrap().primary, 9);
        s.r620_engines = Some(inventory);
    }
    bound_directory(&mut hw.vaspaces[0], 345);
    hw.vaspaces[0].kmd_pd0_dma = Some(private_pd0());
    assert!(hw.vaspaces[0].kmd_pd0_dma.is_some());
    let mut table = unsafe { DmaAllocation::alloc_coherent(65536, DEFAULT_DMA_MAX_PHYS) }.unwrap();
    let mut children = ServiceChildren {
        parent: first + 1,
        ..Default::default()
    };
    let registered = engine.is_some() && node == nv_win_core::wddm_state::PAGING_NODE;
    if registered {
        let kind = nv_win_core::wddm_state::PagingQueueKind::from_policy(false, false);
        install_surface(hw, s, &mut children, &mut table, false, kind);
        if failed == 0 {
            for pair in [[0x10, 0x55501c], [0x55501c, 0x10]] {
                set_parent(hw, 192, pair);
                assert!(unsafe { hw.ensure_channel_live(s, &mut f.bar, 11, node, 0, 0) }.is_none());
                assert_eq!(hw.next_rm_handle, first);
                assert_eq!(queue_pages(hw), 0);
                let pd = hw.vaspaces[0].kmd_pd0_dma.as_ref().unwrap();
                let raw = unsafe { pd.as_bytes() };
                assert_eq!(
                    &raw[192 * 16..][..16],
                    pair.map(u64::to_le_bytes).as_flattened()
                );
            }
            // Primary slot zero occupies the first 43 entries at
            // FF_F800_0000h. A collision at the very last page must
            // preserve every preceding page and consume no RM handle.
            let mut pt =
                unsafe { DmaAllocation::alloc_coherent(4096, DEFAULT_DMA_MAX_PHYS) }.unwrap();
            let last = unsafe { pt.as_mut_ptr().cast::<u64>().add(42) };
            unsafe { last.write_volatile(0x12345001) };
            set_parent(hw, 192, [0x10, 0x101c]);
            hw.vaspaces[0].kmd_gr_pts[192] = Some(pt);
            assert!(unsafe { hw.ensure_channel_live(s, &mut f.bar, 11, node, 0, 0) }.is_none());
            assert_eq!(hw.next_rm_handle, first);
            assert_eq!(queue_pages(hw), 1);
            assert_eq!(unsafe { last.read_volatile() }, 0x12345001);
            check_provider(false, false);
            hw.vaspaces[0].kmd_gr_pts[192].take();
            set_parent(hw, 192, [0x10, 0x10]);
        }
    }
    let result = unsafe { hw.ensure_channel_live(s, &mut f.bar, 11, node, 0, 0) };
    if registered {
        // This fixture explicitly requests fresh kind selection.
        check_queue_words(hw, 0x68f);
        if failed == 2 && fault.ambiguous() {
            assert_eq!(children.calls, [0x5080, first + 3]);
        } else if failed == 2 {
            assert_eq!(children.calls, [0x5080, first + 3, 0xffff]);
        } else {
            assert!(children.calls.is_empty());
        }
        let before = hw.next_rm_handle;
        // The failed queue still owns those translations. No slot reuse.
        assert!(unsafe { hw.ensure_channel_live(s, &mut f.bar, 11, node, 0, 0) }.is_none());
        assert_eq!(before, hw.next_rm_handle);
    }
    assert_eq!(result, None);
    if fault == Construction::Refused {
        assert!(hw.channels.iter().all(|ch| !ch.in_use));
    } else {
        let ch = &hw.channels[0];
        assert!(ch.in_use && !ch.ready, "lost owner {failed} {fault:?}");
        assert_eq!(hw.find_channel(11), None);
        assert_eq!(ch.context_handle, 11);
        assert_eq!(ch.tsg_handle, first);
        let channel =
            (failed >= 1 && fault.ambiguous()) || (failed == 2 && fault == Construction::Free(0));
        assert_eq!(ch.chan_handle, if channel { first + 1 } else { 0 });
        let child = failed == 2 && fault.ambiguous();
        assert_eq!(ch.copy_handle, if child { first + 2 } else { 0 });
        assert!(ch.instance_dma.is_some() && ch.userd_dma.is_some() && ch.mthdbuf_dma.is_some());
        assert_eq!(ch.gpfifo_dma.is_some(), !registered);
        let before = hw.next_rm_handle;
        assert!(unsafe { hw.ensure_channel_live(s, &mut f.bar, 11, node, 0, 0) }.is_none());
        assert_eq!(before, hw.next_rm_handle);
        // Repeated destroy must not retry an ambiguous command, release
        // the directory, or recycle its storage on behalf of this owner.
        for _ in 0..2 {
            unsafe { hw.destroy_channel(Some(s), &mut f.bar, 0, 11) };
            assert!(hw.channels[0].in_use && hw.channels[0].instance_dma.is_some());
            assert!(hw.vaspaces[0].in_use);
            assert_eq!(hw.vaspaces[0].gsp_vaspace_handle, 345);
            if registered {
                check_queue_words(hw, 0x68f);
            }
        }
    }
    if engine.is_none() {
        assert!(hw.vaspaces[0].kmd_gr_pts.iter().all(Option::is_none));
        assert_eq!(hw.next_rm_handle, first);
    }
    // No live session to release the synthetic directory. Verify
    // retention, then drop the fixture's own mock tree explicitly.
    assert!(!unsafe { HwExecManager::teardown_and_free(manager, None, &mut f.bar) });
    unsafe {
        core::ptr::drop_in_place(manager);
        ExFreePoolWithTag(manager.cast(), NVWIN_POOL_TAG);
    }
    if registered {
        crate::dma::physical::tests::expect("CMOAFLUD");
    }
    assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), issued as u32);
    assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), received as u32);
    let mem = unsafe { s.shm_dma.as_ref().unwrap().as_bytes() };
    for i in 0..issued {
        let start = s.queues.cmdq_entry(i as u32) as usize;
        let (kind, rpc, bytes) =
            unpack_message_620(&mem[start..start + MSG_PAGE_BYTES], false).unwrap();
        assert_eq!((kind, rpc.sequence), (NVDM_TYPE_RM_RPC, i as u32));
        if i <= failed {
            assert_eq!(rpc.function, func::GSP_RM_ALLOC);
            let (h, p) = RmAllocHeader::decode(bytes).unwrap();
            let (class, field, size) = classes[i];
            if registered && class == 0xca6f {
                assert_eq!(u32::from_le_bytes(p[16..20].try_into().unwrap()), 16384);
            }
            assert_eq!(
                h,
                RmAllocHeader {
                    client: 123,
                    parent: owner(i),
                    object: first + i as u32,
                    class,
                    status: 0,
                    params_size: size
                }
            );
            assert_eq!(
                u32::from_le_bytes(p[field..field + 4].try_into().unwrap()),
                engine.unwrap()
            );
        } else {
            assert_eq!(rpc.function, func::FREE);
            assert_eq!(bytes, free(count - i - 1));
        }
    }
}

#[test]
fn ambiguous_allocations_preserve_every_pending_copy_owner() {
    let ids = [1, 9, 13, 14, 19, 22, 28, 29, 34, 38, 46, 51, 63];
    for (node, engine) in [(2, 14), (1, 13)] {
        for stage in 0..3 {
            for fault in [
                Construction::OuterError,
                Construction::Invalid,
                Construction::Lost,
            ] {
                fail_copy_channel(node, Some(engine), stage, &ids, fault);
            }
            for field in 0..4 {
                fail_copy_channel(
                    node,
                    Some(engine),
                    stage,
                    &ids,
                    Construction::WrongOwner(field),
                );
            }
        }
    }
}

#[test]
fn rollback_stops_at_the_first_failed_parent_free() {
    let ids = [1, 9, 13, 14, 19, 22, 28, 29, 34, 38, 46, 51, 63];
    for (node, engine) in [(2, 14), (1, 13)] {
        for stage in 1..3 {
            for index in 0..stage {
                fail_copy_channel(node, Some(engine), stage, &ids, Construction::Free(index));
            }
        }
    }
}

#[test]
fn copy_channel_allocations_use_the_descriptor_engine_at_every_level() {
    let ids = [1, 9, 13, 14, 19, 22, 28, 29, 34, 38, 46, 51, 63];
    for (node, engine) in [(1, 13), (2, 14), (5, 13), (6, 14), (7, 14), (8, 14)] {
        for failed in 0..3 {
            check_copy_channel(node, Some(engine), failed, &ids);
        }
    }
}

#[test]
fn missing_or_reserved_copy_engines_issue_no_requests_or_mappings() {
    check_copy_channel(1, None, 0, &[]);
    check_copy_channel(1, None, 0, &[1, 9]);
    check_copy_channel(2, None, 0, &[1, 9, 13]);
    check_copy_channel(5, None, 0, &[1, 9]);
    for node in 6..=8 {
        check_copy_channel(node, None, 0, &[1, 9, 13]);
    }
}

// Feed a synthetic RAMIN readback through the last step of SetRoot.
// No command execution, firmware result or hardware completion is implied.
fn verify_copy_directory(hw: &mut crate::hw_exec::HwExecManager, service: bool, flush: bool) {
    use nv_win_core::wddm_state::directory::Installed;
    let pd4 = unsafe { DmaAllocation::alloc_coherent(4096, DEFAULT_DMA_MAX_PHYS) }.unwrap();
    let pa = pd4.phys_addr();
    hw.vaspaces[0].pd4_dma = Some(pd4);
    let root = hw.vaspaces[0].root_pd2_pa;
    let ch = &mut hw.channels[0];
    let tracking = ch.fence_pb_va;
    let ramin = unsafe {
        ch.instance_dma
            .as_mut()
            .unwrap()
            .as_mut_ptr()
            .add(0x200)
            .cast::<u64>()
    };
    for wrong in [0, pa, pa | 0x805, root | 0x806] {
        unsafe { ramin.write_volatile(wrong) };
        assert_eq!(hw.installed_directory(0), None);
    }
    unsafe { ramin.write_volatile(pa | 0x806) };
    let expected = Installed::coherent(root, 0, pa, pa | 0x806, tracking).unwrap();
    assert_eq!(
        hw.installed_directory(0),
        Some(expected),
        "service={service}"
    );
    // Aligned aliases can be valid addresses and still name the wrong row.
    hw.channels[0].fence_pb_va += 4096;
    assert_eq!(hw.installed_directory(0), None);
    if service {
        hw.channels[0].gpfifo_va += 4096;
        assert_eq!(hw.installed_directory(0), None);
        hw.channels[0].gpfifo_va -= 4096;
        hw.channels[0].fence_pb_va = tracking;
        hw.channels[0].context_handle += 1;
        assert_eq!(hw.installed_directory(0), None);
        hw.channels[0].context_handle -= 1;
        hw.channels[0].fence_pb_dma =
            unsafe { DmaAllocation::alloc_coherent(4096, DEFAULT_DMA_MAX_PHYS) };
        assert_eq!(hw.installed_directory(0), None);
        hw.channels[0].fence_pb_dma.take();
    } else {
        hw.channels[0].fence_pb_va = tracking;
        let private = hw.channels[0].fence_pb_dma.take();
        assert_eq!(hw.installed_directory(0), None);
        hw.channels[0].fence_pb_dma = private;
    }
    assert_eq!(hw.installed_directory(0), Some(expected));
    if flush {
        hw.check_copy_flush(0);
    }
    let pd4 = hw.vaspaces[0].pd4_dma.take();
    assert_eq!(hw.installed_directory(0), None);
    hw.vaspaces[0].pd4_dma = pd4;
}

#[test]
fn directory_readback_accepts_each_tracking_owner() {
    copy_enable_attempt(0, 0x400d0007, false, 0, true);
    for mdl in [false, true] {
        copy_attempt(0, 0x400d0007, true, 0, true, None, mdl);
    }
}

// The fixture supplies statuses but never executes or retires GPU work.
fn copy_enable_attempt(token_status: u32, token: u32, service: bool, fail: usize, enabled: bool) {
    copy_attempt(token_status, token, service, fail, enabled, None, false)
}

fn copy_attempt(
    token_status: u32,
    token: u32,
    service: bool,
    fail: usize,
    enabled: bool,
    release: Option<ReleaseCase>,
    mdl: bool,
) {
    run_copy_attempt(
        (token_status, token),
        service,
        fail,
        enabled,
        release,
        mdl,
        None,
    );
}

#[test]
fn registered_start_fill_receipt_and_release() {
    for mdl in [false, true] {
        crate::dxgk::WddmAdapterContext::with_test_adapter(move |ctx| {
            let before = crate::host::pool_balance();
            let device = ctx.wddm_state.create_device(0).unwrap();
            let handle = ctx
                .wddm_state
                .create_context(device, nv_win_core::wddm_state::PAGING_NODE, 1)
                .unwrap();
            assert!(ctx.wddm_state.publish_system_context(handle));
            run_copy_attempt(
                (0, 0x400d0007),
                true,
                0,
                true,
                Some(ReleaseCase::Clean),
                mdl,
                Some((ctx, device)),
            );
            assert_eq!(ctx.wddm_state.destroy_context(handle), NvStatus::OK);
            assert_eq!(ctx.wddm_state.destroy_device(device), NvStatus::OK);
            assert_eq!(crate::host::pool_balance(), before);
        });
    }
}

fn run_copy_attempt(
    (token_status, token): (u32, u32),
    service: bool,
    fail: usize,
    enabled: bool,
    release: Option<ReleaseCase>,
    mdl: bool,
    adapter: Option<(&mut crate::dxgk::WddmAdapterContext, u32)>,
) {
    use crate::hw_exec::HwExecManager;
    use nv_win_core::fifo::{NV_VIRTUAL_FUNCTION_DOORBELL_BAR0 as BELL, USERD_GP_PUT};
    use nv_win_core::gpu::gsp_rpc::{unpack_message_620, RmAllocHeader, RmControlHeader};
    use nv_win_core::rmapi::engines::EngineInventory;
    let mut f = Fixture::with_bar(0x1000000);
    let manager = unsafe { HwExecManager::alloc_uninit() };
    assert!(!manager.is_null());
    let hw = unsafe { &mut *manager };
    let group = hw.next_rm_handle;
    let channel = group + 1;
    let asked = fail == 0 && token_status == 0 && token != 0;
    let count = if asked {
        5
    } else if (1..=2).contains(&fail) {
        2
    } else if fail != 0 {
        3
    } else {
        4
    };
    for i in 0..count {
        let mut body = [0; 64];
        let (function, len) = if i < 3 {
            let h = RmAllocHeader {
                client: 123,
                parent: if i == 0 { 234 } else { group + i - 1 },
                object: group + i,
                class: [0xa06c, 0xca6f, 0xcab5][i as usize],
                status: 0,
                params_size: 0,
            };
            (func::GSP_RM_ALLOC, h.encode(&[], &mut body).unwrap())
        } else {
            let mut h = if i == 3 {
                RmControlHeader::request(123, channel, 0xc36f0108, 4, 0)
            } else {
                RmControlHeader::request(123, group, 0xa06c0101, 3, 0)
            };
            h.status = if i == 3 {
                token_status
            } else if enabled {
                0
            } else {
                0x56
            };
            let word = token.to_le_bytes();
            let p = if i == 3 { &word[..] } else { &[1, 0, 0][..] };
            (func::GSP_RM_CONTROL, h.encode(p, &mut body).unwrap())
        };
        let mut rpc = RpcHeader::request(function, len as u32, i, 0);
        rpc.rpc_result = 0;
        pack_message_620(f.page(i), NVDM_TYPE_RM_RPC, &rpc, &body[..len], false, None).unwrap();
    }
    f.bar.write32(NV_PGSP_QUEUE_TAIL_0, count);
    let s = unsafe { &mut *f.session };
    s.static_info.internal_client = 123;
    s.static_info.internal_device = 234;
    s.ready = true;
    let mut inventory = EngineInventory::from_compact_mask([0x6202, 0]).unwrap();
    inventory.discover_associations(|_, p| {
        if p[8] == 0 {
            p[12] = 1;
            p[16] = 9;
        }
        Ok(NvStatus::OK)
    });
    s.r620_engines = Some(inventory);
    bound_directory(&mut hw.vaspaces[0], 345);
    hw.vaspaces[0].kmd_pd0_dma = Some(private_pd0());
    let mut table = unsafe { DmaAllocation::alloc_coherent(65536, DEFAULT_DMA_MAX_PHYS) }.unwrap();
    let mut owner = ServiceChildren {
        parent: channel,
        fail,
        ..Default::default()
    };
    if service {
        let kind = nv_win_core::wddm_state::PagingQueueKind::from_policy(true, false);
        install_surface(hw, s, &mut owner, &mut table, mdl, kind);
    }
    let context = adapter
        .as_ref()
        .map_or(11, |(ctx, _)| ctx.wddm_state.system_context().unwrap());
    let result = unsafe {
        hw.ensure_channel_live(
            s,
            &mut f.bar,
            context,
            nv_win_core::wddm_state::PAGING_NODE,
            0,
            0,
        )
    };
    assert_eq!(result, enabled.then_some(0));
    assert_eq!(hw.find_channel(context), enabled.then_some(0));
    if enabled {
        verify_copy_directory(hw, service, release.is_none());
        let head = f.bar.read32(NV_PGSP_QUEUE_HEAD_0);
        let next = hw.next_rm_handle;
        let held = crate::host::pool_balance();
        let node = nv_win_core::wddm_state::PAGING_NODE;
        hw.vaspaces[0].pd_bound = false;
        assert_eq!(
            unsafe { hw.ensure_channel_live(s, &mut f.bar, context, node, 0, 0) },
            None
        );
        hw.vaspaces[0].pd_bound = true;
        // A cached context is still in the original RM namespace.
        for (client, device) in [(456, 234), (123, 567), (0, 234), (123, 0), (123, 234)] {
            s.static_info.internal_client = client;
            s.static_info.internal_device = device;
            let found = unsafe { hw.ensure_channel_live(s, &mut f.bar, context, node, 0, 0) };
            assert_eq!(found, ((client, device) == (123, 234)).then_some(0));
        }
        if service {
            assert!(
                unsafe { hw.ensure_channel_live(s, &mut f.bar, context, node, 0, 1) }.is_none()
            );
        }
        assert_eq!(hw.next_rm_handle, next);
        assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), head);
        assert_eq!(crate::host::pool_balance(), held);
    }
    let ch = &hw.channels[0];
    assert!(ch.in_use);
    assert_eq!(ch.ready, enabled);
    assert_eq!(ch.gp_put, u32::from(enabled));
    assert_eq!(f.bar.read32(BELL), if enabled { token } else { 0 });
    if service {
        let expected = [0x5080, channel + 2, channel + 1];
        assert_eq!(owner.calls, &expected[..if fail == 0 { 3 } else { fail }]);
        check_queue_frames(hw);
        assert!(ch.gpfifo_dma.is_none());
        let gp = hw.queue_mapping(0).unwrap();
        assert_eq!(
            (
                gp.size(),
                ch.fence_pb_va == ch.gpfifo_va + 131072,
                queue_pages(hw)
            ),
            (176128, true, 43)
        );
        assert!(ch.fence_pb_dma.is_none() && ch.sem_dma.is_none());
        // E30480 initializes the cold queue before the group request.
        // A denied enable retains this view without admitting submissions.
        let bytes = unsafe { core::slice::from_raw_parts(gp.as_ptr(), gp.size()) };
        if asked {
            assert_eq!(&bytes[0x20040..0x20044], &u32::MAX.to_le_bytes());
        }
        assert_eq!(ch.primary_bound(), asked);
        if !enabled {
            assert_eq!(ch.primary_receipt(), None);
            assert_eq!(&bytes[..8], &[0; 8]);
        }
        if enabled {
            let put = unsafe {
                ch.userd_dma
                    .as_ref()
                    .unwrap()
                    .as_ptr()
                    .add(USERD_GP_PUT as usize)
                    .cast::<u32>()
                    .read_volatile()
            };
            assert_eq!(put, 1);
            assert_eq!(
                u64::from_le_bytes(bytes[..8].try_into().unwrap()),
                (16u64 << 40) | (ch.fence_pb_va + 128)
            );
            for (i, w) in [0x20018000u32, 0xcab5, 0x2001a000, 1].iter().enumerate() {
                let at = 0x20080 + i * 4;
                assert_eq!(&bytes[at..at + 4], &w.to_le_bytes());
            }
            // 1418b52d5 runs before the first EDh acquire. The 21-node
            // fixture uses node 16, member 0. The gate isn't a receipt.
            let word = |off| unsafe { table.as_ptr().add(off).cast::<u32>().read_volatile() };
            assert_eq!(word(0x4f0), 0xfeed);
            assert_eq!(word(0x8a0), 0);
            assert_eq!(word(0x640), 0);
            assert_eq!(ch.primary_receipt(), Some(0));
        }
    }
    if let Some((ctx, device)) = adapter {
        let (pad, _) = owner.padding.as_ref().unwrap();
        ctx.check_registered_fill(hw, &mut f.bar, &mut table, pad, device);
        check_queue_frames(hw);
        check_provider(mdl, false);
    }
    let sent = f.bar.read32(NV_PGSP_QUEUE_HEAD_0);
    let mem = unsafe { s.shm_dma.as_ref().unwrap().as_bytes() };
    let commands: std::vec::Vec<_> = (3..sent)
        .map(|i| {
            let off = s.queues.cmdq_entry(i) as usize;
            let (_, rpc, p) = unpack_message_620(&mem[off..off + MSG_PAGE_BYTES], false).unwrap();
            assert_eq!((rpc.function, rpc.sequence), (func::GSP_RM_CONTROL, i));
            let (h, b) = RmControlHeader::decode(p).unwrap();
            (h.object, h.cmd, b)
        })
        .collect();
    let mut expected = if fail == 0 {
        std::vec![(channel, 0xc36f0108, &[0; 4][..])]
    } else {
        std::vec![]
    };
    if asked {
        expected.push((group, 0xa06c0101, &[1, 0, 0][..]));
    }
    assert_eq!(commands, expected);
    assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), count);
    if let Some(case) = release {
        if case == ReleaseCase::Adapter {
            stop_adapter(manager, &mut f, count, group, mdl);
            return;
        }
        retire_copy(hw, &mut f, &mut owner, case, count, service);
        if service {
            check_provider(mdl, false);
        }
        if case == ReleaseCase::Clean {
            if service {
                retire_directory(hw, &mut f, mdl);
            } else {
                // Withdraw the synthetic second user. A retained
                // directory now owns these mappings independently.
                hw.channels[1].in_use = false;
                retire_private_directory(hw, &mut f, 96);
            }
        } else {
            let pinned = crate::host::pool_balance();
            let head = f.bar.read32(NV_PGSP_QUEUE_HEAD_0);
            // Previously a failed service release kept the channel in
            // use but the adapter-wide path then destroyed its page table.
            assert!(!unsafe { HwExecManager::teardown_and_free(manager, None, &mut f.bar) });
            assert_eq!(
                crate::host::pool_balance(),
                pinned,
                "lost owner for {case:?}"
            );
            let held = unsafe { &*manager };
            assert!(held.channels[0].in_use && held.vaspaces[0].in_use);
            if service {
                assert_eq!(queue_pages(held), 43);
                check_provider(mdl, false);
            }
            assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), head);
        }
    }
    // No poller or hardware. No dependency on successful scheduling for ownership.
    unsafe {
        core::ptr::drop_in_place(manager);
        ExFreePoolWithTag(manager.cast(), NVWIN_POOL_TAG);
    }
    if service {
        check_provider(mdl, true);
    }
}

// The service is withdrawn under the manager lock before releasing any
// children (621.01 140e00760). These are fault injections on our delegated
// backend. A response to FREE is not a physical completion observation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReleaseCase {
    Adapter,
    NoSession,
    WrongClient,
    Stop,
    Copy,
    Software,
    Channel,
    Group,
    Clean,
}

fn retire_copy(
    hw: &mut crate::hw_exec::HwExecManager,
    f: &mut Fixture,
    owner: &mut ServiceChildren,
    case: ReleaseCase,
    first: u32,
    service: bool,
) {
    use nv_win_core::gpu::gsp_rpc::{unpack_message_620, FreePayload, RmControlHeader};
    use ReleaseCase::*;
    let context = hw.channels[0].context_handle;
    let channel = owner.parent;
    let group = channel - 1;
    let mut expected = std::vec::Vec::new();
    for step in [Stop, Copy, Channel, Group] {
        if matches!(case, NoSession | WrongClient) {
            break;
        }
        let slot = first + expected.len() as u32;
        let mut body = [0; 64];
        let (function, len) = if step == Stop {
            let h = RmControlHeader::request(123, channel, 0xa06f0112, 1, 0);
            (func::GSP_RM_CONTROL, h.encode(&[0], &mut body).unwrap())
        } else {
            let (parent, object) = match step {
                Copy => (channel, channel + 1),
                Channel => (group, channel),
                Group => (234, group),
                _ => unreachable!(),
            };
            (
                func::FREE,
                FreePayload {
                    client: 123,
                    parent,
                    object,
                    status: 0,
                }
                .encode(&mut body)
                .unwrap(),
            )
        };
        let mut rpc = RpcHeader::request(function, len as u32, slot, 0);
        rpc.rpc_result = if step == case { 0x56 } else { 0 };
        pack_message_620(
            f.page(slot),
            NVDM_TYPE_RM_RPC,
            &rpc,
            &body[..len],
            false,
            None,
        )
        .unwrap();
        expected.push((function, body[..len].to_vec()));
        if step == case || step == Copy && case == Software {
            break;
        }
    }
    if case == Software {
        owner.fail = 4;
    }
    let s = unsafe { &mut *f.session };
    if case == WrongClient {
        s.static_info.internal_client += 1;
    }
    let shared = !service && case == Clean;
    if shared {
        hw.channels[1].in_use = true;
        hw.channels[1].vaspace_idx = 0;
        hw.channels[1].context_handle = 12;
        assert_eq!(queue_pages(hw), 96);
    }
    let before = crate::host::pool_balance();
    let limit = first + expected.len() as u32;
    crate::host::script_reply_tail(Some(limit));
    unsafe {
        hw.destroy_channel(
            (case != NoSession).then_some(&mut *s),
            &mut f.bar,
            if shared { 0 } else { u64::MAX },
            context,
        );
    }
    crate::host::script_reply_tail(None);
    if shared {
        // Only instance, USERD, method buffer and error notifier are
        // unmapped. All 96 private leaves must still have an owner.
        assert!(hw.vaspaces[0].in_use && hw.channels[1].in_use);
        assert_eq!(queue_pages(hw), 96);
        assert_eq!(
            before - crate::host::pool_balance(),
            4,
            "mapped DMA dropped"
        );
    }
    let ch = &hw.channels[0];
    assert!(
        !ch.ready && hw.find_channel(context).is_none(),
        "admission after {case:?}"
    );
    assert!(!ch.primary_bound(), "producer after {case:?}");
    assert_eq!(ch.in_use, case != Clean, "missing owner after {case:?}");
    assert_eq!(ch.userd_dma.is_some(), case != Clean);
    if service {
        assert!(ch.gpfifo_dma.is_none());
        assert!(hw.queue_mapping(0).is_some());
        assert_eq!(queue_pages(hw), 43);
    } else {
        assert_eq!(ch.gpfifo_dma.is_some(), case != Clean);
        assert!(hw.queue_mapping(0).is_none());
    }
    assert_eq!(
        f.bar.read32(NV_PGSP_QUEUE_HEAD_0),
        limit,
        "unexpected release after {case:?}"
    );
    assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), limit);
    let emitted = unsafe { s.shm_dma.as_ref().unwrap().as_bytes() };
    for (n, (func, body)) in expected.iter().enumerate() {
        let slot = first + n as u32;
        let at = s.queues.cmdq_entry(slot) as usize;
        let (_, rpc, payload) =
            unpack_message_620(&emitted[at..at + MSG_PAGE_BYTES], false).unwrap();
        assert_eq!((rpc.sequence, rpc.function), (slot, *func));
        assert_eq!(payload, body);
    }
    let released = service && matches!(case, Software | Channel | Group | Clean);
    assert_eq!(
        owner.calls.iter().filter(|&&h| h == 0xffff).count(),
        usize::from(released)
    );
    if matches!(case, Stop | Copy | Software | Channel | Group | Clean) {
        // An ambiguous failure cannot be retried against a recycled handle.
        unsafe {
            hw.destroy_channel(Some(s), &mut f.bar, u64::MAX, context);
        }
        assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), limit);
        assert_eq!(
            owner.calls.iter().filter(|&&h| h == 0xffff).count(),
            usize::from(released)
        );
    }
}

fn retire_private_directory(hw: &mut crate::hw_exec::HwExecManager, f: &mut Fixture, pages: usize) {
    let held = crate::host::pool_balance();
    let check = |hw: &crate::hw_exec::HwExecManager| {
        assert_eq!(queue_pages(hw), pages);
        assert_eq!(crate::host::pool_balance(), held);
    };
    check(hw);
    release_directory_replies(hw, f, check);
    assert!(hw.vaspaces[0].kmd_gr_pts.iter().all(Option::is_none));
    assert!(crate::host::pool_balance() < held);
}

fn release_directory_replies(
    hw: &mut crate::hw_exec::HwExecManager,
    f: &mut Fixture,
    check: impl Fn(&crate::hw_exec::HwExecManager),
) {
    use nv_win_core::gpu::gsp_rpc::FreePayload;
    let start = f.bar.read32(NV_PGSP_QUEUE_HEAD_0);
    // The retirement mask must protect private and registered mappings alike.
    hw.reclaim_directory(0, 1, Some(unsafe { &mut *f.session }), &mut f.bar);
    assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), start);
    assert!(hw.take_retired_queue().is_none());
    check(hw);
    for (slot, status) in [(start, 0x56), (start + 1, 0)] {
        let mut body = [0; 64];
        let n = FreePayload {
            client: 123,
            parent: 234,
            object: 345,
            status: 0,
        }
        .encode(&mut body)
        .unwrap();
        let mut header = RpcHeader::request(func::FREE, n as u32, slot, 0);
        header.rpc_result = status;
        pack_message_620(
            f.page(slot),
            NVDM_TYPE_RM_RPC,
            &header,
            &body[..n],
            false,
            None,
        )
        .unwrap();
        crate::host::script_reply_tail(Some(slot + 1));
        hw.reclaim_directory(0, 0, Some(unsafe { &mut *f.session }), &mut f.bar);
        crate::host::script_reply_tail(None);
        assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), slot + 1);
        assert_eq!(hw.vaspaces[0].in_use, status != 0);
        if status != 0 {
            check(hw);
            assert!(hw.take_retired_queue().is_none());
        }
    }
}

// The simulated RM owns the directory beyond channel release. A
// retained directory or a failed release must keep all 43 pages pinned.
fn retire_directory(hw: &mut crate::hw_exec::HwExecManager, f: &mut Fixture, mdl: bool) {
    let start = f.bar.read32(NV_PGSP_QUEUE_HEAD_0);
    // A recycled session must never free another client's VA.
    let session = unsafe { &mut *f.session };
    for (client, device) in [(987, 234), (123, 987)] {
        session.static_info.internal_client = client;
        session.static_info.internal_device = device;
        hw.reclaim_directory(0, 0, Some(session), &mut f.bar);
        assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), start, "foreign release");
        check_queue_frames(hw);
    }
    session.static_info.internal_client = 123;
    session.static_info.internal_device = 234;
    release_directory_replies(hw, f, |hw| {
        check_queue_frames(hw);
        check_provider(mdl, false);
    });
    check_provider(mdl, false);
    assert_eq!(queue_pages(hw), 0);
    crate::host::set_irql(2);
    let blocked = hw.take_retired_queue();
    crate::host::set_irql(0);
    assert!(blocked.is_none());
    let retired = hw.take_retired_queue().unwrap();
    assert!(hw.take_retired_queue().is_none());
    check_provider(mdl, false);
    drop(retired);
    check_provider(mdl, true);
}

#[test]
fn registered_release_withdraws_before_freeing_children() {
    use ReleaseCase::*;
    for case in [
        Software,
        NoSession,
        WrongClient,
        Stop,
        Copy,
        Channel,
        Group,
        Clean,
    ] {
        for mdl in [false, true] {
            let before = crate::host::pool_balance();
            copy_attempt(0, 0x400d0007, true, 0, true, Some(case), mdl);
            assert_eq!(crate::host::pool_balance(), before);
        }
    }
}

#[test]
fn grouped_copy_obtains_a_submit_token_before_its_single_schedule() {
    for service in [false, true] {
        copy_enable_attempt(0x56, 0, service, 0, false);
        copy_enable_attempt(0, 0, service, 0, false);
        copy_enable_attempt(0, 0x400d_0007, service, 0, false);
    }
}

#[test]
fn rejected_group_retires_cold_registered_queue_without_publication() {
    for mdl in [false, true] {
        let before = crate::host::pool_balance();
        copy_attempt(0, 0x400d0007, true, 0, false, Some(ReleaseCase::Clean), mdl);
        assert_eq!(crate::host::pool_balance(), before);
    }
}

#[test]
fn service_requires_both_owned_bindings_then_publishes_once() {
    for fail in 1..=3 {
        copy_enable_attempt(0, 0x400d0007, true, fail, false);
    }
    copy_enable_attempt(0, 0x400d0007, true, 0, true);
}

// Script replies through the first rejected token or group enable,
// so no kick is possible. These are the existing port's physical
// channels. Logical GP descriptors do not identify group owners.
fn gr_token_failure(stop: usize, release: Option<usize>) {
    gr_construction(stop, release, None, false);
}

std::thread_local! {
    // Give the manager a BAR1 and a framebuffer length, so `MAIN` takes
    // its video-memory slot instead of system pages.
    static MAIN_IN_VIDEO: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

fn gr_construction(stop: usize, release: Option<usize>, pending: Option<usize>, refusal: bool) {
    use crate::hw_exec::HwExecManager;
    use nv_win_core::gpu::gsp_rpc::{unpack_message_620, RmAllocHeader, RmControlHeader};
    use nv_win_core::rmapi::engines::EngineInventory;
    let mut f = Fixture::new();
    let manager = unsafe { HwExecManager::alloc_uninit() };
    assert!(!manager.is_null());
    let hw = unsafe { &mut *manager };
    let g = hw.next_rm_handle;
    let a = g + 1;
    let b = g + 7;
    let c = g + 9;
    const PROMOTE: u32 = 0x2080_012b;
    const TOKEN: u32 = 0xc36f_0108;
    const ENABLE: u32 = 0xa06c_0101;
    let packets = [
        (0xa06c, g, 234),
        (0xca6f, a, g),
        (PROMOTE, 999, 0),
        (0xcab5, a + 1, a),
        (0xcd40, a + 2, a),
        (0x902d, a + 3, a),
        (0xce97, a + 4, a),
        (0xcec0, a + 5, a),
        (PROMOTE, 999, 0),
        (TOKEN, a, 0),
        (0xca6f, b, g),
        (0xcec0, b + 1, b),
        (PROMOTE, 999, 0),
        (TOKEN, b, 0),
        (0xca6f, c, g),
        (0xcec0, c + 1, c),
        (PROMOTE, 999, 0),
        (TOKEN, c, 0),
        (ENABLE, g, 0),
    ];
    let cutoff = pending.unwrap_or_else(|| {
        packets
            .iter()
            .enumerate()
            .filter(|(_, p)| matches!(p.0, TOKEN | ENABLE))
            .nth(stop)
            .unwrap()
            .0
    });
    let packets = &packets[..=cutoff];
    let count = packets.len() as u32;
    for (i, &(op, object, parent)) in packets.iter().enumerate() {
        let mut body = [0; 0x280];
        let (function, len) = if parent != 0 {
            let h = RmAllocHeader {
                client: 123,
                parent,
                object,
                class: op,
                status: if refusal && pending == Some(i) {
                    0x56
                } else {
                    0
                },
                params_size: 0,
            };
            (func::GSP_RM_ALLOC, h.encode(&[], &mut body).unwrap())
        } else {
            let t = (0x4000_0000 | (object - g)).to_le_bytes();
            let p = match op {
                PROMOTE => &[0; 0x230][..],
                TOKEN => &t[..],
                ENABLE => &[1, 0, 0][..],
                _ => unreachable!(),
            };
            let mut h = RmControlHeader::request(123, object, op, p.len() as u32, 0);
            if i + 1 == packets.len() {
                h.status = 0x56;
            }
            (func::GSP_RM_CONTROL, h.encode(p, &mut body).unwrap())
        };
        let mut rpc = RpcHeader::request(function, len as u32, i as u32, 0);
        rpc.rpc_result = if !refusal && pending == Some(i) {
            0x56
        } else {
            0
        };
        pack_message_620(
            f.page(i as u32),
            NVDM_TYPE_RM_RPC,
            &rpc,
            &body[..len],
            false,
            None,
        )
        .unwrap();
    }
    f.bar.write32(NV_PGSP_QUEUE_TAIL_0, count);
    let s = unsafe { &mut *f.session };
    s.static_info.internal_client = 123;
    s.static_info.internal_device = 234;
    s.static_info.internal_subdevice = 999;
    s.ready = true;
    let mut inventory = EngineInventory::from_compact_mask([0x6202, 0]).unwrap();
    inventory.discover_associations(|_, p| {
        if p[8] == 0 {
            p[12] = 1;
            p[16] = 9;
        }
        Ok(NvStatus::OK)
    });
    s.r620_engines = Some(inventory);
    bound_directory(&mut hw.vaspaces[0], 345);
    hw.vaspaces[0].kmd_pd0_dma = Some(private_pd0());
    hw.gr_global.queried = true;
    // Cross a table boundary with MAIN and leave a 64 KiB alignment
    // gap before PATCH. Check every word, including that gap.
    hw.gr_global.main_size = 0x201000;
    hw.gr_global.patch_size = 4096;
    let video = MAIN_IN_VIDEO.get();
    if video {
        hw.fb_cpu = (0x60_0000_0000, 0x8_0000_0000);
        s.static_info.fb_length = 0x7_f000_0000;
    }
    let result = unsafe { hw.ensure_channel_live(s, &mut f.bar, 11, 0, 0, 9) };
    for (table, index) in [(32, 0), (33, 512)] {
        let pt = hw.vaspaces[0].kmd_gr_pts[table].as_ref().unwrap();
        for (i, bytes) in unsafe { pt.as_bytes() }
            .as_chunks::<8>()
            .0
            .iter()
            .enumerate()
        {
            let expected = match index + i {
                page @ 0..=512 if video => 0x7_8c00_0691 + page as u64 * 4096,
                page @ 0..=512 => 0x1695 + page as u64 * 4096,
                528 => 0x1695,
                _ => 0,
            };
            assert_eq!(u64::from_le_bytes(*bytes), expected);
        }
    }
    let sent = f.bar.read32(NV_PGSP_QUEUE_HEAD_0);
    let mem = unsafe { s.shm_dma.as_ref().unwrap().as_bytes() };
    let mut observed = std::vec::Vec::new();
    for i in 0..sent {
        let off = s.queues.cmdq_entry(i) as usize;
        let (_, rpc, p) = unpack_message_620(&mem[off..off + MSG_PAGE_BYTES], false).unwrap();
        assert_eq!(rpc.sequence, i);
        observed.push(match rpc.function {
            func::GSP_RM_ALLOC => {
                let (h, _) = RmAllocHeader::decode(p).unwrap();
                (h.class, h.object, h.parent)
            }
            func::GSP_RM_CONTROL => {
                let (h, params) = RmControlHeader::decode(p).unwrap();
                if i == 2 {
                    // First entry of the initializing promotion: MAIN,
                    // not mapped, with its memory type.
                    let (pa, attr) = if video {
                        (0x7_8c00_0000u64, 4)
                    } else {
                        (0x1000, 5)
                    };
                    assert_eq!(&params[0x30..0x38], &pa.to_le_bytes());
                    assert_eq!(&params[0x40..0x48], &0x201000u64.to_le_bytes());
                    assert_eq!(params[0x48..0x50], [attr, 0, 0, 0, 0, 0, 1, 1]);
                }
                (h.cmd, h.object, 0)
            }
            other => (other, 0, 0),
        });
    }
    assert_eq!(observed, packets);
    assert_eq!(result, None);
    assert!(hw.find_channel(11).is_none());
    assert!(hw.channels[0].in_use && !hw.channels[0].ready);
    let ch = &hw.channels[0];
    if let Some(at) = pending {
        assert_eq!(ch.tsg_handle, g);
        assert_eq!(ch.chan_handle, a);
        assert!(ch.instance_dma.is_some() && ch.gpfifo_dma.is_some());
        assert_eq!(ch.main_ctx_dma.is_some(), !video);
        for (index, retained) in [
            (3, ch.copy_handle),
            (4, ch.i2m_handle),
            (5, ch.twod_handle),
            (6, ch.gr3d_handle),
            (7, ch.compute_handle),
        ] {
            assert_eq!(retained, if at >= index { packets[index].1 } else { 0 });
        }
        for (index, slot) in [(10, nv_win_core::wddm_state::GP_PRODUCER), (14, 2)] {
            let sib = &ch.siblings[slot];
            assert_eq!(
                sib.chan_handle,
                if at > index || at == index && !refusal {
                    packets[index].1
                } else {
                    0
                }
            );
            assert_eq!(
                sib.compute_handle,
                if at > index { packets[index + 1].1 } else { 0 }
            );
            assert_eq!(
                sib.instance_dma.is_some(),
                at > index || at == index && !refusal
            );
            assert_eq!(sib.gpfifo_dma.is_some(), at >= index);
            assert!(!sib.ready);
        }
        assert!(unsafe { hw.ensure_channel_live(s, &mut f.bar, 11, 0, 0, 9) }.is_none());
        if refusal {
            let members = if at == 10 { 1 } else { 2 };
            assert_eq!(queue_pages(hw), 96 + 514 + 25 * members);
            let rejected = &hw.channels[0].siblings[if at == 10 {
                nv_win_core::wddm_state::GP_PRODUCER
            } else {
                2
            }];
            assert!(rejected.fence_pb_dma.is_some() && rejected.sem_dma.is_some());
        } else if packets[at].2 != 0 {
            unsafe { hw.destroy_channel(Some(s), &mut f.bar, 0, 11) };
        }
        assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), count);
        assert!(hw.channels[0].in_use && hw.vaspaces[0].in_use);
        unsafe {
            core::ptr::drop_in_place(manager);
            ExFreePoolWithTag(manager.cast(), NVWIN_POOL_TAG);
        }
        return;
    }
    assert_eq!(ch.gp_put, 0);
    assert_eq!(ch.num_siblings, stop.saturating_sub(1) as u8);
    assert_eq!(ch.work_submit_token != 0, stop > 0);
    for (i, slot) in [nv_win_core::wddm_state::GP_PRODUCER, 2]
        .iter()
        .copied()
        .enumerate()
    {
        let sib = &ch.siblings[slot];
        assert_eq!(sib.chan_handle != 0, stop > i);
        assert_eq!(sib.gpfifo_dma.is_some(), stop > i);
        assert_eq!(sib.work_submit_token != 0, stop > i + 1);
        assert!(!sib.ready);
        assert_eq!(sib.gp_put, 0);
    }
    assert_eq!(
        unsafe { hw.ensure_channel_live(s, &mut f.bar, 11, 0, 0, 9) },
        None
    );
    assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), sent);
    assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), count);
    if let Some(fail) = release {
        gr_release(hw, &mut f, g, count, fail);
    }
    unsafe {
        core::ptr::drop_in_place(manager);
        ExFreePoolWithTag(manager.cast(), NVWIN_POOL_TAG);
    }
}

#[test]
fn incomplete_gr_objects_and_members_keep_their_ancestry() {
    for at in [3, 4, 5, 6, 7, 10, 11, 14, 15] {
        gr_construction(0, None, Some(at), false);
    }
}

#[test]
fn failed_promotion_retains_backing_before_any_rollback() {
    for at in [2, 8, 12, 16] {
        gr_construction(0, None, Some(at), false);
    }
}

// 621.47 141923bb0 keeps MAIN in the local video-memory segment. The
// promotion states that type (host 140465c3a, firmware 13839c8) and the
// mapping uses the video aperture.
#[test]
fn main_context_image_takes_a_video_memory_slot_when_bar1_reaches_it() {
    MAIN_IN_VIDEO.set(true);
    gr_token_failure(3, None);
    gr_construction(0, None, Some(8), false);
    MAIN_IN_VIDEO.set(false);
}

#[test]
fn gr_construction_orders_member_tokens() {
    for stop in 0..4 {
        gr_token_failure(stop, None);
    }
}

#[test]
fn denied_group_member_retains_its_already_mapped_private_buffers() {
    for at in [10, 14] {
        let before = crate::host::pool_balance();
        gr_construction(0, None, Some(at), true);
        assert_eq!(crate::host::pool_balance(), before);
    }
}

// 621.01 1402fa195, 1402fe277 and 1402e3e24. Both release wrappers
// preserve the same header result. P+0c is read for a diagnostic only.
#[test]
fn release_uses_the_provider_result_independent_of_the_diagnostic_word() {
    use nv_win_core::gpu::gsp_rpc::{FreePayload, FREE_PAYLOAD_BYTES};
    for (raw, returned) in [
        (0, 0),
        (0x56, 0x56),
        (0xfeffffff, 0xfeffffff),
        (0xff000000, 0xffff),
        (0xff100009, 0xff100009),
        (0xffffffff, 0xffff),
    ] {
        for diagnostic in [None, Some(0), Some(0x40), Some(0x56)] {
            let mut f = Fixture::new();
            let mut bytes = [0; FREE_PAYLOAD_BYTES];
            let len = diagnostic.map_or(0, |status| {
                FreePayload {
                    client: 1,
                    parent: 2,
                    object: 3,
                    status,
                }
                .encode(&mut bytes)
                .unwrap()
            });
            let mut rpc = RpcHeader::request(func::FREE, len as u32, 0, 0);
            rpc.rpc_result = raw;
            pack_message_620(
                f.page(0),
                NVDM_TYPE_RM_RPC,
                &rpc,
                &bytes[..len],
                false,
                None,
            )
            .unwrap();
            f.bar.write32(NV_PGSP_QUEUE_TAIL_0, 1);
            let s = unsafe { &mut *f.session };
            s.ready = true;
            assert_eq!(
                s.forward_rm_free_live(&mut f.bar, 1, 2, 3),
                Ok(NvStatus(returned)),
                "provider {raw:x}, diagnostic {diagnostic:?}"
            );
            assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), 1);
        }
    }
}

#[test]
fn delegated_channel_with_no_session_keeps_siblings_and_dma() {
    use crate::hw_exec::HwExecManager;
    let initial = crate::host::pool_balance();
    let manager = unsafe { HwExecManager::alloc_uninit() };
    let hw = unsafe { &mut *manager };
    let mut bar = MappedBar0::unmapped();
    hw.vaspaces[0].in_use = true;
    let ch = &mut hw.channels[0];
    ch.in_use = true;
    ch.ready = true;
    ch.context_handle = 12;
    ch.chan_handle = 73;
    ch.tsg_handle = 72;
    ch.num_siblings = 1;
    ch.siblings[0].chan_handle = 74;
    ch.siblings[0].sem_dma = unsafe { DmaAllocation::alloc_coherent(4096, DEFAULT_DMA_MAX_PHYS) };
    ch.userd_dma = unsafe { DmaAllocation::alloc_coherent(4096, DEFAULT_DMA_MAX_PHYS) };
    assert_eq!(crate::host::pool_balance(), initial + 3);
    unsafe { hw.destroy_channel(None, &mut bar, 0, 12) };
    let ch = &hw.channels[0];
    assert!(ch.in_use && !ch.ready);
    assert_eq!(ch.siblings[0].chan_handle, 74);
    assert!(ch.siblings[0].sem_dma.is_some() && ch.userd_dma.is_some());
    assert!(hw.vaspaces[0].in_use);
    assert_eq!(crate::host::pool_balance(), initial + 3);
    // Discard this artificial tree only at fixture shutdown.
    unsafe {
        core::ptr::drop_in_place(manager);
        ExFreePoolWithTag(manager.cast(), NVWIN_POOL_TAG);
    }
    assert_eq!(crate::host::pool_balance(), initial);
}

#[test]
fn delegated_release_rejects_ambiguous_replies_and_preserves_parents() {
    use ReleaseCase::*;
    for case in [Stop, Copy, Channel, Group, NoSession, WrongClient, Clean] {
        let before = crate::host::pool_balance();
        copy_attempt(0, 0x400d0007, false, 0, true, Some(case), false);
        assert_eq!(crate::host::pool_balance(), before);
    }
}

// Start from the real allocation path with two member channels. No
// successful scheduling or simulated hardware retirement is required.
// This is the port's delegated transport, distinct from local RM.
fn gr_release(
    hw: &mut crate::hw_exec::HwExecManager,
    f: &mut Fixture,
    group: u32,
    first: u32,
    fail: usize,
) {
    use nv_win_core::gpu::gsp_rpc::{unpack_message_620, FreePayload, RmControlHeader};
    let a = group + 1;
    let b = group + 7;
    let c = group + 9;
    // Siblings are stored by engine slot, 2 before 31. The STOPs
    // precede eviction, channel children, channel and group release.
    let mut script = std::vec::Vec::new();
    for channel in [c, b, a] {
        let mut buf = [0; 64];
        let n = RmControlHeader::request(123, channel, 0xa06f0112, 1, 0)
            .encode(&[0], &mut buf)
            .unwrap();
        script.push((func::GSP_RM_CONTROL, buf[..n].to_vec()));
    }
    let eviction = [1u32, 123, 0, 123, a].map(u32::to_le_bytes);
    let mut buf = [0; 64];
    let n = RmControlHeader::request(123, 999, 0x2080012c, 20, 0)
        .encode(eviction.as_flattened(), &mut buf)
        .unwrap();
    script.push((func::GSP_RM_CONTROL, buf[..n].to_vec()));
    for (parent, object) in [
        (a, a + 5),
        (a, a + 4),
        (a, a + 2),
        (a, a + 3),
        (a, a + 1),
        (group, a),
        (c, c + 1),
        (group, c),
        (b, b + 1),
        (group, b),
        (234, group),
    ] {
        let n = FreePayload {
            client: 123,
            parent,
            object,
            status: 0,
        }
        .encode(&mut buf)
        .unwrap();
        script.push((func::FREE, buf[..n].to_vec()));
    }
    assert_eq!(script.len(), 15);
    let expected = (fail + 1).min(script.len());
    let limit = first + expected as u32;
    for (i, (func, payload)) in script.iter().take(expected).enumerate() {
        let seq = first + i as u32;
        let mut rpc = RpcHeader::request(*func, payload.len() as u32, seq, 0);
        rpc.rpc_result = if i == fail { 0x56 } else { 0 };
        pack_message_620(f.page(seq), NVDM_TYPE_RM_RPC, &rpc, payload, false, None).unwrap();
    }
    let before = crate::host::pool_balance();
    let s = unsafe { &mut *f.session };
    crate::host::script_reply_tail(Some(limit));
    unsafe { hw.destroy_channel(Some(s), &mut f.bar, u64::MAX, 11) };
    crate::host::script_reply_tail(None);
    assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), limit, "release {fail}");
    assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), limit);
    let bytes = unsafe { s.shm_dma.as_ref().unwrap().as_bytes() };
    for (i, (func, body)) in script.iter().take(expected).enumerate() {
        let seq = first + i as u32;
        let off = s.queues.cmdq_entry(seq) as usize;
        let (_, rpc, payload) =
            unpack_message_620(&bytes[off..off + MSG_PAGE_BYTES], false).unwrap();
        assert_eq!((rpc.sequence, rpc.function), (seq, *func), "index {i}");
        assert_eq!(payload, body, "index {i}");
    }
    let held = fail < script.len();
    assert_eq!(hw.channels[0].in_use, held);
    assert_eq!(hw.channels[0].userd_dma.is_some(), held);
    assert!(hw.find_channel(11).is_none());
    assert!(hw.vaspaces[0].in_use);
    if held {
        assert_eq!(crate::host::pool_balance(), before);
        unsafe { hw.destroy_channel(Some(s), &mut f.bar, u64::MAX, 11) };
        assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), limit);
        assert_eq!(crate::host::pool_balance(), before);
    } else {
        // Primary loses four unaliased allocations, each member
        // loses three. Keep both sets of queue pages and MAIN/PATCH.
        assert_eq!(before - crate::host::pool_balance(), 4 + 2 * 3);
        retire_private_directory(hw, f, 96 + 514 + 2 * 25);
    }
}

#[test]
fn grouped_release_checks_every_member_control_and_free_reply() {
    let before = crate::host::pool_balance();
    for fail in 0..=15 {
        gr_token_failure(3, Some(fail));
        assert_eq!(crate::host::pool_balance(), before);
    }
}

#[test]
fn directory_refuses_foreign_rm_owner() {
    copy_attempt(
        0,
        0x400d0007,
        true,
        0,
        true,
        Some(ReleaseCase::Clean),
        false,
    );
}

#[test]
fn lost_directory_reply_does_not_allow_a_duplicate_free() {
    use crate::hw_exec::HwExecManager;
    let mut f = Fixture::new();
    let s = unsafe { &mut *f.session };
    s.static_info.internal_client = 123;
    s.static_info.internal_device = 234;
    s.ready = true;
    let before = crate::host::pool_balance();
    let manager = unsafe { HwExecManager::alloc_uninit() };
    let hw = unsafe { &mut *manager };
    bound_directory(&mut hw.vaspaces[0], 345);
    hw.vaspaces[0].kmd_pd0_dma = Some(private_pd0());
    // The command is published, but there is no reply.
    for _ in 0..2 {
        hw.reclaim_directory(0, 0, Some(s), &mut f.bar);
        assert!(hw.vaspaces[0].in_use);
        assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), 1);
        assert_eq!(crate::host::pool_balance(), before + 2);
    }
    assert!(!unsafe { HwExecManager::teardown_and_free(manager, Some(s), &mut f.bar) });
    assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), 1);
    unsafe {
        core::ptr::drop_in_place(manager);
        ExFreePoolWithTag(manager.cast(), NVWIN_POOL_TAG);
    }
    assert_eq!(crate::host::pool_balance(), before);
}

// Use the adapter-wide path without a prior DestroyContext. Reject
// directory release once. Only its owner may be retried after rejection.
fn stop_adapter(
    manager: *mut crate::hw_exec::HwExecManager,
    f: &mut Fixture,
    first: u32,
    group: u32,
    mdl: bool,
) {
    use crate::hw_exec::HwExecManager;
    use nv_win_core::gpu::gsp_rpc::{unpack_message_620, FreePayload, RmControlHeader};
    let channel = group + 1;
    let mut script = std::vec::Vec::new();
    let mut buf = [0; 64];
    let n = RmControlHeader::request(123, channel, 0xa06f0112, 1, 0)
        .encode(&[0], &mut buf)
        .unwrap();
    script.push((func::GSP_RM_CONTROL, buf[..n].to_vec()));
    for (parent, object) in [
        (channel, channel + 1),
        (group, channel),
        (234, group),
        (234, 345),
        (234, 345),
    ] {
        let n = FreePayload {
            client: 123,
            parent,
            object,
            status: 0,
        }
        .encode(&mut buf)
        .unwrap();
        script.push((func::FREE, buf[..n].to_vec()));
    }
    for (i, (function, body)) in script.iter().enumerate() {
        let slot = first + i as u32;
        let mut rpc = RpcHeader::request(*function, body.len() as u32, slot, 0);
        rpc.rpc_result = if i == 4 { 0x56 } else { 0 };
        pack_message_620(f.page(slot), NVDM_TYPE_RM_RPC, &rpc, body, false, None).unwrap();
    }
    let s = unsafe { &mut *f.session };
    for (count, freed) in [(5, false), (6, true)] {
        crate::host::script_reply_tail(Some(first + count));
        let result = unsafe { HwExecManager::teardown_and_free(manager, Some(s), &mut f.bar) };
        crate::host::script_reply_tail(None);
        assert_eq!(result, freed);
        assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), first + count);
        assert_eq!(f.bar.read32(NV_PGSP_MSGQ_TAIL_0), first + count);
        check_provider(mdl, freed);
        if !freed {
            let held = unsafe { &*manager };
            assert!(!held.channels[0].in_use);
            assert!(held.vaspaces[0].in_use);
            check_queue_frames(held);
        }
    }
    let bytes = unsafe { s.shm_dma.as_ref().unwrap().as_bytes() };
    for (i, (func, body)) in script.iter().enumerate() {
        let seq = first + i as u32;
        let off = s.queues.cmdq_entry(seq) as usize;
        let (_, rpc, payload) =
            unpack_message_620(&bytes[off..off + MSG_PAGE_BYTES], false).unwrap();
        assert_eq!((rpc.sequence, rpc.function), (seq, *func));
        assert_eq!(payload, body);
    }
}

#[test]
fn adapter_stop_retries_only_rejected_directory_after_service_release() {
    let before = crate::host::pool_balance();
    for mdl in [false, true] {
        copy_attempt(
            0,
            0x400d0007,
            true,
            0,
            true,
            Some(ReleaseCase::Adapter),
            mdl,
        );
        assert_eq!(crate::host::pool_balance(), before);
    }
}

#[test]
fn initial_directory_requires_both_rm_owners_before_reserving_pages() {
    use crate::hw_exec::HwExecManager;
    use nv_win_core::mmu::Aperture;

    let check = |(client, device)| {
        let mut f = Fixture::new();
        let manager = unsafe { HwExecManager::alloc_uninit() };
        assert!(!manager.is_null());
        let hw = unsafe { &mut *manager };
        let handle = hw.next_rm_handle;
        let s = unsafe { &mut *f.session };
        s.static_info.internal_client = client;
        s.static_info.internal_device = device;
        s.ready = true;
        let result =
            unsafe { hw.bind_vaspace_live(s, &mut f.bar, 0x1234000, 0, Aperture::SystemCoherent) };
        let observed = (
            result,
            hw.next_rm_handle.wrapping_sub(handle),
            f.bar.read32(NV_PGSP_QUEUE_HEAD_0),
            hw.vaspaces.iter().any(|v| v.in_use || v.pd4_dma.is_some()),
        );
        unsafe {
            core::ptr::drop_in_place(manager);
            ExFreePoolWithTag(manager.cast(), NVWIN_POOL_TAG);
        }
        observed
    };
    let observations = [(123, 0), (0, 234), (0, 0)].map(check);
    assert_eq!(observations, [(None, 0, 0, false); 3]);
}

#[test]
fn unresolved_directory_allocation_blocks_reuse_and_a_second_request() {
    use crate::hw_exec::HwExecManager;
    use nv_win_core::{
        gpu::gsp_rpc::{RmAllocHeader, RM_ALLOC_HEADER_BYTES},
        mmu::Aperture,
    };
    for fault in [
        Construction::OuterError,
        Construction::Invalid,
        Construction::WrongOwner(1),
        Construction::Lost,
    ] {
        let mut f = Fixture::new();
        let manager = unsafe { HwExecManager::alloc_uninit() };
        assert!(!manager.is_null());
        let hw = unsafe { &mut *manager };
        let handle = hw.next_rm_handle;
        if fault != Construction::Lost {
            let mut bytes = [0u8; RM_ALLOC_HEADER_BYTES];
            RmAllocHeader {
                client: 123,
                parent: if fault == Construction::WrongOwner(1) {
                    567
                } else {
                    234
                },
                object: handle,
                class: 0x90f1,
                status: 0x56,
                params_size: 0,
            }
            .encode(&[], &mut bytes)
            .unwrap();
            let len = bytes.len() - usize::from(fault == Construction::Invalid);
            let mut rpc = RpcHeader::request(func::GSP_RM_ALLOC, len as u32, 0, 0);
            rpc.rpc_result = if fault == Construction::OuterError {
                0x56
            } else {
                0
            };
            pack_message_620(
                f.page(0),
                NVDM_TYPE_RM_RPC,
                &rpc,
                &bytes[..len],
                false,
                None,
            )
            .unwrap();
            f.bar.write32(NV_PGSP_QUEUE_TAIL_0, 1);
        }
        let s = unsafe { &mut *f.session };
        s.static_info.internal_client = 123;
        s.static_info.internal_device = 234;
        s.ready = true;
        for _ in 0..2 {
            assert_eq!(
                unsafe {
                    hw.bind_vaspace_live(s, &mut f.bar, 0x1234000, 0, Aperture::SystemCoherent)
                },
                None
            );
            let va = &hw.vaspaces[0];
            assert!(va.in_use && !va.pd_bound && va.pd4_dma.is_some());
            assert_eq!(va.gsp_vaspace_handle, handle, "{fault:?}");
            assert_eq!(hw.next_rm_handle, handle + 1);
            assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), 1);
        }
        // The pending handle still has a number, but must never have a
        // surface attached until a confirmed allocation owns it.
        s.r620_engines = Some(
            nv_win_core::rmapi::engines::EngineInventory::from_compact_mask([0x6202, 0]).unwrap(),
        );
        let mut owner = ServiceChildren::default();
        let mut table =
            unsafe { DmaAllocation::alloc_coherent(65536, DEFAULT_DMA_MAX_PHYS) }.unwrap();
        let view = paging_view(s, &mut owner, cold_scheduler(&mut table));
        hw.physical = crate::dma::physical::tests::provider();
        let kind = nv_win_core::wddm_state::PagingQueueKind::from_policy(true, false);
        assert_eq!(
            unsafe { hw.install_paging_surface(0, 123, 234, view, kind) },
            Err(nv_win_core::scheduler::copy::primary::Failure::Ownership)
        );
        crate::dma::physical::tests::expect("");
        assert!(!unsafe { HwExecManager::teardown_and_free(manager, Some(s), &mut f.bar) });
        assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), 1);
        unsafe {
            core::ptr::drop_in_place(manager);
            ExFreePoolWithTag(manager.cast(), NVWIN_POOL_TAG);
        }
    }
}

// The two primary extents live in different 2 MiB leaf tables. A late
// table fault must not publish even one reference to temporary storage.
#[test]
fn private_queue_mapping_is_all_or_nothing() {
    use crate::hw_exec::HwExecManager;
    let mut f = Fixture::new();
    let s = unsafe { &mut *f.session };
    s.static_info.internal_client = 123;
    s.static_info.internal_device = 234;
    s.ready = true;
    let before = crate::host::pool_balance();
    // Four unaliased allocations, three mapped, the reservation and
    // both leaf tables. Also reject a collision at the final entry.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Fault {
        Allocation(usize),
        Leaf,
        ForeignParent,
        WrongParent,
    }
    use Fault::*;
    for fault in (1..=10)
        .map(Allocation)
        .chain([Leaf, ForeignParent, WrongParent])
    {
        let manager = unsafe { HwExecManager::alloc_uninit() };
        assert!(!manager.is_null());
        let hw = unsafe { &mut *manager };
        let va = &mut hw.vaspaces[0];
        bound_directory(va, 345);
        va.kmd_pd0_dma = Some(private_pd0());
        let first = hw.next_rm_handle;
        if fault == Leaf {
            // Occupied semaphore, the last page of the last extent.
            let mut pt =
                unsafe { DmaAllocation::alloc_coherent(4096, DEFAULT_DMA_MAX_PHYS) }.unwrap();
            unsafe {
                pt.as_mut_ptr()
                    .cast::<u64>()
                    .add(31)
                    .write_volatile(0x777001)
            };
            va.kmd_gr_pts[252] = Some(pt);
            set_parent(hw, 252, [0x10, 0x101c]);
        } else if matches!(fault, ForeignParent | WrongParent) {
            // The directory can already refer to another leaf table.
            // Never replace a descriptor we did not allocate.
            if fault == WrongParent {
                va.kmd_gr_pts[252] =
                    unsafe { DmaAllocation::alloc_coherent(4096, DEFAULT_DMA_MAX_PHYS) };
            }
            set_parent(hw, 252, [0x10, 0x55501c]);
        } else if let Allocation(n) = fault {
            crate::host::fail_allocation(n);
        }
        let result = unsafe { hw.ensure_channel_live(s, &mut f.bar, 11, 0, 0, 0) };
        crate::host::fail_allocation(0);
        assert!(result.is_none());
        assert_eq!(
            queue_pages(hw),
            usize::from(fault == Leaf),
            "fault {fault:?}"
        );
        assert_eq!(hw.next_rm_handle, first);
        assert!(hw.channels.iter().all(|ch| !ch.in_use));
        assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), 0);
        if matches!(fault, ForeignParent | WrongParent) {
            let pd = hw.vaspaces[0].kmd_pd0_dma.as_ref().unwrap();
            assert_eq!(
                unsafe { pd.as_ptr().cast::<u64>().add(2 * 252 + 1).read_volatile() },
                0x55501c
            );
        }
        if fault == Leaf {
            let leaf = hw.vaspaces[0].kmd_gr_pts[252].as_ref().unwrap();
            assert_eq!(
                unsafe { leaf.as_ptr().cast::<u64>().add(31).read_volatile() },
                0x777001
            );
        }
        unsafe {
            core::ptr::drop_in_place(manager);
            ExFreePoolWithTag(manager.cast(), NVWIN_POOL_TAG);
        }
        assert_eq!(crate::host::pool_balance(), before);
    }
}

#[test]
fn shared_directory_keeps_private_queue_backing_through_release() {
    let before = crate::host::pool_balance();
    copy_attempt(0x56, 0, false, 0, false, Some(ReleaseCase::Clean), false);
    assert_eq!(crate::host::pool_balance(), before);
}

// A confirmed refusal can recycle the RM slot immediately. Its private
// translations and backing still belong to the original directory.
#[test]
fn private_aliases_follow_the_directory_across_channel_slot_reuse() {
    use crate::hw_exec::HwExecManager;

    let mut f = Fixture::new();
    let s = unsafe { &mut *f.session };
    s.static_info.internal_client = 123;
    s.static_info.internal_device = 234;
    s.ready = true;
    let before = crate::host::pool_balance();
    let manager = unsafe { HwExecManager::alloc_uninit() };
    assert!(!manager.is_null());
    let hw = unsafe { &mut *manager };
    let empty = crate::host::pool_balance();
    for (vi, slot) in [(0, 0), (0, 1), (1, 0), (0, 2), (0, 0)] {
        let va = &mut hw.vaspaces[vi];
        if !va.in_use {
            bound_directory(va, 345 + vi as u32);
            va.kmd_pd0_dma = Some(private_pd0());
        }
        refuse_private_group(hw, &mut f, vi);
        assert!(hw.channels.iter().all(|ch| !ch.in_use));
        let va = &hw.vaspaces[vi];
        for (table, width) in [(192, 64), (252, 32)] {
            let pt = va.kmd_gr_pts[table].as_ref().unwrap();
            for (i, word) in unsafe { pt.as_bytes() }
                .as_chunks::<8>()
                .0
                .iter()
                .enumerate()
            {
                // Each mock DMA begins at 1000h. The final tracking
                // page is a separate allocation after 31 PB pages.
                let expected = if i >= (slot + 1) * width {
                    0
                } else if width == 32 && i % width == 31 {
                    0x168d
                } else {
                    0x168d + (i % width) as u64 * 4096
                };
                assert_eq!(u64::from_le_bytes(*word), expected);
            }
        }
        if slot == 2 {
            retire_private_directory(hw, &mut f, 3 * 96);
            assert!(hw.vaspaces[1].in_use);
            assert!(hw.vaspaces[1].kmd_gr_pts[192].is_some());
            // The untouched second directory owns PD0, two tables,
            // three mapped allocations and one reservation.
            assert_eq!(crate::host::pool_balance(), empty + 7);
        }
    }
    unsafe {
        core::ptr::drop_in_place(manager);
        ExFreePoolWithTag(manager.cast(), NVWIN_POOL_TAG);
    }
    assert_eq!(crate::host::pool_balance(), before);
}

fn refuse_private_group(hw: &mut crate::hw_exec::HwExecManager, f: &mut Fixture, vi: usize) {
    use nv_win_core::gpu::gsp_rpc::{RmAllocHeader, RM_ALLOC_HEADER_BYTES};
    let seq = f.bar.read32(NV_PGSP_QUEUE_HEAD_0);
    // The mocked firmware has consumed every earlier command.
    f.bar.write32(NV_PGSP_CMDQ_TAIL_0, seq);
    let mut body = [0; RM_ALLOC_HEADER_BYTES];
    RmAllocHeader {
        client: 123,
        parent: 234,
        object: hw.next_rm_handle,
        class: 0xa06c,
        status: 0x56,
        params_size: 0,
    }
    .encode(&[], &mut body)
    .unwrap();
    let mut rpc = RpcHeader::request(func::GSP_RM_ALLOC, body.len() as u32, seq, 0);
    rpc.rpc_result = 0;
    pack_message_620(f.page(seq), NVDM_TYPE_RM_RPC, &rpc, &body, false, None).unwrap();
    f.bar.write32(NV_PGSP_QUEUE_TAIL_0, seq + 1);
    let result = unsafe { hw.ensure_channel_live(&mut *f.session, &mut f.bar, 11, 0, vi, 0) };
    assert!(result.is_none());

    assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), seq + 1);
}

// A published mapping outlives even an explicitly rejected group.
// Exercise the last slot of the last leaf, a wrapped command queue,
// and the no-space path while another context still owns the directory.
#[test]
fn private_directory_churn_with_a_peer_and_delayed_retirement() {
    use crate::hw_exec::{HwExecManager, MAX_HW_CHANNELS};
    let mut f = Fixture::new();
    let s = unsafe { &mut *f.session };
    s.static_info.internal_client = 123;
    s.static_info.internal_device = 234;
    s.ready = true;
    let before = crate::host::pool_balance();
    let manager = unsafe { HwExecManager::alloc_uninit() };
    assert!(!manager.is_null());
    let hw = unsafe { &mut *manager };
    let empty = crate::host::pool_balance();
    let va = &mut hw.vaspaces[0];
    bound_directory(va, 345);
    va.kmd_pd0_dma = Some(private_pd0());
    let peer = MAX_HW_CHANNELS - 1;
    hw.channels[peer].in_use = true;
    hw.channels[peer].vaspace_idx = 0;
    hw.channels[peer].context_handle = 12;
    for count in 1..=peer {
        refuse_private_group(hw, &mut f, 0);
        assert_eq!(queue_pages(hw), count * 96);
        assert!(hw.channels[peer].in_use);
        assert!(hw.channels[..peer].iter().all(|c| !c.in_use));
    }
    for count in [peer, MAX_HW_CHANNELS] {
        let held = crate::host::pool_balance();
        let handle = hw.next_rm_handle;
        let head = f.bar.read32(NV_PGSP_QUEUE_HEAD_0);
        f.bar.write32(NV_PGSP_CMDQ_TAIL_0, head);
        let result = unsafe { hw.ensure_channel_live(&mut *f.session, &mut f.bar, 11, 0, 0, 0) };
        assert!(result.is_none());
        if count == peer {
            hw.reclaim_directory(0, 0, Some(unsafe { &mut *f.session }), &mut f.bar);
            assert!(hw.channels[peer].in_use);
        }
        assert_eq!(queue_pages(hw), count * 96);
        assert_eq!(crate::host::pool_balance(), held);
        assert_eq!(hw.next_rm_handle, handle);
        assert_eq!(f.bar.read32(NV_PGSP_QUEUE_HEAD_0), head);
        if count == peer {
            hw.channels[peer].in_use = false;
            refuse_private_group(hw, &mut f, 0);
        }
    }
    // PD0, eight GP leaves, four fence leaves, three DMA allocations
    // plus a reservation for each published slot.
    assert_eq!(
        crate::host::pool_balance(),
        empty + 13 + 4 * MAX_HW_CHANNELS as isize
    );
    retire_private_directory(hw, &mut f, MAX_HW_CHANNELS * 96);
    assert_eq!(crate::host::pool_balance(), empty);
    unsafe {
        core::ptr::drop_in_place(manager);
        ExFreePoolWithTag(manager.cast(), NVWIN_POOL_TAG);
    }
    assert_eq!(crate::host::pool_balance(), before);
}
