// Test fixtures allocate and read the disk freely.
#![allow(clippy::unwrap_used, clippy::panic, clippy::disallowed_methods)]

mod common;

use common::*;
use profluens_core::fetch::{Fetch, Need, Step};
use profluens_probe::{Caps, Kind, OpenAt, OpenError, Opened, Want};

/// More reads than any open of these files makes, an open past it never ends.
const MAX_READS: usize = 4096;

/// `bytes` opened as a file stated `stated` long, a read past them short as at a file's real
/// end. None when the open asks more than [`MAX_READS`] reads.
fn open_stated(
    bytes: &[u8],
    stated: u64,
    want: Want,
    caps: Caps,
) -> (Option<Result<Opened, OpenError>>, Vec<Need>) {
    let mut machine = OpenAt::new(stated, want, caps);
    let mut log = Vec::new();
    loop {
        let need = match machine.poll() {
            Ok(Step::Done(opened)) => return (Some(Ok(opened)), log),
            Err(error) => return (Some(Err(error)), log),
            Ok(Step::Need(need)) => need,
        };
        if log.len() >= MAX_READS {
            return (None, log);
        }
        log.push(need);
        let from = usize::try_from(need.at).map_or(bytes.len(), |at| at.min(bytes.len()));
        let count = need.len.min(bytes.len() - from);
        machine.buf()[..count].copy_from_slice(&bytes[from..from + count]);
        machine.filled(count);
    }
}

/// The open of `cut` stated `stated` long ends, never twice asking a read that came back empty.
fn ends(name: &str, cut: &[u8], stated: u64, want: Want, caps: Caps) -> Result<Opened, OpenError> {
    let (got, log) = open_stated(cut, stated, want, caps);
    let what =
        format!("{name} cut to {} stated {stated} {want:?} window {}", cut.len(), caps.window);
    let Some(got) = got else {
        panic!("{what} never ends, last reads {:?}", &log[log.len() - 4..])
    };
    for (index, need) in log.iter().enumerate() {
        let empty = need.at >= cut.len() as u64;
        assert!(!empty || !log[index + 1..].contains(need), "{what} asks {need:?} again {log:?}");
    }
    if let Ok(opened) = &got {
        assert!(opened.len <= stated, "{what} len {}", opened.len);
    }
    got
}

/// A transport stream whose map is in the window but whose streams' heads are cut off by the
/// real end grows its window while the stated length is ahead. It opens what is there, its
/// length the real one, as an open stated the real length does.
#[test]
fn a_transport_stream_shorter_than_stated_opens_what_is_there() {
    let whole = ts_file(8, 900_000);
    let caps = Caps { window: 1000, ..Caps::default() };
    for cut in [1316, 2000, 5000] {
        let bytes = &whole[..cut];
        let exact = open_with(bytes, Want::ALL, caps).0;
        let got = ends("ts", bytes, whole.len() as u64, Want::ALL, caps);
        assert_eq!(
            got.as_ref().map(|o| (o.len, &o.tracks)),
            exact.as_ref().map(|o| (o.len, &o.tracks))
        );
        if let Ok(o) = got {
            assert_eq!((o.kind, o.len), (Kind::Ts, cut as u64));
        }
    }
}

/// An Ogg stream whose comment packet runs past the real end grows its window while the stated
/// length is ahead. It opens what is there, as an open stated the real length does.
#[test]
fn an_ogg_stream_shorter_than_stated_opens_what_is_there() {
    let mut picture = b"METADATA_BLOCK_PICTURE=".to_vec();
    picture.resize(600 << 10, b'A');
    let whole = opus_file_tagged(9, 200, 0, 0, &opus_tags(&[b"TITLE=Big", &picture]));
    let window = Caps::default().window;
    for cut in [window + 100, 2 * window + 7] {
        let bytes = &whole[..cut];
        let exact = open_with(bytes, Want::ALL, Caps::default()).0;
        let got = ends("ogg", bytes, whole.len() as u64, Want::ALL, Caps::default());
        assert_eq!(
            got.as_ref().map(|o| (o.len, &o.tracks)),
            exact.as_ref().map(|o| (o.len, &o.tracks))
        );
        let o = got.unwrap();
        assert_eq!((o.kind, o.len), (Kind::Ogg, cut as u64));
    }
}

/// Every committed fixture, of each container, cut short of the length its open is told, and
/// whole but told more, ends without asking an empty read twice.
#[test]
fn every_container_shorter_than_stated_ends() {
    let dirs = [
        "lib/probe/tests/fixtures",
        "plugins/containers/tests/fixtures/mp4",
        "plugins/containers/tests/fixtures/mkv",
        "plugins/containers/tests/fixtures/avi",
        "plugins/containers/tests/fixtures/ogg",
        "plugins/containers/tests/fixtures/flv",
        "plugins/containers/tests/fixtures/mpegts",
        "plugins/containers/tests/fixtures/tsdemux",
        "plugins/containers/tests/fixtures/ps",
        "fixtures/out",
    ];
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut paths = Vec::new();
    for dir in dirs {
        let dir_path = root.join(dir);
        let read_dir = match std::fs::read_dir(&dir_path) {
            Ok(entries) => entries,
            Err(err) if std::env::var_os("CI").is_some() => {
                panic!(
                    "CI is set but fixture directory {} is missing ({err}); run cargo xtask fixtures",
                    dir_path.display()
                );
            }
            Err(_) => continue,
        };
        let before = paths.len();
        paths.extend(read_dir.flatten().map(|entry| entry.path()).filter(|path| path.is_file()));
        if dir == "fixtures/out" && std::env::var_os("CI").is_some() {
            assert!(paths.len() > before, "CI is set but fixtures/out has no generated fixtures");
        }
    }
    paths.sort();
    assert!(paths.len() >= 20, "{} fixtures", paths.len());
    let small = Caps { window: 4 << 10, ..Caps::default() };
    let hdr = Want { hdr10plus: true, ..Want::ALL };
    for path in &paths {
        let whole = std::fs::read(path).unwrap();
        let name = path.file_name().unwrap().to_string_lossy();
        let real = whole.len();
        let cuts = [real / 3, real * 2 / 3, real.saturating_sub(1), 6000, 300 << 10];
        for want in [Want::TRACKS, Want::ALL, hdr] {
            for caps in [Caps::default(), small] {
                for cut in cuts.into_iter().filter(|&cut| cut > 0 && cut <= real) {
                    let _ = ends(&name, &whole[..cut], real as u64, want, caps);
                }
                for more in [1, 4 << 10, 1 << 20] {
                    let _ = ends(&name, &whole, (real + more) as u64, want, caps);
                }
            }
        }
    }
}
