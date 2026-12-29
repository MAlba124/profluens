//! QuickTime's compressed movie (QTFF, "Compressed Movie Resources"). A `moov` holds a `cmov`
//! alone, its `dcom` names the compression and its `cmvd` the size of the movie and the octets
//! that inflate to it, a whole `moov` box whose chunk offsets are of the file.

use std::borrow::Cow;

use crate::inflate::zlib_inflate;
use crate::mp4::boxes::{self, BoxError, FourCc, boxtype, fourcc};
use crate::mp4::reader::Mp4Error;

/// The largest `moov` read, what a compressed one inflates to included.
pub const MAX_MOOV: u64 = 64 << 20;

const CMOV: FourCc = fourcc(b"cmov");
const DCOM: FourCc = fourcc(b"dcom");
const CMVD: FourCc = fourcc(b"cmvd");
const ZLIB: [u8; 4] = *b"zlib";

/// Octets reserved for each compressed one, a stated size alone reserves no more.
const RESERVED: usize = 8;

/// The `cmov` of a `moov` body that lists no track of its own.
fn packed(moov_body: &[u8]) -> Option<&[u8]> {
    let (mut at, mut cmov) = (0usize, None);
    while at + 8 <= moov_body.len() {
        let Ok((h, _)) = boxes::read_cut_header(moov_body, at) else { break };
        match h.kind {
            boxtype::TRAK => return None,
            CMOV => cmov = cmov.or(Some(h.body(moov_body))),
            _ => {}
        }
        at = h.end;
    }
    cmov
}

/// The `moov` box a `cmov` holds, header included, and how long the header is.
// Cold path, once per movie.
#[allow(clippy::disallowed_methods)]
fn inflated(cmov: &[u8]) -> Result<(Vec<u8>, usize), Mp4Error> {
    let dcom = boxes::find_child(cmov, DCOM)?.ok_or(Mp4Error::Missing("dcom"))?;
    let &[k0, k1, k2, k3, ..] = dcom.body(cmov) else {
        return Err(BoxError::Truncated("dcom").into());
    };
    let named = [k0, k1, k2, k3];
    if named != ZLIB {
        return Err(Mp4Error::Compression { named });
    }
    let cmvd = boxes::find_child(cmov, CMVD)?.ok_or(Mp4Error::Missing("cmvd"))?;
    let &[s0, s1, s2, s3, ref data @ ..] = cmvd.body(cmov) else {
        return Err(BoxError::Truncated("cmvd").into());
    };
    let limit = u32::from_be_bytes([s0, s1, s2, s3]).min(MAX_MOOV as u32) as usize;
    let mut out = Vec::with_capacity(limit.min(data.len().saturating_mul(RESERVED)));
    zlib_inflate(data, &mut out, limit).map_err(Mp4Error::Movie)?;
    let mut at = 0usize;
    while at + 8 <= out.len() {
        let (h, _) = boxes::read_cut_header(&out, at)?;
        if h.kind == boxtype::MOOV {
            out.truncate(h.end);
            out.drain(..at);
            return Ok((out, h.body_start - at));
        }
        at = h.end;
    }
    Err(Mp4Error::Missing("moov"))
}

/// What a `moov` body holds, of a compressed movie the inflated one's.
pub(crate) fn movie(moov_body: &[u8]) -> Result<Cow<'_, [u8]>, Mp4Error> {
    let Some(cmov) = packed(moov_body) else { return Ok(Cow::Borrowed(moov_body)) };
    let (mut moov, header) = inflated(cmov)?;
    moov.drain(..header);
    Ok(Cow::Owned(moov))
}

/// A whole `moov` box, of a compressed movie the inflated one.
pub fn plain_moov(moov: &[u8]) -> Result<Cow<'_, [u8]>, Mp4Error> {
    let (h, _) = boxes::read_cut_header(moov, 0)?;
    match packed(h.body(moov)) {
        Some(cmov) if h.kind == boxtype::MOOV => Ok(Cow::Owned(inflated(cmov)?.0)),
        _ => Ok(Cow::Borrowed(moov)),
    }
}

