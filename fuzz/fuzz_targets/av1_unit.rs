//! What an AV1 temporal unit shows, `profluens_bitstream::av1::parse::shown`, and the av1C a muxer
//! writes from one. Input is a knob byte then the bytes. `knob & 3` picks the mode, 0 units a
//! reference writer made whose count is known, 1 any bytes, 2 units each behind a `u16` LE length
//! through dav1d, which must never put out more pictures of an intact unit than were counted, 3 the
//! av1C.

#![no_main]
// Fuzz target, not an element.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use libfuzzer_sys::fuzz_target;
use profluens_bitstream::av1::parse::obu;
use profluens_bitstream::av1::parse::shown::{Seq, shown};
use profluens_codec_parsers::{av1::parse_sequence_header, config, head};
use profluens_dav1d::dav1d::{Decoder, PictureSupply, Settings, Stamps};
use profluens_dav1d::tu::Last;
use profluens_fuzz::obu::{Header, put_obu};
use profluens_video::av1::{
    self, OBU_FRAME, OBU_FRAME_HEADER, OBU_REDUNDANT_FRAME_HEADER, OBU_SEQUENCE_HEADER,
    OBU_TILE_GROUP,
};
use profluens_video::bits::BitWriter;

/// Keeps a mutated size from costing a slow decode, the fixtures are at most 256x128.
const PIXELS_MAX: u32 = 1 << 18;
const UNITS_MAX: usize = 64;

fuzz_target!(|data: &[u8]| {
    let Some((&knob, rest)) = data.split_first() else {
        return;
    };
    match knob & 3 {
        0 => written(rest),
        1 => any(rest),
        2 => decoded(rest),
        _ => record(rest),
    }
});

/// A sequence header at level 0 of a 1x1 picture with every tool off.
fn sequence(reduced: bool, idc: u16) -> Vec<u8> {
    let mut w = BitWriter::default();
    w.put(0, 3).put(u32::from(reduced), 1).put(u32::from(reduced), 1);
    if reduced {
        w.put(0, 5);
    } else {
        // no timing info, no display delay, one operating point
        w.put(0, 1 + 1 + 5).put(u32::from(idc), 12).put(0, 5);
    }
    w.put(0, 4 + 4 + 1 + 1);
    if !reduced {
        w.put(0, 1); // frame_id_numbers_present_flag
    }
    w.put(0, 3);
    if !reduced {
        // no order hint, then screen content tools off
        w.put(0, 4 + 1 + 1 + 1);
    }
    // superres to restoration, 8 bit 4:2:0 of unspecified colour, no film grain, trailing bits
    w.put(0, 3 + 1 + 1 + 1 + 1 + 2 + 1 + 1).put(1, 1);
    w.into_bytes()
}

/// Four bytes an OBU, the count kept by what was written rather than by reading it back.
fn written(bytes: &[u8]) {
    let mut unit = Vec::new();
    let mut want = Seq::default();
    let mut count = 0;
    for op in bytes.chunks_exact(4) {
        let (temporal, spatial) = (op[1] & 7, op[1] >> 3 & 3);
        let layers = (op[0] & 8 != 0).then_some((temporal, spatial));
        let mut put = |obu_type: u8, payload: &[u8]| {
            put_obu(&mut unit, Header { obu_type, forbidden: op[0] & 16 != 0, layers }, payload);
        };
        let taken = want.idc == 0
            || layers.is_none()
            || (want.idc & 1 << temporal != 0 && want.idc & 0x100 << spatial != 0);
        match op[0] & 7 {
            0 => {
                let reduced = op[2] & 0x80 != 0;
                let idc = u16::from_le_bytes([op[3], op[2] & 0x0F]);
                put(OBU_SEQUENCE_HEADER, &sequence(reduced, idc));
                // An operating point without a temporal or a spatial layer breaks the header.
                let layered = idc == 0 || (idc & 0xFF != 0 && idc & 0xF00 != 0);
                if reduced || layered {
                    want = Seq { reduced, idc: if reduced { 0 } else { idc } };
                }
            }
            1 => put(OBU_SEQUENCE_HEADER, &sequence(false, 0x101)[..usize::from(op[2] & 3)]),
            kind @ 2..=5 => {
                let frame = kind < 4;
                let (existing, show) = (op[2] & 1 != 0, op[2] & 2 != 0);
                let payload =
                    [u8::from(existing) << 7 | (op[2] >> 2 & 3) << 5 | u8::from(show) << 4];
                put(if frame { OBU_FRAME } else { OBU_FRAME_HEADER }, &payload);
                let shows = want.reduced || if existing { !frame } else { show };
                count += u32::from(taken && shows);
            }
            // every type that shows nothing
            _ => put([2, 4, 5, 7, 8, 9, 14, 15][usize::from(op[2] & 7)], &op[2..]),
        }
    }
    let mut seq = Seq::default();
    assert_eq!((shown(&unit, &mut seq), seq), (count, want));
}

