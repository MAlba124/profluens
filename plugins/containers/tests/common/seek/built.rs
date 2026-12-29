//! Films made in code, every unit's bytes its own.

use profluens_containers::mkv::{MatroskaWriter, TrackConfig};
use profluens_containers::mp4::writer::{self, Entry, Run, Sample, Table, TrackHead, TrackMoov};

const MS: u64 = 1_000_000;
/// A Baseline record, 128 by 96.
const AVCC: [u8; 39] = [
    0x01, 0x42, 0xC0, 0x0A, 0xFF, 0xE1, 0x00, 0x17, 0x67, 0x42, 0xC0, 0x0A, 0xD9, 0x02, 0x0D, 0xB0,
    0x11, 0x00, 0x00, 0x03, 0x00, 0x01, 0x00, 0x00, 0x03, 0x00, 0x1E, 0x0F, 0x12, 0x26, 0x48, 0x01,
    0x00, 0x05, 0x68, 0xCB, 0x83, 0xCB, 0x20,
];
const AAC: [u8; 2] = [0x11, 0x90];

const VIDEO: usize = 0;
const SOUND: usize = 1;
const TEXT: usize = 2;

/// Pictures a second and a group.
const RATE: u64 = 25;
const GROUP: u64 = 20;
const SECONDS: u64 = 5;
/// Captions as they start and how long they are up, in ms.
const LINES: [(u64, u64); 4] = [(300, 500), (1_050, 2_500), (3_600, 150), (4_100, 700)];

/// One unit in the order it is stored.
struct Stored {
    track: usize,
    pts: u64,
    lasts: u64,
    key: bool,
    data: Vec<u8>,
}

/// Pictures in groups of I, then P ahead of the two B it closes, sound and captions beside them.
fn story() -> Vec<Stored> {
    let mut out = Vec::new();
    let (mut packets, mut lines) = (0u64, LINES.iter().peekable());
    for at in 0..RATE * SECONDS {
        let within = at % GROUP;
        let last = GROUP - 1;
        // decoded 0, 3 1 2, 6 4 5, ... with one P at the end of a group whose rest is short
        let shown = match within {
            0 => 0,
            place if place > last - last % 3 => place,
            place if place % 3 == 1 => place + 2,
            place => place - 1,
        };
        let pts = (at - within + shown) * 1_000 / RATE * MS;
        let size = if within == 0 { 1_800 } else { 400 + 10 * (at % 7) as usize };
        let mut data = vec![0x21; size];
        data[..4].copy_from_slice(&(size as u32 - 4).to_be_bytes());
        data[4] = if within == 0 { 0x65 } else { 0x41 };
        data[5..9].copy_from_slice(&(at as u32 | 0x4000_0000).to_be_bytes());
        out.push(Stored { track: VIDEO, pts, lasts: 40 * MS, key: within == 0, data });
        let until = (at + 1) * 1_000 / RATE;
        while packets * 1024 / 48 < until {
            let mut data = vec![0x21; 90 + (packets % 5) as usize];
            data[1..5].copy_from_slice(&(packets as u32).to_be_bytes());
            let pts = packets * 1024 * 1_000_000_000 / 48_000;
            out.push(Stored { track: SOUND, pts, lasts: 21_333_333, key: true, data });
            packets += 1;
        }
        while let Some((start, lasts)) = lines.next_if(|line| line.0 < until) {
            let data = format!("line at {start}").into_bytes();
            out.push(Stored { track: TEXT, pts: start * MS, lasts: lasts * MS, key: true, data });
        }
    }
    out
}

