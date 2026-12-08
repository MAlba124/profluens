#![allow(clippy::unwrap_used, clippy::panic, clippy::disallowed_methods)]

mod common;

use common::*;
use pf_open::parts::{Chapters, Index, Meta};
use pf_open::{Caps, Opened, Want};

/// What the hidden index holds, Cues of a Matroska file, a whole AVI index or MP4 tables.
fn index_held(o: &Opened) -> bool {
    match o.index().parts() {
        Index::Mkv(parsed) => !parsed.cues.is_empty(),
        Index::Avi(avi) => avi.whole,
        Index::Mp4(tables) => tables.sample_count() > 0,
        Index::None | Index::Bare(_) => false,
    }
}

/// Whether the hidden meta or chapters hold chapter bytes.
fn chapters_held(o: &Opened) -> bool {
    match (o.meta().parts(), o.chapters().parts()) {
        (Meta::Mkv(meta), _) => !meta.chapters.is_empty(),
        (Meta::Moov(range), _) | (Meta::None, Chapters::Moov(range)) => !range.is_empty(),
        (Meta::Ogg(span), _) | (Meta::None, Chapters::Ogg(span)) => !span.is_empty(),
        (Meta::Bare { raw, flac, .. }, _) => *flac && !raw.comments.is_empty(),
        (Meta::None, Chapters::Mkv { chapters, .. }) => !chapters.is_empty(),
        (Meta::None, Chapters::Flac(blocks)) => !blocks.is_empty(),
        (Meta::None, Chapters::None) => false,
    }
}

#[test]
fn has_index_and_has_chapters_say_what_the_hidden_parts_hold() {
    for (rel, want, index, chapters) in [
        ("fixtures/out/chapters.mkv", Want::ALL, true, true),
        ("fixtures/out/chapters.mkv", Want::PLAYBACK, true, true),
        ("fixtures/out/chapters.mkv", Want::TRACKS, false, false),
        ("fixtures/out/mkv_h264_aac.mkv", Want::ALL, true, false),
        ("fixtures/out/chapters.mp4", Want::ALL, true, true),
        ("fixtures/out/chapters.mp4", Want::PLAYBACK, true, true),
        ("fixtures/out/chapters.mp4", Want::TRACKS, false, false),
        ("fixtures/out/chapters.flac", Want::ALL, false, true),
        ("plugins/formats/avi/tests/fixtures/tiny.avi", Want::ALL, true, false),
        ("fixtures/out/ts_h264_aac.ts", Want::ALL, false, false),
    ] {
        let o = open_with(&fixture(rel), want, Caps::default()).0.unwrap();
        let held = (index_held(&o), chapters_held(&o));
        assert_eq!((o.has_index(), o.has_chapters()), held, "{rel} {want:?}");
        assert_eq!(held, (index, chapters), "{rel} {want:?}");
    }
}

#[test]
fn an_mp4_keeps_its_index_and_lets_go_of_its_chapters_with_the_moov() {
    let mut o =
        open_with(&fixture("fixtures/out/chapters.mp4"), Want::ALL, Caps::default()).0.unwrap();
    assert!(o.shed_head() > 0);
    assert_eq!((o.has_index(), o.has_chapters()), (true, false));
    assert_eq!((index_held(&o), chapters_held(&o)), (true, false));
}
