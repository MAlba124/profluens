//! `vaapih264enc`, VA-API H.264 encode. NV12/I420 in, Annex-B or AVCC out.
//! IDR + P only, no reordering, up to [`REFS`] references a P picture, headers authored here and
//! sent as packed headers.

use profluens_codec_parsers::config::NalCodec;
use profluens_codec_parsers::level;
use profluens_core::element::{ElementDesc, PadDesc, PropDesc};
use profluens_core::format::OfferDesc;
use profluens_video::color::StreamColor;

use crate::bitwriter::{BitWriter, annexb_nal};
use crate::colour;
use crate::enc::{self, EncEngine, InFormat};
use crate::encshell::{self, EIGHT_SINKS, GPU_SINKS, OUT_FIELDS, Rate, SAME_SIZE, prop};
use crate::ffi;
use crate::h26xenc::{self, ALIGN, H26xEnc, Opened, Opening, Packed, Session};
use crate::probe::EncRefs;

pub use crate::h26xenc::{DEFAULT_QP, REFS};

const FAM_ANNEXB: &str = "h264/annexb";
const FAM_AVCC: &str = "h264/avcc";

static SRC_OFFERS: [OfferDesc; 3] = [
    OfferDesc { family: FAM_ANNEXB, fields: &OUT_FIELDS },
    OfferDesc { family: FAM_AVCC, fields: &OUT_FIELDS },
    OfferDesc::any("bytes"),
];

static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &SRC_OFFERS }];

/// [`encshell::RATE_PROPS`] and VDEnc for the asking.
static PROPS: [PropDesc; 6] = {
    let [qp, bitrate, gop, key, hrd] = encshell::RATE_PROPS;
    [qp, bitrate, gop, key, hrd, prop("low-power", false)]
};

// Cold, once per default build.
#[allow(clippy::disallowed_methods)]
pub(crate) static DESC: ElementDesc = ElementDesc {
    props: &PROPS,
    couplings: &SAME_SIZE,
    ..encshell::desc("vaapih264enc", &EIGHT_SINKS, &SRCS, Some(|| Box::new(VaapiH264Enc::new())))
};

static DESC_GPU: ElementDesc = ElementDesc { sinks: &GPU_SINKS, make_default: None, ..DESC };

/// max_num_ref_frames of the SPS, [`REFS`] or what the level's DPB holds of the picture
/// (A.3.1 item h), the same before a session and in it.
fn sps_refs(mbs_w: u32, mbs_h: u32, level: u8) -> u32 {
    (level::h264_dpb_mbs(level) / (mbs_w * mbs_h).max(1)).clamp(1, REFS)
}

const PROFILE_HIGH: u8 = 100;

/// The SPS and PPS (Annex B) a session writes, known before a device opens, `color` the one
/// [`VaapiH264Enc::with_colour`] pins.
/// radeonsi writes sets of its own over these, on some GPUs without the 8x8 transform, there only
/// the ones in band describe the stream.
pub fn parameter_sets(
    width: u32,
    height: u32,
    fps: (u32, u32),
    qp: u8,
    color: &StreamColor,
) -> (Vec<u8>, Vec<u8>) {
    let (coded_w, coded_h) =
        (enc::align_up(width.max(2), ALIGN), enc::align_up(height.max(2), ALIGN));
    let level = level::h264(coded_w / 16, coded_h / 16, fps);
    let refs = sps_refs(coded_w / 16, coded_h / 16, level);
    let vui = colour::vui_colour(color);
    (write_sps(coded_w, coded_h, width.max(2), height.max(2), fps, level, refs, vui), write_pps(qp))
}

/// profile_idc, constraint flags and level_idc of the SPS, the RFC 6381 `avc1` bytes.
pub fn profile_level(width: u32, height: u32, fps: (u32, u32)) -> [u8; 3] {
    [PROFILE_HIGH, 0, level::h264(width.div_ceil(16), height.div_ceil(16), fps)]
}

/// VA-API H.264 encoder element.
pub type VaapiH264Enc = H26xEnc<H264>;

#[derive(Default)]
pub struct H264 {
    /// Two IDR pictures in a row differ in it (7.4.3), across sessions too.
    idr_pic_id: u16,
}

pub(crate) struct State {
    level: u8,
    /// Where the PPS starts in the session's head.
    pps_at: usize,
    /// max_num_ref_frames of the SPS.
    sps_refs: u32,
}

