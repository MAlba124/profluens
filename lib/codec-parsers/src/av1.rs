//! The AV1 bit reader and the sequence header (AV1 4.10, 5.5), for a muxer writing an av1C and the
//! decoders in profluens-bitstream alike. The OBU framing is [`profluens_video::av1`].

use std::fmt;

/// A read past the end of the data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Truncated;

impl fmt::Display for Truncated {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("data ends inside a syntax element")
    }
}

impl std::error::Error for Truncated {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SequenceError {
    Truncated,
    Profile(u8),
    /// A value the spec rules out, by its syntax element.
    Invalid(&'static str),
}

impl fmt::Display for SequenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SequenceError::Truncated => Truncated.fmt(f),
            SequenceError::Profile(profile) => write!(f, "seq_profile {profile}"),
            SequenceError::Invalid(what) => write!(f, "{what} out of range"),
        }
    }
}

impl std::error::Error for SequenceError {}

impl From<Truncated> for SequenceError {
    fn from(_: Truncated) -> Self {
        SequenceError::Truncated
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    pub fn new(data: &'a [u8]) -> Bits<'a> {
        Bits { data, pos: 0 }
    }

    pub fn pos(&self) -> usize {
        self.pos
    }

    fn bit(&mut self) -> Result<u32, Truncated> {
        let byte = *self.data.get(self.pos >> 3).ok_or(Truncated)?;
        let b = u32::from(byte >> (7 - (self.pos & 7)) & 1);
        self.pos += 1;
        Ok(b)
    }

    pub fn f(&mut self, n: u32) -> Result<u32, Truncated> {
        let mut v = 0u32;
        for _ in 0..n {
            v = v << 1 | self.bit()?;
        }
        Ok(v)
    }

    pub fn flag(&mut self) -> Result<bool, Truncated> {
        Ok(self.bit()? == 1)
    }

    pub fn u8(&mut self, n: u32) -> Result<u8, Truncated> {
        Ok(self.f(n)? as u8)
    }

    pub fn su(&mut self, n: u32) -> Result<i32, Truncated> {
        let v = self.f(n)? as i32;
        let sign = 1i32 << (n - 1);
        Ok(if v & sign != 0 { v - 2 * sign } else { v })
    }

    pub fn ns(&mut self, n: u32) -> Result<u32, Truncated> {
        if n <= 1 {
            return Ok(0);
        }
        let w = 32 - n.leading_zeros();
        let m = (1u32 << w) - n;
        let v = self.f(w - 1)?;
        if v < m {
            return Ok(v);
        }
        Ok((v << 1) - m + self.bit()?)
    }

    pub fn uvlc(&mut self) -> Result<u32, Truncated> {
        let mut zeros = 0u32;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros >= 32 {
                return Ok(u32::MAX);
            }
        }
        Ok(self.f(zeros)?.saturating_add((1u32 << zeros) - 1))
    }

    pub fn byte_align(&mut self) {
        self.pos = self.pos.next_multiple_of(8);
    }
}

pub const SELECT: u8 = 2;
const CP_BT_709: u8 = 1;
const TC_SRGB: u8 = 13;
const MC_IDENTITY: u8 = 0;
const UNSPECIFIED: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorConfig {
    pub bit_depth: u8,
    pub mono_chrome: bool,
    pub color_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
    pub color_range: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub chroma_sample_position: u8,
    pub separate_uv_delta_q: bool,
}

impl ColorConfig {
    pub fn num_planes(&self) -> u8 {
        if self.mono_chrome { 1 } else { 3 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SequenceHeader {
    pub seq_profile: u8,
    pub still_picture: bool,
    pub reduced_still_picture_header: bool,
    pub decoder_model_info_present_flag: bool,
    pub equal_picture_interval: bool,
    pub buffer_removal_time_length_minus_1: u8,
    pub frame_presentation_time_length_minus_1: u8,
    pub operating_points_cnt_minus_1: u8,
    pub operating_point_idc: [u16; 32],
    pub decoder_model_present_for_this_op: [bool; 32],
    pub seq_level_idx_0: u8,
    /// `seq_tier[0]`
    pub seq_tier_0: u8,
    pub frame_width_bits: u8,
    pub frame_height_bits: u8,
    pub max_frame_width: u32,
    pub max_frame_height: u32,
    pub frame_id_numbers_present_flag: bool,
    pub delta_frame_id_length_minus_2: u8,
    pub additional_frame_id_length_minus_1: u8,
    pub use_128x128_superblock: bool,
    pub enable_filter_intra: bool,
    pub enable_intra_edge_filter: bool,
    pub enable_interintra_compound: bool,
    pub enable_masked_compound: bool,
    pub enable_warped_motion: bool,
    pub enable_dual_filter: bool,
    pub enable_order_hint: bool,
    pub enable_jnt_comp: bool,
    pub enable_ref_frame_mvs: bool,
    pub seq_force_screen_content_tools: u8,
    pub seq_force_integer_mv: u8,
    pub order_hint_bits: u8,
    pub enable_superres: bool,
    pub enable_cdef: bool,
    pub enable_restoration: bool,
    pub color: ColorConfig,
    pub film_grain_params_present: bool,
}

impl SequenceHeader {
    pub fn operating_point_idc(&self) -> u16 {
        self.operating_point_idc[0]
    }

    pub fn id_len(&self) -> u32 {
        u32::from(self.additional_frame_id_length_minus_1)
            + u32::from(self.delta_frame_id_length_minus_2)
            + 3
    }

    /// A repeat may differ only in its operating parameters, section 7.5.
    pub fn same_sequence(&self, other: &SequenceHeader) -> bool {
        let strip = |s: &SequenceHeader| SequenceHeader {
            decoder_model_present_for_this_op: [false; 32],
            ..*s
        };
        strip(self) == strip(other)
    }
}

fn color_config(r: &mut Bits<'_>, seq_profile: u8) -> Result<ColorConfig, SequenceError> {
    let high_bitdepth = r.flag()?;
    let bit_depth = if seq_profile == 2 && high_bitdepth {
        if r.flag()? { 12 } else { 10 }
    } else if high_bitdepth {
        10
    } else {
        8
    };
    let mono_chrome = if seq_profile == 1 { false } else { r.flag()? };
    let (mut cp, mut tc, mut mc) = (UNSPECIFIED, UNSPECIFIED, UNSPECIFIED);
    if r.flag()? {
        cp = r.u8(8)?;
        tc = r.u8(8)?;
        mc = r.u8(8)?;
    }
    let mut c = ColorConfig {
        bit_depth,
        mono_chrome,
        color_primaries: cp,
        transfer_characteristics: tc,
        matrix_coefficients: mc,
        color_range: false,
        subsampling_x: true,
        subsampling_y: true,
        chroma_sample_position: 0,
        separate_uv_delta_q: false,
    };
    if mono_chrome {
        c.color_range = r.flag()?;
        return Ok(c);
    }
    if cp == CP_BT_709 && tc == TC_SRGB && mc == MC_IDENTITY {
        // 4:4:4, which only profile 1 and 12 bit profile 2 have (6.4.2).
        if seq_profile != 1 && bit_depth != 12 {
            return Err(SequenceError::Invalid("matrix_coefficients"));
        }
        c.color_range = true;
        (c.subsampling_x, c.subsampling_y) = (false, false);
    } else {
        c.color_range = r.flag()?;
        match seq_profile {
            0 => {}
            1 => (c.subsampling_x, c.subsampling_y) = (false, false),
            _ if bit_depth == 12 => {
                c.subsampling_x = r.flag()?;
                c.subsampling_y = c.subsampling_x && r.flag()?;
            }
            _ => (c.subsampling_x, c.subsampling_y) = (true, false),
        }
        if c.subsampling_x && c.subsampling_y {
            c.chroma_sample_position = r.u8(2)?;
        }
    }
    c.separate_uv_delta_q = r.flag()?;
    Ok(c)
}

/// Refuses what dav1d refuses, so every reader agrees on which header is in force.
pub fn parse_sequence_header(payload: &[u8]) -> Result<SequenceHeader, SequenceError> {
    let r = &mut Bits::new(payload);
    let seq_profile = r.u8(3)?;
    if seq_profile > 2 {
        return Err(SequenceError::Profile(seq_profile));
    }
    let still_picture = r.flag()?;
    let reduced_still_picture_header = r.flag()?;
    if reduced_still_picture_header && !still_picture {
        return Err(SequenceError::Invalid("reduced_still_picture_header"));
    }
    let mut s = SequenceHeader {
        seq_profile,
        still_picture,
        reduced_still_picture_header,
        decoder_model_info_present_flag: false,
        equal_picture_interval: false,
        buffer_removal_time_length_minus_1: 0,
        frame_presentation_time_length_minus_1: 0,
        operating_points_cnt_minus_1: 0,
        operating_point_idc: [0; 32],
        decoder_model_present_for_this_op: [false; 32],
        seq_level_idx_0: 0,
        seq_tier_0: 0,
        frame_width_bits: 0,
        frame_height_bits: 0,
        max_frame_width: 0,
        max_frame_height: 0,
        frame_id_numbers_present_flag: false,
        delta_frame_id_length_minus_2: 0,
        additional_frame_id_length_minus_1: 0,
        use_128x128_superblock: false,
        enable_filter_intra: false,
        enable_intra_edge_filter: false,
        enable_interintra_compound: false,
        enable_masked_compound: false,
        enable_warped_motion: false,
        enable_dual_filter: false,
        enable_order_hint: false,
        enable_jnt_comp: false,
        enable_ref_frame_mvs: false,
        seq_force_screen_content_tools: SELECT,
        seq_force_integer_mv: SELECT,
        order_hint_bits: 0,
        enable_superres: false,
        enable_cdef: false,
        enable_restoration: false,
        color: ColorConfig {
            bit_depth: 8,
            mono_chrome: false,
            color_primaries: UNSPECIFIED,
            transfer_characteristics: UNSPECIFIED,
            matrix_coefficients: UNSPECIFIED,
            color_range: false,
            subsampling_x: true,
            subsampling_y: true,
            chroma_sample_position: 0,
            separate_uv_delta_q: false,
        },
        film_grain_params_present: false,
    };
    if reduced_still_picture_header {
        s.seq_level_idx_0 = r.u8(5)?;
    } else {
        operating_points(r, &mut s)?;
    }
    s.frame_width_bits = r.u8(4)? + 1;
    s.frame_height_bits = r.u8(4)? + 1;
    s.max_frame_width = r.f(u32::from(s.frame_width_bits))? + 1;
    s.max_frame_height = r.f(u32::from(s.frame_height_bits))? + 1;
    if !reduced_still_picture_header {
        s.frame_id_numbers_present_flag = r.flag()?;
    }
    if s.frame_id_numbers_present_flag {
        s.delta_frame_id_length_minus_2 = r.u8(4)?;
        s.additional_frame_id_length_minus_1 = r.u8(3)?;
    }
    s.use_128x128_superblock = r.flag()?;
    s.enable_filter_intra = r.flag()?;
    s.enable_intra_edge_filter = r.flag()?;
    if !reduced_still_picture_header {
        inter_tools(r, &mut s)?;
    }
    s.enable_superres = r.flag()?;
    s.enable_cdef = r.flag()?;
    s.enable_restoration = r.flag()?;
    s.color = color_config(r, seq_profile)?;
    s.film_grain_params_present = r.flag()?;
    r.flag()?; // trailing_one_bit
    Ok(s)
}

fn inter_tools(r: &mut Bits<'_>, s: &mut SequenceHeader) -> Result<(), SequenceError> {
    s.enable_interintra_compound = r.flag()?;
    s.enable_masked_compound = r.flag()?;
    s.enable_warped_motion = r.flag()?;
    s.enable_dual_filter = r.flag()?;
    s.enable_order_hint = r.flag()?;
    if s.enable_order_hint {
        s.enable_jnt_comp = r.flag()?;
        s.enable_ref_frame_mvs = r.flag()?;
    }
    let choose_sct = r.flag()?;
    s.seq_force_screen_content_tools = if choose_sct { SELECT } else { r.u8(1)? };
    if s.seq_force_screen_content_tools > 0 {
        let choose_imv = r.flag()?;
        s.seq_force_integer_mv = if choose_imv { SELECT } else { r.u8(1)? };
    } else {
        s.seq_force_integer_mv = SELECT;
    }
    if s.enable_order_hint {
        s.order_hint_bits = r.u8(3)? + 1;
    }
    Ok(())
}

fn operating_points(r: &mut Bits<'_>, s: &mut SequenceHeader) -> Result<(), SequenceError> {
    let mut buffer_delay_length = 0;
    if r.flag()? {
        // timing_info()
        r.f(32)?;
        r.f(32)?;
        s.equal_picture_interval = r.flag()?;
        if s.equal_picture_interval && r.uvlc()? == u32::MAX {
            return Err(SequenceError::Invalid("num_ticks_per_picture_minus_1"));
        }
        s.decoder_model_info_present_flag = r.flag()?;
        if s.decoder_model_info_present_flag {
            buffer_delay_length = r.f(5)? + 1;
            r.f(32)?;
            s.buffer_removal_time_length_minus_1 = r.u8(5)?;
            s.frame_presentation_time_length_minus_1 = r.u8(5)?;
        }
    }
    let initial_display_delay_present = r.flag()?;
    s.operating_points_cnt_minus_1 = r.u8(5)?;
    for i in 0..=usize::from(s.operating_points_cnt_minus_1) {
        let idc = r.f(12)? as u16;
        if idc != 0 && (idc & 0xFF == 0 || idc & 0xF00 == 0) {
            return Err(SequenceError::Invalid("operating_point_idc"));
        }
        s.operating_point_idc[i] = idc;
        let level = r.u8(5)?;
        let tier = if level > 7 { r.u8(1)? } else { 0 };
        if i == 0 {
            (s.seq_level_idx_0, s.seq_tier_0) = (level, tier);
        }
        if s.decoder_model_info_present_flag {
            s.decoder_model_present_for_this_op[i] = r.flag()?;
            if s.decoder_model_present_for_this_op[i] {
                r.f(buffer_delay_length)?; // decoder_buffer_delay
                r.f(buffer_delay_length)?; // encoder_buffer_delay
                r.flag()?; // low_delay_mode_flag
            }
        }
        if initial_display_delay_present && r.flag()? {
            r.f(4)?;
        }
    }
    Ok(())
}

#[cfg(test)]
// Test vectors.
#[allow(clippy::disallowed_methods, clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Fields of `(bits, value)` packed MSB first.
    fn pack(fields: &[(u32, u64)]) -> Vec<u8> {
        let mut bits = Vec::new();
        for &(n, v) in fields {
            bits.extend((0..n).rev().map(|i| (v >> i & 1) as u8));
        }
        bits.chunks(8).map(|c| c.iter().enumerate().fold(0, |b, (i, x)| b | x << (7 - i))).collect()
    }

    #[test]
    fn descriptors_read_as_section_4_10_says() {
        // 1, 0101, su(4) of 1101 is -3, ns(5) of 11 then 1 is 3*2-3+1 = 4.
        let data = [0b1010_1110, 0b1111_0000];
        let mut r = Bits::new(&data);
        assert_eq!(r.f(1), Ok(1));
        assert_eq!(r.f(4), Ok(0b0101));
        assert_eq!(r.su(4), Ok(-3));
        // ns(5): w 3, m 3, v = f(2) = 0b11 = 3, not below m, so 2v - m + bit.
        assert_eq!(r.ns(5), Ok(4));
        assert_eq!(r.pos(), 12);
        r.byte_align();
        assert_eq!(r.pos(), 16);
        assert_eq!(r.f(1), Err(Truncated));
        // uvlc of 001 01 is 2^2 - 1 + 1 = 4.
        assert_eq!(Bits::new(&[0b0010_1000]).uvlc(), Ok(4));
    }

    /// What follows the operating points, 128x96, 8 bit 4:2:0 and every tool off.
    const TAIL: [(u32, u64); 9] =
        [(4, 6), (4, 6), (7, 127), (7, 95), (1, 0), (3, 0), (4, 0), (4, 0), (12, 0)];

    #[test]
    fn a_header_gives_the_level_tier_and_layers_of_its_first_operating_point() {
        // timing info, an equal picture interval of uvlc 2 and a decoder model, then two
        // operating points, the first at level 9 of the high tier with a buffer model
        let fields = [(5, 0), (1, 1), (64, 7), (1, 1), (3, 0b011), (1, 1), (5, 3), (42, 3)];
        let points = [(1, 0), (5, 1), (12, 0x101), (5, 9), (1, 1), (1, 1), (9, 5)];
        let second = [(12, 0x547), (5, 4), (1, 0)];
        let bytes = pack(&[&fields[..], &points, &second, &TAIL].concat());
        let h = parse_sequence_header(&bytes).unwrap();
        assert_eq!((h.operating_point_idc(), h.seq_level_idx_0, h.seq_tier_0), (0x101, 9, 1));
        assert_eq!((h.operating_points_cnt_minus_1, h.operating_point_idc[1]), (1, 0x547));
        assert!(h.equal_picture_interval && h.decoder_model_info_present_flag);
        assert_eq!((h.max_frame_width, h.max_frame_height), (128, 96));
        for len in 0..bytes.len() {
            let cut = parse_sequence_header(&bytes[..len]);
            assert_eq!(cut, Err(SequenceError::Truncated), "{len} bytes");
        }
        let high = SequenceHeader { seq_tier_0: 0, ..h };
        assert!(h.same_sequence(&h) && !h.same_sequence(&high));
    }

    #[test]
    fn what_the_spec_rules_out_is_refused() {
        let parse = |fields: &[&[(u32, u64)]]| parse_sequence_header(&pack(&fields.concat()));
        let invalid = |what| Err(SequenceError::Invalid(what));
        assert_eq!(parse_sequence_header(&[0b1110_0000]), Err(SequenceError::Profile(7)));
        assert_eq!(parse_sequence_header(&[0]), Err(SequenceError::Truncated));
        assert_eq!(parse(&[&[(5, 0b00001), (32, 0)]]), invalid("reduced_still_picture_header"));
        let ticks = [(5, 0), (1, 1), (64, 7), (1, 1), (32, 0)];
        assert_eq!(parse(&[&ticks]), invalid("num_ticks_per_picture_minus_1"));
        for (idc, taken) in [(0, true), (0x101, true), (0x001, false), (0x100, false)] {
            let parsed = parse(&[&[(5, 0), (2, 0), (5, 0), (12, idc), (5, 0)], &TAIL]);
            let refused = invalid("operating_point_idc");
            assert!(if taken { parsed.is_ok() } else { parsed == refused }, "idc {idc:#x}");
        }
        // cdef and restoration off, 8 bit, then a colour description of sRGB identity
        let srgb = [(2, 0), (3, 0b001), (24, 0x01_0D_00), (8, 0xFF)];
        let head = [(5, 0), (2, 0), (5, 0), (12, 0), (5, 0)];
        let parsed = parse(&[&head, &TAIL[..8], &srgb]);
        assert_eq!(parsed, invalid("matrix_coefficients"));
    }
}
