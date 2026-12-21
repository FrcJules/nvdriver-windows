//! 621.01 Present allocation records, shared by the two context routes.
//! The caller keeps the device opening and resident metadata alive. Only
//! an already resolved provider may supply the optional external layout.

pub mod blit;

use super::{legacy_format, AllocationInput, Metadata};
use crate::wddm_state::present::copy::Surface;
use nv_win_abi::NtStatus;

/// Values from the object at allocation +1f8. Its offset and layout
/// participate in separate decisions.
#[derive(Clone, Copy)]
pub struct Auxiliary {
    pub offset: u64,
    pub blocks: u16,
    pub block: u16,
}

/// One normalized 18h-byte slot plus its borrowed opening and allocation.
#[derive(Clone, Copy)]
pub struct Opening<'a> {
    pub input: &'a AllocationInput,
    pub metadata: &'a Metadata,
    pub address: u64,
    pub flags: u32,
    pub auxiliary: Option<Auxiliary>,
}

/// The scalar output at +18..33. The caller owns the descriptor index at
/// +10, which the common record initializer never overwrites.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub base: u64,
    pub offset: u32,
    pub pitch: u32,
    pub element_bytes: u32,
    pub width: u32,
    pub height: u32,
}

/// Only a successful preparation can be consumed by the copy writer.
pub struct Prepared<'a> {
    record: &'a Record,
    metadata: &'a Metadata,
    auxiliary: Option<Auxiliary>,
}

impl Record {
    /// 1419c03a0. The Blt caller at 1419c0c70 passes false for skip_tag.
    /// Missing openings fail before the scalar writes. An unsupported
    /// mode fails after the first address adjustment.
    pub fn prepare<'a>(
        &'a mut self,
        opening: Option<Opening<'a>>,
        skip_tag: bool,
    ) -> Result<Prepared<'a>, NtStatus> {
        let o = opening.ok_or(NtStatus::INVALID_HANDLE)?;
        let offset = if skip_tag {
            0
        } else {
            o.metadata.providers.tag_one
        };
        *self = Self {
            base: o.address.wrapping_add(u64::from(offset)),
            offset,
            pitch: o.input.pitch,
            element_bytes: u32::from(o.metadata.selectors[0]),
            width: o.input.width,
            height: o.input.height,
        };
        if o.input.flags & (1 << 51) != 0 && o.flags & 3 == 1 {
            if o.input.flags & (1 << 26) == 0 {
                return Err(NtStatus::INVALID_PARAMETER);
            }
            if let Some(aux) = o.auxiliary {
                self.base = self.base.wrapping_add(u64::from(aux.offset as u32));
            }
        }
        Ok(Prepared {
            record: self,
            metadata: o.metadata,
            auxiliary: o.auxiliary,
        })
    }
}

