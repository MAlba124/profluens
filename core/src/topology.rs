// One allocation per change, at the commit. No pass allocates here.
#![allow(clippy::disallowed_methods)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::bus::{BusMessage, BusSender};
use crate::command::{Command, CommandError, Control, Cursor};
use crate::ctx::{PadOffers, PeerMenu, SeekTarget};
use crate::error::{Error, TopologyError};
use crate::feedback::Upstream;
use crate::format::FixedFormat;
use crate::id::{ElementId, LinkId, SinkPad, SrcPad};
use crate::pipeline::Pipeline;
use crate::sched::{DownLink, GroupSetup, UpLink};
use crate::station::Station;
use crate::time::{Rate, Timestamp};

/// How a removed branch goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Leave {
    /// Process what the branch holds, end every element's stream in order, then stop.
    Drain,
    /// Stop at the next safe point and present nothing more.
    Cut,
}

pub(crate) struct Part {
    pub(crate) head: ElementId,
    pub(crate) down_add: Vec<DownLink>,
    pub(crate) up_add: Vec<UpLink>,
    pub(crate) down_cut: Vec<LinkId>,
    pub(crate) up_cut: Vec<SinkPad>,
    pub(crate) handover: Vec<SinkPad>,
    pub(crate) edits: Vec<(ElementId, PadEdit)>,
    pub(crate) leave: Option<Leave>,
    pub(crate) undo: bool,
    pub(crate) seek_gen: u64,
}

impl Part {
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn new(head: ElementId, seek_gen: u64) -> Part {
        let (down_add, up_add, down_cut, up_cut) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (handover, edits) = (Vec::new(), Vec::new());
        Part {
            head,
            down_add,
            up_add,
            down_cut,
            up_cut,
            handover,
            edits,
            leave: None,
            undo: false,
            seek_gen,
        }
    }
}

pub(crate) enum PadEdit {
    Pads(usize, usize),
    SinkKin(Vec<u32>),
    StreamPad(u32, SrcPad),
    SrcFormat(SrcPad, FixedFormat),
    /// The menus of the pads a src pad feeds once the change is made.
    SrcPeers(SrcPad, Vec<PeerMenu>),
    SinkFormat(SinkPad, FixedFormat),
    SinkOffers(PadOffers),
    Latency(Timestamp),
    /// The target rides along, a seek still unapplied keeps its own.
    Restart(SeekTarget),
}

pub(crate) struct Join {
    pub(crate) to_time: Timestamp,
    pub(crate) paused: bool,
    pub(crate) rate: Rate,
    pub(crate) joining: Arc<Joining>,
}

pub(crate) struct Joining {
    started: AtomicU32,
    /// The splice is on its way into the log, so a failing group fails the run.
    spliced: AtomicBool,
    failed: Mutex<Option<Error>>,
}

impl Joining {
    pub(crate) fn new() -> Arc<Joining> {
        let (started, spliced) = (AtomicU32::new(0), AtomicBool::new(false));
        Arc::new(Joining { started, spliced, failed: Mutex::new(None) })
    }

    pub(crate) fn started(&self) {
        self.started.fetch_add(1, Ordering::AcqRel);
    }

    /// A group of the change failed. True when the change rolls back instead of the run failing.
    pub(crate) fn fail(&self, error: &Error) -> bool {
        let mut failed = relock(&self.failed);
        let takes = !self.spliced.load(Ordering::Acquire);
        if takes && failed.is_none() {
            *failed = Some(error.clone());
        }
        takes
    }
}

/// An edit for the thread that is in `run()`, given the refusal where it was not queued.
pub(crate) type Edit = Box<dyn FnOnce(Result<&mut Pipeline, CommandError>) + Send>;

pub(crate) struct Flight {
    pub(crate) change: u32,
    pub(crate) attach: Option<u32>,
    pub(crate) splice: u32,
    pub(crate) groups: u32,
    pub(crate) cursors: Vec<Arc<Cursor>>,
    pub(crate) joining: Arc<Joining>,
    pub(crate) wait: Vec<(ElementId, SinkPad)>,
    pub(crate) rollback: Vec<Part>,
}

