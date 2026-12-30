//! Dual-oracle tests (`tsanalyze --json` and `ffprobe`), `profluens-libav` decoding, and
//! `profluens-probe` verification on TSDuck-authored broadcast transport streams.

#![cfg(feature = "ts_demux")]
#![allow(clippy::disallowed_methods)] // test fixtures

#[path = "common/mpegts/mod.rs"]
mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use common::{Owned, anomalies, own, pmts, run, units_of};
use profluens_containers::mpegts::time::{Step as UnwrapStep, TS_MODULUS, Unwrapper};
use profluens_containers::mpegts::{
    AnomalyKind, Codec, Config, Demux, PacketSize, UF_DATA_ALIGNED, UF_DISCONTINUITY,
    UF_RANDOM_ACCESS, UF_SCRAMBLED, anomaly_count, language_str,
};
use profluens_containers::tsdemux::TsDemux;
use profluens_core::batch::Inputs;
use profluens_core::buffer::BufferFlags;
use profluens_core::bus::BusMessage;
use profluens_core::clock::MockClock;
use profluens_core::ctx::{Ctx, SeekTarget, StreamKind};
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::Error;
use profluens_core::event::Event;
use profluens_core::fetch::drive_slice;
use profluens_core::format::{ConstraintDesc, FieldDesc, OfferDesc, Value};
use profluens_core::id::{ElementId, SinkPad, SrcPad};
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::{Pipeline, SeekMode, SeekPlan, Serves};
use profluens_core::sched::Outcome;
use profluens_core::time::Timestamp;
use profluens_core_elements::flow::Queue;
use profluens_libav::{LibavAudioDec, LibavH264Dec, LibavH265Dec};
use profluens_probe::{Caps, Kind, OpenAt, TrackKind, Want};
use profluens_video::dovi::DoviConfig;

const SECOND_NS: u64 = 1_000_000_000;

struct TsduckCase {
    stem: &'static str,
    ext: &'static str,
    packet_size: PacketSize,
    clean: bool,
}

const ALL_CASES: &[TsduckCase] = &[
    TsduckCase { stem: "mpts", ext: "ts", packet_size: PacketSize::Ts188, clean: true },
    TsduckCase {
        stem: "mpts_other_pcr_jump",
        ext: "ts",
        packet_size: PacketSize::Ts188,
        clean: true,
    },
    TsduckCase {
        stem: "m2ts_h264_aac",
        ext: "m2ts",
        packet_size: PacketSize::M2ts192,
        clean: true,
    },
    TsduckCase { stem: "fec204_h264_aac", ext: "ts", packet_size: PacketSize::Fec204, clean: true },
    TsduckCase { stem: "dvb_descriptors", ext: "ts", packet_size: PacketSize::Ts188, clean: true },
    TsduckCase { stem: "pmt_remap", ext: "ts", packet_size: PacketSize::Ts188, clean: true },
    TsduckCase { stem: "pcr_wrap", ext: "ts", packet_size: PacketSize::Ts188, clean: true },
    TsduckCase {
        stem: "impaired_loss_dup",
        ext: "ts",
        packet_size: PacketSize::Ts188,
        clean: false,
    },
    TsduckCase { stem: "scrambled_burst", ext: "ts", packet_size: PacketSize::Ts188, clean: false },
    TsduckCase { stem: "clock_reset", ext: "ts", packet_size: PacketSize::Ts188, clean: true },
];

fn fixture_path(stem: &str, ext: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/tsduck")
        .join(format!("{stem}.{ext}"))
}

fn read_bytes(stem: &str, ext: &str) -> Vec<u8> {
    let path = fixture_path(stem, ext);
    std::fs::read(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
}

fn read_text(stem: &str, ext: &str) -> String {
    let path = fixture_path(stem, ext);
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
}

// Minimal hand-written JSON reader for tsanalyze --json oracles.

#[derive(Debug, Clone, PartialEq, Eq)]
enum JsonError {
    UnexpectedEof,
    UnexpectedByte(usize, Option<u8>),
    UnknownEscape(u8),
    InvalidUnicodeEscape(usize),
    InvalidUtf8,
    InvalidNumber,
    TrailingBytes(usize),
}

#[derive(Debug, Clone, PartialEq)]
enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    fn as_object(&self) -> &BTreeMap<String, JsonValue> {
        match self {
            JsonValue::Object(map) => map,
            other => panic!("expected json object, got {other:?}"),
        }
    }

    fn as_array(&self) -> &[JsonValue] {
        match self {
            JsonValue::Array(items) => items,
            other => panic!("expected json array, got {other:?}"),
        }
    }

    fn as_u64(&self) -> u64 {
        match self {
            JsonValue::Int(val) => u64::try_from(*val).expect("non-negative integer"),
            other => panic!("expected json integer, got {other:?}"),
        }
    }

    fn as_str(&self) -> &str {
        match self {
            JsonValue::Str(text) => text,
            other => panic!("expected json string, got {other:?}"),
        }
    }

    fn field(&self, key: &str) -> &JsonValue {
        self.as_object().get(key).unwrap_or_else(|| panic!("missing json key {key:?}"))
    }

    fn opt_field(&self, key: &str) -> Option<&JsonValue> {
        self.as_object().get(key)
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self { bytes: input.as_bytes(), pos: 0 }
    }

    fn skip_ws(&mut self) {
        while let Some(&byte) = self.bytes.get(self.pos) {
            if matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), JsonError> {
        self.skip_ws();
        if self.peek() != Some(expected) {
            return Err(JsonError::UnexpectedByte(self.pos, self.peek()));
        }
        self.pos += 1;
        Ok(())
    }

    fn parse_value(&mut self) -> Result<JsonValue, JsonError> {
        self.skip_ws();
        match self.peek().ok_or(JsonError::UnexpectedEof)? {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => self.parse_string().map(JsonValue::Str),
            b't' => {
                if !self.bytes[self.pos..].starts_with(b"true") {
                    return Err(JsonError::UnexpectedByte(self.pos, self.peek()));
                }
                self.pos += 4;
                Ok(JsonValue::Bool(true))
            }
            b'f' => {
                if !self.bytes[self.pos..].starts_with(b"false") {
                    return Err(JsonError::UnexpectedByte(self.pos, self.peek()));
                }
                self.pos += 5;
                Ok(JsonValue::Bool(false))
            }
            b'n' => {
                if !self.bytes[self.pos..].starts_with(b"null") {
                    return Err(JsonError::UnexpectedByte(self.pos, self.peek()));
                }
                self.pos += 4;
                Ok(JsonValue::Null)
            }
            _ => self.parse_number(),
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, JsonError> {
        self.expect_byte(b'{')?;
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.expect_byte(b':')?;
            let value = self.parse_value()?;
            map.insert(key, value);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                other => return Err(JsonError::UnexpectedByte(self.pos, other)),
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsonValue, JsonError> {
        self.expect_byte(b'[')?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                other => return Err(JsonError::UnexpectedByte(self.pos, other)),
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, JsonError> {
        let start = self.pos;
        let slice =
            self.bytes.get(start..start + 4).ok_or(JsonError::InvalidUnicodeEscape(start))?;
        let hex = std::str::from_utf8(slice).map_err(|_| JsonError::InvalidUnicodeEscape(start))?;
        let code =
            u16::from_str_radix(hex, 16).map_err(|_| JsonError::InvalidUnicodeEscape(start))?;
        self.pos += 4;
        Ok(code)
    }

    fn parse_string(&mut self) -> Result<String, JsonError> {
        self.expect_byte(b'"')?;
        let mut out = Vec::new();
        while let Some(&byte) = self.bytes.get(self.pos) {
            self.pos += 1;
            if byte == b'"' {
                return String::from_utf8(out).map_err(|_| JsonError::InvalidUtf8);
            }
            if byte == b'\\' {
                let esc = *self.bytes.get(self.pos).ok_or(JsonError::UnexpectedEof)?;
                self.pos += 1;
                match esc {
                    b'"' => out.push(b'"'),
                    b'\\' => out.push(b'\\'),
                    b'/' => out.push(b'/'),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0C),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'u' => {
                        let first = self.parse_hex4()?;
                        let scalar = if (0xD800..=0xDBFF).contains(&first) {
                            if self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u") {
                                let saved = self.pos;
                                self.pos += 2;
                                let second = self.parse_hex4()?;
                                if (0xDC00..=0xDFFF).contains(&second) {
                                    let combined = 0x10000
                                        + ((u32::from(first - 0xD800)) << 10)
                                        + u32::from(second - 0xDC00);
                                    char::from_u32(combined).unwrap_or('\u{FFFD}')
                                } else {
                                    self.pos = saved;
                                    '\u{FFFD}'
                                }
                            } else {
                                '\u{FFFD}'
                            }
                        } else {
                            char::from_u32(u32::from(first)).unwrap_or('\u{FFFD}')
                        };
                        let mut encoded = [0u8; 4];
                        out.extend_from_slice(scalar.encode_utf8(&mut encoded).as_bytes());
                    }
                    other => return Err(JsonError::UnknownEscape(other)),
                }
            } else {
                out.push(byte);
            }
        }
        Err(JsonError::UnexpectedEof)
    }

    fn parse_number(&mut self) -> Result<JsonValue, JsonError> {
        let start = self.pos;
        let mut is_float = false;
        while let Some(&byte) = self.bytes.get(self.pos) {
            if matches!(byte, b'0'..=b'9' | b'-' | b'+') {
                self.pos += 1;
            } else if matches!(byte, b'.' | b'e' | b'E') {
                is_float = true;
                self.pos += 1;
            } else {
                break;
            }
        }
        let token = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| JsonError::InvalidNumber)?;
        if is_float {
            token.parse().map(JsonValue::Float).map_err(|_| JsonError::InvalidNumber)
        } else {
            token.parse().map(JsonValue::Int).map_err(|_| JsonError::InvalidNumber)
        }
    }
}

fn try_parse_json(input: &str) -> Result<JsonValue, JsonError> {
    let mut parser = JsonParser::new(input);
    let value = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(JsonError::TrailingBytes(parser.pos));
    }
    Ok(value)
}

fn parse_json(input: &str) -> JsonValue {
    try_parse_json(input).expect("valid json")
}

#[derive(Debug)]
struct TsduckService {
    number: u16,
    pmt_pid: u16,
    pcr_pid: u16,
    pids: Vec<u16>,
}

#[derive(Debug)]
struct TsduckPid {
    id: u16,
    total: u64,
    scrambled: u64,
    discontinuities: u64,
    duplicated: u64,
    pcr_count: u64,
    pes_count: Option<u64>,
    first_pcr: Option<u64>,
    last_pcr: Option<u64>,
    first_pts: Option<u64>,
    last_pts: Option<u64>,
    language: Option<String>,
}

#[derive(Debug)]
struct TsduckOracle {
    tsid: u16,
    total_packets: u64,
    services: Vec<TsduckService>,
    pids: Vec<TsduckPid>,
    table_versions: Vec<(u16, u8, Vec<u8>)>,
}

fn load_tsduck_oracle(stem: &str) -> TsduckOracle {
    let root = parse_json(&read_text(stem, "tsduck.json"));
    let ts_obj = root.field("ts");
    let tsid = ts_obj.field("id").as_u64() as u16;
    let total_packets = ts_obj.field("packets").field("total").as_u64();

    let services = root
        .field("services")
        .as_array()
        .iter()
        .map(|entry| TsduckService {
            number: entry.field("id").as_u64() as u16,
            pmt_pid: entry.field("pmt-pid").as_u64() as u16,
            pcr_pid: entry.field("pcr-pid").as_u64() as u16,
            pids: entry.field("pids").as_array().iter().map(|item| item.as_u64() as u16).collect(),
        })
        .collect();

    let pids = root
        .field("pids")
        .as_array()
        .iter()
        .map(|entry| {
            let packets = entry.field("packets");
            TsduckPid {
                id: entry.field("id").as_u64() as u16,
                total: packets.field("total").as_u64(),
                scrambled: packets.field("scrambled").as_u64(),
                discontinuities: packets.field("discontinuities").as_u64(),
                duplicated: packets.field("duplicated").as_u64(),
                pcr_count: packets.field("pcr").as_u64(),
                pes_count: entry.opt_field("pes").map(JsonValue::as_u64),
                first_pcr: entry.opt_field("first-pcr").map(JsonValue::as_u64),
                last_pcr: entry.opt_field("last-pcr").map(JsonValue::as_u64),
                first_pts: entry.opt_field("first-pts").map(JsonValue::as_u64),
                last_pts: entry.opt_field("last-pts").map(JsonValue::as_u64),
                language: entry.opt_field("language").map(|val| val.as_str().to_string()),
            }
        })
        .collect();

    let table_versions = root
        .field("tables")
        .as_array()
        .iter()
        .map(|entry| {
            let pid = entry.field("pid").as_u64() as u16;
            let tid = entry.field("tid").as_u64() as u8;
            let versions =
                entry.field("versions").as_array().iter().map(|val| val.as_u64() as u8).collect();
            (pid, tid, versions)
        })
        .collect();

    TsduckOracle { tsid, total_packets, services, pids, table_versions }
}

// FFprobe oracle parser.

#[derive(Debug, Clone)]
struct ProbeStream {
    index: usize,
    pid: u16,
    codec: String,
    video: bool,
    language: Option<String>,
    program: Option<u16>,
}

#[derive(Debug, Clone, Copy)]
struct ProbePacket {
    stream: usize,
    pts: i64,
    dts: i64,
    size: usize,
    pos: Option<u64>,
    key: bool,
}

fn parse_ffprobe_streams(text: &str) -> Vec<ProbeStream> {
    let mut out: Vec<ProbeStream> = Vec::new();
    let mut current_program: Option<u16> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            current_program = None;
            continue;
        }
        if !trimmed.contains("stream|") {
            continue;
        }
        let field = |key: &str| {
            trimmed
                .split('|')
                .find_map(|item| item.strip_prefix(key).and_then(|rest| rest.strip_prefix('=')))
        };
        if let Some(prog_str) = field("program_id") {
            current_program = prog_str.parse().ok();
        }
        let index: usize = field("index").expect("stream index").parse().expect("index number");
        let id_hex = field("id").expect("stream id").trim_start_matches("0x");
        let pid = u16::from_str_radix(id_hex, 16).expect("hex pid");
        let codec = field("codec_name").expect("codec_name").to_string();
        let video = field("codec_type") == Some("video");
        let language = field("tag:language").map(str::to_string);

        if let Some(existing) = out.iter_mut().find(|item| item.index == index) {
            if language.is_some() {
                existing.language = language;
            }
            if existing.program.is_none() {
                existing.program = current_program;
            }
        } else {
            out.push(ProbeStream { index, pid, codec, video, language, program: current_program });
        }
    }
    out
}

