//! Seeds of the metadata targets, the raw files that fit and the metadata alone of those that do
//! not, and files of the metadata no encoder at hand writes.

use std::fs;
use std::path::Path;

use super::MAX_COMPARED;
use super::made::{CLUSTER, EBML, INFO, SEGMENT, el, master, uint};
use crate::error::Error;
use crate::util;

/// A box around `body`.
fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    [&(body.len() as u32 + 8).to_be_bytes()[..], kind, body].concat()
}

/// A FullBox of version 0.
fn full(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    boxed(kind, &[&[0; 4][..], body].concat())
}

/// An `ilst` item of one value of the well known type `ty`.
fn item(kind: &[u8; 4], ty: u32, value: &[u8]) -> Vec<u8> {
    boxed(kind, &boxed(b"data", &[&ty.to_be_bytes()[..], &[0; 4], value].concat()))
}

fn freeform(name: &[u8], value: &[u8]) -> Vec<u8> {
    let value = boxed(b"data", &[&[0, 0, 0, 1, 0, 0, 0, 0][..], value].concat());
    boxed(b"----", &[full(b"mean", b"com.apple.iTunes"), full(b"name", name), value].concat())
}

/// A QuickTime user data text, a 16 bit length and a language ahead of it.
fn quicktime_text(kind: &[u8; 4], texts: &[(u16, &[u8])]) -> Vec<u8> {
    let text = |&(language, text): &(u16, &[u8])| {
        [&(text.len() as u16).to_be_bytes()[..], &language.to_be_bytes(), text].concat()
    };
    boxed(kind, &texts.iter().flat_map(text).collect::<Vec<u8>>())
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\0\0\0\0";
const JPEG: &[u8] = b"\xFF\xD8\xFF\xE0\0\x10JFIF\0";

fn itunes() -> Vec<u8> {
    let items = [
        item(b"\xA9nam", 1, "Titel é".as_bytes()),
        item(b"\xA9ART", 2, &[0, 0x41, 0, 0x42]),
        item(b"\xA9day", 21, &[7, 0xDF]),
        item(b"gnre", 0, &[0, 18]),
        item(b"trkn", 0, &[0, 0, 0, 3, 0, 12, 0, 0]),
        item(b"disk", 0, &[0, 0, 0, 1, 0, 2]),
        item(b"covr", 13, JPEG),
        item(b"covr", 14, PNG),
        freeform(b"replaygain_track_gain", b"-7.35 dB"),
        freeform(b"iTunSMPB", b" 00000000 00000840 000001CA 00000000003F31F6"),
    ];
    let hdlr = full(b"hdlr", b"\0\0\0\0mdirappl\0\0\0\0\0\0\0\0\0");
    let meta = full(b"meta", &[hdlr, boxed(b"ilst", &items.concat())].concat());
    boxed(b"udta", &meta)
}

/// Texts of the user data itself and the `keys` of a QuickTime `meta`.
fn quicktime() -> Vec<u8> {
    let udta = [
        quicktime_text(b"\xA9nam", &[(0, b"Name"), (0x15C7, "Nom é".as_bytes())]),
        quicktime_text(b"\xA9day", &[(0x55C4, b"2021-10-29")]),
        vec![0; 4],
    ];
    let names: [&[u8]; 2] = [b"com.apple.quicktime.title", b"com.apple.quicktime.make"];
    let key = |name: &&[u8]| boxed(b"mdta", name);
    let keys = [&2u32.to_be_bytes()[..], &names.iter().flat_map(key).collect::<Vec<u8>>()].concat();
    let items = [item(&[0, 0, 0, 1], 1, b"Keyed"), item(&[0, 0, 0, 2], 1, b"Maker")];
    let hdlr = full(b"hdlr", b"\0\0\0\0mdta\0\0\0\0\0\0\0\0\0\0\0\0\0");
    let meta = [hdlr, full(b"keys", &keys), boxed(b"ilst", &items.concat())];
    [boxed(b"udta", &udta.concat()), boxed(b"meta", &meta.concat())].concat()
}

/// A Nero list, and a chapter track of a UTF-8 title and one behind each byte order mark, its
/// samples at `at`.
fn chaptered(at: u32) -> (Vec<u8>, Vec<u8>) {
    let texts: [&[u8]; 3] = [b"One", b"\xFE\xFF\0T\0w\0o", b"\xFF\xFEE\0n\0d\0"];
    let sample = |text: &&[u8]| [&(text.len() as u16).to_be_bytes()[..], text].concat();
    let samples: Vec<Vec<u8>> = texts.iter().map(sample).collect();
    let words = |words: &[u32]| words.iter().flat_map(|w| w.to_be_bytes()).collect::<Vec<u8>>();
    let head = |id: u32| full(b"tkhd", &[words(&[0, 0, id]), vec![0; 68]].concat());
    let sizes: Vec<u32> = samples.iter().map(|sample| sample.len() as u32).collect();
    let stbl = [
        full(b"stts", &words(&[1, 3, 500])),
        full(b"stsc", &words(&[1, 1, 3, 1])),
        full(b"stsz", &words(&[&[0, 3][..], &sizes].concat())),
        full(b"stco", &words(&[1, at])),
    ];
    let mdia = [
        full(b"mdhd", &[words(&[0, 0, 1000, 1500]), vec![0x15, 0xC7, 0, 0]].concat()),
        full(b"hdlr", b"\0\0\0\0text\0\0\0\0\0\0\0\0\0\0\0\0\0"),
        boxed(b"minf", &boxed(b"stbl", &stbl.concat())),
    ];
    let named = [head(1), boxed(b"tref", &boxed(b"chap", &words(&[2])))].concat();
    let text = [head(2), boxed(b"mdia", &mdia.concat())].concat();
    let mut nero = vec![0, 0, 0, 0, 2];
    for (start, title) in [(0u64, "One"), (5_000_000, "Two")] {
        nero.extend_from_slice(&start.to_be_bytes());
        nero.push(title.len() as u8);
        nero.extend_from_slice(title.as_bytes());
    }
    let nero = boxed(b"udta", &full(b"chpl", &nero));
    let moov = [nero, boxed(b"trak", &named), boxed(b"trak", &text)].concat();
    (samples.concat(), moov)
}

/// A file of `payload` in its `mdat` and `moov` behind it.
fn mp4(payload: &[u8], moov: &[u8]) -> Vec<u8> {
    let ftyp = boxed(b"ftyp", b"isom\0\0\0\0");
    [ftyp, boxed(b"mdat", payload), boxed(b"moov", moov)].concat()
}

fn matroska() -> Vec<u8> {
    const TAGS: &[u8] = &[0x12, 0x54, 0xC3, 0x67];
    const ATTACHMENTS: &[u8] = &[0x19, 0x41, 0xA4, 0x69];
    const CHAPTERS: &[u8] = &[0x10, 0x43, 0xA7, 0x70];
    let simple = |out: &mut Vec<u8>, name: &str, value: &str, nested: &[u8]| {
        master(out, &[0x67, 0xC8], |tag| {
            el(tag, &[0x45, 0xA3], name.as_bytes());
            el(tag, &[0x44, 0x87], value.as_bytes());
            tag.extend_from_slice(nested);
        });
    };
    let mut sorted = Vec::new();
    simple(&mut sorted, "SORT_WITH", "Beatles, The", &[]);
    let atom = |out: &mut Vec<u8>, uid: u64, span: [u64; 2], title: &str, nested: &[u8]| {
        master(out, &[0xB6], |atom| {
            uint(atom, &[0x73, 0xC4], uid);
            uint(atom, &[0x91], span[0]);
            uint(atom, &[0x92], span[1]);
            master(atom, &[0x80], |shown| {
                el(shown, &[0x85], title.as_bytes());
                el(shown, &[0x43, 0x7C], b"ger");
                el(shown, &[0x43, 0x7D], b"de-AT");
            });
            atom.extend_from_slice(nested);
        });
    };
    let mut inner = Vec::new();
    atom(&mut inner, 3, [500_000_000, 900_000_000], "Teil", &[]);
    let mut file = Vec::new();
    master(&mut file, EBML, |head| el(head, &[0x42, 0x82], b"matroska"));
    file.extend_from_slice(SEGMENT);
    file.push(0xFF);
    master(&mut file, INFO, |info| uint(info, &[0x2A, 0xD7, 0xB1], 1_000_000));
    master(&mut file, CHAPTERS, |chapters| {
        for (uid, ordered) in [(11, 0), (12, 1)] {
            master(chapters, &[0x45, 0xB9], |edition| {
                uint(edition, &[0x45, 0xBC], uid);
                uint(edition, &[0x45, 0xDB], ordered);
                uint(edition, &[0x45, 0xDD], ordered);
                atom(edition, uid + 10, [1_000_000_000, 2_000_000_000], "Zwei", &[]);
                atom(edition, uid + 20, [0, 1_000_000_000], "Eins", &inner);
            });
        }
    });
    master(&mut file, TAGS, |tags| {
        for (level, target, title) in
            [(50, None, "Album"), (30, None, "Song"), (30, Some(21), "Two")]
        {
            master(tags, &[0x73, 0x73], |tag| {
                master(tag, &[0x63, 0xC0], |targets| {
                    uint(targets, &[0x68, 0xCA], level);
                    if let Some(uid) = target {
                        uint(targets, &[0x63, 0xC4], uid);
                    }
                });
                simple(tag, "TITLE", title, &[]);
                simple(tag, "ARTIST", "The Beatles", &sorted);
            });
        }
    });
    master(&mut file, ATTACHMENTS, |attachments| {
        for (name, media, data) in [
            ("art.png", "image/png", PNG),
            ("font.ttf", "font/ttf", &[0, 1, 0, 0][..]),
            ("cover.jpg", "image/jpeg", JPEG),
        ] {
            master(attachments, &[0x61, 0xA7], |attached| {
                el(attached, &[0x46, 0x7E], b"seed");
                el(attached, &[0x46, 0x6E], name.as_bytes());
                el(attached, &[0x46, 0x60], media.as_bytes());
                el(attached, &[0x46, 0x5C], data);
                uint(attached, &[0x46, 0xAE], 7);
            });
        }
    });
    master(&mut file, CLUSTER, |cluster| uint(cluster, &[0xE7], 0));
    file
}

/// The files written by hand into `raw`.
pub fn made(raw: &Path) -> Result<(), Error> {
    util::write(&raw.join("mkv/meta.mkv"), &matroska())?;
    // the samples follow the 16 octets of the ftyp and the mdat's head
    let (samples, moov) = chaptered(24);
    let files = [
        ("meta_itunes.m4a", mp4(&[], &itunes())),
        ("meta_quicktime.mov", mp4(&[], &quicktime())),
        ("meta_chapters.mp4", mp4(&samples, &moov)),
    ];
    for (name, file) in files {
        util::write(&raw.join("mp4").join(name), &file)?;
    }
    Ok(())
}

/// A Matroska file up to its first Cluster.
fn before_clusters(file: &[u8]) -> Vec<u8> {
    let end = file.windows(4).position(|id| id == CLUSTER).unwrap_or(file.len());
    file[..end].to_vec()
}

/// An MP4 file with every `mdat` left out.
fn without_mdat(file: &[u8]) -> Vec<u8> {
    let (mut out, mut at) = (Vec::new(), 0usize);
    while let Some(&[a, b, c, d, ref kind @ ..]) = file.get(at..).and_then(|f| f.first_chunk::<8>())
    {
        let len = match u32::from_be_bytes([a, b, c, d]) {
            0 => file.len() - at,
            1 => file.get(at + 8..at + 16).map_or(0, |wide| {
                wide.iter().fold(0usize, |len, &octet| len << 8 | usize::from(octet))
            }),
            len => len as usize,
        };
        let Some(one) = at.checked_add(len.max(8)).and_then(|end| file.get(at..end)) else { break };
        if kind != b"mdat" {
            out.extend_from_slice(one);
        }
        at += one.len();
    }
    out
}

/// Seeds of `<format>_meta`, the knob octets then the file or its metadata.
pub fn seeds(out: &Path, format: &str, raw: &Path) -> Result<(), Error> {
    let dir = out.join(format!("{format}_meta"));
    util::mkdir_p(&dir)?;
    for (nth, path) in util::glob(raw, "").iter().enumerate() {
        let name = util::file_name(path).to_string_lossy().into_owned();
        let body = util::read(path)?;
        let fits = fs::metadata(path).is_ok_and(|m| m.len() <= MAX_COMPARED);
        let part = match format {
            _ if fits => body,
            "mkv" => before_clusters(&body),
            _ => without_mdat(&body),
        };
        if part.is_empty() || part.len() as u64 > MAX_COMPARED {
            continue;
        }
        let head = [0xFF, 0x20, 0x80][nth % 3];
        let knobs: &[u8] = match format {
            "mkv" => &[(nth as u8) << 4, head],
            _ => &[head],
        };
        util::write(&dir.join(name), &[knobs, &part].concat())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_metadata_of_a_file_leaves_its_samples_out() {
        let file = mp4(b"payload", b"m");
        let kept = [boxed(b"ftyp", b"isom\0\0\0\0"), boxed(b"moov", b"m")].concat();
        assert_eq!(without_mdat(&file), kept);
        assert_eq!(without_mdat(&file[..20]), boxed(b"ftyp", b"isom\0\0\0\0"), "a cut box");
        let file = matroska();
        let head = before_clusters(&file);
        assert!(head.len() < file.len() && file[head.len()..].starts_with(CLUSTER));
    }

    #[test]
    fn the_chapter_samples_lie_where_the_table_says() {
        let (samples, moov) = chaptered(24);
        assert_eq!(&mp4(&samples, &moov)[24..29], b"\0\x03One");
    }
}
