//! `vaapih265enc`, VA-API H.265 encode. NV12/I420 in, Annex-B or HVCC out.
//! IDR + P only, up to [`REFS`] references a P picture, an SPS short-term RPS for each count of
//! them, headers authored here and sent packed.

use profluens_codec_parsers::config::NalCodec;
use profluens_codec_parsers::level;
use profluens_core::ctx::Ctx;
use profluens_core::element::{ElementDesc, PadDesc};
use profluens_core::format::OfferDesc;
use profluens_core::log;
use profluens_core::log::Level;
use profluens_video::color::StreamColor;
use profluens_video::rpu::Fit;

use crate::bitwriter::{BitWriter, annexb_nal};
use crate::colour;
use crate::enc::{self, EncEngine, InFormat, RawPixFmt};
use crate::encshell::{self, GPU_SINKS, OUT_FIELDS, RATE_PROPS, RAW_SINKS, Rate, SAME_SIZE};
use crate::encside::{self, Sides};
use crate::ffi;
use crate::h26xenc::{self, ALIGN, H26xEnc, Opened, Opening, Packed, Session, entrypoints};
use crate::probe::{self, EncRefs};

pub use crate::h26xenc::{DEFAULT_QP, REFS};

const FAM_ANNEXB: &str = "h265/annexb";
const FAM_HVCC: &str = "h265/hvcc";

// NAL unit types (H.265 Table 7-1).
const NAL_TRAIL_R: u8 = 1;
const NAL_IDR_W_RADL: u8 = 19;
const NAL_VPS: u8 = 32;
const NAL_SPS: u8 = 33;
const NAL_PREFIX_SEI: u8 = 39;
const NAL_PPS: u8 = 34;

static SRC_OFFERS: [OfferDesc; 3] = [
    OfferDesc { family: FAM_ANNEXB, fields: &OUT_FIELDS },
    OfferDesc { family: FAM_HVCC, fields: &OUT_FIELDS },
    OfferDesc::any("bytes"),
];

static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &SRC_OFFERS }];

// Cold, once per default build.
#[allow(clippy::disallowed_methods)]
pub(crate) static DESC: ElementDesc = ElementDesc {
    props: &RATE_PROPS,
    couplings: &SAME_SIZE,
    ..encshell::desc("vaapih265enc", &RAW_SINKS, &SRCS, Some(|| Box::new(VaapiH265Enc::new())))
};

static DESC_GPU: ElementDesc = ElementDesc { sinks: &GPU_SINKS, make_default: None, ..DESC };

fn ten_bit(fmt: InFormat) -> bool {
    fmt.pixfmt == RawPixFmt::P010
}

/// References a session keeps, [`REFS`] within the driver's L0, and its L1 too where inter
/// pictures are low delay B (both lists the previous pictures).
fn session_refs(r: EncRefs) -> u32 {
    REFS.min(r.l0).min(if r.gpb { r.l1 } else { r.l0 }).max(1)
}

/// The VPS, SPS and PPS (Annex B) a session for `width` x `height` pictures writes, known
/// before one opens, from the probe. `qp`, `brc`, `low_power` as the session has them, `color`
/// the one [`VaapiH265Enc::with_colour`] pins. A session the driver refuses on its first
/// entrypoint writes the next one's. None without a probe or an encoder of the profile.
/// radeonsi writes sets of its own over these, there only the ones in band describe the stream.
#[allow(clippy::too_many_arguments)]
pub fn parameter_sets(
    width: u32,
    height: u32,
    fps: (u32, u32),
    ten: bool,
    qp: u8,
    brc: bool,
    low_power: bool,
    color: &StreamColor,
) -> Option<Vec<u8>> {
    let name = if ten { "HEVCMain10" } else { "HEVCMain" };
    let row = probe::probe()?.profiles.iter().find(|p| p.name == name).copied()?;
    let entrypoint = entrypoints(row.enc, row.enc_lp, low_power).into_iter().flatten().next()?;
    let lp = entrypoint == ffi::VAEntrypointEncSliceLP;
    let refs = session_refs(row.enc_refs[usize::from(lp)]);
    let (width, height) = (width.max(2), height.max(2));
    let pixfmt = if ten { RawPixFmt::P010 } else { RawPixFmt::Nv12 };
    let fmt = InFormat { width, height, pixfmt, fps };
    Some(Sets::write(fmt, lp, refs, qp, brc, color).head())
}

/// The parameter sets of a session and what they were written from.
struct Sets {
    vps: Vec<u8>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    level_idc: u8,
    ctb_log2: u32,
}

impl Sets {
    /// CTBs are 32 on EncSlice and 64 on EncSliceLP, `low_power`.
    fn write(
        fmt: InFormat,
        low_power: bool,
        refs: u32,
        qp: u8,
        brc: bool,
        vui: &StreamColor,
    ) -> Sets {
        let coded = (enc::align_up(fmt.width, ALIGN), enc::align_up(fmt.height, ALIGN));
        let (ten, ctb_log2) = (ten_bit(fmt), if low_power { 6 } else { 5 });
        let level_idc = level::hevc(coded.0, coded.1, fmt.fps);
        let vui = colour::vui_colour(vui);
        Sets {
            vps: write_vps(level_idc, ten, refs),
            sps: write_sps(coded, fmt, level_idc, ctb_log2, refs, vui),
            pps: write_pps(qp, brc, ctb_log2, refs),
            level_idc,
            ctb_log2,
        }
    }

    // Cold, once per session.
    #[allow(clippy::disallowed_methods)]
    fn head(&self) -> Vec<u8> {
        [&self.vps[..], &self.sps, &self.pps].concat()
    }
}

/// VA-API H.265 encoder element.
pub type VaapiH265Enc = H26xEnc<H265>;