fn any(bytes: &[u8]) {
    let mut seq = Seq::default();
    let count = shown(bytes, &mut seq);
    let walk: Vec<_> = av1::obus(bytes).map_while(Result::ok).collect();
    assert!(count as usize <= walk.len(), "{count} frames in {} OBUs", walk.len());
    // A decoder that refuses the forbidden bit walks a prefix of the same OBUs.
    let strict: Vec<_> = obu::obus(bytes).collect();
    assert!(walk.starts_with(&strict));
    assert!(walk.get(strict.len()).is_none_or(|o| o.forbidden), "the strict walk ended early");
    // The same OBUs with minimal size fields, whole and split in two, count the same.
    let mut whole = Vec::new();
    let mut half = 0;
    for (index, o) in walk.iter().enumerate() {
        if index == walk.len() / 2 {
            half = whole.len();
        }
        let layers = o.extension.then_some((o.temporal_id, o.spatial_id));
        let header = Header { obu_type: o.obu_type, forbidden: o.forbidden, layers };
        put_obu(&mut whole, header, o.payload);
    }
    let mut again = Seq::default();
    assert_eq!((shown(&whole, &mut again), again), (count, seq), "re-framed");
    let mut split = Seq::default();
    let parts = shown(&whole[..half], &mut split) + shown(&whole[half..], &mut split);
    assert_eq!((parts, split), (count, seq), "split in two");
}

fn records(mut data: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let (len, rest) = data.split_first_chunk::<2>()?;
        let (unit, tail) = rest.split_at(usize::from(u16::from_le_bytes(*len)).min(rest.len()));
        data = tail;
        Some(unit)
    })
}

/// Whether each frame's own header is in `unit`. dav1d reads a redundant header with none before
/// it as the frame's, and tiles with none finish the frame of the unit before.
fn whole(unit: &[u8]) -> bool {
    let mut header = false;
    av1::obus(unit).map_while(Result::ok).all(|o| {
        header |= matches!(o.obu_type, OBU_FRAME | OBU_FRAME_HEADER);
        match o.obu_type {
            OBU_REDUNDANT_FRAME_HEADER => false,
            OBU_TILE_GROUP => header,
            _ => true,
        }
    })
}

fn decoded(bytes: &[u8]) {
    let settings = Settings { threads: 1, frame_delay: 1, frame_size_limit: PIXELS_MAX };
    let supply = PictureSupply::new();
    let mut decoder = Decoder::open(&settings, &supply).expect("dav1d opens");
    let mut seq = Seq::default();
    let mut last = Last::default();
    let mut counted = Vec::new();
    let mut intact = true;
    // Every picture as its unit's serial and its place among all, `kept` those let out.
    let mut pictures: Vec<(i64, usize)> = Vec::new();
    let mut kept = Vec::new();
    for unit in records(bytes).filter(|unit| !unit.is_empty()).take(UNITS_MAX) {
        let serial = counted.len() as i64;
        let count = shown(unit, &mut seq);
        intact &= whole(unit);
        counted.push(count);
        last.note(serial, count);
        let mut take = |serial: i64| {
            let picture = (serial, pictures.len());
            pictures.push(picture);
            last.take(serial, picture, |picture| kept.push(picture));
        };
        // A broken unit fails, the pictures ahead of the damage still come out.
        let _ = decoder.decode(unit, Stamps { timestamp: 0, duration: 0, serial }, |picture| {
            take(picture.serial());
        });
        // Each error drops what was left of a unit, so the second drain ends.
        let _ = decoder.drain(|picture| take(picture.serial()));
        decoder.drain(|picture| take(picture.serial())).expect("a drain after a failed one");
    }
    last.flush(|picture| kept.push(picture));
    if !intact {
        return;
    }
    for (serial, &count) in counted.iter().enumerate() {
        let got = pictures.iter().filter(|p| p.0 == serial as i64).count();
        assert!(got <= count as usize, "unit {serial} put out {got} pictures, {count} counted");
    }
    let mut want = pictures.clone();
    want.reverse();
    want.dedup_by_key(|picture| picture.0);
    want.reverse();
    assert_eq!(kept, want, "not the last picture of each unit, counted {counted:?}");
}

fn record(bytes: &[u8]) {
    let _ = config::leading_temporal_delimiter(bytes);
    if let Ok(whole) = head::head("av1", bytes) {
        assert_eq!(head::head("av1", &whole).as_ref(), Ok(&whole), "a head read again differs");
    }
    let Ok((config, seq)) = config::av1c(bytes) else {
        return;
    };
    let (obu, len) = av1::next_obu(&config[4..]).expect("the OBU of an av1C");
    assert_eq!((obu.obu_type, len), (OBU_SEQUENCE_HEADER, config.len() - 4));
    assert_eq!(parse_sequence_header(obu.payload), Ok(seq));
    assert_eq!(config[1], seq.seq_profile << 5 | seq.seq_level_idx_0);
    assert_eq!(config::config_depth("av1", &config), seq.color.bit_depth);
    assert_eq!(config::av1c(&config[4..]).as_ref(), Ok(&(config.clone(), seq)));
}
