//! The audio elements against the system ffmpeg's decode. Oracle and element FFmpeg
//! versions differ, so a float may round one step apart.

// Test code.
#![allow(clippy::disallowed_methods)]

#[path = "../../../lib/audio/tests/support/pause.rs"]
mod pause;
mod support;

use profluens_core::buffer::BufferFlags;
use profluens_core::bus::BusMessage;
use profluens_core::format::{Value, ValueDesc};
use profluens_core::harness::Harness;
use profluens_core::time::Timestamp;
use profluens_libav::LibavAudioDec;

const SLOT: usize = 64 * 1024;

fn announced(h: &Harness, field: &str) -> Option<i64> {
    let f = h.announced()?;
    match f.get(h.vocabulary().field_id(field)?)? {
        Value::Int(v) => Some(v),
        _ => None,
    }
}

fn announced_sample(h: &Harness) -> String {
    let f = h.announced().expect("announced");
    let v = h.vocabulary();
    let Some(Value::Id(id)) = f.get(v.field_id("sample").expect("sample")) else {
        panic!("sample")
    };
    v.value_name(id).expect("named").to_string()
}

fn taking(element: LibavAudioDec, names: &[&'static str]) -> Harness {
    let mut h = Harness::with_slot_size(element, SLOT);
    let values: Vec<ValueDesc> = names.iter().map(|n| ValueDesc::Id(n)).collect();
    h.fix_src_takes(LibavAudioDec::OUT, "sample", &values);
    h
}

fn warnings(h: &mut Harness) -> usize {
    h.bus_messages().into_iter().filter(|m| matches!(m, BusMessage::Warning { .. })).count()
}

fn decode(h: &mut Harness, chunks: &[Vec<u8>]) -> (Vec<u8>, Vec<Timestamp>) {
    let (mut pcm, mut stamps) = (Vec::new(), Vec::new());
    let mut take = |out: Vec<profluens_core::buffer::Buffer>| {
        for b in out {
            stamps.push(b.pts);
            pcm.extend_from_slice(b.memory.data());
        }
    };
    for (i, c) in chunks.iter().enumerate() {
        let mut buf = h.alloc(c);
        buf.pts = if i == 0 { Timestamp::ZERO } else { Timestamp::NONE };
        h.push(buf).expect("push");
        take(h.drain_outputs());
    }
    take(h.eos().expect("eos"));
    (pcm, stamps)
}

fn close(name: &str, got: &[u8], want: &[u8]) {
    assert_eq!(got.len(), want.len(), "{name}: length");
    fn s(b: &[u8]) -> impl Iterator<Item = i16> + '_ {
        b.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c))
    }
    let (mut exact, mut worst) = (0usize, 0i32);
    for (a, b) in s(got).zip(s(want)) {
        let d = (i32::from(a) - i32::from(b)).abs();
        exact += usize::from(d == 0);
        worst = worst.max(d);
    }
    eprintln!("{name}: {exact} of {} samples exact, worst {worst}", got.len() / 2);
    assert!(worst <= 1, "{name}: a sample {worst} steps off ffmpeg");
}

fn chunks(bytes: &[u8], n: usize) -> Vec<Vec<u8>> {
    bytes.chunks(n).map(<[u8]>::to_vec).collect()
}

fn stream(name: &str, channels: u32, args: &[&str]) -> Option<Vec<u8>> {
    let ch = channels.to_string();
    let mut all = vec![
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:sample_rate=48000:duration=2",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=997:sample_rate=48000:duration=2",
        "-filter_complex",
        "[0][1]amix=inputs=2,volume=4",
        "-ac",
        &ch,
    ];
    all.extend_from_slice(args);
    support::make(name, &all)
}

fn oracle(name: &str) -> Option<Vec<u8>> {
    support::oracle(name, &format!("{name}.s16"), &["-f", "s16le", "-c:a", "pcm_s16le"])
}

#[test]
fn aac_adts_bytes_match_ffmpeg() {
    let Some(bytes) = stream("lc.aac", 2, &["-c:a", "aac", "-b:a", "128k", "-f", "adts"]) else {
        return;
    };
    let Some(want) = oracle("lc.aac") else { return };
    let mut h = Harness::with_slot_size(LibavAudioDec::aac(), SLOT);
    let (got, _) = decode(&mut h, &chunks(&bytes, 777));
    close("aac adts", &got, &want);
    assert_eq!((announced(&h, "rate"), announced(&h, "channels")), (Some(48_000), Some(2)));
    assert_eq!(warnings(&mut h), 0);
}

#[test]
fn an_id3_tag_ahead_of_adts_is_stepped_over() {
    let Some(bytes) = stream("lc_tag.aac", 2, &["-c:a", "aac", "-b:a", "64k", "-f", "adts"]) else {
        return;
    };
    let Some(want) = oracle("lc_tag.aac") else {
        return;
    };
    let mut tagged = b"ID3\x03\x00\x00\x00\x00\x01\x00".to_vec();
    tagged.extend(std::iter::repeat_n(0xFFu8, 128));
    tagged.extend_from_slice(&bytes);
    let mut h = Harness::with_slot_size(LibavAudioDec::aac(), SLOT);
    let (got, _) = decode(&mut h, &chunks(&tagged, 5));
    close("aac behind id3", &got, &want);
}

#[test]
fn raw_aac_units_behind_their_config_decode_as_the_adts_stream() {
    let Some(bytes) = stream("lc_raw.aac", 2, &["-c:a", "aac", "-b:a", "96k", "-f", "adts"]) else {
        return;
    };
    let Some(want) = oracle("lc_raw.aac") else {
        return;
    };
    let (asc, units) = support::adts_to_raw(&bytes);
    let mut h = Harness::with_slot_size(LibavAudioDec::aac(), SLOT);
    let mut input = vec![asc.clone()];
    input.extend(units[..10].iter().cloned());
    input.push(asc);
    input.extend(units[10..].iter().cloned());
    let (got, stamps) = decode(&mut h, &input);
    close("aac raw", &got, &want);
    assert_eq!(stamps.first(), Some(&Timestamp::ZERO));
    assert_eq!(warnings(&mut h), 0, "the repeated config is no unit");
}

/// The cookie then the samples of an MP4's first track.
fn mp4_units(file: &[u8]) -> Vec<Vec<u8>> {
    let r = profluens_containers::mp4::reader::Mp4Reader::new(file).expect("mp4");
    let t = r.tables();
    let mut out = vec![t.tracks()[0].codec_head().to_vec()];
    out.extend(t.samples().map(|s| file[s.offset() as usize..][..s.size() as usize].to_vec()));
    out
}

#[test]
fn alac_16_bit_stereo_is_bit_exact() {
    let args = &["-c:a", "alac", "-sample_fmt", "s16p", "-movflags", "+faststart", "-f", "mp4"];
    let Some(bytes) = stream("alac16.m4a", 2, args) else {
        return;
    };
    let Some(want) = oracle("alac16.m4a") else {
        return;
    };
    let units = mp4_units(&bytes);
    assert_eq!(units[0].len(), 24, "ALACSpecificConfig");
    let mut h = Harness::with_slot_size(LibavAudioDec::alac(), SLOT);
    let (got, stamps) = decode(&mut h, &units);
    assert!(got == want, "alac16 differs from ffmpeg, {} and {} bytes", got.len(), want.len());
    assert_eq!(stamps.first(), Some(&Timestamp::ZERO));
    assert_eq!(warnings(&mut h), 0);
}

