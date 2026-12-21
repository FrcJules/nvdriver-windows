//! R620 M.vA0 (1419cb570) fresh, unscaled 32-bit Blt. Only use this
//! writer after selection, for distinct allocations, equal rectangles,
//! unit XY multipliers, no transforms and no per-rectangle anchor array.
//! The dispatcher owns scratch, pass selection and final progress.

use super::Prepared;
use crate::paging::manager::INSUFFICIENT_DMA;
use nv_win_abi::NtStatus;

const INDEX: u32 = 0x1ffff;

pub struct Blit<'a> {
    pub src: &'a Prepared<'a>,
    pub dst: &'a Prepared<'a>,
    pub granularity: u32,
    pub src_origin: [i32; 2],
    pub dst_origin: [i32; 2],
}

// 1419caa81 and 1419cac82. For the plain operation the two independent
// tables yield the same format codes. These are private format selectors.
fn format(value: u32) -> Option<u32> {
    Some(match value {
        7 | 0x88 => 0xcf,
        9 | 0x8a => 0xe6,
        0x20 | 0x59 => 0xd5,
        0x35 => 0xdf,
        0x36 | 0x8b => 0xd1,
        _ => return None,
    })
}

// 1419c9890 / 1419c90c0. Width is derived from the selected grid for
// block-linear layouts, but the original surface height is preserved.
fn setup(p: &Prepared<'_>, granularity: u32, format: u32, dst: bool, out: &mut [u32]) {
    let r = p.record();
    let out = if dst {
        out[..5].copy_from_slice(&[0x2001_6080, format, 0x2002_6083, 1, 0]);
        &mut out[5..]
    } else {
        out[..4].copy_from_slice(&[0x2001_608c, format, 0x2001_608f, 1]);
        &mut out[4..]
    };
    let method = if dst { 0x6080 } else { 0x608c };
    let width = if p.tiled() {
        // The caller established a four-byte element size.
        let (columns, block) = p.block_layout(granularity / 4);
        out[..4].copy_from_slice(&[
            0x2001_0001 + method,
            0,
            0x2001_0002 + method,
            u32::from(block) & 0x770,
        ]);
        16 * u32::from(columns)
    } else {
        out[..4].copy_from_slice(&[0x2001_0001 + method, 1, 0x2001_0005 + method, r.pitch]);
        r.width
    };
    out[4..10].copy_from_slice(&[
        0x2002_0006 + method,
        width,
        r.height,
        0x2002_0008 + method,
        (r.base >> 32) as u32,
        r.base as u32,
    ]);
}

impl Blit<'_> {
    /// Returns None for inputs outside this writer's verified domain.
    /// The returned count includes setup and any emitted rectangle prefix.
    pub fn emit(
        &self,
        rects: &[[i32; 4]],
        progress: &mut u32,
        out: &mut [u32],
    ) -> Option<(NtStatus, usize)> {
        if rects.len() > INDEX as usize + 1
            || [self.src, self.dst]
                .iter()
                .any(|p| p.record().element_bytes != 4 || p.metadata.selectors[1] != 0)
        {
            return None;
        }
        if out.len() <= 60 {
            return Some((INSUFFICIENT_DMA, 0));
        }
        let src = self.src.metadata.surface.words[2];
        let dst = self.dst.metadata.surface.words[2];
        if src != dst {
            return None;
        }
        let Some(fmt) = format(src) else {
            return Some((NtStatus::INVALID_PARAMETER, 0));
        };
        out[..2].copy_from_slice(&[0x2001_6221, 0]);
        setup(self.src, self.granularity, fmt, false, &mut out[2..16]);
        setup(self.dst, self.granularity, fmt, true, &mut out[16..31]);
        // Fresh scratch has FFFF at +150. Initialize the operation before
        // the two 32.32 increments. A short pass skips restoration.
        out[31..41].copy_from_slice(&[
            0x2001_60a4,
            0,
            0x2001_60a7,
            0,
            0x2001_60ab,
            3,
            0x2001_6223,
            1,
            0x2001_6222,
            0,
        ]);
        let temp = self.dst.metadata.surface.words[0] & 4 != 0;
        let mut used = 41;
        if temp {
            out[used..used + 2].copy_from_slice(&[0x2001_60b8, 0x11]);
            used += 2;
        }
        out[used..used + 6].copy_from_slice(&[0x2002_6230, 0, 1, 0x2002_6232, 0, 1]);
        used += 6;
        let first = (*progress & INDEX) as usize;
        for (i, &[l, t, r, b]) in rects.iter().enumerate().skip(first) {
            if out.len() - used <= if temp { 12 } else { 10 } {
                *progress = (*progress & !INDEX) | i as u32;
                return Some((INSUFFICIENT_DMA, used));
            }
            let offset = |axis: usize, value: i32| {
                self.src_origin[axis].wrapping_add(value.wrapping_sub(self.dst_origin[axis])) as u32
            };
            out[used..used + 10].copy_from_slice(&[
                0x2004_622c,
                l as u32,
                t as u32,
                r.wrapping_sub(l) as u32,
                b.wrapping_sub(t) as u32,
                0x2004_6234,
                0x8000_0000,
                offset(0, l),
                0x8000_0000,
                offset(1, t),
            ]);
            used += 10;
        }
        if temp {
            out[used..used + 2].copy_from_slice(&[0x2001_60b8, 0]);
            used += 2;
        }
        Some((NtStatus::SUCCESS, used))
    }
}
