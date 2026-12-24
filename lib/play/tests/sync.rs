//! The moment heard and the moment seen are one, whatever the film and its neighbours are like.

#![cfg(all(feature = "pipewire", feature = "video"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::disallowed_methods)]

mod common;

use std::path::Path;

use common::{Film, Moment, Watched, ms};
use profluens_core::pipeline::SeekMode;
use profluens_core::time::Timestamp;
use profluens_play::SeekSnap;

/// What a picture of 40 ms, a block of 10 ms and a late wakeup put between the two.
const APART: i64 = 90;

fn first_heard(moments: &[Moment]) -> usize {
    moments.iter().position(|now| now.heard > 0).expect("sound")
}

#[test]
fn a_sound_that_sets_in_2_s_after_the_picture_is_heard_with_its_picture() {
    let path = Film::new(1, ms(0, 3_500), ms(2_000, 3_500)).write("late_sound");
    let mut film = Watched::open(&path, None);
    film.play(3_000);
    let heard = first_heard(&film.moments);
    assert!((195..=215).contains(&heard), "the first sound after {heard} steps");
    assert!(film.worst_apart(0).abs() <= APART, "{} ms apart", film.worst_apart(0));
}

#[test]
fn a_song_whose_sound_sets_in_late_plays_at_once() {
    let path = Film::new(1, None, ms(200, 1_500)).write("late_song");
    let mut song = Watched::open(&path, None);
    song.play(600);
    let heard = first_heard(&song.moments);
    assert!(heard <= 15, "the first sound after {heard} steps");
}

#[test]
fn a_film_whose_clock_starts_at_5_s_plays_at_once_and_on_its_own_time() {
    let path = Film::new(1, ms(5_000, 8_000), ms(5_000, 8_000)).write("starts_at_5");
    let mut film = Watched::open(&path, None);
    film.play(1_000);
    let heard = first_heard(&film.moments);
    assert!(heard <= 15, "the first sound after {heard} steps");
    let begun = film.moments[heard].position;
    assert!((5_000..=5_100).contains(&begun), "begins at {begun}");
    assert!(film.worst_apart(0).abs() <= APART, "{} ms apart", film.worst_apart(0));
}

#[test]
fn a_seek_in_a_film_whose_clock_starts_at_5_s_goes_to_the_time_the_film_states() {
    let path = Film::new(1, ms(5_000, 9_000), ms(5_000, 9_000)).write("seeks_from_5");
    let mut film = Watched::open(&path, None);
    film.play(300);
    film.player.seek(Timestamp::from_millis(7_000), SeekMode::Accurate).unwrap();
    film.play(700);
    let now = *film.moments.last().unwrap();
    assert!((7_300..=7_750).contains(&now.position), "behind the seek {now:?}");
    assert!((730..=771).contains(&now.heard), "behind the seek {now:?}");
    assert!(film.worst_apart(60).abs() <= APART, "{} ms apart", film.worst_apart(60));
}

#[test]
fn a_seek_ahead_of_the_start_of_a_film_goes_to_its_start() {
    let path = Film::new(1, ms(5_000, 9_000), ms(5_000, 9_000)).write("seeks_ahead_of_5");
    for smart in [false, true] {
        let mut film = Watched::open(&path, None);
        film.play(600);
        if smart {
            film.player.seek_smart(Timestamp::ZERO, SeekSnap::Accurate).unwrap();
        } else {
            film.player.seek(Timestamp::ZERO, SeekMode::Accurate).unwrap();
        }
        film.play(500);
        let now = *film.moments.last().unwrap();
        assert!((5_200..=5_500).contains(&now.position), "smart {smart}, behind the seek {now:?}");
        assert!((520..=551).contains(&now.heard), "smart {smart}, behind the seek {now:?}");
    }
}

#[test]
fn a_queued_film_whose_clock_starts_at_5_s_follows_without_a_gap() {
    let first = Film::new(1, ms(0, 1_000), ms(0, 1_000)).write("ahead_of_5");
    let second = Film::new(10_001, ms(5_000, 7_000), ms(5_000, 7_000)).write("queued_from_5");
    let mut film = Watched::open(&first, Some(&second));
    film.play(1_600);
    let heard: Vec<u16> = film.moments.iter().map(|now| now.heard).collect();
    let joined = heard.windows(2).any(|pair| pair == [100, 10_501]);
    assert!(joined, "around the join {:?}", &heard[90..130]);
    let now = *film.moments.last().unwrap();
    assert!((5_400..=5_700).contains(&now.position), "in the second film {now:?}");
    let seen = i64::from(now.seen) - i64::from(now.heard);
    assert!(seen.abs() * 10 <= APART, "in the second film {now:?}");
}

