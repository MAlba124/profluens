//! Matroska / WebM metadata, located through the SeekHead and parsed by
//! [`profluens_containers::mkv::tags`].

use profluens_core::event::{TagAt, TagSink};

use profluens_containers::mkv::ebml::{self, id};
use profluens_containers::mkv::tags::{self, Extent, SegmentIndex};

use crate::Props;

/// First read size at a SeekHead position, which carries no length.
const REACH: u64 = 64 * 1024;

const MAX_META: u64 = 32 << 20;

/// The Info Title, RFC 9559 section 5.1.2.12.
const TITLE: &[u8] = &[0x7B, 0xA9];

type View<'a> = (&'a [u8], u64);

/// The next `(offset, len)` read this file wants, or `None` when all reachable metadata is held.
/// Callers stop once a request repeats.
pub(crate) fn plan(views: &[View<'_>], file_len: u64) -> Option<(u64, u64)> {
    let index = index_of(views)?;
    let prefix = &views[..1];

    let mut lo = u64::MAX;
    let mut hi = 0u64;
    let mut incomplete = false;
    for at in [index.info, index.tracks, index.tags, index.attachments].into_iter().flatten() {
        if at >= file_len {
            continue; // a stale or hostile SeekHead position, pointing off the end
        }
        if span(prefix, at).1 {
            continue; // already in hand, and always will be
        }
        // Anchored at `at` so the next read, which replaces this extent, is a superset of it.
        let (bytes, complete) = span(views, at);
        lo = lo.min(at);
        hi = hi.max(at.saturating_add(bytes));
        incomplete |= !complete;
    }
    if lo == u64::MAX || !incomplete {
        return None; // everything reachable is in hand
    }
    let len = hi.saturating_sub(lo).min(MAX_META);
    Some((lo, len.min(file_len.saturating_sub(lo))))
}

fn span(views: &[View<'_>], at: u64) -> (u64, bool) {
    match view_at(views, at).map(tags::element_extent) {
        Some(Extent::Complete { len }) => (len as u64, true),
        Some(Extent::Short { total }) => (total.min(MAX_META), false),
        Some(Extent::Invalid) | None => (REACH, false),
    }
}

fn view_at<'a>(views: &[View<'a>], at: u64) -> Option<&'a [u8]> {
    views
        .iter()
        .filter_map(|(bytes, base)| {
            let off = usize::try_from(at.checked_sub(*base)?).ok()?;
            bytes.get(off..).filter(|w| !w.is_empty())
        })
        .max_by_key(|w| w.len())
}

fn index_of(views: &[View<'_>]) -> Option<SegmentIndex> {
    views.iter().find(|(_, base)| *base == 0).and_then(|(bytes, _)| tags::index_segment(bytes))
}

pub(crate) fn parse(views: &[View<'_>], sink: &mut impl TagSink) -> Props {
    let mut props = Props::default();
    let Some(index) = index_of(views) else {
        return props;
    };

    if let Some(info) = index.info.and_then(|at| view_at(views, at)) {
        props.duration_ns = tags::info_duration_ns(info);
        props.duration_exact = props.duration_ns.is_some();
    }
    let tracks = index.tracks.and_then(|at| view_at(views, at)).unwrap_or_default();
    if let Some((rate, channels)) = tags::audio_format(tracks) {
        props.sample_rate = (rate != 0).then_some(rate);
        props.channels = (channels != 0).then_some(channels);
    }
    let stated = index.tags.and_then(|at| view_at(views, at)).unwrap_or_default();
    // first, and what is nested last, a sink without the nesting takes the first of a key
    if let Some(title) = index.info.and_then(|at| view_at(views, at)).and_then(info_title)
        && !states_title(stated, tags::track_count(tracks))
    {
        sink.text("TITLE", title);
    }
    let mut own = Depth { sink, nested: false, left: false };
    tags::parse_tags(stated, &mut own);
    if own.left {
        tags::parse_tags(stated, &mut Depth { nested: true, ..own });
    }
    if let Some(a) = index.attachments.and_then(|at| view_at(views, at)) {
        tags::parse_attachments(a, sink);
    }
    props
}

/// The Segment's title, `info` the Info element from its head on.
pub(crate) fn info_title(info: &[u8]) -> Option<&str> {
    let h = ebml::read_element_header(info, 0).ok()?;
    if h.id != id::INFO {
        return None;
    }
    let body = info.get(h.data_start..h.data_end().ok()??.min(info.len()))?;
    let mut at = 0;
    while at < body.len() {
        let c = ebml::read_element_header(body, at).ok()?;
        let end = c.data_end().ok()??;
        if c.id == TITLE {
            let t = std::str::from_utf8(ebml::read_string(body.get(c.data_start..end)?)).ok()?;
            return Some(t.trim()).filter(|t| !t.is_empty());
        }
        at = end;
    }
    None
}

/// Passes on the nested tags or the others.
struct Depth<'s, S> {
    sink: &'s mut S,
    nested: bool,
    /// One was not passed on.
    left: bool,
}

impl<S: TagSink> TagSink for Depth<'_, S> {
    fn text(&mut self, key: &str, value: &str) {
        self.text_at(TagAt::default(), key, value);
    }

    fn text_at(&mut self, at: TagAt<'_>, key: &str, value: &str) {
        if (at.depth > 0) == self.nested {
            self.sink.text_at(at, key, value);
        } else {
            self.left = true;
        }
    }

    fn picture(&mut self, _mime: &str, _data: &[u8]) {}
}

