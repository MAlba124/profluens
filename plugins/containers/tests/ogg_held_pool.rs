//! The packets `oggmuxn` queues keep their upstream's slots. A pool smaller than its wait for the
//! other pad sent nothing more and the run hung. Stepped on a mock clock, a hang shows at once.

#![cfg(all(feature = "ogg_demux", feature = "ogg_mux"))]
// Test fixtures allocate freely.
#![allow(clippy::disallowed_methods)]

use std::sync::{Arc, Mutex};

use profluens_containers::ogg::{GRANULE_NONE, OggMuxN, PageHeader, demux_all, header_flags};
use profluens_core::batch::Inputs;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::pipeline::Pipeline;
use profluens_core::time::Timestamp;

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static TWO_PADS: [PadDesc; 2] =
    [PadDesc { name: "src_0", offers: &BYTES }, PadDesc { name: "src_1", offers: &BYTES }];
static ONE_PAD: [PadDesc; 1] = [PadDesc { name: "sink", offers: &BYTES }];

const fn desc(
    name: &'static str,
    sinks: &'static [PadDesc],
    srcs: &'static [PadDesc],
    inputs: InputPolicy,
) -> ElementDesc {
    ElementDesc {
        name,
        sinks,
        srcs,
        props: &[],
        sched: SchedHint::Active,
        inputs,
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    }
}

static DEMUX: ElementDesc = desc("pusheddemux", &[], &TWO_PADS, InputPolicy::None);
static COLLECT: ElementDesc = desc("collect", &ONE_PAD, &[], InputPolicy::Any);

/// Sends `script` one packet a pass, both pads on its one pool. A dry pool wakes it only when a
/// slot comes back.
struct Demux {
    script: Vec<(u32, Vec<u8>)>,
    at: usize,
}

impl Element for Demux {
    fn desc(&self) -> &'static ElementDesc {
        &DEMUX
    }
    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        let Some((pad, packet)) = self.script.get(self.at) else { return Ok(Flow::Eos) };
        let Some(mut buf) = ctx.try_alloc_sized(packet.len()).expect("within the budget") else {
            return Ok(Flow::Ok);
        };
        buf.memory.as_mut_full()[..packet.len()].copy_from_slice(packet);
        buf.memory.set_len(packet.len());
        ctx.out(SrcPad(*pad)).push(buf);
        self.at += 1;
        Ok(Flow::Ok)
    }
}

struct Collect(Arc<Mutex<Vec<u8>>>);

impl Element for Collect {
    fn desc(&self) -> &'static ElementDesc {
        &COLLECT
    }
    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut file = self.0.lock().unwrap();
        while let Some(buf) = inputs.pop() {
            file.extend_from_slice(buf.memory.data());
        }
        Ok(Flow::Ok)
    }
}

/// Two Opus tracks of `count` packets of 20 ms and `len` bytes, stored `chunk` of a track at a
/// time.
fn script(count: usize, chunk: usize, len: usize) -> Vec<(u32, Vec<u8>)> {
    let head = b"OpusHead\x01\x02\x00\x00\x80\xbb\x00\x00\x00\x00\x00";
    let tags = b"OpusTags\x00\x00\x00\x00\x00\x00\x00\x00";
    let mut all: Vec<(u32, Vec<u8>)> =
        [0, 1].iter().flat_map(|pad| [(*pad, head.to_vec()), (*pad, tags.to_vec())]).collect();
    for from in (0..count).step_by(chunk) {
        for pad in 0..2u32 {
            all.extend((from..count.min(from + chunk)).map(|index| {
                // config 1, one 20 ms frame
                let mut packet = vec![index as u8; len];
                packet[..4].copy_from_slice(&[8, pad as u8, index as u8, (index >> 8) as u8]);
                (pad, packet)
            }));
        }
    }
    all
}

/// The file `script` is muxed to with a pool of `slots`, `None` when the run hangs.
/// `downstream_first` lets the mux look after each packet, else the demuxer runs until it blocks.
fn muxed(script: &[(u32, Vec<u8>)], slots: u32, downstream_first: bool) -> Option<Vec<u8>> {
    let file = Arc::new(Mutex::new(Vec::new()));
    let mut pipeline = Pipeline::new();
    let demux = pipeline.add(Demux { script: script.to_vec(), at: 0 });
    let mux = pipeline.add(OggMuxN::new());
    let sink = pipeline.add(Collect(Arc::clone(&file)));
    pipeline.set_element_pool(demux, 8192, slots);
    for pad in 0..2 {
        pipeline.link(demux.src(SrcPad(pad)), mux.sink(SinkPad(pad))).expect("demux -> mux");
    }
    pipeline.link(mux.src(OggMuxN::OUT), sink.sink(SinkPad(0))).expect("mux -> sink");
    let clock = MockClock::new();
    let mut run = pipeline.step(Arc::new(clock.clone())).expect("step");
    for _ in 0..100_000 {
        run.service();
        if run.running().is_empty() {
            run.finish().expect("the run ends clean");
            return Some(file.lock().unwrap().clone());
        }
        let mut ready = (0..run.groups()).filter(|group| run.ready(*group));
        let next = if downstream_first { ready.next_back() } else { ready.next() };
        if let Some(group) = next {
            run.pass(group).expect("pass");
        } else {
            let due = run.next_deadline()?;
            clock.advance(Timestamp(due.0.saturating_sub(clock.now().0).max(1)));
        }
    }
    None
}

