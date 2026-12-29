//! Files of many small parts, made in code. What ffmpeg writes comes in by `PF_BENCH_DIR`.

use profluens_containers::mkv::ebml::{self, id};

const SYNC: u32 = 0x0200_0000;
const TICKS: u32 = 100;
const SAMPLE: u32 = 4;

/// A subtitle line of 177 octets as `zlib` packs it.
const ZLIB_LINE: [u8; 109] = [
    0x78, 0xda, 0x5d, 0x8e, 0x41, 0x0a, 0x80, 0x20, 0x10, 0x45, 0xf7, 0x9d, 0x62, 0x0e, 0x10, 0x75,
    0x01, 0xf1, 0x08, 0x6d, 0x5b, 0x4f, 0x38, 0xe2, 0x80, 0x34, 0xa0, 0x03, 0xe1, 0xed, 0xcb, 0x8c,
    0x04, 0xb7, 0xff, 0xbf, 0xc7, 0xff, 0x86, 0xed, 0x1e, 0x50, 0x41, 0x03, 0x41, 0xe4, 0x93, 0x20,
    0x63, 0xc9, 0xc0, 0x19, 0xae, 0x21, 0x65, 0x07, 0x07, 0x79, 0x49, 0x34, 0x9b, 0x95, 0xed, 0x84,
    0xa7, 0x6b, 0x08, 0x6b, 0x53, 0xd0, 0x2b, 0xa5, 0x47, 0xa8, 0xd1, 0x68, 0x5f, 0x1c, 0x63, 0xa5,
    0x96, 0xc9, 0xb0, 0xdd, 0xe4, 0x10, 0x57, 0x20, 0x11, 0xba, 0xfc, 0x23, 0x73, 0x87, 0x7b, 0x21,
    0x55, 0x0d, 0xf2, 0x5d, 0xd2, 0xe5, 0x1d, 0xbe, 0x01, 0x62, 0xb4, 0x3c, 0xf5,
];

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = ((8 + body.len()) as u32).to_be_bytes().to_vec();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    out
}

fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    boxed(kind, &[&[0u8; 4][..], body].concat())
}

fn be32(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|value| value.to_be_bytes()).collect()
}

/// The tables of a track behind its `stsd`.
fn no_samples() -> Vec<u8> {
    [
        full(b"stts", &be32(&[0])),
        full(b"stsz", &be32(&[0, 0])),
        full(b"stsc", &be32(&[0])),
        full(b"stco", &be32(&[0])),
    ]
    .concat()
}

/// A movie of one VP9 track.
fn moov(tables: &[u8], fragmented: bool) -> Vec<u8> {
    let mut entry = vec![0u8; 78];
    entry[7] = 1;
    entry[24..28].copy_from_slice(&[0, 64, 0, 48]);
    let stsd = full(b"stsd", &[be32(&[1]), boxed(b"vp09", &entry)].concat());
    let hdlr = full(b"hdlr", &[&[0u8; 4][..], b"vide", &[0u8; 13]].concat());
    let mdhd = full(b"mdhd", &be32(&[0, 0, 1000, 0, 0x55c4_0000]));
    let minf = boxed(b"minf", &boxed(b"stbl", &[&stsd, tables].concat()));
    let tkhd = full(b"tkhd", &[be32(&[0, 0, 1, 0, 0]), vec![0u8; 60]].concat());
    let trak = boxed(b"trak", &[tkhd, boxed(b"mdia", &[mdhd, hdlr, minf].concat())].concat());
    let mvhd = full(b"mvhd", &[be32(&[0, 0, 1000, 0]), vec![0u8; 80]].concat());
    let trex = full(b"trex", &be32(&[1, 1, TICKS, SAMPLE, 0]));
    let mvex = if fragmented { boxed(b"mvex", &trex) } else { Vec::new() };
    [boxed(b"ftyp", b"isom\0\0\0\0isom"), boxed(b"moov", &[mvhd, trak, mvex].concat())].concat()
}

