//! A run whose every group rests on what only another group could end fails as `Stalled`, and
//! one that rests on a clock, IO, the app or a change in flight never does.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use profluens_core::batch::Inputs;
use profluens_core::buffer::Buffer;
use profluens_core::bus::BusMessage;
use profluens_core::clock::{Clock, MockClock};
use profluens_core::command::{Command, Control};
use profluens_core::ctx::Ctx;
use profluens_core::element::{
    Element, ElementDesc, Flow, InputPolicy, LatencyDesc, PadDesc, SchedHint,
};
use profluens_core::error::{Error, RestOn, Stall};
use profluens_core::event::Event;
use profluens_core::format::OfferDesc;
use profluens_core::id::{ElementId, SinkPad, SrcPad};
use profluens_core::io::{Completion, IoResult, Reactor, Submission, Waker};
use profluens_core::log::DebugSpec;
use profluens_core::pipeline::{Addressed, Pipeline, SeekMode, SeekPlan, Serves};
use profluens_core::sched::{BlockedOn, Outcome, Stepped};
use profluens_core::time::Timestamp;

static BYTES: [OfferDesc; 1] = [OfferDesc::any("bytes")];

const fn pad(name: &'static str) -> PadDesc {
    PadDesc { name, offers: &BYTES }
}

const fn desc(
    name: &'static str,
    sinks: &'static [PadDesc],
    srcs: &'static [PadDesc],
    io: bool,
) -> ElementDesc {
    ElementDesc {
        name,
        sinks,
        srcs,
        props: &[],
        sched: SchedHint::Active,
        inputs: if sinks.is_empty() { InputPolicy::None } else { InputPolicy::Single },
        latency: LatencyDesc::NONE,
        make_default: None,
        io,
        couplings: &[],
    }
}

static ONE_IN: [PadDesc; 1] = [pad("sink")];
static TWO_IN: [PadDesc; 2] = [pad("a"), pad("b")];
static ONE_OUT: [PadDesc; 1] = [pad("src")];
static TWO_OUT: [PadDesc; 2] = [pad("a"), pad("b")];

static SRC: ElementDesc = desc("stsrc", &[], &ONE_OUT, false);
static SRC_IO: ElementDesc = desc("stask", &[], &ONE_OUT, true);
static PAIR: ElementDesc = desc("stpair", &[], &TWO_OUT, false);
static FWD: ElementDesc = desc("stfwd", &ONE_IN, &ONE_OUT, false);
static SINK: ElementDesc = desc("stsink", &ONE_IN, &[], false);
static PICKY: ElementDesc = desc("stpicky", &TWO_IN, &[], false);

const IN: SinkPad = SinkPad(0);
const IN_B: SinkPad = SinkPad(1);
const OUT: SrcPad = SrcPad(0);
const OUT_B: SrcPad = SrcPad(1);
const STEP: Timestamp = Timestamp::from_millis(20);
const LOOK: Duration = Duration::from_millis(5);
/// Only a guard against a hang, the verdict is the error the run returns.
const HANG: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Role {
    /// `count` buffers a pass from its own pool, then the end.
    Emit {
        count: u64,
    },
    /// Holds one slot of its one-slot pool and asks for another.
    Clinger,
    /// 64 buffers on pad a, then 64 on pad b.
    Pair,
    /// Takes only what pad b brings.
    Picky,
    /// Keeps what comes until it has `want`, then lets all go. A flush lets go for good.
    Hoard {
        want: usize,
    },
    Take,
    /// Takes each buffer as it comes due on the clock.
    Paced,
    /// Puts out what the app pushed, a source that asks for nothing until then.
    Tap,
    /// Takes nothing until the app opens it, saying it rests on the outside unless `bare`.
    Gate {
        bare: bool,
    },
    /// Waits on one reactor op, then ends.
    Asker,
    /// Copies each input into a slot of its own pool, holding the end while it waits for one.
    Copier,
    /// Hands each buffer to the app's thread, saying it waits on the outside while any is out
    /// unless `bare`.
    Lend {
        bare: bool,
    },
    /// `Emit` of a source that says it will publish an index and never does.
    Indexing {
        count: u64,
    },
    /// `Emit` of a source addressed by time, which a seek of any mode restarts.
    Timed {
        count: u64,
    },
    /// Passes all it takes, and one picture a seek while the run is still, as a decoder does.
    Shower,
    /// A decoder's shape, its first `lend` pictures handed to the app's thread and the rest put
    /// out, saying it waits on the outside only while one is still out.
    Leaser {
        lend: u64,
    },
}