impl VaapiH265Enc {
    /// Writes each picture's Dolby Vision RPU behind its slices as a single layer's, profile 8,
    /// where the VUI states PQ or HLG. `from` is the source picture the RPUs were written for
    /// and `turns` its quarter turns clockwise to the output, what their active area is fitted
    /// by. The stream's configuration record is the caller's to state.
    pub fn with_dovi(mut self, from: (u32, u32), turns: u8) -> Self {
        self.codec.dovi = Some((from, turns));
        self
    }
}

#[derive(Default)]
pub struct H265 {
    /// The source picture's size and its quarter turns, see [`VaapiH265Enc::with_dovi`].
    dovi: Option<((u32, u32), u8)>,
    sides: Sides,
}

pub(crate) struct State {
    level_idc: u8,
    ctb_log2: u32,
    ten: bool,
    /// A bitrate was set, the PPS enables QP deltas.
    brc: bool,
    /// The HDR SEI NAL each IDR carries after its parameter sets.
    sei: Option<Vec<u8>>,
}

impl h26xenc::Codec for H265 {
    const DESC: &'static ElementDesc = &DESC;
    const DESC_GPU: &'static ElementDesc = &DESC_GPU;
    const NALS: NalCodec = NalCodec::H265;
    const ANNEXB: &'static str = FAM_ANNEXB;
    const PREFIXED: &'static str = FAM_HVCC;
    const TEN: bool = true;
    const LOW_POWER: bool = true;
    const HDR_SEI: bool = true;
    const SETS: u32 = ffi::VA_ENC_PACKED_HEADER_SEQUENCE;

    type State = State;
    type Sequence = ffi::VAEncSequenceParameterBufferHEVC;
    type Picture = ffi::VAEncPictureParameterBufferHEVC;
    type Slice = ffi::VAEncSliceParameterBufferHEVC;

    fn profile(ten: bool) -> (ffi::VAProfile, &'static str) {
        match ten {
            true => (ffi::VAProfileHEVCMain10, "HEVCMain10"),
            false => (ffi::VAProfileHEVCMain, "HEVCMain"),
        }
    }

    fn refs(_fmt: InFormat, driver: EncRefs) -> u32 {
        session_refs(driver)
    }

    fn open(&mut self, opening: &Opening<'_>) -> Opened<State> {
        let Opening { fmt, ten, low_power, qp, brc, vui, hdr, .. } = *opening;
        let to = (fmt.width, fmt.height);
        self.sides.rule =
            encside::keeps(vui, self.dovi.map(|(from, turns)| Fit { from, turns, to }));
        let sets = Sets::write(fmt, low_power, opening.engine.refs() as u32, qp, brc, vui);
        let sei = colour::static_sei_rbsp(vui, hdr)
            .map(|rbsp| annexb_nal(&nal_header(NAL_PREFIX_SEI), &rbsp));
        let (level_idc, ctb_log2) = (sets.level_idc, sets.ctb_log2);
        Opened {
            state: State { level_idc, ctb_log2, ten, brc, sei },
            level: level_idc,
            head: sets.head(),
            record: hvcc_record(&sets.vps, &sets.sps, &sets.pps, level_idc, ten),
        }
    }

    /// VPS, SPS and PPS as one packed sequence header, the ffmpeg and gst layout.
    fn sets(session: &Session<Self>) -> impl Iterator<Item = Packed<'_>> {
        let kind = ffi::VAEncPackedHeaderSequence;
        std::iter::once((ffi::VA_ENC_PACKED_HEADER_SEQUENCE, kind, &session.head[..]))
    }

    fn sequence(session: &Session<Self>, fmt: InFormat, rate: &Rate) -> Self::Sequence {
        seq_param(&session.engine, fmt, rate, &session.state)
    }

    fn picture(session: &Session<Self>, rate: &Rate, coded: ffi::VABufferID) -> Self::Picture {
        pic_param(session, rate.qp, coded)
    }

    fn slice(&self, session: &Session<Self>) -> Self::Slice {
        slice_param(session)
    }

    fn slice_header(&self, session: &Session<Self>, writer: &mut BitWriter) {
        let (now, kept) = (session.refs_now(), session.engine.refs() as u32);
        write_slice_header(writer, session.key(), session.pos as i32, session.gpb, now, kept);
    }

    fn queued(&mut self, seq: u64, side: &[u8]) {
        self.sides.keep(seq, side);
    }

    fn dresses(&self, state: &State, seq: u64, key: bool) -> bool {
        key && state.sei.is_some() || self.sides.has(seq)
    }

    fn dress(&mut self, ctx: &Ctx, state: &State, seq: u64, key: bool, au: &mut Vec<u8>) {
        let before = self.sides.dropped;
        self.sides.dress(seq, state.sei.as_deref().filter(|_| key), au);
        // the first drop alone, the counts go out again at the end of stream
        if before == Default::default() {
            self.log_dropped(ctx);
        }
    }

    fn ended(&self, ctx: &Ctx) {
        self.log_dropped(ctx);
    }
}

impl H265 {
    /// The side records no picture could carry, nothing while there are none.
    fn log_dropped(&self, ctx: &Ctx) {
        let dropped = self.sides.dropped;
        if dropped == Default::default() {
            return;
        }
        log!(
            ctx,
            Level::Info,
            "side_dropped",
            windows = dropped.windows,
            malformed = dropped.malformed,
            room = dropped.room,
            rpu = dropped.rpu
        );
    }
}

