//! The seek index from `keyframes` and grown without it, and seeks to an index byte and to
//! a byte inside a tag, which a resync reads on from.

#![cfg(feature = "flv_demux")]
#![allow(clippy::disallowed_methods)] // test fixtures

#[path = "common/flv/mod.rs"]
mod common;

use std::sync::{Arc, Mutex};

use common::{MS, Packet, PieceSrc, RecSink, Recorded, fixture, of, packets, run};
use profluens_containers::flv::FlvDemux;
use profluens_core::buffer::{Buffer, BufferFlags};
use profluens_core::clock::MockClock;
use profluens_core::command::ALL;
use profluens_core::ctx::SeekTarget;
use profluens_core::event::Event;
use profluens_core::harness::Harness;
use profluens_core::id::{ElementId, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::{Index, Pipeline, SeekMode, SeekPlan};
use profluens_core::sched::Stepped;
use profluens_core::time::Timestamp;
use profluens_sim::corrupt::harness::Shim;

#[test]
fn keyframes_metadata_is_the_index() {
    let data = fixture("h264_aac");
    let out = run(&data, &data, 4096);
    let index = out.index.expect("published at preroll");
    assert!(index.complete && index.grouped);
    assert_eq!((index.stream, index.file_len), (Some(0), Some(data.len() as u64)));
    assert_eq!(index.duration.nanos(), Some(4_133_000_000), "as onMetaData states");
    let keys: Vec<(u64, u64)> = of(&packets("h264_aac"), 0)
        .iter()
        .filter(|p| p.key)
        .map(|p| (p.dts as u64 * MS, p.pos))
        .collect();
    assert_eq!(keys.len(), 4);
    let got: Vec<(u64, u64)> = index.entries.iter().map(|e| (e.time_ns, e.byte)).collect();
    assert_eq!(got, keys, "the keyframes ffprobe lists, at their decode times");
}

/// `data` with its audio and video tags again behind it, `ms` later, so its `keyframes` list
/// and duration cover the first half only.
fn twice(data: &[u8], ms: u32) -> Vec<u8> {
    let mut out = data.to_vec();
    for (at, kind) in common::tags(data) {
        if kind == 18 {
            continue;
        }
        let size = data[at + 1..at + 4].iter().fold(0usize, |n, b| n << 8 | usize::from(*b));
        let mut tag = data[at..at + 15 + size].to_vec();
        let ts = u32::from_be_bytes([tag[7], tag[4], tag[5], tag[6]]) + ms;
        let b = ts.to_be_bytes();
        (tag[4], tag[5], tag[6], tag[7]) = (b[1], b[2], b[3], b[0]);
        out.extend_from_slice(&tag);
    }
    out
}

/// A `keyframes` list that stops well short of the end of the file is no complete index, and
/// the keyframes read past its end are added to it.
#[test]
fn keyframes_metadata_short_of_the_end_grows_on() {
    let data = twice(&fixture("h264_aac"), 4133);
    let out = run(&data, &data, 4096);
    let index = out.index.expect("published");
    assert!(!index.complete, "the list stops at half the file");
    let keys: Vec<u64> = index.entries.iter().map(|e| e.time_ns).collect();
    let want: Vec<u64> = [0, 1000, 2000, 3000].iter().map(|ms| ms * MS).collect();
    let more: Vec<u64> = want.iter().map(|t| t + 4133 * MS).collect();
    assert_eq!(keys, [want, more].concat(), "the listed four, then the four read, decode times");
    assert!(index.entries.windows(2).all(|w| w[0].byte < w[1].byte));
}

#[test]
fn without_keyframes_the_index_grows_from_what_is_read() {
    let data = fixture("h264_mp3");
    let out = run(&data, &data, 4096);
    let index = out.index.expect("published at the end");
    assert!(!index.complete && index.grouped);
    assert_eq!(index.stream, Some(0));
    let keys: Vec<(u64, u64)> = of(&packets("h264_mp3"), 0)
        .iter()
        .filter(|p| p.key)
        .map(|p| (p.pts as u64 * MS, p.pos))
        .collect();
    let got: Vec<(u64, u64)> = index.entries.iter().map(|e| (e.time_ns, e.byte)).collect();
    assert_eq!(got, keys);

    let out = run(&fixture("aac"), &fixture("aac"), 4096);
    let index = out.index.expect("published");
    assert!(!index.grouped && !index.entries.is_empty());
    assert!(index.entries.windows(2).all(|w| w[1].time_ns - w[0].time_ns >= 1_000_000_000));
}

struct Play {
    pipeline: Pipeline,
    run: Stepped,
    demux: ElementId,
    rec: Arc<Mutex<Recorded>>,
}

/// The video of `data`, pushed.
fn play(data: &[u8]) -> Play {
    let clock = Arc::new(MockClock::starting_at(Timestamp::from_secs(1)));
    let mut p = Pipeline::with(DebugSpec::default(), false, clock.clone());
    p.set_pool(1 << 16, 16);
    let src = p.add(PieceSrc { data: data.to_vec(), chunk: 4096, at: 0 });
    let demux = p.add(FlvDemux::new(data.to_vec()).with_len(data.len() as u64));
    p.link(src.src(PieceSrc::OUT), demux.sink(FlvDemux::IN)).expect("src to demux");
    p.set_select_all(false);
    p.preroll().expect("preroll");
    let pad = p.select(demux, 0).expect("the video");
    let rec = Arc::new(Mutex::new(Recorded::default()));
    let sink = p.add(RecSink { rec: Arc::clone(&rec) });
    p.link(demux.src(pad), sink.sink(RecSink::IN)).expect("pad to sink");
    let run = p.step(clock).expect("step");
    Play { pipeline: p, run, demux, rec }
}

/// One pass of each group that is ready, false when none was.
fn pass(run: &mut Stepped) -> bool {
    run.service();
    let ready: Vec<usize> = (0..run.groups()).filter(|g| run.ready(*g)).collect();
    for group in &ready {
        run.pass(*group).expect("pass");
    }
    !ready.is_empty()
}

/// `data` pushed, seeked to each byte of `to` once 8 pictures more are out and played to the end,
/// the index then.
fn index_behind(data: &[u8], to: &[u64]) -> Index {
    let Play { pipeline: p, mut run, demux, rec } = play(data);
    let control = p.control();
    let (mut to, mut out) = (to.iter(), 0);
    loop {
        let units = rec.lock().unwrap().units.len();
        if units >= out + 8
            && let Some(&byte) = to.next()
        {
            control.seek_bytes(Timestamp(0), &[(ALL, byte, Timestamp(0))]).expect("seek");
            out = units;
        }
        if !pass(&mut run) {
            break;
        }
    }
    assert_eq!(to.len(), 0, "every seek was made");
    run.finish().expect("finish");
    Index::clone(&p.index(demux).expect("published"))
}

/// A seek leaves the stretch it skipped unread, in a grown index and past the end of a list,
/// until a later one reads it.
#[test]
fn the_stretch_a_seek_skipped_is_unread_until_it_is_read() {
    let copies = |name: &str, ms: u32| (0..3).fold(fixture(name), |data, n| twice(&data, ms << n));
    for (name, ms) in [("h264_mp3", 2100), ("h264_aac", 4133)] {
        let data = copies(name, ms);
        let whole = index_behind(&data, &[]);
        assert_eq!(whole.unread, [], "{name}");
        let len = data.len() as u64;
        let (far, near) = (len * 3 / 4, len * 3 / 8);

        let index = index_behind(&data, &[far]);
        let landed = index.entries.partition_point(|e| e.byte < far);
        let (before, first) = (index.entries[landed - 1], index.entries[landed]);
        assert!(first.time_ns - before.time_ns > 5_000 * MS, "{name} {before:?} {first:?}");
        assert_eq!(index.unread, [first.time_ns], "{name}");
        assert!(!index.complete, "{name}");
        assert_eq!(index.keyframe(Timestamp(first.time_ns - 2_000 * MS)), None, "{name}");

        let index = index_behind(&data, &[far, near]);
        let first = whole.entries[whole.entries.partition_point(|e| e.byte < near)];
        assert_eq!(index.unread, [first.time_ns], "{name}");
        let read = |index: &Index| index.entries.iter().filter(|e| e.byte >= near).count();
        assert_eq!(read(&index), read(&whole), "{name}");

        // The last stretch skipped by a byte and read again has no keyframe to add.
        let [.., last, end] = whole.entries[..] else { panic!("{name}") };
        let index = index_behind(&data, &[last.byte, last.byte + 1, last.byte]);
        assert_eq!(index.unread, [last.time_ns], "{name}");
        assert_eq!(index.entries.last(), Some(&end), "{name}");
    }
}

/// A capture never finished says neither its keyframes nor its duration.
#[test]
fn a_seek_back_in_a_film_of_unknown_length_starts_at_the_keyframe_read_before_it() {
    let mut data = (0..3).fold(fixture("h264_mp3"), |data, n| twice(&data, 2100 << n));
    let name = b"duration";
    let at = data.windows(name.len()).position(|w| w == name).expect("onMetaData states one");
    data[at..at + name.len()].copy_from_slice(b"untitled");
    for (to_ms, starts_ms) in [(25, 25), (1_500, 1_025), (4_000, 3_125)] {
        let mut film = play(&data);
        let video = |film: &Play| -> Vec<Unit> { film.rec.lock().unwrap().frames() };
        while !video(&film).last().is_some_and(|unit| unit.0 > Some((to_ms + 300) * MS)) {
            assert!(pass(&mut film.run), "the run ends ahead of {to_ms} ms");
        }
        let (control, before) = (film.pipeline.control(), video(&film).len());
        let plan = control.seek_when_ready(Timestamp(to_ms * MS), SeekMode::Accurate);
        assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "{plan:?} to {to_ms} ms");
        while pass(&mut film.run) {}
        let after = video(&film)
            .into_iter()
            .skip(before)
            .find(|unit| unit.2 & BufferFlags::KEYFRAME.0 != 0);
        assert_eq!(after.and_then(|unit| unit.0), Some(starts_ms * MS), "to {to_ms} ms");
    }
}