fn parse_ffprobe_packets(text: &str) -> Vec<ProbePacket> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let cols: Vec<&str> = line.split(',').collect();
            ProbePacket {
                stream: cols[0].parse().expect("stream index"),
                pts: cols[1].parse().expect("pts"),
                dts: cols[2].parse().expect("dts"),
                size: cols[3].parse().expect("size"),
                pos: cols[4].parse().ok(),
                key: cols[5].starts_with('K'),
            }
        })
        .collect()
}

fn expected_codec(name: &str) -> Codec {
    match name {
        "h264" => Codec::H264,
        "hevc" => Codec::Hevc,
        "mpeg2video" => Codec::Mpeg2Video,
        "aac" => Codec::AacAdts,
        "ac3" => Codec::Ac3,
        "eac3" => Codec::Eac3,
        "mp2" => Codec::MpegAudio,
        "dvb_subtitle" => Codec::DvbSubtitle,
        "dvb_teletext" => Codec::Teletext,
        other => panic!("unexpected ffprobe codec {other}"),
    }
}

fn raw33(ticks: i64) -> u64 {
    ticks.rem_euclid(TS_MODULUS as i64) as u64
}

fn run_chunked_demux(config: Config, data: &[u8], chunk_size: usize) -> (Vec<Owned>, Demux) {
    let mut demux = Demux::new(config).expect("valid config");
    let mut events = Vec::new();
    for chunk in data.chunks(chunk_size.max(1)) {
        let mut slice = chunk;
        while let Some(event) = demux.poll(&mut slice) {
            events.push(own(event));
        }
    }
    demux.finish();
    let mut empty = &[][..];
    while let Some(event) = demux.poll(&mut empty) {
        events.push(own(event));
    }
    (events, demux)
}

// Pipeline helpers for TsDemux and profluens-libav decode tests.

static BYTES_OFFER: [OfferDesc; 1] = [OfferDesc::any("bytes")];
static SRC_PADS: [PadDesc; 1] = [PadDesc { name: "src", offers: &BYTES_OFFER }];
static SRC_DESC: ElementDesc = ElementDesc {
    name: "tsduck_src",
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

struct SliceSrc {
    data: Vec<u8>,
    chunk: usize,
    offset: usize,
    pull: bool,
}

impl SliceSrc {
    const OUT: SrcPad = SrcPad(0);

    fn new(data: Vec<u8>, chunk: usize) -> Self {
        Self { data, chunk, offset: 0, pull: false }
    }

    fn pulled(data: Vec<u8>) -> Self {
        Self { data, chunk: 4096, offset: 0, pull: true }
    }
}

impl Element for SliceSrc {
    fn desc(&self) -> &'static ElementDesc {
        &SRC_DESC
    }

    fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.pull {
            ctx.publish_serves(Serves::FILE);
        }
        Ok(())
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        if self.pull {
            ctx.offer_ranges(Self::OUT);
        }
        Ok(())
    }

    fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
        if ctx.pulled(Self::OUT) {
            while let Some(ask) = ctx.next_ask(Self::OUT) {
                let mut buffer = ask.buf;
                let from = (ask.offset as usize).min(self.data.len());
                let take =
                    (ask.len as usize).min(self.data.len() - from).min(buffer.memory.capacity());
                buffer.memory.as_mut_full()[..take].copy_from_slice(&self.data[from..from + take]);
                buffer.memory.set_len(take);
                ctx.serve(Self::OUT, ask.tag, buffer);
            }
            return Ok(if ctx.asks_over(Self::OUT) { Flow::Eos } else { Flow::Ok });
        }
        if self.offset >= self.data.len() {
            return Ok(Flow::Eos);
        }
        let Some(mut buffer) = ctx.try_alloc() else {
            return Ok(Flow::Ok);
        };
        let take = self.chunk.min(buffer.memory.capacity()).min(self.data.len() - self.offset);
        buffer.memory.as_mut_full()[..take]
            .copy_from_slice(&self.data[self.offset..self.offset + take]);
        buffer.memory.set_len(take);
        self.offset += take;
        ctx.out(Self::OUT).push(buffer);
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) && !ctx.pulled(Self::OUT) {
            let target =
                ctx.seek_target().unwrap_or(SeekTarget { to_byte: 0, at: Timestamp::ZERO });
            self.offset = (target.to_byte as usize).min(self.data.len());
        }
        Ok(())
    }
}

static ANY_CONSTRAINT: ConstraintDesc = ConstraintDesc::Any;
static AAC_FIELDS: [FieldDesc; 2] = [
    FieldDesc { field: "rate", allowed: ANY_CONSTRAINT, preferred: None },
    FieldDesc { field: "channels", allowed: ANY_CONSTRAINT, preferred: None },
];
static REC_OFFERS: [OfferDesc; 11] = [
    OfferDesc::any("h264/annexb"),
    OfferDesc::any("h265/annexb"),
    OfferDesc::any("mpeg1"),
    OfferDesc::any("mpeg2"),
    OfferDesc::any("mpeg4/asp"),
    OfferDesc::any("subtitle/dvb"),
    OfferDesc { family: "aac", fields: &AAC_FIELDS },
    OfferDesc::any("ac3"),
    OfferDesc::any("eac3"),
    OfferDesc::any("mp3"),
    OfferDesc::any("bytes"),
];
static REC_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &REC_OFFERS }];
static REC_DESC: ElementDesc = ElementDesc {
    name: "tsduck_recsink",
    sinks: &REC_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

#[derive(Default, Debug, Clone, PartialEq, Eq)]
struct Recorded {
    units: Vec<(Option<u64>, usize, u32)>,
    hashes: Vec<u64>,
    luma_extrema: Vec<(u8, u8)>,
    nonzero_frames: usize,
    bytes: Vec<u8>,
    dovi: Option<i64>,
    family: Option<String>,
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

struct RecSink {
    recorded: Arc<Mutex<Recorded>>,
    clear_on_flush: bool,
}

impl RecSink {
    const IN: SinkPad = SinkPad(0);

    fn keeping(recorded: Arc<Mutex<Recorded>>) -> Self {
        Self { recorded, clear_on_flush: false }
    }

    fn clearing_on_flush(recorded: Arc<Mutex<Recorded>>) -> Self {
        Self { recorded, clear_on_flush: true }
    }
}

impl Element for RecSink {
    fn desc(&self) -> &'static ElementDesc {
        &REC_DESC
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut guard = self.recorded.lock().unwrap();
        while let Some(buffer) = inputs.pop() {
            guard.bytes.extend_from_slice(buffer.memory.data());
            guard.units.push((buffer.pts.nanos(), buffer.memory.len(), buffer.flags.0));
        }
        Ok(Flow::Ok)
    }

    fn event(&mut self, ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) && self.clear_on_flush {
            let mut guard = self.recorded.lock().unwrap();
            guard.units.clear();
            guard.bytes.clear();
        }
        if let Event::FormatChange(format) = event {
            let mut guard = self.recorded.lock().unwrap();
            guard.family = ctx.family_name(format.family).map(str::to_string);
            if let Some(Value::Int(packed)) =
                ctx.field_id(profluens_video::color::FIELD_DOVI).and_then(|id| format.get(id))
            {
                guard.dovi = Some(packed);
            }
        }
        Ok(())
    }
}

