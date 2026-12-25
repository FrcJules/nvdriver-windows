//! What an HDMI output tells the monitor about the picture: the AVI InfoFrame of CTA-861.

use super::timing::Timing;

/// Where head `head` has it: whether it is sent (bit 0), then after a word that is not used the five of [`avi`]. As in
/// nouveau's `gv100_sor_hdmi_infoframe_avi`, which it also uses for Turing with GSP-RM.
pub const fn registers(head: usize) -> u32 {
    0x6f_0000 + head as u32 * 0x400
}

/// The header, then the bytes 0 to 6 and 7 to 13, four and three to a word.
///
/// The driver sends numbers from 0 to 255. A monitor takes a television mode for one from 16 to 235, so its code is left out:
/// then the range is the full one. `range`: the monitor lets the source name the range ([`super::timing::Modes::range`]), which
/// is not allowed otherwise.
pub fn avi(t: &Timing, range: bool) -> [u32; 5] {
    const HEADER: [u8; 3] = [0x82, 2, 13];
    let mut b = [0u8; 14];
    // RGB, and the shape of the picture is known: that of the whole picture.
    b[1] = 1 << 4;
    let (w, h) = (u32::from(t.h.active), u32::from(t.v.active));
    let shape = match () {
        () if w * 9 == h * 16 => 2,
        () if w * 3 == h * 4 => 1,
        () => 0,
    };
    b[2] = shape << 4 | 8;
    // From a computer: graphics, which nobody should cut or smooth.
    b[3] = 1 << 7 | if range { 2 << 2 } else { 0 };
    let sum = HEADER
        .iter()
        .chain(&b)
        .fold(0u8, |sum, byte| sum.wrapping_add(*byte));
    b[0] = sum.wrapping_neg();
    let word =
        |at: usize, count: usize| (0..count).fold(0, |w, i| w | u32::from(b[at + i]) << (8 * i));
    let [kind, version, length] = HEADER.map(u32::from);
    [
        kind | version << 8 | length << 16,
        word(0, 4),
        word(4, 3),
        word(7, 4),
        word(11, 3),
    ]
}

#[cfg(test)]
mod tests {
    use super::super::timing::Axis;
    use super::*;

    fn of(w: u16, h: u16, range: bool) -> [u32; 5] {
        let axis = |active| Axis {
            active,
            ..Axis::default()
        };
        avi(
            &Timing {
                clock: 0,
                h: axis(w),
                v: axis(h),
            },
            range,
        )
    }

    #[test]
    fn the_bytes_add_up_to_nothing() {
        for (w, h) in [(1920, 1080), (640, 480), (2560, 1080)] {
            for range in [false, true] {
                let bytes = of(w, h, range).into_iter().flat_map(u32::to_le_bytes);
                assert_eq!(bytes.fold(0u8, u8::wrapping_add), 0);
            }
        }
    }

    #[test]
    fn a_picture_is_described() {
        // Byte 0 is the sum: 0x82 + 2 + 13 + 0x10 + 0x28 + 0x88 = 0x151.
        assert_eq!(of(1920, 1080, true), [0x0d_0282, 0x8828_10af, 0, 0, 0]);
        // Without a named range, and other shapes.
        assert_eq!(of(1920, 1080, false)[1] >> 8, 0x80_2810);
        assert_eq!(of(640, 480, false)[1] >> 16 & 0xff, 0x18);
        assert_eq!(of(2560, 1080, false)[1] >> 16 & 0xff, 0x08);
    }

    #[test]
    fn each_head_has_its_own() {
        assert_eq!((registers(0), registers(3)), (0x6f_0000, 0x6f_0c00));
    }
}
