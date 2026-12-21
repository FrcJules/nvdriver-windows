//! Legacy WDDM scheduler state. Each adapter owns one instance per
//! (node, physical engine). The ISR never waits for a DISPATCH_LEVEL lock.
pub mod bind;
pub mod capabilities;
pub mod controller;
pub mod copy;
pub mod dependency;
pub mod dpc;
pub mod geometry;
pub mod hw_queue;
pub mod indexed;
pub mod indices;
pub mod matrix;
pub mod monitored_fence;
pub mod prepare;
pub mod publication;
pub mod push;
pub mod query;
pub mod reset;
pub mod ring;
pub mod schedule;
pub mod semaphore;
pub mod service;
pub mod staging;
pub mod topology;

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// 140e2e95f uses the sign of the subtraction. The separate 140e25810
/// polling path uses an unsigned comparison. Neither accepts equality.
#[derive(Clone, Copy)]
pub enum Observation {
    Synchronized,
    Polled,
}

impl Observation {
    fn newer(self, value: u32, previous: u32) -> bool {
        match self {
            Self::Synchronized => (value.wrapping_sub(previous) as i32) > 0,
            Self::Polled => value > previous,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preempted {
    pub preemption: u32,
    pub completed: u32,
}

// A request and its pending flag must be observed together. Neither zero
// nor any other fence identifier can be reserved for the idle state.
const PENDING: u64 = 1 << 32;
const CLAIMED: u64 = 1 << 62;
const DEFERRED: u64 = 1 << 63;

/// 140e2d4d6..dd (+384c and +3754), 140e2e6c1..cc (+3c2c).
/// Bits 33..61 distinguish publications. Bit 63 holds a queued request.
/// Bit 62 reserves this generation for an acknowledgement while leaving
/// pending visible. A new publisher never waits for the interrupt path.
pub struct Preemption {
    request: AtomicU64,
    acknowledged: AtomicU32,
}

impl Preemption {
    pub const fn new(acknowledged: u32) -> Self {
        Self {
            request: AtomicU64::new(acknowledged as u64),
            acknowledged: AtomicU32::new(acknowledged),
        }
    }

    fn publish(&self, id: u32, flags: u64) -> u64 {
        let next = |old: u64| {
            let generation = ((old >> 33).wrapping_add(1) << 33) & !(CLAIMED | DEFERRED);
            generation | flags | PENDING | u64::from(id)
        };
        next(
            self.request
                .update(Ordering::AcqRel, Ordering::Acquire, next),
        )
    }
    pub fn request(&self, id: u32) {
        self.publish(id, 0);
    }

    /// Publish the requested ID on admission. Defer observation until
    /// this exact instance reaches the front of the adapter queue.
    pub fn defer(&self, id: u32) -> u64 {
        self.publish(id, DEFERRED)
    }

    pub fn activate(&self, ticket: u64) -> bool {
        ticket & (PENDING | DEFERRED | CLAIMED) == (PENDING | DEFERRED)
            && self
                .request
                .compare_exchange(
                    ticket,
                    ticket & !DEFERRED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
    }

    pub fn pending(&self) -> Option<u32> {
        let word = self.request.load(Ordering::Acquire);
        (word & PENDING != 0).then_some(word as u32)
    }

    pub fn acknowledged(&self) -> u32 {
        self.acknowledged.load(Ordering::Acquire)
    }

    pub fn ready(&self, source: Observation) -> Option<u32> {
        let word = self.request.load(Ordering::Acquire);
        (word & (PENDING | DEFERRED | CLAIMED) == PENDING)
            .then_some(word as u32)
            .filter(|id| source.newer(*id, self.acknowledged()))
    }

    /// The caller serializes completions with the interrupt and reset
    /// workers. Concurrent producers can publish a new request at any time.
    /// Do not consume the old request before entering synchronization.
    pub fn confirm(
        &self,
        source: Observation,
        observed: u32,
        drained: bool,
        completed: u32,
        alternate: Option<u32>,
    ) -> Option<Preempted> {
        let original = self.request.load(Ordering::Acquire);
        if !drained
            || original & (PENDING | DEFERRED | CLAIMED) != PENDING
            || observed != original as u32
            || !source.newer(observed, self.acknowledged())
        {
            return None;
        }
        // 140e2e54b..5fb selects a newer completed DMA fence locally.
        let completed = alternate
            .filter(|value| Observation::Synchronized.newer(*value, completed))
            .unwrap_or(completed);
        let claimed = self.acknowledge(original, observed)?;
        self.clear_claim(claimed);
        Some(Preempted {
            preemption: observed,
            completed,
        })
    }

    // 140e2e6c1..cc publishes the acknowledged ID before it clears
    // pending. Do not acknowledge a generation replaced before the claim.
    fn acknowledge(&self, original: u64, observed: u32) -> Option<u64> {
        let claimed = original | CLAIMED;
        self.request
            .compare_exchange(original, claimed, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        self.acknowledged.store(observed, Ordering::Release);
        Some(claimed)
    }

    fn clear_claim(&self, claimed: u64) {
        // A producer that arrived after our claim owns the pending bit,
        // even when it published the same ID. Do not consume its request.
        let _ = self.request.compare_exchange(
            claimed,
            claimed & !(PENDING | DEFERRED | CLAIMED),
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    /// 140e372ed and 140e37bd5 copy the request on successful engine
    /// reset. This is not a DMA completion or a preemption interrupt.
    pub fn reset_engine(&self) {
        let old = self.request.fetch_or(CLAIMED, Ordering::AcqRel);
        self.acknowledged.store(old as u32, Ordering::Release);
        self.clear_claim(old | CLAIMED);
    }

    pub fn discard_pending(&self) {
        self.request
            .fetch_and(!(PENDING | DEFERRED | CLAIMED), Ordering::AcqRel);
    }
}

// The adapter FIFO and the per-engine submission ring are independent.
// 140e2d537..573, 140e3ab2c..abcf and 140e39350..3e1.
pub const DISPATCH_SLOTS: usize = 496;
pub const TRACKING_LIMIT: u32 = 128;
pub const DEFAULT_IN_FLIGHT: u32 = 32;

/// 1419a88bb..8955, 140e36b40. The node selector comes from the
/// constructed engine inventory, not from the WDDM engine type.
pub fn tracking_depth(configured: u32, node: u32, selected: u32, extended: bool) -> u32 {
    if extended && node == selected {
        configured.max(64)
    } else {
        configured
    }
}

/// 1419A8858..8955. The two device values share the same global
/// default. Lowering the warning threshold leaves the array floor alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackingConfig {
    pub in_flight: u32,
    pub depth: u32,
    pub extended: bool,
}

impl TrackingConfig {
    pub fn resolve(common: u32, progress: u8, limit: Option<u32>, depth: Option<u32>) -> Self {
        let common = common.min(DEFAULT_IN_FLIGHT);
        Self {
            in_flight: limit.unwrap_or(common).min(common),
            depth: depth.unwrap_or(common).clamp(common, TRACKING_LIMIT),
            extended: progress != 0,
        }
    }
}

pub fn dispatch_slot(counter: u32) -> usize {
    counter as usize % DISPATCH_SLOTS
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    Full,
    Direct,
    Deferred,
}

/// 140e2d467..5ae. The caller checks physical storage ownership
/// separately. The raw DWORD full predicate is not a modulo test.
pub fn preemption_admission(head: u32, tail: u32, service: Option<(bool, u32)>) -> Admission {
    if tail.wrapping_add(1) == head {
        Admission::Full
    } else if head != tail || matches!(service, Some((false, 1..))) {
        Admission::Deferred
    } else {
        Admission::Direct
    }
}

/// Also protect live slots when a DWORD counter rolls over. Since 496
/// does not divide 2^32, the index after rollover can alias an older
/// live entry even at an occupancy smaller than 496.
pub fn slot_available(head: u32, tail: u32) -> bool {
    if tail.wrapping_sub(head) >= DISPATCH_SLOTS as u32 {
        return false;
    }
    if tail >= head {
        return true;
    }
    let distance = (dispatch_slot(tail) + DISPATCH_SLOTS - dispatch_slot(head)) % DISPATCH_SLOTS;
    distance as u32 > u32::MAX - head
}

pub const PREEMPT: u8 = 0;
pub const SUBMIT: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dispatch {
    Wait,
    Skip,
    Preempt,
    Submit,
}

pub fn dispatch(service: bool, enabled: bool, suppressed: bool, kind: u8) -> Dispatch {
    if !service {
        return Dispatch::Wait;
    }
    if !enabled || suppressed {
        return Dispatch::Skip;
    }
    match kind {
        PREEMPT => Dispatch::Preempt,
        SUBMIT => Dispatch::Submit,
        _ => Dispatch::Skip,
    }
}

/// 140e3ad43..ae1b. This result belongs to the dispatcher. The deferred
/// worker consumes the FIFO entry independently of the internal status.
pub const MISSING_CHANNEL: u32 = 0xc000_00e8;
pub const REJECTED: u32 = 0x10;
pub const ABORTED: u32 = 8;
pub const HOLD: u32 = 0x400;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubmissionRecord {
    /// Ordinary registered paging positions. These never grant progress.
    pub work: copy::primary::Cursors,
    pub sequence: u32,
    pub fence: u32,
    pub context: u32,
    pub flags: u32,
    pub status: u32,
    // QPC at 140e3ab22 and 140e3ae8e. Neither is a GPU timestamp.
    pub enqueue_ticks: u64,
    pub issue_ticks: u64,
    /// R+40, exported at +28 of the 0702h diagnostic. A poll of the
    /// current front is counted even if the sequence did not advance.
    pub poll_count: u32,
    pub private_kind: u32,
    pub paging: Option<crate::paging::completion::Snapshot>,
    /// Context classification X+8c. This differs from GP mode X+68.
    pub context_mode: u32,
    pub limit_ms: u32,
    pub channel: u32,
    pub channel_flags: u16,
    pub private_present: bool,
    pub issued: bool,
    pub finished: bool,
    pub withdrawn: bool,
}

impl SubmissionRecord {
    pub const fn new(sequence: u32, fence: u32, context: u32, private_present: bool) -> Self {
        Self {
            work: copy::primary::Cursors {
                push_start: 0,
                push_end: 0,
                first: 0,
                last: 0,
            },
            sequence,
            fence,
            context,
            flags: 0,
            status: 0,
            enqueue_ticks: 0,
            issue_ticks: 0,
            poll_count: 0,
            private_kind: 6,
            paging: None,
            context_mode: 0,
            limit_ms: 2000,
            channel: 0,
            channel_flags: 0,
            private_present,
            issued: false,
            finished: false,
            withdrawn: false,
        }
    }

    pub fn ordinary_channel(&self) -> bool {
        self.channel != 0 && self.channel_flags & 0x404 == 0
    }

    pub fn check_channel(&mut self, channel: bool, context_valid: bool) -> bool {
        if !channel || !context_valid {
            self.flags |= REJECTED;
            self.private_present = false;
            self.status = MISSING_CHANNEL;
            return false;
        }
        true
    }

    /// Negative command builder result at 140e3b221..b278.
    pub fn reject_builder(&mut self) {
        self.flags |= REJECTED | ABORTED;
        self.private_present = false;
        self.status = 0xc000_000d;
    }

    pub fn eligible(&self) -> bool {
        self.issued && self.flags & (REJECTED | ABORTED | HOLD) == 0
    }
}

/// The record callback precedes the publication of its OS fence. Cleanup
/// sees the published fence and a separately advanced cleanup cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retirement {
    Callback(crate::paging::completion::Phase),
    Report,
}

/// Low phase callback and ticket store straddle the cleanup fence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cleanup {
    Callback,
    Published,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TicketError {
    /// The value is behind the cursor or exceeds the applicable window.
    Window,
    /// There is no matching contiguous prefix in this retained queue.
    Ownership,
}

/// Software ownership of accepted work. Retain the sequence and result
/// separately from the adapter FIFO until the lane can retire them in
/// order (140e39310, 140e41070..411cb, 140e405c0). These entries do
/// not alias the private data supplied by the caller.
pub struct Tracking {
    state: reset::State,
    completion_ticks: u64,
    start: u32,
    // Queue cursor one past the high pass. Unlike the hardware sequence
    // this also includes dispatch failures with no issued DMA.
    processed: u32,
    end: u32,
    // StartDevice binds the active prefix of this fixed nonpaged storage.
    depth: Option<core::num::NonZeroU32>,
    in_flight: u32,
    limit_diagnostics: u32,
    records: [SubmissionRecord; TRACKING_LIMIT as usize],
}

impl Tracking {
    pub const fn new() -> Self {
        Self {
            state: reset::State::EMPTY,
            completion_ticks: 0,
            start: 0,
            processed: 0,
            end: 0,
            depth: None,
            in_flight: DEFAULT_IN_FLIGHT,
            limit_diagnostics: 0,
            records: [SubmissionRecord::new(0, 0, 0, false); TRACKING_LIMIT as usize],
        }
    }

    pub fn clear(&mut self) {
        self.state = reset::State::EMPTY;
        self.completion_ticks = 0;
        self.start = 0;
        self.processed = 0;
        self.end = 0;
        self.limit_diagnostics = 0;
        self.records.fill(SubmissionRecord::new(0, 0, 0, false));
    }

    /// Bind before the first submission, or after a quiesced restart
    /// that also resets the hardware sequence. Never remap live tickets.
    pub fn configure(&mut self, config: TrackingConfig, node: u32, selected: u32) -> bool {
        let depth = tracking_depth(config.depth, node, selected, config.extended);
        let Some(depth) = core::num::NonZeroU32::new(depth) else {
            return false;
        };
        if depth.get() > TRACKING_LIMIT || self.start != 0 || self.end != 0 {
            return false;
        }
        self.depth = Some(depth);
        self.in_flight = config.in_flight;
        true
    }

    pub fn capacity(&self) -> u32 {
        self.depth
            .map_or(TRACKING_LIMIT, core::num::NonZeroU32::get)
    }

    pub fn limit_diagnostics(&self) -> u32 {
        self.limit_diagnostics
    }

    /// 140E3A1CB. The incremented DWORD is divided after it wraps.
    pub fn sequence_slot(&self, sequence: u32) -> usize {
        (sequence % self.capacity()) as usize
    }

    // Tickets refer to queue ownership (zero based). A published T
    // refers to the new slot, so the first accepted command occupies
    // slot 1 modulo depth. Reset can inspect it after dispatch.
    fn slot(&self, ticket: u32) -> usize {
        self.sequence_slot(ticket.wrapping_add(1))
    }

    pub fn cursors(&self) -> reset::State {
        self.state
    }

    pub fn progress(&self) -> query::Progress {
        let next = self.state.processed.wrapping_add(1);
        let r = &self.records[self.sequence_slot(next)];
        let present = r.sequence == next && r.context != 0 && r.channel != 0 && !r.withdrawn;
        query::Progress {
            submitted: self.state.submitted,
            processed: self.state.processed,
            issue_ticks: present.then_some(r.issue_ticks),
            completion_ticks: self.completion_ticks,
            limit_ms: r.limit_ms,
        }
    }

    /// 140e3ae8e..af21. Publish the effective channel and time only
    /// after the channel and launch resources are available. Submission
    /// to hardware and its completion are later, separate events.
    pub fn begin_issue(&mut self, ticket: u32, channel: u32, ticks: u64) -> bool {
        let Some(record) = self.record(ticket) else {
            return false;
        };
        if record.issued || record.withdrawn || record.flags & (ABORTED | REJECTED) != 0 {
            return false;
        }
        record.channel = channel;
        record.issue_ticks = ticks;
        self.state.issued_fence = record.fence;
        true
    }

    /// The dispatch owner holds the channel across submissions and
    /// serializes these short record mutations against reset and retire.
    /// The first PB sample claims the record. A resumed insertion must
    /// still refer to that same channel and sequence.
    pub fn write_primary(
        &mut self,
        ticket: u32,
        sequence: u32,
        channel: u32,
        write: copy::primary::Write,
        ticks: impl FnOnce() -> u64,
    ) -> bool {
        let Some(record) = self.record(ticket) else {
            return false;
        };
        if channel == 0
            || record.sequence != sequence
            || record.paging.is_none()
            || record.private_kind != 0
            || record.issued
            || record.withdrawn
            || record.flags & (ABORTED | REJECTED) != 0
        {
            return false;
        }
        if matches!(write, copy::primary::Write::PushStart(_)) {
            if record.channel != 0 {
                return false;
            }
            record.work.apply(write);
            return self.begin_issue(ticket, channel, ticks());
        }
        if record.channel != channel {
            return false;
        }
        record.work.apply(write);
        true
    }

    /// 140e3b3bf..b4f2. A negative builder outcome is still charged
    /// to the outstanding count. An early channel rejection is not.
    pub fn end_issue(&mut self, ticket: u32, finished: bool) -> bool {
        let Some(record) = self.record(ticket) else {
            return false;
        };
        if record.issued {
            return false;
        }
        record.issued = true;
        record.finished = finished;
        self.state.outstanding = self.state.outstanding.wrapping_add(1);
        true
    }

    /// The synchronized callback runs under the adapter's submission
    /// exclusion. Reset updates neither the report nor a DMA semaphore.
    pub fn reset(
        &mut self,
        worker: reset::Worker,
        policy: reset::Policy,
        out: &mut reset::Outcome,
        event: impl FnMut(reset::Event),
    ) -> bool {
        let depth = self.capacity() as usize;
        self.state
            .reset(worker, policy, &mut self.records[..depth], out, event)
    }

    /// Called only after the adapter has stopped dispatching and DMA
    /// quiescence is established. A reset cannot prove GPU progress.
    pub fn discard(&mut self) {
        for offset in 0..self.outstanding() {
            let record = &mut self.records[self.slot(self.start.wrapping_add(offset))];
            record.flags |= ABORTED;
            record.private_present = false;
            record.withdrawn = true;
            record.context = 0;
            record.channel = 0;
        }
        self.start = self.end;
        self.processed = self.end;
        self.state.processed = self.state.submitted;
        self.state.cleaned = self.state.submitted;
        self.state.outstanding = 0;
    }

    /// Include accepted work waiting for dispatch and processed work
    /// awaiting cleanup. Neither phase alone releases the dependency.
    pub fn directories(&self) -> u64 {
        (0..self.outstanding()).fold(0, |mask, off| {
            let r = &self.records[self.slot(self.start.wrapping_add(off))];
            mask | r.paging.map_or(0, |s| s.directories)
        })
    }

    pub fn unresolved_dma(&self) -> bool {
        (0..self.outstanding()).any(|off| {
            let r = &self.records[self.slot(self.start.wrapping_add(off))];
            // begin_issue can precede an exposed prefix PUT. Even before
            // end_issue, this channel can own outstanding GPU-visible work.
            !r.finished && r.channel != 0
        })
    }

    pub fn outstanding(&self) -> u32 {
        self.end.wrapping_sub(self.start)
    }

    pub fn full(&self) -> bool {
        let count = self.outstanding();
        if count >= self.capacity() {
            return true;
        }
        // Local ownership guard. With a non-power-of-two depth,
        // DWORD rollover can revisit a slot before the queue fills.
        if self.end.wrapping_add(1) < self.start.wrapping_add(1) {
            let next = self.slot(self.end);
            return (0..count).any(|n| self.slot(self.start.wrapping_add(n)) == next);
        }
        false
    }

    pub fn accept(&mut self, record: SubmissionRecord) -> Option<u32> {
        if self.full() {
            return None;
        }
        let ticket = self.end;
        let slot = self.slot(ticket);
        self.records[slot] = record;
        self.state.submitted = record.sequence;
        self.end = self.end.wrapping_add(1);
        // 140E3A359 is a signed diagnostic after publication, never
        // a rejection. Count it without taking another lock at DPC.
        if self.depth.is_some() && self.state.outstanding as i32 >= self.in_flight as i32 {
            self.limit_diagnostics = self.limit_diagnostics.saturating_add(1);
        }
        Some(ticket)
    }

    pub fn record(&mut self, ticket: u32) -> Option<&mut SubmissionRecord> {
        if ticket.wrapping_sub(self.start) >= self.outstanding() {
            return None;
        }
        Some(&mut self.records[self.slot(ticket)])
    }

    pub fn unprocessed_front(&self) -> Option<&SubmissionRecord> {
        (self.processed != self.end).then(|| &self.records[self.slot(self.processed)])
    }

    pub fn front(&self) -> Option<&SubmissionRecord> {
        (self.start != self.end).then(|| &self.records[self.slot(self.start)])
    }

    /// A withdrawn channel must never borrow the observation of a new
    /// channel that happens to reuse the same handle.
    pub fn withdraw(&mut self, context: u32) {
        for offset in 0..self.outstanding() {
            let rec = &mut self.records[self.slot(self.start.wrapping_add(offset))];
            if rec.context == context {
                rec.withdrawn = true;
            }
        }
    }

    /// Only an actual record can supply the completed fence. In
    /// particular fence-1 need not be a submission at all. The caller
    /// supplies observations from the corresponding channel under its
    /// lifetime guard. Return the newest reportable record, if any.
    pub fn retire(&mut self, observed: impl FnMut(&SubmissionRecord) -> bool) -> Option<u32> {
        self.retire_at(observed, || None)
    }

    pub fn retire_at(
        &mut self,
        observed: impl FnMut(&SubmissionRecord) -> bool,
        sample: impl FnMut() -> Option<u64>,
    ) -> Option<u32> {
        self.retire_with(observed, sample, |_, _| {})
    }

    /// Process the observed prefix, then clean that prefix in order.
    /// The caller owns the ring across both passes. No slot may be
    /// reused between the high and deferred publication of that slot.
    pub fn retire_with(
        &mut self,
        observed: impl FnMut(&SubmissionRecord) -> bool,
        sample: impl FnMut() -> Option<u64>,
        mut publish: impl FnMut(crate::paging::completion::Phase, &SubmissionRecord),
    ) -> Option<u32> {
        self.advance(self.outstanding(), observed, sample, |event, record, _| {
            if let Retirement::Callback(phase) = event {
                publish(phase, record);
            }
        })
    }

    /// Retire from the lane's registered completion semaphore (+508).
    /// Call only after establishing lane and DMA lifetime. Neither an
    /// early ticket (+52c), USERD index nor an OS fence is a valid input.
    /// The caller owns the queue for both passes. Callbacks are synchronous
    /// observations of the record and cursor state, never DMA writes.
    pub fn retire_ticket(
        &mut self,
        source: Observation,
        ticket: u32,
        sample: impl FnMut() -> Option<u64>,
        publish: impl FnMut(Retirement, &SubmissionRecord, &reset::State),
    ) -> Result<Option<u32>, TicketError> {
        if self.state.submitted == self.state.processed {
            return Ok(None);
        }
        let n = self.observe_ticket(source, ticket, |_| true)?;
        let mut publish = publish;
        let fence = self.process_ready(n, sample, &mut publish);
        self.cleanup(self.pending_cleanup(), |r, s| {
            publish(
                Retirement::Callback(crate::paging::completion::Phase::Cleaned),
                r,
                s,
            )
        });
        Ok(fence)
    }

    /// Validate the complete measured prefix before recording progress.
    /// Retain the observation across a failed entry to the synchronized
    /// callback. Only that callback may claim the process cursor. No
    /// cleanup, timestamp or Windows notification occurs here.
    pub fn observe_ticket(
        &mut self,
        source: Observation,
        ticket: u32,
        mut owns: impl FnMut(&SubmissionRecord) -> bool,
    ) -> Result<u32, TicketError> {
        let cursor = self.state.processed;
        if self.state.submitted == cursor {
            return Ok(0);
        }
        let delta = ticket.wrapping_sub(cursor);
        // 140e25981..ab versus 140e2e7c0. Synchronized service does
        // not increment the diagnostic. Polling charges only P+1.
        if delta > 32 || (delta == 32 && matches!(source, Observation::Synchronized)) {
            return Err(TicketError::Window);
        }
        if self
            .unprocessed_front()
            .is_none_or(|rec| rec.sequence != cursor.wrapping_add(1))
        {
            return Err(TicketError::Ownership);
        }
        if matches!(source, Observation::Polled) {
            let r = &mut self.records[self.slot(self.processed)];
            r.poll_count = r.poll_count.wrapping_add(1);
        }
        if delta > self.end.wrapping_sub(self.processed) {
            return Err(TicketError::Ownership);
        }
        for offset in 0..delta {
            let r = &self.records[self.slot(self.processed.wrapping_add(offset))];
            if r.sequence != cursor.wrapping_add(offset + 1) || !r.issued || r.withdrawn || !owns(r)
            {
                return Err(TicketError::Ownership);
            }
        }
        self.mark(delta, |_| true);
        Ok(delta)
    }

    /// Mark only records whose *own* channel observation has arrived.
    /// This runs under the channel lifetime guard, before interrupt
    /// synchronization. Retain the observation on failed entry, even if
    /// DestroyContext subsequently drops the channel.
    pub fn observe(&mut self, mut completed: impl FnMut(&SubmissionRecord) -> bool) {
        for offset in 0..self.end.wrapping_sub(self.processed) {
            let r = &mut self.records[self.slot(self.processed.wrapping_add(offset))];
            if r.eligible() && !r.finished && !r.withdrawn && completed(r) {
                r.finished = true;
            }
        }
    }

    /// The next record must be both owned and ready. In particular an
    /// aborted descriptor may still have outstanding DMA on its channel.
    pub fn ready(&self) -> bool {
        self.processed != self.end && Self::can_process(&self.records[self.slot(self.processed)])
    }

    fn can_process(r: &SubmissionRecord) -> bool {
        if r.flags & HOLD != 0 {
            return false;
        }
        if r.flags & REJECTED != 0 {
            return true;
        }
        if r.flags & ABORTED != 0 {
            return r.finished || r.channel == 0;
        }
        r.issued && r.finished
    }

    /// 140e40f10 and 140e405c0. Synchronized high pass. The caller
    /// already owns this queue. Never consult a channel, acquire a lock
    /// or signal a dispatcher event from the high callback.
    pub fn process_ready(
        &mut self,
        limit: u32,
        mut sample: impl FnMut() -> Option<u64>,
        mut publish: impl FnMut(Retirement, &SubmissionRecord, &reset::State),
    ) -> Option<u32> {
        use crate::paging::completion::Phase;
        let mut fence = None;
        for _ in 0..limit.min(self.end.wrapping_sub(self.processed)) {
            if !self.ready() {
                break;
            }
            let record = &self.records[self.slot(self.processed)];
            self.processed = self.processed.wrapping_add(1);
            if record.issued {
                self.state.processed = record.sequence;
                self.state.outstanding = self.state.outstanding.saturating_sub(1);
                if let Some(ticks) = sample() {
                    self.completion_ticks = ticks;
                }
            }
            if record.eligible() {
                publish(Retirement::Callback(Phase::Processed), record, &self.state);
                self.state.fence = record.fence;
                self.state.last_sequence = record.sequence;
                fence = Some(record.fence);
                publish(Retirement::Report, record, &self.state);
            }
        }
        fence
    }

    pub fn pending_cleanup(&self) -> u32 {
        self.processed.wrapping_sub(self.start)
    }

    /// 140e40b20 and 140e400c0. Independent DISPATCH_LEVEL pass.
    /// Exclusive lane ownership serializes cleanup. Release the private
    /// reference only after publishing both callback and cleanup fence.
    pub fn cleanup(
        &mut self,
        limit: u32,
        mut publish: impl FnMut(&SubmissionRecord, &reset::State),
    ) {
        self.cleanup_with(limit, |step, r, s| {
            if step == Cleanup::Callback {
                publish(r, s)
            }
        });
    }

    pub fn cleanup_with(
        &mut self,
        limit: u32,
        mut publish: impl FnMut(Cleanup, &SubmissionRecord, &reset::State),
    ) {
        for _ in 0..limit.min(self.pending_cleanup()) {
            let record = &mut self.records[self.slot(self.start)];
            if record.issued {
                self.state.cleaned = record.sequence;
            }
            if record.eligible() {
                publish(Cleanup::Callback, record, &self.state);
                self.state.cleanup_fence = record.fence;
                publish(Cleanup::Published, record, &self.state);
            }
            record.private_present = false;
            self.start = self.start.wrapping_add(1);
        }
    }

    fn advance(
        &mut self,
        limit: u32,
        observed: impl FnMut(&SubmissionRecord) -> bool,
        sample: impl FnMut() -> Option<u64>,
        mut publish: impl FnMut(Retirement, &SubmissionRecord, &reset::State),
    ) -> Option<u32> {
        self.mark(limit, observed);
        let fence = self.process_ready(limit, sample, &mut publish);
        self.cleanup(self.pending_cleanup(), |r, s| {
            publish(
                Retirement::Callback(crate::paging::completion::Phase::Cleaned),
                r,
                s,
            )
        });
        fence
    }

    fn mark(&mut self, limit: u32, mut observed: impl FnMut(&SubmissionRecord) -> bool) {
        for offset in 0..limit.min(self.end.wrapping_sub(self.processed)) {
            let r = &mut self.records[self.slot(self.processed.wrapping_add(offset))];
            if r.eligible() && !r.finished && !r.withdrawn && observed(r) {
                r.finished = true;
            }
            if !Self::can_process(r) {
                break;
            }
        }
    }
}

impl Default for Tracking {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_observation_or_live_work_keeps_the_exact_request() {
        let p = Preemption::new(4);
        p.request(6);
        for (observed, drained) in [(6, false), (4, true), (7, true)] {
            assert_eq!(
                p.confirm(Observation::Synchronized, observed, drained, 48, None),
                None
            );
            assert_eq!((p.pending(), p.acknowledged()), (Some(6), 4));
        }
        p.request(8);
        assert_eq!(
            p.confirm(Observation::Synchronized, 6, true, 49, None),
            None
        );
        assert_eq!(
            p.confirm(Observation::Synchronized, 8, true, 49, Some(50)),
            Some(Preempted {
                preemption: 8,
                completed: 50
            })
        );
        assert_eq!((p.pending(), p.acknowledged()), (None, 8));
        assert_eq!(
            p.confirm(Observation::Synchronized, 8, true, 51, None),
            None
        );
    }

    #[test]
    fn wrapped_zero_is_pending_and_uses_the_selected_comparison() {
        let p = Preemption::new(u32::MAX);
        p.request(0);
        assert_eq!(p.pending(), Some(0));
        assert_eq!(p.confirm(Observation::Polled, 0, true, 7, None), None);
        assert_eq!(
            p.confirm(Observation::Synchronized, 0, true, u32::MAX, Some(0)),
            Some(Preempted {
                preemption: 0,
                completed: 0
            })
        );
        p.request(0x8000_0000);
        assert_eq!(p.ready(Observation::Synchronized), None);
        assert_eq!(p.ready(Observation::Polled), Some(0x8000_0000));
        p.reset_engine();
        assert_eq!((p.pending(), p.acknowledged()), (None, 0x8000_0000));
        p.request(0x8000_0001);
        p.discard_pending();
        assert_eq!((p.pending(), p.acknowledged()), (None, 0x8000_0000));
    }

    #[test]
    fn queue_generation_survives_repeated_fence_ids() {
        let p = Preemption::new(2);
        let a = p.defer(3);
        let b = p.defer(3);
        assert_eq!(p.pending(), Some(3));
        assert_eq!(p.ready(Observation::Synchronized), None);
        assert_eq!(
            p.confirm(Observation::Synchronized, 3, true, 48, None),
            None
        );
        assert!(!p.activate(a));
        assert!(p.activate(b));
        assert_eq!(p.ready(Observation::Synchronized), Some(3));
        let c = p.defer(4);
        p.reset_engine();
        assert!(!p.activate(c));
        assert_eq!(p.acknowledged(), 4);
    }

    #[test]
    fn acknowledgement_precedes_clear_and_cannot_consume_a_replacement() {
        let p = Preemption::new(6);
        p.request(7);
        let stale = p.request.load(Ordering::Acquire);
        p.request(7);
        assert_eq!(p.acknowledge(stale, 7), None);
        assert_eq!(p.acknowledged(), 6);
        let original = p.request.load(Ordering::Acquire);
        let claimed = p.acknowledge(original, 7).unwrap();
        assert_eq!((p.pending(), p.acknowledged()), (Some(7), 7));
        assert_eq!(p.ready(Observation::Polled), None);
        let newer = p.defer(8);
        p.clear_claim(claimed);
        assert_eq!((p.pending(), p.acknowledged()), (Some(8), 7));
        assert!(p.activate(newer));
        assert!(p.confirm(Observation::Polled, 8, true, 49, None).is_some());
        assert_eq!((p.pending(), p.acknowledged()), (None, 8));
    }

    #[test]
    fn reset_consumes_its_claim_only_and_generation_wrap_keeps_flags_separate() {
        let p = Preemption::new(8);
        p.request.store(CLAIMED - 1, Ordering::Release);
        let token = p.defer(9);
        assert_eq!(token, DEFERRED | PENDING | 9);
        let old = p.request.fetch_or(CLAIMED, Ordering::AcqRel);
        assert!(!p.activate(token));
        p.acknowledged.store(old as u32, Ordering::Release);
        let newer = p.defer(9);
        p.clear_claim(old | CLAIMED);
        assert!(p.activate(newer));
        assert_eq!(p.pending(), Some(9));
        p.request(11);
        p.reset_engine();
        assert_eq!((p.pending(), p.acknowledged()), (None, 11));
    }

    #[test]
    fn adapter_slots_and_worker_order_on_wrap() {
        for head in (u32::MAX - 500..=u32::MAX).chain([0, 495, 496]) {
            let mut busy = [false; DISPATCH_SLOTS];
            for n in 0..=DISPATCH_SLOTS as u32 {
                let tail = head.wrapping_add(n);
                let slot = dispatch_slot(tail);
                assert_eq!(slot_available(head, tail), !busy[slot]);
                if busy[slot] {
                    break;
                }
                busy[slot] = true;
            }
        }
        assert_eq!(preemption_admission(0, u32::MAX, None), Admission::Full);
        assert_eq!(preemption_admission(1, 1, None), Admission::Direct);
        assert_eq!(
            preemption_admission(1, 1, Some((false, 1))),
            Admission::Deferred
        );
        assert_eq!(
            preemption_admission(495, 496, Some((true, 0))),
            Admission::Deferred
        );
        assert_eq!(dispatch(false, true, false, SUBMIT), Dispatch::Wait);
        assert_eq!(dispatch(true, false, false, PREEMPT), Dispatch::Skip);
        assert_eq!(dispatch(true, true, true, SUBMIT), Dispatch::Skip);
        assert_eq!(dispatch(true, true, false, 3), Dispatch::Skip);
        assert_eq!(dispatch(true, true, false, PREEMPT), Dispatch::Preempt);
        assert_eq!(dispatch(true, true, false, SUBMIT), Dispatch::Submit);
        assert_eq!(tracking_depth(32, 3, 3, true), 64);
        assert_eq!(tracking_depth(32, 2, 3, true), 32);
        assert_eq!(tracking_depth(128, 3, 3, true), 128);
    }

    #[test]
    fn failed_records_do_not_fill_fence_gaps() {
        let mut queue = Tracking::new();
        queue.start = u32::MAX;
        queue.processed = u32::MAX;
        queue.end = u32::MAX;
        let mut first = SubmissionRecord::new(1, 48, 1, true);
        first.issued = true;
        let mut missing = SubmissionRecord::new(2, 49, 2, true);
        assert!(!missing.check_channel(false, true));
        assert_eq!(
            (missing.flags, missing.status, missing.private_present),
            (0x10, 0xc00000e8, false)
        );
        let mut rejected = SubmissionRecord::new(3, 51, 3, true);
        rejected.reject_builder();
        assert_eq!(
            (rejected.flags, rejected.status, rejected.private_present),
            (0x18, 0xc000000d, false)
        );
        let mut last = SubmissionRecord::new(4, 59, 4, true);
        last.issued = true;
        for r in [first, missing, rejected, last] {
            queue.accept(r).unwrap();
        }
        assert_eq!(queue.outstanding(), 4);
        assert_eq!(queue.retire(|_| false), None);
        assert_eq!(queue.retire(|r| r.context == 1), Some(48));
        assert!(queue.record(0).is_none());
        assert_eq!(queue.outstanding(), 1);
        queue.record(2).unwrap().flags |= HOLD;
        assert_eq!(queue.retire(|_| true), None);
        queue.record(2).unwrap().flags &= !HOLD;
        assert_eq!(queue.retire(|_| true), Some(59));
        assert_eq!(queue.outstanding(), 0);
    }

    #[test]
    fn channel_lifetime_and_tracking_capacity_are_independent_of_dispatch() {
        let mut q = Tracking::new();
        for seq in 0..TRACKING_LIMIT {
            let mut r = SubmissionRecord::new(seq, seq, 7, false);
            r.issued = true;
            assert_eq!(q.accept(r), Some(seq));
        }
        assert!(q.full());
        assert_eq!(q.accept(SubmissionRecord::new(0, 9, 11, true)), None);
        q.withdraw(7);
        assert_eq!(q.retire(|_| true), None);
        assert_eq!(q.front().unwrap().sequence, 0);
        q.clear();
        assert_eq!(q.outstanding(), 0);
        assert!(q.front().is_none());
    }
    #[test]
    fn lane_depth_applies_to_issue_observation_reuse_and_reset() {
        for (node, depth) in [(0, 37), (3, 64)] {
            let mut q = Tracking::new();
            let config = TrackingConfig::resolve(32, 1, Some(1), Some(37));
            assert!(q.configure(config, node, 3));
            for seq in 1..=2 * depth + 1 {
                let ticket = q
                    .accept(SubmissionRecord::new(seq, 48 + seq, 3, true))
                    .unwrap();
                assert_eq!(q.records[(seq % depth) as usize].sequence, seq);
                assert!(q.begin_issue(ticket, 7, seq as u64));
                assert!(q.end_issue(ticket, false));
                assert_eq!(q.progress().issue_ticks, Some(seq as u64));
                assert!(!q.configure(config, node, 3));
                if seq == 2 * depth + 1 {
                    let mut outcome = reset::Outcome::default();
                    let policy = reset::Policy {
                        enable_kernel_reset: 1,
                        ..Default::default()
                    };
                    assert!(q.reset(reset::Worker::Sequence, policy, &mut outcome, |_| {}));
                    assert_ne!(q.record(ticket).unwrap().flags & ABORTED, 0);
                    assert_eq!(q.cursors().processed, seq);
                    break;
                }
                assert_eq!(
                    q.retire_ticket(Observation::Polled, seq, || Some(1), |_, _, _| {}),
                    Ok(Some(48 + seq))
                );
            }
            q.clear();
            assert_eq!(q.capacity(), depth);
            assert_eq!(q.progress().issue_ticks, None);
            assert!(q.configure(config, 0, 3));
            assert_eq!(q.capacity(), 37);
        }
    }

    #[test]
    fn occupied_slots_and_in_flight_warnings_are_independent() {
        let mut q = Tracking::new();
        let config = TrackingConfig::resolve(32, 1, Some(1), Some(2));
        assert_eq!((config.in_flight, config.depth), (1, 32));
        assert!(q.configure(config, 0, 3));
        for seq in 1..=32 {
            let ticket = q.accept(SubmissionRecord::new(seq, seq, 3, true)).unwrap();
            assert!(q.begin_issue(ticket, 1, 42));
            assert!(q.end_issue(ticket, true));
        }
        assert_eq!(q.limit_diagnostics(), 31);
        assert!(q.full());
        assert_eq!(q.process_ready(32, || None, |_, _, _| {}), Some(32));
        assert!(q.full());
        q.cleanup(1, |_, _| {});
        assert_eq!(q.accept(SubmissionRecord::new(33, 33, 3, true)), Some(32));
        assert_eq!(q.limit_diagnostics(), 31);
        q.clear();
        assert!(!q.configure(TrackingConfig::resolve(0, 0, None, None), 1, 0));
        assert!(q.configure(TrackingConfig::resolve(0, 1, None, None), 0, 0));
        assert_eq!(q.capacity(), 64);
        assert_eq!(q.accept(SubmissionRecord::new(1, 1, 3, true)), Some(0));
        assert_eq!(q.limit_diagnostics(), 1);
    }

    #[test]
    fn non_binary_depth_cannot_overwrite_a_live_slot_at_dword_rollover() {
        let mut q = Tracking::new();
        for depth in 1..=TRACKING_LIMIT {
            q.clear();
            assert!(q.configure(TrackingConfig::resolve(1, 0, None, Some(depth)), 0, 0));
            let start = u32::MAX - depth;
            q.start = start;
            q.end = start;
            q.processed = start;
            for _ in 0..depth * 3 {
                let slot = q.end.wrapping_add(1) % depth;
                let occupied =
                    (0..q.outstanding()).any(|i| q.start.wrapping_add(i + 1) % depth == slot);
                assert_eq!(q.full(), occupied);
                if occupied {
                    assert_eq!(q.accept(SubmissionRecord::new(0, 0, 0, false)), None);
                    let r = q.front().unwrap();
                    assert_eq!(r.sequence, q.start.wrapping_add(1));
                    q.process_ready(1, || None, |_, _, _| {});
                    q.cleanup(1, |_, _| {});
                } else {
                    let seq = q.end.wrapping_add(1);
                    let ticket = q.accept(SubmissionRecord::new(seq, seq, 3, true)).unwrap();
                    assert!(q.begin_issue(ticket, 1, 1));
                    assert!(q.end_issue(ticket, true));
                    assert_eq!(q.records[slot as usize].sequence, seq);
                }
            }
        }
    }
}
