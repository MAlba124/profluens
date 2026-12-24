use super::*;
use std::sync::Arc;

use crate::batch::Batch;
use crate::id::{LinkId, SrcPad};
use crate::level::Limit;
use crate::ring::{Consumer, Leaky, Producer, spsc_leaky};
use crate::station::{Room, Station};

type Ends = (Consumer<Batch>, Producer<Batch>);

/// A link holding anything, of any base limit. Its consumer is open and nothing is staged.
fn any_link(pad: u32) -> (DownLink, Ends) {
    let (data, taker) = spsc_leaky::<Batch>(1, Leaky::Block);
    let (recycler, shells) = spsc_leaky::<Batch>(1, Leaky::Block);
    let link = DownLink {
        pad: SrcPad(pad),
        link: LinkId(pad),
        data,
        shells,
        leaky: Leaky::Block,
        peer: Arc::new(Station::new()),
        room: Arc::new(Room::new()),
        staged: None,
        level: Arc::default(),
        base: Timestamp(kani::any()),
        sparse: kani::any(),
        mark: None,
        slot: Arc::default(),
        seen: 0,
        reread: false,
    };
    // Nothing held reaches a limit of zero, so such a tail never starts.
    kani::assume(link.base > Timestamp::ZERO);
    // One within `GROW` of the last time saturates.
    kani::assume(link.base.is_none() || link.base.0 <= Timestamp::MAX.0 - GROW.0);
    let (fed, taken): (u64, u64) = (kani::any(), kani::any());
    kani::assume(taken <= fed && fed - taken <= u64::MAX / 2);
    link.level.set_limit(Limit { bytes: kani::any(), time: link.base });
    link.level.restart(kani::any());
    link.level.feed(fed, Timestamp(kani::any()), Timestamp(kani::any()));
    link.level.restarted(kani::any());
    link.level.take(taken, Timestamp(kani::any()));
    if kani::any() {
        link.level.end();
    }
    (link, (taker, recycler))
}

/// Two links of a tail at any interleave the tail can have grown to.
fn any_weave() -> (Weave, [DownLink; 2], [Ends; 2]) {
    let ((first, first_ends), (second, second_ends)) = (any_link(0), any_link(1));
    let links = [first, second];
    let (value, at) = (Timestamp(kani::any()), Timestamp(kani::any()));
    kani::assume(value <= MAX_INTERLEAVE);
    let mut weave = Weave { value, at, warned: kani::any(), ..Weave::default() };
    weave.recount(&links);
    links.iter().for_each(|link| weave.join(link));
    (weave, links, [first_ends, second_ends])
}

fn check_limits(weave: &Weave, links: &[DownLink]) {
    assert!(weave.value <= MAX_INTERLEAVE);
    for link in links {
        let limit = link.level.limit().time;
        if link.base.is_some() && !link.sparse {
            assert!(limit == weave.limit_of(link));
            assert!(link.base <= limit && limit <= link.base.max(MAX_INTERLEAVE));
        } else {
            assert!(limit == link.base, "only a timed link grows");
        }
    }
}

