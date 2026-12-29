//! Tracks of old files that name their codec by a profile, a WAVEFORMATEX or a fourcc play as
//! the same stream does under its own CodecID.

#![cfg(all(feature = "mkv_demux", feature = "mkv_mux"))]
// Test code, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

use profluens_containers::mkv::ebml::id;
use profluens_containers::mkv::{
    Frame, MatroskaReader, MatroskaWriter, MkvDemux, Reframer, Track, TrackConfig,
};
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::format::OfferDesc;
use profluens_core::id::{SinkPad, SrcPad};
use profluens_core::pipeline::Pipeline;
use profluens_libav::{
    LibavAudioDec, LibavH264Dec, LibavH265Dec, LibavMpeg2Dec, LibavMpeg4Dec, LibavVp8Dec,
};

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

static SRC: ElementDesc = desc("bytesrc", &[], &SRC_PADS);
static SINK: ElementDesc = desc("recordsink", &SINK_PADS, &[]);
const IN: SinkPad = SinkPad(0);
const OUT: SrcPad = SrcPad(0);

struct ByteSrc {
    file: Vec<u8>,
    at: usize,
}

impl Element for ByteSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if self.at >= self.file.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buf) = ctx.try_alloc() else { return Ok(Flow::Ok) };
        let len = buf.memory.capacity().min(self.file.len() - self.at);
        buf.memory.as_mut_full()[..len].copy_from_slice(&self.file[self.at..self.at + len]);
        buf.memory.set_len(len);
        ctx.out(OUT).push(buf);
        self.at += len;
        Ok(Flow::Ok)
    }
}

/// What a pad put out, its family, its head and its frames.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Played {
    family: String,
    head: Vec<u8>,
    frames: Vec<Vec<u8>>,
}

impl Played {
    fn bytes(&self) -> usize {
        self.frames.iter().map(Vec::len).sum()
    }
}

struct RecordSink(Arc<Mutex<Played>>);

impl Element for RecordSink {
    fn desc(&self) -> &'static ElementDesc {
        &SINK
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut played = self.0.lock().unwrap();
        if let Some(format) = ctx.negotiated_sink(IN) {
            played.family = ctx.family_name(format.family).unwrap_or_default().to_owned();
        }
        while let Some(buf) = inputs.pop() {
            let data = buf.memory.data();
            match buf.flags.contains(BufferFlags::HEADER) {
                true => played.head.extend_from_slice(data),
                false => played.frames.push(data.to_vec()),
            }
        }
        Ok(Flow::Ok)
    }
}

/// The one track of `file` through the demuxer, and through `decoder` behind it.
fn play(file: &[u8], decoder: Option<Box<dyn Element>>) -> Played {
    let cluster = file.windows(4).position(|octets| octets == id::CLUSTER).expect("a Cluster");
    let mut pipeline = Pipeline::new();
    let src = pipeline.add(ByteSrc { file: file.to_vec(), at: 0 });
    let demux = pipeline.add(MkvDemux::new(file[..cluster].to_vec()));
    pipeline.link(src.src(OUT), demux.sink(MkvDemux::IN)).expect("the source links");
    let pad = pipeline.preroll().expect("prerolls").srcs.remove(0);
    let mut from = pad.element.src(pad.pad);
    if let Some(decoder) = decoder {
        let decoder = pipeline.add_boxed(decoder);
        pipeline.link(from, decoder.sink(IN)).expect("the decoder takes the family");
        from = decoder.src(OUT);
    }
    let played = Arc::new(Mutex::new(Played::default()));
    let sink = pipeline.add(RecordSink(Arc::clone(&played)));
    pipeline.link(from, sink.sink(IN)).expect("the sink links");
    pipeline.run().expect("runs to its end");
    std::mem::take(&mut *played.lock().unwrap())
}

fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("mkv_other_names");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn ffmpeg(args: &[&str]) -> Option<Vec<u8>> {
    let run = Command::new("ffmpeg")
        .env_remove("LD_LIBRARY_PATH")
        .args(["-v", "error", "-y"])
        .args(args)
        .output();
    match run {
        Ok(out) if out.status.success() => Some(out.stdout),
        _ => {
            eprintln!("skipped: ffmpeg {args:?}");
            None
        }
    }
}

/// The track and frames of what ffmpeg makes of `args`, and the file.
fn made(name: &str, args: &str) -> Option<(Track, Vec<Frame>, Vec<u8>)> {
    let path = scratch(name);
    let mut args: Vec<&str> = args.split(' ').collect();
    args.push(path.to_str().unwrap());
    ffmpeg(&args)?;
    let file = std::fs::read(&path).unwrap();
    let mut reader = MatroskaReader::new();
    reader.push(&file).expect("a clean file");
    let frames = std::iter::from_fn(|| reader.next_frame()).collect();
    Some((reader.tracks()[0].clone(), frames, file))
}

