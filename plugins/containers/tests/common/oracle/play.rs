//! A file through the demuxer element, pushed and pulled, held to what the reader below it reads.
//! The reader is held to FFmpeg, so what a pad puts out is too.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use profluens_containers::mkv::{self, MatroskaReader, MkvDemux, PTS_NONE, Parsed};
use profluens_containers::mp4::{self, Mp4Demux};
use profluens_containers::retime::Order;
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::fetch::drive_slice;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::pull::Ask;
use profluens_core::time::Timestamp;
use profluens_probe::sniff::head::{MkvHead, MkvHeadAt};
use profluens_probe::{Caps, OpenAt, Want};

use super::{Form, Read, form, goes_back, mp4_reader, read_back, read_on};

/// One buffer, or one packet as the buffer it has to be.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Unit {
    /// None where the file states none.
    pts: Option<u64>,
    key: bool,
    hidden: bool,
    data: Vec<u8>,
}

struct Row {
    pad: usize,
    header: bool,
    unit: Unit,
}

type Rows = Arc<Mutex<Vec<Row>>>;

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static ANY: [OfferDesc; 1] = [OfferDesc::wildcard()];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &BYTES }];
static SINK_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &ANY }];

const fn desc(
    name: &'static str,
    sinks: &'static [PadDesc],
    srcs: &'static [PadDesc],
) -> ElementDesc {
    ElementDesc {
        name,
        sinks,
        srcs,
        props: &[],
        sched: SchedHint::Active,
        inputs: if sinks.is_empty() { InputPolicy::None } else { InputPolicy::Any },
        latency: LatencyDesc::NONE,
        make_default: None,
        io: false,
        couplings: &[],
    }
}

static SRC: ElementDesc = desc("filesrc", &[], &SRC_PADS);
static SINK: ElementDesc = desc("keep", &SINK_PADS, &[]);
const OUT: SrcPad = SrcPad(0);
const CHUNK: usize = 16 << 10;
/// The most of a head, what a player opens with.
const HEAD_MAX: u64 = 64 << 20;

struct FileSrc {
    file: Arc<[u8]>,
    pull: bool,
    at: usize,
}

impl Element for FileSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.pull {
            ctx.offer_ranges(OUT);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if ctx.pulled(OUT) {
            while let Some(Ask { offset, len, tag, mut buf }) = ctx.next_ask(OUT) {
                let from = (offset as usize).min(self.file.len());
                let to = (from + len as usize).min(self.file.len());
                buf.memory.as_mut_full()[..to - from].copy_from_slice(&self.file[from..to]);
                buf.memory.set_len(to - from);
                ctx.serve(OUT, tag, buf);
            }
            return Ok(if ctx.asks_over(OUT) { Flow::Eos } else { Flow::Ok });
        }
        if self.at == self.file.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else { return Ok(Flow::Ok) };
        let size = CHUNK.min(buf.memory.capacity()).min(self.file.len() - self.at);
        buf.memory.as_mut_full()[..size].copy_from_slice(&self.file[self.at..self.at + size]);
        buf.memory.set_len(size);
        ctx.out(OUT).push(buf);
        self.at += size;
        Ok(Flow::Ok)
    }
}

struct Keep {
    pad: usize,
    rows: Rows,
}

impl Element for Keep {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        while let Some(buf) = inputs.pop() {
            let unit = Unit {
                pts: (buf.pts != Timestamp::NONE).then_some(buf.pts.0),
                key: buf.flags.contains(BufferFlags::KEYFRAME),
                hidden: buf.flags.contains(BufferFlags::DECODE_ONLY),
                data: buf.memory.data().to_vec(),
            };
            let header = buf.flags.contains(BufferFlags::HEADER);
            self.rows.lock().unwrap().push(Row { pad: self.pad, header, unit });
        }
        Ok(Flow::Ok)
    }
}

