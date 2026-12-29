//! A track's `ContentEncodings` (RFC 9559 section 5.1.4.1.31). zlib and header stripping are
//! undone, encryption, bzlib and lzo1x are refused by name. Steps run from the highest order down.

use crate::inflate::{InflateError, zlib_inflate};
use crate::mkv::ebml::{self, ReadError, id};
use crate::mkv::reader::read_uint;

pub const MAX_DECODED: usize = 64 << 20;
/// Largest a zlib step inflates one frame to, what the pool sends on mid-stream. Past it the
/// frame would be dropped at the pool anyway, having cost its inflate on the heap.
pub const MAX_INFLATED: usize = profluens_core::memory::SIZED_TOP;
/// Largest CodecPrivate a ContentEncoding may undo to. Real records are a few KB, so a zlib bomb
/// in the header costs at most this per track.
pub const MAX_PRIVATE: usize = 1 << 20;
/// Undone CodecPrivate octets across one Tracks element, the header is parsed and held several
/// times over.
pub const MAX_PRIVATE_TOTAL: usize = 16 << 20;

/// Longest header stripping prefix taken. Real ones are a few octets of a codec's sync word, a
/// longer one is put before every frame, so a laced block of empty frames multiplies it.
pub const MAX_STRIP: usize = 4 << 10;
/// Octets of stripped prefix a frame takes per octet it stores and one more, so a prefix of a
/// real sync word goes before any frame, empty ones too, and a block of empty laced frames grows
/// by a small factor and not by [`MAX_STRIP`] a frame.
pub const STRIP_GAIN: usize = 16;

const MAX_STEPS: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Zlib,
    Strip(Vec<u8>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Encrypted,
    Algo(u64),
    /// A header stripping prefix of this many octets, past [`MAX_STRIP`].
    Strip(usize),
    /// More than one zlib or strip step, or a strip step undone before another step.
    Chain,
}