impl h26xenc::Codec for H264 {
    const DESC: &'static ElementDesc = &DESC;
    const DESC_GPU: &'static ElementDesc = &DESC_GPU;
    const NALS: NalCodec = NalCodec::H264;
    const ANNEXB: &'static str = FAM_ANNEXB;
    const PREFIXED: &'static str = FAM_AVCC;
    const TEN: bool = false;
    const LOW_POWER: bool = false;
    const HDR_SEI: bool = false;
    const SETS: u32 = ffi::VA_ENC_PACKED_HEADER_SEQUENCE | ffi::VA_ENC_PACKED_HEADER_PICTURE;

    type State = State;
    type Sequence = ffi::VAEncSequenceParameterBufferH264;
    type Picture = ffi::VAEncPictureParameterBufferH264;
    type Slice = ffi::VAEncSliceParameterBufferH264;

    fn profile(_ten: bool) -> (ffi::VAProfile, &'static str) {
        (ffi::VAProfileH264High, "H264High")
    }

    fn refs(fmt: InFormat, driver: EncRefs) -> u32 {
        let (mbs_w, mbs_h) = (fmt.width.div_ceil(16), fmt.height.div_ceil(16));
        sps_refs(mbs_w, mbs_h, level::h264(mbs_w, mbs_h, fmt.fps)).min(driver.l0).max(1)
    }

    // Cold, once per session.
    #[allow(clippy::disallowed_methods)]
    fn open(&mut self, opening: &Opening<'_>) -> Opened<State> {
        let Opening { fmt, qp, vui, .. } = *opening;
        let (sps, pps) = parameter_sets(fmt.width, fmt.height, fmt.fps, qp, vui);
        let (coded_w, coded_h) = opening.engine.coded();
        let (mbs_w, mbs_h) = (coded_w / 16, coded_h / 16);
        let level = level::h264(mbs_w, mbs_h, fmt.fps);
        let state = State { level, pps_at: sps.len(), sps_refs: sps_refs(mbs_w, mbs_h, level) };
        Opened { state, level, head: [&sps[..], &pps].concat(), record: avcc_record(&sps, &pps) }
    }

    fn sets(session: &Session<Self>) -> impl Iterator<Item = Packed<'_>> {
        let (sps, pps) = session.head.split_at(session.state.pps_at);
        [
            (ffi::VA_ENC_PACKED_HEADER_SEQUENCE, ffi::VAEncPackedHeaderSequence, sps),
            (ffi::VA_ENC_PACKED_HEADER_PICTURE, ffi::VAEncPackedHeaderPicture, pps),
        ]
        .into_iter()
    }

    fn sequence(session: &Session<Self>, fmt: InFormat, rate: &Rate) -> Self::Sequence {
        seq_param(&session.engine, fmt, rate, &session.state)
    }

    fn picture(session: &Session<Self>, rate: &Rate, coded: ffi::VABufferID) -> Self::Picture {
        pic_param(session, rate.qp, coded)
    }

    fn slice(&self, session: &Session<Self>) -> Self::Slice {
        slice_param(session, self.idr_pic_id)
    }

    fn slice_header(&self, session: &Session<Self>, writer: &mut BitWriter) {
        let refs = session.refs_now();
        write_slice_header(writer, session.key(), session.pos, self.idr_pic_id, refs);
    }

    fn restart(&mut self) {
        self.idr_pic_id = self.idr_pic_id.wrapping_add(1) & 0xF;
    }
}