static WILD_OFFER: [OfferDesc; 1] = [OfferDesc::wildcard()];
static RAW_PADS: [PadDesc; 1] = [PadDesc { name: "sink", offers: &WILD_OFFER }];
static RAW_DESC: ElementDesc = ElementDesc {
    name: "tsduck_rawsink",
    sinks: &RAW_PADS,
    srcs: &[],
    props: &[],
    sched: SchedHint::Active,
    inputs: InputPolicy::Any,
    latency: LatencyDesc::NONE,
    make_default: None,
    io: false,
    couplings: &[],
};

struct RawSink {
    recorded: Arc<Mutex<Recorded>>,
    y_plane_len: usize,
}

impl RawSink {
    const IN: SinkPad = SinkPad(0);

    fn video(recorded: Arc<Mutex<Recorded>>, y_plane_len: usize) -> Self {
        Self { recorded, y_plane_len }
    }

    fn audio(recorded: Arc<Mutex<Recorded>>) -> Self {
        Self { recorded, y_plane_len: 0 }
    }
}

impl Element for RawSink {
    fn desc(&self) -> &'static ElementDesc {
        &RAW_DESC
    }

    fn process(&mut self, _ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        let mut guard = self.recorded.lock().unwrap();
        while let Some(buffer) = inputs.pop() {
            let payload = buffer.memory.data();
            guard.hashes.push(fnv1a_64(payload));
            if self.y_plane_len > 0 && payload.len() >= self.y_plane_len {
                let y_plane = &payload[..self.y_plane_len];
                let min_luma = y_plane.iter().copied().min().unwrap_or(0);
                let max_luma = y_plane.iter().copied().max().unwrap_or(0);
                guard.luma_extrema.push((min_luma, max_luma));
            }
            if payload.iter().any(|&byte| byte != 0) {
                guard.nonzero_frames += 1;
            }
            guard.units.push((buffer.pts.nanos(), payload.len(), buffer.flags.0));
        }
        Ok(Flow::Ok)
    }
}

