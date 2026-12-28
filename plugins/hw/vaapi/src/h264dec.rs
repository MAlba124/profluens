//! `vaapih264dec`, the VA-API H.264 decode element. Annex-B access units in, NV12 out.
//! The host parses slice headers and keeps the DPB and reference lists (H.264 8.2.4, 8.2.5).

use std::sync::Arc;

use profluens_bitstream::h264 as bs;
use profluens_bitstream::{Events, Fate};
use profluens_codec_parsers::prefixed::Framing;
use profluens_core::ctx::Ctx;
use profluens_core::element::{ElementDesc, PadDesc};
use profluens_core::format::OfferDesc;
use profluens_core::log;
use profluens_core::log::Level;
use profluens_core::time::Timestamp;

use crate::decproc;
use crate::decshell::{Raw, SRCS_NV12, SRCS_ZEROCOPY, desc};
use crate::error::VaapiErrorKind as K;
use crate::ffi;
use crate::h26xdec::{Codec, Geometry, H26xDec, Pics, Wanted};
use crate::h264parse::{self, Nal, Pps, PredWeightTable, SliceHeader, SliceType, Sps};
use crate::va::{Buffer as VaBuffer, SurfaceFormat};

/// Slices per AU past any A.3 level bound. Each costs a header, a VA buffer and a render.
const SLICES_MAX: u32 = 4096;

// Units as stored, length prefixed and led by their configuration record, ahead of Annex B. A
// link is made in the source's order, a source that can put out either reads this one.
static SINK_OFFERS: [OfferDesc; 2] = [OfferDesc::any("h264/avcc"), OfferDesc::any("h264/annexb")];

static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &SINK_OFFERS }];

static DESC_ZEROCOPY: ElementDesc = desc("vaapih264dec", &SINKS, &SRCS_ZEROCOPY, None);
// Cold, boxes one element when the registry builds the default.
#[allow(clippy::disallowed_methods)]
pub(crate) static DESC: ElementDesc =
    desc("vaapih264dec", &SINKS, &SRCS_NV12, Some(|| Box::new(VaapiH264Dec::new())));

/// The VA-API H.264 decode element.
pub type VaapiH264Dec = H26xDec<H264>;

/// The H.264 side of `H26xDec`, its parameter sets and DPB.
pub struct H264 {
    sps: [Option<Arc<Sps>>; 32],
    pps: [Option<Arc<Pps>>; 256],
    scratch: AuScratch,
    dpb: Box<bs::Dpb>,
}

impl Default for H264 {
    // Cold, once per element, the DPB grows in place afterward.
    #[allow(clippy::disallowed_methods)]
    fn default() -> Self {
        H264 {
            sps: std::array::from_fn(|_| None),
            pps: std::array::from_fn(|_| None),
            scratch: AuScratch::default(),
            dpb: Box::new(bs::Dpb::new()),
        }
    }
}

impl Codec for H264 {
    const DESC: &'static ElementDesc = &DESC;
    const DESC_ZEROCOPY: &'static ElementDesc = &DESC_ZEROCOPY;
    const KIND: profluens_video::h26x::Codec = profluens_video::h26x::Codec::H264;
    const EIGHT: Raw = Raw::Nv12;

    fn split(&mut self, au: &[u8], head: bool, framing: &mut Framing) {
        h264parse::split_framed_into(au, head, framing, &mut self.scratch.nals);
    }

    fn nals<'a>(&'a self, au: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
        self.scratch.nals.iter().map(move |n| n.raw(au))
    }

    fn decode(
        &mut self,
        pics: &mut Pics,
        ctx: &mut Ctx,
        au: &[u8],
        pts: Timestamp,
        duration: Timestamp,
    ) {
        let mut sc = std::mem::take(&mut self.scratch);
        self.decode_au_with(pics, ctx, au, pts, duration, &mut sc);
        sc.clear();
        self.scratch = sc;
    }

    fn bump(&mut self, ev: &mut Events) -> bool {
        self.dpb.bump_one(ev)
    }

    fn flush(&mut self, ev: &mut Events) {
        self.dpb.flush(ev);
    }

    fn discard(&mut self, ev: &mut Events) {
        self.dpb.discard(ev);
    }

    fn reset(&mut self) {
        *self.dpb = bs::Dpb::new();
    }
}

