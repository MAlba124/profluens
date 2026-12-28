#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
#![allow(clippy::disallowed_methods)]

use std::sync::{Arc, Mutex};

use profluens_containers::mkv::ebml::{self, id};
use profluens_containers::mkv::{MatroskaWriter, MkvDemux, TrackConfig};
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::memory::Memory;
use profluens_core::pull::Ask;
use profluens_video::side::FrameMeta;

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &BYTES }];
static SRC: ElementDesc = ElementDesc {
    name: "readsrc",
    sinks: &[],
    srcs: &SRC_PADS,
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::None,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};
static ANY: [OfferDesc; 1] = [OfferDesc::wildcard()];
static KEEP_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &ANY }];
static KEEP: ElementDesc = ElementDesc {
    name: "keep",
    sinks: &KEEP_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

const POOL_SLOT: usize = 128 << 10;
const POOL_SLOTS: u32 = 1024;
const DEMUX_BYTES: u64 = 64 << 20;
const START_CODE: [u8; 4] = [0, 0, 0, 1];

struct ReadSrc {
    data: Arc<Vec<u8>>,
}

impl Element for ReadSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        ctx.offer_ranges(SrcPad(0));
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(SrcPad(0)) {
            let from = (offset as usize).min(self.data.len());
            let to = (from + len as usize).min(self.data.len());
            buf.memory.as_mut_full()[..to - from].copy_from_slice(&self.data[from..to]);
            buf.memory.set_len(to - from);
            ctx.serve(SrcPad(0), tag, buf);
        }
        Ok(if ctx.asks_over(SrcPad(0)) { Flow::Eos } else { Flow::Ok })
    }
}

#[derive(Default)]
struct Kept {
    frames: Vec<Vec<u8>>,
    peaks: Vec<Option<u32>>,
    held: Vec<Memory>,
}

/// Keeps what each frame held, and the frames themselves when told to.
struct Keep(Arc<Mutex<Kept>>, bool);

impl Element for Keep {
    fn desc(&self) -> &'static ElementDesc {
        &KEEP
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            if buf.flags.contains(BufferFlags::HEADER) {
                continue;
            }
            let meta = FrameMeta::read(buf.memory.side()).expect("valid side data");
            let peak = meta.hdr10plus().map(|hdr| hdr.expect("parses").windows[0].maxscl[0]);
            let mut kept = self.0.lock().unwrap();
            kept.frames.push(buf.memory.data().to_vec());
            kept.peaks.push(peak);
            if self.1 {
                kept.held.push(buf.memory);
            }
        }
        Ok(Flow::Ok)
    }
}

fn header(file: &[u8]) -> Vec<u8> {
    file[..file.windows(4).position(|w| w == id::CLUSTER).expect("a Cluster")].to_vec()
}

fn demux_pulled(file: Vec<u8>, slots: u32, budget: u64) -> Kept {
    demux_kept(file, slots, budget, false)
}

fn demux_kept(file: Vec<u8>, slots: u32, budget: u64, hold: bool) -> Kept {
    let head = header(&file);
    let mut pipeline = profluens_reactor::pipeline();
    let src = pipeline.add(ReadSrc { data: Arc::new(file) });
    let demux = pipeline.add(MkvDemux::new(head));
    pipeline.link(src.src(SrcPad(0)), demux.sink(MkvDemux::IN)).expect("src ! demux");
    pipeline.set_element_pool_bytes(demux, POOL_SLOT, slots, budget);
    let pads = pipeline.preroll().expect("preroll").srcs;
    assert_eq!(pads.len(), 1, "one track");
    let kept = Arc::new(Mutex::new(Kept::default()));
    let sink = pipeline.add(Keep(Arc::clone(&kept), hold));
    pipeline.link(pads[0].element.src(pads[0].pad), sink.sink(SinkPad(0))).expect("pad ! keep");
    pipeline.run().expect("run");
    drop(pipeline);
    Arc::try_unwrap(kept).ok().expect("one owner").into_inner().unwrap()
}

fn avcc(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut cfg = vec![1, 0x42, 0x00, 0x0A, 0xFF, 0xE1];
    cfg.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    cfg.extend_from_slice(sps);
    cfg.push(1);
    cfg.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    cfg.extend_from_slice(pps);
    cfg
}

fn hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut cfg = vec![1u8];
    cfg.extend_from_slice(&[0u8; 20]);
    cfg.push(0xFC | 0x03);
    cfg.push(3);
    for (nal_type, nal) in [(32u8, vps), (33, sps), (34, pps)] {
        cfg.push(nal_type);
        cfg.extend_from_slice(&1u16.to_be_bytes());
        cfg.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        cfg.extend_from_slice(nal);
    }
    cfg
}

fn length_prefixed(nals: &[Vec<u8>]) -> Vec<u8> {
    let mut block = Vec::new();
    for nal in nals {
        block.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        block.extend_from_slice(nal);
    }
    block
}