/// A head through `moov` with its compressed movie inflated in place, so it is inflated once for
/// all that read it. None for a plain one, and for a fragmented one as what follows its `moov`
/// is read by its place in the file.
// Cold path, once per open.
#[allow(clippy::disallowed_methods)]
pub fn plain_head(head: &[u8]) -> Result<Option<Vec<u8>>, Mp4Error> {
    let mut at = 0usize;
    while at + 8 <= head.len() {
        let Ok((h, _)) = boxes::read_cut_header(head, at) else { return Ok(None) };
        if h.kind != boxtype::MOOV {
            at = h.end;
            continue;
        }
        let Some(cmov) = packed(h.body(head)) else { return Ok(None) };
        let (moov, header) = inflated(cmov)?;
        let fragmented = matches!(boxes::find_child(&moov[header..], boxtype::MVEX), Ok(Some(_)));
        return Ok((!fragmented).then(|| [&head[..at], &moov, &head[h.end..]].concat()));
    }
    Ok(None)
}

#[cfg(test)]
// Test files are built on the heap.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::inflate::{InflateError, adler32};
    use crate::mp4::reader::{Mp4Reader, Tables};
    use crate::mp4::{chapters, frag, ilst};

    static BEHIND: &[u8] = include_bytes!("../../tests/fixtures/mp4/moov_last.mp4");
    static AHEAD: &[u8] = include_bytes!("../../tests/fixtures/mp4/tiny_av.mp4");
    static FRAGMENTED: &[u8] = include_bytes!("../../tests/fixtures/mp4/frag/frag_sidx.mp4");

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        [&(body.len() as u32 + 8).to_be_bytes()[..], kind, body].concat()
    }

    /// zlib of stored blocks (RFC 1951 section 3.2.4).
    fn zlib(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x78, 0x01];
        let mut blocks = data.chunks(0xFFFF).peekable();
        while let Some(block) = blocks.next() {
            let len = block.len() as u16;
            out.push(u8::from(blocks.peek().is_none()));
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(block);
        }
        out.extend_from_slice(&adler32(data).to_be_bytes());
        out
    }

    fn packed_as(dcom: &[u8], stated: u32, data: &[u8]) -> Vec<u8> {
        let cmvd = boxed(b"cmvd", &[&stated.to_be_bytes()[..], data].concat());
        boxed(b"moov", &boxed(b"cmov", &[boxed(b"dcom", dcom), cmvd].concat()))
    }

    fn compressed(moov: &[u8]) -> Vec<u8> {
        packed_as(b"zlib", moov.len() as u32, &zlib(moov))
    }

    /// `file` as what lies ahead of its `moov`, the `moov` and what lies behind.
    fn parts(file: &[u8]) -> [&[u8]; 3] {
        let mut at = 0;
        loop {
            let h = boxes::read_box_header(file, at).expect("a moov");
            if h.kind == boxtype::MOOV {
                return [&file[..at], &file[at..h.end], &file[h.end..]];
            }
            at = h.end;
        }
    }

    fn compressed_in(file: &[u8]) -> Vec<u8> {
        let [ahead, moov, behind] = parts(file);
        [ahead, &compressed(moov), behind].concat()
    }

    fn refusal(moov: &[u8]) -> Mp4Error {
        assert!(ilst::props_from_moov(moov).duration_ns.is_none());
        assert!(chapters::chapter_track(moov).is_none());
        assert_eq!(plain_moov(moov).expect_err("refused"), plain_head(moov).expect_err("refused"));
        Tables::tracks_of(moov).expect_err("refused")
    }

    #[test]
    fn a_compressed_movie_reads_as_the_plain_one() {
        for file in [BEHIND, AHEAD] {
            let packed = compressed_in(file);
            let [_, moov, _] = parts(file);
            assert_eq!(plain_head(&packed).unwrap().as_deref(), Some(file));
            assert_eq!(plain_head(file), Ok(None));
            let packed_moov = compressed(moov);
            assert_eq!(&*plain_moov(&packed_moov).unwrap(), moov);
            assert!(matches!(plain_moov(moov), Ok(Cow::Borrowed(same)) if same == moov));
            assert_eq!(ilst::props_from_moov(&packed_moov), ilst::props_from_moov(moov));

            let (ours, plain) = (Mp4Reader::new(&packed).unwrap(), Mp4Reader::new(file).unwrap());
            let (ours, plain) = (ours.tables(), plain.tables());
            // each offset is of the file and not of the box
            assert!(plain.sample_count() > 0 && ours.samples().eq(plain.samples()));
            assert_eq!(format!("{:?}", ours.tracks()), format!("{:?}", plain.tracks()));
        }
    }

    #[test]
    fn a_compressed_fragmented_movie_keeps_its_head_as_the_file_has_it() {
        let packed = compressed_in(FRAGMENTED);
        assert_eq!(plain_head(&packed), Ok(None));
        assert_eq!(frag::length_stated(&packed), frag::length_stated(FRAGMENTED));
        assert_eq!(frag::movie_tracks(&packed), frag::movie_tracks(FRAGMENTED));
        let count = |file: &[u8]| Mp4Reader::new(file).unwrap().tables().tracks().len();
        assert_eq!(count(&packed), count(FRAGMENTED));
    }

    #[test]
    fn another_compression_is_refused_by_name() {
        let error = refusal(&packed_as(b"bzip", 100, &zlib(&[0; 100])));
        assert_eq!(error, Mp4Error::Compression { named: *b"bzip" });
        assert!(error.to_string().ends_with("compressed as 'bzip'"), "{error}");
        let holds = |boxes: &[u8]| refusal(&boxed(b"moov", &boxed(b"cmov", boxes)));
        assert_eq!(holds(&[]), Mp4Error::Missing("dcom"));
        assert_eq!(holds(&boxed(b"dcom", b"zlib")), Mp4Error::Missing("cmvd"));
        let short = [boxed(b"dcom", b"zlib"), boxed(b"cmvd", &[0; 3])].concat();
        assert_eq!(holds(&short), BoxError::Truncated("cmvd").into());
        assert_eq!(holds(&boxed(b"dcom", b"zl")), BoxError::Truncated("dcom").into());
    }

    #[test]
    fn a_stated_size_bounds_the_movie_and_reserves_little() {
        let [_, moov, _] = parts(BEHIND);
        let (size, data) = (moov.len() as u32, zlib(moov));
        let past = refusal(&packed_as(b"zlib", size - 1, &data));
        assert_eq!(past, Mp4Error::Movie(InflateError::TooLarge { limit: moov.len() - 1 }));
        let cut = refusal(&packed_as(b"zlib", size, &data[..data.len() / 2]));
        assert_eq!(cut, Mp4Error::Movie(InflateError::Truncated));

        // a size that is too large is one an encoder states, the movie is what it inflates to
        let packed = packed_as(b"zlib", u32::MAX, &data);
        let body = &packed[8..];
        let (out, header) = inflated(super::packed(body).unwrap()).unwrap();
        assert_eq!((&out[..], header), (moov, 8));
        assert!(out.capacity() <= RESERVED * (data.len() + 1), "{} reserved", out.capacity());
    }

    #[test]
    fn a_movie_with_tracks_of_its_own_is_read_by_them() {
        let [_, moov, _] = parts(BEHIND);
        let packed = compressed(moov);
        let cmov = &packed[8..];
        let count = |moov: &[u8]| Tables::tracks_of(moov).unwrap().len();
        for both in [[&moov[8..], cmov], [cmov, &moov[8..]]] {
            let both = boxed(b"moov", &both.concat());
            assert_eq!(plain_head(&both), Ok(None));
            assert_eq!(count(&both), count(moov));
        }
        // one inside another is not followed
        assert!(matches!(Tables::tracks_of(&compressed(&packed)), Err(Mp4Error::Missing(_))));
    }
}
