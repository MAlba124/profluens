use super::*;
use std::mem::forget;

const CAP: u64 = COMMAND_LOG_CAP as u64;

fn any_command() -> Command {
    let (word, to_time): (u64, Timestamp) = (kani::any(), Timestamp(kani::any()));
    let id: u32 = kani::any();
    match kani::any::<u8>() {
        0 => Command::Seek { seek_gen: word, to_time },
        1 => Command::BranchFlush { seek_gen: word, to_time },
        2 => Command::SkipTo { to_time },
        3 => Command::SetRate { rate: Rate::unpack(word) },
        4 => Command::SetOffset { element: ElementId(id), by: word as i64 },
        5 => Command::Pause,
        6 => Command::Resume,
        7 => Command::Stop,
        _ => Command::Splice { step: id },
    }
}

/// Commands put in the log from any head on read back whole, each from its own slot.
#[kani::proof]
#[kani::unwind(5)]
fn a_command_reads_back_as_it_was_sent() {
    let log = CommandLog::<4>::new();
    let head: u64 = kani::any();
    // 2^64 commands are never sent.
    kani::assume(head < u64::MAX - 2);
    log.head.store(head, Ordering::Relaxed);
    let (first, second) = (any_command(), any_command());
    assert!(log.publish(first) == head && log.publish(second) == head + 1);
    assert!(log.head() == head + 2);
    assert!(log.read(head) == first && log.read(head + 1) == second);
    kani::cover!(matches!(first, Command::SetOffset { by: i64::MIN, .. }), "the least offset");
    kani::cover!(
        matches!(first, Command::Seek { .. }) && second == Command::Stop,
        "a seek, a stop"
    );
    kani::cover!(matches!(first, Command::SetRate { rate } if rate != Rate::ONE), "a rate");
    kani::cover!(matches!(first, Command::BranchFlush { .. }), "a branch flush");
    forget(log);
}

/// One command more on the pipeline's own log, from any head and with three groups anywhere in
/// it or retired. One unread command stands for them all. What holds after it is what was assumed
/// before it, so it holds for any number.
#[kani::proof]
#[kani::unwind(5)]
fn a_group_never_finds_an_unread_command_overwritten() {
    // As `new` makes it, without a loop for the solver to unroll.
    let slots = [const { [const { AtomicU64::new(0) }; 4] }; COMMAND_LOG_CAP];
    let log = CommandLog { head: AtomicU64::new(0), slots, room: Station::new() };
    let head: u64 = kani::any();
    // 2^64 commands are never sent.
    kani::assume(head < u64::MAX - CAP);
    log.head.store(head, Ordering::Relaxed);
    let applied: [u64; 3] = kani::any();
    kani::assume(applied.iter().all(|at| *at == RETIRED || (*at <= head && head - *at <= CAP)));
    let (group, unread): (usize, u64) = (kani::any(), kani::any());
    kani::assume(group < applied.len() && applied[group] != RETIRED);
    kani::assume(applied[group] <= unread && unread < head);
    let sent = Command::Splice { step: kani::any() };
    log.head.store(unread, Ordering::Relaxed);
    log.publish(sent);
    log.head.store(head, Ordering::Relaxed);
    let cursors = applied.map(|at| Arc::new(Cursor::new(at, true)));

    let room = log.has_room(&cursors);
    let behind = applied.iter().any(|at| *at != RETIRED && head - *at == CAP);
    assert!(room != behind, "refused exactly when a group is a whole log behind");
    if room {
        assert!(log.publish(Command::Pause) == head && log.read(head) == Command::Pause);
    }
    assert!(log.read(unread) == sent, "overwritten before every group read it");
    assert!(log.head() - applied[group] <= CAP);

    kani::cover!(room && unread + CAP == head + 1, "the oldest command kept");
    kani::cover!(!room && unread + CAP == head, "a full log");
    kani::cover!(room && applied.iter().filter(|at| **at == RETIRED).count() == 2, "one is left");
    forget((log, cursors));
}

/// With no group left to read it, before a run or after one, the log takes any command.
#[kani::proof]
#[kani::unwind(5)]
fn a_log_every_group_left_has_room() {
    let log = CommandLog::<4>::new();
    log.head.store(kani::any(), Ordering::Relaxed);
    let retired = [(); 2].map(|()| Arc::new(Cursor::new(RETIRED, true)));
    let groups: usize = kani::any();
    kani::assume(groups <= retired.len());
    assert!(log.has_room(&retired[..groups]));
    kani::cover!(groups == 0 && log.head() == u64::MAX, "no group joined");
    kani::cover!(groups == 2 && log.head() > 4, "each retired past a whole log");
    forget((log, retired));
}

/// Targets are only copied, a byte tells them apart as well as a word.
fn any_target() -> SeekTarget {
    let (to_byte, at): (u8, u8) = (kani::any(), kani::any());
    SeekTarget { to_byte: to_byte.into(), at: Timestamp(at.into()) }
}