type Unit = (Option<u64>, usize, u32);

fn units(buffers: &[Buffer]) -> Vec<Unit> {
    buffers.iter().map(|b| (b.pts.nanos(), b.memory.len(), b.flags.0)).collect()
}

fn harness(data: &[u8]) -> Harness {
    let shim = Shim { inner: FlvDemux::new(data.to_vec()).with_len(data.len() as u64) };
    let mut h = Harness::with_pool(shim, 1 << 16, 256);
    h.start().expect("start");
    h
}

fn feed(h: &mut Harness, data: &[u8], out: &mut Vec<Unit>) {
    for piece in data.chunks(4096) {
        let buf = h.alloc(piece);
        h.push(buf).expect("push");
        out.extend(units(&h.drain_outputs()));
    }
}

fn reference(data: &[u8]) -> Vec<Unit> {
    let mut h = harness(data);
    let mut out = Vec::new();
    feed(&mut h, data, &mut out);
    out.extend(units(&h.eos().expect("eos")));
    out
}

/// Seeks to `to_byte` after reading a third of the file, what comes out behind it.
fn seek(data: &[u8], to_byte: u64) -> Vec<Unit> {
    let mut h = harness(data);
    let mut before = Vec::new();
    feed(&mut h, &data[..data.len() / 3], &mut before);
    assert!(!before.is_empty());
    h.seek(to_byte, Timestamp(0)).expect("seek");
    let mut after = Vec::new();
    feed(&mut h, &data[to_byte as usize..], &mut after);
    after.extend(units(&h.eos().expect("eos")));
    after
}