fn run_tsdemux(
    data: &[u8],
    chunk: usize,
    program: Option<u16>,
) -> Vec<(StreamKind, &'static str, Recorded)> {
    let mut pipeline = Pipeline::new();
    let src = pipeline.add(SliceSrc::new(data.to_vec(), chunk));
    let mut demux_elem = TsDemux::new(data.to_vec());
    if let Some(number) = program {
        demux_elem = demux_elem.program(number);
    }
    let demux = pipeline.add(demux_elem);
    pipeline.link(src.src(SliceSrc::OUT), demux.sink(TsDemux::IN)).expect("link src to demux");
    pipeline.set_select_all(true);
    let added = pipeline.preroll().expect("preroll").srcs;
    let streams: Vec<(StreamKind, &'static str)> =
        pipeline.streams(demux).iter().map(|stream| (stream.kind, stream.codec)).collect();

    let mut sinks = Vec::new();
    for (idx, pad_ref) in added.iter().enumerate() {
        let recorded = Arc::new(Mutex::new(Recorded::default()));
        let sink = pipeline.add(RecSink::keeping(Arc::clone(&recorded)));
        pipeline
            .link(pad_ref.element.src(pad_ref.pad), sink.sink(RecSink::IN))
            .expect("link demux to recsink");
        sinks.push((idx, recorded));
    }
    pipeline.run().expect("pipeline run");
    sinks
        .into_iter()
        .map(|(idx, recorded)| (streams[idx].0, streams[idx].1, recorded.lock().unwrap().clone()))
        .collect()
}

fn run_libav_decode(
    data: &[u8],
    program: Option<u16>,
    chunk: usize,
) -> (Recorded, Recorded, Vec<String>) {
    let mut pipeline = Pipeline::new();
    let src = pipeline.add(SliceSrc::new(data.to_vec(), chunk));
    let mut demux_elem = TsDemux::new(data.to_vec());
    if let Some(number) = program {
        demux_elem = demux_elem.program(number);
    }
    let demux = pipeline.add(demux_elem);
    pipeline.link(src.src(SliceSrc::OUT), demux.sink(TsDemux::IN)).expect("link src");
    pipeline.set_select_all(false);
    let _ = pipeline.preroll().expect("preroll");

    let streams: Vec<(u32, StreamKind, &'static str)> = pipeline
        .streams(demux)
        .iter()
        .enumerate()
        .map(|(idx, stream)| (idx as u32, stream.kind, stream.codec))
        .collect();

    let video_rec = Arc::new(Mutex::new(Recorded::default()));
    let audio_rec = Arc::new(Mutex::new(Recorded::default()));
    let mut wired_video = false;
    let mut wired_audio = false;

    for (stream_idx, kind, codec) in streams {
        if kind == StreamKind::Video && !wired_video {
            let pad = pipeline.select(demux, stream_idx).expect("select video");
            let (dec_id, dec_in, dec_out): (ElementId, SinkPad, SrcPad) = match codec {
                "h264/annexb" => {
                    (pipeline.add(LibavH264Dec::new()), LibavH264Dec::IN, LibavH264Dec::OUT)
                }
                "h265/annexb" => {
                    (pipeline.add(LibavH265Dec::new()), LibavH265Dec::IN, LibavH265Dec::OUT)
                }
                other => panic!("unsupported video codec {other}"),
            };
            let queue = pipeline.add(Queue::new());
            let sink = pipeline.add(RawSink::video(Arc::clone(&video_rec), 128 * 96));
            pipeline.link(demux.src(pad), queue.sink(Queue::IN)).expect("link video queue");
            pipeline.link(queue.src(Queue::OUT), dec_id.sink(dec_in)).expect("link video dec");
            pipeline.link(dec_id.src(dec_out), sink.sink(RawSink::IN)).expect("link video sink");
            wired_video = true;
        } else if kind == StreamKind::Audio && !wired_audio {
            let pad = pipeline.select(demux, stream_idx).expect("select audio");
            let dec = match codec {
                "aac" => LibavAudioDec::aac(),
                "ac3" | "eac3" => LibavAudioDec::ac3(),
                "mp3" => LibavAudioDec::mp3(),
                other => panic!("unsupported audio codec {other}"),
            };
            let queue = pipeline.add(Queue::new());
            let dec_id = pipeline.add(dec);
            let sink = pipeline.add(RawSink::audio(Arc::clone(&audio_rec)));
            pipeline.link(demux.src(pad), queue.sink(Queue::IN)).expect("link audio queue");
            pipeline
                .link(queue.src(Queue::OUT), dec_id.sink(LibavAudioDec::IN))
                .expect("link audio dec");
            pipeline
                .link(dec_id.src(LibavAudioDec::OUT), sink.sink(RawSink::IN))
                .expect("link audio sink");
            wired_audio = true;
        }
    }
    assert!(wired_video && wired_audio, "expected both video and audio streams");

    pipeline.run().expect("decode run");
    let mut warnings = Vec::new();
    while let Some(message) = pipeline.bus().try_recv() {
        match message {
            BusMessage::Warning { error, .. } | BusMessage::Error { error, .. } => {
                warnings.push(error.to_string());
            }
            _ => {}
        }
    }
    let video_out = video_rec.lock().unwrap().clone();
    let audio_out = audio_rec.lock().unwrap().clone();
    (video_out, audio_out, warnings)
}

fn ticks_to_ns(ticks: i64, origin: i64) -> u64 {
    (i128::from(ticks) * 100_000 / 9 - i128::from(origin) * 100_000 / 9).max(0) as u64
}

// Section 1 JSON reader self-test and mpegts Demux vs tsanalyze JSON oracle.

#[test]
fn json_reader_parses_nested_tsanalyze_shapes() {
    let sample = r#"{"a": [1, -2, true, false, null, "hi\"x"], "b": {"c": 3.5}, "u": "caf\u00e9", "raw": "café 日本語", "clef": "\uD834\uDD1E"}"#;
    let parsed = parse_json(sample);
    assert_eq!(parsed.field("a").as_array()[0].as_u64(), 1);
    assert_eq!(parsed.field("a").as_array()[5].as_str(), "hi\"x");
    assert_eq!(parsed.field("b").field("c"), &JsonValue::Float(3.5));
    assert_eq!(parsed.field("u").as_str(), "café");
    assert_eq!(parsed.field("raw").as_str(), "café 日本語");
    assert_eq!(parsed.field("clef").as_str(), "\u{1D11E}");
    assert_eq!(try_parse_json("\"\\u12\""), Err(JsonError::InvalidUnicodeEscape(3)));
    assert_eq!(try_parse_json("\"\\u12"), Err(JsonError::InvalidUnicodeEscape(3)));
    assert_eq!(parse_json("\"\\uD834x\"").as_str(), "\u{FFFD}x");
}

#[test]
fn every_tsduck_fixture_matches_tsanalyze_json_oracle() {
    for case in ALL_CASES {
        let data = read_bytes(case.stem, case.ext);
        let oracle = load_tsduck_oracle(case.stem);
        let (events, demux) = run_chunked_demux(Config::default(), &data, usize::MAX);
        let stats = *demux.stats();

        assert_eq!(stats.bytes, data.len() as u64, "{} byte count", case.stem);
        assert_eq!(demux.packet_size(), Some(case.packet_size), "{} packet size", case.stem);
        assert_eq!(stats.packets, oracle.total_packets, "{} total packets", case.stem);

        let expected_framing = match case.packet_size {
            PacketSize::Ts188 => 0,
            PacketSize::M2ts192 => stats.packets * 4,
            PacketSize::Fec204 => stats.packets * 16,
        };
        assert_eq!(stats.framing_bytes, expected_framing, "{} framing bytes", case.stem);

        let oracle_nulls = oracle.pids.iter().find(|pid| pid.id == 8191).map_or(0, |pid| pid.total);
        assert_eq!(stats.null_packets, oracle_nulls, "{} null packets", case.stem);

        let oracle_scrambled: u64 = oracle.pids.iter().map(|pid| pid.scrambled).sum();
        assert_eq!(stats.scrambled_packets, oracle_scrambled, "{} scrambled packets", case.stem);
        assert_eq!(demux.transport_stream_id(), Some(oracle.tsid), "{} tsid", case.stem);

        let programs = demux.programs();
        assert_eq!(programs.len(), oracle.services.len(), "{} program count", case.stem);
        for service in &oracle.services {
            let program = programs
                .iter()
                .find(|prog| prog.number == service.number)
                .unwrap_or_else(|| panic!("{} missing program {}", case.stem, service.number));
            assert!(program.mapped, "{} program {} mapped", case.stem, service.number);
            assert_eq!(program.pmt_pid, service.pmt_pid, "{} pmt pid", case.stem);
            assert_eq!(program.pcr_pid, service.pcr_pid, "{} pcr pid", case.stem);

            // Every elementary stream reported by Demux must appear in the service's PID list.
            let streams = demux.streams(program);
            for stream in streams {
                assert!(
                    service.pids.contains(&stream.pid),
                    "{} stream pid {:#x} not in service {:?}",
                    case.stem,
                    stream.pid,
                    service.pids
                );
                if let Some(pid_info) = oracle.pids.iter().find(|entry| entry.id == stream.pid)
                    && let Some(ref expected_lang) = pid_info.language
                {
                    assert_eq!(
                        language_str(stream),
                        Some(expected_lang.as_str()),
                        "{} pid {:#x} language",
                        case.stem,
                        stream.pid
                    );
                }
            }
        }

        // Verify PAT and PMT table versions reported by tsanalyze match Demux events.
        let demux_pmts = pmts(&events);
        for &(pid, tid, ref expected_versions) in &oracle.table_versions {
            if tid == 0 {
                let mut observed: Vec<u8> = events
                    .iter()
                    .filter_map(|event| match event {
                        Owned::Pat { version, .. } => Some(*version),
                        _ => None,
                    })
                    .collect();
                observed.sort_unstable();
                observed.dedup();
                assert_eq!(observed, *expected_versions, "{} PAT versions", case.stem);
            } else if tid == 2 {
                let mut observed: Vec<u8> = demux_pmts
                    .iter()
                    .filter(|(prog, _)| prog.pmt_pid == pid)
                    .map(|(prog, _)| prog.version)
                    .collect();
                observed.sort_unstable();
                observed.dedup();
                assert_eq!(
                    observed, *expected_versions,
                    "{} PMT versions on pid {pid:#x}",
                    case.stem
                );
            }
        }

        // Verify per-PID PCR and PES counts and boundary timestamps on clean fixtures.
        if case.clean {
            for pid_info in &oracle.pids {
                let pcrs: Vec<u64> = events
                    .iter()
                    .filter_map(|event| match event {
                        Owned::Pcr { pid, pcr, .. } if *pid == pid_info.id => Some(*pcr),
                        _ => None,
                    })
                    .collect();
                assert_eq!(
                    pcrs.len() as u64,
                    pid_info.pcr_count,
                    "{} pid {:#x} PCR count",
                    case.stem,
                    pid_info.id
                );
                if let Some(expected_first) = pid_info.first_pcr {
                    assert_eq!(
                        pcrs.first().copied(),
                        Some(expected_first),
                        "{} pid {:#x} first PCR",
                        case.stem,
                        pid_info.id
                    );
                }
                if let Some(expected_last) = pid_info.last_pcr {
                    assert_eq!(
                        pcrs.last().copied(),
                        Some(expected_last),
                        "{} pid {:#x} last PCR",
                        case.stem,
                        pid_info.id
                    );
                }

                if let Some(expected_pes) = pid_info.pes_count {
                    let pid_units = units_of(&events, pid_info.id);
                    assert_eq!(
                        pid_units.len() as u64,
                        expected_pes,
                        "{} pid {:#x} PES count",
                        case.stem,
                        pid_info.id
                    );
                    let pts_list: Vec<u64> = pid_units.iter().filter_map(|unit| unit.pts).collect();
                    if let Some(expected_first) = pid_info.first_pts {
                        assert_eq!(
                            pts_list.first().copied(),
                            Some(expected_first),
                            "{} pid {:#x} first PTS",
                            case.stem,
                            pid_info.id
                        );
                    }
                    if let Some(expected_last) = pid_info.last_pts {
                        assert_eq!(
                            pts_list.last().copied(),
                            Some(expected_last),
                            "{} pid {:#x} last PTS",
                            case.stem,
                            pid_info.id
                        );
                    }
                }
            }
        }

        // Verify anomaly expectations against tsanalyze counters.
        if case.clean {
            assert_eq!(anomalies(&events), [], "{} should have zero anomalies", case.stem);
        } else if case.stem == "impaired_loss_dup" {
            let oracle_disc: u64 = oracle.pids.iter().map(|pid| pid.discontinuities).sum();
            let oracle_dup: u64 = oracle.pids.iter().map(|pid| pid.duplicated).sum();
            assert_eq!(oracle_disc, 1);
            assert_eq!(oracle_dup, 1);
            assert_eq!(anomaly_count(&stats, AnomalyKind::ContinuityLoss), 1);
            assert_eq!(anomaly_count(&stats, AnomalyKind::Duplicate), 1);
        } else if case.stem == "scrambled_burst" {
            assert!(oracle_scrambled > 50);
            assert_eq!(anomaly_count(&stats, AnomalyKind::Scrambled), 2);
            assert_eq!(anomaly_count(&stats, AnomalyKind::ContinuityLoss), 0);
        }

        // Verify M2TS 30-bit 27 MHz arrival timestamps are present and monotonically advancing
        // in file-offset order (PES events emit their starting packet's arrival when closed).
        if case.packet_size == PacketSize::M2ts192 {
            let pcr_arrivals: Vec<u32> = events
                .iter()
                .filter_map(|event| match event {
                    Owned::Pcr { arrival: Some(ats), .. } => Some(*ats),
                    _ => None,
                })
                .collect();
            assert!(pcr_arrivals.len() > 10, "expected M2TS PCR arrival timestamps");
            assert!(
                pcr_arrivals.windows(2).all(|pair| pair[1] >= pair[0]),
                "M2TS PCR arrivals must be monotonically non-decreasing"
            );
            assert!(
                pcr_arrivals.last() > pcr_arrivals.first(),
                "M2TS PCR arrivals must advance across the clip"
            );

            let mut by_offset: Vec<(u64, u32)> = events
                .iter()
                .filter_map(|event| match event {
                    Owned::Pcr { offset, arrival: Some(ats), .. } => Some((*offset, *ats)),
                    Owned::Pes(unit) => unit.arrival.map(|ats| (unit.offset, ats)),
                    _ => None,
                })
                .collect();
            by_offset.sort_unstable_by_key(|&(offset, _)| offset);
            assert!(by_offset.len() > 20, "expected M2TS arrival timestamps");
            assert!(by_offset.iter().any(|&(_, ats)| ats > 0), "M2TS arrivals must be non-zero");
            assert!(
                by_offset.windows(2).all(|pair| pair[1].1 >= pair[0].1),
                "M2TS arrivals must be monotonically non-decreasing in packet order"
            );
            assert!(
                by_offset.last().unwrap().1 > by_offset.first().unwrap().1,
                "M2TS arrivals must advance across the clip"
            );
        }
    }
}

#[test]
fn dvb_descriptors_fixture_exposes_all_broadcast_metadata() {
    let data = read_bytes("dvb_descriptors", "ts");
    let (events, stats) = run(Config::default(), &data);
    assert_eq!(anomalies(&events), []);
    assert_eq!(stats.packets, 261);

    let maps = pmts(&events);
    assert_eq!(maps.len(), 1);
    let (program, streams) = maps[0];
    assert_eq!(program.registration, u32::from_be_bytes(*b"HDMV"));
    assert_eq!(streams.len(), 4);

    let hevc = streams.iter().find(|item| item.pid == 0x0100).expect("HEVC video stream");
    assert_eq!(hevc.codec, Codec::Hevc);
    assert_eq!(hevc.hdr_wcg_idc, 2, "HEVC_video_descriptor HDR_WCG_idc=2");
    assert_eq!(hevc.dovi_len, 5, "Dolby Vision 0xB0 descriptor");
    assert_eq!(&hevc.dovi[..5], &[0x01, 0x00, 0x10, 0x35, 0x10]);

    let eac3 = streams.iter().find(|item| item.pid == 0x0101).expect("DVB E-AC-3 audio stream");
    assert_eq!(eac3.stream_type, 0x06);
    assert_eq!(eac3.codec, Codec::Eac3);
    assert_eq!(language_str(eac3), Some("fra"));

    let dvb_sub = streams.iter().find(|item| item.pid == 0x0102).expect("DVB subtitle stream");
    assert_eq!(dvb_sub.stream_type, 0x06);
    assert_eq!(dvb_sub.codec, Codec::DvbSubtitle);
    assert_eq!(language_str(dvb_sub), Some("nor"));
    assert_eq!(dvb_sub.subtitling_type, 0x10);
    assert_eq!((dvb_sub.composition_page, dvb_sub.ancillary_page), (1, 2));

    let teletext = streams.iter().find(|item| item.pid == 0x0103).expect("DVB teletext stream");
    assert_eq!(teletext.stream_type, 0x06);
    assert_eq!(teletext.codec, Codec::Teletext);
    assert_eq!(language_str(teletext), Some("eng"));

    // Verify Dolby Vision record propagates through TsDemux FormatChange.
    let ts_tracks = run_tsdemux(&data, 4096, None);
    let video_track =
        ts_tracks.iter().find(|(kind, _, _)| *kind == StreamKind::Video).expect("video track");
    let packed = video_track.2.dovi.expect("TsDemux FormatChange carries DOVI");
    let dovi_cfg = DoviConfig::unpack(packed);
    assert_eq!(
        (
            dovi_cfg.profile,
            dovi_cfg.level,
            dovi_cfg.rpu,
            dovi_cfg.el,
            dovi_cfg.bl,
            dovi_cfg.compat_id
        ),
        (8, 6, true, false, true, 1)
    );
}

// Section 2 mpegts Demux and TsDemux vs ffprobe oracle and chunking invariance.

#[test]
fn clean_tsduck_fixtures_match_ffprobe_oracle() {
    let clean_stems = [
        ("mpts", "ts", PacketSize::Ts188),
        ("mpts_other_pcr_jump", "ts", PacketSize::Ts188),
        ("m2ts_h264_aac", "m2ts", PacketSize::M2ts192),
        ("fec204_h264_aac", "ts", PacketSize::Fec204),
        ("dvb_descriptors", "ts", PacketSize::Ts188),
        ("pmt_remap", "ts", PacketSize::Ts188),
        ("pcr_wrap", "ts", PacketSize::Ts188),
        ("clock_reset", "ts", PacketSize::Ts188),
    ];

    for (stem, ext, packet_size) in clean_stems {
        let data = read_bytes(stem, ext);
        let (events, stats) = run(Config::default(), &data);
        assert_eq!(anomalies(&events), [], "{stem} clean");

        let oracle_streams = parse_ffprobe_streams(&read_text(stem, "streams.txt"));
        let oracle_packets = parse_ffprobe_packets(&read_text(stem, "packets.csv"));
        let maps = pmts(&events);

        let mut streams_by_pid = BTreeMap::new();
        for (_, list) in &maps {
            for &stream_info in *list {
                streams_by_pid.insert(stream_info.pid, stream_info);
            }
        }
        assert_eq!(streams_by_pid.len(), oracle_streams.len(), "{stem} stream count");

        for oracle_stream in &oracle_streams {
            let info = streams_by_pid
                .get(&oracle_stream.pid)
                .unwrap_or_else(|| panic!("{stem} missing pid {:#x}", oracle_stream.pid));
            assert_eq!(info.codec, expected_codec(&oracle_stream.codec), "{stem} codec");
            assert_eq!(
                language_str(info),
                oracle_stream.language.as_deref(),
                "{stem} pid {:#x} language",
                oracle_stream.pid
            );

            let packets: Vec<&ProbePacket> =
                oracle_packets.iter().filter(|pkt| pkt.stream == oracle_stream.index).collect();
            let ours = units_of(&events, oracle_stream.pid);
            let mut cursor = 0usize;
            for (unit_idx, unit) in ours.iter().enumerate() {
                let ctx = format!("{stem} pid {:#x} unit {unit_idx}", oracle_stream.pid);
                let first = packets.get(cursor).unwrap_or_else(|| panic!("{ctx} past oracle"));
                let pts = unit.pts.unwrap_or_else(|| panic!("{ctx} missing pts"));
                assert_eq!(pts, raw33(first.pts), "{ctx} pts");
                assert_eq!(unit.dts.unwrap_or(pts), raw33(first.dts), "{ctx} dts");

                // FFmpeg reports pos 16 bytes early on RS204 due to trailing parity skip.
                if let Some(oracle_pos) = first.pos {
                    let expected_pos = match packet_size {
                        PacketSize::Fec204 => oracle_pos + 16,
                        _ => oracle_pos,
                    };
                    assert_eq!(unit.offset, expected_pos, "{ctx} offset");
                }

                let mut total_size = 0usize;
                let mut run_len = 0usize;
                while total_size < unit.payload.len() {
                    let pkt = packets.get(cursor).unwrap_or_else(|| panic!("{ctx} size past end"));
                    total_size += pkt.size;
                    cursor += 1;
                    run_len += 1;
                }
                assert_eq!(total_size, unit.payload.len(), "{ctx} payload size");
                if oracle_stream.video {
                    assert_eq!(run_len, 1, "{ctx} single access unit");
                    assert_eq!(unit.flags & UF_RANDOM_ACCESS != 0, first.key, "{ctx} key flag");
                }
                let allowed_flags = if (stem == "mpts_other_pcr_jump"
                    && oracle_stream.pid == 0x0301)
                    || (stem == "clock_reset" && oracle_stream.pid == 0x0100)
                {
                    UF_RANDOM_ACCESS | UF_DATA_ALIGNED | UF_DISCONTINUITY
                } else {
                    UF_RANDOM_ACCESS | UF_DATA_ALIGNED
                };
                assert_eq!(unit.flags & !allowed_flags, 0, "{ctx} flags");
            }
            assert_eq!(
                cursor,
                packets.len(),
                "{stem} pid {:#x} covered all oracle packets",
                oracle_stream.pid
            );
        }
        assert!(stats.pes_units > 0);
    }
}

#[test]
fn chunking_invariance_holds_across_all_tsduck_fixtures() {
    let chunk_sizes = [1usize, 188, 192, 204, 777, 4096];
    for case in ALL_CASES {
        let data = read_bytes(case.stem, case.ext);
        let (baseline_events, baseline_demux) =
            run_chunked_demux(Config::default(), &data, usize::MAX);
        let baseline_stats = *baseline_demux.stats();
        for chunk in chunk_sizes {
            let (events, demux) = run_chunked_demux(Config::default(), &data, chunk);
            assert_eq!(events, baseline_events, "{} events diverged at chunk {chunk}", case.stem);
            assert_eq!(
                *demux.stats(),
                baseline_stats,
                "{} stats diverged at chunk {chunk}",
                case.stem
            );
        }
    }

    // Also verify TsDemux chunk invariance across 188, 192, and 204 framing.
    for (stem, ext, prog) in [
        ("mpts", "ts", Some(101)),
        ("mpts", "ts", Some(202)),
        ("m2ts_h264_aac", "m2ts", None),
        ("fec204_h264_aac", "ts", None),
        ("pmt_remap", "ts", None),
    ] {
        let data = read_bytes(stem, ext);
        let whole = run_tsdemux(&data, 1 << 16, prog);
        for chunk in [192usize, 204, 777] {
            assert_eq!(
                run_tsdemux(&data, chunk, prog),
                whole,
                "TsDemux {stem} prog {prog:?} diverged at chunk {chunk}"
            );
        }
    }
}

#[test]
fn mpts_program_101_is_unaffected_by_program_202_pcr_jump() {
    let smooth_bytes = read_bytes("mpts", "ts");
    let jumped_bytes = read_bytes("mpts_other_pcr_jump", "ts");

    let smooth_101 = run_tsdemux(&smooth_bytes, 4096, Some(101));
    let jumped_101 = run_tsdemux(&jumped_bytes, 4096, Some(101));
    assert_eq!(
        smooth_101, jumped_101,
        "program 101 must be bit-identical despite program 202 jump"
    );

    // Verify program 101 timestamps match ffprobe's program 101 packets exactly.
    let oracle_streams = parse_ffprobe_streams(&read_text("mpts_other_pcr_jump", "streams.txt"));
    let oracle_packets = parse_ffprobe_packets(&read_text("mpts_other_pcr_jump", "packets.csv"));
    let p101_indices: Vec<usize> = oracle_streams
        .iter()
        .filter(|stream| stream.program == Some(101))
        .map(|stream| stream.index)
        .collect();
    assert_eq!(p101_indices.len(), 2);

    let p101_packets: Vec<&ProbePacket> =
        oracle_packets.iter().filter(|pkt| p101_indices.contains(&pkt.stream)).collect();
    let origin = p101_packets.iter().map(|pkt| pkt.dts).min().expect("origin");

    let video_packets: Vec<&ProbePacket> =
        oracle_packets.iter().filter(|pkt| pkt.stream == p101_indices[0]).collect();
    let expected_video_pts: Vec<Option<u64>> =
        video_packets.iter().map(|pkt| Some(ticks_to_ns(pkt.pts, origin))).collect();
    let actual_video_pts: Vec<Option<u64>> =
        jumped_101[0].2.units.iter().map(|unit| unit.0).collect();
    assert_eq!(actual_video_pts, expected_video_pts, "program 101 video pts vs ffprobe");

    // Program 202 itself must still demux cleanly across its +10s PCR discontinuity.
    let jumped_202 = run_tsdemux(&jumped_bytes, 4096, Some(202));
    assert_eq!(jumped_202.len(), 2);
    assert_eq!(jumped_202[0].2.units.len(), 30);
    let stamps_202: Vec<u64> = jumped_202[0].2.units.iter().filter_map(|unit| unit.0).collect();
    assert!(stamps_202.windows(2).all(|pair| pair[0] <= pair[1]), "program 202 pts monotonic");
}

#[test]
fn pmt_remap_follows_audio_pid_move_without_loss() {
    let remap_bytes = read_bytes("pmt_remap", "ts");
    let oracle = load_tsduck_oracle("pmt_remap");
    let (events, stats) = run(Config::default(), &remap_bytes);
    assert_eq!(anomalies(&events), []);
    assert_eq!(stats.packets, oracle.total_packets);

    let maps = pmts(&events);
    let versions: Vec<u8> = maps.iter().map(|(prog, _)| prog.version).collect();
    assert_eq!(versions, vec![0, 1], "PMT version bumped from 0 to 1");

    let old_audio = units_of(&events, 0x0101);
    let new_audio = units_of(&events, 0x0111);
    assert!(!old_audio.is_empty(), "audio units on original PID 0x0101");
    assert!(!new_audio.is_empty(), "audio units on remapped PID 0x0111");

    // TsDemux follows the remap on a single audio pad matching the full unremapped FEC204 clip.
    let remap_tracks = run_tsdemux(&remap_bytes, 4096, None);
    let ref_tracks = run_tsdemux(&read_bytes("fec204_h264_aac", "ts"), 4096, None);
    assert_eq!(remap_tracks.len(), 2);
    assert_eq!(
        remap_tracks[0].2.units, ref_tracks[0].2.units,
        "video unchanged across audio remap"
    );
    assert_eq!(
        remap_tracks[1].2.bytes, ref_tracks[1].2.bytes,
        "audio bytes preserved across remap"
    );
    assert_eq!(
        remap_tracks[1].2.units, ref_tracks[1].2.units,
        "audio timestamps preserved across remap"
    );
}

#[test]
fn pcr_wrap_unwraps_continuously_across_33bit_rollover() {
    let data = read_bytes("pcr_wrap", "ts");
    let (events, stats) = run(Config::default(), &data);
    assert_eq!(anomalies(&events), []);
    assert_eq!(stats.packets, 218);

    let video_units = units_of(&events, 0x0100);
    let raw_pts: Vec<u64> = video_units.iter().map(|unit| unit.pts.expect("pts")).collect();
    assert!(raw_pts.windows(2).any(|pair| pair[1] + TS_MODULUS / 2 < pair[0]), "PTS wraps 2^33");

    let mut unwrapper = Unwrapper::for_timestamps();
    let mut rollovers = 0usize;
    for pts in raw_pts {
        let result = unwrapper.unwrap(pts);
        assert_ne!(result.step, UnwrapStep::Discontinuity);
        assert_ne!(result.step, UnwrapStep::Backward);
        rollovers += usize::from(result.step == UnwrapStep::Rollover);
    }
    assert_eq!(rollovers, 1);

    let tracks = run_tsdemux(&data, 4096, None);
    let stamps: Vec<u64> = tracks[0].2.units.iter().filter_map(|unit| unit.0).collect();
    assert_eq!(stamps.len(), 30);
    assert!(stamps.windows(2).all(|pair| pair[0] < pair[1]), "TsDemux unwrapped PTS monotonic");
    let span = stamps.last().unwrap() - stamps.first().unwrap();
    assert!((1_800_000_000..=2_100_000_000).contains(&span), "2s span across wrap, got {span}");
}

#[test]
fn clock_reset_stays_monotonic_and_seeks_cleanly() {
    let data = read_bytes("clock_reset", "ts");
    let (events, _) = run(Config::default(), &data);
    assert_eq!(anomalies(&events), []);
    assert!(
        events.iter().any(|event| matches!(event, Owned::Pcr { discontinuity: true, .. })),
        "clock_reset must carry PCR discontinuity_indicator"
    );

    let tracks = run_tsdemux(&data, 4096, None);
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].2.units.len(), 30, "1s + 1s = 30 video frames");
    let stamps: Vec<u64> = tracks[0].2.units.iter().filter_map(|unit| unit.0).collect();
    assert!(stamps.windows(2).all(|pair| pair[0] <= pair[1]), "timeline monotonic across reset");
    let total_span = stamps.last().unwrap() - stamps.first().unwrap();
    assert!(
        (1_700_000_000..=2_200_000_000).contains(&total_span),
        "expected ~2s span across reset, got {total_span}"
    );

    // Seek across the clock reset to each indexed keyframe and verify exact stamp parity.
    let build_seek_pipeline = |pipe: &mut Pipeline| {
        let src = pipe.add(SliceSrc::new(data.clone(), 1880));
        let demux = pipe.add(
            TsDemux::new(data.clone()).with_len(data.len() as u64).with_duration(2 * SECOND_NS),
        );
        pipe.link(src.src(SliceSrc::OUT), demux.sink(TsDemux::IN)).expect("link");
        pipe.set_select_all(false);
        let _ = pipe.preroll().expect("preroll");
        let video_rec = Arc::new(Mutex::new(Recorded::default()));
        for stream_idx in [0u32, 1] {
            let pad = pipe.select(demux, stream_idx).expect("select");
            let rec = if stream_idx == 0 { Arc::clone(&video_rec) } else { Arc::default() };
            let sink = pipe.add(RecSink::keeping(rec));
            pipe.link(demux.src(pad), sink.sink(RecSink::IN)).expect("link sink");
        }
        (demux, video_rec)
    };

    let mut whole_pipe = Pipeline::new();
    let (demux_id, whole_rec) = build_seek_pipeline(&mut whole_pipe);
    whole_pipe.run().expect("linear run");
    let index = whole_pipe.index(demux_id).expect("grown index across reset");
    let whole_units = whole_rec.lock().unwrap().units.clone();
    let to_stamps = |list: &[(Option<u64>, usize, u32)]| -> Vec<(Option<u64>, usize)> {
        list.iter().map(|entry| (entry.0, entry.1)).collect()
    };
    let all_stamps = to_stamps(&whole_units);
    let keys: Vec<(u64, u64)> =
        index.entries.iter().map(|entry| (entry.byte, entry.time_ns)).collect();
    assert!(keys.len() >= 2, "expected keyframes in both halves, got {keys:?}");

    for &(byte, time_ns) in &keys {
        let clock = MockClock::starting_at(Timestamp::from_secs(1));
        let debug = profluens_core::log::DebugSpec::default();
        let mut seek_pipe = Pipeline::with(debug, false, Arc::new(clock.clone()));
        let (_, rec) = build_seek_pipeline(&mut seek_pipe);
        let control = seek_pipe.control();
        let mut stepped = seek_pipe.step(Arc::new(clock)).expect("step");
        while rec.lock().unwrap().units.len() < 18 {
            stepped.service();
            let group = (0..stepped.groups())
                .find(|idx| stepped.ready(*idx))
                .expect("ready group before seek");
            stepped.pass(group).expect("step pass");
        }
        let before = rec.lock().unwrap().units.len();
        assert!(before < all_stamps.len());
        let target_ts = Timestamp(time_ns);
        control
            .seek_bytes(target_ts, &[(profluens_core::command::ALL, byte, target_ts)])
            .expect("seek_bytes across clock reset");
        loop {
            stepped.service();
            let ready: Vec<usize> =
                (0..stepped.groups()).filter(|group| stepped.ready(*group)).collect();
            if ready.is_empty() {
                break;
            }
            for group in ready {
                stepped.pass(group).expect("post-seek pass");
            }
        }
        let exit = Some(profluens_core::sched::Outcome::Exit);
        assert!(
            (0..stepped.groups()).all(|group| stepped.outcome(group) == exit),
            "stepped run reached exit"
        );
        stepped.finish().expect("finish stepped");
        let after = to_stamps(&rec.lock().unwrap().units[before..]);
        let start_idx = whole_units
            .iter()
            .position(|unit| unit.0 == Some(time_ns) && (unit.2 & BufferFlags::KEYFRAME.0 != 0))
            .expect("keyframe matching seek target");
        assert_eq!(after, all_stamps[start_idx..], "seek to {time_ns} at byte {byte}");
    }
}

