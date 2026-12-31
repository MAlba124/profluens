//! Input is two knob octets then the file. Bits 0-3 of the first pick the caps of the walk and
//! bits 4-7 the reframer, the second is how much of the file is its head.

use profluens_audio::Lead;
use profluens_containers::mkv::ebml::id;
use profluens_containers::mkv::extras::{self, Attachment};
use profluens_containers::mkv::tags::{self, Extent};
use profluens_containers::mkv::walk::{MAX_CHAPTERS_LEN, Meta, MetaAt, MetaOwned};
use profluens_containers::mkv::{
    self, EMITS, Parsed, Reframer, chapter_tag_titles, lead_of, track_colour, track_family,
    track_offers,
};
use profluens_core::fetch::Need;
use profluens_tags::item;

use super::{FILE_MAX, Sunk, chapters_hold, driven, found};

/// The head of an element at most, an ID of 4 octets and a size of 8.
const HEAD_READ: usize = 12;
/// An attachment's label read at most.
const LABEL_READ: usize = 1 << 10;
/// Reads the walk takes of one AttachedFile at most, its head, its children's and its fields.
const FILE_READS: usize = 64;

#[derive(Clone, Copy)]
struct Caps {
    tags: u64,
    picture: u64,
    total: u64,
}

impl Caps {
    fn of(knob: u8) -> Caps {
        Caps {
            tags: [4 << 20, 300][usize::from(knob & 1)],
            picture: [16 << 20, 0, 64, 2048][usize::from(knob >> 1 & 3)],
            total: [32 << 20, 4096][usize::from(knob >> 3 & 1)],
        }
    }
}

pub fn fuzz(input: &[u8]) {
    let Some((&[knob, cut], file)) = input.split_first_chunk::<2>() else { return };
    let file = &file[..file.len().min(FILE_MAX)];
    elements(file);
    let caps = Caps::of(knob);
    let head = file.len() * usize::from(cut) / 255;
    walked(file, head, caps);
    described(&file[..head]);
    reframed(file, knob >> 4);
}

/// Every parser on the raw file and on each element it is for.
fn elements(file: &[u8]) {
    parsers(file);
    for name in [id::TAGS, id::ATTACHMENTS, id::CHAPTERS, id::INFO, id::TRACKS] {
        for at in found(file, name) {
            let element = &file[at..];
            parsers(element);
            if let Extent::Complete { len } = tags::element_extent(element) {
                assert!((name.len()..=element.len()).contains(&len), "{len} past the window");
                assert_eq!(tagged(&element[..len]), tagged(element), "what follows it was read");
            }
        }
    }
}

fn tagged(element: &[u8]) -> (Vec<(String, String)>, Vec<(String, usize, usize)>) {
    let mut sunk = Sunk::new(element);
    tags::parse_tags(element, &mut sunk);
    sunk.bounded();
    assert!(sunk.pictures.is_empty(), "a picture of the Tags");
    let mut art = Sunk::new(element);
    tags::parse_attachments(element, &mut art);
    art.bounded();
    assert!(art.text.is_empty(), "a tag of the Attachments");
    (sunk.text, art.pictures)
}

fn parsers(element: &[u8]) {
    if let Extent::Short { total } = tags::element_extent(element) {
        assert!(total > element.len() as u64);
    }
    let (_, pictures) = tagged(element);
    let _ = (tags::info_duration_ns(element), tags::audio_format(element));

    let files = extras::parse_attachments(element);
    assert!(files.len() <= extras::MAX_ATTACHMENTS);
    let octets: usize = files.iter().map(|file| file.data.len()).sum();
    assert!(octets <= element.len(), "{octets} attached octets");
    let images = files.iter().filter(|file| is_image(file) && !file.data.is_empty()).count();
    // the sink is given no image whose media type is not UTF-8
    assert!(pictures.len() <= images || files.len() == extras::MAX_ATTACHMENTS);

    let chapters = mkv::parse_chapters(element);
    assert!(chapters.chapters.len() <= extras::MAX_CHAPTERS);
    assert!(chapters.default_edition().is_none_or(|at| at < chapters.editions.len()));
    let mut titled = 0usize;
    for (nth, chapter) in chapters.chapters.iter().enumerate() {
        assert!(chapter.edition < chapters.editions.len());
        assert!(chapter.end_ns.is_none_or(|end| end >= chapter.start_ns), "{chapter:?}");
        let depth = chapter.parent.map_or(0, |parent| {
            assert!(parent < nth, "a chapter ahead of its parent");
            assert_eq!(chapters.chapters[parent].edition, chapter.edition);
            chapters.chapters[parent].depth + 1
        });
        assert_eq!(chapter.depth, depth);
        titled += chapter.titles.iter().map(|title| title.text.len()).sum::<usize>();
    }
    // an octet that is no UTF-8 comes out as three
    assert!(titled <= 3 * element.len(), "{titled} title octets");
    let titles = chapter_tag_titles(element);
    assert!(titles.len() <= extras::MAX_CHAPTERS);
    assert!(titles.iter().all(|title| title.uid != 0 && !title.title.text.is_empty()));
    chapters_hold(&item::mkv_chapters(element, element, 0));
}

