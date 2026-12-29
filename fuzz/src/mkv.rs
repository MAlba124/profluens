//! `mkvdemux` made as the player makes it.

// Head copied once per input.
#![allow(clippy::disallowed_methods)]

use profluens_containers::mkv::ebml::{self, id};
use profluens_containers::mkv::element::MAX_KEY_BACKS;
use profluens_containers::mkv::encoding::Step;
use profluens_containers::mkv::reader::MatroskaReader;
use profluens_containers::mkv::{Cue, Cues, MkvDemux, Parsed, Track};
use profluens_core::buffer::BufferFlags;
use profluens_core::ctx::StreamKind;
use profluens_core::pipeline::CAPTION_REACH;

use crate::alike::Hold;
use crate::rig::{Bounds, Made, Plan, Played, Row, Target};

pub const TARGET: Target = Target {
    make,
    bounds: Bounds {
        heap_per_byte: 192,
        heap_per_head: 8,
        heap_fixed: 0,
        out_per_byte: 3,
        out_per_head: 4,
    },
};

/// The head is everything before the first Cluster, at most 8 MiB (lib/play/src/head.rs).
fn make(file: &[u8], _variant: u8) -> Option<Made> {
    let cluster = file.windows(4).position(|w| w == profluens_containers::mkv::ebml::id::CLUSTER);
    let end = cluster.unwrap_or(file.len()).min(8 << 20);
    let element = Box::new(MkvDemux::new(file[..end].to_vec()));
    let out_scale = expansion(file, end);
    Some(Made { element, sink: MkvDemux::IN, head_len: end, statics: &[], out_scale })
}

/// Deflate's ceiling, a 258 octet match costs a little over 2 bits (RFC 1951 3.2.5).
const DEFLATE_MAX_RATIO: usize = 1032;

/// How far a track of the head may expand its frames. zlib multiplies by its ratio, header
/// stripping adds its prefix to each frame, and a laced frame costs an input octet at least.
/// A Tracks behind the head replaces its tracks, so each one counts where the file has more.
fn expansion(file: &[u8], head: usize) -> usize {
    let later = file[head..].windows(4).any(|window| window == id::TRACKS);
    let ends = file.windows(4).enumerate().skip(head + 1);
    let ends = ends.filter(|(_, window)| later && [id::CLUSTER, id::TRACKS].contains(window));
    // the head as the element reads it, one that ends is looked through behind its damage
    let named = Parsed::of(&file[..head]).map_or(1, |parsed| expands(&parsed.tracks));
    let (mut reader, mut from, mut most) = (MatroskaReader::new(), 0, named);
    for end in [head].into_iter().chain(ends.map(|(at, _)| at)).chain([file.len()]) {
        let _ = reader.push(&file[from..end]);
        while reader.next_frame().is_some() {}
        most = most.max(expands(reader.tracks()));
        from = end;
        if !later {
            break;
        }
    }
    most
}

fn expands(tracks: &[Track]) -> usize {
    let coded = tracks.iter().filter(|t| t.coding.transforms());
    let scale = |steps: &[Step]| {
        steps.iter().fold(1usize, |n, step| match step {
            Step::Zlib => n.saturating_mul(DEFLATE_MAX_RATIO),
            Step::Strip(prefix) => n.saturating_add(prefix.len()),
        })
    };
    coded.map(|t| scale(&t.coding.frames)).max().unwrap_or(1)
}

/// A block where it lies.
struct Placed {
    track: u64,
    /// Before zero for sound ahead of the start.
    tick: i64,
    key: bool,
    cluster: u64,
    /// Behind the Cluster's header, what a CueRelativePosition says.
    relative: u64,
    /// The ticks its BlockDuration states.
    ticks: Option<u64>,
    laced: bool,
}

fn block_of(body: &[u8]) -> Option<(u64, i16, u8)> {
    let (track, len, _) = ebml::read_vint(body, 0).ok()?;
    let rest = body.get(len..len + 3)?;
    Some((track, i16::from_be_bytes([rest[0], rest[1]]), rest[2]))
}