pub fn matroska(cued: bool, sound: &TrackConfig, text: Option<&str>) -> Vec<u8> {
    let video = TrackConfig::video(1, "V_MPEG4/ISO/AVC", AVCC.to_vec(), 128, 96);
    let mut tracks = vec![video, sound.clone()];
    tracks.extend(text.map(|codec| TrackConfig::audio(3, codec, Vec::new(), 0.0, 0, 0)));
    let count = tracks.len();
    let mut writer = MatroskaWriter::new(tracks);
    writer.set_duration_ns(SECONDS * 1_000 * MS);
    if cued {
        writer.enable_cues();
    }
    let mut out = Vec::new();
    writer.write_header(&mut out).unwrap();
    for unit in story().iter().filter(|unit| unit.track < count) {
        let track = unit.track as u64 + 1;
        writer.write_frame(&mut out, track, unit.pts, &unit.data, unit.key).unwrap();
    }
    writer.finalize(&mut out);
    out
}

fn heads() -> [TrackHead; 3] {
    let text = writer::video_head(3, Entry::Tx3g, 0, 0);
    [
        writer::video_head(1, Entry::Avc(AVCC.to_vec()), 128, 96),
        writer::audio_head(2, Entry::Aac(AAC.to_vec()), 48_000, 2),
        TrackHead { handler: writer::Handler::Text, timescale: 1_000, ..text },
    ]
}

/// The units of the MP4 tracks as `(track, sample, bytes)`, every gap between captions one that
/// clears the text.
fn samples(heads: &[TrackHead; 3]) -> Vec<(usize, Sample, Vec<u8>)> {
    let mut out = Vec::new();
    let mut text_end = 0;
    for unit in story() {
        let scale = heads[unit.track].timescale;
        let ticks = |ns: u64| writer::ticks(ns as i64, scale);
        let mut data = unit.data;
        if unit.track == TEXT {
            data.splice(..0, (data.len() as u16).to_be_bytes());
            if unit.pts > text_end {
                let gap = ticks(unit.pts - text_end) as u32;
                let clear = Sample { size: 2, pts: ticks(text_end), hint: gap, sync: true };
                out.push((TEXT, clear, vec![0, 0]));
            }
            text_end = unit.pts + unit.lasts;
        }
        let hint = if unit.track == SOUND { 1024 } else { ticks(unit.lasts) as u32 };
        let pts = ticks(unit.pts);
        out.push((unit.track, Sample { size: data.len() as u32, pts, hint, sync: unit.key }, data));
    }
    out
}

/// A movie with its samples as the story has them, or all of the sound ahead of the rest.
pub fn movie(sound_ahead: bool) -> Vec<u8> {
    let heads = heads();
    let mut tables = [1, 2, 3].map(|track| Table::new(track).unwrap());
    let mut file = Vec::new();
    writer::ftyp(&mut file, false);
    let patch = writer::mdat_head(&mut file);
    let mut samples = samples(&heads);
    if sound_ahead {
        samples.sort_by_key(|(track, ..)| *track != SOUND);
    }
    for (track, sample, data) in &samples {
        tables[*track].push(*track as u32 + 1, *sample, Some(file.len() as u64)).unwrap();
        file.extend(data);
    }
    let len = file.len() as u64 - (patch as u64 - 8);
    file[patch..patch + 8].copy_from_slice(&len.to_be_bytes());
    let mut dts: Vec<Vec<i64>> = tables.iter().map(|table| vec![0; table.len()]).collect();
    let mut edits = Vec::new();
    for ((head, table), dts) in heads.iter().zip(&tables).zip(dts.iter_mut()) {
        let (pts, hints) = (&table.pts, &table.hints);
        writer::decode_times(head.handler, head.timescale, pts, hints, None, None, dts);
        edits.push(writer::progressive_edit(head, table, dts, 0, 0));
    }
    let tracks: Vec<TrackMoov<'_>> = (0..3)
        .map(|track| TrackMoov {
            head: &heads[track],
            edit: edits[track].0,
            table: Some(&tables[track]),
            dts: &dts[track],
            media_duration: edits[track].1,
        })
        .collect();
    writer::moov(&mut file, &tracks, false);
    file
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    [&(8 + body.len() as u32).to_be_bytes()[..], kind, body].concat()
}

