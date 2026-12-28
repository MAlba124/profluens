//! The sequence header lives in profluens-codec-parsers, the muxers write an av1C from it.

pub use profluens_codec_parsers::av1::{
    ColorConfig, SELECT, SequenceError, SequenceHeader, parse_sequence_header,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::av1::write::{Sequence, sequence_header};

    fn payload(bytes: &[u8]) -> &[u8] {
        &bytes[5..]
    }

    #[test]
    fn the_encoder_sequence_header_round_trips() {
        let s = Sequence {
            level_idx: 13,
            tier: 1,
            width: 3840,
            height: 2160,
            ten_bit: true,
            enable_cdef: true,
            color: Some((9, 16, 9)),
            full_range: true,
        };
        let h = parse_sequence_header(payload(&sequence_header(&s, 4))).unwrap();
        assert_eq!(
            (h.seq_profile, h.still_picture, h.reduced_still_picture_header),
            (0, false, false)
        );
        assert_eq!(
            (h.operating_points_cnt_minus_1, h.operating_point_idc(), h.seq_level_idx_0),
            (0, 0, 13)
        );
        assert_eq!(h.seq_tier_0, 1);
        assert_eq!((h.max_frame_width, h.max_frame_height), (3840, 2160));
        assert_eq!((h.frame_width_bits, h.frame_height_bits), (12, 12));
        assert!(!h.frame_id_numbers_present_flag && !h.use_128x128_superblock);
        assert!(h.enable_order_hint && !h.enable_jnt_comp && !h.enable_ref_frame_mvs);
        assert_eq!((h.seq_force_screen_content_tools, h.seq_force_integer_mv), (0, SELECT));
        assert_eq!(h.order_hint_bits, 8);
        assert!(h.enable_cdef && !h.enable_superres && !h.enable_restoration);
        let c = h.color;
        assert_eq!(
            (c.bit_depth, c.mono_chrome, c.subsampling_x, c.subsampling_y),
            (10, false, true, true)
        );
        assert_eq!(
            (c.color_primaries, c.transfer_characteristics, c.matrix_coefficients),
            (9, 16, 9)
        );
        assert!(c.color_range && !c.separate_uv_delta_q);
        assert!(!h.film_grain_params_present);
        let plain = parse_sequence_header(payload(&sequence_header(
            &Sequence { color: None, ten_bit: false, ..s },
            4,
        )))
        .unwrap();
        assert_eq!(plain.color.bit_depth, 8);
        assert_eq!(plain.color.matrix_coefficients, 2, "unspecified");
        assert!(plain.same_sequence(&plain));
        assert!(!plain.same_sequence(&h));
    }

    #[test]
    fn a_reduced_still_picture_header_and_srgb() {
        use crate::av1::write::Bits as W;
        let mut w = W::default();
        w.put(1, 3); // seq_profile
        w.flag(true); // still_picture
        w.flag(true); // reduced_still_picture_header
        w.put(4, 5); // seq_level_idx[0]
        w.put(7, 4); // frame_width_bits_minus_1
        w.put(6, 4); // frame_height_bits_minus_1
        w.put(199, 8);
        w.put(99, 7);
        w.flag(false); // use_128x128_superblock
        w.flag(true); // enable_filter_intra
        w.flag(true); // enable_intra_edge_filter
        w.flag(false); // enable_superres
        w.flag(true); // enable_cdef
        w.flag(false); // enable_restoration
        w.flag(false); // high_bitdepth
        w.flag(true); // color_description_present_flag
        w.put(1, 8);
        w.put(13, 8);
        w.put(0, 8);
        w.flag(true); // separate_uv_delta_q
        w.flag(true); // film_grain_params_present
        let h = parse_sequence_header(&w.into_bytes()).unwrap();
        assert_eq!(
            (h.seq_profile, h.seq_level_idx_0, h.max_frame_width, h.max_frame_height),
            (1, 4, 200, 100)
        );
        assert_eq!(
            (h.seq_force_screen_content_tools, h.seq_force_integer_mv, h.order_hint_bits),
            (SELECT, SELECT, 0)
        );
        assert!(h.enable_filter_intra && h.enable_cdef);
        let c = h.color;
        assert!(c.color_range && !c.subsampling_x && !c.subsampling_y && c.separate_uv_delta_q);
        assert!(h.film_grain_params_present);
        assert_eq!(parse_sequence_header(&[0b1110_0000]), Err(SequenceError::Profile(7)));
        assert_eq!(parse_sequence_header(&[0]), Err(SequenceError::Truncated));
    }
}
