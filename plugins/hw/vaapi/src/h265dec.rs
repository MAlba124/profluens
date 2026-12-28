//! `vaapih265dec`, the VA-API H.265 decode element. Annex-B access units in, I420 or P010 frames
//! out. The host parses headers and keeps the DPB and RPS (H.265 section 8.3), the driver decodes
//! slices.

use std::sync::Arc;

use profluens_bitstream::h265::{self as bs, RpsSet, Seq};
use profluens_bitstream::{Events, Fate};
use profluens_codec_parsers::prefixed::Framing;
use profluens_core::ctx::Ctx;
use profluens_core::element::{ElementDesc, PadDesc};
use profluens_core::format::OfferDesc;
use profluens_core::log;
use profluens_core::log::Level;
use profluens_core::time::Timestamp;

use crate::decproc;
use crate::decshell::{Raw, SRCS_PLANAR, SRCS_ZEROCOPY, desc};
use crate::error::VaapiErrorKind as K;
use crate::ffi;
use crate::h26xdec::{Codec, Geometry, H26xDec, Pics, Wanted};
use crate::h265parse::{self, Nal, Pps, ScalingLists, SliceHeader, SliceType, Sps, to_raster};
use crate::va::{Buffer as VaBuffer, SurfaceFormat};

/// MaxSliceSegmentsPerPicture of level 6.2 (A.4.1 Table A.8).
const SLICES_MAX: u32 = 600;

// Units as stored, length prefixed and led by their configuration record, ahead of Annex B. A
// link is made in the source's order, a source that can put out either reads this one.
static SINK_OFFERS: [OfferDesc; 2] = [OfferDesc::any("h265/hvcc"), OfferDesc::any("h265/annexb")];

static SINKS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &SINK_OFFERS }];

static DESC_ZEROCOPY: ElementDesc = desc("vaapih265dec", &SINKS, &SRCS_ZEROCOPY, None);
// Cold, boxes one element when the registry builds the default.
#[allow(clippy::disallowed_methods)]
pub(crate) static DESC: ElementDesc =
    desc("vaapih265dec", &SINKS, &SRCS_PLANAR, Some(|| Box::new(VaapiH265Dec::new())));

/// The VA-API H.265 decode element.
pub type VaapiH265Dec = H26xDec<H265>;

/// The H.265 side of `H26xDec`, its parameter sets and DPB.
pub struct H265 {
    sps: [Option<Arc<Sps>>; 16],
    pps: [Option<Arc<Pps>>; 64],
    scratch: AuScratch,
    dpb: Box<bs::Dpb>,
}

impl Default for H265 {
    // Cold, once per element, the DPB grows in place afterward.
    #[allow(clippy::disallowed_methods)]
    fn default() -> Self {
        H265 {
            sps: std::array::from_fn(|_| None),
            pps: std::array::from_fn(|_| None),
            scratch: AuScratch::default(),
            dpb: Box::new(bs::Dpb::new()),
        }
    }
}

impl Codec for H265 {
    const DESC: &'static ElementDesc = &DESC;
    const DESC_ZEROCOPY: &'static ElementDesc = &DESC_ZEROCOPY;
    const KIND: profluens_video::h26x::Codec = profluens_video::h26x::Codec::H265;
    const EIGHT: Raw = Raw::I420;

