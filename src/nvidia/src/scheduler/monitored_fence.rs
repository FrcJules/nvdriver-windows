//! 621.01 Y08/Y09 `DxgkDdiSignalMonitoredFence` packet encoder
//! (`14188f9e0`, `14190dc60`, `140e1ea30`, `140e1ebd0`, REA 1031 `monfence1031.out`).
//!
//! Pure `#![no_std]` encoder: selects the exact subchannel semaphore release
//! sequence by engine mode (`14190de86`) and capability second-QWORD bit 26
//! (`wide_signal`, `140e1eaec`), and appends two zero DWORDs when the
//! post-emission cursor lands exactly on a 4 KiB page boundary (`14190de9d`).

/// Minimum DMA buffer capacity (`14190de6a..de84`: `floor(dma_size / 4) > 10`).
pub const MIN_DMA_BYTES: u32 = 44;

/// Maximum DWORDs emitted by `encode` (9 DW for 64-bit mode 1/2 + 2 DW page padding).
pub const MAX_DWORDS: usize = 11;

/// Queue engine mode (`queue + 0xe24` at `14190de86..de98`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Mode {
    /// 14190c560 initializes this before any configuration is applied.
    Unset = 0,
    Graphics3D = 1,
    Compute = 2,
    Copy = 3,
    Paging = 4,
}

/// Fresh signal-private data at 14190ddbf. A continuation can point
/// into a larger Present and must keep that command's header intact.
pub const PRIVATE_BYTES: usize = 0x590;

#[inline(never)]
pub fn initialize_private(
    data: &mut [u8; PRIVATE_BYTES],
    cursor: usize,
    dma_va: u64,
    adapter: usize,
    device: usize,
) {
    let next = data.as_ptr() as usize + PRIVATE_BYTES;
    data.fill(0);
    data[8..16].copy_from_slice(&cursor.to_le_bytes());
    data[0x38..0x40].copy_from_slice(&dma_va.to_le_bytes());
    data[..4].copy_from_slice(&5u32.to_le_bytes());
    data[0x140..0x148].copy_from_slice(&adapter.to_le_bytes());
    data[0x148..0x150].copy_from_slice(&device.to_le_bytes());
    data[0x100..0x108].copy_from_slice(&next.to_le_bytes());
    // +228 inherits the zero-initialized context field C+6c for the
    // ordinary context. No nonzero producer has been verified yet.
}

/// Returns `true` iff `dma_size` satisfies `14190de6a..de84` (`floor(dma_size / 4) > 10`).
#[inline]
pub const fn has_sufficient_dma(dma_size: u32) -> bool {
    (dma_size / 4) > 10
}

