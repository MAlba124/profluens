use super::*;

/// The most one step feeds, what is held stays under the 2^63 that reads as in flight.
const STEP_BYTES: u64 = 1 << 56;

fn any_stamp() -> u64 {
    let stamp = kani::any();
    kani::assume(stamp <= Timestamp::MAX.0);
    stamp
}

/// What the two ends of a link did, beside the gauge they told.
struct Ends {
    fed: u64,
    taken: u64,
    first: Option<u64>,
    last: Option<u64>,
    at: Option<u64>,
    stretch_fed: u64,
    stretch_taken: u64,
}

impl Ends {
    /// Any place the ends can stand in. Both counts wrap, so only their distance is bound.
    fn any() -> Ends {
        let (taken, held): (u64, u64) = (kani::any(), kani::any());
        kani::assume(held <= u64::MAX / 4);
        let stamped = kani::any::<bool>().then(any_stamp);
        Ends {
            fed: taken.wrapping_add(held),
            taken,
            first: stamped.map(|_| any_stamp()),
            last: stamped,
            at: kani::any::<bool>().then(any_stamp),
            stretch_fed: kani::any(),
            stretch_taken: kani::any(),
        }
    }

    /// Bring a new gauge to where the ends stand.
    fn tell(&self, gauge: &Gauge) {
        let stamp = |at: Option<u64>| at.map_or(Timestamp::NONE, Timestamp);
        gauge.restart(self.stretch_fed);
        gauge.feed(self.fed, stamp(self.first), stamp(self.last));
        gauge.restarted(self.stretch_taken);
        gauge.take(self.taken, stamp(self.at));
    }

    fn check(&self, gauge: &Gauge) {
        let (told, fresh) = (gauge, Gauge::default());
        self.tell(&fresh);
        let words = |gauge: &Gauge| {
            let (fed, taken) = (&gauge.fed, &gauge.taken);
            [&fed.bytes, &fed.from, &fed.to, &fed.stretch, &taken.bytes, &taken.at, &taken.stretch]
                .map(|word| word.load(Relaxed))
        };
        for (told, made) in words(told).into_iter().zip(words(&fresh)) {
            assert!(told == made, "a step leaves one of the places `any` makes");
        }
    }

    fn held(&self) -> u64 {
        self.fed.wrapping_sub(self.taken)
    }

    fn feed(&mut self, gauge: &Gauge) {
        let (bytes, from, to): (u64, _, _) =
            (kani::any(), Timestamp(kani::any()), Timestamp(kani::any()));
        kani::assume(bytes <= STEP_BYTES);
        gauge.feed(bytes, from, to);
        self.fed = self.fed.wrapping_add(bytes);
        if let Some(last) = to.nanos() {
            self.first = self.first.or(Some(from.nanos().unwrap_or(last)));
            self.last = Some(last);
        }
    }

    fn take(&mut self, gauge: &Gauge) {
        let (more, at): (u64, _) = (kani::any(), Timestamp(kani::any()));
        kani::assume(more <= self.held());
        self.taken = self.taken.wrapping_add(more);
        gauge.take(self.taken, at);
        self.at = at.nanos();
    }

    fn feeder_seeks(&mut self, gauge: &Gauge) {
        let stretch = kani::any();
        kani::assume(stretch > self.stretch_fed);
        gauge.restart(stretch);
        (self.stretch_fed, self.first, self.last) = (stretch, None, None);
    }

    fn taker_seeks(&mut self, gauge: &Gauge) {
        let stretch = kani::any();
        kani::assume(stretch >= self.stretch_taken);
        assert!(gauge.restarted(stretch) == (stretch != self.stretch_taken));
        if stretch != self.stretch_taken {
            (self.stretch_taken, self.at) = (stretch, None);
        }
    }

    fn step(&mut self, gauge: &Gauge) {
        match kani::any::<u8>() {
            0 => self.feed(gauge),
            1 => self.take(gauge),
            2 => self.feeder_seeks(gauge),
            _ => self.taker_seeks(gauge),
        }
    }
}