fn run_pulled_seek(
    data: &[u8],
    duration_ns: u64,
    play_before_seek: usize,
    target_ns: u64,
    mode: SeekMode,
) -> (Recorded, Recorded) {
    let clock = Arc::new(MockClock::starting_at(Timestamp::from_secs(1)));
    let mut pipe = Pipeline::with(DebugSpec::default(), false, clock.clone());
    let src = pipe.add(SliceSrc::pulled(data.to_vec()));
    let demux = pipe
        .add(TsDemux::new(data.to_vec()).with_len(data.len() as u64).with_duration(duration_ns));
    pipe.set_element_pool_bytes(demux, 64 << 10, 16, 4 << 20);
    pipe.link(src.src(SliceSrc::OUT), demux.sink(TsDemux::IN)).expect("link pulled src");
    pipe.set_select_all(false);
    let _ = pipe.preroll().expect("preroll");

    let video_rec = Arc::new(Mutex::new(Recorded::default()));
    let audio_rec = Arc::new(Mutex::new(Recorded::default()));
    for (stream_idx, target_rec) in [(0u32, Arc::clone(&video_rec)), (1u32, Arc::clone(&audio_rec))]
    {
        let pad = pipe.select(demux, stream_idx).expect("select stream");
        let sink = pipe.add(RecSink::clearing_on_flush(target_rec));
        pipe.link(demux.src(pad), sink.sink(RecSink::IN)).expect("link sink");
    }

    let control = pipe.control();
    let mut stepped = pipe.step(clock).expect("step pulled");
    while video_rec.lock().unwrap().units.len() < play_before_seek {
        stepped.service();
        let ready: Vec<usize> =
            (0..stepped.groups()).filter(|group| stepped.ready(*group)).collect();
        assert!(!ready.is_empty(), "stalled before reaching {play_before_seek} frames");
        for group in ready {
            stepped.pass(group).expect("pre-seek pass");
        }
    }

    let plan = control.seek_when_ready(Timestamp(target_ns), mode);
    assert!(matches!(plan, Some(Ok(SeekPlan::Seek { .. }))), "expected seek plan, got {plan:?}");

    loop {
        stepped.service();
        let ready: Vec<usize> =
            (0..stepped.groups()).filter(|group| stepped.ready(*group)).collect();
        if ready.is_empty() {
            break;
        }
        for group in ready {
            stepped.pass(group).expect("post-seek pass");
        }
    }
    assert!(
        (0..stepped.groups()).all(|group| stepped.outcome(group) == Some(Outcome::Exit)),
        "pulled seek run reached exit"
    );
    stepped.finish().expect("finish pulled seek");

    let video_out = video_rec.lock().unwrap().clone();
    let audio_out = audio_rec.lock().unwrap().clone();
    (video_out, audio_out)
}

