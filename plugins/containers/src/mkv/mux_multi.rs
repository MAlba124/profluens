//! `MkvMuxN`, the multi-track Matroska muxer. One static sink pad per track, the linked pads in
//! order are tracks 1.., frames interleaved in global pts order across pads into one byte stream.

use std::collections::VecDeque;

use profluens_core::batch::Inputs;
use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::bus::BusMessage;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::format::{ConstraintDesc, FieldDesc, FixedFormat, OfferDesc, Value, ValueDesc};
use profluens_core::id::{FormatId, SinkPad, SrcPad};
use profluens_core::log;
use profluens_core::log::Level;
use profluens_core::memory::{Memory, Pool, PoolId};
use profluens_core::time::Timestamp;

use crate::mkv::config::SampleError;
use crate::mkv::element::{BuiltVideo, Framing, MkvMux};
use crate::mkv::error::{HeaderChange, MkvError, MuxError, SinkPads};
use crate::mkv::restate::{Guard, Restated, Stated};
use crate::mkv::writer::{MatroskaWriter, MuxOut, TrackConfig};
use crate::spill::spill;
use profluens_codec_parsers::config::ParamSets;

/// The sink pad menu size, the most input tracks one `MkvMuxN` muxes.
pub const MAX_TRACKS: usize = 8;

/// Pre-header queue bounds, so a linked pad that never announces fails loudly.
pub(crate) const PRECONFIG_MAX_BYTES: usize = 64 << 20;
pub const PRECONFIG_MAX_BUFS: usize = 4096;

/// How far the others may lead an empty pad before it is no longer waited for, ns.
pub const LEAD_NS: u64 = 1_000_000_000;
/// How far a pad may lead one waited for before its input stays in its link, ns.
const INTAKE_LEAD_NS: u64 = 2 * LEAD_NS;
/// Wall time a pad may go without delivering and still be waited for, ns.
pub const STALL_NS: u64 = 1_000_000_000;
/// Frames held across the pads past which no stalled pad is waited for, since what a
/// muxer holds may be what its upstream waits on.
pub const HELD_BUFS: usize = 48;
pub(crate) const HELD_BYTES: usize = 4 << 20;
/// Frames copied out of a short pool past which the queues go out of order. Stamps that stand
/// still never reach the lead limit, and every pass looks at each frame held.
const COPIED_BUFS: usize = 1024;
/// How long a mux holds on while a group waits for a buffer of a pool it holds of and none comes
/// back, ns. Buffers a sink still writes come back within it. A mux that let go at once would
/// write a Cluster a frame ahead of slow storage.
pub const WAIT_NS: u64 = 20_000_000;

/// Free slots of a pool of `cap` at or below which a mux writes what it holds, a quarter and at
/// least one. What it holds keeps its slots, so a pool smaller than its wait would send no more.
pub const fn short_free(cap: u64) -> u64 {
    if cap / 4 > 1 { cap / 4 } else { 1 }
}

/// Distinct pools a mux tells apart in one pass, a track's upstream each, its own and a spill
/// pool. A pool past them is not looked at.
const POOLS_MAX: usize = MAX_TRACKS + 2;

/// What a mux holds of one pool, `memory` the last buffer counted, to read it by.
#[derive(Clone, Copy)]
struct HeldPool<'a> {
    id: PoolId,
    count: u64,
    bytes: u64,
    widest: u64,
    memory: &'a Memory,
}

impl HeldPool<'_> {
    /// Whether the pool has at most [`short_free`] slots free while the mux holds half of them or
    /// more, or no bytes for one more buffer as wide as the widest while it holds an eighth of
    /// those. A demuxer fills the rest with a few large windows, so one held may be what it needs.
    fn short(&self) -> bool {
        let slots = |(out, cap): (u64, u64)| {
            self.count >= cap / 2 && cap.saturating_sub(out) <= short_free(cap)
        };
        // a size class is at most a quarter past the bytes asked for
        let next = self.widest + self.widest / 4;
        let sized = |(out, budget): (u64, u64)| {
            self.bytes >= budget / 8 && budget.saturating_sub(out) < next
        };
        self.memory.pool_in_use().is_some_and(slots)
            || self.memory.pool_bytes_in_use().is_some_and(sized)
    }
}

/// A wait for a buffer of `pool`, and when the mux first saw it.
#[derive(Clone, Copy)]
struct HeldWait {
    pool: PoolId,
    wait: u64,
    since: u64,
}

/// The waits a mux saw on the pools it held of, at its last pass.
#[derive(Default)]
pub(crate) struct HeldWaits {
    waits: [Option<HeldWait>; POOLS_MAX],
    /// Whether a wait outlasted [`WAIT_NS`] at the last pass.
    over: bool,
}

/// The pools a mux holds buffers of this pass.
#[derive(Default)]
pub(crate) struct HeldPools<'a> {
    pools: [Option<HeldPool<'a>>; POOLS_MAX],
}

impl<'a> HeldPools<'a> {
    /// Counts a held buffer of the pool `memory` came from. A view keeps all of its slot from the
    /// pool, so it weighs that, and views of one slot in a row weigh it once.
    pub(crate) fn add(&mut self, memory: &'a Memory) {
        let Some(id) = memory.pool_id() else { return };
        let bytes = memory.pool_charge().max(memory.len() as u64);
        for entry in &mut self.pools {
            match entry {
                Some(pool) if pool.id == id => {
                    if pool.memory.slot_id() != memory.slot_id() {
                        pool.bytes += bytes;
                    }
                    (pool.count, pool.memory) = (pool.count + 1, memory);
                    pool.widest = pool.widest.max(bytes);
                }
                Some(_) => continue,
                None => *entry = Some(HeldPool { id, count: 1, bytes, widest: bytes, memory }),
            }
            return;
        }
    }

    /// Whether a held pool runs short, read live once per pool. What is held keeps its
    /// slots, and the element that fills the pool may keep slots the mux never sees, so the mux
    /// lets go while some are still free. Slots out elsewhere, a sink's writes or a tee's other
    /// branch, come back alone. At the default 64 slots a pushed demuxer's second of AAC makes the
    /// pool short near 32 held, where the 48 bound waited on, so that file is written earlier with
    /// the same frames.
    pub(crate) fn short(&self) -> bool {
        self.pools.iter().flatten().any(HeldPool::short)
    }

    /// Whether the mux writes what it holds now, for a pool that runs [`short`](Self::short) or a
    /// wait on one that outlasts [`WAIT_NS`]. What is held says nothing of the size asked for
    /// next, a large frame behind small ones waits on a pool that looks roomy. Asks for a pass as a
    /// wait begins and as it lasts too long.
    pub(crate) fn lets_go(&self, ctx: &mut Ctx, seen: &mut HeldWaits) -> bool {
        let now = ctx.steady();
        let last = std::mem::take(seen).waits;
        let mut over = false;
        for (entry, pool) in seen.waits.iter_mut().zip(self.pools.iter().flatten()) {
            let Some(wait) = ctx.pool_wait(pool.memory) else { continue };
            let same = |held: &&HeldWait| (held.pool, held.wait) == (pool.id, wait);
            let since = last.iter().flatten().find(same).map_or(now, |held| held.since);
            let spent = now.saturating_sub(since) >= WAIT_NS;
            over |= spent;
            // A mux may let go of a part, so the time starts over for the rest.
            let since = if spent { now } else { since };
            let left = WAIT_NS - now.saturating_sub(since);
            ctx.wake_within(std::time::Duration::from_nanos(left));
            *entry = Some(HeldWait { pool: pool.id, wait, since });
        }
        seen.over = over;
        over || self.short()
    }
}