/// Plays `file` with the pad `only` linked, all of them without one.
fn run(file: &[u8], tracks: usize, pull: bool, only: Option<usize>) -> Result<Vec<Row>, String> {
    let mut pipeline = profluens_reactor::pipeline();
    let src = pipeline.add(FileSrc { file: Arc::from(file), pull, at: 0 });
    let demux = match form(file) {
        Form::Mkv => {
            let MkvHead { head, behind, .. } = mkv_head(file)?;
            let parsed = Parsed::of_parts(&head, &behind).map_err(|error| format!("{error:?}"))?;
            pipeline.add(MkvDemux::with_parsed(Arc::new(parsed)).with_len(file.len() as u64))
        }
        Form::Mp4 => pipeline.add(Mp4Demux::resolved(mp4_reader(file)?)),
    };
    pipeline.link(src.src(OUT), demux.sink(SinkPad(0))).map_err(|error| format!("{error:?}"))?;
    pipeline.set_element_pool_bytes(demux, 256 << 10, 512, 128 << 20);
    let pads = pipeline.preroll().map_err(|error| format!("{error:?}"))?.srcs;
    if pads.len() != tracks {
        return Err(format!("{} pads for {tracks} tracks", pads.len()));
    }
    let rows = Rows::default();
    for (pad, added) in pads.iter().enumerate().filter(|(pad, _)| only.is_none_or(|o| o == *pad)) {
        let sink = pipeline.add(Keep { pad, rows: Arc::clone(&rows) });
        pipeline
            .link(added.element.src(added.pad), sink.sink(SinkPad(0)))
            .map_err(|error| format!("{error:?}"))?;
    }
    pipeline.run().map_err(|error| format!("{error:?}"))?;
    drop(pipeline);
    let rows = std::mem::take(&mut *rows.lock().unwrap());
    Ok(rows)
}

/// The head as the player reads it, by the sizes of its elements. A SeekHead may name Clusters, so
/// their ID alone finds none.
pub fn mkv_head(file: &[u8]) -> Result<MkvHead, String> {
    let mut machine = MkvHeadAt::new(HEAD_MAX).with_len(file.len() as u64);
    drive_slice(&mut machine, file).map_err(|error| error.to_string())
}

/// The rate of a track that states none, by its frames as the player reads it.
pub fn told_rate(file: &[u8], number: u64) -> Result<u32, String> {
    let mut open = OpenAt::new(file.len() as u64, Want::TRACKS, Caps::default());
    let opened = drive_slice(&mut open, file).map_err(|error| error.to_string())?;
    Ok(opened.tracks.iter().find(|track| u64::from(track.id) == number).map_or(0, |t| t.rate))
}

struct Line {
    family: String,
    text: bool,
    /// Its blocks or samples have the times of decode order and leave with those the pictures show
    /// at.
    retimed: bool,
    units: Vec<Unit>,
}

fn read(file: &[u8], pull: bool) -> Result<Vec<Line>, String> {
    match form(file) {
        Form::Mkv => read_mkv(file),
        Form::Mp4 => read_mp4(file, pull),
    }
}

fn read_mkv(file: &[u8]) -> Result<Vec<Line>, String> {
    let mut reader = MatroskaReader::new();
    reader.push(file).and_then(|()| reader.finish()).map_err(|error| format!("{error:?}"))?;
    let line = |track: &mkv::Track| Line {
        family: mkv::track_family(track).to_owned(),
        text: track.codec_id.starts_with("S_"),
        retimed: track.codec_id == "V_MS/VFW/FOURCC"
            && Order::of(mkv::track_family(track)).is_some(),
        units: Vec::new(),
    };
    let mut lines: Vec<Line> = reader.tracks().iter().map(line).collect();
    let numbers: Vec<u64> = reader.tracks().iter().map(|track| track.track_number).collect();
    while let Some(frame) = reader.next_frame() {
        let Some(at) = numbers.iter().position(|number| *number == frame.track_number) else {
            continue;
        };
        // a picture from before zero stands on past it, raw sound from there is cut
        let early = frame.early && !mkv::is_video_family(&lines[at].family);
        if early && matches!(&lines[at].family[..], "pcm" | "audio/raw") {
            continue;
        }
        lines[at].units.push(Unit {
            pts: (frame.pts_ns != PTS_NONE).then_some(frame.pts_ns),
            key: frame.keyframe,
            hidden: early,
            data: frame.data.to_vec(),
        });
    }
    Ok(lines)
}