impl H264 {
    /// The PPS with its scaling matrix sized by the SPS it names, 4:2:0 when that is unknown.
    fn parse_pps(&self, nal: &[u8]) -> Option<h264parse::Pps> {
        let pps = h264parse::parse_pps(nal)?;
        let sps = self.sps.get(pps.seq_parameter_set_id as usize).and_then(|s| s.as_deref());
        match sps.map_or(1, |s| s.chroma_format_idc) {
            3 => h264parse::parse_pps_for(nal, 3),
            _ => Some(pps),
        }
    }

    /// What a picture of `sps` asks of the session.
    fn wanted(sps: &Sps, idr: bool) -> Wanted {
        // Surfaces cover whole macroblocks (7.4.2.1.1). iHD fails vaCreateContext at
        // the cropped size with VA_STATUS_ERROR_ALLOCATION_FAILED.
        let coded = ((sps.width_in_mbs() * 16).max(16), (sps.height_in_mbs() * 16).max(16));
        Wanted {
            geometry: Geometry {
                width: sps.width().max(16),
                height: sps.height().max(16),
                crop: sps.crop_origin(),
                coded,
                full: coded,
                format: SurfaceFormat::NV12,
                depth: 8,
                rext: false,
            },
            profile: ffi::VAProfileH264High, // High covers Main and CB for VLD on Intel.
            needs: None,
            refs: sps.max_num_ref_frames,
            reorder: sps.reorder_frames(),
            // a new SPS takes effect only at an IDR (7.4.1.2.1)
            starts: idr,
        }
    }

    fn decode_au_with(
        &mut self,
        pics: &mut Pics,
        ctx: &mut Ctx,
        au: &[u8],
        pts: Timestamp,
        duration: Timestamp,
        sc: &mut AuScratch,
    ) {
        self.decode_picture(pics, ctx, au, pts, duration, sc);
        // an end of sequence or stream lets every picture out
        let end =
            |n: &Nal| matches!(n.unit_type, h264parse::NAL_END_SEQ | h264parse::NAL_END_STREAM);
        // so does a seek that shows its keyframe alone, nothing comes behind to end its wait in
        // the reorder. What a demuxer sends behind it all the same keeps its order.
        let alone = ctx.still() && pics.sh.first.fresh();
        if alone || sc.nals.iter().any(end) {
            self.flush_dpb(pics);
        }
    }

