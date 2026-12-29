//! Turns a seek in time into what each source is told, planned at append from the published
//! indexes.

use crate::command::{ALL, Target};
use crate::counters::{Linked, Row, View};
use crate::id::{ElementId, SrcPad};
use crate::pipeline::{Addressed, Index, Reach, SeekMode, SeekPlan, Seekable, Serves};
use crate::time::Timestamp;

/// The planner's lists, kept from plan to plan so a warm seek allocates nothing.
#[derive(Default)]
pub(crate) struct Scratch {
    path: Vec<Frame>,
    routes: Vec<Route>,
    timed: Vec<ElementId>,
    seeks: Vec<Step>,
    pub(crate) targets: Vec<Target>,
    /// The indexed sources there were when a seek was held.
    held_for: Vec<ElementId>,
}

impl Scratch {
    /// Keeps the sources of the plan just made, the seek is held for them.
    pub(crate) fn hold(&mut self) {
        self.held_for.clear();
        let indexed = self.routes.iter().filter(|route| route.publisher.is_some());
        self.held_for.extend(indexed.map(|route| route.source));
    }

    /// Whether any of them is still linked. A seek is not for what took their place.
    pub(crate) fn holds_on(&self, view: &View) -> bool {
        self.held_by(&view.edges)
    }

    /// Whether the change in flight takes them out. They are linked again where it fails.
    pub(crate) fn may_hold_again(&self, view: &View) -> bool {
        view.before.as_ref().is_some_and(|before| self.held_by(before))
    }

    fn held_by(&self, edges: &[Linked]) -> bool {
        self.held_for.iter().any(|el| edges.iter().any(|edge| edge.0 == *el))
    }
}

/// A path a seek restarts, how its source is addressed, its plan and where it restarts.
type Step = (Route, Addressed, SeekPlan, Option<(u64, Timestamp)>);

#[derive(Clone, Copy, PartialEq, Eq)]
struct Route {
    source: ElementId,
    serves: Option<Serves>,
    /// `None` where no element on the way publishes an index or is reading one.
    publisher: Option<ElementId>,
}

fn live(view: &View, el: ElementId) -> Option<&Row> {
    view.row(el)
}

/// How `source` is addressed. Silent is a file once the run is on, unknown while it does IO.
fn serves_of(row: &Row) -> Option<Serves> {
    row.counters.serves().or((!row.desc.io).then_some(Serves::FILE))
}

/// The elements fed that feed none, by id. A few edges, rescanned rather than collected.
fn sinks(view: &View) -> impl Iterator<Item = ElementId> + '_ {
    let feeds = |el: ElementId| view.edges.iter().any(|e| e.0 == el);
    let above = move |after: Option<u32>| {
        let fed = view.edges.iter().map(|e| e.2).filter(move |el| after.is_none_or(|a| el.0 > a));
        fed.filter(|el| !feeds(*el)).min_by_key(|el| el.0)
    };
    std::iter::successors(above(None), move |el| above(Some(el.0)))
}

/// An element on a walked path, the next edge to look at and whether any fed it.
type Frame = (ElementId, usize, bool);

/// Every path up from `sink` to a source, in the order a depth first walk meets them, once each.
fn walk(view: &View, sink: ElementId, path: &mut Vec<Frame>, routes: &mut Vec<Route>) {
    path.push((sink, 0, false));
    while let Some(&(el, at, fed)) = path.last() {
        let Some(i) = view.edges[at..].iter().position(|e| e.2 == el).map(|i| at + i) else {
            if let Some(r) = (!fed).then(|| route(view, path)).filter(|r| !routes.contains(r)) {
                routes.push(r);
            }
            path.pop();
            continue;
        };
        if let Some(top) = path.last_mut() {
            (top.1, top.2) = (i + 1, true);
        }
        let up = view.edges[i].0;
        // A DAG, the depth is bounded by the elements there are.
        if path.len() <= view.slots.len() && !path.iter().any(|f| f.0 == up) {
            path.push((up, 0, false));
        }
    }
}

fn route(view: &View, path: &[Frame]) -> Route {
    let source = path[path.len() - 1].0;
    let serves = live(view, source).and_then(serves_of);
    let indexes = |el: &ElementId| {
        live(view, *el)
            .is_some_and(|row| row.counters.index.get().is_some() || row.counters.indexing())
    };
    let publisher = path.iter().rev().map(|f| f.0).find(indexes);
    Route { source, serves, publisher }
}

fn routes(view: &View, path: &mut Vec<Frame>, routes: &mut Vec<Route>) {
    routes.clear();
    sinks(view).for_each(|sink| walk(view, sink, path, routes));
}

/// Whether a skip leaves every sink's streams together, every element feeding a sink having stamped
/// its output.
pub(crate) fn can_skip(view: &View) -> bool {
    sinks(view).all(|sink| {
        let mut feeders = view.edges.iter().filter(|e| e.2 == sink).map(|e| e.0);
        feeders
            .all(|el| live(view, el).is_some_and(|row| row.counters.snapshot().pts_out.is_some()))
    })
}

fn reader_pad(view: &View, publisher: ElementId, index: &Index) -> Option<SrcPad> {
    match index.stream {
        None => Some(SrcPad(0)),
        Some(stream) => {
            let pads = view.stream_pads.get(view.slot(publisher)?)?;
            pads.iter().find(|(s, _)| *s == stream).map(|(_, pad)| *pad)
        }
    }
}

pub(crate) fn seekable(view: &View, s: &mut Scratch) -> Seekable {
    routes(view, &mut s.path, &mut s.routes);
    if s.routes.is_empty() {
        return Seekable::No;
    }
    let mut best = Seekable::No;
    for r in &s.routes {
        // A path nothing indexes is unseekable however its source answers, as plan has it.
        let Some(serves) = r.serves else {
            match r.publisher {
                Some(_) => return Seekable::Unknown,
                None => continue,
            }
        };
        let found = match (serves.by, r.publisher) {
            (Addressed::Time, _) => Seekable::Time,
            (_, None) => Seekable::No,
            (Addressed::Byte, Some(_)) => Seekable::Byte,
            (Addressed::No, Some(_)) => Seekable::Forward,
        };
        best = match (best, found) {
            (Seekable::Time, _) | (_, Seekable::Time) => Seekable::Time,
            (Seekable::Byte, _) | (_, Seekable::Byte) => Seekable::Byte,
            (Seekable::Forward, _) | (_, Seekable::Forward) => Seekable::Forward,
            _ => Seekable::No,
        };
    }
    best
}

fn aim(targets: &mut Vec<Target>, (el, byte, at): Target) {
    match targets.iter_mut().find(|t| t.0 == el) {
        Some(t) if byte < t.1 => (t.1, t.2) = (byte, at),
        Some(_) => {}
        None => targets.push((el, byte, at)),
    }
}