/// Encodes the exact 621.01 monitored-fence GPU release packet into `out` and
/// returns the total DWORD count written (including 2 zero DWORDs when the
/// post-emission cursor lands on a 4 KiB page boundary).
#[inline(never)]
pub fn encode(
    mode: Mode,
    wide64: bool,
    gpu_va: u64,
    value: u64,
    cursor_addr: usize,
    out: &mut [u32; MAX_DWORDS],
) -> usize {
    let al = gpu_va as u32;
    let ah = (gpu_va >> 32) as u32;
    let vl = value as u32;
    let vh = (value >> 32) as u32;

    let mut n = match (mode, wide64) {
        // An unset mode reaches the diagnostic return. The enclosing
        // handler still checks its unchanged cursor for page padding.
        (Mode::Unset, _) => 0,
        // Mode 1 (3D/Graphics): 140e1ef3c (32-bit) / 140e1eea1 (64-bit)
        (Mode::Graphics3D, false) => {
            out[0] = 0x2002_06c0;
            out[1] = ah;
            out[2] = al;
            out[3] = 0x2002_06c2;
            out[4] = vl;
            out[5] = 0x1000_f010;
            out[6] = 0x2001_06c3;
            out[7] = 0x0000_f003;
            8
        }
        (Mode::Graphics3D, true) => {
            out[0] = 0x2004_0056;
            out[1] = vl;
            out[2] = vh;
            out[3] = al;
            out[4] = ah;
            out[5] = 0x2001_005a;
            out[6] = 0x0800_403c;
            out[7] = 0x2001_005a;
            out[8] = 0x1000_003f;
            9
        }
        // Mode 2 (Compute): 140e1edf1 (32-bit) / 140e1ed56 (64-bit)
        (Mode::Compute, false) => {
            out[0] = 0x2002_26c0;
            out[1] = ah;
            out[2] = al;
            out[3] = 0x2002_26c2;
            out[4] = vl;
            out[5] = 0x1000_0000;
            out[6] = 0x2001_26c3;
            out[7] = 0x0000_0003;
            8
        }
        (Mode::Compute, true) => {
            out[0] = 0x2004_2056;
            out[1] = vl;
            out[2] = vh;
            out[3] = al;
            out[4] = ah;
            out[5] = 0x2001_205a;
            out[6] = 0x0000_1010;
            out[7] = 0x2001_205a;
            out[8] = 0x0000_2003;
            9
        }
        // Modes 3/4 (Copy/Paging): 140e1ecb4 (32-bit) / 140e1ec40 (64-bit)
        (Mode::Copy | Mode::Paging, false) => {
            out[0] = 0x2002_8090;
            out[1] = ah;
            out[2] = al;
            out[3] = 0x2001_8092;
            out[4] = vl;
            out[5] = 0x2001_80c0;
            out[6] = 0x0000_004c;
            7
        }
        (Mode::Copy | Mode::Paging, true) => {
            out[0] = 0x2004_8090;
            out[1] = ah;
            out[2] = al;
            out[3] = vl;
            out[4] = vh;
            out[5] = 0x2001_80c0;
            out[6] = 0x0800_004c;
            7
        }
    };

    // 14190de9d..14190decc: append two zero DWORDs iff post-emission cursor lands on page boundary.
    if (cursor_addr.wrapping_add(n * 4) & 0xfff) == 0 {
        out[n] = 0;
        out[n + 1] = 0;
        n += 2;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dma_capacity_threshold_requires_at_least_44_bytes() {
        assert!(!has_sufficient_dma(0));
        assert!(!has_sufficient_dma(32));
        assert!(!has_sufficient_dma(40));
        assert!(!has_sufficient_dma(43));
        assert!(has_sufficient_dma(44));
        assert!(has_sufficient_dma(64));
    }

    #[test]
    fn all_six_mode_width_encodings_match_621_01_rea_1031() {
        let va = 0x0000_00aa_bbcc_ddee;
        let val = 0x1234_5678_9abc_def0;
        let (ah, al) = (0x0000_00aa, 0xbbcc_ddee);
        let (vh, vl) = (0x1234_5678, 0x9abc_def0);
        let mut out = [0u32; MAX_DWORDS];

        assert_eq!(encode(Mode::Graphics3D, false, va, val, 0x100, &mut out), 8);
        assert_eq!(
            out[..8],
            [
                0x2002_06c0,
                ah,
                al,
                0x2002_06c2,
                vl,
                0x1000_f010,
                0x2001_06c3,
                0x0000_f003
            ]
        );

        assert_eq!(encode(Mode::Graphics3D, true, va, val, 0x100, &mut out), 9);
        assert_eq!(
            out[..9],
            [
                0x2004_0056,
                vl,
                vh,
                al,
                ah,
                0x2001_005a,
                0x0800_403c,
                0x2001_005a,
                0x1000_003f
            ]
        );

        assert_eq!(encode(Mode::Compute, false, va, val, 0x100, &mut out), 8);
        assert_eq!(
            out[..8],
            [
                0x2002_26c0,
                ah,
                al,
                0x2002_26c2,
                vl,
                0x1000_0000,
                0x2001_26c3,
                0x0000_0003
            ]
        );

        assert_eq!(encode(Mode::Compute, true, va, val, 0x100, &mut out), 9);
        assert_eq!(
            out[..9],
            [
                0x2004_2056,
                vl,
                vh,
                al,
                ah,
                0x2001_205a,
                0x0000_1010,
                0x2001_205a,
                0x0000_2003
            ]
        );

        assert_eq!(encode(Mode::Copy, false, va, val, 0x100, &mut out), 7);
        assert_eq!(
            out[..7],
            [
                0x2002_8090,
                ah,
                al,
                0x2001_8092,
                vl,
                0x2001_80c0,
                0x0000_004c
            ]
        );

        assert_eq!(encode(Mode::Paging, true, va, val, 0x100, &mut out), 7);
        assert_eq!(
            out[..7],
            [0x2004_8090, ah, al, vl, vh, 0x2001_80c0, 0x0800_004c]
        );
    }

    #[test]
    fn page_boundary_padding_triggers_only_when_post_cursor_is_page_aligned() {
        let mut out = [0xffff_ffffu32; MAX_DWORDS];
        // 28 B packet starting at 0xfe4 lands at 0x1000 -> padded to 36 B (9 DW).
        assert_eq!(encode(Mode::Copy, true, 0x1000, 1, 0xfe4, &mut out), 9);
        assert_eq!((out[7], out[8]), (0, 0));
        // Crossing without landing on 0x1000 (0xfe8 -> 0x1004) does NOT pad.
        assert_eq!(encode(Mode::Copy, true, 0x1000, 1, 0xfe8, &mut out), 7);

        // 32 B packet starting at 0xfe0 lands at 0x1000 -> padded to 40 B (10 DW).
        assert_eq!(
            encode(Mode::Graphics3D, false, 0x1000, 1, 0xfe0, &mut out),
            10
        );
        assert_eq!((out[8], out[9]), (0, 0));

        // 36 B packet starting at 0xfdc lands at 0x1000 -> padded to 44 B (11 DW).
        assert_eq!(
            encode(Mode::Graphics3D, true, 0x1000, 1, 0xfdc, &mut out),
            11
        );
        assert_eq!((out[9], out[10]), (0, 0));
    }
}
