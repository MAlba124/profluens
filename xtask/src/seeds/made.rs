//! Matroska seeds no encoder writes. A zlib ContentEncoding track, a committed file with a zero
//! padded tail, and films of minutes in a few KB for the seeks that search for a keyframe.

use std::path::Path;

use crate::error::Error;
use crate::util;

fn size(out: &mut Vec<u8>, n: u64) {
    let len = (1..=8u32).find(|l| n < (1u64 << (7 * l)) - 1).unwrap_or(8);
    let marked = n | (1u64 << (7 * len));
    out.extend_from_slice(&marked.to_be_bytes()[8 - len as usize..]);
}

pub fn el(out: &mut Vec<u8>, id: &[u8], body: &[u8]) {
    out.extend_from_slice(id);
    size(out, body.len() as u64);
    out.extend_from_slice(body);
}

pub fn uint(out: &mut Vec<u8>, id: &[u8], v: u64) {
    let bytes = v.to_be_bytes();
    let skip = bytes.iter().take(7).take_while(|b| **b == 0).count();
    el(out, id, &bytes[skip..]);
}

pub fn master(out: &mut Vec<u8>, id: &[u8], fill: impl FnOnce(&mut Vec<u8>)) {
    let mut body = Vec::new();
    fill(&mut body);
    el(out, id, &body);
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + u32::from(x)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01, 0x01];
    out.extend_from_slice(&(data.len() as u16).to_le_bytes());
    out.extend_from_slice(&(!(data.len() as u16)).to_le_bytes());
    out.extend_from_slice(data);
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

struct Bits {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl Bits {
    fn put(&mut self, value: u32, len: u32) {
        self.acc |= u64::from(value) << self.n;
        self.n += len;
        while self.n >= 8 {
            self.out.push(self.acc as u8);
            (self.acc, self.n) = (self.acc >> 8, self.n - 8);
        }
    }

