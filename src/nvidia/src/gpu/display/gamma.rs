//! The gamma ramps of Windows (`D3DKMDT_GAMMA_RAMP`) as entries of the table of a head ([`super::evo::table`]).

use super::evo::TABLE_ENTRIES;

/// `D3DDDI_GAMMARAMP_TYPE`
const DEFAULT: u32 = 1;
const RGB256: u32 = 2;
const DXGI_1: u32 = 3;

/// `D3DDDI_GAMMA_RAMP_RGB256x3x16`: 256 values of 16 bits for red, then for green, then for blue.
const RGB256_BYTES: usize = 3 * 256 * 2;
/// `D3DDDI_GAMMA_RAMP_DXGI_1`: scale, offset and the points of the curve, each one a `float` for red, green and blue.
const POINTS: usize = 1025;
const DXGI_1_BYTES: usize = (2 + POINTS) * 12;

/// 1.0 in the numbers of this file. The kernel has no floating point.
const ONE: i64 = 1 << 24;

#[derive(Clone, Copy)]
pub enum Ramp<'a> {
    /// Nothing changes.
    Default,
    Rgb256(&'a [u8]),
    Dxgi1(&'a [u8]),
}

/// How many bytes belong to a ramp of this type. `None`: the card cannot do it.
pub const fn size(kind: u32) -> Option<usize> {
    match kind {
        DEFAULT => Some(0),
        RGB256 => Some(RGB256_BYTES),
        DXGI_1 => Some(DXGI_1_BYTES),
        _ => None,
    }
}

impl<'a> Ramp<'a> {
    pub fn new(kind: u32, bytes: &'a [u8]) -> Option<Self> {
        let bytes = bytes.get(..size(kind)?)?;
        Some(match kind {
            RGB256 => Self::Rgb256(bytes),
            DXGI_1 => Self::Dxgi1(bytes),
            _ => Self::Default,
        })
    }

    /// Entry `i` of the table of a head: red, green, blue.
    pub fn entry(&self, i: usize) -> [u32; 2] {
        // Four empty ones lead, and the last is there twice.
        let lead = TABLE_ENTRIES - 1025;
        let Some(level) = i.checked_sub(lead).map(|level| level.min(1023)) else {
            return [0; 2];
        };
        let value = |colour| match self {
            Self::Default => whole(level),
            Self::Rgb256(b) => {
                let point = |at: usize| {
                    let at = (colour * 256 + at) * 2;
                    i64::from(u16::from_le_bytes([b[at], b[at + 1]]))
                };
                between(level, 255, point) as u32
            }
            Self::Dxgi1(b) => {
                let number = |row: usize| {
                    let at = (row * 3 + colour) * 4;
                    fixed(u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]))
                };
                // The scale and the offset are for what comes out of the curve.
                let out = between(level, POINTS - 1, |at| number(2 + at));
                let out = ((out * number(0)) >> 24) + number(1);
                ((out.clamp(0, ONE) * 0xffff + ONE / 2) >> 24) as u32
            }
        };
        [value(1) << 16 | value(0), value(2)]
    }
}

/// As the table that changes nothing.
const fn whole(level: usize) -> u32 {
    (level as u32) << 6
}

/// The curve at `level` / 1023, between two of its points 0 to `last`.
fn between(level: usize, last: usize, point: impl Fn(usize) -> i64) -> i64 {
    let (at, rest) = (level * last / 1023, (level * last % 1023) as i64);
    let low = point(at);
    if rest == 0 {
        return low;
    }
    low + ((point(at + 1) - low) * rest + 511).div_euclid(1023)
}

