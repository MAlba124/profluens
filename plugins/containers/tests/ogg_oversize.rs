//! Packets past the demuxer's sized pool budget go out whole, header packets among them.

#![cfg(all(feature = "ogg_demux", feature = "ogg_mux"))]
// Test code builds its inputs on the heap.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::sync::{Arc, Mutex};

use profluens_containers::ogg::{OggDemux, OggWriter, parse_opus_tags};
use profluens_core::batch::Inputs;
use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::clock::{Clock, MockClock};
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::TagSink;
use profluens_core::format::OfferDesc;
use profluens_core::harness::Harness;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::memory::PoolConfig;
use profluens_core::pipeline::Pipeline;
use profluens_core::sched::Outcome;
use profluens_core::scratch::Arena;
use profluens_core::time::Timestamp;

/// 16 slots of 4 KiB, a sized budget of 64 KiB.
const SLOT: usize = 4096;
const SLOTS: u32 = 16;
const BUDGET: usize = SLOT * SLOTS as usize;
/// A quarter past the budget.
const LARGE: usize = BUDGET + BUDGET / 4;
/// Past a slot, so the test's input takes nothing of the demuxer's pool.
const CHUNK: usize = 2 * SLOT;
/// What the feed pushes at once in the pipeline runs, several packets past the budget.
const FEED_CHUNK: usize = 8 * LARGE;
const SERIAL: u32 = 0x0B16;
/// A 20 ms CELT packet's TOC byte, config 31, one frame.
const TOC: u8 = 31 << 3;

fn opus_head() -> Vec<u8> {
    let mut packet = b"OpusHead".to_vec();
    packet.extend_from_slice(&[1, 2, 0x38, 0x01]);
    packet.extend_from_slice(&48_000u32.to_le_bytes());
    packet.extend_from_slice(&[0, 0, 0]);
    packet
}

fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let bits = chunk.iter().fold(0u32, |acc, &byte| (acc << 8) | byte as u32)
            << (8 * (3 - chunk.len()));
        for index in 0..4 {
            match index <= chunk.len() {
                true => out.push(ALPHABET[(bits >> (18 - 6 * index) & 63) as usize] as char),
                false => out.push('='),
            }
        }
    }
    out
}

/// An OpusTags packet of a title and a front cover of `art` bytes.
fn opus_tags(art: usize) -> Vec<u8> {
    let mut block = 3u32.to_be_bytes().to_vec();
    block.extend_from_slice(&10u32.to_be_bytes());
    block.extend_from_slice(b"image/jpeg");
    block.extend_from_slice(&0u32.to_be_bytes());
    block.extend_from_slice(&[0u8; 16]);
    block.extend_from_slice(&(art as u32).to_be_bytes());
    block.extend((0..art).map(|index| index as u8));
    let picture = format!("METADATA_BLOCK_PICTURE={}", base64(&block));
    let entries = ["TITLE=large art", picture.as_str()];
    let mut packet = b"OpusTags".to_vec();
    packet.extend_from_slice(&6u32.to_le_bytes());
    packet.extend_from_slice(b"vendor");
    packet.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for entry in entries {
        packet.extend_from_slice(&(entry.len() as u32).to_le_bytes());
        packet.extend_from_slice(entry.as_bytes());
    }
    packet
}

/// An audio packet of `len` bytes, the TOC and then bytes counting up from `seed`.
fn audio(len: usize, seed: u8) -> Vec<u8> {
    let mut packet = vec![TOC];
    packet.extend((1..len).map(|index| (index as u8).wrapping_add(seed)));
    packet
}

/// `packets` as an Ogg Opus stream, each packet ending its page, the last on the eos page.
fn ogg(packets: &[Vec<u8>]) -> Vec<u8> {
    let mut writer = OggWriter::new(SERIAL);
    let mut out = Vec::new();
    let mut granule = 0;
    for (index, packet) in packets.iter().enumerate() {
        if index >= 2 {
            granule += 960;
        }
        writer.write_packet(&mut out, packet, granule).expect("write");
        if index + 1 < packets.len() {
            writer.flush(&mut out);
        }
    }
    writer.finish(&mut out);
    out
}

fn demuxer() -> Harness {
    Harness::with_pool_config(OggDemux::new(), PoolConfig::heap(SLOT, SLOTS))
}

fn taken(buf: &Buffer) -> (Vec<u8>, BufferFlags) {
    (buf.memory.data().to_vec(), buf.flags)
}

/// Every buffer `file` demuxes to, each taken out as it comes so the pool never runs dry.
fn demux(file: &[u8]) -> Vec<(Vec<u8>, BufferFlags)> {
    let mut harness = demuxer();
    let mut got = Vec::new();
    for chunk in file.chunks(CHUNK) {
        let input = harness.alloc(chunk);
        harness.push(input).expect("push");
        while let Some(buf) = harness.pull(OggDemux::OUT) {
            got.push(taken(&buf));
        }
    }
    got.extend(harness.eos().expect("eos").iter().map(taken));
    got
}