#[test]
fn alac_24_bit_5_1_goes_out_as_s32_bit_exact() {
    let args = &["-c:a", "alac", "-sample_fmt", "s32p", "-movflags", "+faststart", "-f", "mp4"];
    let Some(bytes) = stream("alac24.m4a", 6, args) else {
        return;
    };
    let Some(want) =
        support::oracle("alac24.m4a", "alac24.m4a.s32", &["-f", "s32le", "-c:a", "pcm_s32le"])
    else {
        return;
    };
    let mut h = taking(LibavAudioDec::alac(), &["s32"]);
    let (got, _) = decode(&mut h, &mp4_units(&bytes));
    assert_eq!(announced(&h, "channels"), Some(6));
    assert_eq!(announced_sample(&h), "s32");
    assert!(got == want, "alac24 differs from ffmpeg, {} and {} bytes", got.len(), want.len());
}

#[test]
fn ac3_stereo_and_5_1_match_ffmpeg() {
    for (name, ch) in [("st.ac3", 2u32), ("51.ac3", 6)] {
        let Some(bytes) = stream(name, ch, &["-c:a", "ac3", "-b:a", "384k", "-f", "ac3"]) else {
            return;
        };
        let Some(want) = oracle(name) else { return };
        let mut h = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
        let (got, _) = decode(&mut h, &chunks(&bytes, 1500));
        close(name, &got, &want);
        assert_eq!(announced(&h, "channels"), Some(i64::from(ch)));
        let layout = announced(&h, "layout").expect("layout") as u64;
        assert_eq!(layout.count_ones(), ch, "{name}: {layout:#x}");
        let fronts = if ch == 2 { 0x3 } else { 0xF };
        assert_eq!(layout & fronts, fronts, "{name}: {layout:#x}");
    }
}

/// 20 stereo 96 kbit/s syncframes as an AVI carries them, one whole frame a unit, from
/// fixtures avi_mpeg4_ac3.avi. Each frame is 1536 samples, decoded without ffmpeg around.
#[test]
fn whole_ac3_frames_a_unit_decode() {
    let bytes = include_bytes!("fixtures/st96k_20.ac3");
    let mut h = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
    let (got, _) = decode(&mut h, &chunks(bytes, 384));
    assert_eq!(announced(&h, "channels"), Some(2));
    assert_eq!(announced(&h, "rate"), Some(48_000));
    let sample = if announced_sample(&h) == "f32" { 4 } else { 2 };
    let frames = got.len() / (2 * sample);
    assert!(frames >= 19 * 1536, "{frames} sample frames of 20 syncframes");
}

#[test]
fn eac3_5_1_decodes_in_the_ac3_element() {
    let Some(bytes) = stream("51.eac3", 6, &["-c:a", "eac3", "-b:a", "256k", "-f", "eac3"]) else {
        return;
    };
    let Some(want) = oracle("51.eac3") else {
        return;
    };
    let mut h = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
    let (got, _) = decode(&mut h, &chunks(&bytes, 4096));
    close("eac3 5.1", &got, &want);
    assert_eq!(announced(&h, "channels"), Some(6));
}

/// Layer II goes through the mp3 element, FFmpeg's mp3float decodes every layer
/// (mpegaudiodec_template.c mp_decode_frame), against ffmpeg's own mp2float.
#[test]
fn mp2_decodes_in_the_mp3_element_as_ffmpeg_mp2float() {
    let args = ["-c:a", "mp2", "-b:a", "192k", "-f", "mp2"];
    let Some(bytes) = stream("tone.mp2", 2, &args) else {
        return;
    };
    let (src, out) = (support::tmp("tone.mp2"), support::tmp("tone.mp2.s16"));
    let (src, out) = (src.to_str().expect("utf-8"), out.to_str().expect("utf-8"));
    if !support::ffmpeg(&["-c:a", "mp2float", "-i", src, "-f", "s16le", "-c:a", "pcm_s16le", out]) {
        return support::skip("ffmpeg could not decode tone.mp2");
    }
    let want = std::fs::read(out).expect("the oracle");
    let mut h = Harness::with_slot_size(LibavAudioDec::mp3(), SLOT);
    let (got, _) = decode(&mut h, &chunks(&bytes, 1000));
    assert!(got == want, "mp2: differs from ffmpeg's mp2float");
    assert_eq!((announced(&h, "rate"), announced(&h, "channels")), (Some(48_000), Some(2)));
    assert_eq!(warnings(&mut h), 0);
}

/// MPEG-1 Layer I, stereo, 48 kHz, 384 kbit/s, 384 byte frames. ffmpeg has no Layer I
/// encoder, so subbands 0 to 4 carry 8 bit samples of a slow sine in each channel.
fn layer1(frames: usize) -> Vec<u8> {
    const LEN: usize = 384;
    const BANDS: usize = 5;
    let mut out = vec![0u8; frames * LEN];
    for (f, frame) in out.as_chunks_mut::<LEN>().0.iter_mut().enumerate() {
        frame[..4].copy_from_slice(&[0xFF, 0xFF, 0xC4, 0x00]);
        let mut at = 32usize;
        let mut put = |v: u32, n: usize| {
            for b in (0..n).rev() {
                frame[at / 8] |= (((v >> b) & 1) as u8) << (7 - at % 8);
                at += 1;
            }
        };
        for sb in 0..32 {
            for _ch in 0..2 {
                put(if sb < BANDS { 7 } else { 0 }, 4);
            }
        }
        for _ in 0..BANDS * 2 {
            put(8, 6);
        }
        for j in 0..12 {
            for sb in 0..BANDS {
                for ch in 0..2 {
                    let t = (f * 12 + j) as f64 * 0.05 * (sb + ch + 1) as f64;
                    put((128.0 + 90.0 * t.sin()) as u32, 8);
                }
            }
        }
    }
    out
}

/// Layer I goes through the mp3 element as well, against ffmpeg's own mp1float.
#[test]
fn mp1_decodes_in_the_mp3_element_as_ffmpeg_mp1float() {
    let bytes = layer1(40);
    let (src, out) = (support::tmp("tone.mp1"), support::tmp("tone.mp1.s16"));
    std::fs::write(&src, &bytes).expect("write");
    let (src, out) = (src.to_str().expect("utf-8"), out.to_str().expect("utf-8"));
    let args = ["-f", "mp3", "-c:a", "mp1float", "-i", src, "-f", "s16le", "-c:a", "pcm_s16le"];
    if !support::ffmpeg(&[args.as_slice(), &[out]].concat()) {
        return support::skip("ffmpeg could not decode tone.mp1");
    }
    let want = std::fs::read(out).expect("the oracle");
    let mut h = Harness::with_slot_size(LibavAudioDec::mp3(), SLOT);
    let (got, _) = decode(&mut h, &chunks(&bytes, 500));
    assert_eq!(got.len(), 40 * 384 * 2 * 2, "384 stereo s16 samples a frame");
    close("mp1", &got, &want);
    assert!(got.iter().any(|&b| b != 0), "not silence");
    assert_eq!((announced(&h, "rate"), announced(&h, "channels")), (Some(48_000), Some(2)));
    assert_eq!(warnings(&mut h), 0);
}