impl Prepared<'_> {
    pub fn record(&self) -> &Record {
        self.record
    }

    // 1418cde50. Only block-linear callers need the division. Width
    // equality retains the external descriptor, including its column
    // count. Both writers must consume fields from the same descriptor.
    fn block_layout(&self, per_block: u32) -> (u16, u16) {
        if let Some(aux) = self.auxiliary {
            if self.record.width <= per_block.wrapping_mul(u32::from(aux.blocks)) {
                return (aux.blocks, aux.block & 0xfff);
            }
        }
        let [x, y, z, blocks, ..] = self.metadata.layout;
        (blocks as u16, (x | (y << 4) | (z << 8)) as u16)
    }

    fn tiled(&self) -> bool {
        self.metadata.packing[0] & (1 << 17) != 0
    }

    /// 1419cc0ec and 1419cc1e4. A zero element size cannot enter the
    /// block selector's division. No stock status is assumed in this case.
    pub fn surface(&self, granularity: u32, rotate: bool) -> Option<Surface> {
        let m = self.metadata;
        let r = self.record;
        let block = if self.tiled() {
            Some(
                self.block_layout(granularity.checked_div(r.element_bytes)?)
                    .1,
            )
        } else {
            None
        };
        let words = &m.surface.words;
        Some(Surface {
            base: r.base,
            pitch: r.pitch,
            width: r.width,
            height: r.height,
            block,
            rotation: if rotate { words[11] as u8 } else { 0 },
            legacy_format: legacy_format(words[2], words[3]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (AllocationInput, Metadata) {
        let mut p = [0; AllocationInput::PRIVATE_BYTES];
        for (off, value) in [
            (0, nv_win_abi::wddm::NVL_ESC_SIGNATURE),
            (4, 1 << 16),
            (8, 0x24a),
            (12, 1),
            (0x72, 1),
            (0x76, 1),
            (0x7a, 1),
            (0x28, 0x1007u32),
            (0x30, 1920),
            (0x34, 1080),
            (0x4c, 0x12),
            (0x6e, 4),
            (0x10e, 8192),
            (0x112, 0x800000),
            (0x11e, 1 << 17),
            (0x126, 0x11),
            (0x12a, 2),
            (0x12e, 3),
            (0x132, 64),
        ] {
            p[off..off + 4].copy_from_slice(&value.to_le_bytes());
        }
        let mut metadata = Metadata::capture(&p);
        metadata.providers.tag_one = u32::MAX;
        let input = AllocationInput::decode(&mut p).unwrap();
        (input, metadata)
    }

    fn open<'a>(input: &'a AllocationInput, metadata: &'a Metadata) -> Opening<'a> {
        Opening {
            input,
            metadata,
            address: u64::MAX - 15,
            flags: 5,
            auxiliary: Some(Auxiliary {
                offset: 0x1122334455667788,
                blocks: 30,
                block: 0xf123,
            }),
        }
    }

    #[test]
    fn opening_errors_retain_only_the_initialized_fields() {
        let (mut input, metadata) = fixture();
        input.flags = 1 << 51;
        let mut dst = Record {
            base: 9,
            ..Record::default()
        };
        assert_eq!(
            dst.prepare(None, false).err(),
            Some(NtStatus::INVALID_HANDLE)
        );
        assert_eq!(dst.base, 9);
        assert_eq!(
            dst.prepare(Some(open(&input, &metadata)), false).err(),
            Some(NtStatus::INVALID_PARAMETER)
        );
        assert_eq!(
            dst,
            Record {
                base: 0xffff_ffef,
                offset: u32::MAX,
                pitch: 8192,
                element_bytes: 4,
                width: 1920,
                height: 1080
            }
        );
        input.flags |= 1 << 26;
        dst.prepare(Some(open(&input, &metadata)), true).unwrap();
        assert_eq!((dst.offset, dst.base), (0, 0x5566_7778));
        let mut other = open(&input, &metadata);
        other.flags = 2;
        dst.prepare(Some(other), false).unwrap();
        assert_eq!(dst.base, 0xffff_ffef);
        other.flags = 1;
        other.auxiliary = None;
        dst.prepare(Some(other), false).unwrap();
        assert_eq!(dst.base, 0xffff_ffef);
    }

    #[test]
    fn block_choice_includes_equality_and_wraps_the_width_product() {
        let (mut input, mut metadata) = fixture();
        let mut record = Record::default();
        let prepared = record
            .prepare(Some(open(&input, &metadata)), false)
            .unwrap();
        let surface = prepared.surface(256, true).unwrap();
        assert_eq!(
            (surface.block, surface.rotation, surface.legacy_format),
            (Some(0x123), 2, 21)
        );
        assert_eq!(prepared.surface(255, false).unwrap().block, Some(0x321));
        assert_eq!(prepared.surface(256, false).unwrap().rotation, 0);
        input.width = 1921;
        let p = record
            .prepare(Some(open(&input, &metadata)), false)
            .unwrap();
        assert_eq!(p.surface(256, true).unwrap().block, Some(0x321));
        metadata.selectors[0] = 1;
        let mut o = open(&input, &metadata);
        o.auxiliary.as_mut().unwrap().blocks = 2;
        assert_eq!(
            record
                .prepare(Some(o), false)
                .unwrap()
                .surface(0x8000_0000, false)
                .unwrap()
                .block,
            Some(0x321)
        );
        metadata.selectors[0] = 0;
        assert!(record
            .prepare(Some(open(&input, &metadata)), false)
            .unwrap()
            .surface(256, false)
            .is_none());
        metadata.packing[0] = 0;
        let linear = record
            .prepare(Some(open(&input, &metadata)), false)
            .unwrap()
            .surface(256, false)
            .unwrap();
        assert_eq!((linear.block, linear.pitch), (None, 8192));
    }

    #[test]
    fn fresh_2d_preserves_incomplete_setup_and_resumes_the_next_rectangle() {
        let (input, mut m) = fixture();
        m.surface.words[0] |= 4;
        let mut src = Record::default();
        let mut dst = Record::default();
        let mut source = open(&input, &m);
        source.address = 0x2000;
        let s = src.prepare(Some(source), true).unwrap();
        let mut dest = open(&input, &m);
        dest.address = 0x6000;
        let t = dst.prepare(Some(dest), true).unwrap();
        let copy = blit::Blit {
            src: &s,
            dst: &t,
            granularity: 256,
            src_origin: [0, 0],
            dst_origin: [0, 0],
        };
        let rects = [[0, 0, 35, 45], [37, 0, 72, 45]];
        let mut output = [0xaaaa_aaaa; 96];
        let mut progress = 0x1200_0000;
        for (space, used, index) in [(60, 0, 0), (61, 49, 0), (62, 59, 1)] {
            let result = copy.emit(&rects, &mut progress, &mut output[..space]);
            assert_eq!(
                result,
                Some((crate::paging::manager::INSUFFICIENT_DMA, used))
            );
            assert_eq!(progress, 0x1200_0000 | index);
            assert!(output[used..].iter().all(|&word| word == 0xaaaa_aaaa));
        }
        assert_eq!(
            copy.emit(&rects, &mut progress, &mut output),
            Some((NtStatus::SUCCESS, 61))
        );
        assert_eq!(
            &output[49..61],
            &[0x2004622c, 37, 0, 35, 45, 0x20046234, 0x80000000, 37, 0x80000000, 0, 0x200160b8, 0]
        );
        assert_eq!(progress, 0x1200_0001);
        assert_eq!((output[8], output[9], output[11]), (0x2001608e, 0x120, 480));
    }

    #[test]
    fn fresh_2d_capacity_precedes_format_and_neither_failure_emits() {
        let (input, mut m) = fixture();
        m.surface.words[2] = 0x87;
        let mut src = Record::default();
        let mut dst = Record::default();
        let mut source = open(&input, &m);
        source.address = 0x2000;
        let s = src.prepare(Some(source), true).unwrap();
        let mut dest = open(&input, &m);
        dest.address = 0x6000;
        let t = dst.prepare(Some(dest), true).unwrap();
        let copy = blit::Blit {
            src: &s,
            dst: &t,
            granularity: 256,
            src_origin: [0, 0],
            dst_origin: [0, 0],
        };
        let mut output = [77; 61];
        let mut progress = 0;
        assert_eq!(
            copy.emit(&[], &mut progress, &mut output[..60]),
            Some((crate::paging::manager::INSUFFICIENT_DMA, 0))
        );
        assert_eq!(
            copy.emit(&[], &mut progress, &mut output),
            Some((NtStatus::INVALID_PARAMETER, 0))
        );
        assert_eq!(output, [77; 61]);
    }
}