/// The `mfra` FFmpeg writes, for each track a row a fragment at the time its first sample there is
/// shown, whether that is a key or not. A row is the track, the time and the byte of the `moof`.
fn listing(rows: &[(usize, u64, u64)]) -> Vec<u8> {
    let mut lists = Vec::new();
    for track in 0..3 {
        let own: Vec<_> = rows.iter().filter(|row| row.0 == track).collect();
        let head = [1 << 24, track as u32 + 1, 0, own.len() as u32];
        let mut tfra = head.map(u32::to_be_bytes).concat();
        for (_, time, moof) in own {
            // traf, trun and sample 1, an octet each
            tfra.extend([&time.to_be_bytes()[..], &moof.to_be_bytes(), &[1; 3]].concat());
        }
        lists.extend(boxed(b"tfra", &tfra));
    }
    let size = lists.len() as u32 + 24;
    lists.extend(boxed(b"mfro", &[0, size].map(u32::to_be_bytes).concat()));
    boxed(b"mfra", &lists)
}

/// A movie of tables and fragments with its `moov` behind the first `mdat`, as AVFoundation
/// records and leaves one that is cut off.
fn recorded(hybrid: &[u8]) -> Vec<u8> {
    let size = |at: usize| u32::from_be_bytes(hybrid[at..at + 4].try_into().unwrap()) as usize;
    let moov = size(0);
    let mdat = moov + size(moov);
    let past = mdat + size(mdat);
    assert!(&hybrid[moov + 4..moov + 8] == b"moov" && &hybrid[mdat + 4..mdat + 8] == b"mdat");
    let mut head = hybrid[moov..mdat].to_vec();
    let kind = head.windows(4).position(|kind| kind == b"stco").unwrap();
    for place in head[kind + 12..].as_chunks_mut().0.iter_mut().take(size(moov + kind + 8)) {
        *place = (u32::from_be_bytes(*place) - (mdat - moov) as u32).to_be_bytes();
    }
    [&hybrid[..moov], &hybrid[mdat..past], &head, &hybrid[past..]].concat()
}

/// The movie in fragments of `pictures`, a key not first in one where they cut a group. `listed`
/// ends in an `mfra` and has no captions.
pub fn fragments(pictures: usize, listed: bool) -> Vec<u8> {
    let heads = heads();
    // a list that leaves a track out of a fragment sends a seek further back
    let count = if listed { TEXT } else { 3 };
    let mut file = Vec::new();
    writer::ftyp(&mut file, true);
    let bare = |head| TrackMoov {
        head,
        edit: writer::Edit::default(),
        table: None,
        dts: &[],
        media_duration: 0,
    };
    let tracks: Vec<TrackMoov<'_>> = heads[..count].iter().map(bare).collect();
    writer::moov(&mut file, &tracks, true);
    let mut samples = samples(&heads);
    samples.retain(|sample| sample.0 < count);
    let shown: Vec<usize> =
        samples.iter().enumerate().filter(|(_, s)| s.0 == VIDEO).map(|(at, _)| at).collect();
    let mut cuts: Vec<usize> = shown.iter().copied().step_by(pictures).collect();
    cuts.push(samples.len());
    let step = writer::ticks(40 * MS as i64, heads[VIDEO].timescale);
    let (mut decoded, mut rows) = (0, Vec::new());
    for (number, cut) in cuts.windows(2).enumerate() {
        let held = &samples[cut[0]..cut[1]];
        let mut data: Vec<u8> = Vec::new();
        let mut columns = Vec::new();
        for track in 0..count {
            let own = || held.iter().filter(move |sample| sample.0 == track);
            own().for_each(|sample| data.extend(&sample.2));
            let first = own().next().map_or(0, |sample| sample.1.pts);
            let sizes: Vec<u32> = own().map(|sample| sample.1.size).collect();
            let hints: Vec<u32> = own().map(|sample| sample.1.hint).collect();
            let sync: Vec<bool> = own().map(|sample| sample.1.sync).collect();
            // pictures decode one after the other, sound and text as they show
            let base = if track == VIDEO { decoded } else { first };
            let cts: Vec<i64> = match track {
                VIDEO => own().zip(0..).map(|(s, n): (_, i64)| s.1.pts - base - n * step).collect(),
                _ => vec![0; sizes.len()],
            };
            if track == VIDEO {
                decoded += sizes.len() as i64 * step;
            }
            columns.push((base as u64, sizes, hints, cts, sync));
        }
        let runs: Vec<Run<'_>> = columns
            .iter()
            .zip(1..)
            .filter(|(column, _)| !column.1.is_empty())
            .map(|((base_dts, sizes, durations, cts, sync), track)| Run {
                track,
                base_dts: *base_dts,
                sizes,
                durations,
                cts,
                sync,
            })
            .collect();
        for track in 0..count {
            let first = held.iter().find(|sample| sample.0 == track);
            rows.extend(first.map(|first| (track, first.1.pts as u64, file.len() as u64)));
        }
        writer::moof(&mut file, number as u32 + 1, &runs);
        file.extend(data);
    }
    if listed {
        file.extend(listing(&rows));
    }
    file
}