#[test]
fn pulled_mode_seeks_match_linear_stamps_across_tsduck_fixtures() {
    let to_stamps = |units: &[(Option<u64>, usize, u32)]| -> Vec<(Option<u64>, usize)> {
        units.iter().map(|entry| (entry.0, entry.1)).collect()
    };

    // Use Some(ns) as explicit target or None for the clip's exact second keyframe stamp.
    for (stem, ext, play_before, target_override) in [
        ("pcr_wrap", "ts", 4usize, Some(1_200_000_000u64)),
        ("pcr_wrap", "ts", 20usize, None),
        ("pcr_wrap", "ts", 20usize, Some(300_000_000u64)),
        ("m2ts_h264_aac", "m2ts", 4usize, Some(1_200_000_000u64)),
        ("m2ts_h264_aac", "m2ts", 20usize, None),
        ("m2ts_h264_aac", "m2ts", 20usize, Some(300_000_000u64)),
        ("fec204_h264_aac", "ts", 4usize, Some(1_200_000_000u64)),
        ("fec204_h264_aac", "ts", 20usize, None),
        ("fec204_h264_aac", "ts", 20usize, Some(300_000_000u64)),
        ("pmt_remap", "ts", 4usize, Some(1_200_000_000u64)),
        ("pmt_remap", "ts", 20usize, None),
        ("pmt_remap", "ts", 20usize, Some(300_000_000u64)),
        // clock_reset before Part 2 is visited and after Part 2 is visited.
        ("clock_reset", "ts", 2usize, Some(1_200_000_000u64)),
        ("clock_reset", "ts", 22usize, None),
        ("clock_reset", "ts", 22usize, Some(300_000_000u64)),
    ] {
        let data = read_bytes(stem, ext);
        let linear = run_tsdemux(&data, 4096, None);
        let linear_video = &linear[0].2.units;
        let linear_stamps = to_stamps(linear_video);
        let target_ns = target_override.unwrap_or_else(|| {
            linear_video
                .iter()
                .filter(|unit| unit.2 & BufferFlags::KEYFRAME.0 != 0)
                .nth(1)
                .and_then(|unit| unit.0)
                .expect("second linear keyframe")
        });

        for mode in [SeekMode::Keyframe, SeekMode::Accurate] {
            let (post_video, post_audio) =
                run_pulled_seek(&data, 2 * SECOND_NS, play_before, target_ns, mode);
            assert!(
                !post_video.units.is_empty(),
                "{stem} {mode:?} play_before={play_before} target={target_ns} yielded no video"
            );
            let lead = post_video.units[0];
            assert!(
                lead.2 & BufferFlags::KEYFRAME.0 != 0,
                "{stem} {mode:?} seek must land on keyframe, got {lead:?}"
            );
            assert!(
                !post_audio.units.is_empty(),
                "{stem} {mode:?} play_before={play_before} target={target_ns} yielded no audio"
            );
            let audio_pts: Vec<u64> = post_audio
                .units
                .iter()
                .filter(|unit| unit.2 & BufferFlags::HEADER.0 == 0)
                .filter_map(|unit| unit.0)
                .collect();
            assert!(!audio_pts.is_empty(), "{stem} {mode:?} expected stamped audio after seek");
            if stem == "clock_reset" {
                let linear_audio: Vec<u64> = linear[1]
                    .2
                    .units
                    .iter()
                    .filter(|unit| unit.2 & BufferFlags::HEADER.0 == 0)
                    .filter_map(|unit| unit.0)
                    .collect();
                if play_before >= 18 && target_ns < 500_000_000 {
                    // Rewinding to Part 1 reproduces the full linear audio timeline across the
                    // splice.
                    assert_eq!(audio_pts, linear_audio, "clock_reset {mode:?} audio parity");
                } else {
                    assert!(
                        audio_pts.windows(2).filter(|pair| pair[0] > pair[1]).count() <= 1,
                        "clock_reset {mode:?} audio monotonic within each half: {audio_pts:?}"
                    );
                }
            } else {
                assert!(
                    audio_pts.windows(2).all(|pair| pair[0] <= pair[1]),
                    "{stem} {mode:?} post-seek audio PTS must be monotonic: {audio_pts:?}"
                );
            }

            let post_stamps = to_stamps(&post_video.units);
            if stem == "clock_reset" && play_before == 2 {
                // Before Part 2 is visited, stamps must remain monotonic without 26.5h wrap.
                let video_pts: Vec<u64> =
                    post_video.units.iter().filter_map(|unit| unit.0).collect();
                assert!(
                    video_pts.len() >= 15,
                    "clock_reset unvisited {mode:?} must play Part 2, got {}",
                    video_pts.len()
                );
                assert!(
                    video_pts.windows(2).all(|pair| pair[0] <= pair[1]),
                    "clock_reset unvisited {mode:?} pts must be monotonic: {video_pts:?}"
                );
                assert!(
                    video_pts.iter().all(|&pts| pts < 10 * SECOND_NS),
                    "clock_reset unvisited {mode:?} pts must not wrap: {video_pts:?}"
                );
                assert_eq!(
                    post_video.units.last().unwrap().1,
                    linear_video.last().unwrap().1,
                    "clock_reset unvisited {mode:?} reached clip end"
                );
            } else {
                let expected_lead = linear_video
                    .iter()
                    .rev()
                    .find(|unit| {
                        (unit.2 & BufferFlags::KEYFRAME.0 != 0)
                            && unit.0.is_some_and(|stamp| stamp <= target_ns)
                    })
                    .unwrap_or_else(|| panic!("{stem} missing linear keyframe <= {target_ns}"));
                let expected_stamp = expected_lead.0.expect("expected keyframe stamp");
                let actual_stamp = lead.0.expect("landed keyframe stamp");
                if play_before >= 18 {
                    assert_eq!(
                        actual_stamp, expected_stamp,
                        "{stem} {mode:?} indexed play_before={play_before} target={target_ns} \
                         must land on exact keyframe <= target"
                    );
                } else {
                    // Unindexed pulled bisect looks back up to 4s to guarantee a keyframe <=
                    // target.
                    let floor = expected_stamp.saturating_sub(4 * SECOND_NS);
                    assert!(
                        (floor..=expected_stamp).contains(&actual_stamp),
                        "{stem} {mode:?} unindexed play_before={play_before} target={target_ns} \
                         landed at {actual_stamp} outside {floor}..={expected_stamp}"
                    );
                }
                let start_idx = linear_video
                    .iter()
                    .position(|unit| {
                        unit.0 == lead.0
                            && unit.1 == lead.1
                            && (unit.2 & BufferFlags::KEYFRAME.0 != 0)
                    })
                    .unwrap_or_else(|| {
                        panic!(
                            "{stem} {mode:?} play_before={play_before} target={target_ns} \
                             lead {lead:?} missing from linear"
                        )
                    });
                assert_eq!(
                    post_stamps,
                    linear_stamps[start_idx..],
                    "{stem} {mode:?} play_before={play_before} target={target_ns} stamp parity"
                );
            }
        }
    }

    // Seeking back to 0 after an unvisited clock_reset seek must match the linear run verbatim.
    let reset_data = read_bytes("clock_reset", "ts");
    let reset_linear = to_stamps(&run_tsdemux(&reset_data, 4096, None)[0].2.units);
    let clock = Arc::new(MockClock::starting_at(Timestamp::from_secs(1)));
    let mut pipe = Pipeline::with(DebugSpec::default(), false, clock.clone());
    let src = pipe.add(SliceSrc::pulled(reset_data.clone()));
    let demux = pipe.add(
        TsDemux::new(reset_data.clone())
            .with_len(reset_data.len() as u64)
            .with_duration(2 * SECOND_NS),
    );
    pipe.set_element_pool_bytes(demux, 64 << 10, 16, 4 << 20);
    pipe.link(src.src(SliceSrc::OUT), demux.sink(TsDemux::IN)).expect("link pulled src");
    pipe.set_select_all(false);
    let _ = pipe.preroll().expect("preroll");
    let video_rec = Arc::new(Mutex::new(Recorded::default()));
    for (stream_idx, target_rec) in [(0u32, Arc::clone(&video_rec)), (1u32, Arc::default())] {
        let pad = pipe.select(demux, stream_idx).expect("select stream");
        let sink = pipe.add(RecSink::clearing_on_flush(target_rec));
        pipe.link(demux.src(pad), sink.sink(RecSink::IN)).expect("link sink");
    }
    let control = pipe.control();
    let mut stepped = pipe.step(clock).expect("step");
    while video_rec.lock().unwrap().units.len() < 2 {
        stepped.service();
        let ready: Vec<usize> =
            (0..stepped.groups()).filter(|group| stepped.ready(*group)).collect();
        for group in ready {
            stepped.pass(group).expect("pre-seek pass");
        }
    }
    assert!(matches!(
        control.seek_when_ready(Timestamp(1_200_000_000), SeekMode::Accurate),
        Some(Ok(SeekPlan::Seek { .. }))
    ));
    while video_rec.lock().unwrap().units.len() < 3 {
        stepped.service();
        let ready: Vec<usize> =
            (0..stepped.groups()).filter(|group| stepped.ready(*group)).collect();
        for group in ready {
            stepped.pass(group).expect("mid-seek pass");
        }
    }
    assert!(matches!(
        control.seek_when_ready(Timestamp::ZERO, SeekMode::Accurate),
        Some(Ok(SeekPlan::Seek { .. }))
    ));
    loop {
        stepped.service();
        let ready: Vec<usize> =
            (0..stepped.groups()).filter(|group| stepped.ready(*group)).collect();
        if ready.is_empty() {
            break;
        }
        for group in ready {
            stepped.pass(group).expect("rewind pass");
        }
    }
    stepped.finish().expect("finish rewind");
    let rewind_stamps = to_stamps(&video_rec.lock().unwrap().units);
    assert_eq!(rewind_stamps, reset_linear, "rewind to 0 after unvisited clock_reset seek");
}