/// Plan a seek to `to` from `position`, its targets left in `s`. `settled` is read by the caller
/// before any counter.
pub(crate) fn plan(
    view: &View,
    settled: bool,
    (position, to, mode): (Timestamp, Timestamp, SeekMode),
    s: &mut Scratch,
) -> SeekPlan {
    s.timed.clear();
    s.seeks.clear();
    s.targets.clear();
    routes(view, &mut s.path, &mut s.routes);
    let skips = settled && can_skip(view);
    let (mut all_skip, mut any_byte, mut stuck) = (true, false, false);
    for r in &s.routes {
        // A path nothing indexes is unseekable however its source is addressed.
        if r.publisher.is_none() && r.serves.is_some_and(|s| s.by != Addressed::Time) {
            continue;
        }
        let Some(serves) = r.serves else {
            match r.publisher {
                Some(_) => return SeekPlan::Deferred,
                None => continue,
            }
        };
        if serves.by == Addressed::Time {
            s.timed.push(r.source);
            continue;
        }
        let Some(publisher) = r.publisher else {
            continue;
        };
        let Some(row) = live(view, publisher) else {
            continue;
        };
        let Some(index) = row.counters.index.get().filter(|_| !row.counters.indexing()) else {
            return SeekPlan::Deferred;
        };
        let read = match (skips, reader_pad(view, publisher, &index)) {
            (true, Some(pad)) => row.counters.snapshot().pad_pts(pad),
            _ => None,
        };
        let open = serves.remote || serves.by == Addressed::No || !index.grouped;
        let reach = if open { Reach::Read } else { Reach::Group };
        let plan = index.plan(to, mode, position, read, reach);
        match plan {
            SeekPlan::Skip { .. } => {}
            SeekPlan::Seek { .. } if serves.by == Addressed::No => {
                stuck = true;
                continue;
            }
            SeekPlan::Seek { .. } => all_skip = false,
            SeekPlan::Unseekable | SeekPlan::Deferred => continue,
        }
        any_byte = true;
        // A path that could skip restarts at its own keyframe, a seek it costs nothing.
        let plan = match plan {
            SeekPlan::Skip { .. } => index.plan(to, mode, position, None, reach),
            plan => plan,
        };
        let restart = if mode == SeekMode::Key { None } else { index.restart(plan) };
        s.seeks.push((*r, serves.by, plan, restart));
    }
    if !any_byte && s.timed.is_empty() {
        return SeekPlan::Unseekable;
    }
    if any_byte && all_skip && s.timed.is_empty() && !stuck {
        return SeekPlan::Skip { to_time: to };
    }
    // A seek flushes every path, and one source cannot go back.
    if stuck {
        return SeekPlan::Unseekable;
    }
    let plan = join(to, s);
    if let Some(before) = &view.before {
        spare_leaving(view, before, &mut s.targets);
    }
    plan
}

/// A byte for every element is none for a source the change in flight takes out, it is of
/// another index. That source runs until the splice and is back where the change fails, so it
/// and what it feeds restart at its start.
fn spare_leaving(view: &View, before: &[Linked], targets: &mut Vec<Target>) {
    if !matches!(targets[..], [(ALL, 1.., _)]) {
        return;
    }
    let stays = |el: ElementId| view.edges.iter().any(|edge| edge.0 == el || edge.2 == el);
    let spare = |targets: &mut Vec<Target>, el: ElementId| {
        if !stays(el) && targets.iter().all(|target| target.0 != el) {
            targets.push((el, 0, Timestamp::ZERO));
        }
    };
    let sources = before.iter().map(|edge| edge.0);
    for el in sources.filter(|el| before.iter().all(|edge| edge.2 != *el)) {
        spare(targets, el);
    }
    let mut at = 1;
    while let Some(&(from, ..)) = targets.get(at) {
        before.iter().filter(|edge| edge.0 == from).for_each(|edge| spare(targets, edge.2));
        at += 1;
    }
}

/// The one seek of every path in `s`, its targets left there.
fn join(to: Timestamp, s: &mut Scratch) -> SeekPlan {
    let one_source = s.routes.iter().all(|r| r.source == s.routes[0].source);
    let single = s.seeks.len() == 1 && s.timed.is_empty() && one_source;
    if s.seeks.is_empty() {
        s.targets.push((ALL, 0, to));
        return SeekPlan::Seek { to_byte: 0, key: to, to_time: to };
    }
    let (mut decided, mut aligned) = (None::<SeekPlan>, true);
    for &(r, by, plan, restart) in &s.seeks {
        let SeekPlan::Seek { to_byte, key, .. } = plan else {
            continue;
        };
        // A source that cannot restart is flushed by no seek.
        if by == Addressed::No {
            s.targets.clear();
            return SeekPlan::Unseekable;
        }
        let (byte, at) = restart.unwrap_or((to_byte, key));
        aligned &= (byte, at) == (to_byte, key);
        aim(&mut s.targets, (r.source, byte, at));
        if let Some(publisher) = r.publisher.filter(|p| *p != r.source) {
            aim(&mut s.targets, (publisher, byte, key));
        }
        let later = |d: &SeekPlan| matches!(d, SeekPlan::Seek { key: k, .. } if *k >= key);
        if !decided.as_ref().is_some_and(later) {
            decided = Some(plan);
        }
    }
    let Some(plan) = decided else {
        s.targets.clear();
        return SeekPlan::Unseekable;
    };
    // A demuxer counts bytes from the one it is told, another path may take its source back.
    for &(r, _, plan, _) in &s.seeks {
        let from = s.targets.iter().find(|t| t.0 == r.source).map(|t| t.1);
        let publisher = r.publisher.filter(|p| *p != r.source);
        if let (Some(byte), Some(publisher), SeekPlan::Seek { key, .. }) = (from, publisher, plan) {
            aim(&mut s.targets, (publisher, byte, key));
        }
    }
    // A keyframe seek presents from ahead of `to`.
    let start = if let SeekPlan::Seek { to_time, .. } = plan { to_time.min(to) } else { to };
    s.timed.iter().for_each(|&source| aim(&mut s.targets, (source, 0, start)));
    // One source restarting at its keyframe is told through the slot of every element.
    if let (true, true, SeekPlan::Seek { to_byte, key, .. }) = (aligned, single, plan) {
        s.targets.clear();
        s.targets.push((ALL, to_byte, key));
    }
    plan
}

pub(crate) fn duration(view: &View) -> Option<Timestamp> {
    let rows = || view.rows.iter().filter(|row| !row.gone);
    let stated = rows().filter_map(|row| row.counters.duration()).max();
    stated.or_else(|| {
        rows()
            .filter_map(|row| row.counters.index.get())
            .filter_map(|i| i.duration.nanos())
            .max()
            .map(Timestamp)
    })
}

#[cfg(kani)]
mod kani_proofs;

#[cfg(test)]
// Tests build their graphs and indexes on the heap.
#[allow(clippy::disallowed_methods)]
mod tests {
    use std::sync::Arc;

    use crate::batch::Inputs;
    use crate::clock::MockClock;
    use crate::command::{ALL, Target};
    use crate::ctx::Ctx;
    use crate::element::{
        Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
    };
    use crate::error::Error;
    use crate::format::OfferDesc;
    use crate::id::{ElementId, SinkPad, SrcPad};
    use crate::pipeline::{
        Addressed, Index, IndexEntry, Pipeline, SeekMode, SeekPlan, Seekable, Serves,
    };
    use crate::time::Timestamp;
    use crate::topology::Leave;

    const MS: fn(u64) -> Timestamp = Timestamp::from_millis;