fn read_mp4(file: &[u8], pull: bool) -> Result<Vec<Line>, String> {
    let mut reader = mp4_reader(file)?;
    let line = |track: &mp4::Track| Line {
        family: track.family().to_owned(),
        text: track.family().starts_with("subtitle/"),
        retimed: track.decode_timed,
        units: Vec::new(),
    };
    let mut lines: Vec<Line> = reader.tracks().iter().map(line).collect();
    let tables = reader.tables();
    let mut keep = |sample: &Read<'_>| {
        lines[sample.track].units.push(Unit {
            pts: Some(tables.tracks()[sample.track].stamp_ns(sample.pts)),
            key: sample.sync,
            hidden: sample.hidden,
            data: sample.data.to_vec(),
        });
    };
    match pull && goes_back(&reader) {
        true => read_back(&mut reader, file, &mut keep),
        // what an element makes of an error is told by its own run
        false => drop(read_on(&mut reader, file, file.len(), &mut keep)),
    }
    Ok(lines)
}

/// The NAL units of an access unit stored behind lengths of `width` octets, None when they do
/// not fill it.
fn stored(mut unit: &[u8], width: usize) -> Option<Vec<&[u8]>> {
    let mut nals = Vec::new();
    while !unit.is_empty() {
        let (length, rest) = unit.split_at_checked(width)?;
        let length = length.iter().fold(0usize, |sum, octet| sum << 8 | usize::from(*octet));
        let (nal, rest) = rest.split_at_checked(length)?;
        nals.push(nal);
        unit = rest;
    }
    Some(nals)
}

/// The NAL units of an Annex B unit (H.264 B.1), trailing zeros dropped.
fn annexb(unit: &[u8]) -> Vec<&[u8]> {
    let codes: Vec<usize> =
        (0..unit.len().saturating_sub(2)).filter(|at| unit[*at..*at + 3] == [0, 0, 1]).collect();
    let ends = codes.iter().skip(1).copied().chain([unit.len()]);
    codes.iter().zip(ends).map(|(from, to)| trimmed(&unit[from + 3..to])).collect()
}

/// What a NAL unit holds ahead of a start code in it.
fn ahead(nal: &[u8]) -> &[u8] {
    trimmed(&nal[..nal.windows(3).position(|at| at == [0, 0, 1]).unwrap_or(nal.len())])
}

fn trimmed(nal: &[u8]) -> &[u8] {
    &nal[..nal.iter().rposition(|octet| *octet != 0).map_or(0, |last| last + 1)]
}

/// The units of a picture in its Annex B form, parameter sets the element puts ahead of them
/// aside.
fn same_nals(sent: &[u8], held: &[u8]) -> bool {
    let sent = annexb(sent);
    [4, 3, 2, 1].into_iter().filter_map(|width| stored(held, width)).any(|nals| {
        // one that holds a start code of its own reads as two in Annex B
        let nals: Vec<&[u8]> = nals
            .into_iter()
            .flat_map(|nal| std::iter::once(ahead(nal)).chain(annexb(nal)))
            .filter(|nal| !nal.is_empty())
            .collect();
        sent.len() >= nals.len() && sent[sent.len() - nals.len()..] == nals[..]
    })
}

fn same_data(family: &str, sent: &[u8], held: &[u8]) -> bool {
    match family {
        "h264/annexb" | "h265/annexb" | "h266/annexb" => sent == held || same_nals(sent, held),
        // swapped to the host's order, widened from 8 bits or doubles made floats
        "pcm" | "audio/raw" => {
            let (one, other) = (sent.len().max(held.len()), sent.len().min(held.len()));
            one.is_multiple_of(other.max(1))
        }
        // reframed to our own text forms
        family if family.starts_with("subtitle/") => true,
        _ => sent == held,
    }
}

/// The first picture of a pad whose stamp is not at its place in FFmpeg's order. One its decoder
/// did not show is left out.
fn misplaced(path: &Path, pad: usize, sent: &[Unit]) -> Result<Option<String>, String> {
    let (packets, frames) = super::shown_order(path, pad)?;
    if packets.len() != sent.len() {
        return Ok(Some(format!("pad {pad} sent {} of {} packets", sent.len(), packets.len())));
    }
    if frames.is_empty() {
        return Ok(Some(format!("pad {pad} has no picture for FFmpeg")));
    }
    let shown: HashSet<i64> = frames.iter().copied().collect();
    let pictures = sent.iter().zip(&packets).filter(|(_, at)| shown.contains(at));
    let mut ours: Vec<(Option<u64>, i64)> = pictures.map(|(unit, at)| (unit.pts, *at)).collect();
    ours.sort_by_key(|picture| picture.0);
    let mut theirs = frames;
    theirs.dedup();
    let other = ours.iter().zip(&theirs).position(|(one, other)| one.1 != *other);
    Ok(other.map(|nth| format!("pad {pad} shows another picture at place {nth}, {:?}", ours[nth])))
}