#[kani::proof]
#[kani::unwind(8)]
fn held_is_what_was_fed_less_what_was_taken_across_seeks_and_never_unset() {
    let gauge = Gauge::default();
    let mut ends = Ends::any();
    ends.tell(&gauge);
    ends.step(&gauge);
    ends.check(&gauge);

    let held = gauge.held();
    assert!(held.bytes == ends.held());
    assert!(held.time.is_some());
    let span = match (ends.first, ends.last) {
        (Some(first), Some(last)) => last.saturating_sub(first),
        _ => 0,
    };
    assert!(held.time.0 <= span);
    match ends.at {
        _ if ends.stretch_taken > ends.stretch_fed => assert!(held.time == Timestamp::ZERO),
        Some(at) if ends.stretch_taken == ends.stretch_fed => match (ends.first, ends.last) {
            (Some(first), Some(last)) if first <= at && at <= last => {
                assert!(held.time.0 == last - at)
            }
            (Some(_), Some(last)) if at > last => assert!(held.time == Timestamp::ZERO),
            _ => assert!(held.time.0 == span),
        },
        _ => assert!(held.time.0 == span),
    }

    kani::cover!(ends.fed < ends.taken && held.bytes > 0, "the fed count wrapped");
    kani::cover!(ends.stretch_fed > ends.stretch_taken && held.time.0 > 0, "feeder seeked first");
    kani::cover!(ends.stretch_fed < ends.stretch_taken && span > 0, "taker seeked first");
    kani::cover!(
        ends.stretch_fed > 0
            && ends.stretch_fed == ends.stretch_taken
            && held.time.0 > 0
            && held.time.0 < span,
        "part taken behind a seek"
    );
    kani::cover!(held.bytes > 0 && ends.last.is_none(), "unstamped bytes");
    kani::cover!(held.time == Timestamp(Timestamp::MAX.0), "the longest span");
}

/// Whether `held` is at `mark` in either measure it names, apart from `Limit::reached`.
fn is_at(mark: Limit, held: Held) -> bool {
    let full = mark.time.nanos().is_some_and(|most| held.time.0 >= most);
    full || held.bytes >= mark.bytes
}

/// Whether `held` is over `mark` in no measure it names, empty where it names none.
fn is_under(mark: Limit, held: Held) -> bool {
    if mark == Limit::NONE {
        return held.bytes == 0;
    }
    let over = mark.time.nanos().is_some_and(|most| held.time.0 > most);
    !over && !(mark.bytes != NONE && held.bytes > mark.bytes)
}

// The taker can tell of a batch before the feeder does, which one thread can play in that order.
#[kani::proof]
fn a_batch_taken_before_its_feeder_tells_of_it_is_nothing_held_and_not_full() {
    let gauge = Gauge::default();
    let mut ends = Ends::any();
    ends.tell(&gauge);
    let (early, more): (u64, u64) = (kani::any(), kani::any());
    kani::assume(early > 0 && early <= STEP_BYTES && more <= STEP_BYTES);
    let limit: u64 = kani::any();
    kani::assume(limit > 0);
    gauge.set_limit_bytes(limit);

    ends.taken = ends.fed.wrapping_add(early);
    gauge.take(ends.taken, Timestamp(kani::any()));
    assert!(gauge.held().bytes == 0 && !gauge.full(), "in flight, not 2^64 bytes");
    gauge.feed(early.wrapping_add(more), Timestamp::NONE, Timestamp::NONE);
    assert!(gauge.held().bytes == more, "right again once told");
    kani::cover!(ends.taken < early && more > 0, "the counts wrapped");
}

#[kani::proof]
fn a_feeder_at_its_limit_has_room_again_once_all_it_fed_is_taken() {
    let gauge = Gauge::default();
    let ends = Ends::any();
    ends.tell(&gauge);
    kani::assume(ends.stretch_taken <= ends.stretch_fed);
    let limit = Limit { bytes: kani::any(), time: Timestamp(kani::any()) };
    // Nothing held reaches a limit of zero, so such a feeder never starts.
    kani::assume(limit.bytes > 0 && limit.time > Timestamp::ZERO);
    gauge.set_limit(limit);

    let (held, was_full, room) = (gauge.held(), gauge.full(), gauge.room());
    assert!(was_full == is_at(limit, held));
    if limit.time.is_none() {
        assert!(room.is_none());
    } else {
        assert!((room == Timestamp::ZERO) == (held.time >= limit.time));
        assert!(room.saturating_add(held.time) == limit.time.max(held.time));
    }

    // The taker follows the seek, then takes the last batch, which ends where the feeder stands.
    gauge.restarted(ends.stretch_fed);
    gauge.take(ends.fed, gauge.fed_to());
    assert!(gauge.held() == Held::default());
    assert!(!gauge.full());

    kani::cover!(was_full && held.bytes < limit.bytes, "full in time alone");
    kani::cover!(was_full && held.time < limit.time, "full in bytes alone");
    kani::cover!(was_full && ends.stretch_taken < ends.stretch_fed, "full while the taker flushes");
    kani::cover!(limit == Limit::NONE && held.bytes > 0 && held.time.0 > 0, "no limit");
}

fn any_limit() -> Limit {
    Limit { bytes: kani::any(), time: Timestamp(kani::any()) }
}

/// A link with marks whose ends each judge what they did, as `sched` has them do.
struct Judged {
    gauge: Gauge,
    ends: Ends,
    marks: (Limit, Limit),
    ended: bool,
    /// Nothing was fed since the feeder's last seek, so it judged nothing in this stretch.
    unjudged: bool,
    said: Option<Fill>,
}