fn seq_param(
    engine: &EncEngine,
    fmt: InFormat,
    rate: &Rate,
    state: &State,
) -> ffi::VAEncSequenceParameterBufferH264 {
    let seq_fields: u32 = 1 // chroma_format_idc = 1 (4:2:0)
        | 1 << 2  // frame_mbs_only_flag
        | 1 << 5  // direct_8x8_inference_flag
        | 4 << 6  // log2_max_frame_num_minus4 = 4 (MaxFrameNum 256)
        | 4 << 12;
    let crop_r = (engine.coded_w - engine.width) / 2;
    let crop_b = (engine.coded_h - engine.height) / 2;
    ffi::VAEncSequenceParameterBufferH264 {
        seq_parameter_set_id: 0,
        level_idc: state.level,
        intra_period: rate.gop,
        intra_idr_period: rate.gop,
        ip_period: 1,
        bits_per_second: rate.bits_per_second(),
        max_num_ref_frames: state.sps_refs,
        picture_width_in_mbs: (engine.coded_w / 16) as u16,
        picture_height_in_mbs: (engine.coded_h / 16) as u16,
        seq_fields,
        bit_depth_luma_minus8: 0,
        bit_depth_chroma_minus8: 0,
        num_ref_frames_in_pic_order_cnt_cycle: 0,
        offset_for_non_ref_pic: 0,
        offset_for_top_to_bottom_field: 0,
        offset_for_ref_frame: [0; 256],
        frame_cropping_flag: (crop_r > 0 || crop_b > 0) as u8,
        frame_crop_left_offset: 0,
        frame_crop_right_offset: crop_r,
        frame_crop_top_offset: 0,
        frame_crop_bottom_offset: crop_b,
        vui_parameters_present_flag: 0,
        vui_fields: 0,
        aspect_ratio_idc: 0,
        sar_width: 0,
        sar_height: 0,
        num_units_in_tick: if fmt.fps.0 > 0 { fmt.fps.1 } else { 1 },
        time_scale: if fmt.fps.0 > 0 { fmt.fps.0.saturating_mul(2) } else { 60 },
        va_reserved: [0; ffi::VA_PADDING_LOW],
    }
}

fn ref_pic(surface: ffi::VASurfaceID, frame_num: u32) -> ffi::VAPictureH264 {
    ffi::VAPictureH264 {
        picture_id: surface,
        frame_idx: frame_num,
        flags: ffi::VA_PICTURE_H264_SHORT_TERM_REFERENCE,
        TopFieldOrderCnt: (frame_num * 2) as i32,
        BottomFieldOrderCnt: (frame_num * 2) as i32,
        va_reserved: [0; ffi::VA_PADDING_LOW],
    }
}

/// The references of the session's next picture as the driver takes them.
fn ref_list<const N: usize>(session: &Session<H264>) -> [ffi::VAPictureH264; N] {
    let mut list = [ffi::VAPictureH264::invalid(); N];
    for (entry, (surface, frame_num)) in list.iter_mut().zip(session.ref_list()) {
        *entry = ref_pic(surface, frame_num);
    }
    list
}

fn pic_param(
    session: &Session<H264>,
    qp: u8,
    coded_buf: ffi::VABufferID,
) -> ffi::VAEncPictureParameterBufferH264 {
    let pic_fields: u32 = u32::from(session.key())
        | 1 << 1  // reference_pic_flag = 1 (every frame is a reference here)
        | 1 << 3 // entropy_coding_mode_flag = 1 (CABAC)
        | 1 << 8; // transform_8x8_mode_flag, High's 8x8 transform, as the PPS says
    ffi::VAEncPictureParameterBufferH264 {
        CurrPic: ref_pic(session.engine.recon_cur(), session.pos),
        ReferenceFrames: ref_list(session),
        coded_buf,
        pic_parameter_set_id: 0,
        seq_parameter_set_id: 0,
        last_picture: 0,
        frame_num: session.pos as u16,
        pic_init_qp: qp,
        num_ref_idx_l0_active_minus1: 0,
        num_ref_idx_l1_active_minus1: 0,
        chroma_qp_index_offset: 0,
        second_chroma_qp_index_offset: 0,
        pic_fields,
        va_reserved: [0; ffi::VA_PADDING_LOW],
    }
}

