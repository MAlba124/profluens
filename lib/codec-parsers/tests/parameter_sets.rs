#![allow(clippy::disallowed_methods, clippy::expect_used)]

use profluens_codec_parsers::bits::{BitWriter, push_ebsp};
use profluens_codec_parsers::{h264parse, h265parse};

fn nal_of(header: &[u8], w: &BitWriter) -> Vec<u8> {
    let mut nal = header.to_vec();
    push_ebsp(w.as_bytes(), &mut nal);
    nal
}

/// Main profile 1280x720, frames only, no crop, no VUI.
fn avc_main_720p() -> Vec<u8> {
    let mut w = BitWriter::new();
    w.u(77, 8);
    w.u(0x40, 8);
    w.u(31, 8);
    w.ue(0);
    w.ue(0);
    w.ue(0);
    w.ue(2);
    w.ue(3);
    w.flag(false);
    w.ue(79);
    w.ue(44);
    w.flag(true);
    w.flag(true);
    w.flag(false);
    w.flag(false);
    w.rbsp_trailing_bits();
    nal_of(&[0x67], &w)
}

/// High profile 1920x1080 4:2:0 8 bit, cropped to 1080.
fn avc_high_1080p() -> Vec<u8> {
    let mut w = BitWriter::new();
    w.u(100, 8);
    w.u(0, 8);
    w.u(40, 8);
    w.ue(0);
    w.ue(1);
    w.ue(0);
    w.ue(0);
    w.flag(false);
    w.flag(false);
    w.ue(0);
    w.ue(0);
    w.ue(2);
    w.ue(4);
    w.flag(false);
    w.ue(119);
    w.ue(67);
    w.flag(true);
    w.flag(true);
    w.flag(true);
    w.ue(0);
    w.ue(0);
    w.ue(0);
    w.ue(4);
    w.flag(false);
    w.rbsp_trailing_bits();
    nal_of(&[0x67], &w)
}

/// Main profile 1920x1080 with a VUI stating 1:1 and BT.709.
fn hevc_main_1080p() -> Vec<u8> {
    hevc_1080p(1, 0x6000_0000, None)
}

/// A 1920x1080 SPS of `profile_idc` and `compatible` flags. With `extensions` it carries the
/// seven flags after the range one and the nine range flags, and no VUI.
fn hevc_1080p(profile_idc: u32, compatible: u32, extensions: Option<(u32, u32)>) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.u(0, 4);
    w.u(0, 3);
    w.flag(true);
    w.u(0, 2);
    w.flag(false);
    w.u(profile_idc, 5);
    w.u(compatible, 32);
    w.u(0b1001, 4);
    w.u(0, 32);
    w.u(0, 12);
    w.u(93, 8);
    w.ue(0);
    w.ue(1);
    w.ue(1920);
    w.ue(1080);
    w.flag(false);
    w.ue(0);
    w.ue(0);
    w.ue(4);
    w.flag(true);
    w.ue(4);
    w.ue(2);
    w.ue(0);
    w.ue(0);
    w.ue(3);
    w.ue(0);
    w.ue(3);
    w.ue(0);
    w.ue(0);
    w.flag(false);
    w.flag(true);
    w.flag(true);
    w.flag(false);
    w.ue(0);
    w.flag(false);
    w.flag(true);
    w.flag(true);
    match extensions {
        None => {
            w.flag(true);
            w.flag(true);
            w.u(1, 8);
            w.flag(false);
            w.flag(true);
            w.u(5, 3);
            w.flag(false);
            w.flag(true);
            w.u(1, 8);
            w.u(1, 8);
            w.u(1, 8);
            w.flag(false);
            w.u(0, 6);
            w.flag(false);
        }
        Some((others, range_flags)) => {
            w.flag(false);
            w.flag(true);
            w.flag(true);
            w.u(others, 7);
            w.u(range_flags, 9);
        }
    }
    w.rbsp_trailing_bits();
    nal_of(&[0x42, 0x01], &w)
}