const TONE: &str = "-f lavfi -i sine=frequency=440:sample_rate=48000:d=0.5 -ac 2";
const PICTURES: &str = "-f lavfi -i testsrc2=size=96x64:rate=25:d=0.6 -pix_fmt yuv420p";

/// The frames of `track` in a file that names it `codec_id` with `head` as its CodecPrivate.
fn renamed(track: &Track, frames: &[Frame], codec_id: &str, head: Vec<u8>) -> Vec<u8> {
    let mut config = match track.pixel_width {
        0 => TrackConfig::audio(
            1,
            codec_id,
            head,
            track.sampling_frequency,
            track.channels,
            track.bit_depth,
        ),
        width => TrackConfig::video(1, codec_id, head, width, track.pixel_height),
    };
    config.codec_delay_ns = track.codec_delay_ns;
    let mut writer = MatroskaWriter::new(vec![config]);
    let mut file = Vec::new();
    writer.write_header(&mut file).unwrap();
    for frame in frames {
        writer.write_frame(&mut file, 1, frame.pts_ns, &frame.data, frame.keyframe).unwrap();
    }
    writer.finalize(&mut file);
    file
}

/// A WAVEFORMATEX with `extra` behind its `cbSize`.
fn wave(tag: u16, track: &Track, bits: u16, extra: &[u8]) -> Vec<u8> {
    let align = track.channels as u16 * bits / 8;
    let mut head = [tag, track.channels as u16].map(u16::to_le_bytes).concat();
    let rate = track.sampling_frequency as u32;
    head.extend([rate, rate * u32::from(align)].map(u32::to_le_bytes).concat());
    head.extend([align, bits, extra.len() as u16].map(u16::to_le_bytes).concat());
    head.extend(extra);
    head
}

fn bitmap(tag: &[u8; 4], extra: &[u8]) -> Vec<u8> {
    let mut head = [40 + extra.len() as u32, 96, 64, 0x18_0001].map(u32::to_le_bytes).concat();
    head.extend(tag);
    head.extend([0; 20]);
    head.extend(extra);
    head
}

fn sound(name: &str) -> Box<dyn Element> {
    Box::new(match name {
        "aac" => LibavAudioDec::aac(),
        "ac3" => LibavAudioDec::ac3(),
        "dts" => LibavAudioDec::dts(),
        "vorbis" => LibavAudioDec::vorbis(),
        _ => LibavAudioDec::mp3(),
    })
}

/// The octets ffmpeg decodes of `file`, None for a name it does not read.
fn by_ffmpeg(name: &str, file: &[u8], raw: &str) -> Option<usize> {
    let path = scratch(name);
    std::fs::write(&path, file).unwrap();
    let mut args = vec!["-i", path.to_str().unwrap()];
    args.extend(raw.split(' '));
    args.push("-");
    ffmpeg(&args).map(|out| out.len())
}