    fn decode_picture(
        &mut self,
        pics: &mut Pics,
        ctx: &mut Ctx,
        au: &[u8],
        pts: Timestamp,
        duration: Timestamp,
        sc: &mut AuScratch,
    ) {
        for nal in &sc.nals {
            match nal.unit_type {
                h264parse::NAL_SPS => match h264parse::parse_sps(nal.raw(au)) {
                    Some(sps) if (sps.seq_parameter_set_id as usize) < 32 => {
                        let id = sps.seq_parameter_set_id as usize;
                        self.sps[id] = Some(Arc::new(sps));
                    }
                    _ => pics.sh.warned.note_name(ctx, "sps_unparsed", 0),
                },
                h264parse::NAL_PPS => match self.parse_pps(nal.raw(au)) {
                    Some(pps) if (pps.pic_parameter_set_id as usize) < 256 => {
                        let id = pps.pic_parameter_set_id as usize;
                        self.pps[id] = Some(Arc::new(pps));
                    }
                    _ => pics.sh.warned.note_name(ctx, "pps_unparsed", 0),
                },
                _ => {}
            }
        }

        sc.slices.clear();
        let slice = |n: &&Nal| {
            matches!(n.unit_type, h264parse::NAL_SLICE_NON_IDR | h264parse::NAL_SLICE_IDR)
        };
        sc.slices.extend(sc.nals.iter().filter(slice).copied());
        if sc.slices.is_empty() {
            return;
        }

        let before = pics.sh.only || ctx.before_presentation(pts, Timestamp::ZERO);
        if before && h264parse::non_reference(&sc.nals) {
            log!(&*ctx, Level::Trace, "skip_nonref", pts = pts);
            ctx.count_drop();
            return;
        }

        let first = sc.slices[0];
        let pps_id = bs::peek_pps_id(first.raw(au));
        let Some(pps) = pps_id.and_then(|id| self.pps.get(id as usize).and_then(|p| p.clone()))
        else {
            return self.lose_unbegun(pics, ctx, K::UnknownPps, &sc.slices, &sc.headers);
        };
        let Some(sps) = self.sps.get(pps.seq_parameter_set_id as usize).and_then(|s| s.clone())
        else {
            return self.lose_unbegun(pics, ctx, K::UnknownSps, &sc.slices, &sc.headers);
        };

        if sps.separate_colour_plane_flag
            || sps.bit_depth_luma_minus8 != 0
            || sps.bit_depth_chroma_minus8 != 0
            || sps.chroma_format_idc != 1
        {
            pics.sh.fail(
                ctx,
                K::UnsupportedSps {
                    chroma_format_idc: sps.chroma_format_idc,
                    bit_depth_luma: sps.bit_depth_luma_minus8 + 8,
                    bit_depth_chroma: sps.bit_depth_chroma_minus8 + 8,
                    separate_colour_plane: sps.separate_colour_plane_flag,
                    extension: false,
                },
            );
            return;
        }

        // Each slice codes at least one macroblock, and A.3 bounds the count per picture.
        let most = (sps.width_in_mbs() * sps.height_in_mbs()).min(SLICES_MAX);
        if sc.slices.len() > most as usize {
            let kind = K::TooManySlices { slices: sc.slices.len(), most };
            return self.lose_unbegun(pics, ctx, kind, &sc.slices, &sc.headers);
        }
        sc.headers.clear();
        for n in &sc.slices {
            let Some(sh) =
                h264parse::parse_slice_header(n.raw(au), n.unit_type, n.ref_idc, &sps, &pps)
            else {
                return self.lose_unbegun(pics, ctx, K::SliceHeader, &sc.slices, &sc.headers);
            };
            if sh.field_pic_flag {
                pics.sh.fail(ctx, K::Interlaced);
                return;
            }
            sc.headers.push(sh);
        }
        let sh0 = &sc.headers[0];
        // a stream joined mid GOP decodes from its first IDR or all intra picture
        let intra =
            sc.headers.iter().all(|sh| matches!(sh.slice_type, SliceType::I | SliceType::Si));
        let mut ev = Events::new();
        let begun = self.dpb.begin(&sps, &first, sh0, intra, &mut ev);
        pics.apply(&ev);
        let mut p = match begun {
            Ok(p) if p.fate == Fate::Skip => {
                log!(&*ctx, Level::Trace, "await_idr", pts = pts);
                return;
            }
            Ok(p) => p,
            Err(e) => {
                pics.sh.warn(ctx, K::Dpb(e));
                return;
            }
        };
        let sessions = pics.sessions;
        if !pics.ensure(ctx, &Self::wanted(&sps, p.idr)) {
            self.abandon(pics, &p, sh0);
            return;
        }
        if pics.sessions != sessions && !self.dpb.refs().is_empty() {
            // the references are the old session's, decoding waits for the next key
            self.discard_dpb(pics);
            return;
        }

        let Some(target) = pics.target(ctx, self.dpb.refs().len()) else {
            self.abandon(pics, &p, sh0);
            return;
        };
        if let Err(e) = self.submit_picture(
            pics,
            &sps,
            &pps,
            &sc.headers,
            &sc.slices,
            au,
            target,
            &p,
            &mut sc.buffers,
        ) {
            pics.sh.picture_failed(ctx, &e, K::Submit(e));
            pics.release(target);
            self.abandon(pics, &p, sh0);
            return;
        }

        let preview = before && !pics.sh.only && ctx.take_preview();
        if p.fate == Fate::Hidden {
            log!(&*ctx, Level::Trace, "before_key", pts = pts);
            ctx.count_drop();
        } else if before && !preview {
            log!(&*ctx, Level::Trace, "decode_only", pts = pts);
            ctx.count_drop();
            p.fate = Fate::Hidden;
        }
        let out = match p.fate {
            Fate::Shown => pics.picture(target, (pts, duration), sps.colour, preview, intra),
            _ => None,
        };
        let slot = pics.hold(target, out);
        let mut ev = Events::new();
        match self.dpb.end(&p, slot, sh0, &mut ev) {
            Ok(()) => pics.apply(&ev),
            Err(e) => {
                pics.let_go(slot);
                pics.sh.warn(ctx, K::Dpb(e));
                self.abandon(pics, &p, sh0);
            }
        }
    }