static OFFERS: [OfferDesc; 1] = [OfferDesc::any("bytes")];

/// Declaring every field and value name is what interns them, `build_fixed` drops un-interned ones.
static MUXN_SAMPLE_VALUES: [ValueDesc; 5] = [
    ValueDesc::Id("u8"),
    ValueDesc::Id("s16"),
    ValueDesc::Id("s24"),
    ValueDesc::Id("s32"),
    ValueDesc::Id("f32"),
];
static MUXN_AUDIO_FIELDS: [FieldDesc; 3] = [
    FieldDesc { field: "rate", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc { field: "channels", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc {
        field: "sample",
        allowed: ConstraintDesc::Set(&MUXN_SAMPLE_VALUES),
        preferred: None,
    },
];
static MUXN_AAC_FIELDS: [FieldDesc; 4] = [
    FieldDesc { field: "rate", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc { field: "channels", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc { field: "duration", allowed: ConstraintDesc::Any, preferred: None },
    FieldDesc {
        field: crate::mkv::codec::FIELD_DELAY,
        allowed: ConstraintDesc::Any,
        preferred: None,
    },
];
static MUXN_VIDEO_FIELDS: [FieldDesc; 13] = {
    let c = profluens_video::color::COLOR_OFFER_FIELDS;
    [
        FieldDesc { field: "width", allowed: ConstraintDesc::Any, preferred: None },
        FieldDesc { field: "height", allowed: ConstraintDesc::Any, preferred: None },
        FieldDesc { field: "duration", allowed: ConstraintDesc::Any, preferred: None },
        c[0],
        c[1],
        c[2],
        c[3],
        c[4],
        c[5],
        c[6],
        c[7],
        c[8],
        c[9],
    ]
};
static MUXN_SINK_OFFERS: [OfferDesc; 10] = [
    OfferDesc { family: "flac", fields: &MUXN_AUDIO_FIELDS },
    OfferDesc { family: "vp8", fields: &MUXN_VIDEO_FIELDS },
    OfferDesc { family: "vp9", fields: &MUXN_VIDEO_FIELDS },
    OfferDesc { family: "h264/avcc", fields: &MUXN_VIDEO_FIELDS },
    OfferDesc { family: "h265/hvcc", fields: &MUXN_VIDEO_FIELDS },
    OfferDesc { family: "h264/annexb", fields: &MUXN_VIDEO_FIELDS },
    OfferDesc { family: "h265/annexb", fields: &MUXN_VIDEO_FIELDS },
    OfferDesc { family: "av1", fields: &MUXN_VIDEO_FIELDS },
    OfferDesc { family: "aac", fields: &MUXN_AAC_FIELDS },
    OfferDesc { family: "opus", fields: &MUXN_AAC_FIELDS },
];

const fn sink_pad(name: &'static str) -> PadDesc {
    PadDesc { name, offers: &MUXN_SINK_OFFERS }
}

static MUXN_SINKS: [PadDesc; 8] = [
    sink_pad("sink_0"),
    sink_pad("sink_1"),
    sink_pad("sink_2"),
    sink_pad("sink_3"),
    sink_pad("sink_4"),
    sink_pad("sink_5"),
    sink_pad("sink_6"),
    sink_pad("sink_7"),
];
static MUXN_SRCS: [PadDesc; 1] = [PadDesc { name: "src", offers: &OFFERS }];

// Cold path, once at construction.
#[allow(clippy::disallowed_methods)]
pub(crate) static MUXN_DESC: ElementDesc = ElementDesc {
    name: "mkvmuxn",
    sinks: &MUXN_SINKS,
    srcs: &MUXN_SRCS,
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: Some(|| Box::new(MkvMuxN::new())),
    io: false,
    couplings: &[],
};

enum LaneState {
    AwaitCaps,
    FlacHead { head: Vec<u8>, scanned: usize },
    NalHead { codec_id: &'static str, width: u32, height: u32 },
    AacHead { rate: u32, channels: u32, delay_ns: u64 },
    Built { video: BuiltVideo, sets: Option<ParamSets> },
    OpusHead { channels: u32, delay_ns: u64 },
    Ready(TrackConfig),
}

struct Lane {
    pad: SinkPad,
    track: u64,
    state: LaneState,
    queue: VecDeque<(u64, Buffer)>,
    /// Frames at the front of `queue` already copied out of the upstream's pool.
    spilled: usize,
    /// The pool the last buffer came from.
    source: Option<PoolId>,
    next_ts_ns: u64,
    frame_dur_ns: u64,
    colour: Option<crate::mkv::writer::ColourConfig>,
    gap: u64,
    last: Option<u64>,
    fed: Option<u64>,
    step: u64,
    framing: Framing,
    /// What the TrackEntry was built from, a later announcement is weighed against it.
    guard: Guard,
}

impl Lane {
    fn alive(&self, now: u64) -> bool {
        self.fed.is_some_and(|t| now.saturating_sub(t) < STALL_NS)
    }

    fn known(&self) -> u64 {
        self.gap.max(self.last.unwrap_or(0))
    }

    /// Settled at enqueue, synthesised cadence kept ahead of real PTS when there is none.
    fn effective_ts(&mut self, buf: &Buffer) -> u64 {
        match buf.pts.nanos() {
            // Saturating, the PTS is untrusted.
            Some(t) => {
                self.next_ts_ns = t.saturating_add(self.frame_dur_ns);
                t
            }
            None => {
                let t = self.next_ts_ns;
                self.next_ts_ns = t.saturating_add(self.frame_dur_ns);
                t
            }
        }
    }
}

pub struct MkvMuxN {
    expect: Option<usize>,
    lanes: Vec<Lane>,
    writer: Option<MatroskaWriter>,
    header_done: bool,
    done: bool,
    duration_ns: u64,
    prebuf_bytes: usize,
    prebuf_bufs: usize,
    out: MuxOut,
    out_off: usize,
    out_fmt: FormatId,
    held_bufs: usize,
    held_bytes: usize,
    end_ns: u64,
    /// Frames the writer refused, lost from the file.
    lost: u64,
    /// Holds the copies of what waits for the header, made on the first and let go with it.
    spill: Option<Pool>,
    waits: HeldWaits,
}

impl MkvMux {
    pub fn multi(n: usize) -> MkvMuxN {
        let mut m = MkvMuxN::new();
        m.expect = Some(n);
        m
    }
}

impl Default for MkvMuxN {
    fn default() -> Self {
        Self::new()
    }
}

impl MkvMuxN {
    pub const INS: [SinkPad; MAX_TRACKS] = [
        SinkPad(0),
        SinkPad(1),
        SinkPad(2),
        SinkPad(3),
        SinkPad(4),
        SinkPad(5),
        SinkPad(6),
        SinkPad(7),
    ];
    pub const OUT: SrcPad = SrcPad(0);

    // Cold path, construction.
    #[allow(clippy::disallowed_methods)]
    pub fn new() -> Self {
        Self {
            expect: None,
            lanes: Vec::new(),
            writer: None,
            header_done: false,
            done: false,
            duration_ns: 0,
            prebuf_bytes: 0,
            prebuf_bufs: 0,
            out: MuxOut::new(),
            out_off: 0,
            out_fmt: FormatId(0), // probed at `start`
            held_bufs: 0,
            held_bytes: 0,
            end_ns: 0,
            lost: 0,
            spill: None,
            waits: HeldWaits::default(),
        }
    }

    pub fn tracks(&self) -> Vec<Option<&TrackConfig>> {
        self.lanes
            .iter()
            .map(|l| match &l.state {
                LaneState::Ready(cfg) => Some(cfg),
                _ => None,
            })
            .collect()
    }

    fn drain_out(&mut self, ctx: &mut Ctx) -> bool {
        crate::mkv::drain::drain(&mut self.out, &mut self.out_off, ctx, Self::OUT, self.out_fmt)
    }

    fn drain_out_exact(&mut self, ctx: &mut Ctx) {
        crate::mkv::drain::drain_exact(
            &mut self.out,
            &mut self.out_off,
            ctx,
            Self::OUT,
            self.out_fmt,
        );
    }

    fn waiting_pads(&self) -> SinkPads {
        let mut pads = SinkPads::default();
        for l in self.lanes.iter().filter(|l| !matches!(l.state, LaneState::Ready(_))) {
            pads.insert(l.pad.0);
        }
        pads
    }

    fn accept(&mut self, ctx: &mut Ctx, lane_idx: usize, buf: Buffer) -> Result<(), MuxError> {
        if self.done {
            return Ok(()); // late buffer after finalize: dropped (matches `MkvMux`)
        }
        let track = self.lanes[lane_idx].track;
        let lane = &mut self.lanes[lane_idx];
        match &mut lane.state {
            LaneState::Ready(cfg) => {
                match lane.guard.repeat(&buf, &cfg.codec_private) {
                    Ok(true) => return Ok(()), // the head again, already the CodecPrivate
                    Ok(false) => {}
                    Err(change) => return Err(MuxError::FormatChangeAfterHeader { track, change }),
                }
                if !self.header_done {
                    self.prebuf_bytes += buf.memory.len();
                    self.prebuf_bufs += 1;
                    if self.prebuf_bytes > PRECONFIG_MAX_BYTES
                        || self.prebuf_bufs > PRECONFIG_MAX_BUFS
                    {
                        return Err(MuxError::PrebufferFull {
                            buffers: self.prebuf_bufs,
                            bytes: self.prebuf_bytes,
                            waiting: self.waiting_pads(),
                        });
                    }
                }
                self.enqueue(ctx, lane_idx, buf)
            }
            LaneState::AwaitCaps => Err(MuxError::DataBeforeFormat),
            LaneState::Built { video, sets } => {
                let video = *video;
                let Some(tc) = video.absorb(sets, track, buf.memory.data())? else {
                    return Ok(());
                };
                Self::lane_ready(lane, tc);
                lane.framing = video.framing;
                self.enqueue(ctx, lane_idx, buf)
            }
            LaneState::OpusHead { channels, delay_ns } => {
                let (channels, delay_ns) = (*channels, *delay_ns);
                let data = buf.memory.data();
                let led = data.len() >= 19 && &data[..8] == b"OpusHead";
                if !led && channels > 2 {
                    return Err(MuxError::OpusHeadMissing { channels });
                }
                // Cold path, once per lane.
                #[allow(clippy::disallowed_methods)]
                let head = if led { data.to_vec() } else { opus_head(channels, delay_ns) };
                let channels = u32::from(head[9]);
                let pre_skip = u64::from(u16::from_le_bytes([head[10], head[11]]));
                let mut tc = TrackConfig::audio(track, "A_OPUS", head, 48_000.0, channels, 0);
                // The decoder needs 80 ms ahead of a seek (Matroska codec mappings, A_OPUS).
                tc.codec_delay_ns =
                    if delay_ns != 0 { delay_ns } else { pre_skip * 1_000_000_000 / 48_000 };
                tc.seek_pre_roll_ns = 80_000_000;
                Self::lane_ready(lane, tc);
                if !led {
                    self.enqueue(ctx, lane_idx, buf)?;
                }
                Ok(())
            }
            LaneState::FlacHead { head, scanned } => {
                head.extend_from_slice(buf.memory.data());
                match MkvMux::flac_head_len(head, scanned)? {
                    None => Ok(()), // head still incomplete, keep absorbing
                    Some(len) => {
                        if len != head.len() {
                            return Err(MuxError::FlacHeadSplit {
                                head: len,
                                buffered: head.len(),
                            });
                        }
                        let head = std::mem::take(head);
                        let (rate, ch, bits) = MkvMux::flac_streaminfo_params(&head)?;
                        Self::lane_ready(lane, TrackConfig::flac(track, head, rate, ch, bits));
                        Ok(())
                    }
                }
            }
            LaneState::NalHead { codec_id, width, height } => {
                // The first buffer is the raw config record (RFC 9559 section 12).
                // configurationVersion 1 guards against sample data. Cold path,
                // once per lane.
                #[allow(clippy::disallowed_methods)]
                let head = buf.memory.data().to_vec();
                if head.first() != Some(&1) {
                    return Err(MuxError::ConfigRecord { version: head.first().copied() });
                }
                let (codec_id, w, h) = (*codec_id, *width, *height);
                let mut tc = TrackConfig::video(track, codec_id, head, w, h);
                if let Some(v) = tc.video.as_mut() {
                    v.colour = lane.colour;
                }
                Self::lane_ready(lane, tc);
                Ok(())
            }
            LaneState::AacHead { rate, channels, delay_ns } => {
                // The first buffer is the raw AudioSpecificConfig, >= 2 octets (ISO/IEC 14496-3
                // section 1.6.2.1). Cold path, once per lane.
                #[allow(clippy::disallowed_methods)]
                let head = buf.memory.data().to_vec();
                if head.len() < 2 {
                    return Err(MuxError::AacConfigShort { len: head.len() });
                }
                let (rate, channels) = (*rate, *channels);
                let mut tc = TrackConfig::audio(track, "A_AAC", head, rate as f64, channels, 0);
                // The stamps carry the delay, so the track declares it (RFC 9559 section
                // 5.1.4.1.25).
                tc.codec_delay_ns = *delay_ns;
                Self::lane_ready(lane, tc);
                Ok(())
            }
        }
    }

    fn enqueue(&mut self, ctx: &mut Ctx, lane_idx: usize, buf: Buffer) -> Result<(), MuxError> {
        let lane = &mut self.lanes[lane_idx];
        let ts = lane.effective_ts(&buf);
        let Buffer { memory, pts, dts, duration, flags, format, sync } = buf;
        let memory = match lane.framing.block(ctx, memory) {
            Ok(memory) => memory,
            Err(SampleError::NoPicture) => {
                log!(&*ctx, Level::Trace, "block_empty", track = lane.track);
                return Ok(());
            }
            Err(SampleError::CopyRefused { len }) => {
                return Err(MuxError::PictureCopyRefused { track: lane.track, len });
            }
        };
        self.held_bufs += 1;
        self.held_bytes += memory.len();
        lane.queue.push_back((ts, Buffer { memory, pts, dts, duration, flags, format, sync }));
        Ok(())
    }

    fn lane_ready(lane: &mut Lane, cfg: TrackConfig) {
        lane.frame_dur_ns = MkvMux::frame_duration_ns(&cfg);
        lane.state = LaneState::Ready(cfg);
    }

    /// The header goes once every lane is Ready or has closed short of it. A lane that ends
    /// before its caps or its head, an empty track or an AnnexB lane with no VCL, must not hold
    /// the others until the prebuffer fails.
    fn maybe_write_header(&mut self, ctx: &mut Ctx) {
        if self.header_done {
            return;
        }
        let ready = |l: &Lane| matches!(l.state, LaneState::Ready(_));
        if !self.lanes.iter().all(|l| ready(l) || ctx.is_pad_closed(l.pad)) {
            return;
        }
        let waiting = self.waiting_pads();
        if !waiting.is_empty() && self.lanes.len() > waiting.len() {
            let element = ctx.element();
            ctx.post(BusMessage::Warning {
                element,
                error: muxn_failed(ctx, MuxError::TracksDropped { pads: waiting }),
            });
        }
        self.build_writer();
    }

    /// The first video lane is the anchor whose keyframes open Clusters, else the first lane.
    fn build_writer(&mut self) {
        let mut configs: Vec<TrackConfig> = self
            .lanes
            .iter()
            .filter_map(|l| match &l.state {
                LaneState::Ready(cfg) => Some(cfg.clone()),
                _ => None,
            })
            .collect();
        if configs.is_empty() {
            return;
        }
        if let Some(anchor) = configs.iter().position(|c| c.video.is_some()) {
            let a = configs.remove(anchor);
            configs.insert(0, a);
        }
        let mut writer = MatroskaWriter::new(configs);
        // Cues always on, without them players bisect the Clusters to seek.
        writer.enable_cues();
        if self.duration_ns > 0 {
            writer.set_duration_ns(self.duration_ns);
        } else {
            writer.reserve_duration();
        }
        let _ = writer.write_header_scatter(&mut self.out);
        self.header_done = true;
        self.writer = Some(writer);
        // The copies still held unmap at their last release.
        self.spill = None;
    }

    /// Copies what is queued out of the upstream's pool, false where a copy was refused. Before the
    /// header the wait then ends at the bound in `accept` and not at a dry pool. After the pass's
    /// intake, heads that come together cost no copy.
    fn spill_held(&mut self, ctx: &Ctx) -> bool {
        let mut whole = true;
        for lane in &mut self.lanes {
            whole &= spill(ctx, &mut self.spill, &mut lane.queue, &mut lane.spilled, |held| {
                Some(&mut held.1.memory)
            });
        }
        whole
    }

    /// Whether a pool the mux holds of, in its lanes or its open Cluster, needs it back. Each frame
    /// counts by its own pool, an Annex B copy beside frames rewritten in place hides no slot.
    /// Before the header nothing can be written and `spill_held` keeps no slot, so nothing is
    /// looked at.
    fn short(&mut self, ctx: &mut Ctx) -> bool {
        let Some(writer) = &self.writer else { return false };
        let mut held = HeldPools::default();
        let queued =
            self.lanes.iter().flat_map(|lane| lane.queue.iter().map(|(_, buf)| &buf.memory));
        for memory in queued.chain(writer.held()) {
            held.add(memory);
        }
        held.lets_go(ctx, &mut self.waits)
    }

    /// Feed queued frames to the writer in global timestamp order, ties to the earliest lane. An
    /// open pad with an empty queue may still deliver an earlier pts, so the merge waits for
    /// it, unless `short` says what is held starves the pools it came from.
    fn merge(&mut self, ctx: &mut Ctx, at_eos: bool, short: bool) {
        if self.writer.is_none() {
            return; // header pending, frames stay queued, bounded by `accept`
        }
        let now = ctx.steady();
        loop {
            let mut best: Option<(usize, u64)> = None;
            let mut ahead = 0u64;
            for (i, lane) in self.lanes.iter().enumerate() {
                if let Some(&(ts, _)) = lane.queue.front()
                    && best.is_none_or(|(_, bts)| ts < bts)
                {
                    best = Some((i, ts));
                }
                ahead = ahead.max(lane.queue.back().map_or(0, |(ts, _)| *ts));
            }
            let pressed = self.held_bufs >= HELD_BUFS || self.held_bytes >= HELD_BYTES;
            // `None` waits for no pad. A `u64::MAX` sentinel would hold everything until the end.
            let mut floor: Option<u64> = None;
            if !at_eos && !short {
                for lane in
                    self.lanes.iter().filter(|l| l.queue.is_empty() && !ctx.is_pad_closed(l.pad))
                {
                    let known = lane.known();
                    let near = !pressed && ahead <= known.saturating_add(LEAD_NS);
                    if near || lane.alive(now) {
                        floor = Some(floor.map_or(known, |f| f.min(known)));
                    }
                }
            }
            let Some((i, ts)) = best.filter(|(_, ts)| floor.is_none_or(|f| *ts < f)) else {
                return;
            };
            let (_, buf) = self.lanes[i].queue.pop_front().expect("head just seen");
            self.lanes[i].spilled = self.lanes[i].spilled.saturating_sub(1);
            if let Some(prev) = self.lanes[i].last.filter(|p| ts > *p) {
                self.lanes[i].step = ts - prev;
            }
            self.lanes[i].last = Some(ts);
            self.held_bufs -= 1;
            self.held_bytes -= buf.memory.len();
            let keyframe = !buf.flags.contains(BufferFlags::DELTA);
            let track = self.lanes[i].track;
            let dur = buf.duration.nanos().unwrap_or(self.lanes[i].step);
            self.end_ns = self.end_ns.max(ts.saturating_add(dur));
            let writer = self.writer.as_mut().expect("writer present");
            // Fails only for a track the writer was not built with, a lane left out of the header.
            if writer.write_frame_scatter(&mut self.out, track, ts, buf.memory, keyframe).is_err() {
                if self.lost == 0 {
                    log!(&*ctx, Level::Error, "frame_lost", track = track, ts = ts);
                }
                self.lost += 1;
            }
            if !at_eos && !self.drain_out(ctx) {
                return; // pool dry mid-drain, resume next pass
            }
        }
    }

    /// Whether the queued frames alone keep a pool short, the open Cluster left out.
    fn queue_short(&self) -> bool {
        let mut held = HeldPools::default();
        for (_, buf) in self.lanes.iter().flat_map(|lane| lane.queue.iter()) {
            held.add(&buf.memory);
        }
        held.short()
    }

    /// The merge of a pass. A short pool gets the open Cluster first, which keeps the order across
    /// tracks, so a seek to a keyframe misses no sound written ahead of it. Where the queues alone
    /// keep it short, or a wait on it lasts too long, they are copied out of it, and past
    /// [`HELD_BYTES`] or [`COPIED_BUFS`] they go out of order.
    fn merge_pass(&mut self, ctx: &mut Ctx) {
        let short = self.short(ctx);
        self.merge(ctx, false, false);
        if !short {
            return;
        }
        self.cut_cluster(ctx);
        let keeps = self.waits.over || self.queue_short();
        let full = self.held_bytes > HELD_BYTES || self.held_bufs > COPIED_BUFS;
        if keeps && (full || !self.spill_held(ctx)) {
            self.merge(ctx, false, true);
            self.cut_cluster(ctx);
        }
    }

    fn cut_cluster(&mut self, ctx: &mut Ctx) {
        if let Some(writer) = self.writer.as_mut() {
            writer.cut_cluster_scatter(&mut self.out);
            self.drain_out(ctx);
        }
    }

    fn finish_stream(&mut self, ctx: &mut Ctx) {
        self.done = true;
        // A second call must not rebuild the taken writer and emit a second header.
        if self.writer.is_none() && !self.header_done {
            let waiting = self.waiting_pads();
            if !waiting.is_empty() && self.lanes.len() > waiting.len() {
                let element = ctx.element();
                ctx.post(BusMessage::Warning {
                    element,
                    error: muxn_failed(ctx, MuxError::TracksDropped { pads: waiting }),
                });
            }
            self.build_writer(); // from the Ready lanes only (no-op when none)
        }
        self.merge(ctx, true, false);
        let (seek, duration) = match self.writer.take() {
            Some(mut writer) => {
                let duration = writer.duration_patch(self.end_ns);
                let tracks = self.lanes.len();
                let ready = self.lanes.iter().filter(|l| matches!(l.state, LaneState::Ready(_)));
                let ready = ready.count();
                let end = Timestamp::from_nanos(self.end_ns);
                log!(&*ctx, Level::Info, "eos", tracks = tracks, muxed = ready, end = end);
                (writer.finalize_scatter(&mut self.out), duration)
            }
            None => (None, None),
        };
        if self.lost > 0 {
            log!(&*ctx, Level::Error, "frames_lost", count = std::mem::take(&mut self.lost));
        }
        self.drain_out_exact(ctx);
        // The SeekHead and Duration patches go after every stream byte.
        for p in [seek, duration].into_iter().flatten() {
            let Some(mut buf) = ctx.alloc_exact(p.bytes.len()) else {
                log!(&*ctx, Level::Error, "exact_refused", bytes = p.bytes.len());
                continue;
            };
            buf.memory.as_mut_full()[..p.bytes.len()].copy_from_slice(&p.bytes);
            buf.memory.set_len(p.bytes.len());
            ctx.push_event(Self::OUT, Event::Patch { offset: p.offset, data: buf.memory });
        }
    }

    /// The least time known of the pads waited for that hold lane `i` back. One whose buffers come
    /// from the same pool is fed by the same demuxer, which only reads on to it past this lane's.
    fn waited(&self, ctx: &Ctx, i: usize, now: u64) -> Option<u64> {
        if !self.header_done || self.done {
            return None;
        }
        let source = self.lanes[i].source;
        let shared = |l: &Lane| source.is_some() && l.source == source;
        let waited = self.lanes.iter().filter(|l| {
            l.queue.is_empty() && !ctx.is_pad_closed(l.pad) && l.alive(now) && !shared(l)
        });
        waited.map(Lane::known).min()
    }

    fn leads(&self, ctx: &Ctx, i: usize, now: u64) -> bool {
        let lane = &self.lanes[i];
        let back = lane.queue.back().map(|(ts, _)| *ts);
        let waited = self.waited(ctx, i, now);
        waited.zip(back).is_some_and(|(w, b)| b > w.saturating_add(INTAKE_LEAD_NS))
    }

    fn wake_at_stall(&self, ctx: &mut Ctx, now: u64) {
        let waited = self
            .lanes
            .iter()
            .filter(|l| l.queue.is_empty() && !ctx.is_pad_closed(l.pad) && l.alive(now));
        let left = waited.filter_map(|l| l.fed).map(|t| STALL_NS - now.saturating_sub(t)).min();
        if let Some(ns) = left {
            ctx.wake_within(std::time::Duration::from_nanos(ns.max(1_000_000)));
        }
    }

    // Cold path, once per lane.
    #[allow(clippy::disallowed_methods)]
    fn on_format_change(&mut self, ctx: &mut Ctx, f: &FixedFormat) -> Result<(), Error> {
        let carries = |l: &Lane| ctx.negotiated_sink(l.pad).is_some_and(|g| fixed_eq(g, f));
        let awaits = |l: &Lane| matches!(l.state, LaneState::AwaitCaps);
        // Without a pad, an awaiting lane whose format it is goes first, then a built one.
        let by_pad = ctx.event_pad().and_then(|p| self.lanes.iter().position(|l| l.pad == p));
        let found = by_pad
            .or_else(|| self.lanes.iter().position(|l| awaits(l) && carries(l)))
            .or_else(|| self.lanes.iter().position(carries));
        let Some(idx) = found else {
            // Guessing a pad could weld the wrong CodecPrivate to a track.
            return Err(muxn_failed(ctx, MuxError::FormatChangeUnattributed));
        };
        let stated = Stated::of(ctx, f);
        let lane = &mut self.lanes[idx];
        if awaits(lane) {
            lane.guard = Guard::built(stated);
            return self.configure_lane(ctx, idx, f);
        }
        // Core already put `f` on the pad, so the lane's own announcement is the reference. A
        // restatement of it, a flush or seek re-announces, is harmless.
        let (track, built) = (lane.track, matches!(lane.state, LaneState::Ready(_)));
        let changed = |change: HeaderChange| MuxError::FormatChangeAfterHeader { track, change };
        match lane.guard.restated(ctx, stated, built) {
            Ok(Restated::Same) => Ok(()),
            Ok(Restated::Rebuild) => {
                // Nothing is built yet, what came in band so far is kept.
                let carried = std::mem::replace(&mut lane.state, LaneState::AwaitCaps);
                self.configure_lane(ctx, idx, f)?;
                carry(&mut self.lanes[idx].state, carried);
                Ok(())
            }
            Err(change) => Err(muxn_failed(ctx, changed(change))),
        }
    }

    // Cold path, once per lane.
    #[allow(clippy::disallowed_methods)]
    fn configure_lane(&mut self, ctx: &mut Ctx, idx: usize, f: &FixedFormat) -> Result<(), Error> {
        let family = ctx.family_name(f.family).unwrap_or("?").to_owned();
        let get = |name: &str| {
            ctx.field_id(name).and_then(|id| f.get(id)).and_then(|v| match v {
                Value::Int(n) if n > 0 => Some(n as u32),
                _ => None,
            })
        };
        let duration_ns = ctx.field_id("duration").and_then(|id| f.get(id)).and_then(|v| match v {
            Value::Int(n) if n > 0 => Some(n as u64),
            _ => None,
        });
        if let Some(d) = duration_ns {
            self.duration_ns = self.duration_ns.max(d);
        }

        let colour = crate::mkv::color_map::colour_from_format(ctx, f);
        let track = self.lanes[idx].track;
        let lane = &mut self.lanes[idx];
        lane.colour = colour.or(lane.colour);
        match family.as_str() {
            "flac" => lane.state = LaneState::FlacHead { head: Vec::new(), scanned: 0 },
            "vp8" | "vp9" => {
                let (Some(w), Some(h)) = (get("width"), get("height")) else {
                    return Err(muxn_failed(ctx, MuxError::VideoSizeMissing));
                };
                let id = if family == "vp8" { "V_VP8" } else { "V_VP9" };
                let mut tc = TrackConfig::video(track, id, Vec::new(), w, h);
                if let Some(v) = tc.video.as_mut() {
                    v.colour = lane.colour;
                }
                Self::lane_ready(lane, tc);
            }
            "h264/avcc" | "h265/hvcc" => {
                let (Some(w), Some(h)) = (get("width"), get("height")) else {
                    return Err(muxn_failed(ctx, MuxError::VideoSizeMissing));
                };
                let codec_id =
                    if family == "h264/avcc" { "V_MPEG4/ISO/AVC" } else { "V_MPEGH/ISO/HEVC" };
                lane.state = LaneState::NalHead { codec_id, width: w, height: h };
            }
            fam if Framing::of(fam).is_some() => {
                let framing = Framing::of(fam).expect("matched");
                let (width, height) = (get("width").unwrap_or(0), get("height").unwrap_or(0));
                let video = BuiltVideo { framing, width, height, duration_ns, colour: lane.colour };
                lane.state = LaneState::Built { video, sets: None };
            }
            "opus" => {
                let delay = ctx.field_id(crate::mkv::codec::FIELD_DELAY).and_then(|id| f.get(id));
                let delay_ns = match delay {
                    Some(Value::Int(ns)) if ns > 0 => ns as u64,
                    _ => 0,
                };
                lane.state =
                    LaneState::OpusHead { channels: get("channels").unwrap_or(2), delay_ns };
            }
            "aac" => {
                let (Some(rate), Some(channels)) = (get("rate"), get("channels")) else {
                    return Err(muxn_failed(ctx, MuxError::AacParamsMissing));
                };
                let delay = ctx.field_id(crate::mkv::codec::FIELD_DELAY).and_then(|id| f.get(id));
                let delay_ns = match delay {
                    Some(Value::Int(ns)) if ns > 0 => ns as u64,
                    _ => 0,
                };
                lane.state = LaneState::AacHead { rate, channels, delay_ns };
            }
            other => {
                return Err(muxn_failed(ctx, MuxError::UnsupportedFamily { family: other.into() }));
            }
        }
        Ok(())
    }
}

/// Moves a head absorbed under an earlier announcement into the state built from the next.
fn carry(state: &mut LaneState, carried: LaneState) {
    match (state, carried) {
        (LaneState::FlacHead { head, scanned }, LaneState::FlacHead { head: h, scanned: s }) => {
            (*head, *scanned) = (h, s);
        }
        (LaneState::Built { video, sets }, LaneState::Built { video: was, sets: had })
            if video.framing == was.framing =>
        {
            *sets = had;
        }
        _ => {}
    }
}

// Cold path, once per lane.
#[allow(clippy::disallowed_methods)]
fn opus_head(channels: u32, delay_ns: u64) -> Vec<u8> {
    let pre_skip =
        (delay_ns.saturating_mul(48_000) / 1_000_000_000).min(u64::from(u16::MAX)) as u16;
    let mut h = b"OpusHead".to_vec();
    h.push(1);
    h.push(channels.clamp(1, 2) as u8);
    h.extend_from_slice(&pre_skip.to_le_bytes());
    h.extend_from_slice(&48_000u32.to_le_bytes());
    h.extend_from_slice(&[0, 0, 0]);
    h
}

fn muxn_failed(ctx: &Ctx, e: MuxError) -> Error {
    Error::element_failed(ctx.element(), MkvError::MuxN(e))
}

/// Structural [`FixedFormat`] equality, order-insensitive.
pub(crate) fn fixed_eq(a: &FixedFormat, b: &FixedFormat) -> bool {
    a.family == b.family
        && a.len() == b.len()
        && a.fields().iter().all(|(id, v)| b.get(*id) == Some(*v))
}

impl Element for MkvMuxN {
    fn desc(&self) -> &'static ElementDesc {
        &MUXN_DESC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        self.lanes.clear();
        for i in 0..MAX_TRACKS {
            let pad = Self::INS[i];
            if ctx.negotiated_sink(pad).is_some() {
                self.lanes.push(Lane {
                    pad,
                    track: self.lanes.len() as u64 + 1,
                    state: LaneState::AwaitCaps,
                    queue: VecDeque::new(),
                    spilled: 0,
                    source: None,
                    next_ts_ns: 0,
                    gap: 0,
                    frame_dur_ns: 0,
                    colour: None,
                    last: None,
                    fed: None,
                    step: 0,
                    framing: Framing::Verbatim,
                    guard: Guard::default(),
                });
            }
        }
        if self.lanes.is_empty() {
            return Err(muxn_failed(ctx, MuxError::NoSinkLinked));
        }
        if let Some(n) = self.expect
            && self.lanes.len() != n
        {
            return Err(muxn_failed(
                ctx,
                MuxError::LinkedCount { expected: n, linked: self.lanes.len() },
            ));
        }
        self.writer = None;
        self.header_done = false;
        self.done = false;
        self.duration_ns = 0;
        self.prebuf_bytes = 0;
        self.prebuf_bufs = 0;
        self.held_bufs = 0;
        self.held_bytes = 0;
        (self.end_ns, self.lost, self.spill) = (0, 0, None);
        self.waits = HeldWaits::default();
        self.out.clear();
        self.out_off = 0;
        self.out_fmt = ctx.out_format();
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        if !self.drain_out(ctx) {
            return Ok(Flow::Ok);
        }
        // With one linked pad batches come through `inputs`, with several through `take_input_on`.
        if self.lanes.len() == 1 {
            while let Some(buf) = inputs.pop() {
                self.accept(ctx, 0, buf).map_err(|e| muxn_failed(ctx, e))?;
            }
        }
        let now = ctx.steady();
        for i in 0..self.lanes.len() {
            if self.leads(ctx, i, now) {
                continue;
            }
            let pad = self.lanes[i].pad;
            let mut batch = ctx.take_input_on(pad);
            if !batch.is_empty() {
                self.lanes[i].fed = Some(now);
            }
            while let Some(buf) = batch.pop_front() {
                self.lanes[i].source = buf.memory.pool_id();
                self.accept(ctx, i, buf).map_err(|e| muxn_failed(ctx, e))?;
            }
            ctx.recycle_input(batch);
        }
        let was = self.header_done;
        self.maybe_write_header(ctx);
        if !was && self.header_done {
            log!(&*ctx, Level::Info, "header", tracks = self.lanes.len());
        }
        if !self.header_done {
            self.spill_held(ctx);
        }
        self.merge_pass(ctx);
        self.wake_at_stall(ctx, now);
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        match event {
            Event::Eos => self.finish_stream(ctx),
            Event::FormatChange(f) => {
                if !self.done {
                    self.on_format_change(ctx, f)?;
                }
            }
            Event::Gap { until } => {
                let pad = ctx.event_pad();
                let now = ctx.steady();
                if let Some(lane) = self.lanes.iter_mut().find(|l| Some(l.pad) == pad) {
                    lane.gap = lane.gap.max(until.nanos().unwrap_or(0));
                    lane.fed = Some(now);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn stop(&mut self, ctx: &mut Ctx) {
        self.finish_stream(ctx);
        self.out = MuxOut::new();
        self.out_off = 0;
    }
}

#[cfg(all(test, feature = "mkv_demux", feature = "mkv_mux"))]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::mkv::element::REFUSE_SAMPLE_COPY;
    use crate::mkv::element::annexb_tests::{
        H264, IDR, P_REFUSED, P_SLICE, PPS, SPS, buffer, ctx_of, length_prefixed, unit,
    };
    use profluens_core::memory::{Pool, PoolConfig};

    /// `lanes` AAC lanes past their header.
    fn aac_lanes(lanes: u32) -> (MkvMuxN, Ctx) {
        let mut ctx = ctx_of(lanes);
        let mut mux = MkvMuxN::new();
        mux.start(&mut ctx).unwrap();
        for lane in mux.lanes.iter_mut() {
            let config = TrackConfig::audio(lane.track, "A_AAC", vec![0x11, 0x90], 48_000.0, 2, 0);
            MkvMuxN::lane_ready(lane, config);
        }
        mux.maybe_write_header(&mut ctx);
        assert!(mux.header_done);
        (mux, ctx)
    }

    /// 21 ms frames `from..to` from `upstream` on lane 0, the merge of a pass after each. Lane 1,
    /// open and empty, is waited for.
    fn frames_upto(mux: &mut MkvMuxN, ctx: &mut Ctx, upstream: &Pool, from: u64, to: u64) {
        for index in from..to {
            feed(mux, ctx, upstream.try_acquire().unwrap(), index);
            mux.merge_pass(ctx);
        }
    }

    /// Frame `index` of lane 0 in `memory`, with no pass after it.
    fn feed(mux: &mut MkvMuxN, ctx: &mut Ctx, mut memory: Memory, index: u64) {
        memory.as_mut_full()[..3].copy_from_slice(&[0x21, index as u8, 0x5A]);
        memory.set_len(3);
        let mut buf = ctx.buffer_of(memory);
        buf.pts = Timestamp::from_nanos(index * 1024 * 1_000_000_000 / 48_000);
        mux.accept(ctx, 0, buf).unwrap();
    }

    /// An Annex B lane copies a frame with a 3 byte start code and rewrites one with only 4 byte
    /// codes in place. A copy as the newest frame, on the heap or in the mux's own pool, hides
    /// none of the frames before it that hold the upstream pool short.
    #[test]
    fn a_copied_newest_frame_hides_no_upstream_slot() {
        const SLOTS: u32 = 16;
        let upstream = Pool::bounded(4096, SLOTS);
        for (copy_len, pooled) in [(64 << 10, false), (2048, true)] {
            let (mut mux, mut ctx) = aac_lanes(2);
            for index in 0..12 {
                feed(&mut mux, &mut ctx, upstream.try_acquire().unwrap(), index);
            }
            assert_eq!(upstream.free_slots(), 4, "at the short mark");
            let copy = ctx.alloc_exact(copy_len).unwrap().memory;
            assert_eq!(copy.pool_id().is_some(), pooled, "a copy of {copy_len} bytes");
            feed(&mut mux, &mut ctx, copy, 12);
            mux.merge_pass(&mut ctx);
            assert_eq!(upstream.free_slots(), SLOTS, "{copy_len} byte copy: the 12 frames count");
        }
    }

    fn in_cluster(mux: &MkvMuxN) -> usize {
        mux.writer.as_ref().map_or(0, |writer| writer.held().count())
    }

    /// Three small views of one of four windows keep a quarter of the pool, whatever their size.
    #[test]
    fn a_view_weighs_the_window_it_keeps() {
        const WINDOW: usize = 1 << 20;
        let config = PoolConfig { bytes: 4 * WINDOW as u64, ..PoolConfig::heap(4096, 64) };
        let pool = Pool::with_config(config);
        let window = || pool.try_acquire_sized(WINDOW).unwrap().expect("within the budget");
        let mut first = window();
        first.set_len(WINDOW);
        assert_eq!(first.pool_charge(), WINDOW as u64);
        let views: Vec<Memory> = (0..3).map(|at| first.slice(at * 100, 100).unwrap()).collect();
        drop(first);
        let held = || {
            let mut held = HeldPools::default();
            views.iter().for_each(|view| held.add(view));
            (held.short(), held.pools[0].map(|pool| (pool.count, pool.bytes, pool.widest)))
        };
        assert_eq!(held(), (false, Some((3, WINDOW as u64, WINDOW as u64))), "room for more");
        let others = [window(), window(), window()];
        assert!(held().0, "the views keep what the next window needs");
        drop(others);
        assert!(!held().0);
    }

    #[test]
    fn a_short_upstream_pool_ends_the_wait_and_the_cluster() {
        const SLOTS: u32 = 16;
        assert_eq!(short_free(u64::from(SLOTS)), 4);
        assert_eq!((short_free(0), short_free(1), short_free(7), short_free(8)), (1, 1, 1, 2));
        let upstream = Pool::bounded(4096, SLOTS);
        let (mut mux, mut ctx) = aac_lanes(2);
        frames_upto(&mut mux, &mut ctx, &upstream, 0, 11);
        assert_eq!(upstream.free_slots(), 5, "one past the short mark");
        assert_eq!(mux.held_bufs, 11, "the empty lane is still waited for");
        frames_upto(&mut mux, &mut ctx, &upstream, 11, 12);
        assert_eq!(upstream.free_slots(), SLOTS, "at 4 free of 16 and 12 held every slot is back");
        assert_eq!(mux.held_bufs, 12, "the frames are copies, still in order");
        assert_eq!(in_cluster(&mux), 0, "and the Cluster is closed");

        // Slots out elsewhere, a sink's writes in flight, make the pool short with no stall near.
        let writes: Vec<Memory> = (0..6).map(|_| upstream.try_acquire().unwrap()).collect();
        frames_upto(&mut mux, &mut ctx, &upstream, 12, 19);
        assert_eq!(upstream.free_slots(), 3, "past the short mark");
        assert_eq!(mux.lanes[0].spilled, 12, "7 held, under half of 16, none is copied");
        frames_upto(&mut mux, &mut ctx, &upstream, 19, 20);
        assert_eq!(mux.lanes[0].spilled, 20, "at 8 held, half of 16, all are");
        assert_eq!(upstream.free_slots(), SLOTS - 6);

        // The lane waited for brings its frame, what is before it goes out uncopied since.
        let other = buffer(&mut ctx, &[0x21, 7, 0x5A], 15 * 1024 * 1_000_000_000 / 48_000);
        mux.accept(&mut ctx, 1, other).unwrap();
        mux.merge_pass(&mut ctx);
        assert_eq!(mux.lanes[0].spilled, mux.lanes[0].queue.len(), "each popped copy is counted");
        assert!(mux.held_bufs < 20);
        drop(writes);
    }

    /// Copies are bounded, frames past [`HELD_BYTES`] go out of order.
    #[test]
    fn a_short_pool_of_large_frames_is_written_and_not_copied() {
        const SLOTS: u32 = 16;
        const LEN: usize = 512 << 10;
        let upstream = Pool::bounded(LEN, SLOTS);
        let (mut mux, mut ctx) = aac_lanes(2);
        // alive, so the wait for it goes on however much is held
        mux.lanes[1].fed = Some(ctx.steady());
        for index in 0..12 {
            let mut memory = upstream.try_acquire().unwrap();
            memory.set_len(LEN);
            let mut buf = ctx.buffer_of(memory);
            buf.pts = Timestamp::from_nanos(index * 1024 * 1_000_000_000 / 48_000);
            mux.accept(&mut ctx, 0, buf).unwrap();
        }
        assert!(mux.held_bytes > HELD_BYTES);
        mux.merge_pass(&mut ctx);
        // The mux's own pool ends a pass, the rest goes at the next.
        assert!(mux.held_bufs < 12, "written with lane 1 still empty");
        assert_eq!(in_cluster(&mux), 0, "and the Cluster closed");
        assert!(mux.spill.is_none(), "with no copy");
    }

    /// Frames of one stamp never lead, so their count is bounded and not only their bytes.
    #[test]
    fn frames_whose_stamps_stand_still_are_bounded() {
        const SLOTS: u32 = 64;
        let upstream = Pool::bounded(4096, SLOTS);
        let (mut mux, mut ctx) = aac_lanes(2);
        mux.lanes[1].fed = Some(ctx.steady());
        let mut most = 0;
        for _ in 0..5_000 {
            let mut memory = upstream.try_acquire().expect("the mux gives slots back");
            memory.set_len(3);
            let mut buf = ctx.buffer_of(memory);
            buf.pts = Timestamp::from_nanos(0);
            mux.accept(&mut ctx, 0, buf).unwrap();
            mux.drain_out(&mut ctx);
            mux.merge_pass(&mut ctx);
            most = most.max(mux.held_bufs);
        }
        assert!(most > SLOTS as usize, "{most} held, copied at first");
        assert!(most <= COPIED_BUFS + SLOTS as usize, "{most} held");
    }

    /// A copy the heap refused before the header is made once it serves again.
    #[test]
    fn a_refused_copy_gives_its_slot_back_later() {
        use profluens_core::memory::with_heap_refused;
        const SLOTS: u32 = 16;
        let upstream = Pool::bounded(4096, SLOTS);
        let mut ctx = ctx_of(2);
        let mut mux = MkvMuxN::new();
        mux.start(&mut ctx).unwrap();
        let config = |track| TrackConfig::audio(track, "A_AAC", vec![0x11, 0x90], 48_000.0, 2, 0);
        MkvMuxN::lane_ready(&mut mux.lanes[0], config(1));
        for index in 0..u64::from(SLOTS) {
            feed(&mut mux, &mut ctx, upstream.try_acquire().unwrap(), index);
        }
        assert!(!with_heap_refused(|| mux.spill_held(&ctx)));
        assert_eq!(upstream.free_slots(), 0, "held as they came");
        MkvMuxN::lane_ready(&mut mux.lanes[1], config(2));
        mux.lanes[1].fed = Some(ctx.steady());
        mux.maybe_write_header(&mut ctx);
        mux.merge_pass(&mut ctx);
        assert_eq!((upstream.free_slots(), mux.held_bufs), (SLOTS, 16), "copied, still in order");

        // Refused after the header, they go out of order at once.
        let (mut mux, mut ctx) = aac_lanes(2);
        mux.lanes[1].fed = Some(ctx.steady());
        for index in 0..12 {
            feed(&mut mux, &mut ctx, upstream.try_acquire().unwrap(), index);
        }
        with_heap_refused(|| mux.merge_pass(&mut ctx));
        assert!(mux.held_bufs < 12, "{} held", mux.held_bufs);
    }

    /// A lane leads one of another source by [`INTAKE_LEAD_NS`], one of its own pool freely.
    #[test]
    fn a_lane_is_held_back_only_for_another_source() {
        let (mut mux, mut ctx) = aac_lanes(2);
        let (own, other) = (Pool::bounded(4096, 4), Pool::bounded(4096, 4));
        let now = ctx.steady();
        mux.lanes[1].fed = Some(now);
        mux.lanes[0].source = own.try_acquire().unwrap().pool_id();
        for (ms, held_back) in [(2_000u64, false), (2_001, true)] {
            let buf = buffer(&mut ctx, &[0x21, 1, 0x5A], ms * 1_000_000);
            mux.accept(&mut ctx, 0, buf).unwrap();
            mux.lanes[1].source = None;
            assert_eq!(mux.leads(&ctx, 0, now), held_back, "{ms} ms, source not known");
            mux.lanes[1].source = other.try_acquire().unwrap().pool_id();
            assert_eq!(mux.leads(&ctx, 0, now), held_back, "{ms} ms, another source");
            mux.lanes[1].source = mux.lanes[0].source;
            assert!(!mux.leads(&ctx, 0, now), "{ms} ms, the same source");
        }
    }

    /// The open Cluster holds most of a short pool, so closing it is enough. Frames ahead of what
    /// the empty lane may still bring stay queued, in order.
    #[test]
    fn a_short_pool_takes_the_cluster_before_the_order() {
        const SLOTS: u32 = 16;
        let upstream = Pool::bounded(4096, SLOTS);
        let (mut mux, mut ctx) = aac_lanes(2);
        for index in 0..8 {
            feed(&mut mux, &mut ctx, upstream.try_acquire().unwrap(), index);
        }
        let other = buffer(&mut ctx, &[0x21, 7, 0x5A], 7 * 1024 * 1_000_000_000 / 48_000);
        mux.accept(&mut ctx, 1, other).unwrap();
        mux.merge_pass(&mut ctx);
        let (queued, written) = (mux.held_bufs, in_cluster(&mux));
        assert!(written >= 7 && queued <= 2, "{written} in the Cluster, {queued} queued");
        for index in 8..12 {
            feed(&mut mux, &mut ctx, upstream.try_acquire().unwrap(), index);
        }
        assert_eq!(upstream.free_slots(), 4, "at the short mark");
        mux.merge_pass(&mut ctx);
        assert_eq!(in_cluster(&mux), 0, "the Cluster is closed");
        assert!(mux.held_bufs >= 4, "{} still wait for the empty lane", mux.held_bufs);
        assert!(upstream.free_slots() > 8, "{} slots free", upstream.free_slots());
    }

    /// One lane is never waited for, what it holds sits in the open Cluster.
    #[test]
    fn the_open_cluster_counts_toward_the_hold() {
        const SLOTS: u32 = 16;
        let upstream = Pool::bounded(4096, SLOTS);
        let (mut mux, mut ctx) = aac_lanes(1);
        frames_upto(&mut mux, &mut ctx, &upstream, 0, 11);
        assert_eq!((mux.held_bufs, in_cluster(&mux)), (0, 11), "written to the open Cluster");
        frames_upto(&mut mux, &mut ctx, &upstream, 11, 12);
        assert_eq!(in_cluster(&mux), 0, "at 4 free of 16 the Cluster is closed early");
        assert_eq!(upstream.free_slots(), SLOTS);
        frames_upto(&mut mux, &mut ctx, &upstream, 12, 13);
        assert_eq!(in_cluster(&mux), 1, "the next frame opens another");
    }

    fn send(mux: &mut MkvMuxN, ctx: &mut Ctx, bytes: &[u8], pts: u64) -> Result<(), MuxError> {
        let buf = buffer(ctx, bytes, pts);
        mux.accept(ctx, 0, buf)
    }

    #[test]
    fn mkvmuxn_fails_on_a_refused_picture_copy_and_skips_lone_sets_quietly() {
        let mut ctx = ctx_of(1);
        let mut mux = MkvMuxN::new();
        mux.start(&mut ctx).unwrap();
        mux.lanes[0].state = LaneState::Built { video: H264, sets: None };
        send(&mut mux, &mut ctx, &unit(4, &[&SPS, &PPS, &IDR]), 0).unwrap();
        assert_eq!(mux.held_bufs, 1, "the first picture is held");
        send(&mut mux, &mut ctx, &unit(3, &[&SPS, &PPS]), 40_000_000).unwrap();
        assert_eq!(mux.held_bufs, 1, "parameter sets alone are no block");

        send(&mut mux, &mut ctx, &unit(3, &[&P_SLICE]), 40_000_000).unwrap();
        assert_eq!(mux.held_bufs, 2, "a picture behind a 3 byte start code is copied");
        let held = &mux.lanes[0].queue.back().unwrap().1.memory;
        assert_eq!(held.data(), length_prefixed(&P_SLICE));

        REFUSE_SAMPLE_COPY.set(true);
        let sets = send(&mut mux, &mut ctx, &unit(3, &[&SPS, &PPS]), 80_000_000);
        let refused = send(&mut mux, &mut ctx, &unit(3, &[&P_REFUSED]), 80_000_000);
        REFUSE_SAMPLE_COPY.set(false);
        assert_eq!(sets, Ok(()), "lone sets need no copy and stay quiet");
        assert_eq!(mux.held_bufs, 2, "nothing held for the refused picture");
        let want = MuxError::PictureCopyRefused { track: 1, len: 4 + P_REFUSED.len() };
        assert_eq!(refused, Err(want));
    }
}
