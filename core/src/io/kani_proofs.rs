use super::*;
use std::mem::forget;

/// A mailbox `sent` ops into its life, any count, kept as the sequence keeps it.
fn mailbox(sent: u64) -> Mailbox {
    Mailbox { next_op: sent & u64::from(u32::MAX), ..Mailbox::default() }
}

fn op_after(element: ElementId, sent: u64) -> OpId {
    let mut mail = mailbox(sent);
    let op = Io::new(element, &mut mail, 1).timer(Duration::ZERO, 0);
    assert!(mail.next_op == mailbox(sent.wrapping_add(1)).next_op, "the next in the sequence");
    assert!(mail.outbox.len() == 1 && mail.outbox[0].op == op && mail.flying == 1);
    forget(mail);
    op
}

/// Two ops of one element 2^32 apart do share an id, so one in flight that long can be mistaken.
#[kani::proof]
fn an_op_id_names_one_op_among_the_last_4_billion_of_every_element() {
    let (element, other) = (ElementId(kani::any()), ElementId(kani::any()));
    let (sent, other_sent): (u64, u64) = (kani::any(), kani::any());
    let (op, later) = (op_after(element, sent), op_after(other, other_sent));

    assert!(op.0 >> 32 == u64::from(element.0), "the sequence spilled into the element");
    let apart = sent.abs_diff(other_sent);
    if element != other || (apart > 0 && apart <= u64::from(u32::MAX)) {
        assert!(op != later);
    }

    kani::cover!(sent > u64::from(u32::MAX), "past the first wrap");
    kani::cover!(element == other && op.0 > later.0 && other_sent > sent, "wrapped between");
    kani::cover!(element != other && op.0 as u32 == later.0 as u32, "one sequence, two elements");
}

/// Of completions that hold no file or socket. One that does loses its handle to the cancel.
#[kani::proof]
#[kani::unwind(5)]
fn a_cancel_reaches_the_op_it_names_and_no_other() {
    const WAITING: usize = 3;
    let mut mail = mailbox(kani::any());
    mail.inbox = VecDeque::with_capacity(WAITING);
    let ops: [u64; WAITING] = kani::any();
    // Completions wait in one inbox at most once per op.
    kani::assume(ops[0] != ops[1] && ops[0] != ops[2] && ops[1] != ops[2]);
    for (at, op) in ops.into_iter().enumerate() {
        let result = IoResult::Ok(at);
        mail.inbox.push_back(Completion { op: OpId(op), user: at as u64, result, buf: None });
    }
    let flying: u32 = kani::any();
    mail.flying = flying;
    let target = OpId(kani::any());
    let mut io = Io::new(ElementId(kani::any()), &mut mail, 1);
    io.cancel(target);

    for (at, op) in ops.into_iter().enumerate() {
        let done = io.next_completion().unwrap();
        let want = if op == target.0 { IoResult::Cancelled } else { IoResult::Ok(at) };
        assert!(done.op.0 == op && done.user == at as u64 && done.result == want);
        forget(done);
    }
    let waited = ops.contains(&target.0);
    assert!(mail.outbox.len() == usize::from(!waited), "forwarded only when still in flight");
    if let Some(sent) = mail.outbox.first() {
        assert!(sent.kind == Op::Cancel { target });
    }
    assert!(mail.flying == flying, "a cancel has no completion to wait for");

    kani::cover!(waited, "its completion waited");
    kani::cover!(!waited, "still in flight");
    forget(mail);
}

#[kani::proof]
fn a_handle_keeps_its_slot_and_generation_and_only_the_last_of_both_is_none() {
    let (slot, generation): (u32, u32) = (kani::any(), kani::any());
    let handle = Handle::new(slot, generation);
    assert!(handle.slot() == slot && handle.generation() == generation);
    assert!(handle.is_none() == (slot == u32::MAX && generation == u32::MAX));
    let other = Handle::new(kani::any(), kani::any());
    assert!((handle == other) == (other.slot() == slot && other.generation() == generation));
    kani::cover!(handle.is_none(), "the none handle");
    kani::cover!(handle.slot() == other.slot() && handle != other, "a slot used again");
}
