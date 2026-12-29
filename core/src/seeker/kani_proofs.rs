//! How the plans of the paths of a graph join into the one seek each source is told.

use super::*;
use crate::clock::MockClock;
use crate::id::SinkPad;

fn any_time() -> Timestamp {
    let time = Timestamp(kani::any());
    kani::assume(time.is_some());
    time
}

fn any_element() -> ElementId {
    let element = ElementId(kani::any());
    kani::assume(element != ALL);
    element
}

/// The seek of a path, as [`Index::plan`] and [`Index::restart`] give it.
fn any_step(to: Timestamp, keyframe: bool) -> Step {
    let (to_byte, key) = (kani::any(), any_time());
    // a keyframe seek is presented from the key, where it is known
    let to_time = if keyframe { key } else { to };
    let restart = kani::any::<bool>().then(|| (kani::any(), any_time()));
    kani::assume(restart.is_none_or(|(_, at)| at <= key && at <= to_time));
    let by = if kani::any() { Addressed::Byte } else { Addressed::No };
    let serves = Some(Serves { by, remote: kani::any() });
    let route = Route { source: any_element(), serves, publisher: Some(any_element()) };
    (route, by, SeekPlan::Seek { to_byte, key, to_time }, restart)
}

/// A push into the room there is. Growth is the allocator's and its symbolic copy exhausts the
/// solver.
#[allow(unsafe_code)]
fn push_in_place<T, A: std::alloc::Allocator>(list: &mut Vec<T, A>, value: T) {
    let len = list.len();
    list.spare_capacity_mut()[0].write(value);
    // SAFETY: the element at `len` was just written.
    unsafe { list.set_len(len + 1) };
}

fn scratch(routes: Vec<Route>, seeks: Vec<Step>) -> Scratch {
    Scratch { routes, seeks, targets: Vec::with_capacity(8), ..Scratch::default() }
}

/// Two paths by byte that may share a source, a demuxer or both.
fn two_paths(to: Timestamp, keyframe: bool) -> [Step; 2] {
    let (first, second) = (any_step(to, keyframe), any_step(to, keyframe));
    // an index gives one plan and a source is addressed one way
    if first.0.publisher == second.0.publisher {
        kani::assume(first.2 == second.2 && first.3 == second.3);
    }
    if first.0.source == second.0.source {
        kani::assume(first.1 == second.1);
    }
    // a source publishes for all its paths or for none, and is on no path of another source
    for (one, other) in [(first, second), (second, first)] {
        let publishes = Some(one.0.source) == one.0.publisher;
        kani::assume(!publishes || one.0.source != other.0.source || one.0 == other.0);
        kani::assume(Some(one.0.source) != other.0.publisher || one.0 == other.0);
    }
    [first, second]
}

/// What `element` is told, its own target else the one of every element, and how many it has.
fn told(targets: &[Target], element: ElementId) -> (Option<(u64, Timestamp)>, usize) {
    let (mut found, mut count) = (None, 0);
    for &(of, byte, time) in targets {
        if of == element || of == ALL {
            (found, count) = (Some((byte, time)), count + 1);
        }
    }
    (found, count)
}

/// Every source restarts at or before what each of its paths asks, told so once, and the latest
/// keyframe decides. A source that can not restart refuses the seek and nothing is told.
#[kani::proof]
#[kani::unwind(6)]
#[kani::stub(std::vec::Vec::push, push_in_place)]
fn seek_join_restarts_every_source_early_enough_for_all_its_paths() {
    let to = any_time();
    let steps = two_paths(to, kani::any());
    let mut scratch = scratch(Vec::from([steps[0].0, steps[1].0]), Vec::from(steps));

    let plan = join(to, &mut scratch);
    let refused = steps[0].1 == Addressed::No || steps[1].1 == Addressed::No;
    let SeekPlan::Seek { key: decided, .. } = plan else {
        assert!(plan == SeekPlan::Unseekable && refused && scratch.targets.is_empty());
        return;
    };
    assert!(!refused && (plan == steps[0].2 || plan == steps[1].2));
    for (route, _, plan, restart) in steps {
        let SeekPlan::Seek { to_byte, key, .. } = plan else {
            return;
        };
        let (byte, _) = restart.unwrap_or((to_byte, key));
        let (target, times) = told(&scratch.targets, route.source);
        assert!(times == 1 && target.is_some_and(|(from, _)| from <= byte));
        // and no further back than one of them asks
        assert!(steps.iter().any(|step| {
            let SeekPlan::Seek { to_byte, key, .. } = step.2 else { return false };
            step.0.source == route.source && target == Some(step.3.unwrap_or((to_byte, key)))
        }));
        assert!(key <= decided);
    }

    let shared = steps[0].0.source == steps[1].0.source;
    kani::cover!(shared && steps[0].0.publisher != steps[1].0.publisher, "one file, two demuxers");
    kani::cover!(!shared, "two files");
}