fn slice_param(session: &Session<H264>, idr_pic_id: u16) -> ffi::VAEncSliceParameterBufferH264 {
    let refs = session.refs_now();
    let (coded_w, coded_h) = session.engine.coded();
    ffi::VAEncSliceParameterBufferH264 {
        macroblock_address: 0,
        num_macroblocks: (coded_w / 16) * (coded_h / 16),
        macroblock_info: ffi::VA_INVALID_ID,
        slice_type: if session.key() { 2 } else { 0 },
        pic_parameter_set_id: 0,
        idr_pic_id,
        pic_order_cnt_lsb: (session.pos * 2) as u16,
        delta_pic_order_cnt_bottom: 0,
        delta_pic_order_cnt: [0; 2],
        direct_spatial_mv_pred_flag: 0,
        // the PPS default is one, as the slice header says
        num_ref_idx_active_override_flag: (refs > 1) as u8,
        num_ref_idx_l0_active_minus1: refs.saturating_sub(1) as u8,
        num_ref_idx_l1_active_minus1: 0,
        RefPicList0: ref_list(session),
        RefPicList1: [ffi::VAPictureH264::invalid(); 32],
        luma_log2_weight_denom: 0,
        chroma_log2_weight_denom: 0,
        luma_weight_l0_flag: 0,
        luma_weight_l0: [0; 32],
        luma_offset_l0: [0; 32],
        chroma_weight_l0_flag: 0,
        chroma_weight_l0: [[0; 2]; 32],
        chroma_offset_l0: [[0; 2]; 32],
        luma_weight_l1_flag: 0,
        luma_weight_l1: [0; 32],
        luma_offset_l1: [0; 32],
        chroma_weight_l1_flag: 0,
        chroma_weight_l1: [[0; 2]; 32],
        chroma_offset_l1: [[0; 2]; 32],
        cabac_init_idc: 0,
        slice_qp_delta: 0,
        disable_deblocking_filter_idc: 0,
        slice_alpha_c0_offset_div2: 0,
        slice_beta_offset_div2: 0,
        va_reserved: [0; ffi::VA_PADDING_LOW],
    }
}

#[allow(clippy::too_many_arguments)]
fn write_sps(
    coded_w: u32,
    coded_h: u32,
    width: u32,
    height: u32,
    fps: (u32, u32),
    level: u8,
    refs: u32,
    colour: Option<(bool, u8, u8, u8)>,
) -> Vec<u8> {
    let mbs_w = coded_w / 16;
    let mbs_h = coded_h / 16;
    let crop_r = (coded_w - width) / 2;
    let crop_b = (coded_h - height) / 2;

    let mut w = BitWriter::new();
    w.u(u32::from(PROFILE_HIGH), 8);
    w.u(0, 8); // constraint_set flags + reserved_zero_2bits
    w.u(level as u32, 8);
    w.ue(0); // seq_parameter_set_id
    w.ue(1); // chroma_format_idc = 4:2:0
    w.ue(0); // bit_depth_luma_minus8
    w.ue(0); // bit_depth_chroma_minus8
    w.flag(false); // qpprime_y_zero_transform_bypass_flag
    w.flag(false); // seq_scaling_matrix_present_flag
    w.ue(4); // log2_max_frame_num_minus4 -> MaxFrameNum = 256
    // POC type 0, not 2. Real decoders mishandle type 2, x264 always emits 0.
    w.ue(0); // pic_order_cnt_type
    w.ue(4); // log2_max_pic_order_cnt_lsb_minus4 -> MaxPicOrderCntLsb = 256
    w.ue(refs); // max_num_ref_frames
    w.flag(false); // gaps_in_frame_num_value_allowed_flag
    w.ue(mbs_w - 1); // pic_width_in_mbs_minus1
    w.ue(mbs_h - 1); // pic_height_in_map_units_minus1
    w.flag(true); // frame_mbs_only_flag
    w.flag(true); // direct_8x8_inference_flag
    let cropping = crop_r > 0 || crop_b > 0;
    w.flag(cropping);
    if cropping {
        w.ue(0); // frame_crop_left_offset
        w.ue(crop_r); // frame_crop_right_offset (already in CropUnitX)
        w.ue(0); // frame_crop_top_offset
        w.ue(crop_b); // frame_crop_bottom_offset (already in CropUnitY)
    }
    // bitstream_restriction declares zero reorder depth (E.2.1). Without it a decoder buffers
    // for worst-case reordering, oxideav-h264 among them.
    w.flag(true); // vui_parameters_present_flag
    w.flag(false); // aspect_ratio_info_present_flag
    w.flag(false); // overscan_info_present_flag
    w.flag(colour.is_some()); // video_signal_type_present_flag
    if let Some((full, primaries, transfer, matrix)) = colour {
        w.u(5, 3); // video_format, unspecified
        w.flag(full); // video_full_range_flag
        // an absent description reads as 2, unspecified (E.2.1)
        let described = (primaries, transfer, matrix) != (2, 2, 2);
        w.flag(described); // colour_description_present_flag
        if described {
            w.u(u32::from(primaries), 8); // colour_primaries
            w.u(u32::from(transfer), 8); // transfer_characteristics
            w.u(u32::from(matrix), 8); // matrix_coefficients
        }
    }
    w.flag(false); // chroma_loc_info_present_flag
    let have_fps = fps.0 > 0;
    w.flag(have_fps); // timing_info_present_flag
    if have_fps {
        w.u(fps.1, 32); // num_units_in_tick
        w.u(fps.0.saturating_mul(2), 32); // time_scale, two ticks per frame (E.2.1)
        w.flag(true); // fixed_frame_rate_flag
    }
    w.flag(false); // nal_hrd_parameters_present_flag
    w.flag(false); // vcl_hrd_parameters_present_flag
    w.flag(false); // pic_struct_present_flag
    w.flag(true); // bitstream_restriction_flag
    w.flag(true); // motion_vectors_over_pic_boundaries_flag
    w.ue(0); // max_bytes_per_pic_denom (unlimited)
    w.ue(0); // max_bits_per_mb_denom (unlimited)
    w.ue(15); // log2_max_mv_length_horizontal
    w.ue(15); // log2_max_mv_length_vertical
    w.ue(0); // max_num_reorder_frames, decode order == output order
    w.ue(refs); // max_dec_frame_buffering (>= max_num_ref_frames)
    w.rbsp_trailing_bits();
    annexb_nal(&[0x67], &w.into_bytes())
}