/// The film with each CuePoint `drops` picks made a Void, by its track and which of the track's it
/// is. Cues need not name every key or block (RFC 9559 section 22).
fn partly_cued(mut film: Vec<u8>, drops: fn(u8, usize) -> bool) -> Vec<u8> {
    let cues = film.windows(4).rposition(|id| *id == [0x1C, 0x53, 0xBB, 0x6B]).unwrap();
    // an EBML size, its octets as many as its first says
    let size = |film: &[u8], at: usize| {
        let octets = film[at].leading_zeros() as usize + 1;
        let first = usize::from(film[at]) & ((1 << (8 - octets)) - 1);
        let rest = film[at + 1..at + octets].iter();
        (rest.fold(first, |size, octet| size << 8 | usize::from(*octet)), octets)
    };
    let (len, octets) = size(&film, cues + 4);
    let mut at = cues + 4 + octets;
    let end = at + len;
    let mut seen = [0; 4];
    while at < end {
        let (len, octets) = size(&film, at + 1);
        let next = at + 1 + octets + len;
        if film[at] == 0xBB {
            // CueTrack, one octet long
            let own = film[at..next].windows(2).position(|id| *id == [0xF7, 0x81]).unwrap();
            let track = film[at + own + 2];
            if drops(track, seen[usize::from(track)]) {
                film[at] = 0xEC;
            }
            seen[usize::from(track)] += 1;
        }
        at = next;
    }
    film
}

pub fn films() -> Vec<(&'static str, Vec<u8>)> {
    let mut opus = b"OpusHead\x01\x02\x00\x00\x80\xBB\0\0".to_vec();
    opus.extend([0; 3]);
    let opus = TrackConfig::audio(2, "A_OPUS", opus, 48_000.0, 2, 0);
    let aac = TrackConfig::audio(2, "A_AAC", AAC.to_vec(), 48_000.0, 2, 0);
    vec![
        ("cued_srt.mkv", matroska(true, &aac, Some("S_TEXT/UTF8"))),
        ("uncued_srt.mkv", matroska(false, &aac, Some("S_TEXT/UTF8"))),
        ("cued_pgs.mkv", matroska(true, &opus, Some("S_HDMV/PGS"))),
        (
            "every_other_key_cued.mkv",
            partly_cued(matroska(true, &aac, Some("S_TEXT/UTF8")), |track, nth| {
                track == 1 && nth % 2 == 1
            }),
        ),
        (
            "captions_not_cued.mkv",
            partly_cued(matroska(true, &aac, Some("S_TEXT/UTF8")), |track, _| track == 3),
        ),
        ("movie.mp4", movie(false)),
        ("sound_ahead.mp4", movie(true)),
        ("fragment_a_group.mp4", fragments(GROUP as usize, false)),
        ("fragments_cut_groups.mp4", fragments(7, false)),
        // the last one, which the open reads, has a key, so nothing says that others have none
        ("fragments_listed_without_keys.mp4", fragments(5, true)),
        ("recorded.mov", recorded(include_bytes!("../../fixtures/mp4/frag/frag_hybrid.mp4"))),
    ]
}