/// One path is told where it restarts, its source and its demuxer the same byte, through the slot
/// of every element only where no other source would hear it.
#[kani::proof]
#[kani::unwind(6)]
#[kani::stub(std::vec::Vec::push, push_in_place)]
fn seek_join_of_one_path_tells_it_alone() {
    let to = any_time();
    let step = any_step(to, kani::any());
    kani::assume(step.1 == Addressed::Byte);
    // a path nothing indexes, of the same source or of another
    let other = Route { source: any_element(), serves: step.0.serves, publisher: None };
    kani::assume(Some(other.source) != step.0.publisher || other.source == step.0.source);
    let mut scratch = scratch(Vec::from([step.0, other]), Vec::from([step]));

    let plan = join(to, &mut scratch);
    assert!(plan == step.2);
    let SeekPlan::Seek { to_byte, key, .. } = plan else {
        return;
    };
    let (byte, at) = step.3.unwrap_or((to_byte, key));
    assert!(told(&scratch.targets, step.0.source) == (Some((byte, at)), 1));
    let demuxer = step.0.publisher.filter(|publisher| *publisher != step.0.source);
    assert!(demuxer.is_none_or(|el| told(&scratch.targets, el) == (Some((byte, key)), 1)));
    let apart = other.source != step.0.source;
    assert!(!apart || told(&scratch.targets, other.source).1 == 0);

    let all = scratch.targets.iter().any(|target| target.0 == ALL);
    kani::cover!(all, "every element is told");
    kani::cover!(!all && !apart, "a restart ahead of the keyframe");
    kani::cover!(!all && apart && (byte, at) == (to_byte, key), "another source is not told");
}

/// A demuxer counts the bytes it gets from the byte it is told, so that is the byte its source
/// restarts at.
#[kani::proof]
#[kani::unwind(6)]
#[kani::stub(std::vec::Vec::push, push_in_place)]
fn seek_join_tells_a_demuxer_the_byte_its_source_restarts_at() {
    let to = any_time();
    let steps = two_paths(to, kani::any());
    let mut scratch = scratch(Vec::from([steps[0].0, steps[1].0]), Vec::from(steps));

    kani::assume(join(to, &mut scratch) != SeekPlan::Unseekable);
    // a demuxer reads one source
    kani::assume(steps[0].0.publisher != steps[1].0.publisher);
    for (route, ..) in steps {
        let source = told(&scratch.targets, route.source).0.map(|(byte, _)| byte);
        let demuxer = route.publisher.and_then(|publisher| told(&scratch.targets, publisher).0);
        assert!(source == demuxer.map(|(byte, _)| byte));
    }

    kani::cover!(steps[0].0.source == steps[1].0.source, "one file, two demuxers");
    kani::cover!(steps[0].0.source != steps[1].0.source, "two files");
}

/// No source starts later than presentation, a file beside a stream of segments, or what lies
/// between would be lost. The segments start right there.
#[kani::proof]
#[kani::unwind(6)]
#[kani::stub(std::vec::Vec::push, push_in_place)]
fn seek_join_starts_no_source_after_presentation() {
    let (to, keyframe) = (any_time(), kani::any());
    let step = any_step(to, keyframe);
    // a keyframe seek ahead of a first keyframe is presented from that one
    kani::assume(matches!(step.2, SeekPlan::Seek { key, .. } if key <= to));
    let source = any_element();
    kani::assume(source != step.0.source && Some(source) != step.0.publisher);
    let serves = Some(Serves { by: Addressed::Time, remote: true });
    let segments = Route { source, serves, publisher: None };
    let mut scratch = scratch(Vec::from([step.0, segments]), Vec::from([step]));
    scratch.timed = Vec::from([source]);

    let SeekPlan::Seek { to_time, .. } = join(to, &mut scratch) else {
        return;
    };
    for (.., at) in &scratch.targets {
        assert!(*at <= to_time);
    }
    assert!(told(&scratch.targets, source) == (Some((0, to_time)), 1));

    kani::cover!(keyframe, "to a keyframe");
    kani::cover!(!keyframe, "to the target");
}

const EDGES: usize = 3;

fn any_view() -> View {
    let edge = || {
        let (up, down) = (kani::any(), kani::any());
        kani::assume(up != down);
        (ElementId(up), SrcPad(0), ElementId(down), SinkPad(0))
    };
    let mut view = View::empty(std::sync::Arc::new(MockClock::new()));
    view.edges = std::sync::Arc::new(Vec::from([edge(), edge(), edge()]));
    view
}

/// Every element that is fed and feeds none is a sink, met once, by id.
#[kani::proof]
#[kani::unwind(6)]
fn seek_sinks_are_every_element_that_is_fed_and_feeds_none() {
    let view = any_view();
    let edges = [view.edges[0], view.edges[1], view.edges[2]];
    let wanted =
        |el: ElementId| edges.iter().any(|e| e.2 == el) && !edges.iter().any(|e| e.0 == el);

    let mut found = sinks(&view);
    let mut met = [None; EDGES];
    for at in 0..EDGES {
        met[at] = found.next();
        assert!(met[at].is_none_or(wanted));
        assert!(
            at == 0 || met[at].is_none() || met[at - 1].map(|el| el.0) < met[at].map(|el| el.0)
        );
    }
    assert!(found.next().is_none());
    for edge in edges {
        assert!(!wanted(edge.2) || met.contains(&Some(edge.2)));
    }

    kani::cover!(met[2].is_some(), "three sinks");
    kani::cover!(met[0].is_some() && met[1].is_none(), "one sink");
    kani::cover!(met[0].is_none(), "a loop has none");
}