fn seq_param(
    engine: &EncEngine,
    fmt: InFormat,
    rate: &Rate,
    state: &State,
) -> ffi::VAEncSequenceParameterBufferHEVC {
    let depth_minus8 = if state.ten { 2 } else { 0 };
    let seq_fields: u32 = 1 // chroma_format_idc = 1 (4:2:0)
        | depth_minus8 << 3 // bit_depth_luma_minus8
        | depth_minus8 << 6 // bit_depth_chroma_minus8
        | 1 << 11 // amp_enabled_flag, VDEnc codes asymmetric partitions whatever it is told
        | 1 << 16; // low_delay_seq (decode order == display order)
    ffi::VAEncSequenceParameterBufferHEVC {
        general_profile_idc: if state.ten { 2 } else { 1 }, // Main 10 or Main
        general_level_idc: state.level_idc,
        general_tier_flag: 0,
        intra_period: rate.gop,
        intra_idr_period: rate.gop,
        ip_period: 1,
        bits_per_second: rate.bits_per_second(),
        pic_width_in_luma_samples: engine.coded_w as u16,
        pic_height_in_luma_samples: engine.coded_h as u16,
        seq_fields,
        log2_min_luma_coding_block_size_minus3: 0, // MinCb 8
        log2_diff_max_min_luma_coding_block_size: (state.ctb_log2 - 3) as u8,
        log2_min_transform_block_size_minus2: 0,   // min TB 4
        log2_diff_max_min_transform_block_size: 3, // max TB 32
        max_transform_hierarchy_depth_inter: 2,
        max_transform_hierarchy_depth_intra: 2,
        pcm_sample_bit_depth_luma_minus1: 0,
        pcm_sample_bit_depth_chroma_minus1: 0,
        log2_min_pcm_luma_coding_block_size_minus3: 0,
        log2_max_pcm_luma_coding_block_size_minus3: 0,
        vui_parameters_present_flag: 0,
        vui_fields: 0,
        aspect_ratio_idc: 0,
        sar_width: 0,
        sar_height: 0,
        vui_num_units_in_tick: if fmt.fps.0 > 0 { fmt.fps.1 } else { 1 },
        vui_time_scale: if fmt.fps.0 > 0 { fmt.fps.0 } else { 30 },
        min_spatial_segmentation_idc: 0,
        max_bytes_per_pic_denom: 0,
        max_bits_per_min_cu_denom: 0,
        scc_fields: 0,
        va_reserved: [0; ffi::VA_PADDING_MEDIUM - 1],
    }
}

fn hevc_pic(surface: ffi::VASurfaceID, poc: i32, flags: u32) -> ffi::VAPictureHEVC {
    ffi::VAPictureHEVC {
        picture_id: surface,
        pic_order_cnt: poc,
        flags,
        va_reserved: [0; ffi::VA_PADDING_LOW],
    }
}

/// diff_cu_qp_delta_depth of 8x8 quantization groups, where the rate control's QP deltas fall.
/// VDEnc's HuC codes them per 8x8 whatever the CTB, a coarser group in the PPS dequantizes its
/// pictures with the wrong QP, worse the more bits (iHD 26.1, VPL writes the same).
fn qg_depth(ctb_log2: u32) -> u8 {
    ctb_log2.saturating_sub(3) as u8
}

/// The references of the session's next picture as the driver takes them.
fn ref_list(session: &Session<H265>) -> [ffi::VAPictureHEVC; 15] {
    let mut list = [ffi::VAPictureHEVC::invalid(); 15];
    let flags = ffi::VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE;
    for (entry, (surface, poc)) in list.iter_mut().zip(session.ref_list()) {
        *entry = hevc_pic(surface, poc as i32, flags);
    }
    list
}

fn pic_param(
    session: &Session<H265>,
    qp: u8,
    coded_buf: ffi::VABufferID,
) -> ffi::VAEncPictureParameterBufferHEVC {
    let (key, brc) = (session.key(), session.state.brc);
    let default_minus1 = session.engine.refs().saturating_sub(1) as u8;
    let coding_type: u32 = if key { 1 } else { 2 }; // 1 = I, 2 = P
    let pic_fields: u32 = (key as u32)
        | coding_type << 1
        | 1 << 4 // reference_pic_flag
        | (brc as u32) << 9; // cu_qp_delta_enabled (iHD BRC requirement)
    ffi::VAEncPictureParameterBufferHEVC {
        decoded_curr_pic: hevc_pic(session.engine.recon_cur(), session.pos as i32, 0),
        reference_frames: ref_list(session),
        coded_buf,
        collocated_ref_pic_index: 0xFF, // no TMVP
        last_picture: 0,
        pic_init_qp: qp,
        diff_cu_qp_delta_depth: if brc { qg_depth(session.state.ctb_log2) } else { 0 },
        pps_cb_qp_offset: 0,
        pps_cr_qp_offset: 0,
        num_tile_columns_minus1: 0,
        num_tile_rows_minus1: 0,
        column_width_minus1: [0; 19],
        row_height_minus1: [0; 21],
        log2_parallel_merge_level_minus2: 0,
        ctu_max_bitsize_allowed: 0,
        num_ref_idx_l0_default_active_minus1: default_minus1,
        num_ref_idx_l1_default_active_minus1: default_minus1,
        slice_pic_parameter_set_id: 0,
        nal_unit_type: if key { NAL_IDR_W_RADL } else { NAL_TRAIL_R },
        pic_fields,
        hierarchical_level_plus1: 0,
        va_byte_reserved: 0,
        scc_fields: 0,
        va_reserved: [0; ffi::VA_PADDING_HIGH - 1],
    }
}

fn slice_param(session: &Session<H265>) -> ffi::VAEncSliceParameterBufferHEVC {
    let gpb = session.gpb;
    let l0 = ref_list(session);
    let l1 = if gpb { l0 } else { [ffi::VAPictureHEVC::invalid(); 15] };
    let minus1 = session.refs_now().saturating_sub(1) as u8;
    let (coded_w, coded_h) = session.engine.coded();
    let ctb = 1 << session.state.ctb_log2;
    let slice_fields: u32 = 1; // last_slice_of_pic (single slice per picture)
    ffi::VAEncSliceParameterBufferHEVC {
        slice_segment_address: 0,
        num_ctu_in_slice: coded_w.div_ceil(ctb) * coded_h.div_ceil(ctb),
        slice_type: slice_type(session.key(), gpb),
        slice_pic_parameter_set_id: 0,
        num_ref_idx_l0_active_minus1: minus1,
        num_ref_idx_l1_active_minus1: if gpb { minus1 } else { 0 },
        ref_pic_list0: l0,
        ref_pic_list1: l1,
        luma_log2_weight_denom: 0,
        delta_chroma_log2_weight_denom: 0,
        delta_luma_weight_l0: [0; 15],
        luma_offset_l0: [0; 15],
        delta_chroma_weight_l0: [[0; 2]; 15],
        chroma_offset_l0: [[0; 2]; 15],
        delta_luma_weight_l1: [0; 15],
        luma_offset_l1: [0; 15],
        delta_chroma_weight_l1: [[0; 2]; 15],
        chroma_offset_l1: [[0; 2]; 15],
        max_num_merge_cand: 5,
        slice_qp_delta: 0,
        slice_cb_qp_offset: 0,
        slice_cr_qp_offset: 0,
        slice_beta_offset_div2: 0,
        slice_tc_offset_div2: 0,
        slice_fields,
        pred_weight_table_bit_offset: 0,
        pred_weight_table_bit_length: 0,
        va_reserved: [0; ffi::VA_PADDING_MEDIUM - 2],
    }
}