/// The video frames of `got`, known by stamp and length, and whether the first is a keyframe.
fn video_of(got: &[Unit], rows: &[Packet]) -> Vec<Unit> {
    let video = of(rows, 0);
    let is_video = |u: &Unit| video.iter().any(|p| (Some(p.pts as u64 * MS), p.size) == (u.0, u.1));
    got.iter().copied().filter(|u| u.2 & BufferFlags::HEADER.0 == 0 && is_video(u)).collect()
}

#[test]
fn a_seek_to_an_index_byte_starts_at_that_keyframe() {
    let data = fixture("h264_aac");
    let rows = packets("h264_aac");
    let whole = reference(&data);
    let key = of(&rows, 0).into_iter().filter(|p| p.key).nth(2).expect("a third keyframe");
    let after = seek(&data, key.pos);
    for u in after.iter().filter(|u| u.2 & BufferFlags::HEADER.0 == 0) {
        assert!(whole.contains(u), "{u:?} is not as read from the start");
    }
    let video = video_of(&after, &rows);
    assert_eq!(video[0].0, Some(key.pts as u64 * MS));
    assert!(video[0].2 & BufferFlags::KEYFRAME.0 != 0);
    let left = of(&rows, 0).iter().filter(|p| p.pos >= key.pos).count();
    assert_eq!(video.len(), left, "every frame from the keyframe on");
    assert!(after[0].2 & BufferFlags::HEADER.0 != 0, "the configuration is sent again");
}

