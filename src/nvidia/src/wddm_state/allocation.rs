//! R620 WDDM allocation ownership (621.01). The OS reference returned
//! by AcquireHandleData and the persistent references here are independent.

pub mod access;
pub mod layout;
pub mod placement;
pub mod present;
pub mod query;

use super::AllocationInput;
use core::sync::atomic::{AtomicU32, Ordering};
use nv_win_abi::NtStatus;

/// One reference on construction, one while linked to the adapter, and
/// one for every device binding. No dependency on a global slot number.
pub struct References(AtomicU32);

impl References {
    /// 1418cd3fe, initial V08 on the zeroed object.
    pub const fn construction() -> Self {
        Self(AtomicU32::new(1))
    }

    /// 140dee990. The caller owns an existing reference or holds the
    /// registry lock and has established membership before retaining.
    pub fn retain(&self) -> bool {
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                if n == 0 {
                    None
                } else {
                    n.checked_add(1)
                }
            })
            .is_ok()
    }

    /// 140dfc3c0. Only the caller observing the transition to zero
    /// may retire storage. Unregistration and finalization are distinct.
    #[must_use]
    pub fn release(&self) -> bool {
        self.0
            .try_update(Ordering::AcqRel, Ordering::Relaxed, |n| n.checked_sub(1))
            == Ok(1)
    }

    pub fn count(&self) -> u32 {
        self.0.load(Ordering::Acquire)
    }
}

pub const SUBRESOURCE: u64 = 1 << 51;

/// 1418d38ea, prior to inspecting the private data pointer.
pub fn validate_mode(flags: u64, mode: u32) -> Result<(), NtStatus> {
    if mode > 1 || (mode == 1 && flags & SUBRESOURCE == 0) {
        return Err(NtStatus::INVALID_PARAMETER);
    }
    Ok(())
}

