//! Hardware-queue creation private storage (621.01 14190d130). This is
//! separate from a context private block and from per-command DMA data.
use crate::scheduler::monitored_fence::Mode;

pub const PRIVATE_BYTES: usize = 0xb4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ring {
    pub address: u64,
    pub size: u32,
    pub handle: u64,
}

/// Optional inputs must come from the adapter and owning process.
#[derive(Clone, Copy, Debug, Default)]
pub struct Support {
    pub graphics: bool,
    /// Base and length of the excluded range for an enabled ring provider.
    pub ring_exclusion: Option<(u64, u64)>,
}

pub struct Request<'a> {
    pub flags: u32,
    pub private: Option<&'a [u8]>,
    pub role: u32,
    pub class: u32,
    pub support: Support,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Configuration {
    pub mode: Mode,
    pub flags: u8,
    pub count: u8,
    pub creation_bit5: bool,
    pub parameter: u32,
    pub ring: Option<Ring>,
}

impl Configuration {
    pub(super) const EMPTY: Self = Self {
        mode: Mode::Unset,
        flags: 0x10,
        count: 0,
        creation_bit5: false,
        parameter: 0,
        ring: None,
    };

    /// 14190df30 validates before 14190c560 constructs the queue.
    /// 14190d2c0 then selects the mode once, at creation.
    #[inline(never)]
    pub fn select(
        flags: u32,
        private: Option<&[u8]>,
        role: u32,
        class: u32,
        support: Support,
        has_graphics: bool,
    ) -> Option<Self> {
        let mut out = Self {
            flags: 0x10 | ((flags as u8 & 1) << 3),
            creation_bit5: flags & 32 != 0,
            ..Self::EMPTY
        };
        let Some(p) = private else {
            if class == 1 {
                out.mode = Mode::Graphics3D;
                out.flags &= !0x10;
            }
            return Some(out);
        };
        if p.len() != PRIVATE_BYTES {
            return None;
        }
        let word = |at: usize| u32::from_le_bytes(p[at..at + 4].try_into().unwrap());
        if word(0) != 0x4e56_4441
            || p[6..8] != [1, 0]
            || word(8) != PRIVATE_BYTES as u32
            || word(12) == 0
        {
            return None;
        }
        let f = word(0x10);
        let n = f as u8;
        let graphics = f & 0x100 != 0;
        let compute = f & 0x200 != 0;
        if n > 64 || (n != 0 && !compute) || (graphics && compute) {
            return None;
        }
        let shared = matches!(role, 1 | 0x16..=0x18 | 0x24);
        // 140e10f50 walks the parent's Q+18 links. Its +e0c load is
        // exactly Q+e24. Only an explicit graphics request checks it.
        if graphics && (!support.graphics || (shared && has_graphics)) {
            return None;
        }
        if f & 0x400 != 0 && n == 0 {
            return None;
        }
        if f & 0x800 != 0 {
            let (base, length) = support.ring_exclusion?;
            let wide = |at: usize| u64::from_le_bytes(p[at..at + 8].try_into().unwrap());
            let address = wide(0x18);
            let end = base.wrapping_add(length).wrapping_sub(1);
            // 140e0dd70 tests the starting address alone.
            if (base..=end).contains(&address)
                || address > 0xff_ffff_ffff
                || wide(0x24) == 0
                || word(0x20) < 128
            {
                return None;
            }
            out.ring = Some(Ring {
                address,
                size: word(0x20),
                handle: wide(0x24),
            });
        } else {
            out.parameter = word(0x14);
        }
        out.mode = if graphics {
            Mode::Graphics3D
        } else if compute {
            Mode::Compute
        } else if matches!(role, 0xb..=0x10 | 0x1d) {
            Mode::Paging
        } else {
            Mode::Unset
        };
        out.count = n;
        out.flags |= ((f >> 10) & 3) as u8;
        if shared {
            if n == 0 || graphics {
                out.flags &= !0x10;
            }
            out.flags |= ((f >> 5) & 0x80) as u8;
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wddm_state::WddmState;
    use nv_win_abi::NvStatus;

    fn private(flags: u32) -> [u8; PRIVATE_BYTES] {
        let mut p = [0u8; PRIVATE_BYTES];
        for (at, word) in [
            (0, 0x4e564441u32),
            (4, 0x10000),
            (8, 180),
            (12, 1),
            (16, flags),
        ] {
            p[at..at + 4].copy_from_slice(&word.to_le_bytes());
        }
        p
    }

    #[test]
    fn explicit_graphics_checks_only_the_current_parents_live_queues() {
        let mut state = WddmState::new();
        let data = private(0x100);
        let create = |state: &mut WddmState, parent, role, explicit: bool| {
            state.create_configured_queue(
                parent,
                0x80000,
                Request {
                    flags: 0,
                    private: explicit.then_some(data.as_slice()),
                    role,
                    class: 1,
                    support: Support {
                        graphics: true,
                        ring_exclusion: None,
                    },
                },
            )
        };
        let (q, mode) = create(&mut state, 1, 1, false).unwrap();
        assert_eq!(mode, Mode::Graphics3D);
        assert_eq!(
            create(&mut state, 1, 1, true),
            Err(NvStatus::INSUFFICIENT_RESOURCES)
        );
        let (other, _) = create(&mut state, 2, 1, true).unwrap();
        assert_eq!(state.destroy_hw_queue(q), NvStatus::OK);
        let (reused, _) = create(&mut state, 1, 1, true).unwrap();
        assert_ne!(q, reused);
        assert_eq!(
            create(&mut state, 2, 1, true),
            Err(NvStatus::INSUFFICIENT_RESOURCES)
        );
        assert_eq!(state.destroy_hw_queue(other), NvStatus::OK);
        assert!(create(&mut state, 1, 1, false).is_ok());
        assert!(create(&mut state, 1, 0xb, true).is_ok());
    }

    #[test]
    fn ring_excludes_only_the_reserved_interval_and_addresses_above_40_bits() {
        let support = Support {
            graphics: false,
            ring_exclusion: Some((0x1000, 0x100)),
        };
        let mut p = private(0x800);
        p[32..36].copy_from_slice(&128u32.to_le_bytes());
        p[36..44].copy_from_slice(&0x1_0000_0000u64.to_le_bytes());
        for (address, allowed) in [
            (0u64, true),
            (0xfff, true),
            (0x1000, false),
            (0x10ff, false),
            (0x1100, true),
            (0xff_ffff_ffff, true),
            (0x100_0000_0000, false),
        ] {
            p[24..32].copy_from_slice(&address.to_le_bytes());
            let c = Configuration::select(33, Some(&p), 0xb, 1, support, false);
            assert_eq!(c.is_some(), allowed);
            if let Some(c) = c {
                assert_eq!(c.mode, Mode::Paging);
                assert_eq!(c.flags, 0x1a);
                assert!(c.creation_bit5);
                assert_eq!(
                    c.ring,
                    Some(Ring {
                        address,
                        size: 128,
                        handle: 0x1_0000_0000
                    })
                );
            }
        }
    }

    #[test]
    fn unset_mode_checks_padding_after_a_zero_length_release() {
        use crate::scheduler::monitored_fence::{encode, MAX_DWORDS};
        let mut words = [u32::MAX; MAX_DWORDS];
        for wide in [true, false] {
            assert_eq!(encode(Mode::Unset, wide, 1, 2, 228, &mut words), 0);
            assert_eq!(encode(Mode::Unset, wide, 1, 2, 4096, &mut words), 2);
            assert_eq!(words[..2], [0, 0]);
            assert!(words[2..].iter().all(|&w| w == u32::MAX));
        }
    }
}