#[test]
fn a_seek_into_the_middle_of_a_tag_scans_for_the_next_keyframe() {
    for name in ["h264_aac", "h264_mp3", "hevc_aac"] {
        let data = fixture(name);
        let rows = packets(name);
        let whole = reference(&data);
        let to = data.len() as u64 / 2 + 37;
        let after = seek(&data, to);
        assert!(!after.is_empty(), "{name}");
        for u in after.iter().filter(|u| u.2 & BufferFlags::HEADER.0 == 0) {
            assert!(whole.contains(u), "{name} {u:?} is not as read from the start");
        }
        let video = video_of(&after, &rows);
        let key = of(&rows, 0).into_iter().find(|p| p.key && p.pos >= to).expect("a keyframe");
        assert_eq!(video[0].0, Some(key.pts as u64 * MS), "{name}");
        assert!(video[0].2 & BufferFlags::KEYFRAME.0 != 0, "{name}");
        let left = of(&rows, 0).iter().filter(|p| p.pos >= key.pos).count();
        assert_eq!(video.len(), left, "{name}");
        let sound = of(&rows, 1).iter().filter(|p| p.pos > to).count();
        let frames = after.iter().filter(|u| u.2 & BufferFlags::HEADER.0 == 0).count();
        assert_eq!(frames - video.len(), sound, "{name} the sound from the next tag");
    }
}

type Sent = (Option<u64>, Vec<u8>, u32);

/// Two recordings joined, one second each of one keyframe and one AAC frame behind their own
/// records, and where the frames of each start.
fn joined() -> (Vec<u8>, [u64; 2]) {
    use profluens_codec_parsers::fixture::{IDR, PPS, PPS_NEXT, SPS, avcc, prefixed};
    let mut data = b"FLV\x01\x05\0\0\0\x09\0\0\0\0".to_vec();
    let mut tag = |kind: u8, ms: u32, body: &[&[u8]]| {
        let (at, body) = (data.len() as u64, body.concat());
        let size = (body.len() as u32).to_be_bytes();
        let time = ms.to_be_bytes();
        data.extend([kind, size[1], size[2], size[3], time[1], time[2], time[3], time[0], 0, 0, 0]);
        data.extend_from_slice(&body);
        data.extend((body.len() as u32 + 11).to_be_bytes());
        at
    };
    let recordings: [(u32, u8, [u8; 4], [u8; 2]); 2] =
        [(0, 4, PPS, [0x12, 0x10]), (1000, 2, PPS_NEXT, [0x11, 0x90])];
    let frames = recordings.map(|(ms, length_size, pps, config)| {
        tag(9, ms, &[&[0x17, 0, 0, 0, 0], &avcc(length_size, &[&SPS], &[&pps])]);
        tag(8, ms, &[&[0xaf, 0], &config]);
        let at = tag(9, ms, &[&[0x17, 1, 0, 0, 0], &prefixed(length_size, &[&IDR])]);
        tag(8, ms, &[&[0xaf, 1], &[0x21, ms as u8, 0x49]]);
        at
    });
    (data, frames)
}