fn is_image(file: &Attachment) -> bool {
    file.media_type.get(..6).is_some_and(|media| media.eq_ignore_ascii_case("image/"))
}

/// The metadata read by a head of any length is what the whole file as its head gives, where
/// both name the same places.
fn walked(file: &[u8], cut: usize, caps: Caps) {
    let walk = |head| MetaAt::new(head, caps.tags, caps.picture, caps.total);
    let places = |head| {
        tags::index_segment(head).map(|index| (index.tags, index.attachments, index.chapters))
    };
    let mut log = Vec::new();
    let Ok(whole) = driven(&mut walk(file), file, &mut log);
    holds(&whole, &log, file, file.len(), caps);
    let head = &file[..cut];
    log.clear();
    let mut machine = walk(head);
    let Ok(meta) = driven(&mut machine, file, &mut log);
    holds(&meta, &log, file, cut, caps);
    if places(head) == places(file) {
        assert_eq!(meta, whole, "a head of {cut} of {} octets", file.len());
    }
    let reads = log.len();
    let Ok(again) = driven(&mut machine, file, &mut log);
    assert_eq!(again, meta, "a walk that is done starts over");
    assert_eq!(log.len(), 2 * reads);
    let mut owned = MetaOwned::new(head, caps.tags, caps.picture, caps.total);
    let Ok(by_owned) = driven(&mut owned, file, &mut log);
    assert_eq!(by_owned, meta);
    chapters_hold(&item::mkv_chapters(&meta.chapters, &meta.tags, 1 << 40));
    let shown = item::mkv(meta);
    assert!(shown.tags.len() <= item::MAX_TAGS && shown.pictures.len() <= item::MAX_PICTURES);
    assert_eq!(shown.tags.len(), shown.about.len());
    let mut most = 0;
    for about in &shown.about {
        assert!(about.depth <= most, "a tag of none before it");
        most = about.depth + 1;
    }
}

fn holds(meta: &Meta, log: &[Need], file: &[u8], held: usize, caps: Caps) {
    assert!(meta.tags.len() as u64 <= caps.tags && meta.chapters.len() as u64 <= MAX_CHAPTERS_LEN);
    let largest =
        (caps.tags.max(MAX_CHAPTERS_LEN).max(caps.picture) as usize).max(HEAD_READ).max(LABEL_READ);
    let within =
        |need: &Need| need.at.checked_add(need.len as u64).is_some_and(|to| to <= held as u64);
    for need in log {
        assert!(need.len <= largest, "{need:?} past the caps");
        assert!(!within(need), "{need:?} was in the head");
    }
    let whole = |element: &[u8]| {
        element.is_empty() || file.windows(element.len()).any(|window| window == element)
    };
    assert!(whole(&meta.tags) && whole(&meta.chapters), "octets of no element");
    assert!(meta.pictures.len() <= extras::MAX_ATTACHMENTS);
    let kept: u64 = meta.pictures.iter().map(|picture| picture.data.len() as u64).sum();
    assert!(kept <= caps.total, "{kept} image octets");
    for picture in &meta.pictures {
        assert!(is_image(picture) && picture.data.len() as u64 <= caps.picture, "{}", picture.name);
        assert!(picture.data.capacity() <= 2 * file.len(), "room for more than the file has");
    }
    // heads of the masters, then the attached files, each a bounded number of reads
    let files = found_all(file, id::ATTACHED_FILE).min(extras::MAX_ATTACHMENTS);
    let bound = 8 + extras::MAX_ATTACHMENTS + FILE_READS * files;
    assert!(log.len() <= bound, "{} reads, {files} attached files", log.len());
}

fn found_all(file: &[u8], name: &[u8]) -> usize {
    file.windows(name.len()).filter(|window| *window == name).count()
}