/// 1418d392d..3954. Use caller data before reconstruction.
pub fn validate_private(
    data: &[u8; AllocationInput::PRIVATE_BYTES],
    device_c0: bool,
) -> Result<(), NtStatus> {
    if data[0x21] & 0x80 != 0 && data[0x16] & 0x80 != 0 && device_c0 {
        return Err(NtStatus::INVALID_PARAMETER);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_both_subresource_modes_and_callers_original_flags() {
        for flags in [0, SUBRESOURCE, 1 << 50, 1 << 52, u64::MAX] {
            for mode in [0, 1, 2, u32::MAX] {
                assert_eq!(
                    validate_mode(flags, mode).is_ok(),
                    mode == 0 || mode == 1 && flags & SUBRESOURCE != 0
                );
            }
        }
        for bits in 0..8 {
            let mut p = [0u8; AllocationInput::PRIVATE_BYTES];
            if bits & 1 != 0 {
                p[0x21] = 0x80;
            }
            if bits & 2 != 0 {
                p[0x16] = 0x80;
            }
            assert_eq!(validate_private(&p, bits & 4 != 0).is_err(), bits == 7);
        }
    }
}

/// 621.01 140dfbd10. This conversion is not the inverse of
/// standard_format. Several private selectors share one D3D format.
pub fn legacy_format(selector: u32, alternate: u32) -> u32 {
    match selector {
        0 if alternate != 0 => alternate,
        0 | 0x24 => 28,
        1 => 81,
        3 => 25,
        4 => 24,
        5 => 26,
        6 => 23,
        7 | 0x87 | 0x88 => 21,
        9 | 0xa | 0x89 | 0x8a => 22,
        0xb => 34,
        0xf => 41,
        0x10 => u32::from_le_bytes(*b"DXT1"),
        0x11 => u32::from_le_bytes(*b"DXT2"),
        0x12 => u32::from_le_bytes(*b"DXT4"),
        0x16 => 80,
        0x17 | 0x18 | 0x3b => 75,
        0x19 => 77,
        0x20 | 0x58 | 0x59 => 32,
        0x21 => u32::from_le_bytes(*b"YUY2"),
        0x22 => u32::from_le_bytes(*b"UYVY"),
        0x23 => u32::from_le_bytes(*b"AYUV"),
        0x25 if alternate == 0x28 => 0x28,
        0x25 => 51,
        0x27 => 64,
        0x28 => u32::from_le_bytes(*b"3x16"),
        0x29 => 113,
        0x2a => 36,
        0x2b => 114,
        0x2c => 112,
        0x2d => 116,
        0x2f => u32::from_le_bytes(*b"RGBG"),
        0x32 => 115,
        0x35 => 35,
        0x36 | 0x56 => 31,
        0x37 => 111,
        0x38 => 82,
        0x3f => u32::from_le_bytes(*b"ATI2"),
        0x40 => u32::from_le_bytes(*b"ATI1"),
        0x41 => 100,
        0x43 => u32::from_le_bytes(*b"3x11"),
        0x8b => 119,
        _ => 0,
    }
}

type Private = [u8; AllocationInput::PRIVATE_BYTES];

/// The seven dwords published at +08..23 by 1418cd590.
#[derive(Debug, PartialEq, Eq)]
pub struct Description {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub multisample: [u32; 2],
    pub refresh: [u32; 2],
}

/// Normalized, allocation-owned A+20 surface. Capture once before Create
/// overwrites the private buffer. No pointer into caller storage survives.
#[derive(Clone, Copy)]
pub struct Surface {
    words: [u32; 16],
}

impl Surface {
    pub fn capture(p: &Private) -> Self {
        let mut words = [0; 16];
        for (i, n) in words.iter_mut().enumerate() {
            *n = read(p, 0x20 + i * 4);
        }
        // 1418ca34d..3fa. Limit the original fields in constructor
        // order, including the signed twelve-bit format.
        words[2] = ((words[2] << 20) as i32 >> 20) as u32;
        words[6] = (words[6] & 0xffff).max(1);
        words[7] = (words[7] & 0xff).max(1);
        words[8] = words[8].max(1) & 0xfff;
        for i in [10, 11, 14, 15] {
            words[i] &= 0xf;
        }
        Self { words }
    }

    pub fn describe(&self, alternate_height: Option<u32>, interface_version: u32) -> Description {
        let w = &self.words;
        let refresh_fix = w[0] == 5 && w[2] == 0x2a;
        let convert = refresh_fix
            || (w[0] == 0x804 && matches!(w[2], 0x2a | 0x36))
            || (w[0] == 0x8015 && w[2] == 0x36 && interface_version >= 0x2200);
        Description {
            width: w[4],
            height: alternate_height.unwrap_or(w[5]),
            format: legacy_format(if convert { 7 } else { w[2] }, w[3]),
            multisample: [w[14], w[15]],
            refresh: [w[12], w[13].wrapping_sub(u32::from(refresh_fix))],
        }
    }

    fn publish(&self, p: &mut Private) {
        for (i, &value) in self.words.iter().enumerate() {
            put(p, 0x20 + i * 4, value);
        }
    }
}

fn read(p: &Private, off: usize) -> u32 {
    u32::from_le_bytes(p[off..off + 4].try_into().unwrap())
}

fn put(p: &mut Private, off: usize, value: u32) {
    p[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

/// Values supplied by the allocation and adapter providers after construction.
/// The two layout fields at +1ae/+1b2 are zero-extended bytes.
#[derive(Clone, Copy, Default)]
pub struct Providers {
    pub page: u32,
    pub token: u32,
    pub planes: [u8; 2],
    pub extended_mask: bool,
    pub tag_one: u32,
    pub saved_size: u64,
    pub resource: u32,
}

/// Resident ordinary layout, with the fields needed to reconstruct a
/// second caller's data without retaining its pointer. All private offsets
/// below include the 16-byte header.
pub struct Metadata {
    pub surface: Surface,
    pub attributes2: u64,
    pub providers: Providers,
    record: [u8; 0x54],
    layout: [u32; 7],
    packing: [u32; 2],
    selectors: [u8; 2],
}

impl Metadata {
    fn record_word(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.record[off..off + 4].try_into().unwrap())
    }

    fn set_record_word(&mut self, off: usize, n: u32) {
        self.record[off..off + 4].copy_from_slice(&n.to_le_bytes());
    }

    // Shared by the normalizer and the independent 13h request guard.
    fn restrict_compression(&self, input: &AllocationInput, cap0: bool) -> bool {
        cap0 && self.attributes2 & (1 << 9) == 0
            && (input.flags & 0x40002 != 0 || self.surface.words[0] & 4 != 0)
    }

    /// Cached B+19c..1ef before serialization or caller-specific flags.
    pub fn layout_record(&self) -> &[u8; 0x54] {
        &self.record
    }

    /// 1418ca060, 1418d0932. The size/pitch fields are published later,
    /// after placement has resolved the allocation granularity.
    pub fn capture(p: &Private) -> Self {
        let surface = Surface::capture(p);
        let mut attributes2 = u64::from_le_bytes(p[0x18..0x20].try_into().unwrap());
        if surface.words[0] & (1 << 21 | 1 << 18) == 1 << 21 {
            attributes2 |= 1 << 8;
        }
        let mut record = [0; 0x54];
        record.copy_from_slice(&p[0xba..0x10e]);
        if record[0x3c..0x44] == [0; 8] {
            record[0x3c..0x44].fill(0xff);
        }
        let mut layout = [0; 7];
        for i in 0..3 {
            layout[i] = read(p, 0x126 + i * 4) & 0xf;
            layout[i + 3] = read(p, 0x132 + i * 4) & 0xffff;
        }
        layout[6] = read(p, 0x146);
        Self {
            surface,
            attributes2,
            providers: Providers::default(),
            record,
            layout,
            packing: [read(p, 0x11e), read(p, 0x122)],
            selectors: [p[0x6e], p[0x82]],
        }
    }

    /// B+1c8 spans two of the 16-byte blocks copied by 1418ca284..299.
    /// It belongs to the allocation and survives eviction.
    pub fn initial_residency(&self) -> crate::paging::residency::Resident {
        crate::paging::residency::Resident {
            cached: u64::from_le_bytes(self.record[0x2c..0x34].try_into().unwrap()),
            ..Default::default()
        }
    }

    pub fn residency_input(&self, input: &AllocationInput) -> crate::paging::residency::Allocation {
        crate::paging::residency::Allocation {
            size: input.size,
            usage: self.surface.words[0],
            secondary: self.attributes2,
        }
    }

    /// Open with reconstruction enabled copies the current B+1c8 into
    /// payload +d6..dd at 1418d5c5c..c86. The original layout bytes are
    /// immutable and are still used for unrelated fields.
    pub fn reopen(&self, input: &AllocationInput, cached: u64, p: &mut Private) {
        self.publish(input, p);
        p[0xe6..0xee].copy_from_slice(&cached.to_le_bytes());
    }

    /// 1418d5a30. Never decode an Open destination as a creation request.
    /// Read its width selector before restoring the stored attributes.
    pub fn publish(&self, input: &AllocationInput, p: &mut Private) {
        let m = &self.providers;
        p[0xba..0x10e].copy_from_slice(&self.record);
        input.write_back(p);
        self.surface.publish(p);
        p[0x10..0x18].copy_from_slice(&input.flags.to_le_bytes());
        p[0x18..0x20].copy_from_slice(&self.attributes2.to_le_bytes());
        put(p, 0x6e, u32::from(self.selectors[0]));
        put(p, 0x82, u32::from(self.selectors[1]));
        p[0xaa..0xb2].copy_from_slice(&u64::from(m.token).to_le_bytes());
        let flags = read(p, 0xde);
        let last = read(p, 0x10a);
        let mask = if m.extended_mask { 0x3f } else { 0xf };
        put(p, 0x11e, (self.packing[0] & !0x3c00) | (flags & 0x3c00));
        put(p, 0x122, (self.packing[1] & !mask) | (last & mask));
        for (i, &word) in self.layout[..6].iter().enumerate() {
            put(p, 0x126 + i * 4, word);
        }
        p[0x146..0x14e].copy_from_slice(&u64::from(self.layout[6]).to_le_bytes());
        put(p, 0x1a2, m.tag_one);
        p[0x1a6..0x1ae].copy_from_slice(&m.saved_size.to_le_bytes());
        put(p, 0x1ae, u32::from(m.planes[0]));
        put(p, 0x1b2, u32::from(m.planes[1]));
        put(p, 0x1be, m.resource);
        put(p, 0x1e2, 0);
        let (mut lo, hi) = match m.page {
            _ if self.attributes2 & (1 << 17) != 0 => (0x1800000, 0x200000),
            1 => (0x1000000, 0),
            3 => (0x1800000, 0x100000),
            0x1000 => (0x800000, 0),
            _ => (0, 0),
        };
        if (p[0x72] | p[0x76]) & 1 == 0 {
            lo |= 0x2000000;
        }
        put(p, 0xde, flags | lo);
        put(p, 0x10a, last | hi);
    }
}