fn nal_header(nal_type: u8) -> [u8; 2] {
    [nal_type << 1, 1]
}

fn write_ptl(w: &mut BitWriter, level_idc: u8, ten: bool) {
    w.u(0, 2); // general_profile_space
    w.flag(false); // general_tier_flag
    w.u(if ten { 2 } else { 1 }, 5); // general_profile_idc = Main 10 or Main
    // Main 10 decoders decode Main (A.3.2), so a Main stream flags both.
    w.u(if ten { 0x2000_0000 } else { 0x6000_0000 }, 32);
    w.flag(true); // general_progressive_source_flag
    w.flag(false); // general_interlaced_source_flag
    w.flag(false); // general_non_packed_constraint_flag
    w.flag(true); // general_frame_only_constraint_flag
    w.u(0, 22); // general_reserved_zero_43bits (22 + 21)
    w.u(0, 21);
    w.flag(false); // general_inbld_flag (reserved)
    w.u(level_idc as u32, 8); // general_level_idc
}

fn write_vps(level_idc: u8, ten: bool, refs: u32) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.u(0, 4); // vps_video_parameter_set_id
    w.flag(true); // vps_base_layer_internal_flag
    w.flag(true); // vps_base_layer_available_flag
    w.u(0, 6); // vps_max_layers_minus1
    w.u(0, 3); // vps_max_sub_layers_minus1
    w.flag(true); // vps_temporal_id_nesting_flag
    w.u(0xFFFF, 16); // vps_reserved_0xffff_16bits
    write_ptl(&mut w, level_idc, ten);
    w.flag(false); // vps_sub_layer_ordering_info_present_flag
    w.ue(refs); // vps_max_dec_pic_buffering_minus1[0], the references and the current picture
    w.ue(0); // vps_max_num_reorder_pics[0]
    w.ue(0); // vps_max_latency_increase_plus1[0]
    w.u(0, 6); // vps_max_layer_id
    w.ue(0); // vps_num_layer_sets_minus1
    w.flag(false); // vps_timing_info_present_flag
    w.flag(false); // vps_extension_flag
    w.rbsp_trailing_bits();
    annexb_nal(&nal_header(NAL_VPS), &w.into_bytes())
}

/// `colour` is the VUI's full range flag, primaries, transfer and matrix, see
/// [`colour::vui_colour`].
/// `coded` is the coded width and height, `fmt` the picture's.
fn write_sps(
    coded: (u32, u32),
    fmt: InFormat,
    level_idc: u8,
    ctb_log2: u32,
    refs: u32,
    colour: Option<(bool, u8, u8, u8)>,
) -> Vec<u8> {
    let crop_r = (coded.0 - fmt.width) / 2;
    let crop_b = (coded.1 - fmt.height) / 2;
    let mut w = BitWriter::new();
    w.u(0, 4); // sps_video_parameter_set_id
    w.u(0, 3); // sps_max_sub_layers_minus1
    w.flag(true); // sps_temporal_id_nesting_flag
    write_ptl(&mut w, level_idc, ten_bit(fmt));
    w.ue(0); // sps_seq_parameter_set_id
    w.ue(1); // chroma_format_idc (4:2:0)
    w.ue(coded.0); // pic_width_in_luma_samples
    w.ue(coded.1); // pic_height_in_luma_samples
    let cropping = crop_r > 0 || crop_b > 0;
    w.flag(cropping); // conformance_window_flag
    if cropping {
        w.ue(0); // conf_win_left_offset
        w.ue(crop_r); // conf_win_right_offset (already in SubWidthC units)
        w.ue(0); // conf_win_top_offset
        w.ue(crop_b); // conf_win_bottom_offset (already in SubHeightC units)
    }
    let depth_minus8 = if ten_bit(fmt) { 2 } else { 0 };
    w.ue(depth_minus8); // bit_depth_luma_minus8
    w.ue(depth_minus8); // bit_depth_chroma_minus8
    w.ue(4); // log2_max_pic_order_cnt_lsb_minus4 -> MaxPicOrderCntLsb 256
    w.flag(false); // sps_sub_layer_ordering_info_present_flag
    // the references and the current picture, at most 5 of level 4's MaxDpbSize 6 at 1080p (A.4.2)
    w.ue(refs); // sps_max_dec_pic_buffering_minus1
    w.ue(0); // sps_max_num_reorder_pics
    w.ue(0); // sps_max_latency_increase_plus1
    w.ue(0); // log2_min_luma_coding_block_size_minus3 (MinCb 8)
    w.ue(ctb_log2 - 3); // log2_diff_max_min_luma_coding_block_size
    w.ue(0); // log2_min_luma_transform_block_size_minus2 (min TB 4)
    w.ue(3); // log2_diff_max_min_luma_transform_block_size (max TB 32)
    w.ue(2); // max_transform_hierarchy_depth_inter
    w.ue(2); // max_transform_hierarchy_depth_intra
    w.flag(false); // scaling_list_enabled_flag
    w.flag(true); // amp_enabled_flag, as the sequence parameters say
    w.flag(false); // sample_adaptive_offset_enabled_flag
    w.flag(false); // pcm_enabled_flag
    // set i holds the i + 1 pictures before, what a P picture i + 1 or more after its IDR takes
    w.ue(refs); // num_short_term_ref_pic_sets
    for i in 0..refs {
        if i != 0 {
            w.flag(false); // inter_ref_pic_set_prediction_flag
        }
        w.ue(i + 1); // num_negative_pics
        w.ue(0); // num_positive_pics
        for _ in 0..=i {
            w.ue(0); // delta_poc_s0_minus1, each one before the last
            w.flag(true); // used_by_curr_pic_s0_flag
        }
    }
    w.flag(false); // long_term_ref_pics_present_flag
    w.flag(false); // sps_temporal_mvp_enabled_flag
    w.flag(false); // strong_intra_smoothing_enabled_flag
    let have_fps = fmt.fps.0 > 0;
    w.flag(have_fps || colour.is_some()); // vui_parameters_present_flag
    if have_fps || colour.is_some() {
        w.flag(false); // aspect_ratio_info_present_flag
        w.flag(false); // overscan_info_present_flag
        w.flag(colour.is_some()); // video_signal_type_present_flag
        if let Some((full, primaries, transfer, matrix)) = colour {
            w.u(5, 3); // video_format, unspecified
            w.flag(full); // video_full_range_flag
            // an absent description reads as 2, unspecified (E.3.1)
            let described = (primaries, transfer, matrix) != (2, 2, 2);
            w.flag(described); // colour_description_present_flag
            if described {
                w.u(u32::from(primaries), 8); // colour_primaries
                w.u(u32::from(transfer), 8); // transfer_characteristics
                w.u(u32::from(matrix), 8); // matrix_coeffs
            }
        }
        w.flag(false); // chroma_loc_info_present_flag
        w.flag(false); // neutral_chroma_indication_flag
        w.flag(false); // field_seq_flag
        w.flag(false); // frame_field_info_present_flag
        w.flag(false); // default_display_window_flag
        w.flag(have_fps); // vui_timing_info_present_flag
        if have_fps {
            w.u(fmt.fps.1, 32); // vui_num_units_in_tick
            w.u(fmt.fps.0, 32); // vui_time_scale
            w.flag(false); // vui_poc_proportional_to_timing_flag
            w.flag(false); // vui_hrd_parameters_present_flag
        }
        w.flag(false); // bitstream_restriction_flag
    }
    w.flag(false); // sps_extension_present_flag
    w.rbsp_trailing_bits();
    annexb_nal(&nal_header(NAL_SPS), &w.into_bytes())
}