/// A stream turning from Layer II to Layer I decodes on, every frame of both comes out.
#[test]
fn a_layer_change_midstream_decodes_on() {
    let args = ["-c:a", "mp2", "-b:a", "192k", "-f", "mp2"];
    let Some(mp2) = stream("tone.mp2", 2, &args) else {
        return;
    };
    let mut h = Harness::with_slot_size(LibavAudioDec::mp3(), SLOT);
    let (alone, _) = decode(&mut h, &chunks(&mp2, 1000));
    let mut h = Harness::with_slot_size(LibavAudioDec::mp3(), SLOT);
    let both = [mp2.as_slice(), &layer1(20), &mp2[..576 * 10]].concat();
    let (got, _) = decode(&mut h, &chunks(&both, 1000));
    assert!(got.starts_with(&alone), "the Layer II part as decoded alone");
    let tail = (20 * 384 + 10 * 1152) * 2 * 2;
    assert_eq!(got.len(), alone.len() + tail, "every Layer I and II frame behind the change");
    assert_eq!(announced(&h, "channels"), Some(2));
}

#[test]
fn mp3_behind_an_id3_tag_matches_ffmpeg() {
    let args = [
        "-c:a",
        "libmp3lame",
        "-b:a",
        "128k",
        "-write_xing",
        "0",
        "-id3v2_version",
        "3",
        "-metadata",
        "title=a title long enough to cross a chunk boundary of the test feed",
        "-f",
        "mp3",
    ];
    let Some(bytes) = stream("tag.mp3", 2, &args) else {
        return;
    };
    assert_eq!(&bytes[..3], b"ID3");
    let Some(want) = oracle("tag.mp3") else {
        return;
    };
    let mut h = Harness::with_slot_size(LibavAudioDec::mp3(), SLOT);
    let (got, _) = decode(&mut h, &chunks(&bytes, 37));
    close("mp3", &got, &want);
    assert_eq!(warnings(&mut h), 0);
}

#[test]
fn dts_5_1_matches_ffmpeg() {
    let args = ["-strict", "-2", "-c:a", "dca", "-b:a", "768k", "-f", "dts"];
    let Some(bytes) = stream("51.dts", 6, &args) else {
        return;
    };
    let Some(want) = oracle("51.dts") else { return };
    let mut h = Harness::with_slot_size(LibavAudioDec::dts(), SLOT);
    let (got, _) = decode(&mut h, &chunks(&bytes, 1000));
    close("dts 5.1", &got, &want);
    assert_eq!((announced(&h, "rate"), announced(&h, "channels")), (Some(48_000), Some(6)));
    assert_eq!(warnings(&mut h), 0);
}

#[test]
fn truehd_and_mlp_match_ffmpeg() {
    let cases = [
        ("51.thd", "truehd", 6u32, LibavAudioDec::truehd()),
        ("st.mlp", "mlp", 2, LibavAudioDec::mlp()),
    ];
    for (name, codec, ch, element) in cases {
        let args = ["-strict", "-2", "-c:a", codec, "-f", codec];
        let Some(bytes) = stream(name, ch, &args) else {
            return;
        };
        let Some(want) = oracle(name) else { return };
        let mut h = Harness::with_slot_size(element, SLOT);
        let (got, _) = decode(&mut h, &chunks(&bytes, 999));
        close(name, &got, &want);
        assert_eq!(announced(&h, "channels"), Some(i64::from(ch)), "{name}");
        assert_eq!(warnings(&mut h), 0, "{name}");
    }
}

#[test]
fn a_flush_restarts_the_count_from_the_next_stamp() {
    let Some(bytes) = stream("seek.ac3", 2, &["-c:a", "ac3", "-b:a", "192k", "-f", "ac3"]) else {
        return;
    };
    let mut h = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
    let first = h.alloc(&bytes[..bytes.len() / 2]);
    h.push(first).expect("push");
    let _ = h.drain_outputs();
    h.seek(0, Timestamp::from_nanos(1_000_000_000)).expect("seek");
    let _ = h.drain_outputs();
    // AC-3 frames here are 768 bytes, 32 ms at 48 kHz. Frame 31 is at 992 ms.
    let mut buf = h.alloc(&bytes[31 * 768..]);
    buf.pts = Timestamp::from_nanos(992_000_000);
    h.push(buf).expect("push");
    let out = h.drain_outputs();
    assert_eq!(out.first().map(|b| b.pts), Some(Timestamp::from_nanos(1_000_000_000)));
}

static BYTES: [profluens_core::format::OfferDesc; 1] =
    [profluens_core::format::OfferDesc::any("bytes")];
static BYTE_PADS: [profluens_core::element::PadDesc; 1] =
    [profluens_core::element::PadDesc { name: "pad", offers: &BYTES }];
static CHUNKS: profluens_core::element::ElementDesc = profluens_core::element::ElementDesc {
    name: "chunksrc",
    sinks: &[],
    srcs: &BYTE_PADS,
    props: &[],
    sched: profluens_core::element::SchedHint::Active,
    inputs: profluens_core::element::InputPolicy::None,
    latency: profluens_core::element::LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};
static DROPS: profluens_core::element::ElementDesc = profluens_core::element::ElementDesc {
    name: "dropsink",
    sinks: &BYTE_PADS,
    srcs: &[],
    props: &[],
    sched: profluens_core::element::SchedHint::Active,
    inputs: profluens_core::element::InputPolicy::Any,
    latency: profluens_core::element::LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

struct Chunks(Vec<Vec<u8>>, usize);
struct Drops;

impl profluens_core::element::Element for Chunks {
    fn desc(&self) -> &'static profluens_core::element::ElementDesc {
        &CHUNKS
    }
    fn process(
        &mut self,
        ctx: &mut profluens_core::ctx::Ctx,
        _inputs: profluens_core::batch::Inputs<'_>,
    ) -> Result<profluens_core::element::Flow, profluens_core::error::Error> {
        let Some(chunk) = self.0.get(self.1) else {
            return Ok(profluens_core::element::Flow::Eos);
        };
        let Some(mut buf) = ctx.try_alloc() else {
            return Ok(profluens_core::element::Flow::Ok);
        };
        buf.memory.as_mut_full()[..chunk.len()].copy_from_slice(chunk);
        buf.memory.set_len(chunk.len());
        ctx.out(profluens_core::id::SrcPad(0)).push(buf);
        self.1 += 1;
        Ok(profluens_core::element::Flow::Ok)
    }
}

impl profluens_core::element::Element for Drops {
    fn desc(&self) -> &'static profluens_core::element::ElementDesc {
        &DROPS
    }
    fn process(
        &mut self,
        _ctx: &mut profluens_core::ctx::Ctx,
        mut inputs: profluens_core::batch::Inputs<'_>,
    ) -> Result<profluens_core::element::Flow, profluens_core::error::Error> {
        while inputs.pop().is_some() {}
        Ok(profluens_core::element::Flow::Ok)
    }
}

#[test]
fn an_mp3_read_from_a_file_publishes_its_index() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../containers/tests/fixtures/mp3/mono_128_id3.mp3");
    let file = std::fs::read(path).expect("the fixture");
    let len = file.len() as u64;
    let mut p = profluens_core::pipeline::Pipeline::new();
    let src = p.add(Chunks(chunks(&file, 100), 0));
    let dec = p.add(LibavAudioDec::mp3().indexing(Some(len)));
    let sink = p.add(Drops);
    p.link(src.src(profluens_core::id::SrcPad(0)), dec.sink(LibavAudioDec::IN)).expect("src ! dec");
    p.link(dec.src(LibavAudioDec::OUT), sink.sink(profluens_core::id::SinkPad(0)))
        .expect("dec ! sink");
    p.run().expect("run");
    let index = p.index(dec).expect("published");
    assert_eq!(index.duration, Timestamp::from_nanos(350_000_000));
    assert!(index.complete && index.entries.len() == 1, "{index:?}");
    assert_eq!((index.entries[0].time_ns, index.entries[0].byte), (0, 111));
    let mp3dec = profluens_containers::mp3::index::index_of(
        &file[111..111 + 8192.min(file.len() - 111)],
        111,
        Some(len),
    );
    assert_eq!(*index, mp3dec, "what mp3dec publishes");
}