    /// A picture lost before the DPB began it. One with an IDR slice or an MMCO 5 in the
    /// headers parsed so far resets the DPB as `abandon` does for a key, the pictures before it
    /// go out first as it would have put them out. Pictures after it wait for a key instead of
    /// predicting from the GOP before. Any other picture leaves a frame_num gap to `begin`.
    fn lose_unbegun(
        &mut self,
        pics: &mut Pics,
        ctx: &mut Ctx,
        kind: K,
        slices: &[Nal],
        headers: &[SliceHeader],
    ) {
        pics.sh.warn(ctx, kind);
        let idr = slices.iter().any(|n| n.unit_type == h264parse::NAL_SLICE_IDR);
        let mmco5 = headers.iter().any(|sh| {
            sh.adaptive_ref_pic_marking_mode_flag && sh.mmco_ops.iter().any(|o| o.op == 5)
        });
        if idr || mmco5 {
            self.flush_dpb(pics);
            self.discard_dpb(pics);
        }
    }

    /// A picture the DPB began that was never decoded, so the pictures after it do not decode
    /// against what it would have been.
    fn abandon(&mut self, pics: &mut Pics, p: &bs::Picture, sh: &SliceHeader) {
        let mut ev = Events::new();
        self.dpb.abandon(p, sh, &mut ev);
        pics.apply(&ev);
    }