fn uint(body: &[u8]) -> u64 {
    body.iter().fold(0, |value, octet| value << 8 | u64::from(*octet))
}

/// The blocks of the first Segment in the order stored and whether another one follows, None for
/// a file laid out any other way than a muxer does.
fn placed(file: &[u8]) -> Option<(Vec<Placed>, bool)> {
    let (mut blocks, mut at) = (Vec::new(), 0);
    let (mut cluster, mut tick, mut segments) = (None, None, 0);
    while at < file.len() {
        let header = ebml::read_element_header(file, at).ok()?;
        let start = header.data_start;
        if header.id == id::SEGMENT {
            segments += 1;
            if segments > 1 {
                break;
            }
            at = start;
            continue;
        }
        if header.id == id::CLUSTER {
            (cluster, tick) = (Some((at as u64, start)), None);
            at = start;
            continue;
        }
        let end = start.checked_add(usize::try_from(header.size?).ok()?)?;
        let body = file.get(start..end)?;
        let block = match header.id {
            is if is == id::SIMPLE_BLOCK => Some((body, None, None)),
            is if is == id::BLOCK_GROUP => {
                let (mut inner, mut block, mut key, mut ticks) = (0, None, true, None);
                while inner < body.len() {
                    let child = ebml::read_element_header(body, inner).ok()?;
                    let to = child.data_end().ok()??;
                    if child.id == id::BLOCK {
                        block = Some(body.get(child.data_start..to)?);
                    }
                    if child.id == id::BLOCK_DURATION {
                        ticks = Some(uint(body.get(child.data_start..to)?));
                    }
                    key &= child.id != id::REFERENCE_BLOCK;
                    inner = to;
                }
                Some((block?, Some(key), ticks))
            }
            is => {
                if is == id::TIMESTAMP {
                    tick = Some(i64::try_from(uint(body)).ok()?);
                }
                None
            }
        };
        if let Some((block, key, ticks)) = block {
            let ((byte, from), (track, rel, flags)) = (cluster?, block_of(block)?);
            blocks.push(Placed {
                track,
                tick: tick?.checked_add(i64::from(rel))?,
                key: key.unwrap_or(flags & 0x80 != 0),
                cluster: byte,
                relative: (at - from) as u64,
                ticks,
                laced: flags & 0x06 != 0,
            });
        }
        at = end;
    }
    (segments > 0).then_some((blocks, segments > 1))
}

/// Whether a Cluster holds something without the Timestamp it must have (RFC 9559 section 5.1.3.1).
/// Only its cue says the time of a block there, and finds one that damage hides in another element.
pub fn timeless(file: &[u8]) -> bool {
    let (mut at, mut timed, mut empty) = (0, true, true);
    while let Ok(header) = ebml::read_element_header(file, at) {
        let cluster = header.id == id::CLUSTER;
        let block = [id::SIMPLE_BLOCK, id::BLOCK_GROUP].contains(&header.id);
        if !timed && (block || cluster && !empty) {
            return true;
        }
        timed = (timed || header.id == id::TIMESTAMP) && !cluster;
        empty = cluster;
        at = past(file, &header);
    }
    !timed && !empty
}

/// Whether an element read past holds a Cluster ID, which a seek into it takes for a Cluster.
pub fn decoy(file: &[u8]) -> bool {
    let mut at = 0;
    while let Ok(header) = ebml::read_element_header(file, at) {
        at = past(file, &header);
        let body = &file[header.data_start.min(at)..at];
        // a SeekHead names it and no Timestamp follows there
        if header.id != id::SEEK_HEAD && body.windows(4).any(|window| window == id::CLUSTER) {
            return true;
        }
    }
    false
}

/// Where a walk goes on from an element, into a Segment or a Cluster and past any other.
fn past(file: &[u8], header: &ebml::ElementHeader<'_>) -> usize {
    if header.id == id::SEGMENT || header.id == id::CLUSTER {
        return header.data_start;
    }
    let size = header.size.and_then(|size| usize::try_from(size).ok()).unwrap_or(file.len());
    header.data_start.saturating_add(size).min(file.len())
}