/// A `moof` of one run of rows of ticks, octets and flags, its data `gap` octets behind it.
fn moof(time: u32, rows: &[[u32; 3]], gap: u32) -> Vec<u8> {
    let made = |data: u32| {
        let tfhd = boxed(b"tfhd", &be32(&[0x0002_0000, 1]));
        let tfdt = full(b"tfdt", &be32(&[time]));
        let head = be32(&[0x0701, rows.len() as u32, data]);
        let trun = boxed(b"trun", &[head, be32(rows.as_flattened())].concat());
        let traf = boxed(b"traf", &[tfhd, tfdt, trun].concat());
        boxed(b"moof", &[full(b"mfhd", &be32(&[1])), traf].concat())
    };
    made(made(0).len() as u32 + gap)
}

/// Fragments of one sample each.
pub fn tiny_fragments(count: u32) -> Vec<u8> {
    let mdat = boxed(b"mdat", &[0x5A; SAMPLE as usize]);
    let mut file = moov(&no_samples(), true);
    for place in 0..count {
        file.extend(moof(place * TICKS, &[[TICKS, SAMPLE, SYNC]], 8));
        file.extend_from_slice(&mdat);
    }
    file
}

/// One `moof` of `count` rows past the end of `mdats` small `mdat`s.
pub fn rows_past_mdats(mdats: u32, count: usize) -> Vec<u8> {
    let mut file = moov(&no_samples(), true);
    file.extend(moof(0, &vec![[1, 1, SYNC]; count], 1 << 30));
    (0..mdats).for_each(|_| file.extend(boxed(b"mdat", &[0x5A; SAMPLE as usize])));
    file
}

/// Sample tables of `count` samples in chunks of ten, a composition offset each, a key every
/// sixty.
pub fn many_samples(count: u32) -> Vec<u8> {
    let sizes = (0..count).map(|sample| 8 + sample % 24);
    let chunks = count.div_ceil(10);
    let tables = |data: u32| {
        let mut at = data;
        let mut offsets = Vec::with_capacity(chunks as usize);
        for (sample, size) in sizes.clone().enumerate() {
            if sample % 10 == 0 {
                offsets.push(at);
            }
            at += size;
        }
        let shifts: Vec<u32> =
            (0..count).flat_map(|at| [1, [100, 300, 100][at as usize % 3]]).collect();
        let keys: Vec<u32> = (0..count).step_by(60).map(|sample| sample + 1).collect();
        [
            full(b"stts", &be32(&[1, count, TICKS])),
            full(b"ctts", &[be32(&[count]), be32(&shifts)].concat()),
            full(b"stss", &[be32(&[keys.len() as u32]), be32(&keys)].concat()),
            full(b"stsz", &[be32(&[0, count]), be32(&sizes.clone().collect::<Vec<_>>())].concat()),
            full(b"stsc", &be32(&[1, 1, 10, 1])),
            full(b"stco", &[be32(&[chunks]), be32(&offsets)].concat()),
        ]
        .concat()
    };
    let head = moov(&tables(0), false).len() as u32;
    let mut file = moov(&tables(head + 8), false);
    file.extend(boxed(b"mdat", &vec![0x5A; sizes.sum::<u32>() as usize]));
    file
}

/// What a track's frames are stored as.
#[derive(Clone, Copy)]
pub enum Stored {
    Plain,
    Stripped,
    Zlib,
}

fn element(out: &mut Vec<u8>, name: &[u8], body: &[u8]) {
    ebml::write_id(out, name);
    ebml::write_size(out, body.len() as u64);
    out.extend_from_slice(body);
}