fn annex_b(nals: &[Vec<u8>]) -> Vec<u8> {
    let mut stream = Vec::new();
    for nal in nals.iter().filter(|nal| !nal.is_empty()) {
        stream.extend_from_slice(&START_CODE);
        stream.extend_from_slice(nal);
    }
    stream
}

fn nal(nal_header: &[u8], len: usize, seed: u32) -> Vec<u8> {
    let mut state = seed.wrapping_add(1);
    let mut body = nal_header.to_vec();
    body.extend((nal_header.len()..len.max(nal_header.len())).map(|_| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        ((state >> 24) as u8).max(1)
    }));
    body
}

fn access_units(sizes: &[usize], key: &[u8], delta: &[u8], empty_at: usize) -> Vec<Vec<Vec<u8>>> {
    sizes
        .iter()
        .enumerate()
        .map(|(index, &size)| {
            let picture = if index == 0 { key } else { delta };
            let seed = index as u32 * 3;
            let mut nals = vec![
                nal(picture, size / 3, seed),
                nal(picture, size / 3, seed + 1),
                nal(picture, size - 2 * (size / 3), seed + 2),
            ];
            if index == empty_at {
                nals.insert(1, Vec::new());
            }
            nals
        })
        .collect()
}

fn written(track: TrackConfig, units: &[Vec<Vec<u8>>]) -> Vec<u8> {
    let mut writer = MatroskaWriter::new(vec![track]);
    let mut file = Vec::new();
    writer.write_header(&mut file).expect("header");
    for (index, nals) in units.iter().enumerate() {
        let block = length_prefixed(nals);
        writer
            .write_frame(&mut file, 1, index as u64 * 40_000_000, &block, index == 0)
            .expect("frame");
    }
    writer.finalize(&mut file);
    file
}

fn assert_annex_b(kept: &Kept, units: &[Vec<Vec<u8>>]) {
    assert_eq!(kept.frames.len(), units.len(), "every frame out");
    for (index, (got, nals)) in kept.frames.iter().zip(units).enumerate() {
        let want = annex_b(nals);
        assert!(got == &want, "frame {index} of {} bytes came out as {}", want.len(), got.len());
    }
}

const SIZES: [usize; 14] = [
    100,
    40_000,
    300,
    700_000,
    5_000,
    3 << 20,
    200,
    9 << 20,
    1_000,
    1_500_000,
    50,
    250_000,
    400_000,
    320_000,
];

#[test]
fn pulled_hevc_frames_come_out_as_annex_b_byte_for_byte() {
    let (vps, sps, pps) = ([0x40, 0x01, 0x0C, 0x01], [0x42, 0x01, 0x01, 0x02], [0x44, 0x01, 0xC0]);
    let units = access_units(&SIZES, &[0x26, 0x01], &[0x02, 0x01], 4);
    let track = TrackConfig::video(1, "V_MPEGH/ISO/HEVC", hvcc(&vps, &sps, &pps), 640, 360);
    assert_annex_b(&demux_pulled(written(track, &units), POOL_SLOTS, DEMUX_BYTES), &units);
}

#[test]
fn pulled_avc_frames_come_out_as_annex_b_byte_for_byte() {
    let (sps, pps) = ([0x67, 0x42, 0x00, 0x0A, 0x11, 0x22], [0x68, 0xCE, 0x3C, 0x80]);
    let units = access_units(&SIZES, &[0x65], &[0x41], 2);
    let track = TrackConfig::video(1, "V_MPEG4/ISO/AVC", avcc(&sps, &pps), 320, 240);
    assert_annex_b(&demux_pulled(written(track, &units), POOL_SLOTS, DEMUX_BYTES), &units);
}

/// Of frames that need no rewrite the large ones share the slot of their window, a small one has
/// a slot of its own and keeps no window.
#[test]
fn large_frames_as_stored_are_views_of_their_window_and_small_ones_copies() {
    let blocks: Vec<Vec<u8>> =
        (0..60u32).map(|at| nal(&[], if at % 3 == 1 { 300 } else { 20_000 }, at)).collect();
    let mut writer = MatroskaWriter::new(vec![TrackConfig::video(1, "V_VP9", vec![], 640, 360)]);
    let mut file = Vec::new();
    writer.write_header(&mut file).expect("header");
    for (at, block) in blocks.iter().enumerate() {
        writer.write_frame(&mut file, 1, at as u64 * 40_000_000, block, at == 0).expect("frame");
    }
    writer.finalize(&mut file);
    let kept = demux_kept(file, POOL_SLOTS, DEMUX_BYTES, true);
    assert!(kept.frames == blocks, "every frame out as stored");
    let slots: Vec<_> = kept.held.iter().map(|memory| memory.slot_id().expect("pooled")).collect();
    let beside = |at: usize| slots.iter().filter(|slot| **slot == slots[at]).count() - 1;
    let shared = (0..blocks.len()).filter(|at| beside(*at) > 0).count();
    assert!(shared >= 20, "{shared} of 40 large frames share a window");
    assert!((0..blocks.len()).filter(|at| at % 3 == 1).all(|at| beside(at) == 0));
}

