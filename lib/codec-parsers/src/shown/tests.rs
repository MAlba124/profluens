#![allow(clippy::disallowed_methods)]

use super::*;

#[test]
fn a_vp8_or_vp9_frame_or_superframe_states_whether_it_is_shown() {
    let long_superframe = |second: u8| {
        let mut unit = vec![0; 302];
        (unit[0], unit[300]) = (0x80, second);
        unit.extend([0xc9, 0x2c, 0x01, 0x02, 0x00, 0xc9]);
        unit
    };
    let cases: [(&str, &str, &[u8], bool); 19] = [
        ("a shown frame", "vp8", &[0x10, 0, 0], true),
        ("a hidden frame", "vp8", &[0x00, 0, 0], false),
        ("a shown frame", "vp9", &[0x82, 0x49, 0x83], true),
        ("a hidden frame", "vp9", &[0x80, 0x00], false),
        ("one that shows an existing frame", "vp9", &[0x88], true),
        ("two hidden frames", "vp9", &[0x80, 0x00, 0x80, 0x00, 0x00, 0xc1, 2, 3, 0xc1], false),
        (
            "a hidden and a shown frame",
            "vp9",
            &[0x80, 0x00, 0x82, 0x49, 0x83, 0xc1, 2, 3, 0xc1],
            true,
        ),
        ("two byte sizes, both hidden", "vp9", &long_superframe(0x80), false),
        ("two byte sizes, the second shown", "vp9", &long_superframe(0x82), true),
        ("profile 1 hidden", "vp9", &[0xa0, 0x00], false),
        ("profile 1 shown", "vp9", &[0xa2, 0x00], true),
        ("profile 3 hidden", "vp9", &[0xb0, 0x00], false),
        ("profile 3 shown", "vp9", &[0xb1, 0x00], true),
        ("profile 3 that shows an existing frame", "vp9", &[0xb4, 0x00], true),
        ("a last byte that looks like a marker", "vp9", &[0x80, 0x00, 0x82, 0xc1], false),
        ("sizes past the index", "vp9", &[0x80, 0x00, 0xc1, 2, 200, 0xc1], false),
        ("a frame of no bytes", "vp9", &[0x80, 0x00, 0xc1, 2, 0, 0xc1], true),
        ("no bytes", "vp9", &[], true),
        ("no bytes", "av1", &[], true),
    ];
    for (name, family, bytes, is_shown) in cases {
        assert_eq!(unit(family, bytes), is_shown, "{family} {name}");
    }
}