impl Refusal {
    pub fn family(self) -> &'static str {
        match self {
            Refusal::Encrypted => "encrypted",
            Refusal::Algo(_) | Refusal::Strip(_) | Refusal::Chain => "compressed",
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Encrypted => f.write_str("encrypted (ContentEncodingType 1)"),
            Refusal::Algo(1) => f.write_str("compressed with bzlib (ContentCompAlgo 1)"),
            Refusal::Algo(2) => f.write_str("compressed with lzo1x (ContentCompAlgo 2)"),
            Refusal::Algo(n) => write!(f, "compressed with unknown ContentCompAlgo {n}"),
            Refusal::Strip(n) => {
                write!(f, "header stripping of {n} octets, past the {MAX_STRIP} the reader takes")
            }
            Refusal::Chain => f.write_str("a chain of ContentEncodings the reader does not undo"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Coding {
    pub frames: Vec<Step>,
    pub refused: Option<Refusal>,
}

impl Coding {
    pub fn transforms(&self) -> bool {
        self.refused.is_none() && !self.frames.is_empty()
    }
}

struct Entry {
    order: u64,
    scope: u64,
    step: Result<Step, Refusal>,
}

// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
pub(crate) fn parse(data: &[u8]) -> Result<(Coding, Vec<Step>), ReadError> {
    // The highest order first, those of one order as stated.
    let mut entries: Vec<Entry> = Vec::new();
    for_each(data, "ContentEncodings", |h, body| {
        if h == id::CONTENT_ENCODING {
            if entries.len() == MAX_STEPS {
                return Err(ReadError::Malformed("more ContentEncodings than the reader takes"));
            }
            let new = entry(body)?;
            let at = entries.iter().position(|e| e.order < new.order).unwrap_or(entries.len());
            entries.insert(at, new);
        }
        Ok(())
    })?;
    let mut coding = Coding::default();
    let mut private = Vec::new();
    for e in entries {
        match e.step {
            Err(why) => coding.refused = coding.refused.or(Some(why)),
            Ok(step) => {
                if e.scope & 0x2 != 0 {
                    private.push(step.clone());
                }
                if e.scope & 0x1 != 0 {
                    coding.frames.push(step);
                }
            }
        }
    }
    if !undoable(&coding.frames) || !undoable(&private) {
        coding.refused = coding.refused.or(Some(Refusal::Chain));
    }
    Ok((coding, private))
}

/// One zlib step at most and one strip step at most, undone last, so no prefix is inflated and
/// no step multiplies what another one gives.
fn undoable(steps: &[Step]) -> bool {
    let strips = steps.iter().filter(|step| matches!(step, Step::Strip(_))).count();
    let strip_last = strips == 0 || matches!(steps.last(), Some(Step::Strip(_)));
    strips <= 1 && steps.len() - strips <= 1 && strip_last
}

// Cold path, once per track.
#[allow(clippy::disallowed_methods)]
fn entry(data: &[u8]) -> Result<Entry, ReadError> {
    let (mut order, mut scope, mut kind) = (0, 1, 0);
    let (mut algo, mut settings) = (0, Vec::new());
    for_each(data, "ContentEncoding", |h, body| {
        if h == id::CONTENT_ENCODING_ORDER {
            order = read_uint(body);
        } else if h == id::CONTENT_ENCODING_SCOPE && !body.is_empty() {
            scope = read_uint(body);
        } else if h == id::CONTENT_ENCODING_TYPE {
            kind = read_uint(body);
        } else if h == id::CONTENT_COMPRESSION {
            for_each(body, "ContentCompression", |h, body| {
                if h == id::CONTENT_COMP_ALGO {
                    algo = read_uint(body);
                } else if h == id::CONTENT_COMP_SETTINGS {
                    settings = body.to_vec();
                }
                Ok(())
            })?;
        }
        Ok(())
    })?;
    let step = match (kind, algo) {
        (0, 0) => Ok(Step::Zlib),
        (0, 3) if settings.len() > MAX_STRIP => Err(Refusal::Strip(settings.len())),
        (0, 3) => Ok(Step::Strip(settings)),
        (0, n) => Err(Refusal::Algo(n)),
        _ => Err(Refusal::Encrypted),
    };
    Ok(Entry { order, scope, step })
}

fn for_each<'a>(
    data: &'a [u8],
    what: &'static str,
    mut f: impl FnMut(&[u8], &'a [u8]) -> Result<(), ReadError>,
) -> Result<(), ReadError> {
    let mut at = 0;
    let unknown = "unknown-size child in a ContentEncodings master";
    while let Some((id, body)) = ebml::child(data, &mut at, [unknown, what])? {
        f(id, body)?;
    }
    Ok(())
}

/// Undo `steps` on `src` into `out`, no step producing more than `limit` octets.
pub(crate) fn decode(
    steps: &[Step],
    src: &[u8],
    out: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
    limit: usize,
) -> Result<(), InflateError> {
    out.clear();
    let Some((first, rest)) = steps.split_first() else {
        out.extend_from_slice(src);
        return Ok(());
    };
    // The first step writes where the last one ends up in `out`.
    let (mut a, mut b) = if steps.len() % 2 == 1 { (out, scratch) } else { (scratch, out) };
    a.clear();
    apply(first, src, a, limit, src.len())?;
    for step in rest {
        b.clear();
        apply(step, a, b, limit, src.len())?;
        std::mem::swap(&mut a, &mut b);
    }
    Ok(())
}

pub(crate) fn decoded_hint(steps: &[Step], len: usize) -> usize {
    steps.iter().fold(len, |n, step| match step {
        Step::Zlib => n.saturating_mul(3).min(MAX_INFLATED),
        Step::Strip(prefix) => n.saturating_add(prefix.len()),
    })
}

/// `stored` is the frame as the block holds it, what a strip prefix is measured against so an
/// earlier step's output does not raise the bound.
fn apply(
    step: &Step,
    src: &[u8],
    dst: &mut Vec<u8>,
    limit: usize,
    stored: usize,
) -> Result<(), InflateError> {
    match step {
        Step::Zlib => zlib_inflate(src, dst, limit.min(MAX_INFLATED)),
        Step::Strip(prefix) => {
            if prefix.len() > STRIP_GAIN.saturating_mul(stored.saturating_add(1)) {
                return Err(InflateError::Stripped { prefix: prefix.len(), stored });
            }
            let total = prefix.len().saturating_add(src.len());
            if total > limit {
                return Err(InflateError::TooLarge { limit });
            }
            dst.reserve(total);
            dst.extend_from_slice(prefix);
            dst.extend_from_slice(src);
            Ok(())
        }
    }
}

#[cfg(test)]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::mkv::ebml::{write_binary, write_uint};

    fn master(id: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = children.concat();
        let mut out = Vec::new();
        write_binary(&mut out, id, &body);
        out
    }

    fn uint(id: &[u8], v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        write_uint(&mut out, id, v);
        out
    }

    fn encoding(order: u64, scope: u64, kind: u64, algo: u64, settings: &[u8]) -> Vec<u8> {
        let mut comp = vec![uint(id::CONTENT_COMP_ALGO, algo)];
        if !settings.is_empty() {
            let mut s = Vec::new();
            write_binary(&mut s, id::CONTENT_COMP_SETTINGS, settings);
            comp.push(s);
        }
        let mut children =
            vec![uint(id::CONTENT_ENCODING_ORDER, order), uint(id::CONTENT_ENCODING_SCOPE, scope)];
        children.push(uint(id::CONTENT_ENCODING_TYPE, kind));
        children.push(match kind {
            0 => master(id::CONTENT_COMPRESSION, &comp),
            _ => master(id::CONTENT_ENCRYPTION, &[]),
        });
        master(id::CONTENT_ENCODING, &children)
    }

    fn body(entries: &[Vec<u8>]) -> Vec<u8> {
        entries.concat()
    }

    #[test]
    fn entries_are_undone_from_the_highest_order_down_by_scope() {
        let b = body(&[encoding(0, 1, 0, 3, b"\x0b\x77"), encoding(1, 3, 0, 0, &[])]);
        let (coding, private) = parse(&b).unwrap();
        assert_eq!(coding.frames, [Step::Zlib, Step::Strip(vec![0x0b, 0x77])]);
        assert_eq!(private, [Step::Zlib]);
        assert!(coding.transforms() && coding.refused.is_none());
    }

    /// Encodings of one order are undone as stated, and the last refused named is of the
    /// highest order.
    #[test]
    fn entries_of_one_order_keep_the_order_stated() {
        let strip = |order: u64, prefix: &[u8]| encoding(order, 2, 0, 3, prefix);
        for (orders, want) in [
            ([5, 5, 5, 5], *b"abcd"),
            ([0, 1, 2, 3], *b"dcba"),
            ([3, 2, 1, 0], *b"abcd"),
            ([1, 2, 1, 2], *b"bdac"),
            ([2, 1, 3, 2], *b"cadb"),
        ] {
            let entries: Vec<Vec<u8>> =
                orders.iter().zip(b"abcd").map(|(&order, &name)| strip(order, &[name])).collect();
            let (_, private) = parse(&body(&entries)).unwrap();
            assert_eq!(private, want.map(|name| Step::Strip(vec![name])), "{orders:?}");
        }
        let five: Vec<Vec<u8>> = (0..5).map(|order| strip(order, b"x")).collect();
        assert!(matches!(parse(&body(&five)), Err(ReadError::Malformed(_))));
        let refused = [encoding(1, 1, 0, 1, &[]), encoding(2, 1, 0, 2, &[])];
        assert_eq!(parse(&body(&refused)).unwrap().0.refused, Some(Refusal::Algo(2)));
    }

    #[test]
    fn defaults_are_zlib_on_frames() {
        let b = master(id::CONTENT_ENCODING, &[master(id::CONTENT_COMPRESSION, &[])]);
        let (coding, private) = parse(&b).unwrap();
        assert_eq!((coding.frames, private), (vec![Step::Zlib], vec![]));
    }

    #[test]
    fn encryption_and_other_algorithms_are_refused_by_name() {
        let (coding, _) = parse(&encoding(0, 1, 1, 0, &[])).unwrap();
        assert_eq!(coding.refused, Some(Refusal::Encrypted));
        assert!(!coding.transforms());
        let (coding, _) = parse(&encoding(0, 1, 0, 2, &[])).unwrap();
        assert_eq!(coding.refused, Some(Refusal::Algo(2)));
        assert_eq!(Refusal::Algo(2).to_string(), "compressed with lzo1x (ContentCompAlgo 2)");
        assert_eq!(Refusal::Encrypted.family(), "encrypted");
    }

    #[test]
    fn a_strip_prefix_past_the_cap_refuses_the_track() {
        let (coding, _) = parse(&encoding(0, 1, 0, 3, &[7; MAX_STRIP])).unwrap();
        assert_eq!(coding.frames, [Step::Strip(vec![7; MAX_STRIP])]);
        let (coding, private) = parse(&encoding(0, 3, 0, 3, &[7; MAX_STRIP + 1])).unwrap();
        assert_eq!(coding.refused, Some(Refusal::Strip(MAX_STRIP + 1)));
        assert!(!coding.transforms() && coding.frames.is_empty() && private.is_empty());
        assert_eq!(Refusal::Strip(5000).family(), "compressed");
    }

    #[test]
    fn chained_strips_are_refused_and_measured_against_the_stored_frame() {
        let prefixes = [vec![1; 16], vec![2; 272], vec![3; MAX_STRIP], vec![4; MAX_STRIP]];
        let strip = |order: usize| encoding(order as u64, 1, 0, 3, &prefixes[order]);
        let chain: Vec<Vec<u8>> = (0..4).map(strip).collect();
        let (coding, _) = parse(&body(&chain)).unwrap();
        assert_eq!(coding.refused, Some(Refusal::Chain));
        assert!(!coding.transforms());
        let two = body(&[encoding(0, 1, 0, 3, b"\x0b"), encoding(1, 1, 0, 3, b"\x77")]);
        assert_eq!(parse(&two).unwrap().0.refused, Some(Refusal::Chain), "two sync words");
        // undone 16 then 272, each within 16 times the step before it
        let steps: Vec<Step> = prefixes.iter().cloned().map(Step::Strip).collect();
        let (mut out, mut scratch) = (Vec::new(), Vec::new());
        let undone = decode(&steps, &[], &mut out, &mut scratch, MAX_DECODED);
        assert_eq!(undone, Err(InflateError::Stripped { prefix: 272, stored: 0 }));
    }

    #[test]
    fn a_strip_prefix_is_never_inflated() {
        // the prefix a whole zlib stream, the stored octets junk it would ignore
        let empty_zlib = [0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01];
        let strip_first = body(&[encoding(1, 1, 0, 3, &empty_zlib), encoding(0, 1, 0, 0, &[])]);
        let (coding, _) = parse(&strip_first).unwrap();
        assert_eq!((coding.refused, coding.transforms()), (Some(Refusal::Chain), false));
        let zlib_first = body(&[encoding(1, 1, 0, 0, &[]), encoding(0, 1, 0, 3, b"\x0b\x77")]);
        let (coding, _) = parse(&zlib_first).unwrap();
        assert_eq!(coding.frames, [Step::Zlib, Step::Strip(vec![0x0b, 0x77])]);
        assert!(coding.transforms());
        // 1 KiB of zeros, a prefix within 16 times that but not of the 17 octets stored
        let stored = [
            0x78, 0xda, 0x63, 0x60, 0x18, 0x05, 0xa3, 0x60, 0x14, 0x8c, 0x54, 0x00, 0x00, 0x04,
            0x00, 0x00, 0x01,
        ];
        let (mut out, mut scratch) = (Vec::new(), Vec::new());
        let steps = [Step::Zlib, Step::Strip(vec![9; MAX_STRIP])];
        let undone = decode(&steps, &stored, &mut out, &mut scratch, MAX_DECODED);
        let refused = InflateError::Stripped { prefix: MAX_STRIP, stored: stored.len() };
        assert_eq!(undone, Err(refused), "measured against the stored octets");
    }

    #[test]
    fn too_many_or_broken_entries_are_malformed() {
        let five: Vec<Vec<u8>> = (0..5).map(|k| encoding(k, 1, 0, 0, &[])).collect();
        assert!(parse(&body(&five)).is_err());
        let mut cut = encoding(0, 1, 0, 3, b"abc");
        cut.truncate(cut.len() - 1);
        assert!(parse(&cut).is_err());
    }

    #[test]
    fn a_chain_decodes_through_both_buffers_into_out() {
        let z: &[u8] = &[
            0x78, 0x9c, 0xcb, 0xc9, 0x57, 0x28, 0xcf, 0x2f, 0xca, 0x49, 0x01, 0x00, 0x0d, 0xd2,
            0x03, 0x24,
        ];
        let (mut out, mut scratch) = (Vec::new(), Vec::new());
        decode(&[Step::Zlib], z, &mut out, &mut scratch, MAX_DECODED).unwrap();
        assert_eq!(out, b"lo world");
        decode(&[Step::Zlib, Step::Strip(b"hel".to_vec())], z, &mut out, &mut scratch, MAX_DECODED)
            .unwrap();
        assert_eq!(out, b"hello world");
        let strips =
            [Step::Strip(b"c".to_vec()), Step::Strip(b"b".to_vec()), Step::Strip(b"a".to_vec())];
        decode(&strips, b"!", &mut out, &mut scratch, MAX_DECODED).unwrap();
        assert_eq!(out, b"abc!");
        decode(&[], b"as is", &mut out, &mut scratch, MAX_DECODED).unwrap();
        assert_eq!(out, b"as is");
        assert!(decode(&[Step::Zlib], b"not zlib", &mut out, &mut scratch, MAX_DECODED).is_err());
        assert_eq!(
            decode(&[Step::Zlib], z, &mut out, &mut scratch, 4),
            Err(InflateError::TooLarge { limit: 4 }),
            "the limit is the caller's"
        );
    }
}