fn write_pps(qp: u8, brc: bool, ctb_log2: u32, refs: u32) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.ue(0); // pps_pic_parameter_set_id
    w.ue(0); // pps_seq_parameter_set_id
    w.flag(false); // dependent_slice_segments_enabled_flag
    w.flag(false); // output_flag_present_flag
    w.u(0, 3); // num_extra_slice_header_bits
    w.flag(false); // sign_data_hiding_enabled_flag
    w.flag(false); // cabac_init_present_flag
    w.ue(refs - 1); // num_ref_idx_l0_default_active_minus1
    w.ue(refs - 1); // num_ref_idx_l1_default_active_minus1
    w.se(qp as i32 - 26); // init_qp_minus26
    w.flag(false); // constrained_intra_pred_flag
    w.flag(false); // transform_skip_enabled_flag
    w.flag(brc); // cu_qp_delta_enabled_flag (driver BRC patches CU QPs)
    if brc {
        w.ue(u32::from(qg_depth(ctb_log2))); // diff_cu_qp_delta_depth
    }
    w.se(0); // pps_cb_qp_offset
    w.se(0); // pps_cr_qp_offset
    w.flag(false); // pps_slice_chroma_qp_offsets_present_flag
    w.flag(false); // weighted_pred_flag
    w.flag(false); // weighted_bipred_flag
    w.flag(false); // transquant_bypass_enabled_flag
    w.flag(false); // tiles_enabled_flag
    w.flag(false); // entropy_coding_sync_enabled_flag
    w.flag(false); // pps_loop_filter_across_slices_enabled_flag
    w.flag(false); // deblocking_filter_control_present_flag
    w.flag(false); // pps_scaling_list_data_present_flag
    w.flag(false); // lists_modification_present_flag
    w.ue(0); // log2_parallel_merge_level_minus2
    w.flag(false); // slice_segment_header_extension_present_flag
    w.flag(false); // pps_extension_present_flag
    w.rbsp_trailing_bits();
    annexb_nal(&nal_header(NAL_PPS), &w.into_bytes())
}

/// 7.4.7.1, 2 I, 1 P, 0 B for a low delay B picture.
fn slice_type(is_idr: bool, gpb: bool) -> u8 {
    match (is_idr, gpb) {
        (true, _) => 2,
        (false, false) => 1,
        (false, true) => 0,
    }
}

