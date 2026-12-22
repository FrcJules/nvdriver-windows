//! Host half of `NV2080_CTRL_CMD_GPU_GET_INFO_V2` (`0x2080_0102`, `0x24c` B) on a
//! GSP client. R620 `621.47`: export record `140ede280`, entry `1404b0c50`
//! (`r8b = 1`), body `1404ad0d0`, case table `1404ae158` (0x49 entries).
//!
//! Host RM answers most indices itself and never asks the firmware for them. An
//! index the firmware owns is marked with bit 31 and the whole list is sent
//! once after the walk (`1404ae0af`). Sending an unmarked list to the firmware
//! is not something the stock host does.
//!
//! Only the cases below are derived. A list naming any other index is reported
//! as [`Outcome::Undecoded`] before the caller's buffer is touched.

use nv_win_abi::NvStatus;

pub const CMD: u32 = 0x2080_0102;
/// Record size at `140ede294`; one count word and 0x49 index/data pairs.
pub const SIZE: usize = 0x24c;
/// `1404ad12b`: `count - 1 > 0x48` is rejected; `1404ad218`: so is index 0x49.
pub const ENTRIES: u32 = 0x49;
/// `1404ae05e`. Set by the host on entries the firmware must fill.
pub const PHYSICAL: u32 = 0x8000_0000;

/// Resident static configuration offsets read through `140124c10`.
const CFG_QWORD_620: usize = 0x620;
const CFG_DWORD_628: usize = 0x628;
/// `140687e18`: the firmware-reported flag copied to owner `+5486`.
const CFG_OWNER_5486: usize = 0x614;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The host produced the final status. Nothing is sent to the firmware.
    Done(NvStatus),
    /// Every entry was accepted and at least one carries [`PHYSICAL`].
    Physical,
    /// The list names a case that has not been derived. The buffer is unchanged.
    Undecoded,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    /// `1404ae06a` directly: the cleared local is stored.
    Zero,
    /// `1404ad2b7`: the walk ends with 0x56 and the entry is not written.
    Unsupported,
    /// `1404ae047`, and `1404ad242` / `1404ad322` under V2.
    Firmware,
    /// `1404ad379`, `1404ad3ec`, `1404ad469`: a static configuration word,
    /// or the firmware when either selector field of the index is nonzero.
    Config(usize),
    /// `1404ade7a`: owner `+5486` as 0 or 1.
    Owner5486,
    Underived,
}

const fn case(low: u32) -> Case {
    match low {
        0x00 | 0x03 | 0x07 | 0x1e => Case::Zero,
        0x05 | 0x06 | 0x19 | 0x1d => Case::Unsupported,
        0x0f | 0x10 | 0x21 | 0x23 | 0x24 | 0x26 | 0x33 => Case::Firmware,
        0x01 => Case::Config(CFG_QWORD_620),
        0x02 => Case::Config(CFG_QWORD_620 + 4),
        0x1b => Case::Config(CFG_DWORD_628),
        0x3b => Case::Owner5486,
        _ => Case::Underived,
    }
}

fn rd32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn wr32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