/// A muxer stores nothing further than this behind what it stored before.
const DISORDER: u64 = 1_000_000_000;
/// A gap between two blocks or keyframes of a track beyond this ends its pad or a search for a
/// keyframe (`OVER_NS` in mkv/element.rs, `BACK_FAR` in mkv/index.rs).
pub const GAP: u64 = 20_000_000_000;

/// Whether the times and the Duration of the file say where its blocks lie.
fn timed(head: &Parsed, cues: &Cues, blocks: &[Placed], linear: &Played) -> Option<()> {
    let time = |block: &Placed| (block.tick.max(0) as u64).checked_mul(head.tick);
    let mut last = 0;
    for block in blocks {
        let at = time(block)?;
        (at.checked_add(DISORDER)? >= last).then_some(())?;
        last = last.max(at);
    }
    let kinds = head.tracks.iter().zip(&linear.kinds).zip(0..);
    for ((track, kind), pad) in kinds {
        let own = || blocks.iter().filter(|block| block.track == track.track_number);
        let (mut before, mut keyed) = (0, 0);
        for block in own() {
            let at = time(block)?;
            let video = *kind == StreamKind::Video;
            // a sound or a caption is stored as it plays
            (video || at >= before).then_some(())?;
            (kind.sparse() || at.saturating_sub(before) < GAP).then_some(())?;
            before = before.max(at);
            if block.key {
                (!video || at >= keyed && at - keyed < GAP).then_some(())?;
                keyed = at;
            }
        }
        // pictures say themselves what is a keyframe, a seek walks back past a few that are none
        let header = |flags: BufferFlags| flags.contains(BufferFlags::HEADER);
        let rows = || linear.rows.iter().filter(|row| row.pad == pad && !header(row.flags));
        if *kind == StreamKind::Video && rows().next().is_some() {
            (rows().count() == own().count()).then_some(())?;
            // the first keyframe has none before it to walk back to, nor is one gone back to
            // that the Cues of its track leave out
            let mut backs = MAX_KEY_BACKS;
            let named = cues.track(track.track_number);
            let known =
                |block: &Placed| named.is_none_or(|view| view.clusters().contains(&block.cluster));
            for (row, block) in rows().zip(own()) {
                match (block.key, row.flags.contains(BufferFlags::KEYFRAME)) {
                    (_, true) if known(block) => backs = 0,
                    (true, false) => backs += 1,
                    _ => {}
                }
                (backs <= MAX_KEY_BACKS).then_some(())?;
            }
        }
    }
    let first = blocks.iter().filter_map(time).min().unwrap_or(0);
    let spans = |duration: u64| last <= duration && duration - last <= (last - first) + DISORDER;
    head.duration_ns.is_none_or(spans).then_some(())
}

fn cues_of(file: &[u8], head: &Parsed) -> Cues {
    let at = head.cues_pos().and_then(|at| usize::try_from(at).ok());
    let body = at.and_then(|at| file.get(at..)).unwrap_or_default();
    Cues::parse(body, head.segment_data_start(), head.tick)
}