fn master(out: &mut Vec<u8>, element_id: &[u8], fill: impl FnOnce(&mut Vec<u8>)) {
    let mut body = Vec::new();
    fill(&mut body);
    ebml::write_binary(out, element_id, &body);
}

fn hdr10plus(maxscl: u32) -> Vec<u8> {
    let mut message = vec![0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04];
    message
        .extend(profluens_video::hdr10plus::sample_payload([maxscl, maxscl / 2, maxscl / 4], 400));
    message
}

fn hevc_with_additions(units: &[Vec<Vec<u8>>]) -> Vec<u8> {
    let (vps, sps, pps) = ([0x40, 0x01, 0x0C, 0x01], [0x42, 0x01, 0x01, 0x02], [0x44, 0x01, 0xC0]);
    let mut segment = Vec::new();
    master(&mut segment, id::INFO, |info| ebml::write_uint(info, id::TIMESTAMP_SCALE, 1_000_000));
    master(&mut segment, id::TRACKS, |tracks| {
        master(tracks, id::TRACK_ENTRY, |entry| {
            ebml::write_uint(entry, id::TRACK_NUMBER, 1);
            ebml::write_uint(entry, id::TRACK_TYPE, 1);
            ebml::write_string(entry, id::CODEC_ID, "V_MPEGH/ISO/HEVC");
            ebml::write_binary(entry, id::CODEC_PRIVATE, &hvcc(&vps, &sps, &pps));
            master(entry, id::BLOCK_ADDITION_MAPPING, |mapping| {
                ebml::write_uint(mapping, id::BLOCK_ADD_ID_VALUE, 5);
                ebml::write_uint(mapping, id::BLOCK_ADD_ID_TYPE, 4);
            });
            master(entry, id::VIDEO, |video| {
                ebml::write_uint(video, id::PIXEL_WIDTH, 640);
                ebml::write_uint(video, id::PIXEL_HEIGHT, 360);
            });
        });
    });
    master(&mut segment, id::CLUSTER, |cluster| {
        ebml::write_uint(cluster, id::TIMESTAMP, 0);
        for (index, nals) in units.iter().enumerate() {
            master(cluster, id::BLOCK_GROUP, |group| {
                let mut block = vec![0x81];
                block.extend_from_slice(&(index as i16 * 40).to_be_bytes());
                block.push(0);
                block.extend_from_slice(&length_prefixed(nals));
                ebml::write_binary(group, id::BLOCK, &block);
                if index > 0 {
                    ebml::write_binary(group, id::REFERENCE_BLOCK, &[0xD8]);
                }
                if index % 2 == 0 {
                    master(group, id::BLOCK_ADDITIONS, |additions| {
                        master(additions, id::BLOCK_MORE, |more| {
                            ebml::write_uint(more, id::BLOCK_ADD_ID, 5);
                            let peak = 10_000 * (index as u32 + 1);
                            ebml::write_binary(more, id::BLOCK_ADDITIONAL, &hdr10plus(peak));
                        });
                    });
                }
            });
        }
    });
    let mut file = Vec::new();
    master(&mut file, id::EBML, |ebml_head| {
        ebml::write_string(ebml_head, id::DOC_TYPE, "matroska");
    });
    ebml::write_binary(&mut file, id::SEGMENT, &segment);
    file
}

#[test]
fn pulled_hevc_frames_keep_their_hdr10plus_side_data() {
    let units =
        access_units(&[3_000, 20_000, 500, 60_000, 9_000, 1_200], &[0x26, 0x01], &[0x02, 0x01], 3);
    let kept = demux_pulled(hevc_with_additions(&units), POOL_SLOTS, DEMUX_BYTES);
    assert_annex_b(&kept, &units);
    let want: Vec<Option<u32>> = (0..units.len() as u32)
        .map(|index| (index % 2 == 0).then_some(10_000 * (index + 1)))
        .collect();
    assert_eq!(kept.peaks, want, "each frame's addition rides it");
}

#[test]
fn pulled_hevc_frames_parked_on_a_tight_pool_come_out_as_annex_b() {
    let (vps, sps, pps) = ([0x40, 0x01, 0x0C, 0x01], [0x42, 0x01, 0x01, 0x02], [0x44, 0x01, 0xC0]);
    let units = access_units(&SIZES, &[0x26, 0x01], &[0x02, 0x01], 4);
    let track = TrackConfig::video(1, "V_MPEGH/ISO/HEVC", hvcc(&vps, &sps, &pps), 640, 360);
    assert_annex_b(&demux_pulled(written(track, &units), 2, 12 << 20), &units);
}