/// Walk the list as `1404ad201..1404ae08d` does for a GSP client. `config` is the
/// resident static configuration filled by the firmware's init reply.
pub fn host_pass(params: &mut [u8], config: &[u8; 0x650]) -> Outcome {
    if params.len() != SIZE {
        return Outcome::Undecoded;
    }
    let count = rd32(params, 0);
    if count.wrapping_sub(1) > ENTRIES - 1 {
        return Outcome::Done(NvStatus::INVALID_ARGUMENT);
    }
    let count = count as usize;
    // The walk stops at the first rejected entry, so later ones are never read.
    for i in 0..count {
        let low = rd32(params, 4 + i * 8) & 0x00ff_ffff;
        if low >= ENTRIES {
            break;
        }
        match case(low) {
            Case::Underived => return Outcome::Undecoded,
            Case::Unsupported => break,
            _ => {}
        }
    }
    let mut physical = false;
    for i in 0..count {
        let at = 4 + i * 8;
        let index = rd32(params, at);
        let low = index & 0x00ff_ffff;
        if low >= ENTRIES {
            return Outcome::Done(NvStatus::INVALID_ARGUMENT);
        }
        // 1404ad22b..1404ad236: bits 30:28 and 27:24.
        let selected = index & 0x7f00_0000 != 0;
        let data = match case(low) {
            Case::Zero => 0,
            Case::Unsupported => return Outcome::Done(NvStatus::NOT_SUPPORTED),
            Case::Config(off) if !selected => rd32(config, off),
            Case::Owner5486 => u32::from(config[CFG_OWNER_5486] != 0),
            Case::Firmware | Case::Config(_) => {
                wr32(params, at, index | PHYSICAL);
                physical = true;
                0
            }
            Case::Underived => return Outcome::Undecoded,
        };
        wr32(params, at + 4, data);
    }
    if physical {
        Outcome::Physical
    } else {
        Outcome::Done(NvStatus::OK)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(indices: &[u32]) -> [u8; SIZE] {
        let mut p = [0xa5u8; SIZE];
        wr32(&mut p, 0, indices.len() as u32);
        for (i, &index) in indices.iter().enumerate() {
            wr32(&mut p, 4 + i * 8, index);
        }
        p
    }

    fn config() -> [u8; 0x650] {
        let mut c = [0u8; 0x650];
        c[0x620..0x628].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        wr32(&mut c, 0x628, 0x99aa_bbcc);
        c
    }

    #[test]
    fn owner_flag_is_answered_without_the_firmware() {
        // The request nvoglv64 621.47 issues during physical device enumeration.
        let mut cfg = config();
        let mut p = list(&[0x3b]);
        assert_eq!(host_pass(&mut p, &cfg), Outcome::Done(NvStatus::OK));
        assert_eq!((rd32(&p, 4), rd32(&p, 8)), (0x3b, 0));
        cfg[0x614] = 0x80;
        let mut p = list(&[0x3b]);
        assert_eq!(host_pass(&mut p, &cfg), Outcome::Done(NvStatus::OK));
        assert_eq!((rd32(&p, 4), rd32(&p, 8)), (0x3b, 1));
    }

    #[test]
    fn count_and_index_bounds_match_the_walk() {
        let cfg = config();
        for count in [0u32, 0x4a, u32::MAX] {
            let mut p = list(&[]);
            wr32(&mut p, 0, count);
            assert_eq!(
                host_pass(&mut p, &cfg),
                Outcome::Done(NvStatus::INVALID_ARGUMENT)
            );
        }
        // Entries before the bad index are already written; later ones are not read.
        let mut p = list(&[0x3b, 0x49, 0x04]);
        assert_eq!(
            host_pass(&mut p, &cfg),
            Outcome::Done(NvStatus::INVALID_ARGUMENT)
        );
        assert_eq!(rd32(&p, 8), 0);
        assert_eq!(rd32(&p, 16), 0xa5a5_a5a5);
        let mut p = list(&[0x00ff_ffff]);
        assert_eq!(
            host_pass(&mut p, &cfg),
            Outcome::Done(NvStatus::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn unsupported_ends_the_walk_before_its_store() {
        let cfg = config();
        for index in [0x05, 0x06, 0x19, 0x1d] {
            let mut p = list(&[0x00, index, 0x04]);
            assert_eq!(
                host_pass(&mut p, &cfg),
                Outcome::Done(NvStatus::NOT_SUPPORTED)
            );
            assert_eq!(rd32(&p, 8), 0);
            assert_eq!(rd32(&p, 16), 0xa5a5_a5a5);
        }
    }

    #[test]
    fn configuration_words_and_selected_variants() {
        let cfg = config();
        let mut p = list(&[0x01, 0x02, 0x1b, 0x1e]);
        assert_eq!(host_pass(&mut p, &cfg), Outcome::Done(NvStatus::OK));
        assert_eq!(rd32(&p, 8), 0x5566_7788);
        assert_eq!(rd32(&p, 16), 0x1122_3344);
        assert_eq!(rd32(&p, 24), 0x99aa_bbcc);
        assert_eq!(rd32(&p, 32), 0);
        // A nonzero selector field moves the same index to the firmware.
        let mut p = list(&[0x0100_0001, 0x1000_001b]);
        assert_eq!(host_pass(&mut p, &cfg), Outcome::Physical);
        assert_eq!((rd32(&p, 4), rd32(&p, 8)), (0x8100_0001, 0));
        assert_eq!((rd32(&p, 12), rd32(&p, 16)), (0x9000_001b, 0));
    }

    #[test]
    fn firmware_entries_are_marked_and_host_entries_stay_answered() {
        let cfg = config();
        let mut p = list(&[0x3b, 0x23, 0x0f, 0x01]);
        assert_eq!(host_pass(&mut p, &cfg), Outcome::Physical);
        assert_eq!((rd32(&p, 4), rd32(&p, 8)), (0x3b, 0));
        assert_eq!((rd32(&p, 12), rd32(&p, 16)), (0x8000_0023, 0));
        assert_eq!((rd32(&p, 20), rd32(&p, 24)), (0x8000_000f, 0));
        assert_eq!((rd32(&p, 28), rd32(&p, 32)), (0x01, 0x5566_7788));
    }

    #[test]
    fn underived_lists_and_other_sizes_are_left_untouched() {
        let cfg = config();
        let mut p = list(&[0x3b, 0x04]);
        let before = p;
        assert_eq!(host_pass(&mut p, &cfg), Outcome::Undecoded);
        assert_eq!(p, before);
        let mut short = [0u8; 0x244];
        wr32(&mut short, 0, 1);
        wr32(&mut short, 4, 0x3b);
        assert_eq!(host_pass(&mut short, &cfg), Outcome::Undecoded);
        // An underived index behind a terminating entry is never reached.
        let mut p = list(&[0x05, 0x04]);
        assert_eq!(
            host_pass(&mut p, &cfg),
            Outcome::Done(NvStatus::NOT_SUPPORTED)
        );
    }
}