/// Whether `tags` states the TITLE of a file of `tracks`, its own or its only track's.
pub(crate) fn states_title(tags: &[u8], tracks: usize) -> bool {
    let mut titled = Titled { found: false, one_track: tracks == 1 };
    tags::parse_tags(tags, &mut titled);
    titled.found
}

struct Titled {
    found: bool,
    one_track: bool,
}

impl TagSink for Titled {
    fn text(&mut self, _key: &str, _value: &str) {}

    fn text_at(&mut self, at: TagAt<'_>, key: &str, value: &str) {
        let of_file = at.depth == 0 && (at.track == 0 || self.one_track);
        self.found |= of_file && key == "TITLE" && !value.trim().is_empty();
    }

    fn picture(&mut self, _mime: &str, _data: &[u8]) {}
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)] // test fixtures

    use super::*;
    use profluens_core::event::TagListSink;
    use profluens_core::memory::Pool;

    use crate::fixture::{mkv, mkv_trailing};

    fn run(views: &[View<'_>]) -> (Props, profluens_core::event::TagList) {
        let pool = Pool::bounded(65_536, 8);
        let mut sink = TagListSink::new(&pool);
        let props = parse(views, &mut sink);
        (props, sink.finish())
    }

    #[test]
    fn a_front_loaded_file_needs_no_second_read() {
        let f = mkv(48_000.0, 2, 3_000.0, &[("TITLE", "Zonderlig"), ("ARTIST", "Sonderlig")], None);
        let views = [(&f[..], 0u64)];
        assert_eq!(plan(&views, f.len() as u64), None, "the prefix holds everything");

        let (props, tags) = run(&views);
        assert_eq!(props.duration_ns, Some(3_000_000_000));
        assert!(props.duration_exact);
        assert_eq!(props.sample_rate, Some(48_000));
        assert_eq!(props.channels, Some(2));
        assert_eq!(tags.get("TITLE"), Some("Zonderlig"));
        assert_eq!(tags.get("ARTIST"), Some("Sonderlig"));
    }

    #[test]
    fn trailing_masters_are_reached_in_one_extra_read() {
        let art = vec![0x5Au8; 4_096];
        let f = mkv_trailing(
            44_100.0,
            2,
            1_500.0,
            &[("TITLE", "Far"), ("ALBUM", "Behind the clusters")],
            Some(("image/jpeg", &art)),
            200_000,
        );
        let prefix_len = 128 * 1024;
        let prefix: View = (&f[..prefix_len], 0);

        let (at, len) = plan(&[prefix], f.len() as u64).expect("a trailing read");
        assert!(at >= prefix_len as u64, "the request starts past what we hold");
        assert!(len <= MAX_META);

        let (props, tags) = run(&[prefix]);
        assert_eq!(props.duration_ns, Some(1_500_000_000));
        assert_eq!(props.sample_rate, Some(44_100));
        assert_eq!(tags.get("TITLE"), None, "the tags are not in the prefix");

        let extent: View = (&f[at as usize..(at + len) as usize], at);
        assert_eq!(plan(&[prefix, extent], f.len() as u64), None, "one read settles it");

        let (props, tags) = run(&[prefix, extent]);
        assert_eq!(props.duration_ns, Some(1_500_000_000));
        assert_eq!(tags.get("TITLE"), Some("Far"));
        assert_eq!(tags.get("ALBUM"), Some("Behind the clusters"));
        assert_eq!(tags.pictures().len(), 1);
        assert_eq!(&*tags.pictures()[0].mime, "image/jpeg");
        assert_eq!(tags.pictures()[0].data.data(), &art[..], "cover art is borrowed, not copied");
    }

    #[test]
    fn a_second_read_is_a_superset_of_the_first() {
        let art = vec![0x11u8; 200_000]; // far past REACH
        let f = mkv_trailing(
            48_000.0,
            1,
            10.0,
            &[("TITLE", "Big art")],
            Some(("image/png", &art)),
            4_096,
        );
        let prefix: View = (&f[..2_048], 0);

        let (at, len) = plan(&[prefix], f.len() as u64).expect("a trailing read");
        assert!(len <= REACH + 4_096, "with no headers in hand the first request is REACH-sized");
        let first: View = (&f[at as usize..(at + len) as usize], at);

        let (at2, len2) = plan(&[prefix, first], f.len() as u64).expect("the art needs more");
        assert_eq!(at2, at, "anchored at the same offset, the second read re-covers the tags");
        assert!(len2 > len && len2 > art.len() as u64, "and reaches past the art");

        let second: View = (&f[at2 as usize..(at2 + len2) as usize], at2);
        assert_eq!(plan(&[prefix, second], f.len() as u64), None, "two reads settle it");
        let (_, tags) = run(&[prefix, second]);
        assert_eq!(tags.get("TITLE"), Some("Big art"), "kept, though only the 2nd extent is held");
        assert_eq!(tags.pictures()[0].data.data().len(), art.len());
    }

    #[test]
    fn a_window_stopping_inside_an_element_reports_its_true_length() {
        let art = vec![0x22u8; 100_000];
        let f = mkv_trailing(48_000.0, 1, 10.0, &[("TITLE", "T")], Some(("image/png", &art)), 512);
        let prefix: View = (&f[..1_024], 0);
        let (at, len) = plan(&[prefix], f.len() as u64).expect("a trailing read");

        let stub: View = (&f[at as usize..at as usize + 8], at);
        let (next_at, next_len) = plan(&[prefix, stub], f.len() as u64).expect("more is needed");
        assert_eq!(next_at, at, "the same range, measured rather than guessed");
        assert_eq!(next_len, len);
    }

    /// A file of `tags` whose Info states `title`, no SeekHead, the masters in the prefix.
    fn titled(title: &[u8], tags: &[(&str, &str)]) -> Vec<u8> {
        use crate::fixture::{mkv_cluster, mkv_master, mkv_segment, mkv_tags, mkv_tracks};
        let info = mkv_master(id::INFO, &[mkv_master(TITLE, &[title.to_vec()])]);
        let mut level1 = vec![info, mkv_tracks(48_000.0, 2)];
        level1.extend((!tags.is_empty()).then(|| mkv_tags(tags)));
        level1.push(mkv_cluster(16));
        mkv_segment("matroska", &level1).0
    }

    #[test]
    fn the_info_title_is_the_title_no_tag_states() {
        let f = titled(b"Segment", &[("ARTIST", "Band")]);
        let (_, tags) = run(&[(&f[..], 0)]);
        assert_eq!((tags.get("TITLE"), tags.get("ARTIST")), (Some("Segment"), Some("Band")));
        let f = titled(b"Segment", &[("title", "Tagged")]);
        let (_, tags) = run(&[(&f[..], 0)]);
        assert_eq!(tags.iter().filter(|(k, _)| *k == "TITLE").count(), 1);
        assert_eq!(tags.get("TITLE"), Some("Tagged"));
        let f = titled(b" Padded \0\0", &[]);
        assert_eq!(run(&[(&f[..], 0)]).1.get("TITLE"), Some("Padded"), "NUL padded and trimmed");
        let f = titled(b"  ", &[]);
        assert_eq!(run(&[(&f[..], 0)]).1.get("TITLE"), None, "blank");
    }

    /// The scanner's sink has no nesting, the file's title is the first it gets.
    #[test]
    fn a_nested_or_a_tracks_title_does_not_stand_in_for_the_info_title() {
        use crate::fixture::{mkv_cluster, mkv_master, mkv_segment, mkv_tracks};
        let bytes = |of: &[u8], text: &str| mkv_master(of, &[text.as_bytes().to_vec()]);
        let simple = |name: &str, value: &str, nested: &[Vec<u8>]| {
            let own = [bytes(id::TAG_NAME, name), bytes(id::TAG_STRING, value)];
            mkv_master(id::SIMPLE_TAG, &[&own, nested].concat())
        };
        let titles = |track: u8, tag: Vec<u8>, count: usize| {
            let uid = mkv_master(id::TAG_TRACK_UID, &[vec![track]]);
            let tag = mkv_master(id::TAG, &[mkv_master(id::TARGETS, &[uid]), tag]);
            let entry = mkv_master(id::TRACK_ENTRY, &[]);
            let tracks = match count {
                1 => mkv_tracks(48_000.0, 2),
                _ => mkv_master(id::TRACKS, &vec![entry; count]),
            };
            let info = mkv_master(id::INFO, &[bytes(TITLE, "Segment")]);
            let level1 = [info, tracks, mkv_master(id::TAGS, &[tag]), mkv_cluster(16)];
            let file = mkv_segment("matroska", &level1).0;
            let tags = run(&[(&file[..], 0)]).1;
            let all = tags.iter().filter(|(key, _)| *key == "TITLE");
            all.map(|(_, title)| title.to_string()).collect::<Vec<_>>()
        };
        let original = simple("ORIGINAL", "1960 film", &[simple("TITLE", "Psycho", &[])]);
        assert_eq!(titles(0, original, 1), ["Segment", "Psycho"]);
        let song = simple("TITLE", "Song", &[]);
        assert_eq!(titles(7, song.clone(), 2), ["Segment", "Song"]);
        assert_eq!(titles(7, song, 1), ["Song"], "of the only track");
        assert_eq!(titles(0, simple("TITLE", " ", &[]), 1)[0], "Segment", "blank");
    }

    /// The names of an original a song covers do not go ahead of its own.
    #[test]
    fn nested_tags_come_behind_the_files_own() {
        use crate::fixture::{mkv_cluster, mkv_master, mkv_segment, mkv_tracks};
        let bytes = |of: &[u8], text: &str| mkv_master(of, &[text.as_bytes().to_vec()]);
        let simple = |name: &str, value: &str, nested: &[Vec<u8>]| {
            let own = [bytes(id::TAG_NAME, name), bytes(id::TAG_STRING, value)];
            mkv_master(id::SIMPLE_TAG, &[&own, nested].concat())
        };
        let aimed = |level: u8, simples: &[Vec<u8>]| {
            let level = mkv_master(id::TARGET_TYPE_VALUE, &[vec![level]]);
            mkv_master(id::TAG, &[&[mkv_master(id::TARGETS, &[level])], simples].concat())
        };
        let old = [simple("TITLE", "Old", &[]), simple("ARTIST", "First Band", &[])];
        let album = [simple("TITLE", "Album", &[]), simple("ORIGINAL", "1960", &old)];
        let song = [simple("TITLE", "Song", &[]), simple("ARTIST", "Cover Band", &[])];
        let stated = mkv_master(id::TAGS, &[aimed(50, &album), aimed(30, &song)]);
        let level1 = [mkv_tracks(48_000.0, 2), stated, mkv_cluster(16)];
        let file = mkv_segment("matroska", &level1).0;
        let tags = run(&[(&file[..], 0)]).1;
        assert_eq!((tags.get("TITLE"), tags.get("ARTIST")), (Some("Song"), Some("Cover Band")));
        let all: Vec<_> = tags.iter().map(|(_, value)| value).collect();
        assert_eq!(all, ["Album", "1960", "Song", "Cover Band", "Old", "First Band"]);
    }

    /// The scanner's sink keeps no track.
    #[test]
    fn a_tag_of_several_tracks_is_listed_once() {
        use crate::fixture::{mkv_cluster, mkv_master, mkv_segment, mkv_tracks};
        let bytes = |of: &[u8], text: &str| mkv_master(of, &[text.as_bytes().to_vec()]);
        let sort = [bytes(id::TAG_NAME, "SORT"), bytes(id::TAG_STRING, "B")];
        let artist = [
            bytes(id::TAG_NAME, "ARTIST"),
            bytes(id::TAG_STRING, "Band"),
            mkv_master(id::SIMPLE_TAG, &sort),
        ];
        let uids = [3u8, 4].map(|uid| mkv_master(id::TAG_TRACK_UID, &[vec![uid]]));
        let tag = [mkv_master(id::TARGETS, &uids), mkv_master(id::SIMPLE_TAG, &artist)];
        let stated = mkv_master(id::TAGS, &[mkv_master(id::TAG, &tag)]);
        let file = mkv_segment("matroska", &[mkv_tracks(48_000.0, 2), stated, mkv_cluster(16)]).0;
        let tags = run(&[(&file[..], 0)]).1;
        assert_eq!(tags.iter().collect::<Vec<_>>(), [("ARTIST", "Band"), ("SORT", "B")]);
    }

    #[test]
    fn info_title_reads_the_info_alone() {
        let info = mkv_master_bytes(id::INFO, &[(TITLE, b"T")]);
        assert_eq!(info_title(&info), Some("T"));
        assert_eq!(info_title(&mkv_master_bytes(id::TRACKS, &[(TITLE, b"T")])), None, "not Info");
        let scale = mkv_master_bytes(id::INFO, &[(id::TIMESTAMP_SCALE, &[0x0F, 0x42, 0x40])]);
        assert_eq!(info_title(&scale), None);
        for n in 0..info.len() {
            let _ = info_title(&info[..n]);
        }
        assert_eq!(info_title(&info[..info.len() - 1]), None, "the title cut");
    }

    fn mkv_master_bytes(master: &[u8], kids: &[(&[u8], &[u8])]) -> Vec<u8> {
        use crate::fixture::mkv_master;
        let kids: Vec<Vec<u8>> = kids.iter().map(|(i, v)| mkv_master(i, &[v.to_vec()])).collect();
        mkv_master(master, &kids)
    }

    #[test]
    fn junk_is_declined() {
        for junk in [&b""[..], b"ID3\x04\x00", b"RIFF\x00\x00\x00\x00WAVE", &[0xFFu8; 64]] {
            let views = [(junk, 0u64)];
            assert_eq!(plan(&views, junk.len() as u64), None);
            let (props, tags) = run(&views);
            assert_eq!(props, Props::default());
            assert_eq!(tags.get("TITLE"), None);
            assert_eq!(tags.pictures().len(), 0);
        }
    }

    #[test]
    fn truncation_never_panics() {
        let f = mkv_trailing(
            48_000.0,
            2,
            42.0,
            &[("TITLE", "T"), ("PART_NUMBER", "3")],
            Some(("image/png", &[7u8; 300])),
            1_024,
        );
        let pool = Pool::bounded(4_096, 8);
        for n in 0..f.len() {
            let views = [(&f[..n], 0u64)];
            let _ = plan(&views, n as u64);
            let mut sink = TagListSink::new(&pool);
            let _ = parse(&views, &mut sink);
        }
    }
}