/// What a seek is sent on top of: two of the three elements with a slot, the third gone or never
/// sought, each at any older seek or pinned, and the target for all.
struct Aims {
    own: Vec<(u32, (u64, SeekTarget))>,
    all: (u64, SeekTarget),
    seek_gen: u64,
    /// The element looked at and whether a join pinned it.
    element: u32,
    pinned: bool,
}

const KNOWN: u32 = 3;

fn any_aims() -> Aims {
    let before: u64 = kani::any();
    kani::assume(before < FOR_EVERY_SEEK - 1);
    let any_old = || {
        let of: u64 = kani::any();
        kani::assume(of <= before || of == FOR_EVERY_SEEK);
        // A pinned source starts over.
        (of, if of == FOR_EVERY_SEEK { START } else { any_target() })
    };
    let olds = [any_old(), any_old()];
    let without = any_element();
    let ids = [u32::from(without == 0), if without == 2 { 1 } else { 2 }];
    let mut own = Vec::with_capacity(KNOWN as usize);
    own.push((ids[0], olds[0]));
    own.push((ids[1], olds[1]));
    let all = (kani::any(), any_target());
    kani::assume(all.0 <= before);
    let element = any_element();
    let pinned = (0..2).any(|at| ids[at] == element && olds[at].0 == FOR_EVERY_SEEK);
    Aims { own, all, seek_gen: before + 1, element, pinned }
}

fn any_element() -> u32 {
    let id: u32 = kani::any();
    kani::assume(id < KNOWN);
    id
}

#[kani::proof]
#[kani::unwind(5)]
fn a_seek_of_one_element_moves_it_alone() {
    let Aims { mut own, mut all, seek_gen, element, pinned } = any_aims();
    let (named, one) = (any_element(), any_target());
    let made = own.len();
    aim(&mut own, &mut all, seek_gen, &[(ElementId(named), one.to_byte, one.at)]);
    let got = aimed(&own, all, Some(element), seek_gen);
    // A source that joined and no seek named yet starts over with each.
    let want = if named == element { Some(one) } else { pinned.then_some(START) };
    assert!(got == want);
    kani::cover!(named == element && own.len() > made, "a slot of its own made");
    kani::cover!(named != element && pinned, "a pin stays");
    kani::cover!(want.is_none(), "no target");
}

#[kani::proof]
#[kani::unwind(5)]
fn a_seek_of_every_element_moves_each_and_yields_to_one_it_names() {
    let Aims { mut own, mut all, seek_gen, element, pinned } = any_aims();
    let (named, one, every) = (any_element(), any_target(), any_target());
    let to_all = (ALL, every.to_byte, every.at);
    let to_one = (ElementId(named), one.to_byte, one.at);
    let all_first: bool = kani::any();
    let targets = if all_first { [to_all, to_one] } else { [to_one, to_all] };
    aim(&mut own, &mut all, seek_gen, &targets);
    let got = aimed(&own, all, Some(element), seek_gen);
    assert!(got == Some(if named == element { one } else { every }));
    kani::cover!(named != element && pinned, "a pin yields");
    kani::cover!(named == element && !all_first, "named ahead of all");
    kani::cover!(named == element && all_first, "named behind all");
}

/// A group applies a seek after a newer one was sent. It reads the target of either, never one
/// from before both, and none only when neither aims at it.
#[kani::proof]
#[kani::unwind(5)]
fn a_group_one_seek_behind_never_reads_a_target_from_before_it() {
    let (seek_gen, old): (u64, u64) = (kani::any(), kani::any());
    // 2^64 seeks are never sent.
    kani::assume(seek_gen < FOR_EVERY_SEEK - 1 && old < seek_gen);
    let pinned: bool = kani::any();
    let mine = if pinned { (FOR_EVERY_SEEK, START) } else { (old, any_target()) };
    // Both have a slot, one made by a seek is in the proofs above.
    let mut own = Vec::with_capacity(KNOWN as usize);
    own.push((0, (old, any_target())));
    own.push((1, mine));
    let mut all = (old, any_target());
    let any_aim = || {
        let (to, named) = (any_target(), any_element());
        let named = if named == 2 { ALL } else { ElementId(named) };
        ((named, to.to_byte, to.at), to, named == ALL || named.0 == 1)
    };
    let ((behind, older, by_older), (newest, newer, by_newer)) = (any_aim(), any_aim());
    aim(&mut own, &mut all, seek_gen, &[behind]);
    aim(&mut own, &mut all, seek_gen + 1, &[newest]);
    let got = aimed(&own, all, Some(1), seek_gen);
    match got {
        Some(at) => assert!(
            (by_older && at == older) || (by_newer && at == newer) || (pinned && at == START)
        ),
        None => assert!(!by_older && !by_newer && !pinned),
    }
    // Its own seek and no newer one aims at it.
    assert!(!by_older || by_newer || got == Some(older));
    kani::cover!(by_older && by_newer && got == Some(older) && older != newer, "its own seek's");
    kani::cover!(by_older && by_newer && got == Some(newer) && older != newer, "the newer one's");
    kani::cover!(got.is_none(), "aimed at by neither");
}