#[derive(Default)]
struct Shared {
    lent: AtomicU64,
    hand: Mutex<Option<Sender<Buffer>>>,
    pushed: AtomicU64,
    open: AtomicBool,
    closed: AtomicBool,
    taken: AtomicU64,
}

struct Node {
    role: Role,
    shared: Arc<Shared>,
    next: u64,
    held: Vec<Buffer>,
    pending: Option<Buffer>,
    asked: bool,
    done: bool,
    freed: bool,
}

impl Node {
    fn emit(&mut self, ctx: &mut Ctx, pad: SrcPad) -> bool {
        let Some(mut buf) = ctx.try_alloc() else {
            return false;
        };
        buf.memory.as_mut_full()[..8].copy_from_slice(&self.next.to_le_bytes());
        buf.memory.set_len(8);
        buf.pts = Timestamp(self.next * STEP.0);
        ctx.out(pad).push(buf);
        self.next += 1;
        true
    }

    fn take(&self, inputs: &mut Inputs<'_>) {
        while inputs.pop().is_some() {
            self.shared.taken.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn copy(&mut self, ctx: &mut Ctx, inputs: &mut Inputs<'_>) {
        loop {
            let Some(input) = self.pending.take().or_else(|| inputs.pop()) else {
                return;
            };
            let Some(mut out) = ctx.try_alloc() else {
                self.pending = Some(input);
                ctx.hold_end();
                return;
            };
            out.memory.set_len(0);
            out.pts = input.pts;
            ctx.out(OUT).push(out);
        }
    }

    fn lend(&mut self, ctx: &mut Ctx, inputs: &mut Inputs<'_>, bare: bool) {
        while let Some(buf) = inputs.pop() {
            self.shared.lent.fetch_add(1, Ordering::AcqRel);
            if let Some(hand) = self.shared.hand.lock().unwrap().as_ref() {
                let _ = hand.send(buf);
            }
        }
        if !bare && self.shared.lent.load(Ordering::Acquire) > 0 {
            ctx.await_outside();
        }
    }

    fn lease(&mut self, ctx: &mut Ctx, lend: u64) {
        let Some(buf) = ctx.try_alloc() else {
            if self.shared.lent.load(Ordering::Acquire) > 0 {
                ctx.await_outside();
            }
            return;
        };
        if self.next < lend {
            self.shared.lent.fetch_add(1, Ordering::AcqRel);
            if let Some(hand) = self.shared.hand.lock().unwrap().as_ref() {
                let _ = hand.send(buf);
            }
        } else {
            ctx.out(OUT).push(buf);
        }
        self.next += 1;
    }

    fn show(&mut self, ctx: &mut Ctx, inputs: &mut Inputs<'_>) {
        if !ctx.still() {
            while let Some(buf) = inputs.pop() {
                ctx.out(OUT).push(buf);
            }
            return;
        }
        if !self.done
            && let Some(buf) = inputs.pop()
        {
            self.done = true;
            ctx.out(OUT).push(buf);
        }
    }

    fn tap(&mut self, ctx: &mut Ctx) -> Flow {
        while self.next < self.shared.pushed.load(Ordering::Acquire) {
            if !self.emit(ctx, OUT) {
                return Flow::Ok;
            }
        }
        if self.shared.closed.load(Ordering::Acquire) { Flow::Eos } else { Flow::Ok }
    }

    fn ask(&mut self, ctx: &mut Ctx) -> Flow {
        if !self.asked {
            self.asked = true;
            ctx.io().timer(Duration::from_secs(3600), 0);
        }
        while ctx.io().next_completion().is_some() {
            self.done = true;
        }
        if self.done { Flow::Eos } else { Flow::Ok }
    }
}

impl Element for Node {
    fn desc(&self) -> &'static ElementDesc {
        match self.role {
            Role::Emit { .. }
            | Role::Clinger
            | Role::Tap
            | Role::Indexing { .. }
            | Role::Timed { .. }
            | Role::Leaser { .. } => &SRC,
            Role::Asker => &SRC_IO,
            Role::Pair => &PAIR,
            Role::Copier | Role::Shower => &FWD,
            Role::Picky => &PICKY,
            Role::Hoard { .. }
            | Role::Take
            | Role::Paced
            | Role::Gate { .. }
            | Role::Lend { .. } => &SINK,
        }
    }

    fn process(&mut self, ctx: &mut Ctx, mut inputs: Inputs<'_>) -> Result<Flow, Error> {
        match self.role {
            Role::Emit { count } | Role::Indexing { count } | Role::Timed { count }
                if self.next >= count =>
            {
                return Ok(Flow::Eos);
            }
            Role::Emit { .. } | Role::Indexing { .. } | Role::Timed { .. } => {
                self.emit(ctx, OUT);
            }
            Role::Clinger => {
                if self.held.is_empty()
                    && let Some(buf) = ctx.try_alloc()
                {
                    self.held.push(buf);
                }
                self.emit(ctx, OUT);
            }
            Role::Pair if self.next >= 128 => return Ok(Flow::Eos),
            Role::Pair => {
                self.emit(ctx, if self.next < 64 { OUT } else { OUT_B });
            }
            Role::Picky => {
                let mut batch = ctx.take_input_on(IN_B);
                while batch.pop_front().is_some() {
                    self.shared.taken.fetch_add(1, Ordering::Relaxed);
                }
                ctx.recycle_input(batch);
            }
            Role::Hoard { want } => {
                while let Some(buf) = inputs.pop() {
                    self.held.push(buf);
                }
                if self.freed || self.held.len() >= want {
                    self.shared.taken.fetch_add(self.held.len() as u64, Ordering::Relaxed);
                    self.held.clear();
                }
            }
            Role::Take => self.take(&mut inputs),
            Role::Paced => {
                while inputs.front().is_some_and(|front| ctx.due(front.pts)) {
                    inputs.pop();
                    self.shared.taken.fetch_add(1, Ordering::Relaxed);
                }
            }
            Role::Tap => return Ok(self.tap(ctx)),
            Role::Gate { .. } if self.shared.open.load(Ordering::Acquire) => self.take(&mut inputs),
            Role::Gate { bare } => {
                if !bare {
                    ctx.await_outside();
                }
            }
            Role::Asker => return Ok(self.ask(ctx)),
            Role::Copier => self.copy(ctx, &mut inputs),
            Role::Lend { bare } => self.lend(ctx, &mut inputs, bare),
            Role::Shower => self.show(ctx, &mut inputs),
            Role::Leaser { lend } => self.lease(ctx, lend),
        }
        Ok(Flow::Ok)
    }

    fn start(&mut self, ctx: &mut Ctx) -> Result<(), Error> {
        match self.role {
            Role::Indexing { .. } => ctx.will_index(),
            Role::Timed { .. } => ctx.publish_serves(Serves { by: Addressed::Time, remote: false }),
            _ => {}
        }
        Ok(())
    }

    fn event(&mut self, _ctx: &mut Ctx, event: &Event) -> Result<(), Error> {
        if matches!(event, Event::FlushStart) {
            self.held.clear();
            (self.freed, self.done) = (true, false);
        }
        Ok(())
    }

    fn stop(&mut self, _ctx: &mut Ctx) {
        self.held.clear();
        self.pending = None;
    }
}

struct Rig {
    p: Pipeline,
    clock: MockClock,
    shared: Arc<Shared>,
}

impl Rig {
    fn new() -> Rig {
        let clock = MockClock::starting_at(Timestamp::from_secs(5));
        let mut p = Pipeline::with(DebugSpec::default(), false, Arc::new(clock.clone()));
        p.set_pool(64, 64);
        p.set_stall_look(Some(LOOK));
        p.set_park_backstop(LOOK);
        Rig { p, clock, shared: Arc::default() }
    }

