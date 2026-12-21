//! R620 software Present, 140e9ab40 slot +30. Inputs are prepared copy
//! records. The caller owns allocation validation, writer selection,
//! residency and the outer pass bits of the multipass offset.
use crate::paging::manager::INSUFFICIENT_DMA;
use nv_win_abi::NtStatus;

const INDEX_MASK: u32 = 0x1ffff;

#[derive(Clone, Copy)]
pub struct Surface {
    /// Effective address after any opening and subresource adjustments.
    pub base: u64,
    pub pitch: u32,
    pub width: u32,
    pub height: u32,
    /// Selected layout halfword, or None for pitch-linear addressing.
    pub block: Option<u16>,
    /// Effective rotation, zero when the descriptor disables rotation.
    pub rotation: u8,
    /// Already converted by allocation::legacy_format.
    pub legacy_format: u32,
}

impl Surface {
    fn setup(&self, dst: bool, out: &mut [u32]) -> usize {
        let Some(block) = self.block else {
            out[..2].copy_from_slice(&[0x2001_8104 + u32::from(dst), self.pitch]);
            return 2;
        };
        let layout = u32::from(block) & 0xfff;
        out[..9].copy_from_slice(&[
            if dst { 0x2005_81c3 } else { 0x2005_81ca },
            0x1000 | layout,
            self.width,
            self.height,
            1 << (layout >> 8),
            0,
            if dst { 0x2002_8102 } else { 0x2002_8100 },
            (self.base >> 32) as u32,
            self.base as u32,
        ]);
        9
    }

    // 1415e7650 followed by the signed clamp in 1419bcec0.
    fn rotate(&self, rect: [i32; 4]) -> [i32; 4] {
        let [l, t, r, b] = rect;
        let (w, h) = (self.width as i32, self.height as i32);
        match self.rotation {
            0 => return rect,
            1 => [t, h.wrapping_sub(r), b, h.wrapping_sub(l)],
            2 => [
                w.wrapping_sub(r),
                h.wrapping_sub(b),
                w.wrapping_sub(l),
                h.wrapping_sub(t),
            ],
            3 => [w.wrapping_sub(b), l, w.wrapping_sub(t), r],
            _ => rect,
        }
        .map(|v| v.max(0))
    }

    fn position(&self, dst: bool, x: i32, y: i32, bytes: u32) -> [u32; 3] {
        let method = u32::from(dst) * 2;
        if self.block.is_some() {
            return [0x2002_81d1 + method, x as u32, y as u32];
        }
        // The byte displacement wraps at 32 bits before the 64-bit addition.
        let offset = (x as u32)
            .wrapping_mul(bytes)
            .wrapping_add((y as u32).wrapping_mul(self.pitch));
        let addr = self.base.wrapping_add(u64::from(offset));
        [0x2002_8100 + method, (addr >> 32) as u32, addr as u32]
    }
}

pub struct Blit {
    pub src: Surface,
    pub dst: Surface,
    pub src_origin: [i32; 2],
    pub dst_origin: [i32; 2],
    pub element_bytes: u32,
    pub format_remap: bool,
}

impl Blit {
    fn remap(&self) -> u32 {
        let order = if self.format_remap && self.src.legacy_format & self.dst.legacy_format == 0 {
            0x3012
        } else {
            0x3210
        };
        let components = match self.element_bytes {
            2 => 0x110,
            3 => 0x220,
            4 => 0x330,
            6 => 0x221,
            8 => 0x331,
            12 => 0x223,
            16 => 0x333,
            _ => 0,
        };
        (components << 16) | order
    }

    /// Emit one writer pass, returning status and DWORDs consumed, including
    /// any partial output. Success leaves the progress word for the outer
    /// controller. Optional origins override the shared destination origin.
    pub fn emit(
        &self,
        rects: &[[i32; 4]],
        origins: Option<&[[i32; 2]]>,
        progress: &mut u32,
        out: &mut [u32],
    ) -> (NtStatus, usize) {
        if (self.src.pitch >= 0x40000 && self.src.height > 1)
            || (self.dst.pitch >= 0x40000 && self.dst.height > 1)
            || origins.is_some_and(|v| v.len() < rects.len())
        {
            return (NtStatus::INVALID_PARAMETER, 0);
        }
        if out.len() <= 32 {
            return (INSUFFICIENT_DMA, 0);
        }
        let mut used = self.src.setup(false, out);
        used += self.dst.setup(true, &mut out[used..]);
        out[used..used + 2].copy_from_slice(&[0x2001_81c2, self.remap()]);
        used += 2;
        let launch = 0x606
            | (u32::from(self.src.block.is_none()) << 7)
            | (u32::from(self.dst.block.is_none()) << 8);
        let first = (*progress & INDEX_MASK) as usize;
        for (i, &rect) in rects.iter().enumerate().skip(first) {
            if out.len() - used <= 11 {
                *progress = (*progress & !INDEX_MASK) | i as u32;
                return (INSUFFICIENT_DMA, used);
            }
            let [dx, dy] = origins.map_or(self.dst_origin, |v| v[i]);
            let x = self.src_origin[0].wrapping_sub(dx);
            let y = self.src_origin[1].wrapping_sub(dy);
            let [l, t, r, b] = self.src.rotate([
                rect[0].wrapping_add(x),
                rect[1].wrapping_add(y),
                rect[2].wrapping_add(x),
                rect[3].wrapping_add(y),
            ]);
            let [dl, dt, _, _] = self.dst.rotate(rect);
            let packet = &mut out[used..used + 11];
            packet[..3].copy_from_slice(&[
                0x2002_8106,
                r.wrapping_sub(l) as u32,
                b.wrapping_sub(t) as u32,
            ]);
            packet[3..6].copy_from_slice(&self.src.position(false, l, t, self.element_bytes));
            packet[6..9].copy_from_slice(&self.dst.position(true, dl, dt, self.element_bytes));
            packet[9..].copy_from_slice(&[0x2001_80c0, launch]);
            used += 11;
        }
        (NtStatus::SUCCESS, used)
    }
}