/// What is heard and seen where `mark` sets in, and that all of the film before it was seen.
fn joins(film: &Watched, last: u16, mark: u16) {
    let seen: Vec<u16> = film.moments.iter().map(|now| now.seen).collect();
    let before = seen.iter().copied().filter(|&seen| seen < mark).max().unwrap();
    assert!(before + 8 > last, "the last picture seen is {before}");
    let first = seen.iter().copied().find(|&seen| seen >= mark).expect("the next film");
    assert!(first <= mark + 4, "the next film begins at {first}");
    let heard = film.moments.iter().map(|now| now.heard).find(|&heard| heard >= mark).unwrap();
    assert!(heard <= mark + 1, "the sound of the next film begins at {heard}");
    let from = film.moments.iter().position(|now| now.seen >= mark && now.heard >= mark).unwrap();
    assert!(film.worst_apart(from).abs() <= APART, "{} ms apart", film.worst_apart(from));
}

#[test]
fn a_film_whose_sound_ends_early_is_seen_to_its_end_before_the_queued_one() {
    let first = Film::new(1, ms(0, 1_600), ms(0, 800)).write("sound_ends_early");
    let second = Film::new(10_001, ms(0, 1_500), ms(0, 1_500)).write("after_early_end");
    let mut film = Watched::open(&first, Some(&second));
    film.play(2_300);
    joins(&film, 157, 10_001);
}

#[test]
fn a_film_queued_while_the_pictures_go_on_without_sound_follows_them() {
    let first = Film::new(1, ms(0, 3_200), ms(0, 600)).write("sound_long_over");
    let second = Film::new(10_001, ms(0, 1_500), ms(0, 1_500)).write("takes_the_place");
    let third = Film::new(20_001, ms(0, 1_500), ms(0, 1_500)).write("queued_late");
    let mut film = Watched::open(&first, Some(&second));
    film.play(1_000);
    film.player.queue_next_file(&third).unwrap();
    film.play(2_900);
    joins(&film, 317, 20_001);
}

#[test]
fn a_seek_behind_the_end_of_a_film_or_of_its_sound_leads_to_the_start_of_the_queued_one() {
    for (sound_to, target) in [(3_000, 3_400), (3_000, 2_990), (1_500, 2_600)] {
        let name = format!("sought_behind_{sound_to}_{target}");
        let first = Film::new(1, ms(0, 3_000), ms(0, sound_to)).write(&name);
        let second = Film::new(10_001, ms(0, 1_500), ms(0, 1_500)).write("behind_the_seek");
        let mut film = Watched::open(&first, Some(&second));
        film.play(400);
        film.player.seek(Timestamp::from_millis(target), SeekMode::Accurate).unwrap();
        film.play(1_300);
        let heard = film.moments.iter().map(|now| now.heard).find(|&heard| heard > 10_000);
        assert!(heard.is_some_and(|heard| heard <= 10_002), "{name} goes on at {heard:?}");
        let seen = film.moments.iter().map(|now| now.seen).find(|&seen| seen > 10_000);
        assert!(seen.is_some_and(|seen| seen <= 10_005), "{name} goes on at {seen:?}");
        assert!(film.worst_apart(60).abs() <= APART, "{name} {} ms apart", film.worst_apart(60));
    }
}

/// How long the picture stood still at most between the steps `from` and `to`, in ms.
fn stands(film: &Watched, from: usize, to: usize) -> usize {
    let seen: Vec<u16> = film.moments[from..to].iter().map(|now| now.seen).collect();
    seen.chunk_by(|one, next| one == next).map(<[u16]>::len).max().unwrap_or(0) * 10
}

#[test]
fn a_film_without_sound_in_a_queue_leaves_the_sound_of_its_neighbours_whole() {
    let first = Film::new(1, ms(0, 1_000), ms(0, 1_000)).write("ahead_of_silent");
    let silent = Film::new(10_001, ms(0, 3_600), None).write("silent");
    let third = Film::new(20_001, ms(0, 1_500), ms(0, 1_500)).write("behind_silent");
    let mut film = Watched::open(&first, Some(&silent));
    film.play(1_050);
    film.player.queue_next_file(&third).unwrap();
    film.play(4_300);
    let last = film.moments.iter().map(|now| now.heard).filter(|&heard| heard < 10_000).max();
    assert_eq!(last, Some(100), "the first film is heard to its end");
    assert!(film.moments.iter().all(|now| !(10_001..20_001).contains(&now.heard)));
    joins(&film, 10_357, 20_001);
    assert!(stands(&film, 100, 530) <= 130, "stands for {} ms", stands(&film, 100, 530));
}