fn write_pps(qp: u8) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.ue(0); // pic_parameter_set_id
    w.ue(0); // seq_parameter_set_id
    w.flag(true); // entropy_coding_mode_flag = CABAC
    w.flag(false); // bottom_field_pic_order_in_frame_present_flag
    w.ue(0); // num_slice_groups_minus1
    w.ue(0); // num_ref_idx_l0_default_active_minus1
    w.ue(0); // num_ref_idx_l1_default_active_minus1
    w.flag(false); // weighted_pred_flag
    w.u(0, 2); // weighted_bipred_idc
    w.se(qp as i32 - 26); // pic_init_qp_minus26
    w.se(0); // pic_init_qs_minus26
    w.se(0); // chroma_qp_index_offset
    w.flag(false); // deblocking_filter_control_present_flag
    w.flag(false); // constrained_intra_pred_flag
    w.flag(false); // redundant_pic_cnt_present_flag
    // High's tail (7.3.2.2), VPL codes the 8x8 transform too
    w.flag(true); // transform_8x8_mode_flag
    w.flag(false); // pic_scaling_matrix_present_flag
    w.se(0); // second_chroma_qp_index_offset
    w.rbsp_trailing_bits();
    annexb_nal(&[0x68], &w.into_bytes())
}

/// The packed slice header into `w`, its bit length is `w.bit_len()`. A P slice takes `refs`
/// references.
fn write_slice_header(w: &mut BitWriter, is_idr: bool, frame_num: u32, idr_pic_id: u16, refs: u32) {
    // Start code and NAL header count toward bit_length, the driver treats the buffer as literal
    // stream.
    for b in [0u8, 0, 0, 1, if is_idr { 0x65 } else { 0x41 }] {
        w.u(b as u32, 8);
    }
    w.ue(0); // first_mb_in_slice
    w.ue(if is_idr { 7 } else { 5 }); // slice_type (I-all / P-all)
    w.ue(0); // pic_parameter_set_id
    w.u(frame_num & 0xFF, 8); // frame_num, log2_max_frame_num = 8
    if is_idr {
        w.ue(idr_pic_id as u32); // idr_pic_id
    }
    // pic_order_cnt_lsb, 8 bits, 2 per frame. Wrapping is the decoder's job (8.2.1.1).
    w.u((frame_num * 2) & 0xFF, 8);
    if !is_idr {
        w.flag(refs > 1); // num_ref_idx_active_override_flag, the PPS default is one
        if refs > 1 {
            w.ue(refs - 1); // num_ref_idx_l0_active_minus1
        }
        w.flag(false); // ref_pic_list_modification_flag_l0 (7.3.3.1)
    }
    if is_idr {
        w.flag(false); // no_output_of_prior_pics_flag
        w.flag(false); // long_term_reference_flag
    } else {
        w.flag(false); // adaptive_ref_pic_marking_mode_flag (sliding window)
    }
    if !is_idr {
        w.ue(0); // cabac_init_idc (entropy_coding_mode_flag is 1)
    }
    w.se(0); // slice_qp_delta
}

