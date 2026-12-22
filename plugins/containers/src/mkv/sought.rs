//! Where the tries of a seek to an estimated byte go until one lands shortly before the target.

use crate::mkv::index::{BACK_FAR, REORDER, between};

/// Each costs a read of a window and the scan to a Cluster. Few films need more than 8, those
/// whose rate or times jump far may run into this.
pub(crate) const MAX_TRIES: u8 = 12;
/// Those spent on landing before the target, the rest are left to go further back.
const LAND_TRIES: u8 = MAX_TRIES - 3;

/// A pulled restart at a byte told by estimate, until the video starts at a keyframe or the walk
/// is known to have landed early enough. The estimate and the keyframe spacing are guesses, so
/// the walk goes further back while no keyframe lies between where it landed and the target.
pub(crate) struct Sought {
    pub(crate) target: u64,
    /// How far back of `target` the try aims.
    back: u64,
    /// A picture past this while video waits says no keyframe came since the landing, `target` or
    /// where the try read before landed.
    pub(crate) until: u64,
    /// The byte and the time of the first Cluster, the time once it was landed on.
    first: u64,
    begin: Option<u64>,
    /// The byte and time landed at on either side of where the next try goes.
    low: (u64, u64),
    high: Option<(u64, u64)>,
    /// The bytes between are halved, a try by the times came out on the same side as the last.
    halve: bool,
    tries: u8,
    /// The byte this try went to and the time it landed at.
    pub(crate) landed: Option<(u64, u64)>,
    /// The Cluster of the first picture past `target`, where the walk goes on once it gives up.
    pub(crate) past: Option<u64>,
    pub(crate) missed: bool,
}

impl Sought {
    /// A first try `back` of `target` in a file whose first Cluster lies at `first`.
    pub(crate) fn new(target: u64, back: u64, first: u64) -> Sought {
        Sought {
            target,
            back,
            until: target,
            first,
            begin: None,
            low: (first, 0),
            high: None,
            halve: false,
            tries: 0,
            landed: None,
            past: None,
            missed: false,
        }
    }

    /// The time the try aims at.
    pub(crate) fn want(&self) -> u64 {
        self.target.saturating_sub(self.back)
    }

    /// The byte of the next try when the one that went to `byte` landed at `at`, the time of
    /// `cluster`, too late or far too early. None when it is read from.
    pub(crate) fn lands(&mut self, byte: u64, cluster: u64, at: u64) -> Option<u64> {
        let is_first = cluster == self.first;
        self.landed = Some((byte, at));
        if is_first {
            self.begin = Some(at);
        }
        let late = at > self.target && !is_first;
        let early = at.saturating_add(2 * self.back) < self.target;
        let high = match self.high {
            _ if self.tries >= LAND_TRIES => return None,
            _ if late => (byte, at),
            Some(high) if early => high,
            _ => return None,
        };
        let (want, low) = (self.want(), self.low);
        let half = |low: (u64, u64)| low.0.midpoint(high.0.max(low.0));
        let next = if late {
            self.high = Some(high);
            match self.begin {
                // the first Cluster says when the film begins, the times around it place the next
                None => self.first,
                Some(_) if self.halve => half(low),
                Some(_) => between(low, high, want),
            }
        } else {
            self.low = (byte, at);
            // on by the rate since the first Cluster, a film that turns heavier is far off by time
            let rated = u128::from(want - at) * u128::from(byte.saturating_sub(low.0));
            let on = match at.checked_sub(low.1) {
                Some(span) if rated > 0 && span > 0 => u128::from(byte) + rated / u128::from(span),
                _ => u128::MAX,
            };
            let by_time = between(self.low, high, want);
            match low.0 == self.first && on < u128::from(high.0) {
                true => on as u64,
                false if by_time > byte => by_time,
                false => half(self.low),
            }
        };
        self.halve = true;
        self.tries += 1;
        self.landed = None;
        // the last goes where it lands early
        Some(if self.tries == LAND_TRIES { self.low.0 } else { next })
    }