/// The first frames behind a seek reach into a bit reservoir the decoder was not given
/// (ISO/IEC 11172-3 2.4.2.7) and stand in as silence.
#[test]
fn an_mp3_decodes_on_behind_a_seek() {
    let args = ["-c:a", "libmp3lame", "-b:a", "128k", "-f", "mp3"];
    let Some(bytes) = stream("reservoir.mp3", 2, &args) else {
        return;
    };
    let mut h = Harness::with_slot_size(LibavAudioDec::mp3(), SLOT);
    let first = h.alloc(&bytes[..bytes.len() / 2]);
    h.push(first).expect("push");
    let _ = h.drain_outputs();
    let _ = h.bus_messages();
    h.seek(0, Timestamp::from_nanos(1_000_000_000)).expect("seek");
    let _ = h.drain_outputs();
    let from = bytes.len() / 2 + 101;
    let mut out = 0usize;
    for (i, c) in bytes[from..].chunks(4096).enumerate() {
        let mut buf = h.alloc(c);
        buf.pts = if i == 0 { Timestamp::from_nanos(1_000_000_000) } else { Timestamp::NONE };
        h.push(buf).expect("push");
        out += h.drain_outputs().iter().map(|b| b.memory.len()).sum::<usize>();
    }
    out += h.eos().expect("eos").iter().map(|b| b.memory.len()).sum::<usize>();
    assert!(out > 150_000, "{out} bytes behind the seek");
    assert!(warnings(&mut h) <= 3, "a few frames fail, not the stream");
}

#[test]
fn ac3_goes_out_in_float_where_the_link_takes_it() {
    let Some(bytes) = stream("51f.ac3", 6, &["-c:a", "ac3", "-b:a", "384k", "-f", "ac3"]) else {
        return;
    };
    let Some(want) =
        support::oracle("51f.ac3", "51f.ac3.f32", &["-f", "f32le", "-c:a", "pcm_f32le"])
    else {
        return;
    };
    let mut h = taking(LibavAudioDec::ac3(), &["s16", "f32"]);
    let (got, _) = decode(&mut h, &chunks(&bytes, 1500));
    assert_eq!(announced_sample(&h), "f32");
    assert_eq!(got.len(), want.len(), "length");
    let f = |b: &[u8]| -> Vec<f32> {
        b.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect()
    };
    let worst = f(&got).iter().zip(f(&want)).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
    assert!(worst < 1.0 / 32768.0, "a sample {worst} off ffmpeg");
    let quiet = f(&got).iter().filter(|x| **x != 0.0 && x.abs() < 1.0 / 32768.0).count();
    assert!(quiet > 0, "samples below a 16-bit step survive");
}

#[test]
fn truehd_of_24_bits_goes_out_in_the_taken_format_nearest_its_own() {
    let args = [
        "-f",
        "lavfi",
        "-i",
        "aevalsrc=0.3*sin(440*2*PI*t)|0.2*sin(997*2*PI*t):s=48000:d=2",
        "-ac",
        "6",
        "-sample_fmt",
        "s32p",
        "-strict",
        "-2",
        "-c:a",
        "truehd",
        "-f",
        "truehd",
    ];
    let Some(bytes) = support::make("51_24.thd", &args) else {
        return;
    };
    let Some(s32) =
        support::oracle("51_24.thd", "51_24.thd.s32", &["-f", "s32le", "-c:a", "pcm_s32le"])
    else {
        return;
    };
    let Some(s16) = oracle("51_24.thd") else {
        return;
    };
    assert!(
        s32.as_chunks::<4>().0.iter().any(|c| c[1] != 0),
        "the stream carries more than 16 bits"
    );

    let mut h = taking(LibavAudioDec::truehd(), &["s16", "s32", "f32"]);
    let (got, _) = decode(&mut h, &chunks(&bytes, 999));
    assert_eq!(announced_sample(&h), "s32");
    assert!(got == s32, "bit exact");

    let mut h = taking(LibavAudioDec::truehd(), &["s16", "f32"]);
    let (got, _) = decode(&mut h, &chunks(&bytes, 999));
    assert_eq!(announced_sample(&h), "f32");
    let want: Vec<f32> = s32
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| i32::from_le_bytes(*c) as f32 / 2_147_483_648.0)
        .collect();
    let got: Vec<f32> = got.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect();
    assert!(got == want, "24 bits held exactly");

    let mut h = taking(LibavAudioDec::truehd(), &["s16"]);
    let (got, _) = decode(&mut h, &chunks(&bytes, 999));
    assert_eq!(announced_sample(&h), "s16");
    close("truehd 24 bits as s16", &got, &s16);
    assert_eq!(warnings(&mut h), 0);
}

/// AC-3 at 32 kHz then at 48 kHz in one stream. Positions count samples, so the change of rate
/// rescales them and the stamps run on.
#[test]
fn a_rate_change_keeps_the_stamps_running() {
    let tone = |rate: &str| format!("sine=frequency=440:sample_rate={rate}:duration=1");
    let (low, high) = (tone("32000"), tone("48000"));
    let a = support::make("ac3_32k.ac3", &["-f", "lavfi", "-i", &low, "-c:a", "ac3", "-f", "ac3"]);
    let b = support::make("ac3_48k.ac3", &["-f", "lavfi", "-i", &high, "-c:a", "ac3", "-f", "ac3"]);
    let (Some(a), Some(b)) = (a, b) else {
        return;
    };
    let mut h = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
    let (_, stamps) = decode(&mut h, &chunks(&[a, b].concat(), 4096));
    let stamps: Vec<Timestamp> = stamps.into_iter().filter(|t| *t != Timestamp::NONE).collect();
    assert!(stamps.windows(2).all(|w| w[0] <= w[1]), "a stamp stepped back: {stamps:?}");
    let last = stamps.last().expect("stamps").nanos().expect("a stamp");
    assert!(last > 1_800_000_000, "{last} ns, two seconds of sound end near 2 s");
}

/// One syncframe a stamped unit as a transport stream carries them, frame `lost` missing, the
/// PCM laid out by its stamps on one timeline.
fn ac3_by_stamps(lost: Option<usize>) -> (Vec<u8>, Timestamp) {
    let bytes = include_bytes!("fixtures/st96k_20.ac3");
    let mut h = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
    let mut out = Vec::new();
    for k in (0..20).filter(|k| Some(*k) != lost) {
        let mut b = h.alloc(&bytes[k * 384..(k + 1) * 384]);
        b.pts = Timestamp::from_nanos(k as u64 * 32_000_000);
        h.push(b).expect("push");
        out.extend(h.drain_outputs());
    }
    out.extend(h.eos().expect("eos"));
    let stride = 2 * if announced_sample(&h) == "f32" { 4 } else { 2 };
    let mut line = vec![0u8; 20 * 1536 * stride];
    let mut end = Timestamp::ZERO;
    for b in &out {
        let at = (u128::from(b.pts.0) * 48_000).div_ceil(1_000_000_000) as usize * stride;
        line[at..at + b.memory.len()].copy_from_slice(b.memory.data());
        end = b.pts.saturating_add(b.duration);
    }
    (line, end)
}