// Cold, once at announce.
#[allow(clippy::disallowed_methods)]
fn avcc_record(sps_nal: &[u8], pps_nal: &[u8]) -> Vec<u8> {
    let sps = &sps_nal[4..];
    let pps = &pps_nal[4..];
    let mut v = Vec::with_capacity(11 + sps.len() + pps.len());
    v.push(1); // configurationVersion
    v.push(sps[1]); // AVCProfileIndication
    v.push(sps[2]); // profile_compatibility
    v.push(sps[3]); // AVCLevelIndication
    v.push(0xFF); // '111111' + lengthSizeMinusOne = 3 (4-byte lengths)
    v.push(0xE1); // '111' + numOfSequenceParameterSets = 1
    v.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    v.extend_from_slice(sps);
    v.push(1); // numOfPictureParameterSets
    v.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    v.extend_from_slice(pps);
    v
}

#[cfg(test)]
// Test vectors, not an element hot path.
#[allow(clippy::disallowed_methods)]
mod tests {
    use profluens_core::format::ValueDesc;
    use profluens_core::time::Timestamp;

    use super::*;
    use crate::h264parse;

    #[test]
    fn the_avc1_bytes_are_known_from_size_and_rate() {
        assert_eq!(profile_level(1920, 1038, (23_976, 1000)), [100, 0, 41]);
        assert_eq!(profile_level(1920, 1080, (60, 1)), [100, 0, 42]);
        assert_eq!(profile_level(320, 180, (25, 1)), [100, 0, 12]);
    }

    #[test]
    fn sps_round_trips_through_own_parser() {
        let fmt =
            InFormat { width: 1920, height: 1080, pixfmt: enc::RawPixFmt::Nv12, fps: (30, 1) };
        let sps_nal = {
            struct Dims {
                coded_w: u32,
                coded_h: u32,
                width: u32,
                height: u32,
            }
            let d = Dims { coded_w: 1920, coded_h: 1088, width: 1920, height: 1080 };
            let mbs_w = d.coded_w / 16;
            let mbs_h = d.coded_h / 16;
            let crop_r = (d.coded_w - d.width) / 2;
            let crop_b = (d.coded_h - d.height) / 2;
            let mut w = BitWriter::new();
            w.u(100, 8);
            w.u(0, 8);
            w.u(level::h264(mbs_w, mbs_h, fmt.fps) as u32, 8);
            w.ue(0);
            w.ue(1);
            w.ue(0);
            w.ue(0);
            w.flag(false);
            w.flag(false);
            w.ue(4);
            w.ue(2);
            w.ue(1);
            w.flag(false);
            w.ue(mbs_w - 1);
            w.ue(mbs_h - 1);
            w.flag(true);
            w.flag(true);
            let cropping = crop_r > 0 || crop_b > 0;
            w.flag(cropping);
            if cropping {
                w.ue(0);
                w.ue(crop_r);
                w.ue(0);
                w.ue(crop_b);
            }
            w.flag(false); // no VUI in this variant
            w.rbsp_trailing_bits();
            annexb_nal(&[0x67], &w.into_bytes())
        };
        let sps = h264parse::parse_sps(&sps_nal[4..]).expect("own SPS parses");
        assert_eq!(sps.width(), 1920, "cropped width");
        assert_eq!(sps.height(), 1080, "cropped height");
        assert_eq!(sps.width_in_mbs(), 120);
        assert_eq!(sps.height_in_mbs(), 68);
        assert_eq!(sps.max_num_ref_frames, 1);
    }

    #[test]
    fn the_parameter_sets_are_known_before_a_session() {
        let (sps, pps) =
            parameter_sets(1920, 1038, (23_976, 1000), DEFAULT_QP, &StreamColor::default());
        let p = h264parse::parse_sps(&sps[4..]).expect("own SPS parses");
        assert_eq!((p.width(), p.height()), (1920, 1038), "cropped to the picture");
        assert_eq!((p.profile_idc, p.level_idc), (100, 41));
        assert_eq!([sps[5], sps[6], sps[7]], profile_level(1920, 1038, (23_976, 1000)));
        assert_eq!(pps, write_pps(DEFAULT_QP));
    }