/// Slice segment header (7.3.6.1). It ends with byte_alignment(), so bit_length is byte-aligned.
/// A P slice takes `n` references of the `refs` the SPS has an RPS for and the PPS defaults to.
fn write_slice_header(w: &mut BitWriter, is_idr: bool, poc: i32, gpb: bool, n: u32, refs: u32) {
    let nal_type = if is_idr { NAL_IDR_W_RADL } else { NAL_TRAIL_R };
    for b in [0u8, 0, 0, 1, nal_type << 1, 1] {
        w.u(b as u32, 8);
    }
    w.flag(true); // first_slice_segment_in_pic_flag
    if is_idr {
        w.flag(false); // no_output_of_prior_pics_flag (IRAP NAL types 16..23)
    }
    w.ue(0); // slice_pic_parameter_set_id
    w.ue(u32::from(slice_type(is_idr, gpb))); // slice_type
    if !is_idr {
        w.u((poc & 0xFF) as u32, 8); // slice_pic_order_cnt_lsb (log2 max = 8)
        w.flag(true); // short_term_ref_pic_set_sps_flag
        if refs > 1 {
            // u(v) of Ceil(Log2(num_short_term_ref_pic_sets)) bits (7.4.7.1)
            w.u(n - 1, u32::BITS - (refs - 1).leading_zeros()); // short_term_ref_pic_set_idx
        }
        w.flag(n != refs); // num_ref_idx_active_override_flag
        if n != refs {
            w.ue(n - 1); // num_ref_idx_l0_active_minus1
            if gpb {
                w.ue(n - 1); // num_ref_idx_l1_active_minus1
            }
        }
        if gpb {
            // list 1 is RefPicSetStCurrBefore too (8.3.4), the previous pictures
            w.flag(false); // mvd_l1_zero_flag
        }
        w.ue(0); // five_minus_max_num_merge_cand (MaxNumMergeCand = 5)
    }
    w.se(0); // slice_qp_delta
    w.rbsp_trailing_bits(); // identical bit pattern to byte_alignment()
}

// Cold, once at announce.
#[allow(clippy::disallowed_methods)]
fn hvcc_record(
    vps_nal: &[u8],
    sps_nal: &[u8],
    pps_nal: &[u8],
    level_idc: u8,
    ten: bool,
) -> Vec<u8> {
    let vps = &vps_nal[4..];
    let sps = &sps_nal[4..];
    let pps = &pps_nal[4..];
    let mut v = Vec::with_capacity(23 + 15 + vps.len() + sps.len() + pps.len());
    v.push(1); // configurationVersion
    v.push(if ten { 2 } else { 1 }); // profile_space(2)=0 | tier(1)=0 | profile_idc(5), Main 10 or Main
    let compat: u32 = if ten { 0x2000_0000 } else { 0x6000_0000 };
    v.extend_from_slice(&compat.to_be_bytes()); // compatibility flags
    v.extend_from_slice(&[0x90, 0, 0, 0, 0, 0]);
    v.push(level_idc); // general_level_idc
    v.extend_from_slice(&[0xF0, 0x00]); // reserved(4)=1111 + min_spatial_segmentation_idc
    v.push(0xFC); // reserved(6) + parallelismType = 0
    v.push(0xFD); // reserved(6) + chromaFormat = 1 (4:2:0)
    let depth_minus8: u8 = if ten { 2 } else { 0 };
    v.push(0xF8 | depth_minus8); // reserved(5) + bitDepthLumaMinus8
    v.push(0xF8 | depth_minus8); // reserved(5) + bitDepthChromaMinus8
    v.extend_from_slice(&[0, 0]); // avgFrameRate = unspecified
    // constantFrameRate=0, numTemporalLayers=1, temporalIdNested=1, lengthSizeMinusOne=3.
    v.push(0x0F);
    v.push(3); // numOfArrays: VPS, SPS, PPS
    for (nal_type, nal) in [(NAL_VPS, vps), (NAL_SPS, sps), (NAL_PPS, pps)] {
        v.push(0x80 | nal_type); // array_completeness=1 + NAL_unit_type
        v.extend_from_slice(&1u16.to_be_bytes()); // numNalus
        v.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        v.extend_from_slice(nal);
    }
    v
}

#[cfg(test)]
// Test vectors, not an element hot path.
#[allow(clippy::disallowed_methods)]
mod tests {
    use profluens_core::format::ValueDesc;
    use profluens_core::time::Timestamp;

    use super::*;
    use crate::h265parse;

    fn parsed_sets(refs: u32) -> (h265parse::Sps, h265parse::Pps) {
        let fmt = InFormat { width: 1920, height: 1080, pixfmt: RawPixFmt::Nv12, fps: (25, 1) };
        let sps = write_sps((1920, 1088), fmt, 120, 6, refs, None);
        let pps = write_pps(26, true, 6, refs);
        let sps = h265parse::parse_sps(&sps[4..]).expect("own SPS parses");
        let pps = h265parse::parse_pps(&pps[4..]).expect("own PPS parses");
        (sps, pps)
    }

    /// A full range source of no stated colour keeps its range in the VUI, the description left
    /// out, and a described one writes all three code points.
    #[test]
    fn the_sps_states_full_range_alone_and_the_described_colour() {
        use profluens_video::color::{Primaries, Range, TransferFn};
        let fmt = InFormat { width: 1920, height: 1080, pixfmt: RawPixFmt::Nv12, fps: (25, 1) };
        let parse = |c: &StreamColor| {
            let sps = write_sps((1920, 1088), fmt, 120, 6, 2, colour::vui_colour(c));
            h265parse::parse_sps(&sps[4..]).expect("own SPS parses")
        };
        let full = StreamColor { range: Some(Range::Full), ..StreamColor::default() };
        let p = parse(&full);
        assert_eq!(p.colour, full, "the range alone");
        assert!(!p.has_extension, "the VUI ends where it should");
        let pq = StreamColor {
            transfer: Some(TransferFn::Pq),
            primaries: Some(Primaries::Bt2020),
            range: Some(Range::Limited),
            ..StreamColor::default()
        };
        let p = parse(&pq);
        assert_eq!(p.colour, pq);
        assert!(!p.has_extension);
        assert_eq!(parse(&StreamColor::default()).colour, StreamColor::default());
    }