impl Judged {
    /// Any link for which `high_was_said` holds.
    fn any(marks: (Limit, Limit)) -> Judged {
        let (gauge, ends) = (Gauge::default(), Ends::any());
        gauge.set_marks(marks.0, marks.1);
        ends.tell(&gauge);
        let ended = kani::any();
        if ended {
            gauge.end();
        }
        let said = match kani::any::<u8>() {
            0 => None,
            1 => Some(Fill::Low),
            _ => Some(Fill::High),
        };
        let word = said.map_or(0, |fill| if fill == Fill::Low { LOW } else { HIGH });
        gauge.bounds.fill.store(word, Relaxed);
        let link = Judged { gauge, ends, marks, ended, unjudged: kani::any(), said };
        kani::assume(!ended || !link.unjudged);
        kani::assume(link.high_was_said());
        link
    }

    fn high_was_said(&self) -> bool {
        let judges = self.ends.stretch_fed >= self.ends.stretch_taken && !self.unjudged;
        match self.marks.1 == Limit::NONE {
            true => self.said.is_none(),
            false => !judges || !self.at_high(self.gauge.held()) || self.said == Some(Fill::High),
        }
    }

    fn at_high(&self, held: Held) -> bool {
        self.ended || is_at(self.marks.1, held)
    }

    fn at_low(&self, held: Held) -> bool {
        !self.ended && is_under(self.marks.0, held)
    }

    fn judge(&mut self, rising: bool) {
        let mut said = self.said;
        self.gauge.judge(rising, |fill, held| {
            assert!(said != Some(fill), "no side is said twice running");
            assert!(if fill == Fill::High { self.at_high(held) } else { self.at_low(held) });
            said = Some(fill);
        });
        self.said = said;
    }

    fn feed(&mut self) {
        // Nothing is fed behind the end of a stretch.
        kani::assume(!self.ended);
        self.ends.feed(&self.gauge);
        if kani::any() {
            self.gauge.end();
            self.ended = true;
        }
        self.unjudged = false;
        self.judge(true);
    }

    fn take(&mut self) {
        self.ends.take(&self.gauge);
        self.judge(false);
        let held = self.gauge.held();
        let alone = self.ends.stretch_fed == self.ends.stretch_taken && !self.at_high(held);
        if alone && self.at_low(held) && self.marks.1 != Limit::NONE {
            assert!(self.said == Some(Fill::Low), "a level taken to its low mark is said low");
        }
    }

    fn step(&mut self) -> u8 {
        let step = kani::any();
        match step {
            0 => self.feed(),
            1 => self.take(),
            2 => {
                self.ends.feeder_seeks(&self.gauge);
                (self.ended, self.unjudged) = (false, true);
            }
            _ => {
                // A flush drops what the taker held and judges.
                self.ends.taker_seeks(&self.gauge);
                self.take();
            }
        }
        step
    }
}

#[kani::proof]
fn a_link_is_said_high_and_low_in_turn_and_last_high_where_it_is_high() {
    let marks = (any_limit(), any_limit());
    let mut link = Judged::any(marks);
    let (at, said, stretch) = (link.ends.at, link.said, link.ends.stretch_taken);
    let step = link.step();
    // Rows taken in decode order go back, see the next proof.
    kani::assume(link.ends.stretch_taken != stretch || link.ends.at >= at);
    assert!(link.high_was_said(), "a level at its high mark was said high");

    let now = |fill: Fill| said != Some(fill) && link.said == Some(fill);
    let behind = link.ends.stretch_fed > link.ends.stretch_taken;
    kani::cover!(step == 0 && now(Fill::High) && !link.ended, "a feed says high");
    kani::cover!(step == 0 && now(Fill::High) && link.ended, "an end says high");
    kani::cover!(step == 0 && now(Fill::High) && behind, "high before the taker flushed");
    kani::cover!(step == 1 && now(Fill::Low), "a take says low");
    kani::cover!(step > 2 && now(Fill::Low), "a flush says low");
    kani::cover!(step == 1 && link.said == Some(Fill::High), "high until the low mark");
    kani::cover!(marks.0 == Limit::NONE && now(Fill::Low), "low is empty");
    kani::cover!(marks.1 == Limit::NONE && link.gauge.held().bytes > 0, "no marks");
}

#[kani::proof]
fn a_feeder_that_rests_has_said_high_a_link_a_take_back_in_time_filled() {
    let mut link = Judged::any((any_limit(), any_limit()));
    link.gauge.set_limit(any_limit());
    let (at, said) = (link.ends.at, link.said);
    link.take();
    let missed = !link.high_was_said();
    kani::assume(link.gauge.full());
    // As `resting` does before it says the pad is full.
    link.judge(true);
    assert!(link.high_was_said());
    kani::cover!(missed && link.ends.at < at && said == Some(Fill::Low), "back in decode order");
}