    /// The colour a session states in the VUI parses back, the reorder depth after it too, and
    /// an input that states none writes none.
    #[test]
    fn the_sps_states_the_colour_it_was_given() {
        use profluens_video::color::{Matrix, Primaries, Range, TransferFn};
        let sd = StreamColor {
            matrix: Matrix::from_h273(6),
            primaries: Primaries::from_h273(6),
            transfer: TransferFn::from_h273(6),
            range: Some(Range::Limited),
            ..StreamColor::default()
        };
        let (sps, _) = parameter_sets(720, 576, (25, 1), DEFAULT_QP, &sd);
        let p = h264parse::parse_sps(&sps[4..]).expect("own SPS parses");
        assert_eq!(
            (p.colour.matrix, p.colour.primaries, p.colour.transfer),
            (sd.matrix, sd.primaries, sd.transfer)
        );
        assert_eq!(p.colour.range, Some(Range::Limited));
        assert_eq!(p.max_num_reorder_frames, Some(0), "the restriction after the colour");
        let full = StreamColor { range: Some(Range::Full), ..sd };
        let (sps, _) = parameter_sets(720, 576, (25, 1), DEFAULT_QP, &full);
        assert_eq!(
            h264parse::parse_sps(&sps[4..]).map(|p| p.colour.range),
            Some(Some(Range::Full))
        );
        let (sps, _) = parameter_sets(720, 576, (25, 1), DEFAULT_QP, &StreamColor::default());
        let p = h264parse::parse_sps(&sps[4..]).expect("own SPS parses");
        assert_eq!((p.colour.matrix, p.colour.range), (None, None), "no colour stated");
        assert_eq!(p.max_num_reorder_frames, Some(0));
        // full range samples of no stated colour, the description left out
        let range = StreamColor { range: Some(Range::Full), ..StreamColor::default() };
        let (sps, _) = parameter_sets(720, 576, (25, 1), DEFAULT_QP, &range);
        let p = h264parse::parse_sps(&sps[4..]).expect("own SPS parses");
        assert_eq!((p.colour.range, p.colour.matrix), (Some(Range::Full), None), "the range alone");
        assert_eq!((p.colour.primaries, p.colour.transfer), (None, None));
        assert_eq!(p.max_num_reorder_frames, Some(0), "the restriction after the range");
    }

    #[test]
    fn the_sps_declares_the_references_the_level_holds() {
        let (sps, pps) = parameter_sets(1920, 1080, (30, 1), DEFAULT_QP, &StreamColor::default());
        let p = h264parse::parse_sps(&sps[4..]).expect("own SPS parses");
        assert_eq!((p.max_num_ref_frames, p.max_dec_frame_buffering), (REFS, Some(REFS)));
        assert_eq!(p.max_num_reorder_frames, Some(0), "no reordering");
        assert!(p.max_num_ref_frames <= p.max_dpb_frames(), "within level {}", p.level_idc);
        let pps = h264parse::parse_pps(&pps[4..]).expect("own PPS parses");
        assert_eq!(pps.num_ref_idx_l0_default_active_minus1, 0, "slices override past one");
        // 4.1 holds 4 of 1080p, 3.0 not one of it
        assert_eq!(sps_refs(120, 68, 41), REFS);
        assert_eq!(sps_refs(120, 68, 30), 1);
        assert_eq!(sps_refs(80, 45, 31), REFS);
    }

    #[test]
    fn p_slice_headers_state_their_references() {
        let (sps_nal, pps_nal) =
            parameter_sets(320, 240, (25, 1), DEFAULT_QP, &StreamColor::default());
        let sps = h264parse::parse_sps(&sps_nal[4..]).expect("SPS");
        let pps = h264parse::parse_pps(&pps_nal[4..]).expect("PPS");
        let mut w = BitWriter::new();
        for (frame_num, refs) in [(0u32, 0u32), (1, 1), (2, 2), (3, 3), (200, 3)] {
            let idr = frame_num == 0;
            w.clear();
            write_slice_header(&mut w, idr, frame_num, 5, refs);
            let nal = &w.as_bytes()[4..];
            let ty = if idr { 5 } else { 1 };
            let sh = h264parse::parse_slice_header(nal, ty, 1, &sps, &pps).expect("parses");
            assert_eq!(sh.frame_num, frame_num & 0xFF);
            assert_eq!(sh.pic_order_cnt_lsb, (frame_num * 2) & 0xFF);
            assert_eq!(sh.is_idr, idr);
            if !idr {
                assert_eq!(sh.slice_type, h264parse::SliceType::P);
                assert_eq!(sh.num_ref_idx_l0_active_minus1 + 1, refs, "frame {frame_num}");
                assert!(sh.ref_list_mods_l0.is_empty() && !sh.adaptive_ref_pic_marking_mode_flag);
            }
            // what the driver appends from comes right after the parsed header
            assert_eq!(sh.header_bits_in_rbsp as u32, w.bit_len() - 40, "frame {frame_num}");
        }
    }

