//! Input and status contracts for the R620 software-scheduled Present DDIs.
use nv_win_abi::NtStatus;

pub mod copy;

pub const COPY_FLAGS: u32 = 3;
pub const OVERLAY: u32 = 1 << 12;
pub const PRIVATE_BYTES: usize = 0xc7;

/// Openings inspected at 14194CD1A..CE85. The SW method always
/// inspects plane zero for a multi-plane flip, even if it is disabled.
#[derive(Clone, Copy)]
pub enum Selection {
    Slots(&'static [usize]),
    FirstPlane,
}

pub const fn selection(flags: u32) -> Selection {
    if flags & (1 << 13) != 0 {
        Selection::Slots(&[0])
    } else if flags & OVERLAY != 0 {
        Selection::FirstPlane
    } else if flags & 4 != 0 {
        Selection::Slots(&[1])
    } else if flags & 1 != 0 {
        Selection::Slots(&[1, 2])
    } else {
        Selection::Slots(&[2])
    }
}

/// 14194CE85. These are normalized private selectors at allocation
/// +75..77, before conversion to WDDM segment masks.
pub fn permits_present(input: &super::AllocationInput) -> bool {
    let s = input.policy.selectors;
    (s.read | s.write | s.preferred) & 0x80 == 0
}

/// 14194CF52. The caller checks that both pointer and length are supplied.
/// Only the first 16 bytes are needed and the field at +4 is not a version.
pub fn valid_header(size: u32, header: &[u8]) -> bool {
    size == PRIVATE_BYTES as u32
        && header.len() >= 16
        && header[..4] == 0x4e56_4441u32.to_le_bytes()
        && header[6..8] == 1u16.to_le_bytes()
        && header[8..12] == size.to_le_bytes()
        && header[12..16] != [0; 4]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Blt,
    ColorFill,
    Flip,
}

impl Operation {
    /// 14194CC5C and 14194D2A9. RedirectedFlip and Flip form one choice.
    pub fn select(flags: u32) -> Result<Self, NtStatus> {
        match (flags & COPY_FLAGS, flags & (4 | (1 << 13)) != 0) {
            (1, false) => Ok(Self::Blt),
            (2, false) => Ok(Self::ColorFill),
            (0, true) => Ok(Self::Flip),
            _ => Err(NtStatus::INVALID_PARAMETER),
        }
    }
}

/// Common outer filter at 1418837CD and 14188DF3B. Insufficient DMA
/// space retains its status even when the diagnostic path differs.
pub const fn finish(status: NtStatus) -> NtStatus {
    match status.raw() as u32 {
        0..=0x7fff_ffff
        | 0xc000_0008
        | 0xc000_0017
        | 0xc000_001d
        | 0xc000_0096
        | 0xc000_009a
        | 0xc01e_0001
        | 0xc01e_0008
        | 0xc01e_0200 => status,
        _ => NtStatus::ILLEGAL_INSTRUCTION,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn present_status_boundary() {
        let preserved = [
            0xc000_0008,
            0xc000_0017,
            0xc000_001d,
            0xc000_0096,
            0xc000_009a,
            0xc01e_0001,
            0xc01e_0008,
            0xc01e_0200,
        ];
        for raw in (0xc000_0000u32..0xc000_00a0)
            .chain(0xc01e_0000..0xc01e_0205)
            .chain([0, 1, 0x103, 0x7fff_ffff, 0x8000_0000, 0xc000_00bb, u32::MAX])
        {
            let expected = if raw <= i32::MAX as u32 || preserved.contains(&raw) {
                raw
            } else {
                0xc000_001d
            };
            assert_eq!(finish(NtStatus(raw as i32)).raw() as u32, expected);
        }
    }

    #[test]
    fn private_input_uses_exact_size_and_a_nonzero_tag() {
        let mut header = [0u8; 16];
        header[..4].copy_from_slice(&0x4e56_4441u32.to_le_bytes());
        header[4..8].copy_from_slice(&0x0001_9966u32.to_le_bytes());
        header[8..12].copy_from_slice(&199u32.to_le_bytes());
        header[15] = 0x80;
        assert!(valid_header(199, &header));
        for n in 0..16 {
            assert!(!valid_header(199, &header[..n]));
        }
        for size in [0u32, 1, 15, 16, 198, 200, u32::MAX] {
            header[8..12].copy_from_slice(&size.to_le_bytes());
            assert!(!valid_header(size, &header));
        }
    }
}
