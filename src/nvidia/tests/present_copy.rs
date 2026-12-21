//! Synthetic prepared records checked against the isolated 621.01 software writer.
use nv_win_abi::NtStatus;
use nv_win_core::paging::manager::INSUFFICIENT_DMA;
use nv_win_core::wddm_state::present::copy::{Blit, Surface};

fn request() -> Blit {
    let src = Surface {
        base: 0x34_fffe_0000,
        pitch: 7680,
        width: 1920,
        height: 1080,
        block: None,
        rotation: 0,
        legacy_format: 21,
    };
    Blit {
        src,
        dst: Surface {
            base: 0x38_1000_0000,
            pitch: 8192,
            ..src
        },
        element_bytes: 4,
        format_remap: false,
        src_origin: [9, 8],
        dst_origin: [5, 6],
    }
}

const RECTS: [[i32; 4]; 3] = [[5, 6, 42, 17], [46, 9, 84, 21], [87, 12, 126, 25]];
const GUARD: u32 = 0xaeae_aeae;

#[test]
fn translated_linear_copy_and_empty_setup() {
    let mut out = [GUARD; 33];
    let mut p = 0;
    assert_eq!(
        request().emit(&RECTS[..1], None, &mut p, &mut out),
        (NtStatus::SUCCESS, 17)
    );
    assert_eq!(
        &out[..17],
        &[
            0x2001_8104,
            7680,
            0x2001_8105,
            8192,
            0x2001_81c2,
            0x0330_3210,
            0x2002_8106,
            37,
            11,
            0x2002_8100,
            0x34,
            0xfffe_f024,
            0x2002_8102,
            0x38,
            0x1000_c014,
            0x2001_80c0,
            0x786,
        ]
    );
    assert_eq!(out[17..], [GUARD; 16]);
    p = 0x1200_0003;
    assert_eq!(
        request().emit(&RECTS, None, &mut p, &mut out),
        (NtStatus::SUCCESS, 6)
    );
    assert_eq!(p, 0x1200_0003);
}

#[test]
fn bad_pitch_precedes_capacity_and_neither_writes() {
    let mut out = [GUARD; 32];
    let mut p = 0x0200_0001;
    let mut b = request();
    b.dst.pitch = 0x40000;
    assert_eq!(
        b.emit(&RECTS, None, &mut p, &mut out),
        (NtStatus::INVALID_PARAMETER, 0)
    );
    b.dst.height = 1;
    assert_eq!(
        b.emit(&RECTS, None, &mut p, &mut out),
        (INSUFFICIENT_DMA, 0)
    );
    assert_eq!(out, [GUARD; 32]);
    assert_eq!(p, 0x0200_0001);
}

#[test]
fn exactly_eleven_words_left_resumes_at_first_unwritten_rectangle() {
    let mut b = request();
    b.src.block = Some(0x120);
    b.dst.block = Some(0x130);
    b.format_remap = true;
    b.dst.legacy_format = 0;
    b.src.rotation = 1;
    b.dst.rotation = 3;
    let mut all = [GUARD; 54];
    let mut p = 0x1200_0000;
    assert_eq!(
        b.emit(&RECTS, None, &mut p, &mut all),
        (NtStatus::SUCCESS, 53)
    );
    assert_eq!(
        &all[..31],
        &[
            0x2005_81ca,
            0x1120,
            1920,
            1080,
            2,
            0,
            0x2002_8100,
            0x34,
            0xfffe_0000,
            0x2005_81c3,
            0x1130,
            1920,
            1080,
            2,
            0,
            0x2002_8102,
            0x38,
            0x1000_0000,
            0x2001_81c2,
            0x0330_3012,
            0x2002_8106,
            11,
            37,
            0x2002_81d1,
            8,
            1034,
            0x2002_81d3,
            1903,
            5,
            0x2001_80c0,
            0x606,
        ]
    );
    let mut part = [GUARD; 42];
    for i in 0..3 {
        let status = if i == 2 {
            NtStatus::SUCCESS
        } else {
            INSUFFICIENT_DMA
        };
        assert_eq!(b.emit(&RECTS, None, &mut p, &mut part), (status, 31));
        assert_eq!(p, 0x1200_0000 | (i as u32 + 1).min(2));
        assert_eq!(part[..20], all[..20]);
        assert_eq!(part[20..31], all[20 + 11 * i..31 + 11 * i]);
        assert_eq!(part[31..], [GUARD; 11]);
    }
}