fn flags_of(packets: &[Vec<u8>], heads: usize) -> Vec<BufferFlags> {
    let flag = |index: usize| match index < heads {
        true => BufferFlags::HEADER,
        false => BufferFlags::empty(),
    };
    (0..packets.len()).map(flag).collect()
}

#[derive(Default)]
struct Tags {
    title: Option<String>,
    picture: Option<(String, usize)>,
}

impl TagSink for Tags {
    fn text(&mut self, key: &str, value: &str) {
        if key == "TITLE" {
            self.title = Some(value.to_string());
        }
    }

    fn picture(&mut self, mime: &str, data: &[u8]) {
        self.picture = Some((mime.to_string(), data.len()));
    }
}

/// Cover art in OpusTags past the pool budget. The header was dropped and the stream went on.
#[test]
fn a_comment_header_past_the_budget_goes_out_whole_and_the_track_starts() {
    let art = BUDGET;
    let mut packets = vec![opus_head(), opus_tags(art)];
    packets.extend((0..20).map(|seed| audio(120, seed)));
    assert!(packets[1].len() > BUDGET);
    let got = demux(&ogg(&packets));
    let bytes: Vec<&[u8]> = got.iter().map(|(data, _)| data.as_slice()).collect();
    let want: Vec<&[u8]> = packets.iter().map(Vec::as_slice).collect();
    assert_eq!(bytes.len(), want.len(), "every packet out");
    assert!(bytes == want, "the packets out whole and in order");
    let flags: Vec<BufferFlags> = got.iter().map(|(_, flags)| *flags).collect();
    assert_eq!(flags, flags_of(&packets, 2));
    let mut tags = Tags::default();
    assert!(parse_opus_tags(&got[1].0, &Arena::default(), &mut tags));
    assert_eq!(tags.title.as_deref(), Some("large art"));
    assert_eq!(tags.picture, Some(("image/jpeg".to_string(), art)));
}

/// An audio packet past the budget between small ones.
#[test]
fn an_audio_packet_past_the_budget_mid_stream_goes_out_whole_in_order() {
    let mut packets = vec![opus_head(), opus_tags(16)];
    packets.extend((0..5).map(|seed| audio(200, seed)));
    packets.push(audio(LARGE, 77));
    packets.extend((5..10).map(|seed| audio(200, seed)));
    let got = demux(&ogg(&packets));
    let bytes: Vec<&[u8]> = got.iter().map(|(data, _)| data.as_slice()).collect();
    let want: Vec<&[u8]> = packets.iter().map(Vec::as_slice).collect();
    assert_eq!(bytes.len(), want.len(), "every packet out");
    assert!(bytes == want, "the packets out whole and in order");
    let flags: Vec<BufferFlags> = got.iter().map(|(_, flags)| *flags).collect();
    assert_eq!(flags, flags_of(&packets, 2));
}

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static SINK_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &BYTES }];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &BYTES }];

const fn desc(
    name: &'static str,
    sinks: &'static [PadDesc],
    srcs: &'static [PadDesc],
    sched: SchedHint,
) -> ElementDesc {
    ElementDesc {
        name,
        sinks,
        srcs,
        props: &[],
        sched,
        inputs: if sinks.is_empty() { InputPolicy::None } else { InputPolicy::Any },
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    }
}

static FEED: ElementDesc = desc("feed", &[], &SRC_PADS, SchedHint::Active);
static COUNT: ElementDesc = desc("count", &SINK_PADS, &SRC_PADS, SchedHint::Passive);
static HOLD: ElementDesc = desc("hold", &SINK_PADS, &[], SchedHint::Active);

/// Pushes the file in `FEED_CHUNK` buffers, each holding several packets past the budget.
struct Feed {
    data: Vec<u8>,
    pos: usize,
}

impl Element for Feed {
    fn desc(&self) -> &'static ElementDesc {
        &FEED
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.pos >= self.data.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else {
            return Ok(Flow::Ok);
        };
        let len = FEED_CHUNK.min(buf.memory.capacity()).min(self.data.len() - self.pos);
        buf.memory.as_mut_full()[..len].copy_from_slice(&self.data[self.pos..self.pos + len]);
        buf.memory.set_len(len);
        ctx.out(SrcPad(0)).push(buf);
        self.pos += len;
        Ok(Flow::Ok)
    }
}

#[derive(Default)]
struct Seen {
    /// Buffers past the budget the demuxer put out.
    large: usize,
    /// The most of them in one batch.
    most_in_a_batch: usize,
    /// What the consumer took, in order.
    got: Vec<Vec<u8>>,
}

type Shared = Arc<Mutex<Seen>>;