/// The tracks of a head and what is said of each.
fn described(head: &[u8]) {
    let Ok(parsed) = Parsed::of(head) else { return };
    let _ = (parsed.bytes(), parsed.cues_pos(), parsed.next_head(), parsed.segment_data_start());
    let mut reader = mkv::MatroskaReader::new();
    let _ = reader.push(head);
    // the head is read as one that ends, damage at its end is looked behind then
    let _ = reader.finish();
    for (track, raw) in parsed.tracks.iter().zip(reader.tracks()) {
        let family = track_family(track);
        assert_eq!(family, track_family(raw), "as the file names it, {}", raw.codec_id);
        // the most a codec's own head has that the file's lacks is the start of a FLAC stream
        assert!(track.codec_private.len() <= raw.codec_private.len() + 8, "{family}");
        assert!(EMITS.contains(&family) || family == "bytes", "{family}");
        let offers = track_offers(track);
        assert!(offers.iter().any(|offer| offer.family == family), "{family} not offered");
        let Lead { pre_roll, packet } = lead_of(track);
        assert!(pre_roll >= track.seek_pre_roll_ns, "{pre_roll} {packet}");
        let _ = (track_colour(track), mkv::codec::pcm_sample(track));
    }
}

/// `block` in units of `size` octet lengths, the units' lengths taken from its own octets.
fn prefixed(block: &[u8], size: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = block;
    while let Some((&len, units)) = rest.split_first() {
        let unit = &units[..usize::from(len).min(units.len())];
        out.extend_from_slice(&(unit.len() as u32).to_be_bytes()[4 - size..]);
        out.extend_from_slice(unit);
        rest = &units[unit.len()..];
    }
    out
}

fn reframed(file: &[u8], knob: u8) {
    let block = &file[..file.len().min(4096)];
    let reframer = match knob {
        0..=3 => Reframer::Nal { length_size: usize::from(knob) + 1 },
        4..=7 => Reframer::Swap { width: knob - 3 },
        8..=11 => Reframer::Flip { width: knob - 7, big: knob & 1 != 0 },
        12 | 13 => Reframer::Narrow { big: knob & 1 != 0 },
        14 => Reframer::Untold,
        _ => Reframer::Passthrough,
    };
    let mut out = Vec::new();
    turned(reframer, block, &mut out);
    let Reframer::Nal { length_size } = reframer else { return };
    let units = prefixed(block, length_size);
    let annex_b = turned(reframer, &units, &mut out).expect("whole units");
    let split = units.len() / 2;
    // a part of whole units turns as it does in the whole
    let mut at = 0usize;
    while at < split {
        let len = units[at..at + length_size].iter().fold(0, |len, &b| len << 8 | usize::from(b));
        at += length_size + len;
    }
    let first = turned(reframer, &units[..at], &mut out).expect("whole units");
    let rest = turned(reframer, &units[at..], &mut out).expect("whole units");
    assert_eq!([first, rest].concat(), annex_b, "units cut at {at}");
}

/// The length a reframer's output has by what it says it does, None for a block it refuses.
fn said(reframer: Reframer, block: &[u8]) -> Option<usize> {
    match reframer {
        Reframer::Passthrough => Some(block.len()),
        Reframer::Untold => said(Reframer::Nal { length_size: 4 }, block),
        Reframer::Swap { width } | Reframer::Flip { width, .. } => {
            block.len().is_multiple_of(usize::from(width)).then_some(block.len())
        }
        Reframer::Narrow { .. } => block.len().is_multiple_of(8).then_some(block.len() / 2),
        Reframer::Nal { length_size } => {
            // units behind start codes pass as they are where they are no lengths
            let coded = block.starts_with(&[0, 0, 1]) || block.starts_with(&[0, 0, 0, 1]);
            lengths(block, length_size).or_else(|| coded.then_some(block.len()))
        }
    }
}

/// The length of units led by `length_size` octets each behind start codes, None where one runs
/// past the block.
fn lengths(block: &[u8], length_size: usize) -> Option<usize> {
    let (mut at, mut len) = (0usize, 0usize);
    // too few octets for a length behind a unit are left out
    while at < block.len() && (at == 0 || block.len() - at >= length_size) {
        let field = block.get(at..at + length_size)?;
        let unit = field.iter().fold(0usize, |len, &b| len << 8 | usize::from(b));
        at = at.checked_add(length_size + unit).filter(|&at| at <= block.len())?;
        len += if unit > 0 { 4 + unit } else { 0 };
    }
    Some(len)
}

fn turned(reframer: Reframer, block: &[u8], out: &mut Vec<u8>) -> Option<Vec<u8>> {
    let copied = reframer.reframe_into(block, out).ok().map(<[u8]>::to_vec);
    assert_eq!(copied.as_ref().map(Vec::len), said(reframer, block), "{reframer:?}");
    let mut own = block.to_vec();
    let says = reframer.rewrites_in_place(block);
    if reframer.reframe_in_place(&mut own) {
        assert_eq!(Some(&own), copied.as_ref(), "{reframer:?} in place");
    } else {
        assert_eq!(own, block, "{reframer:?} left a block half turned");
        assert!(!says, "{reframer:?} said it would");
    }
    copied
}