    #[test]
    fn the_sps_has_a_reference_set_for_each_count() {
        for refs in 1..=REFS {
            let (sps, pps) = parsed_sets(refs);
            let dpb = sps.sps_max_dec_pic_buffering_minus1;
            assert_eq!(dpb, refs, "the references and the picture");
            assert_eq!(sps.sps_max_num_reorder_pics, 0);
            assert_eq!(sps.num_short_term_ref_pic_sets, refs);
            for (i, rps) in sps.st_rps.iter().enumerate() {
                let want: Vec<i32> = (1..=i as i32 + 1).map(|d| -d).collect();
                assert_eq!(&rps.delta_poc_s0[..], &want[..], "set {i} of {refs}");
                assert!(rps.used_s0.iter().all(|u| *u) && rps.delta_poc_s1.is_empty());
            }
            assert_eq!(pps.num_ref_idx_l0_default_active_minus1, refs - 1);
            assert_eq!(pps.num_ref_idx_l1_default_active_minus1, refs - 1);
            let vps = write_vps(120, false, refs);
            // the VPS's dec_pic_buffering ue sits after the 12 byte PTL, read it back
            let mut rbsp = Vec::new();
            for &b in &vps[6..] {
                if !(b == 3 && rbsp.ends_with(&[0, 0])) {
                    rbsp.push(b);
                }
            }
            let mut r = crate::h264parse::BitReader::new(&rbsp);
            r.u(32);
            for _ in 0..12 {
                r.u(8);
            }
            r.flag(); // vps_sub_layer_ordering_info_present_flag
            assert_eq!(r.ue(), refs, "vps_max_dec_pic_buffering_minus1");
        }
    }

    #[test]
    fn slice_headers_take_the_set_of_the_pictures_since_the_idr() {
        let mut w = BitWriter::new();
        for refs in 1..=REFS {
            let (sps, pps) = parsed_sets(refs);
            for gpb in [false, true] {
                for poc in 0..6i32 {
                    let idr = poc == 0;
                    let n = (poc as u32).min(refs);
                    w.clear();
                    write_slice_header(&mut w, idr, poc, gpb, n, refs);
                    let ty = if idr { NAL_IDR_W_RADL } else { NAL_TRAIL_R };
                    let nal = &w.as_bytes()[4..];
                    let sh = h265parse::parse_slice_header(nal, ty, &sps, &pps).expect("parses");
                    let at = format!("refs {refs} gpb {gpb} poc {poc}");
                    assert_eq!(sh.slice_data_byte_offset, w.bit_len() / 8 - 4, "{at}");
                    if idr {
                        continue;
                    }
                    let want = if gpb { h265parse::SliceType::B } else { h265parse::SliceType::P };
                    assert!(sh.slice_type == want, "{at}");
                    assert_eq!(sh.pic_order_cnt_lsb, poc as u32, "{at}");
                    let want: Vec<i32> = (1..=n as i32).map(|d| -d).collect();
                    assert_eq!(&sh.st_rps.delta_poc_s0[..], &want[..], "{at}");
                    assert_eq!(sh.num_ref_idx_l0_active_minus1 + 1, n, "{at}");
                    if gpb {
                        assert_eq!(sh.num_ref_idx_l1_active_minus1 + 1, n, "{at}");
                    }
                }
            }
        }
    }

    #[test]
    fn hvcc_record_shape() {
        let vps = [0u8, 0, 0, 1, 0x40, 0x01, 0xAA];
        let sps = [0u8, 0, 0, 1, 0x42, 0x01, 0xBB, 0xCC];
        let pps = [0u8, 0, 0, 1, 0x44, 0x01, 0xDD];
        let rec = hvcc_record(&vps, &sps, &pps, 120, false);
        assert_eq!(rec[0], 1, "configurationVersion");
        assert_eq!(rec[1], 1, "Main profile");
        assert_eq!(rec[12], 120, "level (after 1+1+4+6 header bytes)");
        assert_eq!(rec[22], 3, "three arrays");
        assert_eq!(rec[23], 0x80 | 32, "VPS array header");
        let vps_len = u16::from_be_bytes([rec[26], rec[27]]) as usize;
        assert_eq!(vps_len, 3, "VPS NAL length");
        assert_eq!(&rec[28..28 + vps_len], &vps[4..]);
    }

    struct Coded {
        kinds: Vec<u8>,
        maxscl: Option<u32>,
        rpu: Option<Vec<u8>>,
        /// A mastering display or light level SEI.
        static_sei: bool,
    }

    /// Each picture of colour `input` coded under `vui` with an HDR10+ record and a two layer
    /// RPU on every input, the source twice the picture's size where `dovi` asks for the RPUs.
    fn coded_with_side(
        test: &str,
        vui: StreamColor,
        input: StreamColor,
        dovi: bool,
    ) -> Option<Vec<Coded>> {
        use profluens_video::rpu::{Sample, nal_form, sample};
        use profluens_video::side::{FrameMeta, Kind, Writer};
        let Some(caps) = crate::probe() else {
            eprintln!("skip {test}: no VA-API device");
            return None;
        };
        if !caps.supports_encode("h265/annexb") {
            eprintln!("skip {test}: no HEVC encode entrypoint");
            return None;
        }
        let (w, h) = (384u32, 128u32);
        let enc = VaapiH265Enc::new().with_gop(2).with_colour(vui);
        let enc = if dovi { enc.with_dovi((2 * w, 2 * h), 0) } else { enc };
        let mut hx = profluens_core::harness::Harness::with_pool(enc, 256 * 1024, 16);
        let mut fields = [("width", ValueDesc::Int(w.into())); 16];
        fields[1] = ("height", ValueDesc::Int(h.into()));
        fields[2] = ("pixfmt", ValueDesc::Id("nv12"));
        fields[3] = ("fps", ValueDesc::Rat(25, 1));
        let n = 4 + input.write_fields(&mut fields[4..]);
        hx.fix_sink_format(VaapiH265Enc::IN, "video/raw", &fields[..n]);
        for i in 0..3u64 {
            let frame: Vec<u8> = (0..(w * h * 3 / 2) as usize)
                .map(|p| ((p as u64 + i * 7) % 220 + 16) as u8)
                .collect();
            let mut b = hx.alloc(&frame);
            b.pts = Timestamp::from_nanos(i * 40_000_000);
            let mut t35 = vec![0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04];
            t35.extend(profluens_video::hdr10plus::sample_payload(
                [1000 * (i as u32 + 1), 1, 1],
                1000,
            ));
            let area = Some([0, 0, 20 + 2 * i as u32, 40]);
            let rpu = sample(Sample { nlq: Some(false), area, ..Sample::P8 });
            let mut side = [0u8; 1024];
            let mut rec = Writer::new(&mut side);
            assert!(rec.push(Kind::T35, &t35));
            assert!(rec.push(Kind::DoviRpu, &nal_form(&rpu)));
            assert!(rec.push(Kind::DoviEl, &[]));
            let n = rec.len();
            b.memory.set_side(&side[..n]).expect("a fresh slot's side area");
            hx.push(b).expect("pushed");
        }
        let out = hx.eos().expect("the end");
        assert_eq!(out.len(), 3, "{test} every picture coded");
        let read = |au: &[u8]| {
            let kinds = profluens_video::h26x::annexb_nals(au).map(|n| n[0] >> 1 & 0x3F).collect();
            let (mut side, mut scratch) = ([0u8; 2048], [0u8; 2048]);
            let mut scan = profluens_video::h26x::Scan::new(Writer::new(&mut side));
            profluens_video::h26x::scan_annexb(
                profluens_video::h26x::Codec::H265,
                au,
                &mut scratch,
                &mut scan,
            );
            let (n, static_sei) =
                (scan.side.len(), scan.mastering.is_some() || scan.light.is_some());
            let m = FrameMeta::read(&side[..n]).expect("records");
            assert!(!m.dovi_el(), "{test} no enhancement layer");
            Coded {
                kinds,
                maxscl: m.hdr10plus().and_then(|h| Some(h.ok()?.windows[0].maxscl[0])),
                rpu: m.dovi_rpu().map(|(_, b)| b.to_vec()),
                static_sei,
            }
        };
        Some(out.iter().map(|b| read(b.memory.data())).collect())
    }