#[derive(Default)]
struct Staging {
    next: u32,
    steps: Vec<(u32, Vec<Part>)>,
    outbox: VecDeque<u32>,
    last_splice_seq: Option<u64>,
    setups: Vec<GroupSetup>,
    flight: Option<Flight>,
    ended: Option<(u32, Result<(), Error>)>,
    edits: VecDeque<Edit>,
    serving: bool,
    runner: Option<std::thread::ThreadId>,
    exited: Vec<std::thread::ThreadId>,
    gone: Vec<ElementId>,
    /// A run served and ended, so an edit comes too late rather than too early.
    over: bool,
}

/// What a locked step lets go, dropped once the lock is released, as a drop may run element
/// code, and the peers signaled after, so one that wakes finds its ring closed.
#[derive(Default)]
struct Spill {
    parts: Vec<Part>,
    peers: Vec<Arc<Station>>,
    flight: Option<Flight>,
    setups: Vec<GroupSetup>,
}

impl Spill {
    fn release(self) {
        let Spill { parts, peers, flight, setups } = self;
        drop((parts, flight, setups));
        peers.iter().for_each(|peer| peer.signal());
    }
}

pub(crate) struct Topology {
    // Down means nothing staged or in flight, so a driver pass takes no lock.
    busy: AtomicBool,
    inner: Mutex<Staging>,
    pub(crate) driver: Station,
}

fn relock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn cancelled(change: u32) -> Error {
    Error::Topology(TopologyError::Cancelled { change })
}

/// Spill a part no group will take, sealing each link it would have added.
fn spill_part(part: Part, spill: &mut Spill) {
    let downs = part.down_add.iter().map(|down| (&down.slot, &down.peer));
    for (slot, peer) in downs.chain(part.up_add.iter().map(|up| (&up.slot, &up.peer))) {
        slot.seal();
        slot.write(&Upstream::default(), part.seek_gen);
        spill.peers.push(Arc::clone(peer));
    }
    spill.parts.push(part);
}

/// Spill the parts whose group is gone.
fn drop_gone(parts: &mut Vec<Part>, gone: impl Fn(ElementId) -> bool, spill: &mut Spill) {
    let mut at = 0;
    while at < parts.len() {
        if !gone(parts[at].head) {
            at += 1;
            continue;
        }
        spill_part(parts.swap_remove(at), spill);
    }
}

impl Topology {
    pub(crate) fn new() -> Topology {
        let busy = AtomicBool::new(false);
        Topology { busy, inner: Mutex::new(Staging::default()), driver: Station::new() }
    }

    pub(crate) fn number(&self) -> u32 {
        let mut st = relock(&self.inner);
        st.next += 1;
        st.next
    }

    /// Stage a change and its new groups, posting `flight.attach` when the log has room.
    pub(crate) fn stage(
        &self,
        flight: Flight,
        mut steps: Vec<(u32, Vec<Part>)>,
        setups: Vec<GroupSetup>,
        heads: &[u32],
    ) {
        let mut spill = Spill::default();
        let mut st = relock(&self.inner);
        st.outbox.extend(flight.attach);
        let gone = &st.gone;
        for (_, parts) in &mut steps {
            drop_gone(parts, |head| gone.contains(&head), &mut spill);
        }
        st.gone.retain(|head| heads.binary_search(&head.0).is_ok());
        st.steps.extend(steps.into_iter().filter(|(_, parts)| !parts.is_empty()));
        st.setups.extend(setups);
        st.flight = Some(flight);
        self.busy.store(true, Ordering::Release);
        drop(st);
        spill.release();
        self.driver.signal();
    }

    pub(crate) fn take_part(&self, step: u32, head: ElementId) -> Option<Part> {
        let mut st = relock(&self.inner);
        let at = st.steps.iter().position(|(id, _)| *id == step)?;
        let parts = &mut st.steps[at].1;
        let part = parts.iter().position(|p| p.head == head).map(|i| parts.swap_remove(i));
        if parts.is_empty() {
            st.steps.swap_remove(at);
            self.driver.signal();
        }
        part
    }