#[test]
fn a_frame_lost_in_transport_leaves_the_audio_after_it_at_its_stamps() {
    let (whole, whole_end) = ac3_by_stamps(None);
    let (lossy, end) = ac3_by_stamps(Some(10));
    assert_eq!((whole_end, end), (Timestamp::from_millis(640), Timestamp::from_millis(640)));
    let stride = whole.len() / (20 * 1536);
    assert_eq!(stride, 4, "s16 stereo");
    // Frame 11 overlaps the lost frame's last block, from frame 12 on the audio is the same but
    // for the decoder's dither, a step at most. A frame early it differs by thousands.
    let from = 12 * 1536 * stride;
    let s16 =
        |b: &[u8]| b.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c)).collect::<Vec<_>>();
    let (got, want) = (s16(&lossy[from..]), s16(&whole[from..]));
    let worst = got.iter().zip(&want).map(|(a, b)| (i32::from(*a) - i32::from(*b)).abs()).max();
    assert!(worst.is_some_and(|d| d <= 2), "the audio after the lost frame moved, {worst:?} apart");
    assert!(lossy[10 * 1536 * stride..11 * 1536 * stride].iter().all(|b| *b == 0), "silence");
}

/// TrueHD access units three a stamped unit as Matroska blocks carry them, the stamps rounded to
/// the millisecond, past half a 40 sample frame.
#[test]
fn truehd_under_millisecond_stamps_decodes_as_under_none() {
    let args = ["-strict", "-2", "-c:a", "truehd", "-f", "truehd"];
    let Some(bytes) = stream("51.thd", 6, &args) else {
        return;
    };
    // An access unit opens with its length in 16 bit words, 12 bits.
    let (mut units, mut at) = (Vec::new(), 0);
    while at + 2 <= bytes.len() {
        let len = (usize::from(bytes[at] & 0x0f) << 8 | usize::from(bytes[at + 1])) * 2;
        if len == 0 || at + len > bytes.len() {
            break;
        }
        units.push(&bytes[at..at + len]);
        at += len;
    }
    assert!(units.len() > 1000, "{} access units", units.len());
    let mut plain = Harness::with_slot_size(LibavAudioDec::truehd(), SLOT);
    let (want, _) = decode(&mut plain, &chunks(&bytes[..at], 999));
    let mut h = Harness::with_slot_size(LibavAudioDec::truehd(), SLOT);
    let mut got = Vec::new();
    let mut take = |out: Vec<profluens_core::buffer::Buffer>| {
        out.iter().for_each(|b| got.extend_from_slice(b.memory.data()));
    };
    for (k, block) in units.chunks(3).enumerate() {
        let mut b = h.alloc(&block.concat());
        let ns = k as u64 * 120 * 1_000_000_000 / 48_000;
        b.pts = Timestamp::from_millis((ns + 500_000) / 1_000_000);
        h.push(b).expect("push");
        take(h.drain_outputs());
    }
    take(h.eos().expect("eos"));
    assert_eq!(got.len(), want.len(), "frames were cut or filled in");
    assert!(got == want, "the sound moved");
    assert_eq!(warnings(&mut h), 0);
}

const STEREO: u64 = 0x3;

/// Two seconds of 5.1, a tone of its own on each channel, so a fold is told from a front pair.
fn surround(name: &str, args: &[&str]) -> Option<Vec<u8>> {
    let tones = "aevalsrc=0.25*sin(2*PI*440*t)|0.25*sin(2*PI*554*t)|0.25*sin(2*PI*659*t)|\
                 0.5*sin(2*PI*60*t)|0.25*sin(2*PI*880*t)|0.25*sin(2*PI*1109*t):s=48000:c=5.1:d=2";
    let mut all = vec!["-f", "lavfi", "-i", tones];
    all.extend_from_slice(args);
    support::make(name, &all)
}

/// ffmpeg's decode of `name` with its decoder asked for stereo.
fn folded_oracle(name: &str) -> Option<Vec<u8>> {
    let out = format!("{name}.dm.s16");
    support::oracle_in(name, &out, &["-downmix", "stereo"], &["-f", "s16le", "-c:a", "pcm_s16le"])
}

fn s16(b: &[u8]) -> Vec<i16> {
    b.as_chunks::<2>().0.iter().map(|c| i16::from_le_bytes(*c)).collect()
}

/// The decoder folds by the stream's mix levels, as `ffmpeg -downmix stereo` does. The fold
/// carries the centre and the surrounds, a front pair alone would not.
#[test]
fn ac3_and_eac3_5_1_fold_to_stereo_where_asked() {
    let cases = [
        ("dm51.ac3", ["-c:a", "ac3", "-b:a", "384k", "-f", "ac3"]),
        ("dm51.eac3", ["-c:a", "eac3", "-b:a", "256k", "-f", "eac3"]),
    ];
    for (name, args) in cases {
        let Some(bytes) = surround(name, &args) else { return };
        let Some(want) = folded_oracle(name) else { return };
        let mut h = Harness::with_slot_size(LibavAudioDec::ac3().downmix(STEREO), SLOT);
        let (got, _) = decode(&mut h, &chunks(&bytes, 1500));
        close(name, &got, &want);
        assert_eq!(announced(&h, "channels"), Some(2), "{name}");
        assert_eq!(announced(&h, "layout"), Some(STEREO as i64), "{name}");
        assert_eq!(h.format_changes(), 1, "{name}");
        assert_eq!(warnings(&mut h), 0, "{name}");

        let mut whole = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
        let (all, _) = decode(&mut whole, &chunks(&bytes, 1500));
        assert_eq!(all.len(), got.len() * 3, "{name}: as many sample frames folded as whole");
        let fronts: Vec<i16> =
            s16(&all).as_chunks::<6>().0.iter().flat_map(|frame| [frame[0], frame[1]]).collect();
        let apart = s16(&got).iter().zip(&fronts).filter(|(a, b)| a.abs_diff(**b) > 64).count();
        assert!(apart > fronts.len() / 2, "{name}: the fold is the front pair, {apart} apart");
    }
}

/// The streamer makes its decoders from the registry and sets the prop.
#[test]
fn the_downmix_prop_asks_as_the_builder_does() {
    let args = ["-c:a", "ac3", "-b:a", "384k", "-f", "ac3"];
    let Some(bytes) = surround("dm51p.ac3", &args) else { return };
    let mut built = Harness::with_slot_size(LibavAudioDec::ac3().downmix(STEREO), SLOT);
    let (want, _) = decode(&mut built, &chunks(&bytes, 1500));
    let mut h = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
    assert!(h.set_prop("downmix", Value::Int(STEREO as i64)));
    let (got, _) = decode(&mut h, &chunks(&bytes, 1500));
    assert_eq!(announced(&h, "channels"), Some(2));
    assert!(got == want, "the prop and the builder fold alike");
    for element in [LibavAudioDec::dts(), LibavAudioDec::truehd(), LibavAudioDec::mlp()] {
        assert!(Harness::new(element).set_prop("downmix", Value::Int(STEREO as i64)));
    }
    for element in [LibavAudioDec::aac(), LibavAudioDec::mp3(), LibavAudioDec::vorbis()] {
        assert!(!Harness::new(element).set_prop("downmix", Value::Int(STEREO as i64)));
    }
}

/// A request for stereo leaves a stereo and a mono stream as they are.
#[test]
fn a_stereo_or_mono_stream_is_not_touched_by_a_stereo_request() {
    for (name, ch) in [("dmst.ac3", 2u32), ("dmmono.ac3", 1)] {
        let Some(bytes) = stream(name, ch, &["-c:a", "ac3", "-b:a", "192k", "-f", "ac3"]) else {
            return;
        };
        let mut plain = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
        let (want, _) = decode(&mut plain, &chunks(&bytes, 1500));
        let mut h = Harness::with_slot_size(LibavAudioDec::ac3().downmix(STEREO), SLOT);
        let (got, _) = decode(&mut h, &chunks(&bytes, 1500));
        assert_eq!(announced(&h, "channels"), Some(i64::from(ch)), "{name}");
        assert!(got == want, "{name}: the sound moved");
    }
}