/// A `float` as a multiple of 1 / [`ONE`], from -256 to 256. What is no number is 0.
fn fixed(bits: u32) -> i64 {
    const MOST: i64 = 256 * ONE;
    let digits = i64::from(bits & 0x7f_ffff | 0x80_0000);
    // The digits count 2^-23 of the power, `ONE` is 2^24.
    let size = match (bits >> 23 & 0xff) as i32 - 127 {
        128 if bits & 0x7f_ffff != 0 => 0,
        8.. => MOST,
        power @ -1..=7 => digits << (power + 1),
        power @ -24..=-2 => digits >> (-1 - power),
        _ => 0,
    };
    if bits >> 31 != 0 {
        -size
    } else {
        size
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::super::evo;
    use super::*;
    use std::vec::Vec;

    fn rgb256(value: impl Fn(usize, usize) -> u16) -> Vec<u8> {
        (0..768)
            .flat_map(|i| value(i / 256, i % 256).to_le_bytes())
            .collect()
    }

    fn dxgi(scale: f32, offset: f32, curve: impl Fn(f32) -> f32) -> Vec<u8> {
        let points = (0..POINTS).map(|i| curve(i as f32 / 1024.0));
        [scale, offset]
            .into_iter()
            .chain(points)
            .flat_map(|v| [v; 3])
            .flat_map(f32::to_le_bytes)
            .collect()
    }

    fn red(ramp: &Ramp, level: usize) -> u32 {
        ramp.entry(4 + level)[0] & 0xffff
    }

    #[test]
    fn the_default_is_the_table_that_changes_nothing() {
        let ramp = Ramp::new(1, &[]).unwrap();
        for i in 0..evo::TABLE_ENTRIES {
            assert_eq!(ramp.entry(i), evo::table(true, i));
        }
    }

    #[test]
    fn a_straight_ramp_stays_straight() {
        let (gdi, points) = (rgb256(|_, i| i as u16 * 257), dxgi(1.0, 0.0, |x| x));
        for ramp in [Ramp::new(2, &gdi).unwrap(), Ramp::new(3, &points).unwrap()] {
            assert_eq!((red(&ramp, 0), red(&ramp, 1023)), (0, 0xffff));
            // The last entry is there twice, and the first four are empty.
            assert_eq!(ramp.entry(1028), ramp.entry(1027));
            assert_eq!(ramp.entry(3), [0; 2]);
            for level in 0..1024 {
                let ideal = level as f64 * 65535.0 / 1023.0;
                let error = f64::from(red(&ramp, level)) - ideal;
                assert!(error.abs() <= 1.0, "{level}: {error}");
            }
        }
    }

    #[test]
    fn each_colour_has_its_own_ramp() {
        // Less blue, as at night. Downwards works, too.
        let bytes = rgb256(|colour, i| match colour {
            0 => i as u16 * 257,
            1 => 0xffff - i as u16 * 257,
            _ => i as u16 * 128,
        });
        let ramp = Ramp::new(2, &bytes).unwrap();
        assert_eq!(ramp.entry(4 + 1023), [0x0000_ffff, 255 * 128]);
        assert_eq!(ramp.entry(4), [0xffff_0000, 0]);
    }

    #[test]
    fn the_curve_comes_before_scale_and_offset() {
        let bytes = dxgi(0.5, 0.25, |x| x * x);
        let ramp = Ramp::new(3, &bytes).unwrap();
        for level in (0..1024).step_by(31) {
            let x = level as f64 / 1023.0;
            let error = f64::from(red(&ramp, level)) - (x * x * 0.5 + 0.25) * 65535.0;
            assert!(error.abs() <= 1.0, "{level}: {error}");
        }
        // It never leaves the range.
        let bytes = dxgi(4.0, -1.0, |x| x);
        let ramp = Ramp::new(3, &bytes).unwrap();
        assert_eq!((red(&ramp, 0), red(&ramp, 1023)), (0, 0xffff));
    }

    #[test]
    fn floats_become_fixed() {
        for v in [
            0.0f32, 1.0, -1.0, 0.5, 0.3, 1.999, 100.25, 255.0, 1e-7, 3e-8, -0.75,
        ] {
            let error = fixed(v.to_bits()) as f64 / ONE as f64 - f64::from(v);
            assert!(error.abs() <= 1.0 / ONE as f64, "{v}: {error}");
        }
        assert_eq!(fixed(f32::NAN.to_bits()), 0);
        assert_eq!(fixed(f32::INFINITY.to_bits()), 256 * ONE);
        assert_eq!(fixed(f32::MIN.to_bits()), -256 * ONE);
        assert_eq!(fixed(1), 0);
    }

    #[test]
    fn a_ramp_that_is_cut_off_or_unknown_is_refused() {
        assert!(Ramp::new(2, &[0; RGB256_BYTES - 1]).is_none());
        assert!(Ramp::new(3, &[0; RGB256_BYTES]).is_none());
        assert!(Ramp::new(0, &[]).is_none());
        // The two kinds with a matrix.
        assert!((4..6).all(|kind| size(kind).is_none()));
    }
}