    fn pq() -> StreamColor {
        StreamColor {
            transfer: Some(profluens_video::color::TransferFn::Pq),
            primaries: Some(profluens_video::color::Primaries::Bt2020),
            ..StreamColor::default()
        }
    }

    #[test]
    fn each_picture_carries_its_own_hdr10plus_before_its_slices_under_pq() {
        let test = "each_picture_carries_its_own_hdr10plus_before_its_slices_under_pq";
        let Some(out) = coded_with_side(test, pq(), StreamColor::default(), false) else { return };
        for (i, c) in out.iter().enumerate() {
            let kinds = &c.kinds;
            assert_eq!(c.maxscl, Some(1000 * (i as u32 + 1)), "{test} picture {i} its own");
            let sei = kinds.iter().position(|&k| k == NAL_PREFIX_SEI).expect("an SEI");
            let slice = kinds.iter().position(|&k| k < 32).expect("a slice");
            assert!(sei < slice, "{test} picture {i} {kinds:?}");
            assert!(kinds[..sei].iter().all(|&k| (32..=34).contains(&k)), "{test} {kinds:?}");
            assert_eq!(c.rpu, None, "{test} no RPU where none is asked for");
        }
    }

    #[test]
    fn each_picture_carries_its_own_rpu_behind_its_slices_as_a_single_layers() {
        use profluens_video::rpu::{Sample, nal_form, sample};
        let test = "each_picture_carries_its_own_rpu_behind_its_slices_as_a_single_layers";
        let Some(out) = coded_with_side(test, pq(), StreamColor::default(), true) else { return };
        for (i, c) in out.iter().enumerate() {
            let kinds = &c.kinds;
            // the source is twice the picture, so its bars are half
            let area = Some([0, 0, 10 + i as u32, 20]);
            let want = nal_form(&sample(Sample { area, ..Sample::P8 }));
            assert_eq!(c.rpu.as_deref(), Some(&want[..]), "{test} picture {i} its own");
            assert_eq!(
                kinds.last(),
                Some(&profluens_video::h26x::H265_DOVI_RPU),
                "{test} {kinds:?}"
            );
            assert_eq!(kinds.iter().filter(|&&k| k >= 62).count(), 1, "{test} {kinds:?}");
            assert_eq!(c.maxscl, Some(1000 * (i as u32 + 1)), "{test} HDR10+ beside it");
        }
    }

    #[test]
    fn an_sdr_session_writes_no_side_records() {
        let test = "an_sdr_session_writes_no_side_records";
        let sdr = StreamColor {
            transfer: Some(profluens_video::color::TransferFn::Bt709),
            ..StreamColor::default()
        };
        let Some(out) = coded_with_side(test, sdr, StreamColor::default(), true) else { return };
        for c in out {
            assert_eq!((c.maxscl, c.rpu), (None, None), "{test}");
            assert!(!c.kinds.contains(&NAL_PREFIX_SEI), "{test} {:?}", c.kinds);
            assert!(c.kinds.iter().all(|&k| k < 62), "{test} {:?}", c.kinds);
        }
    }

    /// An HDR10 source whose tone map failed comes in PQ with its metadata, the session pinned
    /// to BT.709 writes none of it, one pinned to PQ writes the static SEI on its IDRs.
    #[test]
    fn a_session_pinned_to_sdr_drops_the_sources_static_sei() {
        use profluens_video::color::{ContentLight, HdrStatic, TransferFn};
        let test = "a_session_pinned_to_sdr_drops_the_sources_static_sei";
        let hdr = HdrStatic {
            light: ContentLight { max_cll: 1000, max_fall: 400 },
            ..HdrStatic::default()
        };
        let input = StreamColor { hdr, ..pq() };
        let sdr = StreamColor { transfer: Some(TransferFn::Bt709), ..StreamColor::default() };
        let Some(out) = coded_with_side(test, sdr, input, false) else { return };
        for (i, c) in out.iter().enumerate() {
            assert!(!c.static_sei, "{test} picture {i} {:?}", c.kinds);
            assert!(!c.kinds.contains(&NAL_PREFIX_SEI), "{test} {:?}", c.kinds);
        }
        let Some(out) = coded_with_side(test, pq(), input, false) else { return };
        assert!(out[0].static_sei, "{test} the IDR under PQ {:?}", out[0].kinds);
    }
}
