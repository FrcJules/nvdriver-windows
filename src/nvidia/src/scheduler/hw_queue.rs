//! 621.01 C05 direct DMA. The producer owns both cursors and the
//! publication target. A queue handle is never a channel token.
use super::push::{Buffer, Writer};
use super::ring::{Interval, Ring, RingError};

/// 1418d9c7d and 1418d9c8e. The descriptor lookup still uses the full
/// parent ordinal. H holds the two selected WORDs independently.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Lane {
    pub node: u16,
    pub engine: u16,
}
impl Lane {
    pub fn new(node: u32, selected: u32, adapter_flags: u8) -> Self {
        Self {
            node: node as u16,
            engine: if adapter_flags & 0x80 != 0 {
                selected as u16
            } else {
                0
            },
        }
    }
}

/// 140e3b72a..839. Translated data has a different header altogether.
pub fn direct(build: u32, flags: u32, class: u32) -> bool {
    if build < 0x427d {
        flags == 0
    } else {
        flags & 3 != 0 || matches!(class, 0 | 1 | 9)
    }
}

/// 140e3bc40..70. Sample the two fields on the same locked H.
pub fn blocked(flags_360: u32, pending_320: u32) -> bool {
    flags_360 & 0x8000 != 0 && pending_320 != 0
}

/// The direct fields of the zeroed 68h submission descriptor. The two
/// positions are GP indices. Neither one is an observed completion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Descriptor {
    pub progress: u64,
    pub address: u64,
    pub bytes: u32,
    pub first: u32,
    pub last: u32,
    pub kind: u32,
    pub flags: u32,
}

impl Descriptor {
    /// 140e3b791..7d3. There is no nonzero check on the progress ID.
    pub fn new(
        progress: u64,
        address: u64,
        bytes: u32,
        kind: u32,
        private_flags: u32,
    ) -> Option<Self> {
        if address == 0 || bytes == 0 || kind >= 6 {
            return None;
        }
        Some(Self {
            progress,
            address,
            bytes,
            first: 0,
            last: 0,
            kind,
            flags: (private_flags >> 1) & 16,
        })
    }

    /// 140e12d71. Types 1 and 4 use the creation-time progress fence.
    /// The other four types use the monitored address cached by Y08.
    pub fn uses_creation_fence(&self) -> bool {
        matches!(self.kind, 1 | 4)
    }

    /// 140e13549..13889. Enter only after selecting the ordinary
    /// zero-list, marker-free path. Type 0 requires H[2f8]+c.
    pub fn begin(self, control: Option<u32>) -> Result<Issue, RingError> {
        if self.kind >= 6
            || self.bytes == 0
            || self.address == 0
            || (self.kind == 0 && control.is_none())
        {
            return Err(RingError::InvalidInterval);
        }
        let end = self
            .address
            .checked_add(u64::from(self.bytes))
            .ok_or(RingError::InvalidInterval)?;
        let entries = Interval::new(self.address, end)?.peekable();
        Ok(Issue {
            descriptor: self,
            control: control.unwrap_or(0),
            entries,
            phase: Phase::Stage,
        })
    }
}

/// The caller owns the selected history slot and all mappings until
/// the final flush or cancellation. Record exactly once before flush.
pub trait Output: Writer {
    fn record(&mut self, descriptor: Descriptor);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Stage,
    Dma,
    Trailer,
    History,
    Flush,
    Done,
}

#[must_use]
pub struct Issue {
    descriptor: Descriptor,
    control: u32,
    entries: core::iter::Peekable<Interval>,
    phase: Phase,
}