#[test]
fn impaired_loss_dup_and_scrambled_burst_recover_cleanly() {
    // Check impaired_loss_dup duplicate packet causes zero payload corruption and audio stays
    // intact.
    let impaired = read_bytes("impaired_loss_dup", "ts");
    let (_imp_events, imp_stats) = run(Config::default(), &impaired);
    assert_eq!(anomaly_count(&imp_stats, AnomalyKind::ContinuityLoss), 1);
    assert_eq!(anomaly_count(&imp_stats, AnomalyKind::Duplicate), 1);
    assert_eq!(imp_stats.null_packets, 12);

    let imp_tracks = run_tsdemux(&impaired, 4096, None);
    let clean_tracks = run_tsdemux(&read_bytes("fec204_h264_aac", "ts"), 4096, None);
    // Audio PID 0x0101 was untouched, so its bytes must match the clean reference verbatim.
    assert_eq!(
        imp_tracks[1].2.bytes, clean_tracks[1].2.bytes,
        "audio unaffected by video drop+dup"
    );
    // Video recovers at the next keyframe with valid frames through the end of the clip.
    assert!(imp_tracks[0].2.units.len() >= 15, "recovered video frames after packet loss");

    let (imp_video, imp_audio, _imp_warnings) = run_libav_decode(&impaired, None, 4096);
    assert!(imp_video.units.len() >= 15, "impaired_loss_dup decoded video count");
    assert!(
        imp_video.units.iter().all(|unit| unit.1 == 128 * 96 * 3 / 2),
        "impaired_loss_dup decoded video frame sizes"
    );
    let imp_video_pts: Vec<u64> = imp_video.units.iter().filter_map(|unit| unit.0).collect();
    assert!(
        imp_video_pts.windows(2).all(|pair| pair[0] < pair[1]),
        "impaired_loss_dup decoded video PTS monotonic"
    );
    assert!(
        imp_video.luma_extrema.iter().all(|&(lo, hi)| lo < hi),
        "impaired_loss_dup decoded luma varied"
    );
    let imp_audio_pts: Vec<u64> = imp_audio.units.iter().filter_map(|unit| unit.0).collect();
    assert!(imp_audio.units.len() >= 20, "impaired_loss_dup decoded audio count");
    assert!(
        imp_audio_pts.windows(2).all(|pair| pair[0] < pair[1]),
        "impaired_loss_dup decoded audio PTS monotonic"
    );
    assert!(imp_audio.nonzero_frames > 0, "impaired_loss_dup non-zero PCM");

    // Check scrambled_burst clear GOP 0 -> scrambled GOP 1 -> clear GOP 2 recovery.
    let scrambled = read_bytes("scrambled_burst", "ts");
    let (scr_events, scr_stats) = run(Config::default(), &scrambled);
    assert!(anomaly_count(&scr_stats, AnomalyKind::Scrambled) > 0);
    assert_eq!(scr_stats.scrambled_packets, 94);

    let video_units = units_of(&scr_events, 0x0100);
    assert!(
        video_units.iter().any(|unit| unit.flags & UF_DISCONTINUITY != 0),
        "post-scrambling recovery must raise UF_DISCONTINUITY"
    );
    assert!(
        video_units.iter().all(|unit| unit.flags & UF_SCRAMBLED == 0),
        "clear GOP units should not be flagged scrambled"
    );
    // Both clear GOPs (GOP 0 and GOP 2) decode through libav with valid frames and monotonic PTS.
    let (decoded_video, decoded_audio, _warnings) = run_libav_decode(&scrambled, None, 4096);
    assert!(
        decoded_video.units.len() >= 28,
        "expected both clear GOPs (30 frames) to decode, got {}",
        decoded_video.units.len()
    );
    assert!(
        decoded_video.units.iter().all(|unit| unit.1 == 128 * 96 * 3 / 2),
        "scrambled_burst decoded video frame sizes"
    );
    let scr_video_pts: Vec<u64> = decoded_video.units.iter().filter_map(|unit| unit.0).collect();
    assert!(
        scr_video_pts.windows(2).all(|pair| pair[0] < pair[1]),
        "scrambled_burst decoded video PTS monotonic"
    );
    assert!(
        decoded_video.luma_extrema.iter().all(|&(lo, hi)| lo < hi),
        "scrambled_burst decoded luma varied"
    );
    let scr_audio_pts: Vec<u64> = decoded_audio.units.iter().filter_map(|unit| unit.0).collect();
    assert!(decoded_audio.units.len() >= 20, "expected clear audio to decode");
    assert!(
        scr_audio_pts.windows(2).all(|pair| pair[0] < pair[1]),
        "scrambled_burst decoded audio PTS monotonic"
    );
    assert!(decoded_audio.nonzero_frames > 0, "scrambled_burst non-zero PCM");
}