/// Whether the Cues name blocks where they lie, and every one of a caption track they name.
fn cued(cues: &Cues, head: &Parsed, blocks: &[Placed], linear: &Played) -> bool {
    if cues.is_empty() {
        // none stated or none where they are, one up at a seek is then looked for no further back
        let short = |block: &Placed| {
            block.ticks.is_none_or(|ticks| ticks.saturating_mul(head.tick) <= CAPTION_REACH)
        };
        return head.next_head().is_none() && blocks.iter().all(short);
    }
    let places = |cue: Cue| {
        blocks.iter().any(|block| {
            let here = (block.track, block.cluster) == (cue.track, cue.byte);
            let at = (block.tick.max(0) as u64).saturating_mul(head.tick);
            let timed = at.abs_diff(cue.time_ns) <= head.tick;
            // a cue that ends its caption early hides one still up at a seek
            let lasts = block.ticks.map(|ticks| ticks.saturating_mul(head.tick));
            let ends = cue.duration_ns.is_none_or(|cued| lasts == Some(cued));
            // a lace holds no frame alone (RFC 9559 section 10.3), one cued is not read
            let whole =
                !block.laced && cue.relative.is_none_or(|relative| relative == block.relative);
            here && timed && ends && whole
        })
    };
    let mut tracks = head.tracks.iter().zip(&linear.kinds).filter(|(_, kind)| kind.sparse());
    let whole = tracks.all(|(track, _)| {
        let own = blocks.iter().filter(|block| block.track == track.track_number).count();
        cues.track(track.track_number).is_none_or(|view| view.len() == own)
    });
    whole && cues.iter().all(places)
}

/// A pushed file is read from where an estimate or a keyframe known puts it and never goes back.
/// A pulled one is where its times and Cues are right. The Cues of a file with another joined
/// behind it are held to its own blocks, and times that start over place no seek but one of
/// captions alone, which goes by the Cues.
pub fn hold(plan: &Plan, file: &[u8], linear: &Played) -> Hold {
    if !plan.pull {
        return Hold::Whole;
    }
    let cluster = file.windows(4).position(|window| window == id::CLUSTER);
    let head = cluster.and_then(|at| Parsed::of(&file[..at]).ok());
    let Some(head) = head else { return Hold::Whole };
    let (cues, laid) = (cues_of(file, &head), placed(file));
    let true_cues = laid.as_ref().is_some_and(|(blocks, _)| cued(&cues, &head, blocks, linear));
    let joined = laid.as_ref().is_some_and(|(_, joined)| *joined);
    let sparse = |row: &Row| linear.kinds.get(row.pad).is_some_and(|kind| kind.sparse());
    // captions of any other muxer are walked for, right with Cues that lie
    if head.cues_captions && !cues.is_empty() && linear.rows.iter().all(sparse) {
        match (true_cues, joined) {
            (false, _) => return Hold::Misled,
            (true, true) => return Hold::Point,
            (true, false) => {}
        }
    }
    // a seek past the octets of a file cut short ends the run, its estimate goes by the size stated
    if head.segment_end.is_some_and(|end| end > file.len() as u64) {
        return Hold::Whole;
    }
    let timed =
        laid.is_some_and(|(blocks, _)| !joined && timed(&head, &cues, &blocks, linear).is_some());
    if true_cues && timed { Hold::Point } else { Hold::Played }
}

#[cfg(test)]
mod tests {
    use super::*;
    use profluens_containers::mkv::ebml::{self, id};

    fn el(out: &mut Vec<u8>, i: &[u8], body: &[u8]) {
        ebml::write_id(out, i);
        ebml::write_size(out, body.len() as u64);
        out.extend_from_slice(body);
    }

    /// The reviewer's input, a strip track of `prefix` then blocks of 256 empty laced frames.
    fn strip_laced(prefix: usize) -> Vec<u8> {
        let mut comp = Vec::new();
        ebml::write_uint(&mut comp, id::CONTENT_COMP_ALGO, 3);
        el(&mut comp, id::CONTENT_COMP_SETTINGS, &vec![0; prefix]);
        let mut enc = Vec::new();
        ebml::write_uint(&mut enc, id::CONTENT_ENCODING_ORDER, 0);
        ebml::write_uint(&mut enc, id::CONTENT_ENCODING_SCOPE, 1);
        ebml::write_uint(&mut enc, id::CONTENT_ENCODING_TYPE, 0);
        el(&mut enc, id::CONTENT_COMPRESSION, &comp);
        let mut encs = Vec::new();
        el(&mut encs, id::CONTENT_ENCODING, &enc);
        let mut te = Vec::new();
        ebml::write_uint(&mut te, id::TRACK_NUMBER, 1);
        ebml::write_uint(&mut te, id::TRACK_TYPE, 1);
        ebml::write_string(&mut te, id::CODEC_ID, "V_VP9");
        el(&mut te, id::CONTENT_ENCODINGS, &encs);
        let mut tracks = Vec::new();
        el(&mut tracks, id::TRACK_ENTRY, &te);
        let mut f = Vec::new();
        let mut head = Vec::new();
        ebml::write_string(&mut head, id::DOC_TYPE, "matroska");
        el(&mut f, id::EBML, &head);
        ebml::write_id(&mut f, id::SEGMENT);
        ebml::write_unknown_size(&mut f);
        el(&mut f, id::TRACKS, &tracks);
        ebml::write_id(&mut f, id::CLUSTER);
        ebml::write_unknown_size(&mut f);
        ebml::write_uint(&mut f, id::TIMESTAMP, 0);
        let mut block = vec![0x81, 0, 0, 0x82, 0xFF];
        block.extend([0; 255]);
        for _ in 0..16 {
            el(&mut f, id::SIMPLE_BLOCK, &block);
        }
        f
    }