/// In the demuxer's group, so each call takes the one batch a pass of the demuxer put out.
struct Count(Shared);

impl Element for Count {
    fn desc(&self) -> &'static ElementDesc {
        &COUNT
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut large = 0;
        while let Some(buf) = inputs.pop() {
            large += usize::from(buf.memory.len() > BUDGET);
            ctx.out(SrcPad(0)).push(buf);
        }
        let mut seen = self.0.lock().unwrap();
        seen.large += large;
        seen.most_in_a_batch = seen.most_in_a_batch.max(large);
        Ok(Flow::Ok)
    }
}

/// A consumer that keeps every buffer it takes, or takes nothing.
struct Hold {
    seen: Shared,
    takes: bool,
    kept: Vec<Buffer>,
}

impl Element for Hold {
    fn desc(&self) -> &'static ElementDesc {
        &HOLD
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while self.takes
            && let Some(buf) = inputs.pop()
        {
            self.seen.lock().unwrap().got.push(buf.memory.data().to_vec());
            self.kept.push(buf);
        }
        Ok(Flow::Ok)
    }
}

/// The passes `packets` run through feed, demuxer, count and a consumer that holds what it takes,
/// at most `passes`, the clock never moved.
fn run(packets: &[Vec<u8>], takes: bool, passes: usize) -> (Seen, Vec<Option<Outcome>>) {
    let clock = MockClock::starting_at(Timestamp::from_secs(1));
    let mut pipeline = Pipeline::with(DebugSpec::default(), false, Arc::new(clock.clone()));
    let seen = Shared::default();
    let feed = pipeline.add(Feed { data: ogg(packets), pos: 0 });
    let demux = pipeline.add(OggDemux::new());
    let count = pipeline.add(Count(Arc::clone(&seen)));
    let hold = pipeline.add(Hold { seen: Arc::clone(&seen), takes, kept: Vec::new() });
    pipeline.set_element_pool(feed, FEED_CHUNK, 4);
    pipeline.set_element_pool_bytes(demux, SLOT, SLOTS, BUDGET as u64);
    pipeline.link(feed.src(SrcPad(0)), demux.sink(OggDemux::IN)).expect("feed ! oggdemux");
    pipeline.link(demux.src(OggDemux::OUT), count.sink(SinkPad(0))).expect("oggdemux ! count");
    pipeline.link(count.src(SrcPad(0)), hold.sink(SinkPad(0))).expect("count ! hold");
    let mut stepped = pipeline.step(Arc::new(clock.clone())).expect("step");
    let start = clock.now();
    for _ in 0..passes {
        stepped.service();
        let ready: Vec<usize> = (0..stepped.groups()).filter(|g| stepped.ready(*g)).collect();
        for group in &ready {
            stepped.pass(*group).expect("pass");
        }
        if ready.is_empty() {
            break;
        }
    }
    assert_eq!(clock.now(), start, "the clock never moved");
    let outcomes = (0..stepped.groups()).map(|group| stepped.outcome(group)).collect();
    let seen = std::mem::take(&mut *seen.lock().unwrap());
    (seen, outcomes)
}

/// A consumer that keeps every buffer, the first past the budget among them. The second past it
/// and the small packet after still come out in order, with no wake and no clock moved.
#[test]
fn a_consumer_holding_a_packet_past_the_budget_holds_nothing_back() {
    let packets = vec![opus_head(), opus_tags(16), audio(LARGE, 1), audio(LARGE, 2), audio(100, 3)];
    let (seen, outcomes) = run(&packets, true, 10_000);
    assert!(seen.got == packets, "{:?}", seen.got.iter().map(Vec::len).collect::<Vec<_>>());
    assert!(outcomes.iter().all(|outcome| *outcome == Some(Outcome::Exit)), "{outcomes:?}");
    assert_eq!((seen.large, seen.most_in_a_batch), (2, 1), "one past the budget a batch");
}

/// A run of packets past the budget and a consumer that takes nothing. The demuxer's group
/// rests on room with at most 8 rows in the consumer's input, 4 batches on the ring and one
/// staged out, one such packet a batch.
#[test]
fn packets_past_the_budget_out_to_a_consumer_taking_nothing_rest_on_room() {
    const RUN: usize = 24;
    const MOST: usize = 8 + 4 + 1;
    let mut packets = vec![opus_head(), opus_tags(16)];
    packets.extend((0..RUN).map(|seed| audio(LARGE, seed as u8)));
    let (seen, outcomes) = run(&packets, false, 2_000);
    assert!(seen.got.is_empty());
    assert_eq!(seen.most_in_a_batch, 1, "one past the budget a batch");
    assert!((1..=MOST).contains(&seen.large), "{} out past the budget", seen.large);
    assert!(matches!(outcomes[0], Some(Outcome::Blocked { .. })), "{outcomes:?}");
}