    fn split(&mut self, au: &[u8], head: bool, framing: &mut Framing) {
        h265parse::split_framed_into(au, head, framing, &mut self.scratch.nals);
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

impl H265 {
    /// What a picture of `sps` asks of the session.
    fn wanted(sps: &Sps, cvs: bool) -> Wanted {
        // The size the SPS codes, as ffmpeg asks for. iHD vaCreateContext fails on the cropped one.
        // Rounded up to whole CTBs radeonsi left the end of each picture undecoded.
        let full = (sps.pic_width_in_luma_samples, sps.pic_height_in_luma_samples);
        let depth = sps.depth();
        // VA decodes the format range extensions profiles as Main 12
        let rext = sps.rext || depth > 10;
        let (profile, needs) = match (rext, sps.is_ten_bit()) {
            (true, _) => (ffi::VAProfileHEVCMain12, Some(("HEVCMain12", unsupported(sps)))),
            (false, true) => (ffi::VAProfileHEVCMain10, Some(("HEVCMain10", K::NoMain10Profile))),
            (false, false) => (ffi::VAProfileHEVCMain, None),
        };
        Wanted {
            geometry: Geometry {
                width: sps.width().max(16),
                height: sps.height().max(16),
                crop: sps.crop_origin(),
                coded: (full.0.max(16), full.1.max(16)),
                full,
                format: match depth {
                    12 => SurfaceFormat::P012,
                    10 => SurfaceFormat::P010,
                    _ => SurfaceFormat::NV12,
                },
                depth,
                rext,
            },
            profile,
            needs,
            refs: sps.ref_frames(),
            reorder: sps.reorder_frames(),
            starts: cvs,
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
        // the next IRAP has NoRaslOutputFlag, its C.5.2.2 puts the prior pictures out or drops them
        if sc.nals.iter().any(|n| bs::is_eos(n.nal_type)) {
            self.dpb.end_of_sequence();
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
            match nal.nal_type {
                h265parse::NAL_SPS => match h265parse::parse_sps(nal.raw(au)) {
                    Some(sps) if (sps.sps_id as usize) < 16 => {
                        let id = sps.sps_id as usize;
                        self.sps[id] = Some(Arc::new(sps));
                    }
                    _ => pics.sh.warned.note_name(ctx, "sps_unparsed", 0),
                },
                h265parse::NAL_PPS => match h265parse::parse_pps(nal.raw(au)) {
                    Some(pps) if (pps.pps_id as usize) < 64 => {
                        let id = pps.pps_id as usize;
                        self.pps[id] = Some(Arc::new(pps));
                    }
                    _ => pics.sh.warned.note_name(ctx, "pps_unparsed", 0),
                },
                _ => {}
            }
        }

        sc.slices.clear();
        sc.slices.extend(sc.nals.iter().filter(|n| h265parse::is_slice_nal(n.nal_type)).copied());
        if sc.slices.is_empty() {
            return; // parameter-set / SEI / AUD-only AU: nothing to output
        }
        let first = sc.slices[0];
        let nal_type = first.nal_type;
        let is_irap = h265parse::is_irap(nal_type);

        if self.dpb.skips(nal_type) {
            if h265parse::is_rasl(nal_type) {
                log!(&*ctx, Level::Trace, "skip_rasl", pts = pts);
            } else {
                log!(&*ctx, Level::Trace, "await_irap", pts = pts, nal_type = nal_type);
            }
            return;
        }

        let Some(pps_id) = bs::peek_pps_id(first.raw(au), is_irap) else {
            pics.sh.warn(ctx, K::PpsIdUnreadable);
            return;
        };
        let Some(pps) = self.pps.get(pps_id as usize).and_then(|p| p.clone()) else {
            pics.sh.warn(ctx, K::UnknownPps);
            return;
        };
        let Some(sps) = self.sps.get(pps.sps_id as usize).and_then(|s| s.clone()) else {
            pics.sh.warn(ctx, K::UnknownSps);
            return;
        };

        let before = pics.sh.only || ctx.before_presentation(pts, Timestamp::ZERO);
        if before && h265parse::non_reference(&sc.nals, sps.max_sub_layers_minus1) {
            log!(&*ctx, Level::Trace, "skip_nonref", pts = pts);
            ctx.count_drop();
            return;
        }

        if !sps.supported() || pps.other_ext {
            pics.sh.fail(ctx, unsupported(&sps));
            return;
        }
        // 7.4.3.3, every tile is at least one CTB wide and high.
        let (columns, rows) = (pps.num_tile_columns_minus1 + 1, pps.num_tile_rows_minus1 + 1);
        if pps.tiles_enabled_flag
            && (columns > sps.pic_width_in_ctbs() || rows > sps.pic_height_in_ctbs())
        {
            pics.sh.warn(ctx, K::PpsTiles { columns, rows });
            return;
        }

        // Each segment codes at least one CTB, and A.4.1 bounds the count per picture.
        let most = (sps.pic_width_in_ctbs() * sps.pic_height_in_ctbs()).min(SLICES_MAX);
        if sc.slices.len() > most as usize {
            pics.sh.warn(ctx, K::TooManySlices { slices: sc.slices.len(), most });
            return;
        }
        sc.headers.clear();
        for n in &sc.slices {
            let prev = sc.headers.last();
            let Some(sh) =
                h265parse::parse_slice_header_after(n.raw(au), n.nal_type, &sps, &pps, prev)
            else {
                pics.sh.warn(ctx, K::SliceSegment);
                return;
            };
            sc.headers.push(sh);
        }
        let sh0 = &sc.headers[0];

        let inter = sc.headers.iter().any(|h| h.slice_type.is_inter());
        let mut ev = Events::new();
        let begun = self.dpb.begin(&Seq::of(&sps), &first, sh0, inter, &mut ev);
        pics.apply(&ev);
        let mut p = match begun {
            Ok(p) if p.fate == Fate::Skip => return,
            Ok(p) => p,
            Err(e) => {
                pics.sh.warn(ctx, K::Dpb(e));
                return;
            }
        };
        let cvs = p.irap && p.no_rasl_output;
        let sessions = pics.sessions;
        if sps.depth() > 10 && !pics.sh.zerocopy() {
            pics.sh.fail(ctx, unsupported(&sps));
            self.abandon(pics, &p);
            return;
        }
        if !pics.ensure(ctx, &Self::wanted(&sps, cvs)) {
            self.abandon(pics, &p);
            return;
        }
        if pics.sessions != sessions && !cvs {
            // the references are the old session's, decoding waits for the next IRAP
            self.discard_dpb(pics);
            return;
        }

        let Some(target) = pics.target(ctx, self.dpb.refs().len()) else {
            self.abandon(pics, &p);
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
            nal_type,
            &mut sc.buffers,
        ) {
            pics.sh.picture_failed(ctx, &e, K::Submit(e));
            pics.release(target);
            self.abandon(pics, &p);
            return;
        }

        let preview = before && !pics.sh.only && sh0.pic_output_flag && ctx.take_preview();
        if p.fate == Fate::Hidden && sh0.pic_output_flag {
            log!(&*ctx, Level::Trace, "before_lead", pts = pts);
            ctx.count_drop();
        } else if p.fate == Fate::Shown && before && !preview {
            log!(&*ctx, Level::Trace, "decode_only", pts = pts);
            ctx.count_drop();
            p.fate = Fate::Hidden;
        }
        let intra = sc.headers.iter().all(|h| h.slice_type == SliceType::I);
        let out = match p.fate {
            Fate::Shown => pics.picture(target, (pts, duration), sps.colour, preview, intra),
            _ => None,
        };
        let slot = pics.hold(target, out);
        let mut ev = Events::new();
        match self.dpb.end(&p, slot, &mut ev) {
            Ok(()) => pics.apply(&ev),
            Err(e) => {
                pics.let_go(slot);
                pics.sh.warn(ctx, K::Dpb(e));
                self.abandon(pics, &p);
            }
        }
    }

    /// A picture the DPB began that was never decoded, so the pictures after it do not decode
    /// against what it would have been.
    fn abandon(&mut self, pics: &mut Pics, p: &bs::Picture) {
        let mut ev = Events::new();
        self.dpb.abandon(p, &mut ev);
        pics.apply(&ev);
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
        nal_type: u8,
        keep: &mut Vec<VaBuffer>,
    ) -> Result<(), crate::va::VaError> {
        let (Some(display), Some(va)) = (&pics.sh.display, &pics.va) else {
            return Err(crate::va::VaError { status: -1, ctx: "no session" });
        };
        let context = &va.context;

        let mut pic = zeroed_pic_param_hevc();
        pic.CurrPic = ffi::VAPictureHEVC {
            picture_id: target,
            pic_order_cnt: p.poc,
            flags: 0,
            va_reserved: [0; ffi::VA_PADDING_LOW],
        };
        pic.ReferenceFrames = [ffi::VAPictureHEVC::invalid(); 15];
        // the DPB in its order, the lists index it
        for (i, r) in self.dpb.refs().iter().take(15).enumerate() {
            let mut flags = match r.set {
                RpsSet::StCurrBefore => ffi::VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE,
                RpsSet::StCurrAfter => ffi::VA_PICTURE_HEVC_RPS_ST_CURR_AFTER,
                RpsSet::LtCurr => ffi::VA_PICTURE_HEVC_RPS_LT_CURR,
                RpsSet::None | RpsSet::Foll => 0,
            };
            if r.long_term {
                flags |= ffi::VA_PICTURE_HEVC_LONG_TERM_REFERENCE;
            }
            pic.ReferenceFrames[i] = ffi::VAPictureHEVC {
                picture_id: pics.slots[r.slot.0 as usize],
                pic_order_cnt: r.poc,
                flags,
                va_reserved: [0; ffi::VA_PADDING_LOW],
            };
        }

        pic.pic_width_in_luma_samples = sps.pic_width_in_luma_samples as u16;
        pic.pic_height_in_luma_samples = sps.pic_height_in_luma_samples as u16;
        pic.pic_fields = pack_pic_fields(sps, pps);
        pic.sps_max_dec_pic_buffering_minus1 = sps.sps_max_dec_pic_buffering_minus1 as u8;
        pic.bit_depth_luma_minus8 = sps.bit_depth_luma_minus8 as u8;
        pic.bit_depth_chroma_minus8 = sps.bit_depth_chroma_minus8 as u8;
        pic.pcm_sample_bit_depth_luma_minus1 = sps.pcm_sample_bit_depth_luma_minus1 as u8;
        pic.pcm_sample_bit_depth_chroma_minus1 = sps.pcm_sample_bit_depth_chroma_minus1 as u8;
        pic.log2_min_luma_coding_block_size_minus3 =
            sps.log2_min_luma_coding_block_size_minus3 as u8;
        pic.log2_diff_max_min_luma_coding_block_size =
            sps.log2_diff_max_min_luma_coding_block_size as u8;
        pic.log2_min_transform_block_size_minus2 = sps.log2_min_transform_block_size_minus2 as u8;
        pic.log2_diff_max_min_transform_block_size =
            sps.log2_diff_max_min_transform_block_size as u8;
        pic.log2_min_pcm_luma_coding_block_size_minus3 =
            sps.log2_min_pcm_luma_coding_block_size_minus3 as u8;
        pic.log2_diff_max_min_pcm_luma_coding_block_size =
            sps.log2_diff_max_min_pcm_luma_coding_block_size as u8;
        pic.max_transform_hierarchy_depth_intra = sps.max_transform_hierarchy_depth_intra as u8;
        pic.max_transform_hierarchy_depth_inter = sps.max_transform_hierarchy_depth_inter as u8;
        pic.init_qp_minus26 = pps.init_qp_minus26 as i8;
        pic.diff_cu_qp_delta_depth = pps.diff_cu_qp_delta_depth as u8;
        pic.pps_cb_qp_offset = pps.pps_cb_qp_offset as i8;
        pic.pps_cr_qp_offset = pps.pps_cr_qp_offset as i8;
        pic.log2_parallel_merge_level_minus2 = pps.log2_parallel_merge_level_minus2 as u8;
        pic.num_tile_columns_minus1 = pps.num_tile_columns_minus1 as u8;
        pic.num_tile_rows_minus1 = pps.num_tile_rows_minus1 as u8;
        // iHD does not derive uniform tile sizes and fails the picture with zeros.
        if pps.tiles_enabled_flag {
            let (uniform, cols, rows) =
                (pps.uniform_spacing_flag, pps.num_tile_columns_minus1, pps.num_tile_rows_minus1);
            let (w, h) = (sps.pic_width_in_ctbs(), sps.pic_height_in_ctbs());
            h265parse::tile_sizes_minus1(
                uniform,
                &pps.column_width_minus1,
                cols + 1,
                w,
                &mut pic.column_width_minus1,
            );
            h265parse::tile_sizes_minus1(
                uniform,
                &pps.row_height_minus1,
                rows + 1,
                h,
                &mut pic.row_height_minus1,
            );
        }
        pic.slice_parsing_fields = pack_slice_parsing_fields(sps, pps, nal_type, headers);
        pic.log2_max_pic_order_cnt_lsb_minus4 = sps.log2_max_pic_order_cnt_lsb_minus4 as u8;
        pic.num_short_term_ref_pic_sets = sps.num_short_term_ref_pic_sets as u8;
        pic.num_long_term_ref_pic_sps = sps.num_long_term_ref_pics_sps as u8;
        pic.num_ref_idx_l0_default_active_minus1 = pps.num_ref_idx_l0_default_active_minus1 as u8;
        pic.num_ref_idx_l1_default_active_minus1 = pps.num_ref_idx_l1_default_active_minus1 as u8;
        pic.pps_beta_offset_div2 = pps.pps_beta_offset_div2 as i8;
        pic.pps_tc_offset_div2 = pps.pps_tc_offset_div2 as i8;
        pic.num_extra_slice_header_bits = pps.num_extra_slice_header_bits as u8;
        pic.st_rps_bits = headers[0].st_rps_bits;

        let pic_buf = match va.geometry.rext {
            true => {
                let ext = pic_ext(pic, sps, pps);
                VaBuffer::new_struct(display, context, ffi::VAPictureParameterBufferType, &ext)?
            }
            false => {
                VaBuffer::new_struct(display, context, ffi::VAPictureParameterBufferType, &pic)?
            }
        };

        let iq_buf = if sps.scaling_list_enabled_flag {
            let lists =
                pps.scaling_lists.or(sps.scaling_lists).unwrap_or_else(ScalingLists::default_lists);
            Some(VaBuffer::new_struct(
                display,
                context,
                ffi::VAIQMatrixBufferType,
                &iq_matrix(&lists),
            )?)
        } else {
            None
        };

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
            match &iq_buf {
                Some(iq) => context.render(&[pic_buf.id(), iq.id()])?,
                None => context.render(&[pic_buf.id()])?,
            }
            if let Some(p) = &proc_buf {
                context.render(&[p.id()])?;
            }
            let last = headers.len().saturating_sub(1);
            for (i, (sh, nal)) in headers.iter().zip(slice_nals.iter()).enumerate() {
                let sp = self.build_slice_param(sps, sh, nal.raw(au), i == last, p);
                let ty = ffi::VASliceParameterBufferType;
                let sp_buf = match va.geometry.rext {
                    true => VaBuffer::new_struct(display, context, ty, &slice_ext(sp, sps, sh))?,
                    false => VaBuffer::new_struct(display, context, ty, &sp)?,
                };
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

    fn build_slice_param(
        &self,
        sps: &Sps,
        sh: &SliceHeader,
        raw_nal: &[u8],
        last_slice: bool,
        p: &bs::Picture,
    ) -> ffi::VASliceParameterBufferHEVC {
        let (ref_pic_list, collocated_ref_idx) = self.build_ref_pic_list(sh, p);
        let long_slice_flags = pack_long_slice_flags(sh, last_slice);

        let mut sp: ffi::VASliceParameterBufferHEVC = zeroed_slice_param_hevc();
        sp.slice_data_size = raw_nal.len() as u32;
        sp.slice_data_offset = 0;
        sp.slice_data_flag = ffi::VA_SLICE_DATA_FLAG_ALL;
        sp.slice_data_byte_offset = sh.slice_data_byte_offset;
        sp.slice_segment_address = sh.slice_segment_address;
        sp.RefPicList = ref_pic_list;
        sp.long_slice_flags = long_slice_flags;
        sp.collocated_ref_idx = collocated_ref_idx;
        sp.num_ref_idx_l0_active_minus1 = sh.num_ref_idx_l0_active_minus1 as u8;
        sp.num_ref_idx_l1_active_minus1 = sh.num_ref_idx_l1_active_minus1 as u8;
        sp.slice_qp_delta = sh.slice_qp_delta as i8;
        sp.slice_cb_qp_offset = sh.slice_cb_qp_offset as i8;
        sp.slice_cr_qp_offset = sh.slice_cr_qp_offset as i8;
        sp.slice_beta_offset_div2 = sh.slice_beta_offset_div2 as i8;
        sp.slice_tc_offset_div2 = sh.slice_tc_offset_div2 as i8;
        sp.five_minus_max_num_merge_cand = sh.five_minus_max_num_merge_cand as u8;
        sp.num_entry_point_offsets = sh.num_entry_point_offsets.min(u16::MAX as u32) as u16;
        sp.entry_offset_to_subset_array = 0;
        sp.slice_data_num_emu_prevn_bytes = sh.num_emu_prev_bytes;

        // VA wants the derived ChromaOffset (eq. 7-56), not the parsed delta_chroma_offset.
        let _ = sps;
        if let Some(t) = &sh.pred_weights {
            sp.luma_log2_weight_denom = t.luma_log2_weight_denom as u8;
            sp.delta_chroma_log2_weight_denom = t.delta_chroma_log2_weight_denom as i8;
            let chroma_denom =
                (t.luma_log2_weight_denom as i32 + t.delta_chroma_log2_weight_denom).clamp(0, 7);
            let derive_chroma_offset = |delta_w: i32, delta_off: i32| -> i8 {
                let chroma_weight = (1i32 << chroma_denom) + delta_w;
                let v = delta_off - ((128 * chroma_weight) >> chroma_denom) + 128;
                v.clamp(-128, 127) as i8
            };
            for (i, e) in t.l0.iter().take(15).enumerate() {
                sp.delta_luma_weight_l0[i] = e.delta_luma_weight as i8;
                sp.luma_offset_l0[i] = e.luma_offset as i8;
                for c in 0..2 {
                    sp.delta_chroma_weight_l0[i][c] = e.delta_chroma_weight[c] as i8;
                    sp.ChromaOffsetL0[i][c] =
                        derive_chroma_offset(e.delta_chroma_weight[c], e.chroma_offset[c]);
                }
            }
            for (i, e) in t.l1.iter().take(15).enumerate() {
                sp.delta_luma_weight_l1[i] = e.delta_luma_weight as i8;
                sp.luma_offset_l1[i] = e.luma_offset as i8;
                for c in 0..2 {
                    sp.delta_chroma_weight_l1[i][c] = e.delta_chroma_weight[c] as i8;
                    sp.ChromaOffsetL1[i][c] =
                        derive_chroma_offset(e.delta_chroma_weight[c], e.chroma_offset[c]);
                }
            }
        }
        sp
    }

    fn build_ref_pic_list(&self, sh: &SliceHeader, p: &bs::Picture) -> ([[u8; 15]; 2], u8) {
        let mut list = [[0xFFu8; 15]; 2];
        if !sh.slice_type.is_inter() {
            return (list, if sh.slice_temporal_mvp_enabled_flag { 0 } else { 0xFF });
        }
        let [l0, l1] = &mut list;
        self.dpb.lists(p, sh, l0, l1);
        // a DPB index past ReferenceFrames names no picture
        for i in list.iter_mut().flatten() {
            if *i != bs::NO_REF && *i >= 15 {
                *i = 0xFF;
            }
        }

        // The syntax element verbatim, not a ReferenceFrames index. Resolving it broke TMVP with
        // multiple refs.
        let collocated_ref_idx = if sh.slice_temporal_mvp_enabled_flag {
            (sh.collocated_ref_idx as u8).min(14)
        } else {
            0xFF
        };
        (list, collocated_ref_idx)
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

fn unsupported(sps: &Sps) -> K {
    K::UnsupportedSps {
        chroma_format_idc: sps.chroma_format_idc,
        bit_depth_luma: sps.bit_depth_luma_minus8 + 8,
        bit_depth_chroma: sps.bit_depth_chroma_minus8 + 8,
        separate_colour_plane: sps.separate_colour_plane_flag,
        extension: sps.has_extension,
    }
}

/// The picture parameters of a range extensions profile, `base` and the SPS's and PPS's range
/// extensions.
fn pic_ext(
    base: ffi::VAPictureParameterBufferHEVC,
    sps: &Sps,
    pps: &Pps,
) -> ffi::VAPictureParameterBufferHEVCExtension {
    let r = &pps.range;
    let fields = sps.range_ext
        | u32::from(r.cross_component_prediction_enabled_flag) << 9
        | u32::from(r.chroma_qp_offset_list_enabled_flag) << 10;
    let small = |v: u32| v.min(u32::from(u8::MAX)) as u8;
    let rext = ffi::VAPictureParameterBufferHEVCRext {
        range_extension_pic_fields: fields,
        diff_cu_chroma_qp_offset_depth: small(r.diff_cu_chroma_qp_offset_depth),
        chroma_qp_offset_list_len_minus1: small(r.chroma_qp_offset_list_len_minus1),
        log2_sao_offset_scale_luma: small(r.log2_sao_offset_scale_luma),
        log2_sao_offset_scale_chroma: small(r.log2_sao_offset_scale_chroma),
        log2_max_transform_skip_block_size_minus2: small(
            r.log2_max_transform_skip_block_size_minus2,
        ),
        cb_qp_offset_list: r.cb_qp_offset_list,
        cr_qp_offset_list: r.cr_qp_offset_list,
    };
    ffi::VAPictureParameterBufferHEVCExtension {
        base,
        rext,
        scc: ffi::VAPictureParameterBufferHEVCScc::zeroed(),
    }
}

/// ChromaOffset (7-56) of a delta weight and delta offset, `half` wpOffsetHalfRangeC.
fn chroma_offset(delta_w: i32, delta_off: i32, denom: i32, half: i32) -> i32 {
    let w = (1i32 << denom) + delta_w;
    (half + delta_off - ((half * w) >> denom)).clamp(-half, half - 1)
}

/// The slice parameters of a range extensions profile, `base` and the offsets at their full
/// width, wpOffsetHalfRangeC from high_precision_offsets_enabled_flag (7.4.7.3).
fn slice_ext(
    base: ffi::VASliceParameterBufferHEVC,
    sps: &Sps,
    sh: &SliceHeader,
) -> ffi::VASliceParameterBufferHEVCExtension {
    let mut rext = ffi::VASliceParameterBufferHEVCRext {
        slice_ext_flags: u32::from(sh.cu_chroma_qp_offset_enabled_flag),
        ..Default::default()
    };
    if let Some(t) = &sh.pred_weights {
        let high = sps.range_ext & h265parse::RANGE_EXT_HIGH_PRECISION_OFFSETS != 0;
        let half = if high { 1i32 << (sps.bit_depth_chroma_minus8 + 7) } else { 128 };
        let denom =
            (t.luma_log2_weight_denom as i32 + t.delta_chroma_log2_weight_denom).clamp(0, 7);
        let wide = |v: i32| v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        for (i, e) in t.l0.iter().take(15).enumerate() {
            rext.luma_offset_l0[i] = wide(e.luma_offset);
            for c in 0..2 {
                let o = chroma_offset(e.delta_chroma_weight[c], e.chroma_offset[c], denom, half);
                rext.ChromaOffsetL0[i][c] = wide(o);
            }
        }
        for (i, e) in t.l1.iter().take(15).enumerate() {
            rext.luma_offset_l1[i] = wide(e.luma_offset);
            for c in 0..2 {
                let o = chroma_offset(e.delta_chroma_weight[c], e.chroma_offset[c], denom, half);
                rext.ChromaOffsetL1[i][c] = wide(o);
            }
        }
    }
    ffi::VASliceParameterBufferHEVCExtension { base, rext }
}

fn zeroed_pic_param_hevc() -> ffi::VAPictureParameterBufferHEVC {
    // SAFETY: plain POD, all-zero is valid.
    unsafe { std::mem::zeroed() }
}

fn zeroed_slice_param_hevc() -> ffi::VASliceParameterBufferHEVC {
    // SAFETY: plain POD, all-zero is valid.
    unsafe { std::mem::zeroed() }
}

fn iq_matrix(l: &ScalingLists) -> ffi::VAIQMatrixBufferHEVC {
    ffi::VAIQMatrixBufferHEVC {
        ScalingList4x4: l.list4x4.map(|m| to_raster(&m)),
        ScalingList8x8: l.list8x8.map(|m| to_raster(&m)),
        ScalingList16x16: l.list16x16.map(|m| to_raster(&m)),
        ScalingList32x32: l.list32x32.map(|m| to_raster(&m)),
        ScalingListDC16x16: l.dc16x16,
        ScalingListDC32x32: l.dc32x32,
        va_reserved: [0; ffi::VA_PADDING_LOW],
    }
}

fn pack_pic_fields(sps: &Sps, pps: &Pps) -> u32 {
    let mut v = 0u32;
    v |= (sps.chroma_format_idc & 0x3) << ffi::HEVC_PIC_CHROMA_FORMAT_IDC_SHIFT;
    if sps.separate_colour_plane_flag {
        v |= ffi::HEVC_PIC_SEPARATE_COLOUR_PLANE_FLAG;
    }
    if sps.pcm_enabled_flag {
        v |= ffi::HEVC_PIC_PCM_ENABLED_FLAG;
    }
    if sps.scaling_list_enabled_flag {
        v |= ffi::HEVC_PIC_SCALING_LIST_ENABLED_FLAG;
    }
    if pps.transform_skip_enabled_flag {
        v |= ffi::HEVC_PIC_TRANSFORM_SKIP_ENABLED_FLAG;
    }
    if sps.amp_enabled_flag {
        v |= ffi::HEVC_PIC_AMP_ENABLED_FLAG;
    }
    if sps.strong_intra_smoothing_enabled_flag {
        v |= ffi::HEVC_PIC_STRONG_INTRA_SMOOTHING_ENABLED_FLAG;
    }
    if pps.sign_data_hiding_enabled_flag {
        v |= ffi::HEVC_PIC_SIGN_DATA_HIDING_ENABLED_FLAG;
    }
    if pps.constrained_intra_pred_flag {
        v |= ffi::HEVC_PIC_CONSTRAINED_INTRA_PRED_FLAG;
    }
    if pps.cu_qp_delta_enabled_flag {
        v |= ffi::HEVC_PIC_CU_QP_DELTA_ENABLED_FLAG;
    }
    if pps.weighted_pred_flag {
        v |= ffi::HEVC_PIC_WEIGHTED_PRED_FLAG;
    }
    if pps.weighted_bipred_flag {
        v |= ffi::HEVC_PIC_WEIGHTED_BIPRED_FLAG;
    }
    if pps.transquant_bypass_enabled_flag {
        v |= ffi::HEVC_PIC_TRANSQUANT_BYPASS_ENABLED_FLAG;
    }
    if pps.tiles_enabled_flag {
        v |= ffi::HEVC_PIC_TILES_ENABLED_FLAG;
    }
    if pps.entropy_coding_sync_enabled_flag {
        v |= ffi::HEVC_PIC_ENTROPY_CODING_SYNC_ENABLED_FLAG;
    }
    if pps.pps_loop_filter_across_slices_enabled_flag {
        v |= ffi::HEVC_PIC_PPS_LOOP_FILTER_ACROSS_SLICES_ENABLED_FLAG;
    }
    if pps.loop_filter_across_tiles_enabled_flag {
        v |= ffi::HEVC_PIC_LOOP_FILTER_ACROSS_TILES_ENABLED_FLAG;
    }
    if sps.pcm_loop_filter_disabled_flag {
        v |= ffi::HEVC_PIC_PCM_LOOP_FILTER_DISABLED_FLAG;
    }
    v
}

fn pack_slice_parsing_fields(sps: &Sps, pps: &Pps, nal_type: u8, headers: &[SliceHeader]) -> u32 {
    let mut v = 0u32;
    if pps.lists_modification_present_flag {
        v |= ffi::HEVC_SLP_LISTS_MODIFICATION_PRESENT_FLAG;
    }
    if sps.long_term_ref_pics_present_flag {
        v |= ffi::HEVC_SLP_LONG_TERM_REF_PICS_PRESENT_FLAG;
    }
    if sps.sps_temporal_mvp_enabled_flag {
        v |= ffi::HEVC_SLP_SPS_TEMPORAL_MVP_ENABLED_FLAG;
    }
    if pps.cabac_init_present_flag {
        v |= ffi::HEVC_SLP_CABAC_INIT_PRESENT_FLAG;
    }
    if pps.output_flag_present_flag {
        v |= ffi::HEVC_SLP_OUTPUT_FLAG_PRESENT_FLAG;
    }
    if pps.dependent_slice_segments_enabled_flag {
        v |= ffi::HEVC_SLP_DEPENDENT_SLICE_SEGMENTS_ENABLED_FLAG;
    }
    if pps.pps_slice_chroma_qp_offsets_present_flag {
        v |= ffi::HEVC_SLP_PPS_SLICE_CHROMA_QP_OFFSETS_PRESENT_FLAG;
    }
    if sps.sample_adaptive_offset_enabled_flag {
        v |= ffi::HEVC_SLP_SAMPLE_ADAPTIVE_OFFSET_ENABLED_FLAG;
    }
    if pps.deblocking_filter_override_enabled_flag {
        v |= ffi::HEVC_SLP_DEBLOCKING_FILTER_OVERRIDE_ENABLED_FLAG;
    }
    if pps.pps_deblocking_filter_disabled_flag {
        v |= ffi::HEVC_SLP_PPS_DISABLE_DEBLOCKING_FILTER_FLAG;
    }
    if pps.slice_segment_header_extension_present_flag {
        v |= ffi::HEVC_SLP_SLICE_SEGMENT_HEADER_EXTENSION_PRESENT_FLAG;
    }
    if h265parse::is_irap(nal_type) {
        v |= ffi::HEVC_SLP_RAP_PIC_FLAG;
    }
    if h265parse::is_idr(nal_type) {
        v |= ffi::HEVC_SLP_IDR_PIC_FLAG;
    }
    if headers.iter().all(|h| h.slice_type == SliceType::I) {
        v |= ffi::HEVC_SLP_INTRA_PIC_FLAG;
    }
    v
}

fn pack_long_slice_flags(sh: &SliceHeader, last_slice: bool) -> u32 {
    let mut v = 0u32;
    if last_slice {
        v |= ffi::HEVC_LSF_LAST_SLICE_OF_PIC;
    }
    if sh.dependent_slice_segment_flag {
        v |= ffi::HEVC_LSF_DEPENDENT_SLICE_SEGMENT_FLAG;
    }
    v |= (sh.slice_type.va_value() & 0x3) << ffi::HEVC_LSF_SLICE_TYPE_SHIFT;
    if sh.slice_sao_luma_flag {
        v |= ffi::HEVC_LSF_SLICE_SAO_LUMA_FLAG;
    }
    if sh.slice_sao_chroma_flag {
        v |= ffi::HEVC_LSF_SLICE_SAO_CHROMA_FLAG;
    }
    if sh.mvd_l1_zero_flag {
        v |= ffi::HEVC_LSF_MVD_L1_ZERO_FLAG;
    }
    if sh.cabac_init_flag {
        v |= ffi::HEVC_LSF_CABAC_INIT_FLAG;
    }
    if sh.slice_temporal_mvp_enabled_flag {
        v |= ffi::HEVC_LSF_SLICE_TEMPORAL_MVP_ENABLED_FLAG;
    }
    if sh.slice_deblocking_filter_disabled_flag {
        v |= ffi::HEVC_LSF_SLICE_DEBLOCKING_FILTER_DISABLED_FLAG;
    }
    if sh.collocated_from_l0_flag {
        v |= ffi::HEVC_LSF_COLLOCATED_FROM_L0_FLAG;
    }
    if sh.slice_loop_filter_across_slices_enabled_flag {
        v |= ffi::HEVC_LSF_SLICE_LOOP_FILTER_ACROSS_SLICES_ENABLED_FLAG;
    }
    v
}

#[cfg(test)]
// Test vectors, not an element hot path.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    /// At wpOffsetHalfRangeC 128 the derivation is the 8 bit one, a wider range keeps what 128
    /// would clip.
    #[test]
    fn chroma_offsets_derive_at_any_half_range() {
        let old = |dw: i32, doff: i32, denom: i32| {
            let w = (1i32 << denom) + dw;
            (doff - ((128 * w) >> denom) + 128).clamp(-128, 127)
        };
        for (dw, doff, denom) in
            [(0, 0, 6), (-5, 40, 6), (20, -300, 3), (127, 511, 7), (-128, -512, 0)]
        {
            assert_eq!(
                chroma_offset(dw, doff, denom, 128),
                old(dw, doff, denom),
                "{dw} {doff} {denom}"
            );
        }
        assert_eq!(chroma_offset(0, 1000, 6, 2048), 1000, "12 bit high precision");
        assert_eq!(chroma_offset(0, 1000, 6, 128), 127);
    }

    /// The fixture's units, cut ahead of each access unit delimiter.
    fn units(data: &[u8]) -> Vec<&[u8]> {
        let mut cuts = vec![0];
        for i in 1..data.len().saturating_sub(3) {
            if data[i..i + 3] == [0, 0, 1] && (data[i + 3] >> 1) & 0x3F == h265parse::NAL_AUD {
                cuts.push(if data[i - 1] == 0 { i - 1 } else { i });
            }
        }
        let ends = cuts.iter().skip(1).copied().chain([data.len()]);
        cuts.iter().zip(ends).map(|(&a, b)| &data[a..b]).collect()
    }

    /// NoOutPrior_A_Qualcomm, an end of sequence leaves the waiting pictures to the IDR after
    /// it, put out or dropped by its no_output_of_prior_pics_flag. Needs a device.
    #[test]
    fn the_idr_after_an_end_of_sequence_decides_the_waiting_pictures() {
        const IPB: &[u8] = include_bytes!("../tests/fixtures/ipb_320x240.hevc");
        if !crate::probe().is_some_and(|caps| caps.supports("h265/annexb")) {
            eprintln!("skip, no VA-API device decodes h265");
            return;
        }
        let first = units(IPB);
        assert_eq!(first.len(), 20);
        let eos = [0, 0, 1, h265parse::NAL_EOS << 1, 1];
        // no_output_of_prior_pics_flag, the bit after first_slice_segment_in_pic_flag
        let mut key = first[0].to_vec();
        let idr = (0..key.len() - 3)
            .find(|&i| key[i..i + 3] == [0, 0, 1] && (key[i + 3] >> 1) & 0x3F == 20)
            .expect("an IDR_N_LP");
        let mut shown_with = [Vec::new(), Vec::new()];
        for (no_output, shown) in [false, true].into_iter().zip(&mut shown_with) {
            key[idr + 5] = key[idr + 5] & !0x40 | u8::from(no_output) << 6;
            let last = [first[19], &eos[..]].concat();
            let stream = first[..19]
                .iter()
                .copied()
                .chain([&last[..], &key])
                .chain(first[1..].iter().copied());
            let mut h =
                profluens_core::harness::Harness::with_pool(VaapiH265Dec::new(), 1 << 17, 64);
            for (at, unit) in stream.enumerate() {
                let mut buf = h.alloc(unit);
                buf.pts = Timestamp::from_nanos(at as u64);
                h.push(buf).expect("push");
                shown.extend(h.drain_outputs().iter().map(|b| b.pts.0));
            }
            shown.extend(h.eos().expect("eos").iter().map(|b| b.pts.0));
            shown.sort_unstable();
        }
        let [kept, dropped] = shown_with;
        assert_eq!(kept, (0..40).collect::<Vec<u64>>(), "the IDR lets them out");
        assert!(dropped.len() < 40, "the waiting pictures are dropped, {dropped:?}");
        assert!(dropped.ends_with(&(20..40).collect::<Vec<u64>>()), "{dropped:?}");
    }

    #[test]
    fn long_slice_flags_carry_slice_type_and_last() {
        let mut sh = stub_sh(SliceType::B);
        sh.collocated_from_l0_flag = false;
        let v = pack_long_slice_flags(&sh, true);
        assert_ne!(v & ffi::HEVC_LSF_LAST_SLICE_OF_PIC, 0);
        assert_eq!((v >> ffi::HEVC_LSF_SLICE_TYPE_SHIFT) & 0x3, 0);
        assert_eq!(v & ffi::HEVC_LSF_COLLOCATED_FROM_L0_FLAG, 0);

        let sh_p = stub_sh(SliceType::P);
        let vp = pack_long_slice_flags(&sh_p, false);
        assert_eq!((vp >> ffi::HEVC_LSF_SLICE_TYPE_SHIFT) & 0x3, 1, "P slice_type == 1");
    }

    fn stub_sh(t: SliceType) -> SliceHeader {
        SliceHeader {
            first_slice_segment_in_pic_flag: true,
            no_output_of_prior_pics_flag: false,
            pps_id: 0,
            dependent_slice_segment_flag: false,
            slice_segment_address: 0,
            slice_type: t,
            pic_output_flag: true,
            pic_order_cnt_lsb: 0,
            st_rps: h265parse::ShortTermRps::default(),
            st_rps_bits: 0,
            long_term_refs: Default::default(),
            slice_temporal_mvp_enabled_flag: false,
            slice_sao_luma_flag: false,
            slice_sao_chroma_flag: false,
            num_ref_idx_l0_active_minus1: 0,
            num_ref_idx_l1_active_minus1: 0,
            ref_list_mods: h265parse::RefListMods::default(),
            mvd_l1_zero_flag: false,
            cabac_init_flag: false,
            collocated_from_l0_flag: true,
            collocated_ref_idx: 0,
            pred_weights: None,
            five_minus_max_num_merge_cand: 0,
            slice_qp_delta: 0,
            slice_cb_qp_offset: 0,
            slice_cr_qp_offset: 0,
            cu_chroma_qp_offset_enabled_flag: false,
            deblocking_filter_override_flag: false,
            slice_deblocking_filter_disabled_flag: false,
            slice_beta_offset_div2: 0,
            slice_tc_offset_div2: 0,
            slice_loop_filter_across_slices_enabled_flag: true,
            num_entry_point_offsets: 0,
            slice_data_byte_offset: 0,
            num_emu_prev_bytes: 0,
        }
    }
}