    /// Huffman codes go out most significant bit first (RFC 1951 section 3.1.1).
    fn code(&mut self, value: u32, len: u32) {
        self.put(value.reverse_bits() >> (32 - len), len);
    }
}

/// zlib of `1 + 258 k` zeros, a fixed Huffman literal then `k` matches of 258 at distance 1.
fn zlib_zeros(k: usize) -> Vec<u8> {
    let mut w = Bits { out: vec![0x78, 0x01], acc: 0, n: 0 };
    w.put(0b011, 3);
    w.code(0x30, 8);
    for _ in 0..k {
        w.code(0b1100_0101, 8);
        w.code(0, 5);
    }
    w.code(0, 7);
    if w.n > 0 {
        w.out.push(w.acc as u8);
    }
    w.out.extend_from_slice(&adler32(&vec![0; 1 + 258 * k]).to_be_bytes());
    w.out
}

pub const EBML: &[u8] = &[0x1A, 0x45, 0xDF, 0xA3];
pub const SEGMENT: &[u8] = &[0x18, 0x53, 0x80, 0x67];
pub const INFO: &[u8] = &[0x15, 0x49, 0xA9, 0x66];
const TRACKS: &[u8] = &[0x16, 0x54, 0xAE, 0x6B];
pub const CLUSTER: &[u8] = &[0x1F, 0x43, 0xB6, 0x75];
const CUES: &[u8] = &[0x1C, 0x53, 0xBB, 0x6B];

/// An unknown-size Segment with a zlib coded S_TEXT/UTF8 track, plain and inflating frames.
fn zlib_text() -> Vec<u8> {
    let mut f = Vec::new();
    master(&mut f, EBML, |b| el(b, &[0x42, 0x82], b"matroska"));
    f.extend_from_slice(SEGMENT);
    f.push(0xFF);
    master(&mut f, INFO, |i| uint(i, &[0x2A, 0xD7, 0xB1], 1_000_000));
    master(&mut f, TRACKS, |t| {
        master(t, &[0xAE], |e| {
            uint(e, &[0xD7], 1);
            uint(e, &[0x83], 0x11);
            el(e, &[0x86], b"S_TEXT/UTF8");
            master(e, &[0x6D, 0x80], |encodings| {
                master(encodings, &[0x62, 0x40], |c| {
                    uint(c, &[0x50, 0x31], 0);
                    uint(c, &[0x50, 0x32], 1);
                    uint(c, &[0x50, 0x33], 0);
                    master(c, &[0x50, 0x34], |z| uint(z, &[0x42, 0x54], 0));
                });
            });
        });
    });
    for cluster in 0..2u64 {
        master(&mut f, CLUSTER, |c| {
            uint(c, &[0xE7], cluster * 1_000);
            for k in 0..4u16 {
                // 33 KiB from about 100 octets, the rig scales its output bound for zlib.
                let frame = match k {
                    3 => zlib_zeros(128),
                    _ => zlib_stored(format!("line {k} of cluster {cluster}").as_bytes()),
                };
                master(c, &[0xA0], |g| {
                    let mut block = vec![0x81];
                    block.extend_from_slice(&(k * 200).to_be_bytes());
                    block.push(0);
                    block.extend_from_slice(&frame);
                    el(g, &[0xA1], &block);
                    uint(g, &[0x9B], 150);
                });
            }
        });
    }
    f
}

/// VP8 pictures each second, Opus packets between them and captions, a Cluster a second.
#[derive(Clone, Copy)]
struct Film {
    /// The stamp of the first Cluster in ms.
    begin: u64,
    secs: u64,
    key_every: u64,
    /// The second pictures turn ten times as large at.
    heavy_from: u64,
    /// Every key but each `true_every`th is flagged alone, its frame tag says a delta.
    true_every: u64,
    duration: bool,
    /// Bit `n` for the Cues to name track `n`, no Cues for 0.
    cued: u8,
    /// The second the pictures begin at.
    picture_from: u64,
    sound: bool,
    /// Between two captions in s, 0 for none. Each is up for one and a half times as long.
    caption_every: u64,
    picture: bool,
}

const FILM: Film = Film {
    begin: 0,
    secs: 90,
    key_every: 5,
    heavy_from: u64::MAX,
    true_every: 1,
    duration: true,
    cued: 0,
    picture_from: 0,
    sound: true,
    caption_every: 0,
    picture: true,
};

/// Seeks in these go by estimates, step back past false keyframes or read captions by their cues.
const FILMS: [(&str, Film); 15] = [
    ("cueless.mkv", FILM),
    ("cueless_heavy.mkv", Film { begin: 600_000, heavy_from: 60, ..FILM }),
    ("cueless_far_keys.mkv", Film { key_every: 19, heavy_from: 30, sound: false, ..FILM }),
    ("cueless_no_duration.mkv", Film { duration: false, caption_every: 7, ..FILM }),
    ("cueless_captions.mkv", Film { caption_every: 7, sound: false, ..FILM }),
    ("cued_captions.mkv", Film { caption_every: 7, cued: ALL, ..FILM }),
    ("cued_captions_alone.mks", Film { caption_every: 3, cued: ALL, ..NO_AV }),
    ("false_keys.mkv", Film { true_every: 3, key_every: 2, cued: ALL, ..FILM }),
    ("false_keys_cueless.mkv", Film { true_every: 3, key_every: 2, ..FILM }),
    ("cued_pictures.mkv", Film { caption_every: 7, cued: PICTURE, begin: 9_000, ..FILM }),
    ("cued_captions_only.mkv", Film { caption_every: 7, cued: CAPTIONS, ..FILM }),
    ("cued_sound.mkv", Film { cued: SOUND, ..FILM }),
    ("cued_late_picture.mkv", Film { cued: PICTURE, picture_from: 25, ..FILM }),
    ("cueless_late_picture.mkv", Film { picture_from: 25, ..FILM }),
    ("cueless_sound.mka", Film { picture: false, heavy_from: 30, ..FILM }),
];
const PICTURE: u8 = 1 << 1;
const SOUND: u8 = 1 << 2;
const CAPTIONS: u8 = 1 << 3;
const ALL: u8 = PICTURE | SOUND | CAPTIONS;
const NO_AV: Film = Film { sound: false, picture: false, ..FILM };

fn track(number: u64, kind: u64, codec: &str) -> Vec<u8> {
    let mut entry = Vec::new();
    uint(&mut entry, &[0xD7], number);
    uint(&mut entry, &[0x73, 0xC5], number);
    uint(&mut entry, &[0x83], kind);
    el(&mut entry, &[0x86], codec.as_bytes());
    match kind {
        1 => master(&mut entry, &[0xE0], |video| {
            uint(video, &[0xB0], 64);
            uint(video, &[0xBA], 48);
        }),
        2 => master(&mut entry, &[0xE1], |audio| {
            el(audio, &[0xB5], &48_000f64.to_be_bytes());
            uint(audio, &[0x9F], 2);
        }),
        _ => {}
    }
    entry
}

fn block(number: u8, rel: u16, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut block = vec![0x80 | number];
    block.extend_from_slice(&rel.to_be_bytes());
    block.push(flags);
    block.extend_from_slice(payload);
    block
}

fn film(film: &Film) -> Vec<u8> {
    let mut tracks = Vec::new();
    let kinds = [
        (film.picture, 1, 1, "V_VP8"),
        (film.sound, 2, 2, "A_OPUS"),
        (film.caption_every > 0, 3, 17, "S_TEXT/UTF8"),
    ];
    for (_, number, kind, codec) in kinds.into_iter().filter(|kind| kind.0) {
        el(&mut tracks, &[0xAE], &track(number, kind, codec));
    }
    let (mut clusters, mut cued) = (Vec::new(), Vec::new());
    for sec in 0..film.secs {
        let (at, mut body) = (film.begin + sec * 1000, Vec::new());
        uint(&mut body, &[0xE7], at);
        let mut cue = |track: u64, relative: usize, duration: Option<u64>| {
            if film.cued & 1 << track == 0 {
                return;
            }
            cued.push((at, track, clusters.len() as u64, relative as u64, duration));
        };
        if film.picture && sec >= film.picture_from {
            let key = sec % film.key_every == 0;
            if key {
                cue(1, body.len(), None);
            }
            let truly = key && (sec / film.key_every).is_multiple_of(film.true_every);
            let len = if sec >= film.heavy_from { 400 } else { 40 };
            let mut picture = vec![sec as u8; len];
            picture[0] = u8::from(!truly);
            el(&mut body, &[0xA3], &block(1, 0, if key { 0x80 } else { 0 }, &picture));
        }
        if film.sound && sec % film.key_every == 0 {
            cue(2, body.len(), None);
        }
        for packet in (0..4u16).filter(|_| film.sound) {
            el(&mut body, &[0xA3], &block(2, packet * 250, 0x80, &[0xFC, sec as u8, 1]));
        }
        if film.caption_every > 0 && sec % film.caption_every == 0 {
            let lasts = film.caption_every * 1500;
            cue(3, body.len(), Some(lasts));
            master(&mut body, &[0xA0], |group| {
                el(group, &[0xA1], &block(3, 0, 0, format!("line {sec}").as_bytes()));
                uint(group, &[0x9B], lasts);
            });
        }
        el(&mut clusters, CLUSTER, &body);
    }
    let mut info = Vec::new();
    uint(&mut info, &[0x2A, 0xD7, 0xB1], 1_000_000);
    // a muxer whose caption tracks are read at their cues
    el(&mut info, &[0x4D, 0x80], b"profluens-mkv");
    if film.duration {
        let ends = (film.begin + film.secs * 1000) as f64;
        el(&mut info, &[0x44, 0x89], &ends.to_be_bytes());
    }
    let mut head = Vec::new();
    el(&mut head, INFO, &info);
    el(&mut head, TRACKS, &tracks);
    // a Seek with a position of eight octets, so the SeekHead is as long whatever it says
    let seek = |position: u64| {
        let mut out = Vec::new();
        master(&mut out, &[0x11, 0x4D, 0x9B, 0x74], |heads| {
            master(heads, &[0x4D, 0xBB], |seek| {
                el(seek, &[0x53, 0xAB], CUES);
                el(seek, &[0x53, 0xAC], &position.to_be_bytes());
            });
        });
        out
    };
    let front = if film.cued > 0 { seek(0).len() } else { 0 } + head.len();
    let mut segment =
        if film.cued > 0 { seek((front + clusters.len()) as u64) } else { Vec::new() };
    segment.extend(head);
    segment.extend(clusters);
    if film.cued > 0 {
        master(&mut segment, CUES, |cues| {
            for (time, track, cluster, relative, duration) in cued {
                master(cues, &[0xBB], |point| {
                    uint(point, &[0xB3], time);
                    master(point, &[0xB7], |place| {
                        uint(place, &[0xF7], track);
                        uint(place, &[0xF1], front as u64 + cluster);
                        uint(place, &[0xF0], relative);
                        if let Some(duration) = duration {
                            uint(place, &[0xB2], duration);
                        }
                    });
                });
            }
        });
    }
    let mut file = Vec::new();
    master(&mut file, EBML, |ebml| el(ebml, &[0x42, 0x82], b"matroska"));
    file.extend_from_slice(SEGMENT);
    match film.duration {
        true => size(&mut file, segment.len() as u64),
        false => file.push(0xFF),
    }
    file.extend(segment);
    file
}

/// Seeds written by hand into `raw/mkv`.
pub fn mkv(root: &Path, raw: &Path) -> Result<(), Error> {
    let dir = raw.join("mkv");
    util::write(&dir.join("zlib_text.mkv"), &zlib_text())?;
    for (name, of) in &FILMS {
        util::write(&dir.join(name), &film(of))?;
    }
    // two files joined, their Tracks alike and the Cues of the first alone read
    let captions = film(&Film { caption_every: 7, cued: ALL, sound: false, secs: 20, ..FILM });
    util::write(&dir.join("joined_captions.mkv"), &captions.repeat(2))?;
    let sines = root.join("plugins/audio/opus/tests/fixtures/sines_5_1.mka");
    if sines.is_file() {
        let mut padded = util::read(&sines)?;
        padded.extend_from_slice(&[0; 64]);
        util::write(&dir.join("zero_tail.mka"), &padded)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_take_the_shortest_vint() {
        let enc = |n| {
            let mut v = Vec::new();
            size(&mut v, n);
            v
        };
        assert_eq!(enc(0), [0x80]);
        assert_eq!(enc(126), [0xFE]);
        assert_eq!(enc(127), [0x40, 0x7F]);
        assert_eq!(enc(1000), [0x43, 0xE8]);
    }

    #[test]
    fn adler32_matches_rfc_1950() {
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
    }

    #[test]
    fn the_films_are_small_and_cued_where_they_say() {
        for (name, of) in &FILMS {
            let file = film(of);
            assert!(file.len() < 64 << 10, "{name} is {} octets", file.len());
            let clusters: Vec<usize> =
                (0..file.len()).filter(|at| file[*at..].starts_with(CLUSTER)).collect();
            assert_eq!(clusters.len() as u64, of.secs, "{name}");
            let cues = (0..file.len()).filter(|at| file[*at..].starts_with(CUES)).count();
            // the SeekHead names them and they follow
            assert_eq!(cues, if of.cued > 0 { 2 } else { 0 }, "{name}");
        }
    }

    #[test]
    fn the_zlib_seed_carries_its_encoding_and_clusters() {
        let f = zlib_text();
        let has = |id: &[u8]| f.windows(id.len()).any(|w| w == id);
        assert!(f.starts_with(EBML) && has(&[0x6D, 0x80]) && has(&[0x50, 0x34]));
        assert_eq!(f.windows(4).filter(|w| *w == CLUSTER).count(), 2);
        assert_eq!(zlib_zeros(1).len(), 2 + 4 + 4);
    }
}
