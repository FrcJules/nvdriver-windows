//! The modes of a monitor from its EDID: the detailed timings of the base block, of CTA-861 blocks and of DisplayID blocks,
//! and the common video codes of CTA-861.

use super::dcb::validate_edid_block;

/// One axis of a mode, in pixels or lines: what is seen, front porch, sync pulse, back porch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Axis {
    pub active: u16,
    pub front: u16,
    pub sync: u16,
    pub back: u16,
    /// The sync pulse is negative.
    pub negative: bool,
}

impl Axis {
    pub const fn blank(&self) -> u32 {
        self.front as u32 + self.sync as u32 + self.back as u32
    }

    pub const fn total(&self) -> u32 {
        self.active as u32 + self.blank()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timing {
    /// Pixels per second.
    pub clock: u32,
    pub h: Axis,
    pub v: Axis,
}

impl Timing {
    /// Pixels of a whole picture: `clock / pixels` is the refresh rate.
    pub const fn pixels(&self) -> u32 {
        self.h.total() * self.v.total()
    }

    pub const fn refresh_mhz(&self) -> u32 {
        (self.clock as u64 * 1000 / self.pixels() as u64) as u32
    }

    /// Something that the raster generator can do.
    fn is_sound(&self) -> bool {
        let axis = |a: &Axis, least: u16| {
            a.active >= least && a.front > 0 && a.sync > 0 && a.back > 0 && a.total() < 0x8000
        };
        self.clock >= 10_000_000 && axis(&self.h, 640) && axis(&self.v, 400)
    }
}

pub const MAX_MODES: usize = 48;

/// The modes of one monitor. The first one is the one it likes best.
#[derive(Clone, Copy, Debug)]
pub struct Modes {
    list: [Timing; MAX_MODES],
    count: usize,
    /// Pixels per second that an HDMI input takes, from the vendor blocks of its EDID. 0: it says nothing.
    pub tmds_limit: u32,
    /// The input is HDMI, and not DVI: it understands more than the picture.
    pub hdmi: bool,
    /// The source may name the range of the colours (`QS` in the video capabilities).
    pub range: bool,
}

impl Modes {
    pub const NONE: Self = Self {
        list: [Timing {
            clock: 0,
            h: NO_AXIS,
            v: NO_AXIS,
        }; MAX_MODES],
        count: 0,
        tmds_limit: 0,
        hdmi: false,
        range: false,
    };

    pub fn all(&self) -> &[Timing] {
        &self.list[..self.count]
    }

    fn add(&mut self, mode: Timing) {
        if self.count < MAX_MODES && mode.is_sound() && !self.all().contains(&mode) {
            self.list[self.count] = mode;
            self.count += 1;
        }
    }

    /// Takes out what the link cannot carry.
    pub fn keep(&mut self, fits: impl Fn(&Timing) -> bool) {
        let mut kept = 0;
        for i in 0..self.count {
            let mode = self.list[i];
            if fits(&mode) {
                self.list[kept] = mode;
                kept += 1;
            }
        }
        self.count = kept;
    }

    /// Reads a whole EDID into `self`.
    pub fn read(&mut self, edid: &[u8]) {
        self.count = 0;
        self.tmds_limit = 0;
        self.hdmi = false;
        self.range = false;
        if !validate_edid_block(edid) {
            self.add(VGA);
            return;
        }
        for at in (54..126).step_by(18) {
            if let Some(mode) = detailed(&edid[at..at + 18]) {
                self.add(mode);
            }
        }
        for block in edid
            .as_chunks::<128>()
            .0
            .iter()
            .skip(1)
            .take(usize::from(edid[126]))
        {
            match block[0] {
                0x02 => self.cta(block),
                0x70 => self.display_id(&block[1..127]),
                _ => {}
            }
        }
        if self.count == 0 {
            self.add(VGA);
        }
    }

    fn cta(&mut self, block: &[u8]) {
        let details = usize::from(block[2]);
        let end = if details == 0 { 127 } else { details.min(127) };
        let mut at = 4;
        while at < end {
            let (tag, size) = (block[at] >> 5, usize::from(block[at] & 0x1f));
            let Some(data) = block.get(at + 1..at + 1 + size).filter(|_| at + size < end) else {
                break;
            };
            self.hdmi |= matches!((tag, data), (3, [0x03, 0x0c, 0x00, ..]));
            self.range |= matches!((tag, data), (7, [0, can, ..]) if can & 1 << 6 != 0);
            match (tag, data) {
                (2, codes) => {
                    for &code in codes {
                        // Codes above 128 are 1 to 64, marked as native.
                        let code = if code > 128 && code < 193 {
                            code & 0x7f
                        } else {
                            code
                        };
                        if let Some(mode) = video_code(code) {
                            self.add(mode);
                        }
                    }
                }
                // Vendor blocks of HDMI Licensing and of the HDMI Forum: the limit in units of 5 MHz.
                (3, [0x03, 0x0c, 0x00, _, _, _, max, ..]) | (3, [0xd8, 0x5d, 0xc4, _, max, ..]) => {
                    self.tmds_limit = self.tmds_limit.max(u32::from(*max) * 5_000_000);
                }
                _ => {}
            }
            at += 1 + size;
        }
        if details >= 4 {
            for d in block[details.min(127)..127].as_chunks::<18>().0 {
                match detailed(d) {
                    Some(mode) => self.add(mode),
                    None if d[0] == 0 && d[1] == 0 => break,
                    None => {}
                }
            }
        }
    }

    /// A DisplayID section: version, size, product, extensions, then the data blocks.
    fn display_id(&mut self, section: &[u8]) {
        let end = (4 + usize::from(section[1])).min(section.len());
        let mut at = 4;
        while at + 3 <= end {
            let (tag, size) = (section[at], usize::from(section[at + 2]));
            let Some(data) = section.get(at + 3..at + 3 + size) else {
                break;
            };
            // Detailed timings of type I count in 10 kHz, those of type VII in kHz.
            let unit = match tag {
                0x03 => 10_000,
                0x22 => 1_000,
                _ => 0,
            };
            if unit != 0 {
                for d in data.as_chunks::<20>().0 {
                    if let Some(mode) = display_id_timing(d, unit) {
                        self.add(mode);
                    }
                }
            }
            if tag == 0 && size == 0 {
                break;
            }
            at += 3 + size;
        }
    }
}

const NO_AXIS: Axis = Axis {
    active: 0,
    front: 0,
    sync: 0,
    back: 0,
    negative: false,
};

const fn mode(khz: u32, h: [u16; 4], v: [u16; 4], negative: bool) -> Timing {
    const fn axis(a: [u16; 4], negative: bool) -> Axis {
        Axis {
            active: a[0],
            front: a[1],
            sync: a[2],
            back: a[3],
            negative,
        }
    }
    Timing {
        clock: khz * 1000,
        h: axis(h, negative),
        v: axis(v, negative),
    }
}

/// 640x480 at 60 Hz: every monitor has it.
pub const VGA: Timing = mode(25_175, [640, 16, 96, 48], [480, 10, 2, 33], true);

/// Progressive modes of CTA-861 with square pixels.
fn video_code(code: u8) -> Option<Timing> {
    let hd = |khz, front| mode(khz, [1280, front, 40, 220], [720, 5, 5, 20], false);
    let full = |khz, front, back| mode(khz, [1920, front, 44, back], [1080, 4, 5, 36], false);
    let uhd = |khz, front| mode(khz, [3840, front, 88, 296], [2160, 8, 10, 72], false);
    Some(match code {
        1 => VGA,
        4 => hd(74_250, 110),
        19 => hd(74_250, 440),
        41 => hd(148_500, 440),
        47 => hd(148_500, 110),
        16 => full(148_500, 88, 148),
        31 => full(148_500, 528, 148),
        32 => full(74_250, 638, 148),
        33 => full(74_250, 528, 148),
        34 => full(74_250, 88, 148),
        63 => full(297_000, 88, 148),
        64 => full(297_000, 528, 148),
        93 => uhd(297_000, 1276),
        94 => uhd(297_000, 1056),
        95 => uhd(297_000, 176),
        96 => uhd(594_000, 1056),
        97 => uhd(594_000, 176),
        _ => return None,
    })
}

/// A detailed timing of 18 bytes. Interlaced ones and other descriptors give `None`.
fn detailed(d: &[u8]) -> Option<Timing> {
    let word = |at: usize| u16::from(d[at]);
    let clock = u32::from(word(0) | word(1) << 8) * 10_000;
    if clock == 0 || d[17] & 0x80 != 0 {
        return None;
    }
    // The upper four bits of two sizes share a byte.
    let pair = |at: usize| {
        let high = word(at + 2);
        (
            word(at) | (high & 0xf0) << 4,
            word(at + 1) | (high & 0x0f) << 8,
        )
    };
    let (h, h_blank) = pair(2);
    let (v, v_blank) = pair(5);
    let high = word(11);
    let axis = |active, blank: u16, front: u16, sync: u16, negative| {
        Some(Axis {
            active,
            front,
            sync,
            back: blank.checked_sub(front.checked_add(sync)?)?,
            negative,
        })
    };
    // Only separate digital sync pulses say how they are.
    let separate = d[17] >> 3 & 3 == 3;
    Some(Timing {
        clock,
        h: axis(
            h,
            h_blank,
            word(8) | (high & 0xc0) << 2,
            word(9) | (high & 0x30) << 4,
            separate && d[17] & 2 == 0,
        )?,
        v: axis(
            v,
            v_blank,
            word(10) >> 4 | (high & 0x0c) << 2,
            word(10) & 0xf | (high & 0x03) << 4,
            separate && d[17] & 4 == 0,
        )?,
    })
}

/// A detailed timing of 20 bytes of DisplayID. Every value but the clock has a bias of 1 too.
fn display_id_timing(d: &[u8], unit: u32) -> Option<Timing> {
    let clock = (u32::from(d[0]) | u32::from(d[1]) << 8 | u32::from(d[2]) << 16) + 1;
    if d[3] & 0x10 != 0 {
        return None; // interlaced
    }
    let word = |at: usize| u16::from(d[at]) | u16::from(d[at + 1]) << 8;
    let axis = |at: usize| {
        let (blank, front) = (word(at + 2), word(at + 4));
        let sync = word(at + 6).checked_add(1)?;
        let offset = (front & 0x7fff) + 1;
        Some(Axis {
            active: word(at).checked_add(1)?,
            front: offset,
            sync,
            back: blank
                .checked_add(1)?
                .checked_sub(offset.checked_add(sync)?)?,
            negative: front & 0x8000 == 0,
        })
    };
    Some(Timing {
        clock: clock.checked_mul(unit)?,
        h: axis(4)?,
        v: axis(12)?,
    })
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    /// 2560x1080 at 60 Hz as an ASUS monitor describes it (181.25 MHz, reduced blanking).
    const WIDE: [u8; 18] = [
        0xcd, 0x46, 0x00, 0xa0, 0xa0, 0x38, 0x1f, 0x40, 0x30, 0x20, 0x3a, 0x00, 0, 0, 0, 0, 0, 0x1a,
    ];

    fn wide() -> Timing {
        let mut m = mode(181_250, [2560, 48, 32, 80], [1080, 3, 10, 18], false);
        m.v.negative = true;
        m
    }

    fn seal(block: &mut [u8]) {
        block[127] = 0;
        block[127] = 0u8.wrapping_sub(block.iter().fold(0, |s: u8, b| s.wrapping_add(*b)));
    }

    fn edid(blocks: &[[u8; 128]]) -> Vec<u8> {
        let mut all = std::vec![0u8; 128];
        all[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
        all[54..72].copy_from_slice(&WIDE);
        all[126] = blocks.len() as u8;
        seal(&mut all[..128]);
        for block in blocks {
            all.extend_from_slice(block);
        }
        all
    }

    fn read(edid: &[u8]) -> Modes {
        let mut modes = Modes::NONE;
        modes.read(edid);
        modes
    }

    #[test]
    fn the_first_detailed_timing_is_the_preferred_mode() {
        let modes = read(&edid(&[]));
        assert_eq!(modes.all(), [wide()]);
        assert_eq!((wide().h.total(), wide().v.total()), (2720, 1111));
        assert_eq!(wide().refresh_mhz(), 59_978);
    }

    #[test]
    fn a_cta_block_adds_video_codes_timings_and_the_limit_of_hdmi() {
        let mut b = [0u8; 128];
        (b[0], b[1], b[2]) = (2, 3, 4 + 4 + 8);
        b[4..8].copy_from_slice(&[0x43, 0x90, 0x05, 63]); // 16 (native), an interlaced one, 63
        b[8..16].copy_from_slice(&[0x67, 0x03, 0x0c, 0x00, 0x10, 0, 0, 0x3c]);
        b[16..34].copy_from_slice(&WIDE);
        b[16] = 0xce;
        let modes = read(&edid(&[b]));
        let clocks: Vec<_> = modes.all().iter().map(|m| m.clock).collect();
        assert_eq!(clocks, [181_250_000, 148_500_000, 297_000_000, 181_260_000]);
        assert_eq!(modes.all()[1].refresh_mhz(), 60_000);
        assert_eq!(modes.all()[2].refresh_mhz(), 120_000);
        assert_eq!(modes.tmds_limit, 300_000_000);
        assert_eq!((modes.hdmi, modes.range), (true, false));
        // The video capabilities in the place of the codes: extended tag 0, bit 6.
        b[4..8].copy_from_slice(&[0xe2, 0, 0x40, 0]);
        b[7] = 0x60; // an empty vendor block
        let modes = read(&edid(&[b]));
        assert_eq!((modes.hdmi, modes.range), (true, true));
        assert!(!read(&edid(&[])).hdmi);
    }

    #[test]
    fn a_display_id_block_adds_its_timings() {
        let mut b = [0u8; 128];
        b[0] = 0x70;
        b[1..5].copy_from_slice(&[0x12, 23, 0, 0]);
        b[5..8].copy_from_slice(&[0x03, 0, 20]);
        let words: [u16; 8] = [2559, 239, 47 | 0x8000, 63, 1079, 42, 2, 4];
        b[8..12].copy_from_slice(&[0xa9, 0xf5, 0, 0x08]); // 62890 * 10 kHz
        for (at, w) in b[12..28].as_chunks_mut::<2>().0.iter_mut().zip(words) {
            at.copy_from_slice(&w.to_le_bytes());
        }
        let modes = read(&edid(&[b]));
        let fast = modes.all()[1];
        assert_eq!(fast.clock, 628_900_000);
        assert_eq!((fast.h.front, fast.h.sync, fast.h.back), (48, 64, 128));
        assert_eq!((fast.v.front, fast.v.sync, fast.v.back), (3, 5, 35));
        assert_eq!((fast.h.negative, fast.v.negative), (false, true));
        assert_eq!(fast.refresh_mhz(), 200_006);
    }

    #[test]
    fn a_broken_edid_leaves_vga() {
        assert_eq!(read(&[]).all(), [VGA]);
        let mut bad = edid(&[]);
        bad[60] ^= 1;
        assert_eq!(read(&bad).all(), [VGA]);
    }

    #[test]
    fn cut_and_wild_extensions_do_no_harm() {
        for fill in 0..=255u8 {
            let mut b = [fill; 128];
            for tag in [0x02, 0x70] {
                b[0] = tag;
                assert_eq!(read(&edid(&[b])).all()[0], wide());
            }
        }
    }

    #[test]
    fn what_the_link_cannot_carry_goes() {
        let mut modes = read(&edid(&[]));
        modes.add(VGA);
        modes.keep(|m| m.clock < 100_000_000);
        assert_eq!(modes.all(), [VGA]);
    }
}