#[test]
fn sound_named_by_a_profile_or_a_wave_tag_decodes_as_under_its_own_codec_id() {
    type Head = fn(&Track) -> Vec<u8>;
    type Names<'a> = &'a [(&'a str, Head)];
    let none: Head = |_| Vec::new();
    // encoder, decoder, the names and heads of its stream
    let cases: [(&str, &str, Names); 6] = [
        (
            "aac",
            "aac",
            &[
                ("A_AAC/MPEG4/LC", none),
                ("A_AAC/MPEG2/LC", none),
                ("A_AAC", none),
                ("A_MS/ACM", |track| wave(0xFF, track, 16, &track.codec_private)),
                ("A_MS/ACM", |track| wave(0xFF, track, 16, b"")),
            ],
        ),
        ("ac3", "ac3", &[("A_AC3/BSID9", none), ("A_MS/ACM", |track| wave(0x2000, track, 0, b""))]),
        (
            "dca -strict -2",
            "dts",
            &[
                ("A_DTS/LOSSLESS", none),
                ("A_DTS/EXPRESS", none),
                ("A_MS/ACM", |track| wave(0x2001, track, 0, b"")),
            ],
        ),
        ("libmp3lame", "mp3", &[("A_MS/ACM", |track| wave(0x55, track, 0, &[1, 0, 2, 0]))]),
        ("mp2", "mp3", &[("A_MS/ACM", |track| wave(0x50, track, 0, b""))]),
        (
            "libvorbis",
            "vorbis",
            &[("A_MS/ACM", |track| wave(0x566F, track, 16, &track.codec_private))],
        ),
    ];
    for (encoder, family, names) in cases {
        let file = format!("{family}_{}.mka", &encoder[..3]);
        let Some((track, frames, own)) = made(&file, &format!("{TONE} -c:a {encoder}")) else {
            continue;
        };
        // written by the same hand, which states no padding as the file of ffmpeg does
        let same = renamed(&track, &frames, &track.codec_id, track.codec_private.clone());
        let (plain, heard) = (play(&own, None), play(&same, Some(sound(family))));
        assert_eq!(plain.family, family);
        assert!(heard.bytes() >= 20_000, "{encoder} {} octets", heard.bytes());
        for (nth, (codec_id, head)) in names.iter().enumerate() {
            let what = format!("{encoder} as {codec_id}, {nth}");
            let renamed = renamed(&track, &frames, codec_id, head(&track));
            let undecoded = play(&renamed, None);
            assert_eq!(undecoded.family, family, "{what}");
            assert!(undecoded.frames == plain.frames, "{what}");
            let decoded = play(&renamed, Some(sound(family)));
            assert!(decoded.frames.concat() == heard.frames.concat(), "{what} sounds otherwise");
            if let Some(theirs) = by_ffmpeg("renamed.mka", &renamed, "-f f32le") {
                let ours = decoded.bytes();
                // the float decoders give f32, or s16 where the sink takes it first
                assert!([theirs, theirs / 2].contains(&ours), "{what} {ours} of {theirs}");
            }
        }
    }
}

/// The rate behind SBR is twice the core's where the track states none, a decoder told so puts out
/// twice the samples.
#[test]
fn an_sbr_track_with_no_config_decodes_at_twice_its_rate() {
    let core = "-f lavfi -i sine=frequency=440:sample_rate=24000:d=0.5 -ac 2 -c:a aac";
    let Some((track, frames, own)) = made("sbr.mka", core) else { return };
    let single = play(&own, Some(sound("aac"))).bytes();
    let renamed = renamed(&track, &frames, "A_AAC/MPEG4/LC/SBR", Vec::new());
    let doubled = play(&renamed, Some(sound("aac"))).bytes();
    assert!(single > 40_000, "{single}");
    assert_eq!(doubled, 2 * single);
}

#[test]
fn pcm_and_flac_behind_a_wave_tag_play_as_they_are() {
    for (encoder, bits, tag) in [("pcm_s16le", 16, 1), ("pcm_s24le", 24, 1), ("pcm_f32le", 32, 3)] {
        let made = made("pcm.mka", &format!("{TONE} -c:a {encoder}"));
        let Some((track, frames, own)) = made else { return };
        let acm = renamed(&track, &frames, "A_MS/ACM", wave(tag, &track, bits, b""));
        let played = play(&acm, None);
        assert_eq!(played.family, "audio/raw", "{encoder}");
        assert_eq!(played.bytes(), 24_000 * 2 * usize::from(bits) / 8, "{encoder}");
        assert!(played == play(&own, None), "{encoder}");
    }
    let Some((track, frames, own)) = made("flac.mka", &format!("{TONE} -c:a flac")) else { return };
    let acm =
        renamed(&track, &frames, "A_MS/ACM", wave(0xF1AC, &track, 16, &track.codec_private[8..42]));
    let (played, plain) = (play(&acm, None), play(&own, None));
    assert_eq!((played.family.as_str(), played.head.len()), ("flac", 42));
    assert!(played.frames == plain.frames && !plain.frames.is_empty());
}

fn picture(name: &str) -> Box<dyn Element> {
    match name {
        "h264/annexb" => Box::new(LibavH264Dec::new()),
        "h265/annexb" => Box::new(LibavH265Dec::new()),
        "vp8" => Box::new(LibavVp8Dec::new()),
        "mpeg4/asp" => Box::new(LibavMpeg4Dec::new()),
        _ => Box::new(LibavMpeg2Dec::new()),
    }
}

/// H.264 and HEVC behind a fourcc with their record, with Annex B sets, and with nothing, where
/// the first key picture tells how the blocks are framed.
#[test]
fn pictures_named_by_a_fourcc_decode_as_under_their_own_codec_id() {
    let cases: [(&str, &str, &[&[u8; 4]]); 6] = [
        ("libx264 -bf 0 -g 5", "h264/annexb", &[b"H264", b"avc1"]),
        (
            "libx265 -x265-params log-level=none:bframes=0:keyint=5",
            "h265/annexb",
            &[b"HEVC", b"H265"],
        ),
        ("libvpx", "vp8", &[b"VP80"]),
        ("mpeg2video", "mpeg2", &[b"MPG2", b"mpg2"]),
        ("mpeg1video", "mpeg1", &[b"MPG1"]),
        ("mpeg4", "mpeg4/asp", &[b"FMP4", b"M4S2"]),
    ];
    for (encoder, family, tags) in cases {
        let made = made("pictures.mkv", &format!("{PICTURES} -c:v {encoder}"));
        let Some((track, frames, own)) = made else { continue };
        let (plain, shown) = (play(&own, None), play(&own, Some(picture(family))));
        assert_eq!(plain.family, family);
        assert_eq!(shown.frames.len(), 15, "{encoder}");
        for tag in tags {
            let head = bitmap(tag, &track.codec_private);
            let renamed = renamed(&track, &frames, "V_MS/VFW/FOURCC", head);
            let what = format!("{encoder} as {}", String::from_utf8_lossy(*tag));
            let undecoded = play(&renamed, None);
            assert_eq!(undecoded.family, family, "{what}");
            assert!(undecoded.frames == plain.frames, "{what}");
            let decoded = play(&renamed, Some(picture(family)));
            assert!(decoded.frames == shown.frames, "{what} shows {}", decoded.frames.len());
            if *tag != b"HEVC" && *tag != b"H265" {
                let theirs =
                    by_ffmpeg("renamed.mkv", &renamed, "-fps_mode passthrough -f rawvideo");
                assert_eq!(theirs, Some(decoded.bytes()), "{what}");
            }
        }
        if !matches!(family, "h264/annexb" | "h265/annexb") {
            continue;
        }
        // sets in band, as a capture writes them, behind start codes and behind lengths
        let mut in_band = frames.clone();
        let mut annex_b = Vec::new();
        for frame in &mut in_band {
            Reframer::Nal { length_size: 4 }.reframe_into(&frame.data, &mut annex_b).unwrap();
            let sets = if frame.keyframe { &plain.head[..] } else { &[] };
            frame.data = [sets, &annex_b].concat();
        }
        for head in [&b""[..], &plain.head] {
            let renamed = renamed(&track, &in_band, "V_MS/VFW/FOURCC", bitmap(tags[0], head));
            let decoded = play(&renamed, Some(picture(family)));
            assert!(decoded.frames == shown.frames, "{encoder} in Annex B, {}", head.len());
        }
        for frame in &mut in_band {
            frame.data = behind_lengths(&frame.data);
        }
        let renamed = renamed(&track, &in_band, "V_MS/VFW/FOURCC", bitmap(tags[0], b""));
        let decoded = play(&renamed, Some(picture(family)));
        assert!(decoded.frames == shown.frames, "{encoder} behind lengths");
    }
}

/// Annex B units, each behind a start code of four octets, behind lengths instead.
fn behind_lengths(annex_b: &[u8]) -> Vec<u8> {
    let starts: Vec<usize> =
        (0..annex_b.len()).filter(|&at| annex_b[at..].starts_with(&[0, 0, 0, 1])).collect();
    let ends = starts.iter().skip(1).copied().chain([annex_b.len()]);
    let unit = |(start, end): (usize, usize)| {
        let unit = &annex_b[start + 4..end];
        [&(unit.len() as u32).to_be_bytes()[..], unit].concat()
    };
    starts.iter().copied().zip(ends).flat_map(unit).collect()
}

#[test]
fn a_picture_with_stray_octets_behind_its_last_unit_is_shown() {
    let made = made("stray.mkv", &format!("{PICTURES} -c:v libx264 -bf 0 -g 5"));
    let Some((track, mut frames, own)) = made else { return };
    let shown = play(&own, Some(picture("h264/annexb")));
    for (nth, frame) in frames.iter_mut().enumerate() {
        frame.data.extend(vec![0; nth % 4]);
    }
    let strayed = renamed(&track, &frames, "V_MPEG4/ISO/AVC", track.codec_private.clone());
    let decoded = play(&strayed, Some(picture("h264/annexb")));
    assert_eq!(decoded.frames.len(), 15);
    assert!(decoded.frames == shown.frames);
}

/// Styled lines of an old file, each head ahead of its lines.
#[test]
fn the_ssa_and_ass_of_old_files_come_out_as_styled_text() {
    let head = b"[Script Info]\n".to_vec();
    let line = b"0,0,Default,,0,0,0,,Hello";
    for codec_id in ["S_SSA", "S_ASS", "S_TEXT/ASS"] {
        // the writer states a sound track, a demuxer goes by the CodecID alone
        let config = TrackConfig::audio(1, codec_id, head.clone(), 8_000.0, 1, 0);
        let mut writer = MatroskaWriter::new(vec![config]);
        let mut file = Vec::new();
        writer.write_header(&mut file).unwrap();
        writer.write_frame(&mut file, 1, 0, line, true).unwrap();
        writer.finalize(&mut file);
        let played = play(&file, None);
        assert_eq!(played.family, "subtitle/ass", "{codec_id}");
        assert_eq!(played.frames, [line.to_vec()], "{codec_id}");
    }
}