fn read_on(h: &mut Harness, data: &[u8]) -> Vec<Sent> {
    let buf = h.alloc(data);
    h.push(buf).expect("push");
    let sent = |b: &Buffer| (b.pts.nanos(), b.memory.data().to_vec(), b.flags.0);
    h.drain_outputs().iter().map(sent).collect()
}

#[test]
fn a_seek_over_a_change_of_records_takes_those_in_force_at_its_target() {
    let (data, [first, second]) = joined();
    let mut h = harness(&data);
    let whole = read_on(&mut h, &data);
    assert_eq!(whole.len(), 8, "a head and a frame of each stream, twice");
    assert_ne!(whole[0].1, whole[4].1);

    h.seek(first, Timestamp(0)).expect("seek back");
    assert_eq!(read_on(&mut h, &data[first as usize..]), whole);
    h.seek(first, Timestamp(0)).expect("seek back");
    h.seek(second, Timestamp(1000 * MS)).expect("seek on, nothing read in between");
    assert_eq!(read_on(&mut h, &data[second as usize..]), whole[4..]);
}

#[test]
fn a_track_that_joins_takes_the_records_in_force_where_it_reads_on() {
    let (data, [first, _]) = joined();
    let mut h = harness(&data);
    let whole = read_on(&mut h, &data);
    let restart = SeekTarget { to_byte: first, at: Timestamp(0) };
    let joins = Event::SrcLinked { pad: SrcPad(0), on: true, restart: Some(restart) };
    h.push_event(joins).expect("joins");

    let video: Vec<Sent> = whole.chunks(4).flat_map(|of| of[..2].to_vec()).collect();
    assert_eq!(read_on(&mut h, &data[first as usize..]), video, "the sound went out before");
}

/// Without duration or file length, a metadata keyframe list cannot be marked complete.
#[test]
fn unknown_duration_and_length_leave_a_keyframe_list_open() {
    let mut data = twice(&fixture("h264_aac"), 4133);
    let field = b"duration";
    let offset = data.windows(field.len()).position(|window| window == field).expect("duration");
    data[offset..offset + field.len()].copy_from_slice(b"untitled");

    let out = common::run_with(&data, FlvDemux::new(data.to_vec()), 4096);
    let index = out.index.expect("published index");
    assert!(!index.complete);

    let keys: Vec<u64> = index.entries.iter().map(|entry| entry.time_ns).collect();
    let first: Vec<u64> = [0, 1000, 2000, 3000].iter().map(|ms| ms * MS).collect();
    let second: Vec<u64> = first.iter().map(|time| time + 4133 * MS).collect();
    assert_eq!(keys, [first, second].concat());
}

/// An empty keyframe tag must not clear `need_key` or release following delta frames.
#[test]
fn empty_keyframe_tag_keeps_need_key() {
    let mut data = b"FLV\x01\x01\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
    let empty_key = [0x17u8, 0x01, 0, 0, 0];
    let delta = [0x27u8, 0x01, 0, 0, 0, 0, 0, 0, 1, 0x41];
    let key = [0x17u8, 0x01, 0, 0, 0, 0, 0, 0, 1, 0x65];
    for (ts_ms, body) in [
        (0u32, &empty_key[..]),
        (40, &delta[..]),
        (80, &key[..]),
        (120, &delta[..]),
    ] {
        data.push(9);
        let size = body.len() as u32;
        data.extend_from_slice(&size.to_be_bytes()[1..]);
        data.extend_from_slice(&ts_ms.to_be_bytes()[1..]);
        data.push((ts_ms >> 24) as u8);
        data.extend_from_slice(&[0, 0, 0]);
        data.extend_from_slice(body);
        data.extend_from_slice(&((11 + body.len()) as u32).to_be_bytes());
    }

    let out = run(&data, &data, 4096);
    let (_, _, rec) = out
        .streams
        .into_iter()
        .find(|(_, family, _)| *family == "h264/annexb")
        .expect("H.264 track");
    let got: Vec<(Option<u64>, bool)> = rec
        .frames()
        .into_iter()
        .map(|(pts, _, flags)| (pts, flags & BufferFlags::KEYFRAME.0 != 0))
        .collect();
    assert_eq!(got, vec![(Some(80 * MS), true), (Some(120 * MS), false)]);
}