// Section 3 end-to-end profluens-libav decode verification.

#[test]
fn clean_tsduck_fixtures_decode_end_to_end_via_libav() {
    let cases: &[(&str, &str, Option<u16>, usize)] = &[
        ("m2ts_h264_aac", "m2ts", None, 30),
        ("fec204_h264_aac", "ts", None, 30),
        ("mpts", "ts", Some(101), 30),
        ("mpts", "ts", Some(202), 30),
        ("mpts_other_pcr_jump", "ts", Some(101), 30),
        ("mpts_other_pcr_jump", "ts", Some(202), 30),
        ("dvb_descriptors", "ts", None, 30),
        ("pcr_wrap", "ts", None, 30),
        ("pmt_remap", "ts", None, 30),
        ("clock_reset", "ts", None, 30),
    ];

    type DecodedHashes = (Vec<u64>, Vec<u64>);
    let mut decoded_hashes: BTreeMap<(&str, Option<u16>), DecodedHashes> = BTreeMap::new();

    for &(stem, ext, program, expected_frames) in cases {
        let data = read_bytes(stem, ext);
        let (video, audio, warnings) = run_libav_decode(&data, program, 777);
        assert!(
            warnings.is_empty(),
            "{stem} prog {program:?} emitted bus warnings/errors: {warnings:?}"
        );
        assert_eq!(
            video.units.len(),
            expected_frames,
            "{stem} prog {program:?} decoded video frame count"
        );
        assert!(
            video.units.iter().all(|unit| unit.1 == 128 * 96 * 3 / 2),
            "{stem} prog {program:?} expected 128x96 YUV420 frames"
        );
        assert_eq!(video.luma_extrema.len(), expected_frames);
        assert!(
            video.luma_extrema.iter().all(|&(lo, hi)| lo < hi),
            "{stem} prog {program:?} decoded video luma must not be constant"
        );
        let video_stamps: Vec<u64> = video.units.iter().filter_map(|unit| unit.0).collect();
        assert_eq!(video_stamps.len(), expected_frames);
        let monotonic =
            if stem == "clock_reset" || (stem == "mpts_other_pcr_jump" && program == Some(202)) {
                video_stamps.windows(2).all(|pair| pair[0] <= pair[1])
            } else {
                video_stamps.windows(2).all(|pair| pair[0] < pair[1])
            };
        assert!(monotonic, "{stem} prog {program:?} decoded video PTS must be monotonic");

        let audio_bytes: usize = audio.units.iter().map(|unit| unit.1).sum();
        assert!(
            audio_bytes > 0 && audio.units.len() >= 15,
            "{stem} prog {program:?} expected decoded audio buffers, got {} ({audio_bytes} bytes)",
            audio.units.len()
        );
        let audio_stamps: Vec<u64> = audio.units.iter().filter_map(|unit| unit.0).collect();
        assert_eq!(audio_stamps.len(), audio.units.len(), "{stem} prog {program:?} audio stamps");
        assert!(
            audio_stamps.windows(2).all(|pair| pair[0] <= pair[1]),
            "{stem} prog {program:?} decoded audio PTS must be monotonic"
        );
        assert!(
            audio.nonzero_frames > 0,
            "{stem} prog {program:?} expected non-zero decoded PCM samples"
        );
        decoded_hashes.insert((stem, program), (video.hashes, audio.hashes));
    }

    // Shared-bitstream fixtures must decode to bit-identical YUV and PCM frame hashes.
    let reference = &decoded_hashes[&("fec204_h264_aac", None)];
    for key in [
        ("pcr_wrap", None),
        ("pmt_remap", None),
        ("mpts", Some(101)),
        ("mpts_other_pcr_jump", Some(101)),
    ] {
        assert_eq!(
            decoded_hashes[&key].0, reference.0,
            "{key:?} decoded video hashes must match fec204_h264_aac"
        );
        assert_eq!(
            decoded_hashes[&key].1, reference.1,
            "{key:?} decoded audio hashes must match fec204_h264_aac"
        );
    }
}

// Section 4 profluens-probe vs TsDemux and oracle agreement.

#[test]
fn profluens_probe_agrees_with_tsdemux_and_oracles() {
    let cases: &[(&str, &str, &str, &str, &str)] = &[
        ("m2ts_h264_aac", "m2ts", "h264/annexb", "aac", "eng"),
        ("fec204_h264_aac", "ts", "h264/annexb", "aac", "eng"),
        ("mpts", "ts", "h264/annexb", "aac", "eng"),
        ("mpts_other_pcr_jump", "ts", "h264/annexb", "aac", "eng"),
        ("dvb_descriptors", "ts", "h265/annexb", "eac3", "fra"),
        ("pcr_wrap", "ts", "h264/annexb", "aac", "eng"),
        ("pmt_remap", "ts", "h264/annexb", "aac", "eng"),
        ("clock_reset", "ts", "h264/annexb", "aac", "eng"),
    ];

    for &(stem, ext, expected_video, expected_audio, expected_lang) in cases {
        let data = read_bytes(stem, ext);
        let opened =
            drive_slice(&mut OpenAt::new(data.len() as u64, Want::ALL, Caps::default()), &data)
                .unwrap_or_else(|err| panic!("profluens-probe failed on {stem}.{ext}: {err}"));

        assert_eq!(opened.kind, Kind::Ts, "{stem}.{ext} sniffed as Kind::Ts");

        let video_track = opened
            .tracks
            .iter()
            .find(|track| track.kind == TrackKind::Video)
            .unwrap_or_else(|| panic!("{stem}.{ext} missing video track"));
        assert_eq!(video_track.family, expected_video, "{stem} video family");
        assert_eq!((video_track.width, video_track.height), (128, 96), "{stem} video dimensions");

        let audio_track = opened
            .tracks
            .iter()
            .find(|track| track.kind == TrackKind::Audio)
            .unwrap_or_else(|| panic!("{stem}.{ext} missing audio track"));
        assert_eq!(audio_track.family, expected_audio, "{stem} audio family");
        assert_eq!(opened.text(audio_track.language), expected_lang, "{stem} audio language");
        assert_eq!((audio_track.rate, audio_track.channels), (48_000, 2), "{stem} audio format");

        // Compare probe track families against TsDemux default-program streams.
        let ts_tracks = run_tsdemux(&data, 4096, None);
        let ts_video = ts_tracks.iter().find(|(kind, _, _)| *kind == StreamKind::Video).unwrap();
        let ts_audio = ts_tracks.iter().find(|(kind, _, _)| *kind == StreamKind::Audio).unwrap();
        assert_eq!(video_track.family, ts_video.1, "{stem} probe vs TsDemux video codec");
        assert_eq!(audio_track.family, ts_audio.1, "{stem} probe vs TsDemux audio codec");

        if stem == "dvb_descriptors" {
            let sub_track = opened
                .tracks
                .iter()
                .find(|track| track.kind == TrackKind::Text)
                .expect("dvb_descriptors subtitle track in probe");
            assert_eq!(sub_track.family, "subtitle/dvb");
            assert_eq!(opened.text(sub_track.language), "nor");

            let dovi_cfg = video_track
                .colour
                .dovi
                .expect("dvb_descriptors probe surfaces PMT Dolby Vision config");
            assert_eq!(
                (
                    dovi_cfg.profile,
                    dovi_cfg.level,
                    dovi_cfg.rpu,
                    dovi_cfg.el,
                    dovi_cfg.bl,
                    dovi_cfg.compat_id
                ),
                (8, 6, true, false, true, 1)
            );
        }

        // Duration should stay tightly around 2s on all 2s fixtures.
        assert!(
            (1_850_000_000..=2_150_000_000).contains(&opened.duration_ns),
            "{stem}.{ext} duration_ns={} outside expected ~2s range",
            opened.duration_ns
        );
    }

    // Impaired and scrambled fixtures must still probe cleanly as TS with valid tracks.
    for stem in ["impaired_loss_dup", "scrambled_burst"] {
        let data = read_bytes(stem, "ts");
        let opened =
            drive_slice(&mut OpenAt::new(data.len() as u64, Want::ALL, Caps::default()), &data)
                .unwrap_or_else(|err| panic!("profluens-probe failed on {stem}.ts: {err}"));
        assert_eq!(opened.kind, Kind::Ts, "{stem}.ts sniffed as Kind::Ts");
        let video_track = opened
            .tracks
            .iter()
            .find(|track| track.kind == TrackKind::Video)
            .unwrap_or_else(|| panic!("{stem}.ts missing video track"));
        assert_eq!(video_track.family, "h264/annexb", "{stem} video family");
        assert_eq!((video_track.width, video_track.height), (128, 96), "{stem} video dimensions");
        let audio_track = opened
            .tracks
            .iter()
            .find(|track| track.kind == TrackKind::Audio)
            .unwrap_or_else(|| panic!("{stem}.ts missing audio track"));
        assert_eq!(audio_track.family, "aac", "{stem} audio family");
        assert_eq!(opened.text(audio_track.language), "eng", "{stem} audio language");
        assert_eq!((audio_track.rate, audio_track.channels), (48_000, 2), "{stem} audio format");
    }
}
