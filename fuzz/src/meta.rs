//! The metadata and codec parsers of Matroska and MP4, on raw bytes and on each element they
//! are for cut out of them, held to what their docs say.

// Test rig, not an element.
#![allow(clippy::disallowed_methods)]

pub mod mkv;
pub mod mp4;

use profluens_core::event::TagSink;
use profluens_core::fetch::{Fetch, Need, Step};
use profluens_tags::item::{
    ItemChapters, MAX_CHAPTER_DEPTH, MAX_CHAPTER_TITLE, MAX_CHAPTER_TITLES, MAX_CHAPTERS,
};

/// The most of a file read, a parser that is linear needs no more.
const FILE_MAX: usize = 128 << 10;
/// Elements of a kind cut out of one input.
const CUTS_MAX: usize = 3;

/// The tags and pictures of a parser, each value and picture held to lie in `within`.
#[derive(Debug, PartialEq, Eq)]
struct Sunk<'w> {
    within: &'w [u8],
    text: Vec<(String, String)>,
    pictures: Vec<(String, usize, usize)>,
}

impl<'w> Sunk<'w> {
    fn new(within: &'w [u8]) -> Sunk<'w> {
        Sunk { within, text: Vec::new(), pictures: Vec::new() }
    }

    /// Where `part` starts in the bytes parsed, None for bytes from elsewhere.
    fn offset(&self, part: &[u8]) -> Option<usize> {
        let from = (part.as_ptr() as usize).checked_sub(self.within.as_ptr() as usize)?;
        (from + part.len() <= self.within.len()).then_some(from)
    }

    /// No more comes out than went in, each octet is of one picture at most.
    fn bounded(&self) {
        let pictures: usize = self.pictures.iter().map(|&(_, _, len)| len).sum();
        assert!(pictures <= self.within.len(), "{pictures} picture octets of a smaller element");
        let values: usize = self.text.iter().map(|(_, value)| value.len()).sum();
        // an octet of Mac Roman is three of UTF-8 at most, a UTF-16 unit too
        assert!(values <= 3 * self.within.len(), "{values} text octets of a smaller element");
    }
}

impl TagSink for Sunk<'_> {
    fn text(&mut self, key: &str, value: &str) {
        assert!(!key.is_empty(), "a tag without a name");
        assert!(!value.is_empty(), "{key} without a value");
        assert!(!value.contains('\0') && !key.contains('\0'), "{key:?} {value:?} holds a NUL");
        self.text.push((key.to_string(), value.to_string()));
    }

    fn picture(&mut self, mime: &str, data: &[u8]) {
        assert!(mime.get(..6).is_some_and(|m| m.eq_ignore_ascii_case("image/")), "{mime:?}");
        assert!(!data.is_empty(), "an empty picture");
        let from = self.offset(data).expect("a picture outside its element");
        self.pictures.push((mime.to_string(), from, data.len()));
    }
}

/// Runs `machine` over `file`, each Need answered once and appended to `log`.
fn driven<F: Fetch>(machine: &mut F, file: &[u8], log: &mut Vec<Need>) -> Result<F::Out, F::Err> {
    let most = 4 * file.len() + 64;
    loop {
        match machine.poll()? {
            Step::Done(out) => return Ok(out),
            Step::Need(need) => {
                log.push(need);
                assert!(need.len > 0, "a read of nothing at {}", need.at);
                assert!(log.len() <= most, "{} reads of {} octets", log.len(), file.len());
                let buf = machine.buf();
                assert_eq!(buf.len(), need.len, "a buffer other than the Need");
                // what an earlier read left must not show
                buf.fill(0xA5);
                let from = usize::try_from(need.at).map_or(file.len(), |at| at.min(file.len()));
                let got = need.len.min(file.len() - from);
                buf[..got].copy_from_slice(&file[from..from + got]);
                machine.filled(got);
            }
        }
    }
}

/// Where each of the first [`CUTS_MAX`] runs of `name` in `file` starts.
fn found<'f>(file: &'f [u8], name: &'f [u8]) -> impl Iterator<Item = usize> + 'f {
    file.windows(name.len())
        .enumerate()
        .filter(move |(_, window)| *window == name)
        .map(|(at, _)| at)
        .take(CUTS_MAX)
}

/// What [`profluens_tags::item::normalise`] promises of any chapters.
fn chapters_hold(chapters: &ItemChapters) {
    let mut kept = 0usize;
    for edition in &chapters.editions {
        assert!(!edition.chapters.is_empty(), "an edition without chapters");
        // the start of the last sibling at each depth
        let mut last = [None; MAX_CHAPTER_DEPTH as usize];
        let mut depth = 0usize;
        for (nth, chapter) in edition.chapters.iter().enumerate() {
            let at = usize::from(chapter.depth);
            assert!(at <= if nth == 0 { 0 } else { depth + 1 }, "a chapter with no parent");
            last[at + 1..].fill(None);
            if !edition.ordered {
                assert!(last[at].is_none_or(|start| start <= chapter.start_ns), "out of order");
            }
            assert!(chapter.end_ns.is_none_or(|end| end >= chapter.start_ns), "{chapter:?}");
            (last[at], depth) = (Some(chapter.start_ns), at);
            assert!(chapter.titles.len() <= MAX_CHAPTER_TITLES);
            for title in &chapter.titles {
                assert!(!title.text.is_empty() && title.text.len() <= MAX_CHAPTER_TITLE);
            }
        }
        kept += edition.chapters.len();
    }
    assert!(kept <= MAX_CHAPTERS, "{kept} chapters");
    let defaults = chapters.editions.iter().filter(|edition| edition.default).count();
    assert_eq!(defaults, chapters.editions.len().min(1), "one default edition");
}

#[cfg(test)]
mod tests {
    #[allow(clippy::cast_possible_truncation)]
    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [&(body.len() as u32 + 8).to_be_bytes()[..], kind, body].concat()
    }

    #[test]
    fn texts_that_grow_in_utf8_and_a_cut_label_are_no_finding() {
        let mac = boxed(b"\xA9nam", &[&[0, 60, 0, 0][..], &[0xC9; 60]].concat());
        let wide: Vec<u8> =
            "\u{6F22}".repeat(200).encode_utf16().flat_map(u16::to_be_bytes).collect();
        let data = boxed(b"data", &[&2u32.to_be_bytes()[..], &[0; 4], &wide].concat());
        let ilst = boxed(b"ilst", &boxed(b"\xA9nam", &data));
        let meta = boxed(b"meta", &[&[0; 4][..], &ilst].concat());
        for udta in [mac, meta] {
            let moov = boxed(b"moov", &boxed(b"udta", &udta));
            super::mp4::fuzz(&[&[0xFF][..], &moov].concat());
        }
        // an AttachedFile whose media type of 1000 octets the file ends in
        let head = b"\x1A\x45\xDF\xA3\x80\x18\x53\x80\x67\xFF\x19\x41\xA4\x69\x43\xF4";
        let file = b"\x61\xA7\x43\xF0\x46\x5C\x40\x01\x01\x46\x60\x43\xE8image/png\0\0\0\0\0\0";
        super::mkv::fuzz(&[&[0, 0xFF][..], head, file].concat());
    }
}