    /// The time the next try aims at when no keyframe came since the landing.
    pub(crate) fn wants_next(&self) -> u64 {
        let at = self.landed.map_or(self.target, |landed| landed.1);
        let ahead = self.target.saturating_sub(at);
        // a Cluster just before the target says little of where the keyframes are
        let more = if ahead > REORDER { self.back } else { REORDER };
        let back = self.back.max(ahead).saturating_add(more);
        self.target.saturating_sub(back.min(BACK_FAR))
    }

    /// The byte of the next try when no keyframe came since the landing. None once it was at
    /// [`BACK_FAR`] or the first Cluster.
    pub(crate) fn further(&mut self) -> Option<u64> {
        let (byte, at) = self.landed?;
        let want = self.wants_next();
        if self.begin == Some(at) || want >= at || self.tries == MAX_TRIES {
            return None;
        }
        self.back = self.target - want;
        self.until = self.until.min(at.saturating_add(REORDER));
        if want <= self.low.1 {
            self.low = (self.first, self.begin.unwrap_or(0));
        }
        (self.landed, self.missed) = (None, false);
        self.tries += 1;
        Some(between(self.low, (byte, at), want))
    }
}

#[cfg(test)]
// Test fixtures allocate freely.
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    /// A number below the one asked, the same ones each run.
    fn random() -> impl FnMut(u64) -> u64 {
        let mut state = 1u64;
        move |below| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (state >> 33) % below
        }
    }

    /// The bytes and times of a film's Clusters.
    struct Film(Vec<(u64, u64)>);

    impl Film {
        /// A Cluster each second from `begin` on, of the bytes `rate` says.
        fn of(begin: u64, secs: u64, rate: impl Fn(u64) -> u64) -> Film {
            let mut byte = 300;
            let cluster = |s| {
                byte += rate(s);
                (byte - rate(s), (begin + s) * S)
            };
            Film((0..secs).map(cluster).collect())
        }

        /// The tries of a seek to `target` told `byte`, and the time each read from landed at.
        /// No keyframe comes when `keyless`.
        fn seek(&self, target: u64, mut byte: u64, keyless: bool) -> (u8, Vec<u64>) {
            let (mut sought, mut read) = (Sought::new(target, 5 * S, self.0[0].0), Vec::new());
            for tries in 0..=u8::MAX {
                let landing = self.0.iter().find(|cluster| cluster.0 >= byte);
                let (cluster, at) = landing.copied().unwrap_or((u64::MAX, u64::MAX));
                if let Some(next) = sought.lands(byte, cluster, at) {
                    byte = next;
                    continue;
                }
                read.push(at);
                match sought.further().filter(|_| keyless) {
                    Some(next) => byte = next,
                    None => return (tries, read),
                }
            }
            panic!("a seek to {target} never ends");
        }

        /// Told by the share of the times up to `target` less 5 s, as without an index.
        fn told(&self, target: u64) -> u64 {
            let (len, end) = self.0[self.0.len() - 1];
            (u128::from(target.saturating_sub(5 * S)) * u128::from(len) / u128::from(end)) as u64
        }
    }

    #[test]
    fn a_film_of_one_rate_is_landed_in_at_once_or_by_the_first_cluster_when_it_begins_late() {
        let film = Film::of(0, 600, |_| 60_000);
        assert_eq!(film.seek(317 * S, film.told(317 * S), false), (0, vec![312 * S]));
        let film = Film::of(36_000, 600, |_| 60_000);
        let target = 36_317 * S;
        assert_eq!(film.seek(target, film.told(target), false), (2, vec![36_312 * S]));
        assert_eq!(film.seek(50 * S, film.told(50 * S), false), (1, vec![36_000 * S]));
        // up to twice the way back is near enough
        let target = 36_008 * S;
        assert_eq!(film.seek(target, film.told(target), false), (1, vec![36_000 * S]));
    }

    #[test]
    fn a_film_that_turns_heavier_is_landed_in_shortly_before_the_target() {
        for (times, light, secs, most) in
            [(9, 200, 400, 5), (45, 1_000, 1_040, 5), (45, 3_000, 6_600, 8)]
        {
            let film = Film::of(0, secs, |s| if s < light { 13_000 } else { 13_000 * times });
            let target = (light - 10) * S;
            let (tries, read) = film.seek(target, film.told(target), false);
            assert!(tries <= most, "{tries} tries, {times} times as heavy");
            assert!((target - 10 * S..=target).contains(&read[0]), "{read:?} for {target}");
        }
    }

    #[test]
    fn a_landing_in_the_last_cluster_goes_back() {
        let film = Film::of(0, 100, |s| if s < 99 { 100 } else { 1_000_000 });
        let (tries, read) = film.seek(97 * S, 500_000, false);
        assert!(tries <= 10 && read[0] >= 87 * S && read[0] <= 97 * S, "{tries} {read:?}");
    }

    #[test]
    fn without_a_keyframe_each_read_starts_further_back_and_the_last_forty_seconds_back() {
        let film = Film::of(0, 600, |_| 60_000);
        let read: Vec<u64> = [295, 290, 280, 260].map(|s| s * S).into();
        assert_eq!(film.seek(300 * S, film.told(300 * S), true).1, read);
        let film = Film::of(36_000, 600, |_| 60_000);
        let (tries, read) = film.seek(36_015 * S, film.told(36_015 * S), true);
        assert!(tries <= 5, "{tries}");
        assert_eq!(read.last(), Some(&(36_000 * S)), "from the first Cluster at the latest");
    }

    /// Times that jump from 99 s to 400 s, no Cluster lies shortly before the target.
    #[test]
    fn the_last_try_lands_before_the_target() {
        let mut film = Film::of(0, 200, |_| 60_000);
        film.0.iter_mut().skip(100).for_each(|cluster| cluster.1 += 300 * S);
        let (tries, read) = film.seek(300 * S, film.told(420 * S), false);
        assert_eq!((tries, read[0] <= 99 * S), (LAND_TRIES, true), "{read:?}");
    }

    #[test]
    fn a_seek_in_films_of_uneven_rates_gets_forty_seconds_back_in_few_tries() {
        let mut any = random();
        let (mut tries, mut short) = (0, 0);
        for _ in 0..2_000 {
            let rates: Vec<u64> = (0..=any(20)).map(|_| 200_000 + any(800_000)).collect();
            let begin = [0, 0, 3_600, 36_000][any(4) as usize];
            let secs = rates.len() as u64 * 200;
            let film = Film::of(begin, secs, |s| rates[(s / 200) as usize]);
            let target = (begin + 60 + any(secs - 60)) * S;
            let (tried, read) = film.seek(target, film.told(target), true);
            tries += u64::from(tried);
            short += u64::from(*read.last().unwrap() > target - 35 * S);
        }
        assert!(tries < 2_000 * 7, "{tries} tries, 3 of each go back 10, 20 and 40 s");
        assert!(short <= 20, "{short} gave up nearer");
    }

    #[test]
    fn a_landing_just_before_the_target_goes_a_second_further_back_one_farther_doubles_it() {
        for (target, next) in [(15_300, 9_300), (18_700, 8_700)] {
            let mut sought = Sought::new(target * 1_000_000, 5 * S, 300);
            assert_eq!(sought.lands(1_000_000, 1_000_100, 14_920 * 1_000_000), None);
            assert!(sought.further().is_some());
            assert_eq!(sought.want(), next * 1_000_000, "of {target}");
        }
    }

    #[test]
    fn a_seek_ends_within_twelve_tries_whatever_the_times() {
        let mut any = random();
        for round in 0..20_000 {
            let mut byte = 300;
            let wide = [1, 20, 400, u64::MAX >> 34][round % 4];
            let clusters = (0..=any(300)).map(|_| {
                byte += 1 + any(1_000_000);
                (byte, any(wide).saturating_mul(S))
            });
            let film = Film(clusters.collect());
            let (target, told) = (any(500) * S, any(byte + 1_000));
            let (tries, _) = film.seek(target, told, round % 3 > 0);
            assert!(tries <= MAX_TRIES, "{tries} tries in round {round}");
        }
    }
}