/// libavcodec's AAC decoder has no fold of its own, the request passes it by.
#[test]
fn aac_5_1_comes_out_whole_under_a_stereo_request() {
    let Some(bytes) = surround("dm51.aac", &["-c:a", "aac", "-b:a", "256k", "-f", "adts"]) else {
        return;
    };
    let mut plain = Harness::with_slot_size(LibavAudioDec::aac(), SLOT);
    let (want, _) = decode(&mut plain, &chunks(&bytes, 1500));
    let mut h = Harness::with_slot_size(LibavAudioDec::aac().downmix(STEREO), SLOT);
    let (got, _) = decode(&mut h, &chunks(&bytes, 1500));
    assert_eq!(announced(&h, "channels"), Some(6));
    assert!(got == want, "the sound moved");
    assert_eq!(warnings(&mut h), 0);
}

/// ffmpeg's DTS encoder writes no downmix coefficients (dcaenc.c "Embedded down mix:
/// disabled"), and without them the decoder folds nothing (dca_core.c
/// ff_dca_core_filter_frame).
#[test]
fn dts_without_coefficients_comes_out_whole_under_a_stereo_request() {
    let args = ["-strict", "-2", "-c:a", "dca", "-b:a", "768k", "-f", "dts"];
    let Some(bytes) = surround("dm51.dts", &args) else { return };
    let mut plain = Harness::with_slot_size(LibavAudioDec::dts(), SLOT);
    let (want, _) = decode(&mut plain, &chunks(&bytes, 1000));
    let mut h = Harness::with_slot_size(LibavAudioDec::dts().downmix(STEREO), SLOT);
    let (got, _) = decode(&mut h, &chunks(&bytes, 1000));
    assert_eq!(announced(&h, "channels"), Some(6));
    assert!(got == want, "the sound moved");
    assert_eq!(warnings(&mut h), 0);
}

/// ffmpeg's TrueHD encoder writes a 2 channel presentation in substream 0 of a 5.1 stream
/// (mlpenc.c), which the decoder puts out alone, lossless, so the oracle's bytes exactly.
#[test]
fn truehd_puts_out_its_stereo_presentation_where_asked() {
    let args = ["-strict", "-2", "-c:a", "truehd", "-f", "truehd"];
    let Some(bytes) = surround("dm51.thd", &args) else { return };
    let Some(want) = folded_oracle("dm51.thd") else { return };
    let mut h = Harness::with_slot_size(LibavAudioDec::truehd().downmix(STEREO), SLOT);
    let (got, _) = decode(&mut h, &chunks(&bytes, 999));
    assert_eq!(announced(&h, "channels"), Some(2));
    assert_eq!(announced(&h, "layout"), Some(STEREO as i64));
    close("truehd 2.0 of 5.1", &got, &want);
    assert_eq!(h.format_changes(), 1);
    assert_eq!(warnings(&mut h), 0);
}

/// The fold changes the channels of a frame, not its length, so the stamps out are those of
/// the whole decode.
#[test]
fn the_stamps_of_a_folded_stream_are_those_of_the_whole_one() {
    let args = ["-c:a", "ac3", "-b:a", "384k", "-f", "ac3"];
    let Some(bytes) = surround("dm51s.ac3", &args) else { return };
    let run = |element: LibavAudioDec, channels: usize| {
        let mut h = Harness::with_slot_size(element, SLOT);
        let mut out = Vec::new();
        for (k, frame) in bytes.chunks(1536).enumerate() {
            let mut b = h.alloc(frame);
            b.pts = Timestamp::from_nanos(k as u64 * 32_000_000);
            h.push(b).expect("push");
            out.extend(h.drain_outputs());
        }
        out.extend(h.eos().expect("eos"));
        let stride = channels * if announced_sample(&h) == "f32" { 4 } else { 2 };
        out.iter().map(|b| (b.pts, b.duration, b.memory.len() / stride)).collect::<Vec<_>>()
    };
    let whole = run(LibavAudioDec::ac3(), 6);
    let folded = run(LibavAudioDec::ac3().downmix(STEREO), 2);
    assert!(whole.len() > 50, "{} buffers", whole.len());
    assert_eq!(folded, whole);
}

/// A flush drops the decoder's state, not what it was opened with.
#[test]
fn a_flush_keeps_the_request() {
    let args = ["-c:a", "ac3", "-b:a", "384k", "-f", "ac3"];
    let Some(bytes) = surround("dm51f.ac3", &args) else { return };
    let mut h = Harness::with_slot_size(LibavAudioDec::ac3().downmix(STEREO), SLOT);
    let first = h.alloc(&bytes[..20 * 1536]);
    h.push(first).expect("push");
    let before: usize = h.drain_outputs().iter().map(|b| b.memory.len()).sum();
    assert!(before > 0);
    h.seek(0, Timestamp::from_nanos(960_000_000)).expect("seek");
    let _ = h.drain_outputs();
    let mut buf = h.alloc(&bytes[30 * 1536..40 * 1536]);
    buf.pts = Timestamp::from_nanos(960_000_000);
    h.push(buf).expect("push");
    let mut out = h.drain_outputs();
    out.extend(h.eos().expect("eos"));
    let frames: usize = out.iter().map(|b| b.memory.len() / 4).sum();
    assert!((9 * 1536..=10 * 1536).contains(&frames), "{frames} stereo sample frames");
    assert_eq!(out.first().map(|b| b.pts), Some(Timestamp::from_nanos(960_000_000)));
    assert_eq!(announced(&h, "channels"), Some(2));
    assert_eq!(h.format_changes(), 1, "stereo before the flush and behind it");
}

/// A broadcast moving between 5.1 and 2.0 changes format out of a whole decode and stays
/// stereo out of a folded one.
#[test]
fn a_5_1_to_stereo_change_is_no_format_change_under_a_stereo_request() {
    let args = ["-c:a", "ac3", "-b:a", "384k", "-f", "ac3"];
    let Some(wide) = surround("dm51c.ac3", &args) else { return };
    let Some(narrow) = stream("dmstc.ac3", 2, &args) else { return };
    let joined = [wide, narrow].concat();
    let mut whole = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
    let _ = decode(&mut whole, &chunks(&joined, 1500));
    assert_eq!(whole.format_changes(), 2);
    let mut h = Harness::with_slot_size(LibavAudioDec::ac3().downmix(STEREO), SLOT);
    let (got, _) = decode(&mut h, &chunks(&joined, 1500));
    assert_eq!(h.format_changes(), 1);
    assert_eq!(announced(&h, "channels"), Some(2));
    let frames = got.len() / 4;
    assert!((4 * 48_000 - 3072..=4 * 48_000 + 3072).contains(&frames), "{frames} sample frames");
    assert_eq!(warnings(&mut h), 0);
}

