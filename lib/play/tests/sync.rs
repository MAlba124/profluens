//! The moment heard and the moment seen are one, whatever the film and its neighbours are like.

#![cfg(all(feature = "pipewire", feature = "video"))]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::disallowed_methods)]

mod common;

use common::{Film, Moment, Watched, ms};
use profluens_core::pipeline::SeekMode;
use profluens_core::time::Timestamp;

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
    assert!((7_300..=7_700).contains(&now.position), "behind the seek {now:?}");
    assert!((730..=771).contains(&now.heard), "behind the seek {now:?}");
    assert!(film.worst_apart(60).abs() <= APART, "{} ms apart", film.worst_apart(60));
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