    #[test]
    fn a_cluster_without_its_timestamp_is_told() {
        let of = |kids: &[(&[u8], &[u8])]| {
            let (mut body, mut out) = (Vec::new(), Vec::new());
            kids.iter().for_each(|(name, kid)| el(&mut body, name, kid));
            el(&mut out, id::CLUSTER, &body);
            out
        };
        let (time, block): ((&[u8], &[u8]), (&[u8], &[u8])) =
            ((id::TIMESTAMP, &[1]), (id::SIMPLE_BLOCK, &[0x81, 0, 0, 0x80, 7]));
        let hides: (&[u8], &[u8]) = (&[0x19, 0x81, 0, 0xA0], &[0xA1, 0x81, 0]);
        let sound = [of(&[time, block]), of(&[]), of(&[(id::VOID, &[0]), time, block])].concat();
        assert!(!timeless(&sound));
        for broken in [of(&[block, time]), of(&[hides])] {
            assert!(timeless(&[&sound[..], &broken].concat()), "last");
            assert!(timeless(&[&broken[..], &sound].concat()), "first");
        }
    }

    #[test]
    fn the_dictionary_names_every_element() {
        let source = include_str!("../../plugins/containers/src/mkv/ebml.rs");
        let dict = include_str!("../dict/mkv.dict");
        let mut named = 0;
        for line in source.lines().filter_map(|line| line.trim().strip_prefix("pub const ")) {
            let Some((name, octets)) = line.split_once(": &[u8] = &[") else { continue };
            let octets = octets.trim_end_matches("];").split(", ");
            let id: String = octets.map(|octet| octet.replace("0x", "\\x")).collect();
            assert!(dict.contains(&format!("=\"{id}\"")), "{name} is not in dict/mkv.dict");
            named += 1;
        }
        assert!(named > 100, "{named} ids found");
    }

    #[test]
    fn strip_counts_as_expanding_and_a_capped_prefix_stays_in_bound() {
        let cap = profluens_containers::mkv::encoding::MAX_STRIP;
        let head = strip_laced(cap);
        assert_eq!(expansion(&head, head.len()), cap + 1);
        // a Tracks behind the head counts too
        assert_eq!(
            expansion(&[&strip_laced(1), &head[..]].concat(), strip_laced(1).len()),
            cap + 1
        );
        let refused = strip_laced(1 << 20);
        assert_eq!(expansion(&refused, refused.len()), 1, "a refused track passes as stored");
        // sb_18 and sb_19, pushed and pulled, and the same at the cap
        for (control, prefix) in [(0x18, 1 << 20), (0x19, 1 << 20), (0x18, cap), (0x19, cap)] {
            let plan = crate::Plan::decode(&[control, 5]);
            let ran = crate::run(&plan, &strip_laced(prefix), &TARGET);
            assert!(ran.is_ok(), "{control:#x} prefix {prefix}: {}", ran.err().unwrap());
        }
    }
}