#[test]
fn a_seek_inside_a_film_without_sound_goes_on_from_there_to_the_next_film() {
    let first = Film::new(1, ms(0, 600), ms(0, 600)).write("ahead_of_sought");
    let silent = Film::new(10_001, ms(0, 3_000), None).write("silent_sought");
    let third = Film::new(20_001, ms(0, 1_500), ms(0, 1_500)).write("behind_sought");
    let mut film = Watched::open(&first, Some(&silent));
    film.play(800);
    for (target, step) in [(1_500u64, 80usize), (200, 120), (2_400, 160)] {
        assert_eq!(film.moments.len(), step);
        film.player.seek(Timestamp::from_millis(target), SeekMode::Accurate).unwrap();
        film.play(400);
        let now = *film.moments.last().unwrap();
        let about = target + 250..=target + 450;
        assert!(about.contains(&now.position), "sought {target}, now {now:?}");
        let shown = u64::from(now.seen - 10_001) * 10;
        assert!(about.contains(&shown), "sought {target}, shows {shown}");
        if target == 200 {
            film.player.queue_next_file(&third).unwrap();
        }
    }
    film.play(700);
    joins(&film, 10_297, 20_001);
}

/// Where the player was done, in ms from its start.
fn over_after(film: &Watched) -> usize {
    assert!(film.over, "not over after {} ms", film.moments.len() * 10);
    film.moments.len() * 10
}

#[test]
fn a_film_is_over_when_its_last_picture_had_its_time() {
    let mut slow = Film::new(1, ms(0, 1_500), None);
    slow.picture_step = 500;
    let mut film = Watched::open(&slow.write("two_a_second"), None);
    film.play(2_500);
    let over = over_after(&film);
    assert!((1_400..=1_700).contains(&over), "over after {over} ms");

    let mut film = Watched::open(&slow.write("two_a_second_held"), None);
    film.play(1_200);
    film.player.pause();
    film.play(1_000);
    assert!(!film.over, "a pause in the last picture ends nothing");
    film.player.play();
    film.play(1_000);
    let over = over_after(&film);
    assert!((2_400..=2_750).contains(&over), "over after {over} ms");

    let plain = Film::new(1, ms(0, 1_000), ms(0, 1_000)).write("ends_together");
    let mut film = Watched::open(&plain, None);
    film.play(2_000);
    let over = over_after(&film);
    assert!((950..=1_250).contains(&over), "over after {over} ms");
}

#[test]
fn films_without_sound_follow_each_other_by_the_time_of_the_last_picture() {
    let first = Film::new(1, ms(0, 1_000), None).write("silent_one");
    let second = Film::new(10_001, ms(0, 1_000), None).write("silent_two");
    let mut film = Watched::open(&first, Some(&second));
    film.play(1_700);
    let seen: Vec<u16> = film.moments.iter().map(|now| now.seen).collect();
    assert!(seen.contains(&97), "the last picture of the first film");
    let from = seen.iter().position(|&seen| seen >= 10_001).unwrap() as i64 * 10;
    assert!((960..=1_040).contains(&from), "the second film sets in at {from} ms");
}

#[test]
fn a_song_behind_a_film_leaves_it_its_last_pictures_and_the_next_film_its_first() {
    let first = Film::new(1, ms(0, 1_600), ms(0, 1_600)).write("ahead_of_song");
    let song = Film::new(10_001, None, ms(0, 4_000)).write("song");
    let third = Film::new(20_001, ms(0, 1_500), ms(0, 1_500)).write("behind_song");
    let mut film = Watched::open(&first, Some(&song));
    film.play(1_700);
    let shown = film.moments.iter().map(|now| now.seen).max().unwrap();
    assert!(shown >= 157, "the last picture seen is {shown}");
    film.player.queue_next_file(&third).unwrap();
    film.play(500);
    film.player.seek(Timestamp::from_millis(3_000), SeekMode::Accurate).unwrap();
    film.play(1_900);
    let begins = film.moments.iter().position(|now| now.heard >= 20_001).unwrap();
    let early = film.moments[..begins - 5].iter().position(|now| now.seen >= 20_001);
    assert_eq!(early, None, "a picture of the next film while the song plays");
    joins(&film, 157, 20_001);
}

#[test]
fn the_padding_at_the_end_of_an_aac_and_of_an_mp3_track_is_not_played() {
    // 1 s of sound in an edit that ends 128 samples ahead of the last frame, and 15435 samples at
    // 44.1 kHz by the LAME tag, which are 16800 at the rate of the device
    for (film, frames) in [("mp4/tiny_av.mp4", 48_000), ("mp3/mono_128.mp3", 16_800)] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../plugins/containers/tests/fixtures")
            .join(film);
        let mut watched = Watched::open(&path, None);
        watched.play(2_000);
        assert!(watched.over);
        assert_eq!(watched.frames, frames, "{film}");
    }
}