fn avc_picture(s: &h264parse::Sps) -> (u32, u32, u32, u32, bool) {
    (s.width(), s.height(), s.chroma_format_idc, s.bit_depth_luma_minus8, s.frame_mbs_only_flag)
}

#[test]
fn whole_sets_read_as_written() {
    let main = h264parse::parse_sps(&avc_main_720p()).expect("main");
    assert_eq!((main.width(), main.height(), main.chroma_format_idc), (1280, 720, 1));
    let high = h264parse::parse_sps(&avc_high_1080p()).expect("high");
    assert_eq!((high.width(), high.height(), high.chroma_format_idc), (1920, 1080, 1));
    let hevc = h265parse::parse_sps(&hevc_main_1080p()).expect("hevc");
    assert_eq!((hevc.width(), hevc.height(), hevc.chroma_format_idc), (1920, 1080, 1));
    assert_eq!(hevc.sar, (1, 1));
    assert_eq!(hevc.colour.matrix, Some(profluens_video::color::Matrix::Bt709));
}

#[test]
fn an_avc_sps_cut_before_its_last_field_is_refused() {
    let mut accepted = Vec::new();
    for (name, nal) in [("main 720p", avc_main_720p()), ("high 1080p", avc_high_1080p())] {
        for cut in 1..nal.len() - 1 {
            if let Some(sps) = h264parse::parse_sps(&nal[..cut]) {
                accepted.push(format!("{name} cut to {cut} reads {:?}", avc_picture(&sps)));
            }
        }
    }
    assert!(accepted.is_empty(), "{}", accepted.join("\n"));
}

#[test]
fn an_avc_exp_golomb_code_past_u32_is_refused() {
    let mut w = BitWriter::new();
    w.u(77, 8);
    w.u(0x40, 8);
    w.u(31, 8);
    w.ue(0);
    w.ue(0);
    w.ue(0);
    w.ue(2);
    w.ue(3);
    w.flag(false);
    w.u(0, 32);
    w.u(0xFFFF_FFFF, 32);
    w.ue(44);
    w.flag(true);
    w.flag(true);
    w.flag(false);
    w.flag(false);
    w.rbsp_trailing_bits();
    let got = h264parse::parse_sps(&nal_of(&[0x67], &w)).map(|sps| avc_picture(&sps));
    assert_eq!(got, None, "pic_width_in_mbs_minus1 past u32 read as {got:?}");
}

#[test]
fn an_avc_pps_cut_before_its_last_field_is_refused() {
    let mut w = BitWriter::new();
    w.ue(0);
    w.ue(0);
    w.flag(true);
    w.flag(false);
    w.ue(0);
    w.ue(2);
    w.ue(0);
    w.flag(false);
    w.u(0, 2);
    w.se(-4);
    w.se(0);
    w.se(2);
    w.flag(true);
    w.flag(false);
    w.flag(false);
    w.rbsp_trailing_bits();
    let nal = nal_of(&[0x68], &w);
    assert!(h264parse::parse_pps(&nal).is_some());
    let accepted: Vec<usize> =
        (1..nal.len() - 1).filter(|&cut| h264parse::parse_pps(&nal[..cut]).is_some()).collect();
    assert!(accepted.is_empty(), "cuts read as a PPS {accepted:?}");
}