impl Issue {
    /// A credit stall can occur after a prefix has been published.
    /// Resume the same issue with the same channel, never replay that prefix.
    pub fn advance(
        &mut self,
        buffer: &mut Buffer,
        ring: &mut Ring,
        io: &mut impl Output,
    ) -> Result<(), RingError> {
        loop {
            self.phase = match self.phase {
                Phase::Stage => {
                    buffer.stage(ring, io, false)?;
                    self.descriptor.first = ring.staged();
                    self.descriptor.last = self.descriptor.first;
                    Phase::Dma
                }
                Phase::Dma => {
                    while let Some(&entry) = self.entries.peek() {
                        ring.append(io, entry)?;
                        ring.publish(io);
                        self.entries.next();
                    }
                    Phase::Trailer
                }
                Phase::Trailer => {
                    if self.descriptor.kind == 0 {
                        buffer.append(ring, io, 2, &[0x2001_8000, self.control])?;
                    } else {
                        self.descriptor.last = ring.staged();
                    }
                    Phase::History
                }
                Phase::History => {
                    io.record(self.descriptor);
                    Phase::Flush
                }
                Phase::Flush => {
                    buffer.flush(ring, io)?;
                    Phase::Done
                }
                Phase::Done => return Ok(()),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::ring::{Controller, Event, Get};

    #[derive(Default)]
    struct Observe {
        get: u32,
        slots: u32,
        words: u32,
        puts: u32,
        bells: u32,
        history: Option<Descriptor>,
    }
    impl Controller for Observe {
        fn sample(&mut self, _: Get) -> u32 {
            self.get
        }
        fn issue(&mut self, e: Event) {
            match e {
                Event::Slot(_, _) => self.slots += 1,
                Event::Put(_) => self.puts += 1,
                Event::Doorbell => self.bells += 1,
                _ => (),
            }
        }
    }
    impl Writer for Observe {
        fn reservation_warning(&mut self) {
            panic!()
        }
        fn write(&mut self, _: u32, w: &[u32]) {
            assert_eq!(w, [0x2001_8000, 0x44556677]);
            self.words += w.len() as u32;
        }
    }
    impl Output for Observe {
        fn record(&mut self, d: Descriptor) {
            assert!(self.history.replace(d).is_none());
        }
    }

    #[test]
    fn credit_retries_never_repeat_a_published_prefix_or_history() {
        let mut buffer = Buffer::new(0x400000, 96, 0, 0, 0).unwrap();
        let mut ring = Ring::new(0x21, 4, 0, 0, 2, true).unwrap();
        let mut io = Observe {
            get: 2,
            ..Default::default()
        };
        let mut issue = Descriptor::new(0x100000002, 0x180000000, 0x1000000, 0, 32)
            .unwrap()
            .begin(Some(0x44556677))
            .unwrap();
        // The first FFFFFCh bytes are visible, the remaining four wait.
        for _ in 0..2 {
            assert_eq!(
                issue.advance(&mut buffer, &mut ring, &mut io),
                Err(RingError::Pending)
            );
            assert_eq!((io.slots, io.puts, io.bells, io.words), (1, 1, 1, 0));
            assert_eq!(io.history, None);
        }
        // The second chunk is visible. Record the history before
        // publishing the two-word trailer, which has no GP credit yet.
        io.get = 3;
        for _ in 0..2 {
            assert_eq!(
                issue.advance(&mut buffer, &mut ring, &mut io),
                Err(RingError::Pending)
            );
            assert_eq!((io.slots, io.puts, io.bells, io.words), (2, 2, 2, 2));
            let row = io.history.unwrap();
            assert_eq!(
                (row.first, row.last, row.progress, row.flags),
                (0, 0, 0x100000002, 16)
            );
        }
        io.get = 0;
        for _ in 0..2 {
            issue.advance(&mut buffer, &mut ring, &mut io).unwrap();
            assert_eq!((io.slots, io.puts, io.bells, io.words), (3, 3, 3, 2));
        }
    }

    #[test]
    fn admission_keeps_full_progress_and_checks_the_selected_format() {
        assert!(direct(0x427c, 0, 5));
        assert!(!direct(0x427c, 1, 1));
        assert!(!direct(0x427d, 4, 8));
        for class in [0, 1, 9] {
            assert!(direct(0x427d, 4, class));
        }
        assert!(direct(0x427d, 2, 5));
        assert_eq!(Lane::new(0x10002, 3, 0), Lane { node: 2, engine: 0 });
        assert_eq!(
            Lane::new(0x10002, 0x10003, 0x80),
            Lane { node: 2, engine: 3 }
        );
        for kind in 0..8 {
            let d = Descriptor::new(0, 0x400000, 264, kind, 32);
            assert_eq!(d.is_some(), kind < 6);
            if let Some(d) = d {
                assert_eq!(d.uses_creation_fence(), matches!(kind, 1 | 4));
                assert_eq!(d.begin(None).is_err(), kind == 0);
            }
        }
        let overflow = Descriptor::new(1, u64::MAX - 3, 4, 5, 0).unwrap();
        assert!(overflow.begin(None).is_err());
    }
}