#[kani::proof]
#[kani::unwind(7)]
fn a_full_link_passes_only_with_room_grown_to_the_cap_and_rests_no_starved_sibling_below_it() {
    let (mut weave, links, ends) = any_weave();
    let (full, sibling) = (&links[0], &links[1]);
    // The tail asks of a full link alone.
    kani::assume(full.level.full());
    let (held, warned, before) = (full.level.held(), weave.warned, full.level.limit());
    // Spelled out, so `timed` and `starving` are judged and not trusted.
    let (own, ahead) = (sibling.level.fed_to(), full.level.fed_to());
    let empty = sibling.base.is_some()
        && !sibling.sparse
        && !sibling.level.ended()
        && sibling.level.held().bytes == 0;
    let far = |span: u64| ahead.is_some() && ahead.0 - own.0.min(ahead.0) > span;
    let starved = empty && (own.is_none() || far(full.base.0));

    let said = weave.full(0, &links);

    check_limits(&weave, &links);
    let at_cap = held.time.saturating_add(GROW) > full.base.max(MAX_INTERLEAVE);
    match said {
        Full::Pass if timed(full) => {
            assert!(!full.level.full(), "it grew past what it holds");
            assert!(full.level.limit().time > before.time);
            assert!(starved, "a link grows for a starved sibling alone");
        }
        Full::Pass => assert!(full.sparse && held.bytes < before.bytes),
        Full::Capped(at) => assert!(at == held.time && at_cap && !warned && weave.warned),
        Full::Rest => {
            assert!(full.level.limit() == before);
            let bounded = held.bytes >= before.bytes || (at_cap && warned);
            assert!(!starved || bounded, "a tail rests on no link a sibling starves behind");
        }
    }
    if matches!(said, Full::Capped(_)) {
        assert!(weave.full(0, &links) == Full::Rest, "said once a stretch");
        weave.restart();
        assert!(weave.full(0, &links) == said);
    }

    kani::cover!(said == Full::Pass && timed(full) && before.time == full.base, "first growth");
    kani::cover!(said == Full::Pass && timed(full) && before.time > full.base, "grown again");
    kani::cover!(said == Full::Pass && full.sparse, "a sparse link never rests by time");
    kani::cover!(matches!(said, Full::Capped(_)), "capped");
    kani::cover!(said == Full::Rest && starved && held.bytes >= before.bytes, "full in bytes");
    kani::cover!(said == Full::Rest && at_cap && warned && starved, "at the cap and said");
    kani::cover!(said == Full::Rest && weave.timed == 1, "no timed sibling");
    kani::cover!(said == Full::Pass && own.is_some() && !full.sparse, "a sibling fed and behind");
    std::mem::forget((links, ends));
}

#[kani::proof]
#[kani::unwind(7)]
fn a_measure_keeps_every_limit_in_its_bounds_and_lowers_only_to_the_spread() {
    let (mut weave, links, ends) = any_weave();
    let (before, at) = (weave.value, weave.at);
    let measured = |link: &DownLink| timed(link) && !link.level.ended();
    let to = [links[0].level.fed_to(), links[1].level.fed_to()];
    let both = measured(&links[0]) && measured(&links[1]);
    let unset = links.iter().any(|link| measured(link) && link.level.fed_to().is_none());
    let ahead_full = links[if to[0] > to[1] { 0 } else { 1 }].level.full();

    weave.measure(&links);

    check_limits(&weave, &links);
    if weave.timed < 2 || unset {
        assert!(weave.value == before && weave.at == at, "nothing is known of the spread");
    }
    if weave.value > before {
        assert!(both && ahead_full, "raised only for a link ahead that is full");
    }
    if weave.value != before {
        let (low, high) = match both {
            true => (to[0].min(to[1]), to[0].max(to[1])),
            false => (weave.at, weave.at),
        };
        assert!(weave.at == low);
        let spread = high.0 - low.0;
        assert!(weave.value.0 >= spread.min(MAX_INTERLEAVE.0), "it holds the spread");
        assert!(weave.value.0 <= spread.saturating_add(spread / 2));
        if weave.value < before {
            let settled = 2 * before.min(SETTLE).0;
            assert!(at.is_some() && low.0 - at.0 >= settled, "past the hysteresis");
            assert!(weave.value.0 <= before.0 - before.0 / 4, "not for a small change");
        }
    }

    kani::cover!(weave.value > before && weave.value < MAX_INTERLEAVE, "raised");
    kani::cover!(weave.value > before && weave.value == MAX_INTERLEAVE, "raised to the cap");
    kani::cover!(weave.value < before && weave.value > Timestamp::ZERO, "lowered");
    kani::cover!(weave.value < before && !both, "lowered with one link left");
    kani::cover!(at.is_none() && weave.at.is_some() && weave.value == before, "began");
    kani::cover!(both && weave.at.is_some() && weave.at < at, "stamps went back");
    std::mem::forget((links, ends));
}