    fn add(&mut self, role: Role) -> ElementId {
        let shared = Arc::clone(&self.shared);
        let (held, pending) = (Vec::new(), None);
        let (next, asked, done, freed) = (0, false, false, false);
        self.p.add(Node { role, shared, next, held, pending, asked, done, freed })
    }

    fn chain(roles: &[Role]) -> (Rig, Vec<ElementId>) {
        let mut rig = Rig::new();
        let ids: Vec<ElementId> = roles.iter().map(|role| rig.add(*role)).collect();
        for link in ids.windows(2) {
            rig.p.link(link[0].src(OUT), link[1].sink(IN)).expect("link");
        }
        (rig, ids)
    }

    fn step(&mut self) -> Stepped {
        self.p.step(Arc::new(self.clock.clone())).expect("step")
    }

    fn taken(&self) -> u64 {
        self.shared.taken.load(Ordering::Relaxed)
    }
}

/// Passes ready groups until none is.
fn quiesce(run: &mut Stepped) {
    for _ in 0..1_000_000 {
        run.service();
        let Some(group) = run.running().iter().copied().find(|group| run.ready(*group)) else {
            return;
        };
        run.pass(group).expect("pass");
    }
    panic!("the run never came to rest");
}

/// Passes and jumps the clock to each deadline until the run ends, looking for a stall at every
/// rest. How many rests were looked at.
fn to_the_end(run: &mut Stepped, clock: &MockClock) -> u32 {
    let mut rests = 0;
    loop {
        quiesce(run);
        if run.running().is_empty() {
            return rests;
        }
        run.check_stall().expect("a rest with a deadline is no stall");
        rests += 1;
        let Some(to) = run.next_deadline() else {
            panic!("at rest with no deadline after {rests} rests");
        };
        clock.advance(Timestamp(to.0.saturating_sub(clock.now().0)));
    }
}

fn sorted(rows: &[Stall]) -> Vec<Stall> {
    let mut rows = rows.to_vec();
    rows.sort_by_key(|row| row.head.0);
    rows
}

fn stalled(error: Error) -> Vec<Stall> {
    match error {
        Error::Stalled(rows) => sorted(&rows),
        other => panic!("expected a stall, got {other}"),
    }
}

/// `run()` on its own thread, `act` on this one, then the run's result.
fn threaded(mut rig: Rig, act: impl FnOnce(&Rig, &Control)) -> (Rig, Result<(), Error>) {
    let (done, ended) = channel();
    let control = rig.p.control();
    let mut p = std::mem::replace(&mut rig.p, Pipeline::new());
    let runner = std::thread::spawn(move || {
        let result = p.run();
        let _ = done.send(());
        (p, result)
    });
    act(&rig, &control);
    match ended.recv_timeout(HANG) {
        Ok(()) => {}
        Err(RecvTimeoutError::Timeout) => panic!("the run hung"),
        Err(RecvTimeoutError::Disconnected) => {}
    }
    let (p, result) = runner.join().expect("the run thread");
    rig.p = p;
    (rig, result)
}

/// Whether the run has not ended within `looks` stall looks.
fn still_running(control: &Control, looks: u32) -> bool {
    for _ in 0..looks {
        if control.is_stopped() {
            return false;
        }
        std::thread::sleep(LOOK);
    }
    !control.is_stopped()
}

/// Advances the clock by a step at a time until the run is over.
fn play_out(rig: &Rig, control: &Control) {
    for _ in 0..100_000 {
        if control.is_stopped() {
            return;
        }
        rig.clock.advance(STEP);
        std::thread::sleep(Duration::from_micros(200));
    }
}

fn one_slot_clinger() -> (Rig, ElementId, ElementId) {
    let (mut rig, ids) = Rig::chain(&[Role::Clinger, Role::Take]);
    rig.p.set_element_pool(ids[0], 64, 1);
    (rig, ids[0], ids[1])
}

fn waiting_pair() -> (Rig, ElementId, ElementId) {
    let mut rig = Rig::new();
    let (pair, picky) = (rig.add(Role::Pair), rig.add(Role::Picky));
    rig.p.link(pair.src(OUT), picky.sink(IN)).expect("link a");
    rig.p.link(pair.src(OUT_B), picky.sink(IN_B)).expect("link b");
    rig.p.set_queue_capacity(picky, 1);
    (rig, pair, picky)
}

fn hoarded(count: u64) -> (Rig, ElementId, ElementId) {
    let (mut rig, ids) = Rig::chain(&[Role::Emit { count }, Role::Hoard { want: 5 }]);
    rig.p.set_element_pool(ids[0], 64, 4);
    (rig, ids[0], ids[1])
}

fn clinger_rows(src: ElementId, sink: ElementId) -> Vec<Stall> {
    sorted(&[
        Stall { head: src, on: RestOn::Pool { element: src } },
        Stall { head: sink, on: RestOn::Input },
    ])
}

fn pair_rows(pair: ElementId, picky: ElementId) -> Vec<Stall> {
    sorted(&[
        Stall { head: pair, on: RestOn::Ring { element: pair, pad: OUT } },
        Stall { head: picky, on: RestOn::Input },
    ])
}

fn hoard_rows(src: ElementId, hoard: ElementId) -> Vec<Stall> {
    sorted(&[
        Stall { head: src, on: RestOn::Pool { element: src } },
        Stall { head: hoard, on: RestOn::Input },
    ])
}

/// The stall `check_stall` names, which also fails the run and is posted at its finish.
fn stepped_stall(rig: &mut Rig) -> Vec<Stall> {
    let mut run = rig.step();
    quiesce(&mut run);
    assert!(run.next_deadline().is_none());
    let error = run.check_stall().expect_err("a stall");
    let rows = stalled(error);
    quiesce(&mut run);
    assert!(run.running().is_empty(), "the stall stopped every group");
    assert_eq!(stalled(run.finish().expect_err("the run failed")), rows);
    let on_bus: Vec<BusMessage> = std::iter::from_fn(|| rig.p.bus().try_recv()).collect();
    let posted = on_bus
        .iter()
        .any(|message| matches!(message, BusMessage::Error { error: Error::Stalled(_), .. }));
    assert!(posted, "the stall is posted on the bus");
    assert_eq!(rig.p.tap_handle().pool().outstanding, 0);
    rows
}

#[test]
fn an_element_holding_its_one_slot_and_asking_for_another_is_a_stall_stepped() {
    let (mut rig, src, sink) = one_slot_clinger();
    assert_eq!(stepped_stall(&mut rig), clinger_rows(src, sink));
}

#[test]
fn two_groups_waiting_on_each_other_are_a_stall_stepped() {
    let (mut rig, pair, picky) = waiting_pair();
    assert_eq!(stepped_stall(&mut rig), pair_rows(pair, picky));
}

#[test]
fn a_consumer_holding_every_slot_of_its_upstream_is_a_stall_stepped() {
    let (mut rig, src, hoard) = hoarded(1000);
    assert_eq!(stepped_stall(&mut rig), hoard_rows(src, hoard));
}

#[test]
fn an_element_holding_its_one_slot_and_asking_for_another_is_a_stall_threaded() {
    let (rig, src, sink) = one_slot_clinger();
    let (rig, result) = threaded(rig, |_, _| {});
    assert_eq!(stalled(result.expect_err("stalled")), clinger_rows(src, sink));
    assert_eq!(rig.p.tap_handle().pool().outstanding, 0);
}

#[test]
fn two_groups_waiting_on_each_other_are_a_stall_threaded() {
    let (rig, pair, picky) = waiting_pair();
    let (_, result) = threaded(rig, |_, _| {});
    assert_eq!(stalled(result.expect_err("stalled")), pair_rows(pair, picky));
}

#[test]
fn a_consumer_holding_every_slot_of_its_upstream_is_a_stall_threaded() {
    let (rig, src, hoard) = hoarded(1000);
    let (rig, result) = threaded(rig, |_, _| {});
    assert_eq!(stalled(result.expect_err("stalled")), hoard_rows(src, hoard));
    let on_bus: Vec<BusMessage> = std::iter::from_fn(|| rig.p.bus().try_recv()).collect();
    let posted = on_bus
        .iter()
        .any(|message| matches!(message, BusMessage::Error { error: Error::Stalled(_), .. }));
    assert!(posted, "the stall is posted on the bus");
}

#[test]
fn with_the_look_off_a_stall_waits_for_the_app() {
    let (mut rig, _, _) = hoarded(1000);
    rig.p.set_stall_look(None);
    let (_, result) = threaded(rig, |_, control| {
        assert!(still_running(control, 40), "nothing looks");
        control.stop();
    });
    result.expect("a stop is no failure");
}

#[test]
fn groups_resting_on_a_clock_deadline_are_no_stall() {
    let (mut rig, ids) = Rig::chain(&[Role::Emit { count: 40 }, Role::Paced]);
    rig.p.set_queue_capacity(ids[1], 1);
    let mut run = rig.step();
    let rests = to_the_end(&mut run, &rig.clock);
    assert!(rests >= 30, "{rests} rests on a deadline");
    run.finish().expect("finish");
    assert_eq!(rig.taken(), 40);
}

#[test]
fn groups_resting_on_a_clock_deadline_are_no_stall_threaded() {
    let (rig, _) = Rig::chain(&[Role::Emit { count: 40 }, Role::Paced]);
    let (rig, result) = threaded(rig, |rig, control| {
        assert!(still_running(control, 40), "a far deadline is no stall");
        play_out(rig, control);
    });
    result.expect("the run ends");
    assert_eq!(rig.taken(), 40);
}

/// Holds every op until the test lets them go and wakes the group.
struct HeldReactor {
    gate: Arc<IoGate>,
    flying: Vec<Submission>,
}

#[derive(Default)]
struct IoGate {
    open: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl IoGate {
    fn release(&self) {
        self.open.store(true, Ordering::Release);
        for _ in 0..60_000 {
            if let Some(waker) = self.waker.lock().unwrap().as_ref() {
                return waker.wake();
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("no op was ever submitted");
    }
}

impl Reactor for HeldReactor {
    fn submit(&mut self, subs: &mut Vec<Submission>, _names: &[u8]) {
        self.flying.append(subs);
    }

    fn run_once(&mut self, out: &mut Vec<(ElementId, Completion)>) {
        out.clear();
        if !self.gate.open.load(Ordering::Acquire) {
            return;
        }
        for sub in self.flying.drain(..) {
            let result = IoResult::Ok(0);
            let done = Completion { op: sub.op, user: sub.user, result, buf: sub.buf };
            out.push((sub.element, done));
        }
    }

    fn due_in(&self) -> Option<Duration> {
        None
    }

    fn is_idle(&self) -> bool {
        self.flying.is_empty()
    }

    fn set_waker(&mut self, waker: Waker) {
        *self.gate.waker.lock().unwrap() = Some(waker);
    }
}

fn asking() -> (Rig, Arc<IoGate>) {
    let (mut rig, _) = Rig::chain(&[Role::Asker, Role::Take]);
    let gate = Arc::new(IoGate::default());
    let held = Arc::clone(&gate);
    rig.p.set_reactor_factory(Arc::new(move || {
        let gate = Arc::clone(&held);
        Ok(Box::new(HeldReactor { gate, flying: Vec::new() }) as Box<dyn Reactor>)
    }));
    (rig, gate)
}

#[test]
fn io_in_flight_that_completes_late_is_no_stall() {
    let (mut rig, gate) = asking();
    let mut run = rig.step();
    for _ in 0..50 {
        quiesce(&mut run);
        assert_eq!(run.outcome(0), Some(Outcome::Blocked { on: BlockedOn::Io }));
        run.check_stall().expect("IO in flight is no stall");
        rig.clock.advance(Timestamp::from_secs(60));
    }
    gate.release();
    to_the_end(&mut run, &rig.clock);
    run.finish().expect("finish");
}

#[test]
fn io_in_flight_that_completes_late_is_no_stall_threaded() {
    let (rig, gate) = asking();
    let (_, result) = threaded(rig, |_, control| {
        assert!(still_running(control, 40), "IO in flight is no stall");
        gate.release();
    });
    result.expect("the run ends once the op lands");
}

#[test]
fn a_paused_run_is_no_stall_until_it_resumes() {
    let (mut rig, _) = Rig::chain(&[Role::Emit { count: 40 }, Role::Paced]);
    rig.p.start_paused(true);
    let mut run = rig.step();
    for _ in 0..50 {
        quiesce(&mut run);
        assert!(run.next_deadline().is_none(), "nothing is due while paused");
        run.check_stall().expect("a paused run is no stall");
    }
    run.control().resume();
    to_the_end(&mut run, &rig.clock);
    run.finish().expect("finish");
    assert_eq!(rig.taken(), 40);
}

#[test]
fn a_paused_run_is_no_stall_until_it_resumes_threaded() {
    let (mut rig, _) = Rig::chain(&[Role::Emit { count: 40 }, Role::Paced]);
    rig.p.start_paused(true);
    let (rig, result) = threaded(rig, |rig, control| {
        assert!(still_running(control, 40), "a paused run is no stall");
        control.resume();
        play_out(rig, control);
    });
    result.expect("the run ends");
    assert_eq!(rig.taken(), 40);
}

#[test]
fn a_source_waiting_on_the_app_is_no_stall() {
    let (mut rig, _) = Rig::chain(&[Role::Tap, Role::Take]);
    let mut run = rig.step();
    for _ in 0..50 {
        quiesce(&mut run);
        run.check_stall().expect("a source waiting on the app is no stall");
    }
    rig.shared.pushed.store(5, Ordering::Release);
    rig.shared.closed.store(true, Ordering::Release);
    run.control().wake();
    to_the_end(&mut run, &rig.clock);
    run.finish().expect("finish");
    assert_eq!(rig.taken(), 5);
}

#[test]
fn a_source_waiting_on_the_app_is_no_stall_threaded() {
    let (rig, _) = Rig::chain(&[Role::Tap, Role::Take]);
    let shared = Arc::clone(&rig.shared);
    let (rig, result) = threaded(rig, |_, control| {
        assert!(still_running(control, 40), "a source waiting on the app is no stall");
        shared.pushed.store(5, Ordering::Release);
        control.wake();
        assert!(still_running(control, 40), "and still none once it put that out");
        shared.closed.store(true, Ordering::Release);
        control.wake();
    });
    result.expect("the run ends");
    assert_eq!(rig.taken(), 5);
}

#[test]
fn a_sink_waiting_on_the_app_is_no_stall_once_it_says_so() {
    let (mut rig, _) = Rig::chain(&[Role::Emit { count: 3 }, Role::Gate { bare: false }]);
    let mut run = rig.step();
    for _ in 0..50 {
        quiesce(&mut run);
        run.check_stall().expect("a sink that waits on the app is no stall");
    }
    rig.shared.open.store(true, Ordering::Release);
    run.control().wake();
    to_the_end(&mut run, &rig.clock);
    run.finish().expect("finish");
    assert_eq!(rig.taken(), 3);
}

#[test]
fn a_sink_waiting_on_the_app_unsaid_is_a_stall() {
    let (mut rig, ids) = Rig::chain(&[Role::Emit { count: 3 }, Role::Gate { bare: true }]);
    let rows = stepped_stall(&mut rig);
    let input = |head| Stall { head, on: RestOn::Input };
    assert_eq!(rows, [input(ids[0]), input(ids[1])], "the element's word is the contract");
}

#[test]
fn a_sink_waiting_on_the_app_is_no_stall_once_it_says_so_threaded() {
    let (rig, _) = Rig::chain(&[Role::Emit { count: 3 }, Role::Gate { bare: false }]);
    let shared = Arc::clone(&rig.shared);
    let (rig, result) = threaded(rig, |_, control| {
        assert!(still_running(control, 40), "a sink that waits on the app is no stall");
        shared.open.store(true, Ordering::Release);
        control.wake();
    });
    result.expect("the run ends");
    assert_eq!(rig.taken(), 3);
}

#[test]
fn a_held_end_over_a_dry_pool_a_paced_sink_drains_is_no_stall() {
    let (mut rig, ids) = Rig::chain(&[Role::Emit { count: 30 }, Role::Copier, Role::Paced]);
    rig.p.set_element_pool(ids[1], 64, 2);
    let mut run = rig.step();
    let mut dry = 0;
    loop {
        quiesce(&mut run);
        if run.running().is_empty() {
            break;
        }
        let pool = Outcome::Blocked { on: BlockedOn::Pool { element: ids[1] } };
        dry += u32::from(run.outcome(1) == Some(pool));
        run.check_stall().expect("a dry pool a deadline refills is no stall");
        let to = run.next_deadline().expect("the sink's deadline");
        rig.clock.advance(Timestamp(to.0.saturating_sub(rig.clock.now().0)));
    }
    assert!(dry >= 10, "the copier rested on its pool {dry} times");
    run.finish().expect("finish");
    assert_eq!(rig.taken(), 30);
}

#[test]
fn a_seek_pending_on_a_stalled_shape_is_no_stall() {
    let (mut rig, _, hoard) = hoarded(50);
    let mut run = rig.step();
    quiesce(&mut run);
    assert!(run.next_deadline().is_none());
    let seek = Command::Seek { seek_gen: 0, to_time: Timestamp::ZERO };
    run.control().append(seek).expect("room in the log");
    run.check_stall().expect("a seek on its way is no stall");
    to_the_end(&mut run, &rig.clock);
    run.finish().expect("the seek let the hoard go");
    assert!(rig.taken() > 0, "{hoard:?} took what came after the seek");
}

#[test]
fn a_change_in_flight_is_no_stall() {
    let mut rig = Rig::new();
    let (src, picky) = (rig.add(Role::Emit { count: 1000 }), rig.add(Role::Picky));
    rig.p.link(src.src(OUT), picky.sink(IN)).expect("link a");
    rig.p.set_queue_capacity(picky, 1);
    let mut run = rig.step();
    quiesce(&mut run);
    // A source that joins and never puts out its first batch, which the change waits for.
    let late = rig.add(Role::Clinger);
    rig.p.set_element_pool(late, 64, 1);
    rig.p.link(late.src(OUT), picky.sink(IN_B)).expect("link b");
    rig.p.commit().expect("commit");
    for _ in 0..50 {
        quiesce(&mut run);
        assert!(rig.p.changing(), "the change waits for a batch that does not come");
        run.check_stall().expect("a change in flight is no stall");
    }
    run.control().append(Command::Stop).expect("room in the log");
    quiesce(&mut run);
    run.finish().expect("a stop is no failure");
}

#[test]
fn ordinary_backpressure_is_never_a_stall_however_the_threads_fall() {
    for round in 0..200u64 {
        let (mut rig, ids) = match round % 2 {
            0 => Rig::chain(&[Role::Emit { count: 600 }, Role::Copier, Role::Take]),
            _ => Rig::chain(&[Role::Emit { count: 600 }, Role::Hoard { want: 3 }]),
        };
        rig.p.set_stall_look(Some(Duration::from_micros(100)));
        rig.p.set_park_backstop(Duration::from_millis(1));
        // The copier's own pool, or the pool the hoard holds whole before it lets go.
        rig.p.set_element_pool(ids[1 - round as usize % 2], 64, 3);
        rig.p.set_queue_capacity(ids[1], 1);
        let (rig, result) = threaded(rig, |_, _| {});
        result.unwrap_or_else(|error| panic!("round {round}: {error}"));
        assert_eq!(rig.taken(), 600, "round {round}");
    }
}

/// The app's thread, holding each buffer lent to it for `hold` before it drops it.
fn holder(shared: &Arc<Shared>, hold: Duration) -> std::thread::JoinHandle<()> {
    let (hand, lent) = channel::<Buffer>();
    *shared.hand.lock().unwrap() = Some(hand);
    let shared = Arc::clone(shared);
    std::thread::spawn(move || {
        while let Ok(buf) = lent.recv() {
            std::thread::sleep(hold);
            drop(buf);
            shared.lent.fetch_sub(1, Ordering::AcqRel);
        }
    })
}

fn lending(bare: bool) -> (Rig, ElementId, ElementId) {
    let (mut rig, ids) = Rig::chain(&[Role::Emit { count: 4 }, Role::Lend { bare }]);
    rig.p.set_element_pool(ids[0], 64, 2);
    (rig, ids[0], ids[1])
}

#[test]
fn buffers_the_app_holds_on_its_thread_are_no_stall_when_said() {
    let (rig, _, _) = lending(false);
    let app = holder(&rig.shared, LOOK * 30);
    let (rig, result) = threaded(rig, |_, _| {});
    result.expect("slots held by the app come back");
    rig.shared.hand.lock().unwrap().take();
    app.join().expect("the app's thread");
    assert_eq!(rig.shared.lent.load(Ordering::Acquire), 0);
}

#[test]
fn buffers_the_app_holds_unsaid_are_a_stall() {
    let (rig, src, sink) = lending(true);
    let app = holder(&rig.shared, LOOK * 60);
    let (rig, result) = threaded(rig, |_, _| {});
    rig.shared.hand.lock().unwrap().take();
    app.join().expect("the app's thread");
    assert_eq!(
        stalled(result.expect_err("the contract is the element's word")),
        hoard_rows(src, sink)
    );
}

#[test]
fn a_run_still_after_a_key_seek_is_no_stall() {
    let (mut rig, _) = Rig::chain(&[Role::Timed { count: 10_000 }, Role::Shower, Role::Take]);
    rig.p.start_paused(true);
    let (rig, result) = threaded(rig, |_, control| {
        let seek = || control.seek(Timestamp::ZERO, SeekMode::Key);
        planned(|| matches!(seek(), Ok(SeekPlan::Seek { .. })));
        control.resume();
        assert!(still_running(control, 60), "a still picture waits on the app");
        control.stop();
    });
    result.expect("a stop is no failure");
    assert!(rig.taken() >= 1, "the still picture went out");
}

#[test]
fn a_held_seek_is_no_stall() {
    let (mut rig, ids) = Rig::chain(&[Role::Indexing { count: 1000 }, Role::Hoard { want: 5 }]);
    rig.p.set_element_pool(ids[0], 64, 4);
    rig.p.start_paused(true);
    let (_, result) = threaded(rig, |_, control| {
        let seek = || control.seek(Timestamp::from_secs(1), SeekMode::Accurate);
        planned(|| seek() == Ok(SeekPlan::Deferred));
        assert!(control.pending().is_some(), "held for the index");
        control.resume();
        assert!(still_running(control, 60), "a seek held for an index is no stall");
        control.stop();
    });
    result.expect("a stop is no failure");
}

#[test]
fn no_stall_before_every_group_ran_out_its_backstop() {
    let backstop = Duration::from_millis(600);
    let (mut rig, src, hoard) = hoarded(1000);
    rig.p.set_park_backstop(backstop);
    let tap = rig.p.tap_handle();
    let (_, result) = threaded(rig, |_, control| {
        // A park runs out its backstop no sooner, so no group has passed on it by now.
        assert!(still_running(control, 40), "looks alone are no evidence");
    });
    assert_eq!(stalled(result.expect_err("stalled")), hoard_rows(src, hoard));
    assert!(tap.scheduler().tick_expiries >= 2, "{:?}", tap.scheduler());
}

/// Tries `seek` until it plans what the test wants, once the sources said how they are read.
fn planned(seek: impl Fn() -> bool) {
    for _ in 0..10_000 {
        if seek() {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("the seek never planned as wanted");
}

#[test]
fn a_leaser_is_no_stall_while_the_app_holds_a_picture_and_one_once_all_came_back() {
    let (mut rig, ids) = Rig::chain(&[Role::Leaser { lend: 2 }, Role::Hoard { want: 1000 }]);
    rig.p.set_element_pool(ids[0], 64, 3);
    let app = holder(&rig.shared, LOOK * 60);
    let (rig, result) = threaded(rig, |_, control| {
        assert!(still_running(control, 40), "a picture out at the app is no stall");
    });
    assert_eq!(rig.shared.lent.load(Ordering::Acquire), 0, "the stall came once all were back");
    assert_eq!(stalled(result.expect_err("the pool is held inside")), hoard_rows(ids[0], ids[1]));
    rig.shared.hand.lock().unwrap().take();
    app.join().expect("the app's thread");
}