    pub(crate) fn changing(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    pub(crate) fn forget(&self, head: ElementId) {
        let mut spill = Spill::default();
        let mut st = relock(&self.inner);
        for (_, parts) in st.steps.iter_mut() {
            drop_gone(parts, |other| other == head, &mut spill);
        }
        st.steps.retain(|(_, parts)| !parts.is_empty());
        st.gone.push(head);
        drop(st);
        spill.release();
        self.driver.signal();
    }

    // An empty Vec, which allocates nothing.
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn take_setups(&self) -> Vec<GroupSetup> {
        if !self.busy.load(Ordering::Acquire) {
            return Vec::new();
        }
        std::mem::take(&mut relock(&self.inner).setups)
    }

    pub(crate) fn gone_with<R>(&self, read: impl FnOnce(&[ElementId]) -> R) -> R {
        read(&relock(&self.inner).gone)
    }

    pub(crate) fn in_flight(&self) -> bool {
        relock(&self.inner).flight.is_some()
    }

    pub(crate) fn splice_applied(&self, control: &Control) -> bool {
        let st = relock(&self.inner);
        st.outbox.is_empty() && st.last_splice_seq.is_none_or(|seq| control.applied_by_all(seq))
    }

    pub(crate) fn take_ended(&self, change: u32) -> Option<Result<(), Error>> {
        relock(&self.inner).ended.take_if(|(ended, _)| *ended == change).map(|(_, how)| how)
    }

    pub(crate) fn cancel(&self) -> Option<u32> {
        let st = relock(&self.inner);
        let flight = st.flight.as_ref()?;
        flight.joining.fail(&cancelled(flight.change)).then_some(flight.change)
    }

    pub(crate) fn over(&self, bus: &BusSender) {
        let mut spill = Spill::default();
        let mut st = relock(&self.inner);
        // No group is left to post to or take a part, so nothing staged waits any more.
        let steps = std::mem::take(&mut st.steps);
        for part in steps.into_iter().flat_map(|(_, parts)| parts) {
            spill_part(part, &mut spill);
        }
        (spill.setups, spill.flight) = (std::mem::take(&mut st.setups), st.flight.take());
        st.outbox.clear();
        st.gone.clear();
        self.busy.store(false, Ordering::Release);
        let error = spill.flight.as_ref().map(|flight| (flight.change, cancelled(flight.change)));
        if let Some((change, error)) = &error {
            st.ended = Some((*change, Err(error.clone())));
        }
        drop(st);
        spill.release();
        // After the lock, as a post rings the bus owner's bell.
        if let Some((change, error)) = error {
            bus.send(BusMessage::ChangeFailed { change, error });
        }
    }

    /// Move the change in flight forward without waiting. Both drivers call it between passes.
    pub(crate) fn advance(&self, control: &Control, bus: &BusSender) {
        if !self.busy.load(Ordering::Acquire) {
            return;
        }
        let mut st = relock(&self.inner);
        Self::post(&mut st, control);
        let idle = st.flight.is_none()
            && st.outbox.is_empty()
            && st.setups.is_empty()
            && st.steps.is_empty();
        self.busy.store(!idle, Ordering::Release);
        if idle {
            drop(st);
            return control.signal_all();
        }
        let mut spill = Spill::default();
        let told = Self::fly(&mut st, control, &mut spill);
        drop(st);
        spill.release();
        let Some(told) = told else {
            return;
        };
        // After the lock, as a post rings the bus owner's bell, and before the splice is posted.
        bus.send(told);
        Self::post(&mut relock(&self.inner), control);
    }

    /// The locked half of `advance`, giving what to tell the bus once the lock is released.
    fn fly(st: &mut Staging, control: &Control, spill: &mut Spill) -> Option<BusMessage> {
        let mut flight = st.flight.take()?;
        if control.over_but(&flight.cursors) {
            flight.joining.fail(&cancelled(flight.change));
        }
        let failed = relock(&flight.joining.failed).take();
        if let Some(error) = failed {
            // The splice and an attach the log had no room for are never posted, so no group
            // takes their parts.
            let ours = |id: &u32| *id == flight.splice || Some(*id) == flight.attach;
            let attach = flight.attach.filter(|attach| st.outbox.contains(attach));
            let unposted = |id: &u32| *id == flight.splice || Some(*id) == attach;
            st.outbox.retain(|id| !ours(id));
            let left = st.steps.extract_if(.., |(id, _)| unposted(id));
            left.flat_map(|(_, parts)| parts).for_each(|part| spill_part(part, spill));
            st.next += 1;
            let step = st.next;
            let mut rollback = std::mem::take(&mut flight.rollback);
            spill.parts.extend(rollback.extract_if(.., |part| st.gone.contains(&part.head)));
            if !rollback.is_empty() {
                st.steps.push((step, rollback));
                st.outbox.push_back(step);
            }
            st.ended = Some((flight.change, Err(error.clone())));
            let change = flight.change;
            spill.flight = Some(flight);
            return Some(BusMessage::ChangeFailed { change, error });
        }
        let attached = flight.attach.is_none_or(|a| !st.outbox.contains(&a));
        let started = flight.joining.started.load(Ordering::Acquire) >= flight.groups;
        let ready = |(head, pad): &(ElementId, SinkPad)| {
            let parts = st.steps.iter().find(|(id, _)| *id == flight.splice).map(|(_, p)| p);
            let part = parts.and_then(|p| p.iter().find(|p| p.head == *head));
            part.is_none_or(|p| p.up_add.iter().all(|u| u.pad != *pad || !u.data.is_empty()))
        };
        if !(attached && started && flight.wait.iter().all(ready)) || control.is_stopped() {
            st.flight = Some(flight);
            return None;
        }
        flight.joining.spliced.store(true, Ordering::Release);
        // Pairs with `fail` reading `spliced`, so a failure in between rolls back next call.
        if relock(&flight.joining.failed).is_some() {
            flight.joining.spliced.store(false, Ordering::Release);
            st.flight = Some(flight);
            return None;
        }
        st.outbox.push_back(flight.splice);
        st.ended = Some((flight.change, Ok(())));
        let change = flight.change;
        spill.flight = Some(flight);
        Some(BusMessage::Changed { change })
    }

    fn post(st: &mut Staging, control: &Control) {
        while let Some(step) = st.outbox.front().copied() {
            match control.append_with(Command::Splice { step }, &[]) {
                Err(CommandError::Full) => return,
                Ok(seq) => {
                    st.last_splice_seq = Some(seq);
                    st.outbox.pop_front();
                }
                Err(_) => {
                    st.outbox.pop_front();
                }
            }
        }
    }

    pub(crate) fn serve(&self, on: bool) {
        let mut st = relock(&self.inner);
        (st.serving, st.over) = (on, false);
        st.runner = on.then(|| std::thread::current().id());
        if on {
            return;
        }
        let (next, ended) = (st.next, st.ended.take());
        let fresh = Staging { next, ended, over: true, ..Staging::default() };
        let mut left = std::mem::replace(&mut *st, fresh);
        self.busy.store(false, Ordering::Release);
        drop(st);
        // In queue order after the lock, so a callback that queues again is refused at once and
        // a staged group's drop runs no element code under it.
        left.edits.drain(..).for_each(|edit| edit(Err(CommandError::Finished)));
        drop(left);
    }

    pub(crate) fn push_edit(&self, edit: Edit) -> Result<(), (CommandError, Edit)> {
        let mut st = relock(&self.inner);
        if !st.serving {
            let late = if st.over { CommandError::Finished } else { CommandError::NotRunning };
            return Err((late, edit));
        }
        // The run thread executes the edits, so one made from it would wait on itself.
        if st.runner == Some(std::thread::current().id()) {
            return Err((CommandError::OnRunThread, edit));
        }
        st.edits.push_back(edit);
        drop(st);
        self.driver.signal();
        Ok(())
    }

    pub(crate) fn take_edit(&self) -> Option<Edit> {
        relock(&self.inner).edits.pop_front()
    }

    pub(crate) fn exited(&self) {
        relock(&self.inner).exited.push(std::thread::current().id());
        self.driver.signal();
    }

    pub(crate) fn take_exited(&self) -> Vec<std::thread::ThreadId> {
        std::mem::take(&mut relock(&self.inner).exited)
    }

    /// Whether the staging lock is held, by the caller when nothing else runs.
    #[cfg(test)]
    pub(crate) fn held(&self) -> bool {
        matches!(self.inner.try_lock(), Err(std::sync::TryLockError::WouldBlock))
    }
}