fn track(number: u64, kind: u64, codec: &str, stored: Stored) -> Vec<u8> {
    let mut entry = Vec::new();
    ebml::write_uint(&mut entry, id::TRACK_NUMBER, number);
    ebml::write_uint(&mut entry, id::TRACK_TYPE, kind);
    ebml::write_string(&mut entry, id::CODEC_ID, codec);
    if !matches!(stored, Stored::Plain) {
        let mut packed = Vec::new();
        match stored {
            Stored::Stripped => {
                ebml::write_uint(&mut packed, id::CONTENT_COMP_ALGO, 3);
                element(&mut packed, id::CONTENT_COMP_SETTINGS, &[0, 0, 1]);
            }
            _ => ebml::write_uint(&mut packed, id::CONTENT_COMP_ALGO, 0),
        }
        let (mut coding, mut codings) = (Vec::new(), Vec::new());
        element(&mut coding, id::CONTENT_COMPRESSION, &packed);
        element(&mut codings, id::CONTENT_ENCODING, &coding);
        element(&mut entry, id::CONTENT_ENCODINGS, &codings);
    }
    let mut out = Vec::new();
    element(&mut out, id::TRACK_ENTRY, &entry);
    out
}

/// `count` blocks, a cluster a hundred, each made by its track number, its place in the cluster
/// and its body.
fn matroska(tracks: &[Vec<u8>], count: u32, mut block: impl FnMut(u32, &mut Vec<u8>)) -> Vec<u8> {
    let mut file = Vec::new();
    let mut head = Vec::new();
    ebml::write_string(&mut head, id::DOC_TYPE, "matroska");
    element(&mut file, id::EBML, &head);
    let mut body = Vec::new();
    let mut info = Vec::new();
    ebml::write_uint(&mut info, id::TIMESTAMP_SCALE, 1_000_000);
    ebml::write_f64(&mut info, id::DURATION, f64::from(count * 10));
    element(&mut body, id::INFO, &info);
    element(&mut body, id::TRACKS, &tracks.concat());
    let (mut cluster, mut held) = (Vec::new(), Vec::new());
    for first in (0..count).step_by(100) {
        cluster.clear();
        ebml::write_uint(&mut cluster, id::TIMESTAMP, u64::from(first) * 10);
        for place in first..(first + 100).min(count) {
            held.clear();
            block(place, &mut held);
            let ticks = ((place - first) * 10) as i16;
            held[1..3].copy_from_slice(&ticks.to_be_bytes());
            element(&mut cluster, id::SIMPLE_BLOCK, &held);
        }
        element(&mut body, id::CLUSTER, &cluster);
    }
    element(&mut file, id::SEGMENT, &body);
    file
}

/// Two tracks by turns, a block of a few dozen octets each.
pub fn small_blocks(count: u32, stored: Stored) -> Vec<u8> {
    let tracks = [track(1, 1, "V_VP9", stored), track(2, 2, "A_OPUS", stored)];
    matroska(&tracks, count, |place, out| {
        out.extend_from_slice(&[0x81 + (place % 2) as u8, 0, 0, 0x80]);
        match stored {
            Stored::Zlib => out.extend_from_slice(&ZLIB_LINE),
            _ => out.resize(out.len() + 24 + place as usize % 64, 0x5A),
        }
    })
}

/// Audio of eight frames a block, in the Xiph, the EBML and the fixed lacing by turns.
pub fn laced(count: u32) -> Vec<u8> {
    const FRAME: usize = 96;
    matroska(&[track(1, 2, "A_MPEG/L3", Stored::Plain)], count, |place, out| {
        let lacing = 1 + place as usize % 3;
        out.extend_from_slice(&[0x81, 0, 0, 0x80 | [0, 0x02, 0x06, 0x04][lacing], 7]);
        match lacing {
            1 => out.extend_from_slice(&[FRAME as u8; 7]),
            2 => out.extend_from_slice(&[0x80 | FRAME as u8, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF, 0xBF]),
            _ => {}
        }
        out.resize(out.len() + 8 * FRAME, 0x5A);
    })
}