struct Page {
    serial: u32,
    flags: u8,
    /// `None` where no packet ends.
    end_ns: Option<u64>,
}

/// Every page of `file`, each stream's sequence numbers checked.
fn pages(file: &[u8]) -> Vec<Page> {
    let (mut at, mut all) = (0, Vec::<Page>::new());
    while at < file.len() {
        let page = PageHeader::parse(&file[at..]).expect("a page with a good crc");
        let before = all.iter().filter(|other| other.serial == page.serial()).count();
        assert_eq!(page.sequence() as usize, before, "a page lost or out of order");
        let granule = page.granule_position();
        all.push(Page {
            serial: page.serial(),
            flags: page.header_type(),
            end_ns: (granule != GRANULE_NONE).then(|| granule * 1_000_000 / 48),
        });
        at += page.len();
    }
    all
}

/// `file` holds every packet of `script` in order, in pages in time order, each stream opened and
/// ended once.
fn check(file: &[u8], script: &[(u32, Vec<u8>)], what: &str) {
    let (pages, packets) = (pages(file), demux_all(file));
    let ends: Vec<u64> = pages.iter().filter_map(|page| page.end_ns).collect();
    assert!(ends.is_sorted(), "{what}: pages out of order, {ends:?}");
    let serials = [pages[0].serial, pages[1].serial];
    assert_ne!(serials[0], serials[1], "{what}");
    for (pad, serial) in serials.into_iter().enumerate() {
        let sent = script.iter().filter(|(to, _)| *to == pad as u32).map(|(_, packet)| packet);
        let read = packets.iter().filter(|packet| packet.serial == serial);
        assert!(sent.eq(read.map(|packet| &packet.data)), "{what}: other packets of pad {pad}");
        let own = || pages.iter().filter(|page| page.serial == serial);
        let opened = own().filter(|page| page.flags & header_flags::BOS != 0).count();
        let ended = own().filter(|page| page.flags & header_flags::EOS != 0).count();
        assert_eq!((opened, ended), (1, 1), "{what}");
        assert_ne!(own().next_back().unwrap().flags & header_flags::EOS, 0, "{what}");
    }
}

/// Slots no script here runs short of.
const ROOMY: u32 = 1024;

#[test]
fn a_pool_smaller_than_the_wait_gives_the_same_file() {
    // 8000 byte packets fill a page each 160 ms, 4 byte ones have one page each 500 ms. The last
    // page is not the empty one, which reads as a packet.
    for len in [4, 8000] {
        let script = script(135, 40, len);
        let roomy = muxed(&script, ROOMY, true).expect("a roomy run ends");
        check(&roomy, &script, "roomy");
        for slots in [1, 2, 3, 4, 7, 8, 16, 24, 32, 40, 48, 64] {
            for downstream_first in [true, false] {
                let what = format!("{len} bytes, {slots} slots, {downstream_first}");
                let Some(file) = muxed(&script, slots, downstream_first) else {
                    panic!("{what}: the run hangs");
                };
                assert!(file == roomy, "{what}: another file");
            }
        }
    }
}

/// The byte budget runs out before the slots do, each packet spans pages. Stored a packet a track
/// at a time nothing waits, and the file is the same.
#[test]
fn a_pool_short_of_bytes_keeps_continued_packets() {
    let script = script(90, 45, 200_000);
    let file = muxed(&script, 64, true).expect("the run ends");
    let even = muxed(&self::script(90, 1, 200_000), 64, true).expect("an even run ends");
    assert!(file == even, "another file");
    assert_eq!(demux_all(&file).len(), script.len());
    let continued = |page: &&Page| page.flags & header_flags::CONTINUED != 0;
    assert!(pages(&file).iter().filter(continued).count() >= 180 * 3);
}

/// Past `HELD_BUFS` or `LEAD_NS` the wait ends as before, a small pool then loses no packet.
#[test]
fn a_lead_past_the_bounds_ends_on_a_small_pool() {
    let script = script(400, 200, 100);
    for slots in [1, 8, 32] {
        let file = muxed(&script, slots, true).unwrap_or_else(|| panic!("{slots} slots hang"));
        assert_eq!(demux_all(&file).len(), script.len(), "{slots} slots");
    }
}

/// What the mux holds says nothing of the packet asked for next. One of 6 MB fits the budget and
/// not what the 4 MB held of the other pad leave of it, with slots and bytes to spare for one
/// more of those.
#[test]
fn a_large_packet_behind_small_ones_is_let_in() {
    let mut script = script(40, 40, 100_000);
    let first_of_the_other = script.len() - 40;
    script[first_of_the_other].1.resize(6_000_000, 7);
    let roomy = muxed(&script, 4 * ROOMY, true).expect("a roomy run ends");
    assert!(demux_all(&roomy).iter().any(|packet| packet.data.len() == 6_000_000));
    for downstream_first in [true, false] {
        let file = muxed(&script, ROOMY, downstream_first).expect("the run ends");
        assert!(file == roomy, "another file");
    }
}