    #[test]
    fn avcc_record_shape() {
        let sps = [0u8, 0, 0, 1, 0x67, 100, 0, 42, 0xAA, 0xBB];
        let pps = [0u8, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80];
        let rec = avcc_record(&sps, &pps);
        assert_eq!(rec[0], 1, "configurationVersion");
        assert_eq!(rec[1], 100, "profile from SPS[1]");
        assert_eq!(rec[3], 42, "level from SPS[3]");
        assert_eq!(rec[4], 0xFF, "4-byte lengths");
        assert_eq!(rec[5], 0xE1, "one SPS");
        let sps_len = u16::from_be_bytes([rec[6], rec[7]]) as usize;
        assert_eq!(sps_len, 6, "SPS NAL length (start code stripped)");
        assert_eq!(&rec[8..8 + sps_len], &sps[4..]);
    }

    /// Two IDR pictures in a row differ in idr_pic_id (7.4.3), also where a new size puts a
    /// session of its own between them.
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn idr_pictures_in_a_row_differ_in_their_id_across_sessions() {
        let test = "idr_pictures_in_a_row_differ_in_their_id_across_sessions";
        let Some(caps) = crate::probe() else {
            return eprintln!("skip {test}: no VA-API device");
        };
        if !caps.supports_encode("h264/annexb") {
            return eprintln!("skip {test}: no H.264 encode entrypoint");
        }
        let mut hx =
            profluens_core::harness::Harness::with_pool(VaapiH264Enc::new(), 256 * 1024, 16);
        let raw = |w: u32, h: u32| {
            [
                ("width", ValueDesc::Int(w.into())),
                ("height", ValueDesc::Int(h.into())),
                ("pixfmt", ValueDesc::Id("nv12")),
                ("fps", ValueDesc::Rat(25, 1)),
            ]
        };
        let sizes = [(384u32, 128u32), (416, 160), (384, 128), (384, 160)];
        for (at, (w, h)) in sizes.into_iter().enumerate() {
            match at {
                0 => hx.fix_sink_format(VaapiH264Enc::IN, "video/raw", &raw(w, h)),
                _ => hx
                    .change_sink_format(VaapiH264Enc::IN, "video/raw", &raw(w, h))
                    .expect("the new size"),
            }
            let mut picture = hx.alloc(&vec![128 + at as u8; (w * h * 3 / 2) as usize]);
            picture.pts = Timestamp::from_nanos(at as u64 * 40_000_000);
            hx.push(picture).expect("pushed");
        }
        let out = hx.eos().expect("the end");
        let ids: Vec<u32> = out
            .iter()
            .map(|unit| {
                let au = unit.memory.data();
                let nals = h264parse::split_nals(au);
                let raw =
                    |kind: u8| nals.iter().find(|nal| nal.unit_type == kind).map(|nal| nal.raw(au));
                let sps = h264parse::parse_sps(raw(h264parse::NAL_SPS).expect("SPS")).expect("SPS");
                let pps = raw(h264parse::NAL_PPS).expect("PPS");
                let pps = h264parse::parse_pps(pps).expect("PPS");
                let slice = raw(h264parse::NAL_SLICE_IDR).expect("an IDR slice");
                let header = h264parse::parse_slice_header(
                    slice,
                    slice[0] & 0x1F,
                    slice[0] >> 5 & 3,
                    &sps,
                    &pps,
                );
                header.expect("a slice header").idr_pic_id
            })
            .collect();
        assert_eq!(ids.len(), sizes.len(), "{test} every picture an IDR");
        assert!(ids.windows(2).all(|pair| pair[0] != pair[1]), "{test} ids {ids:?}");
    }
}