    /// A DPB reference as VA names it.
    fn va_ref(pics: &Pics, r: &bs::Ref) -> ffi::VAPictureH264 {
        ffi::VAPictureH264 {
            picture_id: pics.slots[r.slot.0 as usize],
            frame_idx: r.long_term.map_or(u32::from(r.frame_num), u32::from),
            flags: if r.long_term.is_some() {
                ffi::VA_PICTURE_H264_LONG_TERM_REFERENCE
            } else {
                ffi::VA_PICTURE_H264_SHORT_TERM_REFERENCE
            },
            TopFieldOrderCnt: r.top_poc,
            BottomFieldOrderCnt: r.bottom_poc,
            va_reserved: [0; ffi::VA_PADDING_LOW],
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_picture(
        &self,
        pics: &Pics,
        sps: &Sps,
        pps: &Pps,
        headers: &[SliceHeader],
        slice_nals: &[Nal],
        au: &[u8],
        target: ffi::VASurfaceID,
        p: &bs::Picture,
        keep: &mut Vec<VaBuffer>,
    ) -> Result<(), crate::va::VaError> {
        let (Some(display), Some(va)) = (&pics.sh.display, &pics.va) else {
            return Err(crate::va::VaError { status: -1, ctx: "no session" });
        };
        let context = &va.context;

        let mut pic = zeroed_pic_param();
        pic.CurrPic = ffi::VAPictureH264 {
            picture_id: target,
            frame_idx: headers[0].frame_num,
            flags: if p.reference { ffi::VA_PICTURE_H264_SHORT_TERM_REFERENCE } else { 0 },
            TopFieldOrderCnt: p.top_poc,
            BottomFieldOrderCnt: p.bottom_poc,
            va_reserved: [0; ffi::VA_PADDING_LOW],
        };
        // Order is not required, the driver matches by picture_id and frame_idx.
        pic.ReferenceFrames = [ffi::VAPictureH264::invalid(); 16];
        for (d, r) in pic.ReferenceFrames.iter_mut().zip(self.dpb.refs()) {
            *d = Self::va_ref(pics, r);
        }
        pic.picture_width_in_mbs_minus1 = (sps.width_in_mbs() - 1) as u16;
        pic.picture_height_in_mbs_minus1 = (sps.height_in_mbs() - 1) as u16;
        pic.bit_depth_luma_minus8 = sps.bit_depth_luma_minus8 as u8;
        pic.bit_depth_chroma_minus8 = sps.bit_depth_chroma_minus8 as u8;
        pic.num_ref_frames = sps.max_num_ref_frames as u8;
        pic.seq_fields = pack_seq_fields(sps);
        pic.pic_init_qp_minus26 = pps.pic_init_qp_minus26 as i8;
        pic.chroma_qp_index_offset = pps.chroma_qp_index_offset as i8;
        pic.second_chroma_qp_index_offset = pps.second_chroma_qp_index_offset as i8;
        pic.pic_fields = pack_pic_fields(sps, pps, headers[0].field_pic_flag, p.reference);
        pic.frame_num = headers[0].frame_num as u16;

        let pic_buf =
            VaBuffer::new_struct(display, context, ffi::VAPictureParameterBufferType, &pic)?;

        let lists = h264parse::resolve_scaling(sps, pps);
        let iq = ffi::VAIQMatrixBufferH264 {
            ScalingList4x4: std::array::from_fn(|i| h264parse::raster_4x4(&lists.list4x4[i])),
            ScalingList8x8: std::array::from_fn(|i| h264parse::raster_8x8(&lists.list8x8[i])),
            va_reserved: [0; ffi::VA_PADDING_LOW],
        };
        let iq_buf = VaBuffer::new_struct(display, context, ffi::VAIQMatrixBufferType, &iq)?;

        // every picture names its twin, iHD would write the last one's again
        let mut regions = va.twins.as_ref().map(|t| {
            let twin = t.of(&va.surfaces, target).unwrap_or(ffi::VA_INVALID_SURFACE);
            decproc::Regions::new(t, twin)
        });
        let proc_buf = match regions.as_mut() {
            Some(r) => Some(decproc::pipeline(display, context, target, r)?),
            None => None,
        };

        keep.clear();
        context.begin(target)?;
        let rendered = (|| {
            context.render(&[pic_buf.id(), iq_buf.id()])?;
            if let Some(p) = &proc_buf {
                context.render(&[p.id()])?;
            }
            for (sh, nal) in headers.iter().zip(slice_nals.iter()) {
                let (list0, list1, n0, n1) = self.build_ref_lists(pics, p, sh);
                let sp = self.build_slice_param(sh, nal.raw(au), &list0, &list1, n0, n1);
                let sp_buf =
                    VaBuffer::new_struct(display, context, ffi::VASliceParameterBufferType, &sp)?;
                let data_buf = VaBuffer::new_data(display, context, nal.raw(au))?;
                context.render(&[sp_buf.id(), data_buf.id()])?;
                keep.push(sp_buf);
                keep.push(data_buf);
            }
            Ok(())
        })();
        // vaEndPicture runs after a failed render too, so the context is not left mid-picture.
        rendered.and(context.end())
    }

    fn build_ref_lists(
        &self,
        pics: &Pics,
        p: &bs::Picture,
        sh: &SliceHeader,
    ) -> ([ffi::VAPictureH264; 32], [ffi::VAPictureH264; 32], usize, usize) {
        let (mut l0, mut l1) = ([bs::NO_REF; 32], [bs::NO_REF; 32]);
        self.dpb.lists(p, sh, &mut l0, &mut l1);
        let n0 = (sh.num_ref_idx_l0_active_minus1 as usize + 1).min(32);
        let n1 = (sh.num_ref_idx_l1_active_minus1 as usize + 1).min(32);
        let refs = self.dpb.refs();
        let va = |l: &[u8; 32]| {
            let mut out = [ffi::VAPictureH264::invalid(); 32];
            for (o, &i) in out.iter_mut().zip(l) {
                if let Some(r) = refs.get(usize::from(i)) {
                    *o = Self::va_ref(pics, r);
                }
            }
            out
        };
        (va(&l0), va(&l1), n0, n1)
    }

    fn build_slice_param(
        &self,
        sh: &SliceHeader,
        raw_nal: &[u8],
        list0: &[ffi::VAPictureH264; 32],
        list1: &[ffi::VAPictureH264; 32],
        n0: usize,
        n1: usize,
    ) -> ffi::VASliceParameterBufferH264 {
        // Counts de-emulated bits from the NAL start including its header byte (va.h).
        let bit_offset = sh.header_bits_in_rbsp as u16 + 8;

        // The driver uses this table whenever weighted_pred_flag is set. Absent weights
        // default to 1 << denom, offset 0 (8.4.2.3.2).
        let mut w = WeightFill::default();
        if let Some(t) = &sh.pred_weights {
            w.fill(t, n0, n1);
        }

        ffi::VASliceParameterBufferH264 {
            slice_data_size: raw_nal.len() as u32,
            slice_data_offset: 0,
            slice_data_flag: ffi::VA_SLICE_DATA_FLAG_ALL,
            slice_data_bit_offset: bit_offset,
            first_mb_in_slice: sh.first_mb_in_slice as u16,
            slice_type: sh.slice_type.va_value(),
            direct_spatial_mv_pred_flag: sh.direct_spatial_mv_pred_flag as u8,
            num_ref_idx_l0_active_minus1: (n0.max(1) - 1) as u8,
            num_ref_idx_l1_active_minus1: (n1.max(1) - 1) as u8,
            cabac_init_idc: sh.cabac_init_idc as u8,
            slice_qp_delta: sh.slice_qp_delta as i8,
            disable_deblocking_filter_idc: sh.disable_deblocking_filter_idc as u8,
            slice_alpha_c0_offset_div2: sh.slice_alpha_c0_offset_div2 as i8,
            slice_beta_offset_div2: sh.slice_beta_offset_div2 as i8,
            RefPicList0: *list0,
            RefPicList1: *list1,
            luma_log2_weight_denom: w.luma_denom,
            chroma_log2_weight_denom: w.chroma_denom,
            luma_weight_l0_flag: w.l0_present,
            luma_weight_l0: w.luma_weight_l0,
            luma_offset_l0: w.luma_offset_l0,
            chroma_weight_l0_flag: w.l0_present,
            chroma_weight_l0: w.chroma_weight_l0,
            chroma_offset_l0: w.chroma_offset_l0,
            luma_weight_l1_flag: w.l1_present,
            luma_weight_l1: w.luma_weight_l1,
            luma_offset_l1: w.luma_offset_l1,
            chroma_weight_l1_flag: w.l1_present,
            chroma_weight_l1: w.chroma_weight_l1,
            chroma_offset_l1: w.chroma_offset_l1,
            va_reserved: [0; ffi::VA_PADDING_LOW],
        }
    }
}

#[derive(Default)]
struct WeightFill {
    luma_denom: u8,
    chroma_denom: u8,
    l0_present: u8,
    l1_present: u8,
    luma_weight_l0: [i16; 32],
    luma_offset_l0: [i16; 32],
    chroma_weight_l0: [[i16; 2]; 32],
    chroma_offset_l0: [[i16; 2]; 32],
    luma_weight_l1: [i16; 32],
    luma_offset_l1: [i16; 32],
    chroma_weight_l1: [[i16; 2]; 32],
    chroma_offset_l1: [[i16; 2]; 32],
}

impl WeightFill {
    fn fill(&mut self, t: &PredWeightTable, n0: usize, n1: usize) {
        self.luma_denom = t.luma_log2_weight_denom as u8;
        self.chroma_denom = t.chroma_log2_weight_denom as u8;
        let ld = 1i16 << t.luma_log2_weight_denom.min(7);
        let cd = 1i16 << t.chroma_log2_weight_denom.min(7);

        self.l0_present = 1;
        for i in 0..n0.min(32) {
            let e = t.l0.get(i).copied().unwrap_or_default();
            let (lw, lo) = e.luma.unwrap_or((ld as i32, 0));
            self.luma_weight_l0[i] = lw as i16;
            self.luma_offset_l0[i] = lo as i16;
            let ch = e.chroma.unwrap_or([(cd as i32, 0); 2]);
            for (c, &(w, o)) in ch.iter().enumerate() {
                self.chroma_weight_l0[i][c] = w as i16;
                self.chroma_offset_l0[i][c] = o as i16;
            }
        }
        if !t.l1.is_empty() {
            self.l1_present = 1;
            for i in 0..n1.min(32) {
                let e = t.l1.get(i).copied().unwrap_or_default();
                let (lw, lo) = e.luma.unwrap_or((ld as i32, 0));
                self.luma_weight_l1[i] = lw as i16;
                self.luma_offset_l1[i] = lo as i16;
                let ch = e.chroma.unwrap_or([(cd as i32, 0); 2]);
                for (c, &(w, o)) in ch.iter().enumerate() {
                    self.chroma_weight_l1[i][c] = w as i16;
                    self.chroma_offset_l1[i][c] = o as i16;
                }
            }
        }
    }
}

#[derive(Default)]
struct AuScratch {
    nals: Vec<Nal>,
    slices: Vec<Nal>,
    headers: Vec<SliceHeader>,
    buffers: Vec<VaBuffer>,
}

impl AuScratch {
    fn clear(&mut self) {
        self.nals.clear();
        self.slices.clear();
        self.headers.clear();
        self.buffers.clear();
    }
}

fn zeroed_pic_param() -> ffi::VAPictureParameterBufferH264 {
    // SAFETY: plain integer POD, all-zero is a valid empty state.
    unsafe { std::mem::zeroed() }
}

fn pack_seq_fields(sps: &Sps) -> u32 {
    let mut v = 0u32;
    v |= sps.chroma_format_idc & 0x3;
    v |= (sps.separate_colour_plane_flag as u32) << 2; // residual_colour_transform_flag
    v |= (sps.gaps_in_frame_num_value_allowed_flag as u32) << 3;
    v |= (sps.frame_mbs_only_flag as u32) << 4;
    v |= (sps.mb_adaptive_frame_field_flag as u32) << 5;
    v |= (sps.direct_8x8_inference_flag as u32) << 6;
    // Bit 7 MinLumaBiPredSize8x8 is level-derived, 0 is safe.
    v |= (sps.log2_max_frame_num_minus4 & 0xf) << 8;
    v |= (sps.pic_order_cnt_type & 0x3) << 12;
    v |= (sps.log2_max_pic_order_cnt_lsb_minus4 & 0xf) << 14;
    v |= (sps.delta_pic_order_always_zero_flag as u32) << 18;
    v
}

fn pack_pic_fields(sps: &Sps, pps: &Pps, field_pic: bool, is_ref: bool) -> u32 {
    let _ = sps;
    let mut v = 0u32;
    v |= pps.entropy_coding_mode_flag as u32;
    v |= (pps.weighted_pred_flag as u32) << 1;
    v |= (pps.weighted_bipred_idc & 0x3) << 2;
    v |= (pps.transform_8x8_mode_flag as u32) << 4;
    v |= (field_pic as u32) << 5;
    v |= (pps.constrained_intra_pred_flag as u32) << 6;
    v |= (pps.bottom_field_pic_order_in_frame_present_flag as u32) << 7; // pic_order_present_flag
    v |= (pps.deblocking_filter_control_present_flag as u32) << 8;
    v |= (pps.redundant_pic_cnt_present_flag as u32) << 9;
    v |= (is_ref as u32) << 10; // reference_pic_flag
    v
}

#[cfg(test)]
// Test fixtures.
#[allow(clippy::disallowed_methods)]
mod tests {
    use profluens_core::bus::Bus;
    use profluens_core::harness::bare_ctx;
    use profluens_core::memory::{Pool, PoolConfig};

    use super::*;

    const SPS_1080P: [u8; 27] = [
        0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0xc0, 0x44, 0x00, 0x00,
        0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xf0, 0x3c, 0x60, 0xc6, 0x58,
    ];

    fn header(ty: SliceType, frame_num: u32, lsb: u32) -> SliceHeader {
        SliceHeader {
            first_mb_in_slice: 0,
            slice_type: ty,
            pic_parameter_set_id: 0,
            frame_num,
            field_pic_flag: false,
            bottom_field_flag: false,
            idr_pic_id: 0,
            is_idr: frame_num == 0 && ty == SliceType::I,
            pic_order_cnt_lsb: lsb,
            delta_pic_order_cnt_bottom: 0,
            delta_pic_order_cnt: [0; 2],
            num_ref_idx_l0_active_minus1: 0,
            num_ref_idx_l1_active_minus1: 0,
            ref_list_mods_l0: Default::default(),
            ref_list_mods_l1: Default::default(),
            cabac_init_idc: 0,
            slice_qp_delta: 0,
            disable_deblocking_filter_idc: 0,
            slice_alpha_c0_offset_div2: 0,
            slice_beta_offset_div2: 0,
            direct_spatial_mv_pred_flag: false,
            no_output_of_prior_pics_flag: false,
            long_term_reference_flag: false,
            adaptive_ref_pic_marking_mode_flag: false,
            mmco_ops: Default::default(),
            pred_weights: None,
            header_bits_in_rbsp: 0,
        }
    }

    fn nal(unit_type: u8, end: u32) -> Nal {
        Nal { ref_idc: 2, unit_type, start: 0, end }
    }

    /// An IDR into surface 1 and a P into surface 2, both references.
    fn two_refs() -> (VaapiH264Dec, Sps) {
        let mut sps = h264parse::parse_sps(&SPS_1080P).unwrap();
        sps.max_num_ref_frames = 4;
        let mut d = VaapiH264Dec::new();
        let mut ev = Events::new();
        for (unit_type, sh, surface) in [
            (h264parse::NAL_SLICE_IDR, header(SliceType::I, 0, 0), 1),
            (h264parse::NAL_SLICE_NON_IDR, header(SliceType::P, 1, 2), 2),
        ] {
            let n = nal(unit_type, 0);
            let p =
                d.codec.dpb.begin(&sps, &n, &sh, sh.slice_type == SliceType::I, &mut ev).unwrap();
            d.pics.apply(&ev);
            let slot = d.pics.hold(surface, None);
            d.codec.dpb.end(&p, slot, &sh, &mut ev).unwrap();
            d.pics.apply(&ev);
        }
        assert_eq!(d.codec.dpb.refs().len(), 2);
        (d, sps)
    }

    /// An access unit of one slice naming PPS 0, which the decoder has not seen.
    fn lost(d: &mut VaapiH264Dec, slice: &[u8]) {
        let (bus_tx, _bus) = Bus::channel();
        let pool = Pool::with_config(PoolConfig::heap(64, 1));
        let mut ctx = bare_ctx(pool, bus_tx, 0, 0);
        let mut sc = AuScratch::default();
        sc.nals.push(Nal {
            ref_idc: slice[0] >> 5 & 3,
            unit_type: slice[0] & 31,
            start: 0,
            end: 3,
        });
        let (pts, duration) = (Timestamp::ZERO, Timestamp::ZERO);
        d.codec.decode_picture(&mut d.pics, &mut ctx, slice, pts, duration, &mut sc);
    }

    #[test]
    fn an_idr_lost_before_begin_resets_the_dpb() {
        let (mut d, sps) = two_refs();
        // first_mb 0, slice_type 7 (I), pps 0
        lost(&mut d, &[0x65, 0x88, 0x80]);
        assert!(d.codec.dpb.refs().is_empty());
        assert!(d.pics.held.iter().all(|&h| !h));
        // the P after it waits for a key instead of predicting from the GOP before
        let sh = header(SliceType::P, 1, 2);
        let mut ev = Events::new();
        let n = nal(h264parse::NAL_SLICE_NON_IDR, 0);
        assert_eq!(d.codec.dpb.begin(&sps, &n, &sh, false, &mut ev).unwrap().fate, Fate::Skip);
    }

    #[test]
    fn a_reference_lost_before_begin_leaves_a_gap() {
        let (mut d, _) = two_refs();
        // first_mb 0, slice_type 5 (P), pps 0
        lost(&mut d, &[0x41, 0x9a, 0x80]);
        assert_eq!(d.codec.dpb.refs().len(), 2);
        assert!(d.pics.held[0] && d.pics.held[1]);
    }
}