/// The most octets an MPEG-4 VOP not coded has, which no element puts out.
pub const NOT_CODED: usize = 16;

/// Whether `sent` is all that `held` has in its order, less the blocks of a VOP not coded.
fn unpacked(sent: &[Unit], held: &[&Unit]) -> bool {
    let sent: Vec<u8> = sent.iter().flat_map(|unit| unit.data.iter().copied()).collect();
    let mut rest = &sent[..];
    for unit in held {
        match rest.strip_prefix(&unit.data[..]) {
            Some(behind) => rest = behind,
            None if unit.data.len() <= NOT_CODED => {}
            None => return false,
        }
    }
    rest.is_empty()
}

/// Where a play differs from the reader, one line each.
pub fn diffs(path: &Path, file: &[u8]) -> Result<Vec<String>, String> {
    let kept = [read(file, false)?, read(file, true)?];
    let mut out = Vec::new();
    // text is read by itself too, a player loads the lines of one track so
    let texts = kept[1].iter().enumerate().filter(|(_, line)| line.text);
    let alone = texts.map(|(pad, _)| ("pulled alone", true, Some(pad)));
    for (how, pull, only) in
        [("pushed", false, None), ("pulled", true, None)].into_iter().chain(alone)
    {
        let lines = &kept[usize::from(pull)];
        let rows = run(file, lines.len(), pull, only).map_err(|error| format!("{how} {error}"))?;
        for (pad, line) in
            lines.iter().enumerate().filter(|(pad, _)| only.is_none_or(|o| o == *pad))
        {
            let of = |row: &&Row| row.pad == pad && !row.header;
            let mut sent: Vec<Unit> = rows.iter().filter(of).map(|row| row.unit.clone()).collect();
            if line.retimed {
                // the times are the blocks', the order FFmpeg's decoder shows them in
                if line.family != "mpeg4/asp" {
                    out.extend(misplaced(path, pad, &sent)?.map(|why| format!("{how} {why}")));
                }
                let mut times: Vec<Option<u64>> = sent.iter().map(|unit| unit.pts).collect();
                times.sort_unstable();
                sent.iter_mut().zip(times).for_each(|(unit, pts)| unit.pts = pts);
            }
            // an element puts out no empty buffer, nor a tx3g sample that clears the text
            let clears = |unit: &Unit| unit.data == [0, 0] && line.family.starts_with("subtitle/");
            let holds = |unit: &&Unit| !unit.data.is_empty() && !clears(unit);
            let held: Vec<&Unit> = line.units.iter().filter(holds).collect();
            if line.retimed && line.family == "mpeg4/asp" {
                // packed B-frames leave a unit each, the placeholders behind them do not
                if !unpacked(&sent, &held) {
                    out.push(format!("{how} pad {pad} lost or changed a picture"));
                }
                continue;
            }
            if sent.len() != held.len() {
                out.push(format!("{how} pad {pad} sent {} of {}", sent.len(), held.len()));
            }
            let pairs = || sent.iter().zip(&held).enumerate();
            let show = |unit: &Unit| (unit.pts, unit.key, unit.hidden, unit.data.len());
            let head = |unit: &Unit| (unit.pts, unit.key, unit.hidden);
            if let Some((at, (one, other))) = pairs().find(|(_, (a, b))| head(a) != head(b)) {
                let (one, other) = (show(one), show(other));
                out.push(format!("{how} pad {pad} buffer {at} is {one:?} of {other:?}"));
            }
            let other =
                |(one, other): (&Unit, &&Unit)| !same_data(&line.family, &one.data, &other.data);
            if let Some((at, (one, held))) = pairs().find(|(_, (a, b))| other((a, b))) {
                let sizes = (one.data.len(), held.data.len());
                out.push(format!("{how} pad {pad} payload {at}, {sizes:?} {}", line.family));
            }
        }
    }
    Ok(out)
}
