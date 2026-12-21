//! Single-thread multi-track subtitle collector feeding `CueSink` without extra OS threads.

use profluens_core::batch::Inputs;
use profluens_core::buffer::Buffer;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_subparse::CUE_SLOT;
use profluens_subparse::encoding::Decoder;
use profluens_subparse::formats::ssa::framed_dialogue;
use profluens_subparse::formats::webvtt::{
    MarkupScratch, cue_text_to_pango_markup_into, parse_cue_settings, vtt_block,
};
use profluens_subparse::ir::{CUE_IR_FAMILY, CueBuilder};
use profluens_subparse::ssastyle::{SsaStyles, dialogue_into};

use crate::cuesink::{MULTI_CUE_FAMILY, MULTI_CUE_HEADER_BYTES};

const TRACK_HEADER_BYTES: usize = MULTI_CUE_HEADER_BYTES;

static SUB_SINK_OFFERS: [OfferDesc; 5] = [
    OfferDesc::any("subtitle/srt"),
    OfferDesc::any("subtitle/vtt"),
    OfferDesc::any("subtitle/ass"),
    OfferDesc::any(CUE_IR_FAMILY),
    OfferDesc::any("bytes"),
];

static SRC_OFFERS: [OfferDesc; 1] = [OfferDesc::any(MULTI_CUE_FAMILY)];
static SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &SRC_OFFERS }];

pub static DESC: ElementDesc = ElementDesc {
    name: "submux",
    sinks: &[],
    srcs: &SRCS,
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum LaneMode {
    Srt,
    Vtt,
    Ass,
    CueIr,
    Plain,
}

impl LaneMode {
    fn from_family(family: &str) -> Self {
        match family {
            "subtitle/srt" => Self::Srt,
            "subtitle/vtt" => Self::Vtt,
            "subtitle/ass" => Self::Ass,
            CUE_IR_FAMILY => Self::CueIr,
            _ => Self::Plain,
        }
    }
}

struct SubLane {
    track_id: u32,
    pad: SinkPad,
    mode: LaneMode,
    decoder: Decoder,
    ass_styles: SsaStyles,
}

/// Demuxer-fed multi-track subtitle parser and tagger running on a single pipeline thread.
pub struct SubMux {
    specs: Vec<(u32, &'static str)>,
    lanes: Vec<SubLane>,
    body: String,
    builder: CueBuilder,
    markup: MarkupScratch,
}

impl SubMux {
    pub const OUT: SrcPad = SrcPad(0);

    // Cold setup, once per opened media item.
    #[allow(clippy::disallowed_methods)]
    pub fn new(specs: Vec<(u32, &'static str)>) -> Self {
        Self {
            specs,
            lanes: Vec::new(),
            body: String::new(),
            builder: CueBuilder::new(),
            markup: MarkupScratch::default(),
        }
    }

    fn process_buffer(&mut self, ctx: &mut Ctx, lane_idx: usize, buf: Buffer) {
        let track_id = self.lanes[lane_idx].track_id;
        let mode = self.lanes[lane_idx].mode;
        if mode == LaneMode::CueIr {
            self.emit_tagged_bytes(
                ctx,
                track_id,
                buf.memory.data(),
                buf.pts,
                buf.dts,
                buf.duration,
            );
            return;
        }
        let mut body = std::mem::take(&mut self.body);
        body.clear();
        self.lanes[lane_idx].decoder.decode(buf.memory.data(), true, &mut body);
        let parsed = match mode {
            LaneMode::Srt => {
                self.builder.srt_text(body.trim_end_matches(['\n', '\r']));
                true
            }
            LaneMode::Vtt => {
                let (_, settings, text) = vtt_block(&body);
                let markup = cue_text_to_pango_markup_into(text, &mut self.markup);
                self.builder.pango_markup(markup, None, None);
                if !settings.is_empty() {
                    self.builder.settings(&parse_cue_settings(settings));
                }
                true
            }
            LaneMode::Ass => {
                if let Some(dialogue) = framed_dialogue(&body) {
                    let pts_ns = buf.pts.nanos().unwrap_or(0);
                    dialogue_into(
                        &dialogue,
                        &self.lanes[lane_idx].ass_styles,
                        pts_ns,
                        &mut self.builder,
                    );
                    true
                } else {
                    false
                }
            }
            LaneMode::Plain | LaneMode::CueIr => {
                self.builder.plain_text(&body);
                true
            }
        };
        self.body = body;
        if !parsed {
            return;
        }
        let Some(mut out) = ctx.alloc_exact(TRACK_HEADER_BYTES + CUE_SLOT) else {
            return;
        };
        let dst = out.memory.as_mut_full();
        dst[..4].copy_from_slice(&track_id.to_le_bytes());
        dst[4..TRACK_HEADER_BYTES].fill(0);
        if let Ok(written) =
            self.builder.finish(&mut dst[TRACK_HEADER_BYTES..TRACK_HEADER_BYTES + CUE_SLOT])
        {
            out.memory.set_len(TRACK_HEADER_BYTES + written);
            out.pts = buf.pts;
            out.dts = buf.dts;
            out.duration = buf.duration;
            ctx.out(Self::OUT).push(out);
        }
    }

    fn emit_tagged_bytes(
        &self,
        ctx: &mut Ctx,
        track_id: u32,
        payload: &[u8],
        pts: profluens_core::time::Timestamp,
        dts: profluens_core::time::Timestamp,
        duration: profluens_core::time::Timestamp,
    ) {
        let total = TRACK_HEADER_BYTES + payload.len();
        let Some(mut out) = ctx.alloc_exact(total) else {
            return;
        };
        let dst = out.memory.as_mut_full();
        dst[..4].copy_from_slice(&track_id.to_le_bytes());
        dst[4..TRACK_HEADER_BYTES].fill(0);
        dst[TRACK_HEADER_BYTES..total].copy_from_slice(payload);
        out.memory.set_len(total);
        out.pts = pts;
        out.dts = dts;
        out.duration = duration;
        ctx.out(Self::OUT).push(out);
    }
}

impl Element for SubMux {
    fn desc(&self) -> &'static ElementDesc {
        &DESC
    }

    // Cold setup, once per preroll.
    #[allow(clippy::disallowed_methods)]
    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if !self.lanes.is_empty() {
            return Ok(());
        }
        self.lanes.reserve(self.specs.len());
        for (index, &(track_id, family)) in self.specs.iter().enumerate() {
            let name = format!("sub_{index}");
            let pad = ctx.add_sink_pad(&name, &SUB_SINK_OFFERS);
            self.lanes.push(SubLane {
                track_id,
                pad,
                mode: LaneMode::from_family(family),
                decoder: Decoder::new(None),
                ass_styles: SsaStyles::default(),
            });
        }
        Ok(())
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        for lane in &mut self.lanes {
            if let Some(fixed) = ctx.negotiated_sink(lane.pad)
                && let Some(name) = ctx.family_name(fixed.family)
            {
                lane.mode = LaneMode::from_family(name);
            }
            lane.decoder = Decoder::new(None);
        }
        ctx.announce_format(Self::OUT, MULTI_CUE_FAMILY, &[]);
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.lanes.len() == 1 {
            while let Some(buf) = inputs.pop() {
                self.process_buffer(ctx, 0, buf);
            }
        }
        for lane_idx in 0..self.lanes.len() {
            let pad = self.lanes[lane_idx].pad;
            let mut batch = ctx.take_input_on(pad);
            while let Some(buf) = batch.pop_front() {
                self.process_buffer(ctx, lane_idx, buf);
            }
            ctx.recycle_input(batch);
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.body.clear();
        }
        Ok(())
    }
}