/// Parsed frames go by the stamps no sooner than a second one bears the first out.
#[test]
fn one_wrong_stamp_and_jitter_leave_ac3_as_it_is() {
    let bytes = include_bytes!("fixtures/st96k_20.ac3");
    let played = |off_ms: &dyn Fn(usize) -> i64| {
        let mut h = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
        let mut out = Vec::new();
        for (index, frame) in bytes.chunks(384).enumerate() {
            let mut b = h.alloc(frame);
            let pts = 1_000 + index as i64 * 32 + off_ms(index);
            b.pts = Timestamp::from_millis(pts as u64);
            h.push(b).expect("push");
            out.extend(h.drain_outputs());
        }
        out.extend(h.eos().expect("eos"));
        out.iter().map(|b| (b.pts, b.memory.data().to_vec())).collect::<Vec<_>>()
    };
    let plain = played(&|_| 0);
    let sound = |out: &[(Timestamp, Vec<u8>)]| -> Vec<u8> {
        out.iter().flat_map(|(_, pcm)| pcm.iter().copied()).collect()
    };
    for off_ms in [-1_500, -150, 32, 150, 1_500] {
        let wrong = played(&|index| if index == 10 { off_ms } else { 0 });
        assert!(sound(&wrong) == sound(&plain), "one stamp {off_ms} ms off");
        assert_eq!(wrong.last().map(|b| b.0), plain.last().map(|b| b.0), "{off_ms} ms");
    }
    // Past half a frame, both ways.
    let jitter = played(&|index| [0, 17, -4, 9, -17, 3, 18, -9][index % 8]);
    assert!(sound(&jitter) == sound(&plain), "jitter");
}

/// A seek may land on units the decoder can not start at, the parser steps over them.
#[test]
fn truehd_from_inside_a_group_is_at_the_stamp_of_its_first_whole_unit() {
    let Some(bytes) = stream("group.thd", 2, &["-c:a", "truehd", "-strict", "-2", "-f", "truehd"])
    else {
        return;
    };
    // an access unit states its length in words of 16 bits, a major sync leads a group
    let mut units = Vec::new();
    let mut rest = &bytes[..];
    while rest.len() > 8 {
        let len = usize::from(u16::from_be_bytes([rest[0] & 0x0F, rest[1]])) * 2;
        let (unit, behind) = rest.split_at(len.min(rest.len()));
        units.push(unit);
        rest = behind;
    }
    let sync = |unit: &[u8]| unit.len() > 8 && unit[4..7] == [0xF8, 0x72, 0x6F];
    let first = units.iter().position(|unit| sync(unit)).expect("a major sync");
    let from = first + 3;
    let whole = from + units[from..].iter().position(|unit| sync(unit)).expect("a second one");
    let at = |unit: usize| Timestamp::from_millis(1_000 + (unit * 40).div_ceil(48) as u64);
    let mut h = Harness::with_slot_size(LibavAudioDec::truehd(), SLOT);
    let mut out = Vec::new();
    for (index, unit) in units.iter().enumerate().skip(from) {
        let mut buf = h.alloc(unit);
        buf.pts = at(index);
        h.push(buf).expect("push");
        out.extend(h.drain_outputs());
    }
    out.extend(h.eos().expect("eos"));
    assert!(whole > from + 2, "units ahead of the sync");
    let starts = out.first().expect("sound").pts;
    assert!(starts.0.abs_diff(at(whole).0) < 1_000_000, "{starts:?}, not {:?}", at(whole));
}

/// Frames that go through the parser, a packet each.
#[test]
fn a_parsed_frame_that_is_not_to_be_heard_is_decoded_and_left_out() {
    let bytes = include_bytes!("fixtures/st96k_20.ac3");
    let stamped: Vec<(Vec<u8>, Timestamp)> = bytes
        .chunks(384)
        .enumerate()
        .map(|(index, frame)| (frame.to_vec(), Timestamp::from_millis(index as u64 * 32)))
        .collect();
    let new = || Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
    pause::check_unheard_ahead(&new, None, &stamped);

    // a short hole between parsed frames is filled with silence
    let mut h = new();
    let mut pcm = Vec::new();
    for (index, (frame, pts)) in stamped.iter().enumerate() {
        let mut buf = h.alloc(frame);
        buf.pts = *pts;
        if (8..12).contains(&index) {
            buf.flags = BufferFlags::DECODE_ONLY;
        }
        h.push(buf).expect("push");
        h.drain_outputs().iter().for_each(|b| pcm.extend_from_slice(b.memory.data()));
    }
    h.eos().expect("eos").iter().for_each(|b| pcm.extend_from_slice(b.memory.data()));
    let frame = pcm.len() / stamped.len();
    let silent = |index: usize| pcm[index * frame..(index + 1) * frame].iter().all(|b| *b == 0);
    let got: Vec<usize> = (0..stamped.len()).filter(|index| silent(*index)).collect();
    assert_eq!(got, [8, 9, 10, 11]);
}

/// What ends in padding is heard for its duration, a parsed buffer of more than one frame too,
/// and the count goes on from there. A duration that is not marked so cuts nothing.
#[test]
fn a_padded_buffer_is_cut_to_its_duration() {
    let frames: Vec<&[u8]> = include_bytes!("fixtures/st96k_20.ac3").chunks(384).collect();
    let decode = |padded: bool| {
        let mut h = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
        let (mut pcm, mut stamps) = (Vec::new(), Vec::new());
        let mut take = |out: Vec<profluens_core::buffer::Buffer>| {
            for b in out {
                stamps.push(b.pts);
                pcm.extend_from_slice(b.memory.data());
            }
        };
        // the third and the fourth in one, the first and a quarter of the second to be heard
        for (data, pts, frames_heard) in [
            (frames[0].to_vec(), 0, 1.0),
            (frames[1].to_vec(), 32, 0.5),
            (frames[2..4].concat(), 48, 1.25),
            (frames[4].to_vec(), 88, 1.0),
        ] {
            let mut buf = h.alloc(&data);
            buf.pts = Timestamp::from_millis(pts);
            buf.duration = Timestamp::from_nanos((32e6 * frames_heard) as u64);
            if padded {
                buf.flags = BufferFlags::PADDED;
            }
            h.push(buf).expect("push");
            take(h.drain_outputs());
        }
        take(h.eos().expect("eos"));
        (pcm, stamps)
    };
    let ((cut, stamps), (whole, _)) = (decode(true), decode(false));
    let frame = whole.len() / 5;
    assert_eq!(frame, 1536 * 4);
    let want = [&whole[..frame * 3 / 2], &whole[frame * 2..frame * 13 / 4], &whole[frame * 4..]];
    assert_eq!(cut, want.concat());
    assert_eq!(stamps.first(), Some(&Timestamp::ZERO));
    assert!(stamps.last().is_some_and(|last| last.0 <= 88_000_000), "{stamps:?}");
}

/// The frame behind one that is all padding has its own stamp and not that of the padding.
#[test]
fn sound_behind_a_first_frame_of_padding_keeps_its_stamp() {
    let frames: Vec<&[u8]> = include_bytes!("fixtures/st96k_20.ac3").chunks(384).collect();
    // parsed out of a buffer each, and with the second buffer there when the first is decoded
    for cut in [384, 380] {
        let bytes = frames[..3].concat();
        let mut h = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
        let mut out = Vec::new();
        for (piece, pts) in [(&bytes[..cut], 0), (&bytes[cut..768], 500), (&bytes[768..], 532)] {
            let mut buf = h.alloc(piece);
            buf.pts = Timestamp::from_millis(pts);
            if pts == 0 {
                (buf.duration, buf.flags) = (Timestamp::ZERO, BufferFlags::PADDED);
            }
            h.push(buf).expect("push");
            out.extend(h.drain_outputs());
        }
        out.extend(h.eos().expect("eos"));
        let heard: usize = out.iter().map(|buf| buf.memory.len()).sum();
        assert_eq!(heard, 2 * 1536 * 4, "cut at {cut}");
        assert_eq!(out[0].pts, Timestamp::from_millis(500), "cut at {cut}");
    }
}