    static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];
    static ONE: [PadDesc; 1] = [PadDesc { name: "pad", offers: &BYTES }];
    static TWO: [PadDesc; 2] =
        [PadDesc { name: "a", offers: &BYTES }, PadDesc { name: "b", offers: &BYTES }];

    const fn desc(
        name: &'static str,
        sinks: &'static [PadDesc],
        srcs: &'static [PadDesc],
        io: bool,
    ) -> ElementDesc {
        let inputs = if sinks.is_empty() { InputPolicy::None } else { InputPolicy::Any };
        let (props, sched, latency) = (&[], SchedHint::Active, LatencyDesc::NONE);
        ElementDesc {
            name,
            sinks,
            srcs,
            props,
            sched,
            inputs,
            latency,
            io,
            make_default: None,
            couplings: &[],
        }
    }

    static FILE: ElementDesc = desc("file", &[], &ONE, false);
    static NET: ElementDesc = desc("net", &[], &ONE, true);
    static DEMUX: ElementDesc = desc("demux", &ONE, &TWO, false);
    static PASS: ElementDesc = desc("pass", &ONE, &ONE, false);
    static SINK: ElementDesc = desc("sink", &ONE, &[], false);
    static MIX: ElementDesc = desc("mix", &TWO, &[], false);

    struct El(&'static ElementDesc);

    impl Element for El {
        fn desc(&self) -> &'static ElementDesc {
            self.0
        }

        fn process(&mut self, _ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
            Ok(Flow::Eos)
        }
    }

    fn link(p: &mut Pipeline, (a, pa): (ElementId, u32), (b, pb): (ElementId, u32)) {
        p.link((a, SrcPad(pa)), (b, SinkPad(pb))).expect("links");
    }

    fn chain(p: &mut Pipeline, source: &'static ElementDesc) -> [ElementId; 3] {
        let (s, d, k) = (p.add(El(source)), p.add(El(&DEMUX)), p.add(El(&SINK)));
        link(p, (s, 0), (d, 0));
        link(p, (d, 0), (k, 0));
        [s, d, k]
    }

    fn gops(grouped: bool) -> Index {
        let entries =
            (0..16u64).map(|n| IndexEntry::key(n * 2_000_000_000, 1_000 + n * 1_000)).collect();
        Index {
            entries,
            file_len: Some(17_000),
            duration: MS(32_000),
            complete: true,
            grouped,
            ..Index::default()
        }
    }

    fn serve(p: &Pipeline, el: ElementId, by: Addressed, remote: bool) {
        p.counters_of(el).set_serves(Serves { by, remote });
    }

    fn out(p: &Pipeline, el: ElementId, pad: usize, pts: Timestamp) {
        p.counters_of(el).record_pts_out(pad, pts);
    }

    fn planned(p: &Pipeline, position: Timestamp, to: Timestamp) -> (SeekPlan, Vec<Target>) {
        let mut s = super::Scratch::default();
        let plan = p.control().planned(&mut s, position, to, SeekMode::Accurate);
        (plan, s.targets)
    }

    fn seek(to_byte: u64, key: u64, to: u64) -> SeekPlan {
        SeekPlan::Seek { to_byte, key: MS(key), to_time: MS(to) }
    }

    #[test]
    fn a_file_seeks_at_its_keyframe_and_skips_inside_the_group_being_presented() {
        let mut p = Pipeline::new();
        let [_, demux, _] = chain(&mut p, &FILE);
        p.publish_index(demux, gops(true));
        assert_eq!(p.control().seekable(), Seekable::Byte);
        assert_eq!(
            planned(&p, MS(1_000), MS(5_000)),
            (seek(3_000, 4_000, 5_000), vec![(ALL, 3_000, MS(4_000))])
        );
        out(&p, demux, 0, MS(6_000));
        assert_eq!(planned(&p, MS(1_000), MS(5_000)).0, seek(3_000, 4_000, 5_000), "a later group");
        assert_eq!(
            planned(&p, MS(4_100), MS(5_000)),
            (SeekPlan::Skip { to_time: MS(5_000) }, vec![])
        );
        assert_eq!(
            planned(&p, Timestamp::NONE, MS(5_000)).0,
            seek(3_000, 4_000, 5_000),
            "no position never skips"
        );
    }

    #[test]
    fn a_remote_file_skips_to_all_that_was_read() {
        let mut p = Pipeline::new();
        let [source, demux, _] = chain(&mut p, &NET);
        p.publish_index(demux, gops(true));
        assert_eq!(
            planned(&p, MS(1_000), MS(5_000)).0,
            SeekPlan::Deferred,
            "the source has not answered"
        );
        assert_eq!(p.control().seekable(), Seekable::Unknown);
        serve(&p, source, Addressed::Byte, true);
        out(&p, demux, 0, MS(6_000));
        assert_eq!(planned(&p, MS(1_000), MS(5_000)).0, SeekPlan::Skip { to_time: MS(5_000) });
        assert_eq!(
            planned(&p, MS(1_000), MS(9_000)).0,
            seek(5_000, 8_000, 9_000),
            "past what was read"
        );
    }

    #[test]
    fn a_seek_when_ready_waits_for_a_run_and_its_index_and_holds_nothing() {
        let mut p = Pipeline::new();
        let [_, demux, _] = chain(&mut p, &FILE);
        p.publish_index(demux, gops(true));
        let control = p.control();
        assert_eq!(control.seek_when_ready(MS(5_000), SeekMode::Accurate), None, "no run");
        let _run = p.step(Arc::new(MockClock::new())).expect("runs");
        p.counters_of(demux).set_indexing(true);
        assert_eq!(control.seek_when_ready(MS(5_000), SeekMode::Accurate), None, "indexing");
        assert_eq!((control.pending(), control.seek_gen()), (None, 0), "nothing held or sent");
        p.counters_of(demux).set_indexing(false);
        assert!(matches!(
            control.seek_when_ready(MS(5_000), SeekMode::Accurate),
            Some(Ok(SeekPlan::Seek { .. }))
        ));
        assert_eq!(control.seek_gen(), 1);
    }

    #[test]
    fn a_source_without_ranges_only_skips() {
        let mut p = Pipeline::new();
        let [source, demux, _] = chain(&mut p, &NET);
        p.publish_index(demux, gops(true));
        serve(&p, source, Addressed::No, true);
        assert_eq!(p.control().seekable(), Seekable::Forward);
        assert_eq!(planned(&p, MS(1_000), MS(5_000)).0, SeekPlan::Unseekable);
        out(&p, demux, 0, MS(6_000));
        assert_eq!(planned(&p, MS(1_000), MS(5_000)).0, SeekPlan::Skip { to_time: MS(5_000) });
    }

    #[test]
    fn a_source_addressed_by_time_is_told_the_target_and_its_demuxers_index_is_ignored() {
        let mut p = Pipeline::new();
        let [source, demux, _] = chain(&mut p, &NET);
        serve(&p, source, Addressed::Time, true);
        assert_eq!(p.control().seekable(), Seekable::Time);
        p.publish_index(demux, gops(true));
        out(&p, demux, 0, MS(6_000));
        assert_eq!(
            planned(&p, MS(1_000), MS(5_000)),
            (seek(0, 5_000, 5_000), vec![(ALL, 0, MS(5_000))])
        );
    }

    #[test]
    fn two_sources_are_each_told_the_keyframe_of_their_own_index() {
        let mut p = Pipeline::new();
        let [a, da, _] = chain(&mut p, &FILE);
        let [b, db, _] = chain(&mut p, &FILE);
        p.publish_index(da, gops(true));
        let entries = (0..32u64).map(|n| IndexEntry::key(n * 1_000_000_000, 50 * n)).collect();
        p.publish_index(
            db,
            Index {
                entries,
                file_len: Some(1_600),
                duration: MS(32_000),
                complete: true,
                ..Index::default()
            },
        );
        let (plan, mut targets) = planned(&p, MS(1_000), MS(5_500));
        targets.sort_by_key(|t| t.0.0);
        assert_eq!(plan, seek(250, 5_000, 5_500), "the latest keyframe decides");
        let want = [
            (a, 3_000, MS(4_000)),
            (da, 3_000, MS(4_000)),
            (b, 250, MS(5_000)),
            (db, 250, MS(5_000)),
        ];
        assert_eq!(targets, want);
    }

    #[test]
    fn every_path_into_a_mixer_is_planned() {
        let mut p = Pipeline::new();
        let mix = p.add(El(&MIX));
        let (a, da) = (p.add(El(&FILE)), p.add(El(&DEMUX)));
        let (b, db) = (p.add(El(&FILE)), p.add(El(&DEMUX)));
        for (n, (s, d)) in [(a, da), (b, db)].into_iter().enumerate() {
            link(&mut p, (s, 0), (d, 0));
            link(&mut p, (d, 0), (mix, n as u32));
        }
        p.publish_index(da, gops(true));
        let (plan, targets) = planned(&p, MS(1_000), MS(5_000));
        assert_eq!(
            (plan, targets.len()),
            (seek(3_000, 4_000, 5_000), 2),
            "the path without an index gets nothing"
        );
        p.publish_index(db, gops(false));
        let (plan, targets) = planned(&p, MS(1_000), MS(5_000));
        assert_eq!(plan, seek(3_000, 4_000, 5_000));
        assert_eq!(targets.len(), 4, "both sources and both demuxers, {targets:?}");
    }

    #[test]
    fn a_second_plan_on_the_same_scratch_reuses_its_lists_and_plans_the_same() {
        let mut p = Pipeline::new();
        let mix = p.add(El(&MIX));
        let (a, da) = (p.add(El(&FILE)), p.add(El(&DEMUX)));
        let (b, db) = (p.add(El(&FILE)), p.add(El(&DEMUX)));
        for (n, (s, d)) in [(a, da), (b, db)].into_iter().enumerate() {
            link(&mut p, (s, 0), (d, 0));
            link(&mut p, (d, 0), (mix, n as u32));
        }
        p.publish_index(da, gops(true));
        p.publish_index(db, gops(false));
        let control = p.control();
        let mut s = super::Scratch::default();
        let lists = |s: &super::Scratch| {
            let ptrs = [s.path.as_ptr() as usize, s.routes.as_ptr() as usize];
            (ptrs, s.seeks.as_ptr() as usize, s.targets.as_ptr() as usize)
        };
        let first = control.planned(&mut s, MS(1_000), MS(5_000), SeekMode::Accurate);
        let (targets, warm) = (s.targets.clone(), lists(&s));
        assert_eq!((first, targets.len()), (seek(3_000, 4_000, 5_000), 4));
        let again = control.planned(&mut s, MS(1_000), MS(5_000), SeekMode::Accurate);
        assert_eq!((again, &s.targets), (first, &targets), "the same plan");
        assert_eq!(lists(&s), warm, "grown once, then reused");
        out(&p, da, 0, MS(6_000));
        out(&p, db, 0, MS(6_000));
        let skip = control.planned(&mut s, MS(4_100), MS(5_000), SeekMode::Accurate);
        assert_eq!((skip, s.targets.len()), (SeekPlan::Skip { to_time: MS(5_000) }, 0));
        let back = control.planned(&mut s, MS(1_000), MS(5_000), SeekMode::Accurate);
        assert_eq!((back, &s.targets, lists(&s)), (first, &targets, warm), "a skip leaves none");
    }

    #[test]
    fn sinks_are_walked_by_id_whatever_order_they_were_linked_in() {
        let mut p = Pipeline::new();
        let (k1, k2) = (p.add(El(&SINK)), p.add(El(&SINK)));
        let (b, db) = (p.add(El(&FILE)), p.add(El(&DEMUX)));
        let (a, da) = (p.add(El(&FILE)), p.add(El(&DEMUX)));
        for (s, d, k) in [(b, db, k2), (a, da, k1)] {
            link(&mut p, (s, 0), (d, 0));
            link(&mut p, (d, 0), (k, 0));
        }
        p.publish_index(da, gops(true));
        p.publish_index(db, gops(true));
        let (plan, targets) = planned(&p, MS(1_000), MS(5_000));
        assert_eq!(plan, seek(3_000, 4_000, 5_000));
        let order: Vec<ElementId> = targets.iter().map(|t| t.0).collect();
        assert_eq!(order, [a, da, b, db], "the first sink's path first");
    }

    #[test]
    fn a_skip_waits_for_every_sinks_feeder_to_stamp() {
        let mut p = Pipeline::new();
        let [_, demux, _] = chain(&mut p, &FILE);
        let (dec, audio) = (p.add(El(&PASS)), p.add(El(&SINK)));
        link(&mut p, (demux, 1), (dec, 0));
        link(&mut p, (dec, 0), (audio, 0));
        p.publish_index(demux, gops(true));
        out(&p, demux, 0, MS(6_000));
        assert_eq!(
            planned(&p, MS(4_100), MS(5_000)).0,
            seek(3_000, 4_000, 5_000),
            "the audio feeder is unstamped"
        );
        out(&p, dec, 0, MS(4_200));
        assert_eq!(planned(&p, MS(4_100), MS(5_000)).0, SeekPlan::Skip { to_time: MS(5_000) });
    }

    #[test]
    fn a_restart_ahead_of_the_keyframe_tells_the_source_and_the_demuxer_apart() {
        let mut p = Pipeline::new();
        let [source, demux, _] = chain(&mut p, &FILE);
        let mut index = gops(true);
        (index.entries[2].restart, index.entries[2].restart_ns) = (2_000, 2_000_000_000);
        p.publish_index(demux, index);
        let (plan, targets) = planned(&p, MS(1_000), MS(4_500));
        assert_eq!(plan, seek(3_000, 4_000, 4_500));
        assert_eq!(targets, [(source, 2_000, MS(2_000)), (demux, 2_000, MS(4_000))]);
    }

    /// Demuxers count the bytes they get from the byte they are told, the buffers carry none.
    #[test]
    fn two_demuxers_of_one_file_are_told_the_byte_the_file_restarts_at() {
        let mut p = Pipeline::new();
        let (source, tee) = (p.add(El(&FILE)), p.add(El(&DEMUX)));
        link(&mut p, (source, 0), (tee, 0));
        let [early, late] = [0, 1].map(|pad| {
            let (demux, sink) = (p.add(El(&DEMUX)), p.add(El(&SINK)));
            link(&mut p, (tee, pad), (demux, 0));
            link(&mut p, (demux, 0), (sink, 0));
            demux
        });
        let mut index = gops(true);
        (index.entries[2].restart, index.entries[2].restart_ns) = (2_000, 2_000_000_000);
        p.publish_index(early, index);
        p.publish_index(late, gops(true));
        let (plan, targets) = planned(&p, MS(1_000), MS(4_500));
        assert_eq!(plan, seek(3_000, 4_000, 4_500));
        let byte = |el| targets.iter().find(|t| t.0 == el).map(|t| t.1);
        assert_eq!((byte(source), byte(early)), (Some(2_000), Some(2_000)));
        assert_eq!(byte(late), byte(source), "it gets the bytes from there on too");
    }

    #[test]
    fn a_keyframe_seek_tells_a_source_by_time_where_presentation_starts() {
        let mut p = Pipeline::new();
        let [_, demux, _] = chain(&mut p, &FILE);
        let [segments, _, _] = chain(&mut p, &NET);
        p.publish_index(demux, gops(true));
        serve(&p, segments, Addressed::Time, true);
        let mut s = super::Scratch::default();
        let plan = p.control().planned(&mut s, MS(1_000), MS(5_500), SeekMode::Keyframe);
        assert_eq!(plan, seek(3_000, 4_000, 4_000));
        let told = s.targets.iter().find(|t| t.0 == segments).map(|t| t.2);
        assert_eq!(told, Some(MS(4_000)), "from 4 s to 5.5 s it would play nothing");
    }

    /// A key seek shows the one picture, so the restart a track's lead or caption put ahead
    /// of the keyframe is not read.
    #[test]
    fn a_key_seek_restarts_at_the_keyframe_itself() {
        let mut p = Pipeline::new();
        let [source, demux, _] = chain(&mut p, &FILE);
        let mut index = gops(true);
        (index.entries[2].restart, index.entries[2].restart_ns) = (2_000, 2_000_000_000);
        p.publish_index(demux, index);
        let mut s = super::Scratch::default();
        let plan = p.control().planned(&mut s, MS(1_000), MS(4_500), SeekMode::Key);
        assert_eq!(plan, seek(3_000, 4_000, 4_000));
        assert_eq!(s.targets, [(super::ALL, 3_000, MS(4_000))]);
        let plan = p.control().planned(&mut s, MS(1_000), MS(4_500), SeekMode::Keyframe);
        assert_eq!(plan, seek(3_000, 4_000, 4_000));
        assert_eq!(s.targets, [(source, 2_000, MS(2_000)), (demux, 2_000, MS(4_000))]);
    }

    /// The restarts of a published index follow what is linked, so a link or an unlink made
    /// after it holds planning until the publisher publishes again or saw the change.
    #[test]
    fn a_link_after_the_index_holds_planning_until_the_publisher_sees_it() {
        let mut p = Pipeline::new();
        let [source, demux, _] = chain(&mut p, &FILE);
        serve(&p, source, Addressed::Byte, false);
        let other = p.add(El(&SINK));
        let id = p.link((demux, SrcPad(1)), (other, SinkPad(0))).expect("links");
        assert!(!p.counters_of(demux).indexing(), "no index to hold yet");
        p.publish_index(demux, gops(true));
        assert_eq!(planned(&p, MS(0), MS(5_000)).0, seek(3_000, 4_000, 5_000));
        p.unlink(id).expect("unlinks");
        assert!(p.counters_of(demux).indexing());
        assert_eq!(planned(&p, MS(0), MS(5_000)).0, SeekPlan::Deferred, "unlinked");
        p.publish_index(demux, gops(true));
        assert!(!p.counters_of(demux).indexing());
        assert_eq!(planned(&p, MS(0), MS(5_000)).0, seek(3_000, 4_000, 5_000), "published");
        p.link((demux, SrcPad(1)), (other, SinkPad(0))).expect("links");
        assert!(p.counters_of(demux).indexing(), "linked");
        p.publish_index(demux, gops(true));
        assert!(!p.counters_of(demux).indexing());
    }

    #[test]
    fn a_seek_before_the_index_is_held_and_sent_when_it_lands() {
        let mut p = Pipeline::new();
        let [_, demux, _] = chain(&mut p, &FILE);
        assert_eq!(p.control().duration(), None);
        // A head the element publishes before what it said is coming, as mkvdemux does.
        p.publish_index(
            demux,
            Index { file_len: Some(17_000), duration: MS(32_000), ..Index::default() },
        );
        p.counters_of(demux).set_indexing(true);
        assert_eq!(
            planned(&p, MS(0), MS(5_000)).0,
            SeekPlan::Deferred,
            "not on the head's estimate"
        );
        let run = p.step(Arc::new(MockClock::new())).expect("runs");
        let control = p.control();
        assert_eq!(control.seek(MS(5_000), SeekMode::Accurate), Ok(SeekPlan::Deferred));
        assert_eq!(control.pending(), Some((MS(5_000), SeekMode::Accurate)));
        assert_eq!(
            control.seek(MS(7_000), SeekMode::Keyframe),
            Ok(SeekPlan::Deferred),
            "a newer one replaces it"
        );
        assert_eq!(control.seek_gen(), 0);
        p.publish_index(demux, gops(true));
        assert_eq!((control.pending(), control.seek_gen()), (None, 1), "sent on the publication");
        assert_eq!(control.duration(), Some(MS(32_000)), "an index's");
        p.counters_of(demux).set_duration(40_000_000_000);
        assert_eq!(control.duration(), Some(MS(40_000)), "the stated one");
        control.stop();
        drop(run);
    }

    /// Idles and says an index is coming, as a demuxer does ahead of its head. Fails its start
    /// where asked to.
    struct Announces {
        desc: &'static ElementDesc,
        fails: bool,
    }

    impl Element for Announces {
        fn desc(&self) -> &'static ElementDesc {
            self.desc
        }

        fn preroll(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
            if self.desc.name == DEMUX.name {
                ctx.will_index();
            }
            Ok(())
        }

        fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
            match self.fails {
                true => Err(Error::element_failed(ctx.element(), std::fmt::Error)),
                false => Ok(()),
            }
        }

        fn process(&mut self, ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
            ctx.await_outside();
            Ok(Flow::Ok)
        }
    }

    fn announcing(p: &mut Pipeline, fails: bool) -> [ElementId; 3] {
        let [s, d, k] = [&FILE, &DEMUX, &SINK]
            .map(|desc| p.add(Announces { desc, fails: fails && desc.srcs.is_empty() }));
        link(p, (s, 0), (d, 0));
        link(p, (d, 0), (k, 0));
        p.preroll().expect("prerolls");
        [s, d, k]
    }

    fn change_through(p: &mut Pipeline, run: &mut crate::sched::Stepped) {
        for _ in 0..400 {
            run.service();
            for group in run.running().to_vec() {
                let _ = run.pass(group);
            }
            if !p.changing() {
                return;
            }
        }
        panic!("the change goes on");
    }

    #[test]
    fn a_held_seek_is_not_sent_to_what_took_the_place_of_its_source() {
        for how in [Leave::Cut, Leave::Drain] {
            let mut p = Pipeline::new();
            let old = announcing(&mut p, false);
            let mut run = p.step(Arc::new(MockClock::new())).expect("runs");
            let control = p.control();
            assert_eq!(control.seek(MS(5_000), SeekMode::Accurate), Ok(SeekPlan::Deferred));
            for el in old {
                p.remove(el, how).expect("leaves");
            }
            let [_, next, _] = announcing(&mut p, false);
            p.commit().expect("commits");
            change_through(&mut p, &mut run);
            assert_eq!(control.pending(), None, "{how:?}, once the change is settled");
            p.publish_index(next, gops(true));
            assert_eq!((control.pending(), control.seek_gen()), (None, 0), "{how:?}");
            assert!(matches!(
                control.seek(MS(5_000), SeekMode::Accurate),
                Ok(SeekPlan::Seek { .. })
            ));
            control.stop();
            drop(run);
        }
    }

    #[test]
    fn a_seek_held_for_a_change_that_fails_goes_with_it() {
        let mut p = Pipeline::new();
        let old = announcing(&mut p, false);
        let mut run = p.step(Arc::new(MockClock::new())).expect("runs");
        let control = p.control();
        for el in old {
            p.remove(el, Leave::Drain).expect("leaves");
        }
        announcing(&mut p, true);
        p.commit().expect("commits");
        assert_eq!(control.seek(MS(5_000), SeekMode::Accurate), Ok(SeekPlan::Deferred));
        change_through(&mut p, &mut run);
        assert!(p.failed_change().is_some());
        assert_eq!(control.pending(), None);
        p.publish_index(old[1], gops(true));
        assert_eq!(control.seek_gen(), 0, "not on the source that is back");
        control.stop();
        drop(run);
    }

    #[test]
    fn a_held_seek_outlives_a_change_beside_its_source_and_can_be_taken_back() {
        let mut p = Pipeline::new();
        let (first, second) = (announcing(&mut p, false), announcing(&mut p, false));
        let mut run = p.step(Arc::new(MockClock::new())).expect("runs");
        let control = p.control();
        assert_eq!(control.drop_held(), None);
        assert_eq!(control.seek(MS(5_000), SeekMode::Accurate), Ok(SeekPlan::Deferred));
        for el in first {
            p.remove(el, Leave::Cut).expect("leaves");
        }
        p.commit().expect("commits");
        change_through(&mut p, &mut run);
        assert_eq!(control.pending(), Some((MS(5_000), SeekMode::Accurate)), "one source is left");
        assert_eq!(control.drop_held(), Some((MS(5_000), SeekMode::Accurate)));
        p.publish_index(second[1], gops(true));
        assert_eq!((control.pending(), control.seek_gen()), (None, 0), "taken back");
        control.stop();
        drop(run);
    }

    /// The index of another file, its keyframes at the times of `gops` and at other bytes.
    fn other_gops() -> Index {
        let mut index = gops(true);
        index.entries.iter_mut().for_each(|entry| {
            (entry.byte, entry.restart) = (entry.byte + 500_000, entry.restart + 500_000)
        });
        index.file_len = Some(517_000);
        index
    }

    /// The byte the newest seek sends `el` to.
    fn told(p: &Pipeline, el: ElementId) -> Option<u64> {
        let control = p.control();
        control.target(el, control.seek_gen()).map(|target| target.to_byte)
    }

    fn take_out(p: &mut Pipeline, chain: [ElementId; 3], how: Leave) {
        chain.into_iter().for_each(|el| p.remove(el, how).expect("leaves"));
    }

    const TO: Timestamp = Timestamp(5_000_000_000);

    #[test]
    fn a_seek_in_an_edit_is_planned_on_the_chain_that_runs() {
        let mut p = Pipeline::new();
        let old = announcing(&mut p, false);
        p.publish_index(old[1], gops(true));
        let run = p.step(Arc::new(MockClock::new())).expect("runs");
        let control = p.control();
        let on_old = Ok(seek(3_000, 4_000, 5_000));
        assert_eq!(control.seek(TO, SeekMode::Accurate), on_old);
        take_out(&mut p, old, Leave::Drain);
        assert_eq!(control.seekable(), Seekable::Byte, "the old chain still runs");
        assert_eq!(control.seek(TO, SeekMode::Accurate), on_old, "the old one is out");
        let next = announcing(&mut p, false);
        p.publish_index(next[1], other_gops());
        assert_eq!(control.seek(TO, SeekMode::Accurate), on_old, "the new one is in");
        p.abandon();
        assert_eq!((control.seek_gen(), told(&p, old[0])), (3, Some(3_000)));
        assert_eq!(control.seek(TO, SeekMode::Accurate), on_old, "taken back");
        control.stop();
        drop(run);
    }

    #[test]
    fn a_held_seek_outlives_an_edit_that_is_abandoned() {
        let mut p = Pipeline::new();
        let old = announcing(&mut p, false);
        let run = p.step(Arc::new(MockClock::new())).expect("runs");
        let control = p.control();
        let held = Some((TO, SeekMode::Accurate));
        assert_eq!(control.seek(TO, SeekMode::Accurate), Ok(SeekPlan::Deferred));
        take_out(&mut p, old, Leave::Drain);
        control.retry_held();
        assert_eq!(control.pending(), held, "a pass in the edit");
        let next = announcing(&mut p, false);
        p.publish_index(next[1], other_gops());
        assert_eq!((control.pending(), control.seek_gen()), (held, 0), "the index of another");
        p.abandon();
        assert_eq!(control.pending(), held, "taken back");
        p.publish_index(old[1], gops(true));
        assert_eq!((control.pending(), told(&p, old[0])), (None, Some(3_000)));
        control.stop();
        drop(run);
    }

    #[test]
    fn a_held_seek_outlives_a_change_that_fails() {
        let mut p = Pipeline::new();
        let old = announcing(&mut p, false);
        let mut run = p.step(Arc::new(MockClock::new())).expect("runs");
        let control = p.control();
        assert_eq!(control.seek(TO, SeekMode::Accurate), Ok(SeekPlan::Deferred));
        take_out(&mut p, old, Leave::Drain);
        let next = announcing(&mut p, true);
        p.commit().expect("commits");
        p.publish_index(next[1], other_gops());
        assert_eq!(control.pending(), Some((TO, SeekMode::Accurate)), "its source may be back");
        change_through(&mut p, &mut run);
        assert!(p.failed_change().is_some());
        assert_eq!((control.pending(), control.seek_gen()), (Some((TO, SeekMode::Accurate)), 0));
        p.publish_index(old[1], gops(true));
        assert_eq!((control.pending(), told(&p, old[0])), (None, Some(3_000)));
        control.stop();
        drop(run);
    }

    /// A seek behind the commit is for the new chain. The old one runs until the splice, and is
    /// back where the change fails.
    #[test]
    fn a_seek_of_a_change_in_flight_sends_the_old_source_to_no_byte_of_the_new() {
        let mut p = Pipeline::new();
        let old = announcing(&mut p, false);
        p.publish_index(old[1], gops(true));
        let mut run = p.step(Arc::new(MockClock::new())).expect("runs");
        let control = p.control();
        take_out(&mut p, old, Leave::Drain);
        let next = announcing(&mut p, true);
        p.commit().expect("commits");
        p.publish_index(next[1], other_gops());
        assert_eq!(control.seek(TO, SeekMode::Accurate), Ok(seek(503_000, 4_000, 5_000)));
        assert_eq!(next.map(|el| told(&p, el)), [Some(503_000); 3]);
        assert_eq!(old.map(|el| told(&p, el)), [Some(0); 3], "from its start");
        change_through(&mut p, &mut run);
        assert!(p.failed_change().is_some());
        assert_eq!(old.map(|el| told(&p, el)), [Some(0); 3]);
        assert_eq!(control.seek(TO, SeekMode::Accurate), Ok(seek(3_000, 4_000, 5_000)));
        assert_eq!(old.map(|el| told(&p, el)), [Some(3_000); 3], "back on its own index");
        control.stop();
        drop(run);
    }

    #[test]
    fn a_change_that_fails_under_an_edit_leaves_the_edit_unseen() {
        let mut p = Pipeline::new();
        let old = announcing(&mut p, false);
        p.publish_index(old[1], gops(true));
        let mut run = p.step(Arc::new(MockClock::new())).expect("runs");
        let control = p.control();
        announcing(&mut p, true);
        p.commit().expect("commits");
        take_out(&mut p, old, Leave::Drain);
        change_through(&mut p, &mut run);
        assert!(p.failed_change().is_some());
        let on_old = Ok(seek(3_000, 4_000, 5_000));
        assert_eq!(control.seek(TO, SeekMode::Accurate), on_old, "taken out by the edit alone");
        p.abandon();
        assert_eq!(control.seek(TO, SeekMode::Accurate), on_old);
        control.stop();
        drop(run);
    }

    /// Planned on the old chain and in the log ahead of the commit, or planned on the new one.
    #[cfg(not(loom))]
    #[test]
    fn a_commit_waits_for_a_seek_on_its_way_to_the_log() {
        let mut p = Pipeline::new();
        let old = announcing(&mut p, false);
        p.publish_index(old[1], gops(true));
        let run = p.step(Arc::new(MockClock::new())).expect("runs");
        let control = p.control();
        take_out(&mut p, old, Leave::Drain);
        let next = announcing(&mut p, false);
        p.publish_index(next[1], other_gops());
        let p = Arc::new(std::sync::Mutex::new(p));
        let (editing, (tx, rx)) = (Arc::clone(&p), std::sync::mpsc::channel());
        crate::command::tests::at_next_seek(move || {
            let commit = move || editing.lock().expect("no panic").commit().map(drop);
            let committing = std::thread::spawn(commit);
            let started = std::time::Instant::now();
            while !committing.is_finished() && started.elapsed().as_millis() < 100 {
                std::thread::yield_now();
            }
            tx.send(committing).expect("the test waits");
        });
        assert_eq!(control.seek(TO, SeekMode::Accurate), Ok(seek(3_000, 4_000, 5_000)));
        rx.recv().expect("a commit").join().expect("no panic").expect("commits");
        let p = p.lock().expect("no panic");
        assert_eq!((told(&p, old[0]), told(&p, next[0])), (Some(3_000), Some(0)));
        control.stop();
        drop(run);
    }

    /// Plans a seek as it is dropped, which a revert does in its middle.
    struct Spy(Arc<crate::command::Control>, Arc<std::sync::Mutex<Vec<SeekPlan>>>);

    impl Element for Spy {
        fn desc(&self) -> &'static ElementDesc {
            &SINK
        }

        fn process(&mut self, _ctx: &mut Ctx, _inputs: Inputs<'_>) -> Result<Flow, Error> {
            Ok(Flow::Eos)
        }
    }

    impl Drop for Spy {
        fn drop(&mut self) {
            let plan = self.0.plan_from(Timestamp::NONE, TO, SeekMode::Accurate);
            self.1.lock().expect("no panic").push(plan);
        }
    }

    #[test]
    fn a_revert_shows_no_half_of_itself() {
        let (on_old, on_new) = (seek(3_000, 4_000, 5_000), seek(503_000, 4_000, 5_000));
        for commits in [false, true] {
            let mut p = Pipeline::new();
            let old = announcing(&mut p, false);
            p.publish_index(old[1], gops(true));
            let mut run = p.step(Arc::new(MockClock::new())).expect("runs");
            let (control, saw) = (p.control(), Arc::default());
            take_out(&mut p, old, Leave::Drain);
            p.add(Spy(Arc::clone(&control), Arc::clone(&saw)));
            let next = announcing(&mut p, commits);
            p.publish_index(next[1], other_gops());
            match commits {
                true => {
                    p.commit().expect("commits");
                    change_through(&mut p, &mut run);
                    assert!(p.failed_change().is_some());
                }
                false => p.abandon(),
            }
            let want = if commits { on_new } else { on_old };
            assert_eq!(*saw.lock().expect("no panic"), [want], "commits {commits}");
            assert_eq!(control.plan(TO, SeekMode::Accurate), on_old, "commits {commits}");
            control.stop();
            drop(run);
        }
    }

    fn pass_all(run: &mut crate::sched::Stepped) {
        for group in run.running().to_vec() {
            let _ = run.pass(group);
        }
    }

    /// Pad 1 is told of its link, pad 0 has one and shares it.
    #[test]
    fn a_link_holds_seeks_from_its_commit_until_the_publisher_saw_it() {
        for pad in [1, 0] {
            let mut p = Pipeline::new();
            let old = announcing(&mut p, false);
            p.publish_index(old[1], gops(true));
            let mut run = p.step(Arc::new(MockClock::new())).expect("runs");
            let control = p.control();
            let on_old = Ok(seek(3_000, 4_000, 5_000));
            let side = p.add(Announces { desc: &SINK, fails: false });
            link(&mut p, (old[1], pad), (side, 0));
            assert_eq!(control.seek(TO, SeekMode::Accurate), on_old, "pad {pad}, not committed");
            p.commit().expect("commits");
            assert_eq!(control.seek(TO, SeekMode::Accurate), Ok(SeekPlan::Deferred), "pad {pad}");
            change_through(&mut p, &mut run);
            pass_all(&mut run);
            assert_eq!((control.pending(), control.seek_gen()), (None, 2), "pad {pad}, sent");
            p.remove(side, Leave::Cut).expect("leaves");
            assert_eq!(control.seek(TO, SeekMode::Accurate), on_old, "pad {pad}, still linked");
            p.commit().expect("commits");
            assert_eq!(control.seek(TO, SeekMode::Accurate), Ok(SeekPlan::Deferred), "pad {pad}");
            change_through(&mut p, &mut run);
            pass_all(&mut run);
            assert_eq!((control.pending(), control.seek_gen()), (None, 4), "pad {pad}, unlinked");
            control.stop();
            drop(run);
        }
    }

    /// As a converter that is tried and does not fit, the publisher will see nothing of it.
    #[test]
    fn a_link_made_and_taken_in_one_edit_holds_no_seek() {
        let mut p = Pipeline::new();
        let old = announcing(&mut p, false);
        p.publish_index(old[1], gops(true));
        let mut run = p.step(Arc::new(MockClock::new())).expect("runs");
        let control = p.control();
        let tried = p.add(El(&SINK));
        link(&mut p, (old[1], 1), (tried, 0));
        p.remove(tried, Leave::Cut).expect("leaves");
        let beside = announcing(&mut p, false);
        p.publish_index(beside[1], gops(true));
        p.commit().expect("commits");
        change_through(&mut p, &mut run);
        pass_all(&mut run);
        assert_eq!(control.seek(TO, SeekMode::Accurate), Ok(seek(3_000, 4_000, 5_000)));
        control.stop();
        drop(run);
    }

    #[test]
    fn a_scoped_flush_in_an_edit_reaches_what_runs_below_it() {
        let mut p = Pipeline::new();
        let old = announcing(&mut p, false);
        let run = p.step(Arc::new(MockClock::new())).expect("runs");
        let control = p.control();
        take_out(&mut p, old, Leave::Drain);
        control.branch_flush(TO, &old[..1], &[]).expect("flushes");
        let scope = control.branch_scope_of(control.seek_gen()).expect("a scope");
        assert_eq!(scope.flush(), &old[1..]);
        control.stop();
        drop(run);
    }

    #[cfg(not(loom))]
    use crate::command::tests::parted;

    #[cfg(not(loom))]
    fn flushed(p: &Pipeline, from: ElementId) -> Vec<ElementId> {
        let control = p.control();
        control.branch_flush(TO, &[], &[from]).expect("flushes");
        control.branch_scope_of(control.seek_gen()).expect("a scope").flush().to_vec()
    }

    #[cfg(not(loom))]
    #[test]
    fn a_scoped_flush_reaches_the_chain_a_change_takes_out_until_it_is_gone() {
        for fails in [false, true] {
            let mut p = Pipeline::new();
            let old = announcing(&mut p, false);
            let mut run = p.step(Arc::new(MockClock::new())).expect("runs");
            take_out(&mut p, old, Leave::Drain);
            let next = announcing(&mut p, fails);
            p.commit().expect("commits");
            assert_eq!(flushed(&p, old[0]), old, "fails {fails}, in flight");
            assert_eq!(flushed(&p, next[0]), next, "fails {fails}");
            while p.changing() {
                run.service();
                pass_all(&mut run);
            }
            assert_eq!(p.failed_change().is_some(), fails);
            (0..8).for_each(|_| pass_all(&mut run));
            let left = if fails { &old[..] } else { &old[..1] };
            assert_eq!(flushed(&p, old[0]), left, "fails {fails}, over");
            assert_eq!(parted(&p.control()), if fails { 0 } else { 2 }, "kept to the next change");
            p.control().stop();
            drop(run);
        }
    }

    #[cfg(not(loom))]
    #[test]
    fn the_links_of_chains_that_left_do_not_pile_up() {
        let mut p = Pipeline::new();
        let mut now = announcing(&mut p, false);
        let mut run = p.step(Arc::new(MockClock::new())).expect("runs");
        for _ in 0..8 {
            take_out(&mut p, now, Leave::Drain);
            now = announcing(&mut p, false);
            p.commit().expect("commits");
            assert_eq!(parted(&p.control()), 2, "those of this change");
            change_through(&mut p, &mut run);
            (0..8).for_each(|_| pass_all(&mut run));
        }
        p.control().stop();
        drop(run);
    }

    /// In the log ahead of the commit, so what joins starts behind the flush.
    #[cfg(not(loom))]
    #[test]
    fn a_commit_waits_for_a_scoped_flush_on_its_way_to_the_log() {
        let mut p = Pipeline::new();
        let old = announcing(&mut p, false);
        let run = p.step(Arc::new(MockClock::new())).expect("runs");
        let control = p.control();
        take_out(&mut p, old, Leave::Drain);
        announcing(&mut p, false);
        let (tx, rx) = std::sync::mpsc::channel();
        crate::command::tests::at_next_seek(move || {
            let committing = std::thread::spawn(move || p.commit().map(|_| p));
            let started = std::time::Instant::now();
            while !committing.is_finished() && started.elapsed().as_millis() < 100 {
                std::thread::yield_now();
            }
            tx.send((committing.is_finished(), committing)).expect("the test waits");
        });
        control.branch_flush(TO, &[], &old[..1]).expect("flushes");
        let (overtook, committing) = rx.recv().expect("a commit");
        let p = committing.join().expect("no panic").expect("commits");
        assert!(!overtook, "the scope does not know what the commit joined");
        control.stop();
        drop((run, p));
    }

    /// An edit no commit took is part of the next run, so it is planned on once this one ended.
    #[test]
    fn the_end_of_a_run_leaves_what_is_built_to_plan_on() {
        let mut p = Pipeline::new();
        let old = chain(&mut p, &FILE);
        p.publish_index(old[1], gops(true));
        let mut edited = false;
        p.set_driver_hook(move |p| {
            if !std::mem::replace(&mut edited, true) {
                take_out(p, old, Leave::Drain);
                let [_, next, _] = chain(p, &FILE);
                p.publish_index(next, other_gops());
            }
        });
        p.run().expect("runs");
        assert_eq!(planned(&p, MS(0), TO).0, seek(503_000, 4_000, 5_000));
    }

    #[test]
    fn a_held_seek_is_planned_again_from_the_position_its_request_gave() {
        // The clock reads inside the group being presented, so the pipeline's position would skip.
        let held = |p: &mut Pipeline| {
            let [_, demux, _] = chain(p, &FILE);
            p.publish_index(
                demux,
                Index { file_len: Some(17_000), duration: MS(32_000), ..Index::default() },
            );
            p.counters_of(demux).set_indexing(true);
            let clock = Arc::new(MockClock::new());
            let run = p.step(Arc::clone(&clock) as Arc<dyn crate::clock::Clock>).expect("runs");
            clock.advance(MS(4_100));
            assert_eq!(p.control().position(), MS(4_100));
            (demux, run)
        };
        let land = |p: &Pipeline, demux: ElementId| {
            out(p, demux, 0, MS(6_000));
            p.publish_index(demux, gops(true));
        };

        let mut p = Pipeline::new();
        let (demux, run) = held(&mut p);
        let control = p.control();
        assert_eq!(
            control.seek_from(Timestamp::NONE, MS(5_000), SeekMode::Accurate),
            Ok(SeekPlan::Deferred)
        );
        land(&p, demux);
        assert_eq!(
            (control.pending(), control.seek_gen()),
            (None, 1),
            "no position never skips, a seek was sent"
        );
        control.stop();
        drop(run);

        let mut p = Pipeline::new();
        let (demux, run) = held(&mut p);
        let control = p.control();
        assert_eq!(control.seek(MS(5_000), SeekMode::Accurate), Ok(SeekPlan::Deferred));
        land(&p, demux);
        assert_eq!(
            (control.pending(), control.seek_gen()),
            (None, 0),
            "the pipeline's own position skips"
        );
        control.stop();
        drop(run);
    }

    #[test]
    fn a_head_without_entries_plans_on_the_estimate() {
        let mut p = Pipeline::new();
        let [_, demux, _] = chain(&mut p, &FILE);
        let head = Index { file_len: Some(17_000), duration: MS(32_000), ..Index::default() };
        p.publish_index(demux, head);
        let guess = SeekPlan::Seek { to_byte: 2_125, key: MS(4_000), to_time: MS(4_000) };
        assert_eq!(p.control().plan_from(MS(0), MS(4_000), SeekMode::Keyframe), guess);
        assert_eq!(p.control().duration(), Some(MS(32_000)));
    }

    #[test]
    fn a_sink_fed_by_no_index_leaves_the_graph_unseekable() {
        let mut p = Pipeline::new();
        chain(&mut p, &FILE);
        assert_eq!(p.control().seekable(), Seekable::No);
        assert_eq!(planned(&p, MS(1_000), MS(5_000)).0, SeekPlan::Unseekable);
        let mut p = Pipeline::new();
        chain(&mut p, &NET);
        assert_eq!(p.control().seekable(), Seekable::No);
        assert_eq!(planned(&p, MS(1_000), MS(5_000)).0, SeekPlan::Unseekable);
    }

    #[test]
    fn a_source_that_cannot_restart_refuses_a_seek_another_path_needs() {
        let mut p = Pipeline::new();
        let [source, demux, _] = chain(&mut p, &NET);
        let [_, side, _] = chain(&mut p, &FILE);
        serve(&p, source, Addressed::No, true);
        p.publish_index(demux, gops(true));
        p.publish_index(side, gops(true));
        out(&p, demux, 0, MS(6_000));
        out(&p, side, 0, MS(6_000));
        assert_eq!(
            planned(&p, MS(4_100), MS(5_000)).0,
            SeekPlan::Skip { to_time: MS(5_000) },
            "both skip"
        );
        p.counters_of(side).forget_pts_out();
        out(&p, side, 0, MS(1_000));
        assert_eq!(
            planned(&p, MS(4_100), MS(5_000)),
            (SeekPlan::Unseekable, vec![]),
            "no byte for a source that cannot go back"
        );
        p.counters_of(demux).forget_pts_out();
        assert_eq!(
            planned(&p, MS(4_100), MS(5_000)),
            (SeekPlan::Unseekable, vec![]),
            "a source that cannot go back"
        );
    }

    #[test]
    fn a_seek_is_held_only_within_a_run_and_a_new_run_drops_the_last_hold() {
        let mut p = Pipeline::new();
        let [_, demux, _] = chain(&mut p, &FILE);
        p.counters_of(demux).set_indexing(true);
        let control = p.control();
        assert_eq!(
            control.seek(MS(5_000), SeekMode::Accurate),
            Err(crate::command::CommandError::NotRunning)
        );
        assert_eq!(control.pending(), None, "nothing held before the run");
        let run = p.step(Arc::new(MockClock::new())).expect("runs");
        assert_eq!(control.seek(MS(5_000), SeekMode::Accurate), Ok(SeekPlan::Deferred));
        drop(run.finish());
        assert_eq!(
            control.pending(),
            Some((MS(5_000), SeekMode::Accurate)),
            "the run ended with it held"
        );
        let station = Arc::new(crate::station::Station::new());
        control.begin_run(Arc::new(MockClock::new()), vec![station], &[true], false);
        assert_eq!(control.pending(), None, "not the new run's");
    }
}