#[test]
fn a_hevc_sps_cut_in_its_vui_states_no_signal() {
    let nal = hevc_main_1080p();
    let whole = h265parse::parse_sps(&nal).expect("whole");
    let stated = (whole.sar, whole.colour);
    let none = ((0, 0), Default::default());
    let mut wrong = Vec::new();
    for cut in 3..nal.len() {
        let Some(sps) = h265parse::parse_sps(&nal[..cut]) else { continue };
        let picture = (sps.width(), sps.height(), sps.chroma_format_idc, sps.bit_depth_luma_minus8);
        let signal = (sps.sar, sps.colour);
        if picture != (1920, 1080, 1, 0) || (signal != stated && signal != none) {
            wrong.push(format!("cut to {cut} reads {picture:?} {signal:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A PPS with tiles, deblocking and a range extension. Two wide columns put a run of zero bits in
/// it, so its NAL carries an emulation byte.
fn hevc_pps_fields(writer: &mut BitWriter) {
    writer.ue(0);
    writer.ue(0);
    writer.flag(false);
    writer.flag(false);
    writer.u(0, 3);
    writer.flag(true);
    writer.flag(true);
    writer.ue(2);
    writer.ue(1);
    writer.se(-4);
    writer.flag(false);
    writer.flag(true);
    writer.flag(true);
    writer.ue(1);
    writer.se(2);
    writer.se(-2);
    writer.flag(true);
    writer.flag(true);
    writer.flag(false);
    writer.flag(false);
    writer.flag(true);
    writer.flag(true);
    writer.ue(2);
    writer.ue(1);
    writer.flag(false);
    writer.ue(0xFFFF);
    writer.ue(0xFFFF);
    writer.ue(7);
    writer.flag(false);
    writer.flag(true);
    writer.flag(true);
    writer.flag(true);
    writer.flag(false);
    writer.se(3);
    writer.se(-2);
    writer.flag(false);
    writer.flag(true);
    writer.ue(2);
    writer.flag(true);
    writer.flag(true);
    writer.flag(true);
    writer.u(0, 3);
    writer.u(0, 4);
    writer.ue(1);
    writer.flag(true);
    writer.flag(true);
    writer.ue(1);
    writer.ue(1);
    writer.se(3);
    writer.se(-3);
    writer.se(1);
    writer.se(-1);
    writer.ue(2);
    writer.ue(1);
}

fn hevc_pps() -> Vec<u8> {
    let mut writer = BitWriter::new();
    hevc_pps_fields(&mut writer);
    writer.rbsp_trailing_bits();
    let nal = nal_of(&[0x44, 0x01], &writer);
    assert!(nal.len() > 2 + writer.as_bytes().len(), "the fixture carries an emulation byte");
    nal
}

#[test]
fn a_hevc_pps_with_trailing_zero_bytes_and_emulation_bytes_parses_the_same() {
    let nal = hevc_pps();
    let whole = h265parse::parse_pps(&nal).expect("whole");
    assert_eq!(whole.column_width_minus1, [0xFFFF, 0xFFFF]);
    assert_eq!((whole.row_height_minus1.as_slice(), whole.pps_tc_offset_div2), (&[7][..], -2));
    assert_eq!(
        (whole.range.cr_qp_offset_list[1], whole.range.log2_sao_offset_scale_chroma),
        (-1, 1)
    );
    let mut padded = nal.clone();
    padded.extend_from_slice(&[0, 0, 0, 0]);
    let more = h265parse::parse_pps(&padded).expect("padded");
    assert_eq!(format!("{whole:?}"), format!("{more:?}"));
}

#[test]
fn a_hevc_pps_cut_before_its_last_field_is_refused() {
    let mut fields = BitWriter::new();
    hevc_pps_fields(&mut fields);
    assert_ne!(fields.bit_len() % 8, 0, "the last field reaches into the last byte");
    let nal = hevc_pps();
    let accepted: Vec<usize> =
        (3..nal.len()).filter(|&cut| h265parse::parse_pps(&nal[..cut]).is_some()).collect();
    assert!(accepted.is_empty(), "cuts of {} bytes read as a PPS {accepted:?}", nal.len());
}

#[test]
fn the_hevc_range_flags_are_read_past_every_extension_flag() {
    const RANGE_EXTENSIONS: u32 = 4;
    let rext_only = 1 << (31 - RANGE_EXTENSIONS);
    let range_flags = 0b1_0000_0001;
    let expected = 1 | 1 << 8;
    for (others, has_extension) in [(0, false), (0b100_0000, true), (0b001_0000, true)] {
        let nal = hevc_1080p(RANGE_EXTENSIONS, rext_only, Some((others, range_flags)));
        let sps = h265parse::parse_sps(&nal).expect("parses");
        assert_eq!(
            (sps.range_ext, sps.has_extension),
            (expected, has_extension),
            "other extension flags {others:07b}"
        );
    }
}