/// What was to be cut of a buffer goes with it at a flush, the frames behind it are whole.
#[test]
fn a_flush_forgets_the_padding_of_the_buffers_before_it() {
    let frames: Vec<&[u8]> = include_bytes!("fixtures/st96k_20.ac3").chunks(384).collect();
    let mut h = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
    // most of a frame, all of it padding, which never ends
    let mut buf = h.alloc(&frames[0][..300]);
    (buf.pts, buf.duration) = (Timestamp::ZERO, Timestamp::ZERO);
    buf.flags = BufferFlags::PADDED;
    h.push(buf).expect("push");
    h.seek(0, Timestamp::ZERO).expect("seek");
    let mut heard = 0;
    for (frame, nth) in frames[..4].iter().zip(0..) {
        let mut buf = h.alloc(frame);
        buf.pts = Timestamp::from_millis(32 * nth);
        h.push(buf).expect("push");
        heard += h.drain_outputs().iter().map(|buf| buf.memory.len()).sum::<usize>();
    }
    heard += h.eos().expect("eos").iter().map(|buf| buf.memory.len()).sum::<usize>();
    assert_eq!(heard, 4 * 1536 * 4);
}

/// Packets that are not parsed are cut as well, one that is all padding is not heard.
#[test]
fn a_padded_packet_is_cut_to_its_duration() {
    let Some(bytes) = stream("lc_pad.aac", 2, &["-c:a", "aac", "-b:a", "96k", "-f", "adts"]) else {
        return;
    };
    let (asc, units) = support::adts_to_raw(&bytes);
    let run = |heard: Option<u64>| {
        let mut h = Harness::with_slot_size(LibavAudioDec::aac(), SLOT);
        let mut pcm = Vec::new();
        for (index, unit) in std::iter::once(&asc).chain(&units[..9]).enumerate() {
            let mut buf = h.alloc(unit);
            if let Some(ns) = heard.filter(|_| index == 9) {
                (buf.duration, buf.flags) = (Timestamp::from_nanos(ns), BufferFlags::PADDED);
            }
            h.push(buf).expect("push");
            h.drain_outputs().iter().for_each(|b| pcm.extend_from_slice(b.memory.data()));
        }
        h.eos().expect("eos").iter().for_each(|b| pcm.extend_from_slice(b.memory.data()));
        pcm
    };
    let whole = run(None);
    let frame = whole.len() / 9;
    let rate = 48_000;
    let (part, none) = (run(Some(256 * 1_000_000_000 / rate)), run(Some(0)));
    assert_eq!(part, whole[..frame * 8 + frame / 4]);
    assert_eq!(none, whole[..frame * 8]);
}

/// The packets of a program stream begin inside a frame and state the time of the next one.
#[test]
fn a_pause_in_ac3_cut_by_size_is_followed_by_the_stamps_of_the_frames_that_begin() {
    let bytes = include_bytes!("fixtures/st96k_20.ac3");
    for hole_ms in [0, 3_000] {
        let mut h = Harness::with_slot_size(LibavAudioDec::ac3(), SLOT);
        let mut out = Vec::new();
        // 384 bytes a frame of 32 ms, the pause ahead of the frame of number 10
        for (index, piece) in bytes.chunks(700).enumerate() {
            let begins = (index * 700).div_ceil(384) as u64;
            let mut b = h.alloc(piece);
            b.pts = Timestamp::from_millis(begins * 32 + if begins >= 10 { hole_ms } else { 0 });
            h.push(b).expect("push");
            out.extend(h.drain_outputs());
        }
        out.extend(h.eos().expect("eos"));
        let frames = bytes.len().div_ceil(384) as u64;
        let last = out.last().expect("sound");
        let end = last.pts.0 + last.duration.0;
        let want = Timestamp::from_millis(frames * 32 + hole_ms).0;
        assert!(end.abs_diff(want) <= 1_000_000, "{hole_ms} ms, ends at {end} and not {want}");
        let hole = out.windows(2).map(|b| b[1].pts.0.saturating_sub(b[0].pts.0 + b[0].duration.0));
        let hole = hole.max().expect("two buffers");
        assert!(hole.abs_diff(hole_ms * 1_000_000) <= 1_000_000, "a hole of {hole}");
    }
}

/// A buffer ahead of the decoder sends a change of format on at once and keeps the config in its
/// place, so packets of the old config come between the two.
#[test]
fn an_aac_config_behind_packets_of_the_old_one_is_taken_where_it_stands() {
    let raw = |name: &str, rate: u32, channels: u32| {
        let input = format!("sine=frequency=440:sample_rate={rate}:duration=1");
        let channels = channels.to_string();
        let args = ["-f", "lavfi", "-i", &input, "-ac", &channels, "-c:a", "aac", "-f", "adts"];
        support::make(name, &args).map(|bytes| support::adts_to_raw(&bytes))
    };
    let old = raw("change_stereo.aac", 48_000, 2);
    let new = [("change_mono.aac", 48_000, 1), ("change_rate.aac", 44_100, 2)];
    for (name, rate, channels) in new {
        let (Some((config, units)), Some((next_config, next_units))) =
            (old.clone(), raw(name, rate, channels))
        else {
            return;
        };
        let mut alone = Harness::with_slot_size(LibavAudioDec::aac(), SLOT);
        let plain: Vec<Vec<u8>> =
            std::iter::once(next_config.clone()).chain(next_units.iter().cloned()).collect();
        let (want, _) = decode(&mut alone, &plain);
        for flagged in [true, false] {
            let mut h = Harness::with_slot_size(LibavAudioDec::aac(), SLOT);
            let mut out = Vec::new();
            let mut feed = |h: &mut Harness, data: &[u8], pts: Timestamp, head: bool| {
                let mut buf = h.alloc(data);
                buf.pts = pts;
                if head && flagged {
                    buf.flags = BufferFlags::HEADER;
                }
                h.push(buf).expect("push");
                out.extend(h.drain_outputs());
            };
            feed(&mut h, &config, Timestamp::ZERO, true);
            for (index, unit) in units[..20].iter().enumerate() {
                if index == 12 {
                    h.change_sink_format(LibavAudioDec::IN, "aac", &[]).expect("event");
                }
                feed(&mut h, unit, profluens_audio::time_at(index as u64 * 1024, 48_000), false);
            }
            feed(&mut h, &next_config, Timestamp::NONE, true);
            let from = profluens_audio::time_at(20 * 1024, 48_000);
            for (index, unit) in next_units.iter().enumerate() {
                let pts = from.0 + profluens_audio::time_at(index as u64 * 1024, rate).0;
                feed(&mut h, unit, Timestamp(pts), false);
            }
            out.extend(h.eos().expect("eos"));
            let what = format!("{name}, flagged {flagged}");
            assert_eq!(warnings(&mut h), 0, "{what}: the config is no sound");
            assert_eq!(announced(&h, "rate"), Some(i64::from(rate)), "{what}");
            assert_eq!(announced(&h, "channels"), Some(i64::from(channels)), "{what}");
            let split = out.iter().position(|b| b.pts.0 + 1_000 >= from.0).expect("the new sound");
            assert!(out[split].pts.0.abs_diff(from.0) < 1_000, "{what}: {:?}", out[split].pts);
            let sound = |out: &[profluens_core::buffer::Buffer]| -> Vec<u8> {
                out.iter().flat_map(|b| b.memory.data().iter().copied()).collect()
            };
            assert_eq!(sound(&out[..split]).len() % (20 * 1024), 0, "{what}: 20 whole old units");
            assert!(sound(&out[split..]) == want, "{what}: the new sound as decoded alone");
        }
    }
}
