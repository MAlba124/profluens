//! The demultiplexer polled event by event, stopped in the middle of a packet, a table or the end.

#![cfg(any(feature = "ps_demux", feature = "ts_demux"))]
#![allow(clippy::disallowed_methods)] // test fixtures

#[path = "common/mpegts/mod.rs"]
mod common;

use common::{
    Fill, Owned, SIZES, Ts, Unit, anomalies, anomaly_kinds, end, feed, own, pat_section, pattern,
    pes_bytes, pmt_section, pmts, reframe, run, run_with, start, units, units_of,
};
use profluens_containers::mpegts::{
    AnomalyKind as K, Config, Demux, Event, Limits, UF_CORRUPT, UF_DISCONTINUITY, UF_TRUNCATED,
    anomaly_total, framed_len,
};

const VIDEO: u16 = 0x100;
const AUDIO: u16 = 0x101;
const PMT: u16 = 0x1000;

fn av() -> Ts {
    start(&[(0x1B, VIDEO, &[]), (0x0F, AUDIO, &[])], VIDEO)
}

fn whole_unit(pts: u64) -> Vec<u8> {
    pes_bytes(0xE0, Some(pts), None, &pattern(9, 60), true)
}

/// A unit in progress, then one packet that carries a PCR behind a loss, breaks it and holds a
/// whole unit. The stream and the offset of that packet.
fn busy(lead: usize) -> (Vec<u8>, usize) {
    let mut ts = Ts::new();
    (0..lead).for_each(|_| ts.null());
    ts.section(0, &pat_section(1, 0, &[(1, PMT)]));
    ts.section(PMT, &pmt_section(1, 0, VIDEO, &[], &[(0x1B, VIDEO, &[])]));
    let mut long = pes_bytes(0xE0, Some(1), None, &pattern(1, 900), false);
    long.truncate(184);
    ts.pes(VIDEO, 0, &long);
    ts.skip_cc(VIDEO, 2);
    let at = ts.packet(VIDEO, true, 0, Some(777), &whole_unit(2), Fill::Adaptation);
    ts.tail();
    (ts.out, at)
}

fn busy_events(events: &[Owned]) {
    assert!(
        matches!(
            events,
            [
                Owned::Pat { .. },
                Owned::Pmt { .. },
                Owned::Pcr { pcr: 777, .. },
                Owned::Anomaly(_),
                Owned::Pes(_),
                Owned::Pes(_)
            ]
        ),
        "{events:?}"
    );
    assert_eq!(anomaly_kinds(events), [K::ContinuityLoss]);
    let got = units(events);
    assert_eq!((got[0].pts, got[0].flags, got[0].payload.len()), (Some(1), UF_CORRUPT, 170));
    assert_eq!((got[1].pts, got[1].flags), (Some(2), UF_DISCONTINUITY));
    assert_eq!(got[1].payload, pattern(9, 60));
}

#[test]
fn one_packet_yields_its_events_in_order_and_leaves_the_input_last() {
    let (data, at) = busy(8);
    let mut demux = Demux::new(Config::default()).unwrap();
    let mut events = Vec::new();
    feed(&mut demux, &data[..at], &mut events);
    let mut rest = &data[at..at + 188];
    for left in [188, 188, 188] {
        events.push(own(demux.poll(&mut rest).expect("an event")));
        assert_eq!(rest.len(), left);
        assert_eq!(demux.position(), at as u64 + 188);
    }
    let Some(Event::Pes(unit)) = demux.poll(&mut rest) else { panic!("the new unit") };
    assert!(data.as_ptr_range().contains(&unit.payload.as_ptr()), "borrowed from the input");
    events.push(own(Event::Pes(unit)));
    assert!(rest.is_empty());
    assert!(demux.poll(&mut rest).is_none());
    busy_events(&events);
    assert_eq!(demux.stats().bytes, at as u64 + 188);
}

#[test]
fn a_packet_goes_on_out_of_the_carry_and_out_of_the_window() {
    // With no lead the search window holds the packet, with one it is cut in every place.
    for lead in [0, 8] {
        let (data, at) = busy(lead);
        for size in SIZES {
            let data = reframe(&data, size);
            let len = framed_len(size);
            let from = at / 188 * len;
            let (whole, stats) = run(Config::default(), &data);
            busy_events(&whole);
            for cut in from..from + len {
                let mut demux = Demux::new(Config::default()).unwrap();
                let mut sizes = [cut, data.len()].into_iter();
                let mut events = Vec::new();
                run_with(&mut demux, &data, || sizes.next().unwrap(), &mut events);
                assert_eq!(events, whole, "{size:?} lead {lead} cut {cut}");
                assert_eq!(*demux.stats(), stats);
            }
            let mut demux = Demux::new(Config::default()).unwrap();
            let mut events = Vec::new();
            run_with(&mut demux, &data, || 1, &mut events);
            assert_eq!(events, whole, "{size:?} lead {lead} byte by byte");
        }
    }
}

#[test]
fn a_unit_cut_short_goes_out_ahead_of_the_whole_one_behind_it() {
    let mut ts = av();
    let mut short = pes_bytes(0xE0, Some(1), None, &pattern(1, 900), true);
    short.truncate(400);
    ts.pes(VIDEO, 0, &short);
    ts.pes(VIDEO, 0, &whole_unit(2));
    let open = pes_bytes(0xE0, Some(3), None, &pattern(3, 100), false);
    ts.pes(VIDEO, 0, &open);
    ts.pes(VIDEO, 0, &open);
    ts.tail();
    let (events, _) = run(Config::default(), &ts.out);
    let Owned::Anomaly(cut) = events[2] else { panic!("the anomaly first") };
    assert_eq!((cut.kind, cut.detail), (K::PesTruncated, 900 - (400 - 14)));
    let got: Vec<_> = units(&events).iter().map(|u| (u.pts, u.flags, u.payload.len())).collect();
    let expected =
        [(Some(1), UF_TRUNCATED, 386), (Some(2), 0, 60), (Some(3), 0, 100), (Some(3), 0, 100)];
    assert_eq!(got, expected);
}

/// Two maps in one packet, the first leaves out two PIDs with a unit in progress.
fn moved_maps() -> (Vec<u8>, usize) {
    let mut ts = Ts::new();
    ts.section(0, &pat_section(1, 0, &[(1, PMT), (2, PMT)]));
    ts.section(PMT, &pmt_section(1, 0, VIDEO, &[], &[(0x1B, VIDEO, &[]), (0x0F, AUDIO, &[])]));
    ts.pes(VIDEO, 0, &pes_bytes(0xE0, Some(1), None, &pattern(1, 300), false));
    ts.pes(AUDIO, 0, &pes_bytes(0xC0, Some(2), None, &pattern(2, 300), false));
    ts.tail();
    let mut both = vec![0];
    let rows: [(u8, u16, &[u8]); 2] = [(0x1B, VIDEO + 4, &[]), (0x0F, AUDIO + 4, &[])];
    both.extend(pmt_section(1, 1, VIDEO + 4, &[], &rows));
    both.extend(pmt_section(2, 0, 0x300, &[], &[(0x1B, 0x300, &[])]));
    let at = ts.packet(PMT, true, 0, None, &both, Fill::Payload);
    ts.pes(VIDEO + 4, 0, &whole_unit(3));
    ts.tail();
    (ts.out, at)
}

#[test]
fn a_map_ends_units_ahead_of_it_and_the_next_section_follows() {
    let (data, _) = moved_maps();
    let (events, stats) = run(Config::default(), &data);
    let order: Vec<(u16, u64)> = events
        .iter()
        .filter_map(|event| match event {
            Owned::Pmt { program, .. } => Some((program.number, u64::from(program.version))),
            Owned::Pes(unit) => Some((unit.pid, unit.pts.unwrap())),
            _ => None,
        })
        .collect();
    assert_eq!(order, [(1, 0), (VIDEO, 1), (AUDIO, 2), (1, 1), (2, 0), (VIDEO + 4, 3)]);
    assert_eq!(anomaly_total(&stats), 0);
}

/// The queue holds what a table raises at most, a row each and a stream each in the rebuild.
#[test]
fn a_table_that_raises_the_most_loses_nothing() {
    const STREAMS: u16 = 16;
    let limits = Limits { max_programs: 2, max_streams_per_program: STREAMS, ..Limits::default() };
    let mut ts = Ts::new();
    ts.section(0, &pat_section(1, 0, &[(1, PMT), (2, PMT + 1)]));
    let rows: Vec<(u8, u16, &[u8])> = (0..STREAMS).map(|n| (0xDB, 0x200 + n, &[][..])).collect();
    ts.section(PMT, &pmt_section(1, 0, 0x1FFF, &[], &rows));
    // Every stream of both programs is the other's map PID, and that is where the maps stay.
    let conflicting: Vec<(u8, u16, &[u8])> =
        (0..STREAMS).map(|n| (0x1B, PMT + (n & 1), &[][..])).collect();
    for program in [1, 2] {
        let map = pmt_section(program, 1, 0x1FFF, &[], &conflicting);
        ts.section(PMT + program - 1, &map);
    }
    // 253 rows fill a section, all but two of them are no program.
    let mut rows = vec![(1, PMT), (2, PMT + 1)];
    rows.extend((0..251).map(|n| (100 + n, 0x0001)));
    ts.section(0, &pat_section(1, 1, &rows));
    ts.tail();
    let (events, stats) = run(Config { limits, select_all: true }, &ts.out);
    let last = events.iter().rposition(|e| matches!(e, Owned::Pat { .. })).unwrap();
    let before = events[..last].iter().rposition(|e| !matches!(e, Owned::Anomaly(_))).unwrap();
    let raised = anomalies(&events[before + 1..last]);
    assert_eq!(raised.len(), 251 + 2 * usize::from(STREAMS));
    let numbers: Vec<u32> = raised.iter().map(|a| a.detail).collect();
    let conflicts = [1u32, 2].into_iter().flat_map(|n| [n; STREAMS as usize]);
    assert_eq!(numbers, (100..351).chain(conflicts).collect::<Vec<_>>());
    assert_eq!(anomalies(&events).len() as u64, anomaly_total(&stats));
}

/// Units open on three PIDs, one of them bounded and one still in its header, and half a packet.
fn unfinished() -> Vec<u8> {
    let rows: [(u8, u16, &[u8]); 3] = [(0x1B, VIDEO, &[]), (0x0F, AUDIO, &[]), (0x06, 0x102, &[])];
    let mut ts = start(&rows, VIDEO);
    ts.pes(VIDEO, 0, &pes_bytes(0xE0, Some(1), None, &pattern(1, 300), false));
    ts.packet(
        AUDIO,
        true,
        0,
        None,
        &pes_bytes(0xC0, Some(2), None, &[], true)[..8],
        Fill::Adaptation,
    );
    let mut short = pes_bytes(0xBD, Some(3), None, &pattern(3, 900), true);
    short.truncate(200);
    ts.pes(0x102, 0, &short);
    ts.tail();
    ts.null();
    ts.out.truncate(ts.out.len() - 100);
    ts.out
}

fn unfinished_events(events: &[Owned], len: usize) {
    let kinds = [K::SyncSkipped, K::PesHeader, K::PesTruncated];
    assert_eq!(anomaly_kinds(events), kinds);
    assert_eq!(anomalies(events)[0].detail as usize, len % 188);
    let got: Vec<_> = units(events).iter().map(|u| (u.pid, u.pts, u.flags)).collect();
    assert_eq!(got, [(VIDEO, Some(1), 0), (0x102, Some(3), UF_TRUNCATED)]);
}

#[test]
fn the_end_drains_every_unit_in_progress() {
    let data = unfinished();
    let mut demux = Demux::new(Config::default()).unwrap();
    let mut events = Vec::new();
    feed(&mut demux, &data, &mut events);
    assert_eq!(events.len(), 2);
    end(&mut demux, &mut events);
    unfinished_events(&events, data.len());
    assert!(!demux.is_locked());
    assert_eq!(demux.position(), data.len() as u64);
    // The end is over with the first `None`, what follows starts a stream anew.
    let count = events.len();
    feed(&mut demux, &[], &mut events);
    assert_eq!(events.len(), count);
    let mut ts = Ts::new();
    ts.pes(VIDEO, 0, &whole_unit(5));
    ts.tail();
    feed(&mut demux, &ts.out, &mut events);
    let unit = units(&events)[2];
    assert_eq!((unit.pts, unit.flags), (Some(5), UF_DISCONTINUITY));
}

#[test]
fn the_end_may_be_told_ahead_of_the_input_or_with_events_undrained() {
    let data = unfinished();
    let mut demux = Demux::new(Config::default()).unwrap();
    demux.finish();
    let mut events = Vec::new();
    feed(&mut demux, &data, &mut events);
    unfinished_events(&events, data.len());

    let (data, at) = busy(8);
    let (whole, _) = run(Config::default(), &data);
    for told_after in 0..4 {
        let mut demux = Demux::new(Config::default()).unwrap();
        let mut events = Vec::new();
        feed(&mut demux, &data[..at], &mut events);
        let mut rest = &data[at..];
        for _ in 0..told_after {
            events.push(own(demux.poll(&mut rest).unwrap()));
        }
        demux.finish();
        feed(&mut demux, rest, &mut events);
        assert_eq!(events, whole, "told after {told_after}");
    }
}

/// Polls into the packet at `at`, `taken` of its events.
fn stopped(data: &[u8], at: usize, taken: usize) -> (Demux, Vec<Owned>) {
    let mut demux = Demux::new(Config::default()).unwrap();
    let mut events = Vec::new();
    feed(&mut demux, &data[..at], &mut events);
    events.clear();
    let mut rest = &data[at..at + 188];
    for _ in 0..taken {
        events.push(own(demux.poll(&mut rest).expect("an event")));
    }
    (demux, events)
}

fn after() -> (Vec<u8>, usize) {
    let mut ts = Ts::new();
    let at = ts.pes(VIDEO, 0, &whole_unit(4));
    ts.tail();
    (ts.out, at)
}

fn only_unit(events: &[Owned]) -> Unit {
    let [Owned::Pes(unit)] = events else { panic!("one unit, not {events:?}") };
    unit.clone()
}

#[test]
fn a_discontinuity_drops_the_events_not_polled() {
    let (data, at) = busy(8);
    let (next, _) = after();
    for taken in 0..4 {
        let (mut demux, mut events) = stopped(&data, at, taken);
        demux.discontinuity();
        events.clear();
        feed(&mut demux, &[], &mut events);
        assert_eq!(events, [], "taken {taken}");
        demux.set_position(5000);
        feed(&mut demux, &next, &mut events);
        let unit = only_unit(&events);
        assert_eq!((unit.pts, unit.flags, unit.offset), (Some(4), UF_DISCONTINUITY, 5000));
    }
    let data = unfinished();
    let mut demux = Demux::new(Config::default()).unwrap();
    let mut events = Vec::new();
    feed(&mut demux, &data, &mut events);
    events.clear();
    demux.finish();
    demux.discontinuity();
    feed(&mut demux, &[], &mut events);
    assert_eq!(events, [], "the end told is taken back");
}

/// A map whose events are dropped still holds, with the selection it carries over.
#[test]
fn a_discontinuity_inside_a_table_leaves_it_applied() {
    let (data, at) = moved_maps();
    for taken in 0..3 {
        let mut demux = Demux::new(Config { select_all: false, ..Config::default() }).unwrap();
        demux.select(VIDEO, true);
        demux.select(AUDIO, true);
        let mut events = Vec::new();
        feed(&mut demux, &data[..at], &mut events);
        let mut rest = &data[at..at + 188];
        for n in 0..=taken {
            let event = own(demux.poll(&mut rest).expect("an event"));
            assert_eq!(matches!(event, Owned::Pmt { .. }), n == 2);
        }
        demux.discontinuity();
        let pids: Vec<u16> = demux.streams(&demux.programs()[0]).iter().map(|s| s.pid).collect();
        assert_eq!(pids, [VIDEO + 4, AUDIO + 4]);
        events.clear();
        feed(&mut demux, &data[at + 188..], &mut events);
        let unit = only_unit(&events);
        assert_eq!((unit.pid, unit.pts), (VIDEO + 4, Some(3)), "taken {taken}");
    }
}

#[test]
fn a_reset_drops_the_events_not_polled() {
    for (data, at) in [busy(8), moved_maps()] {
        let (whole, stats) = run(Config::default(), &data);
        for taken in 0..4 {
            let (mut demux, _) = stopped(&data, at, taken);
            demux.finish();
            demux.reset();
            let mut events = Vec::new();
            run_with(&mut demux, &data, || usize::MAX, &mut events);
            assert_eq!((events, *demux.stats()), (whole.clone(), stats), "taken {taken}");
        }
    }
}

#[test]
fn a_position_applies_from_the_next_packet() {
    let (data, at) = busy(8);
    let (mut demux, mut events) = stopped(&data, at, 1);
    demux.set_position(1 << 40);
    let mut data = data;
    data.extend(after().0);
    feed(&mut demux, &data[at..], &mut events);
    assert_eq!(anomalies(&events)[0].offset, at as u64);
    let offsets: Vec<u64> = units(&events).iter().map(|u| u.offset).collect();
    assert_eq!(offsets, [at as u64 - 188, at as u64, (1 << 40) + 8 * 188]);
}

#[test]
fn a_selection_applies_from_the_next_packet() {
    let (mut data, at) = busy(8);
    data.extend(after().0);
    let (mut demux, mut events) = stopped(&data, at, 3);
    demux.select(VIDEO, false);
    feed(&mut demux, &data[at..], &mut events);
    end(&mut demux, &mut events);
    let stamps: Vec<_> = units_of(&events, VIDEO).iter().map(|u| u.pts).collect();
    assert_eq!(stamps, [Some(1), Some(2)], "the packet at hand goes on, the next is left out");
    assert_eq!(pmts(&events).len(), 0);
}

#[test]
fn select_during_finish_does_not_emit_on_subsequent_empty_poll() {
    let mut ts = Ts::new();
    // Drive table debt past TABLE_WORK_ALLOWANCE so the conflicting PMT is held until finish.
    for version in 0..40u8 {
        ts.section(0, &pat_section(u16::from(version), version & 0x1F, &[(1, 0x1000)]));
        ts.section(
            0x1000,
            &pmt_section(
                1,
                version & 0x1F,
                0x0100,
                &[],
                &[(0x1B, 0x0100, &[]), (0x1B, 0x1000, &[])],
            ),
        );
    }
    let mut demux = Demux::new(Config::default()).unwrap();
    let mut input = ts.out.as_slice();
    while demux.poll(&mut input).is_some() {}
    demux.finish();
    let mut empty = &[][..];
    while let Some(event) = demux.poll(&mut empty) {
        if matches!(event, Event::Pmt { .. }) {
            demux.select(0x0100, false);
        }
    }
    assert!(demux.poll(&mut empty).is_none());
}

#[test]
fn select_before_trailing_partial_bytes_is_chunk_invariant() {
    let mut ts = Ts::new();
    ts.section(0, &pat_section(1, 0, &[(1, 0x1000)]));
    ts.section(
        0x1000,
        &pmt_section(1, 0, 0x0100, &[], &[(0x1B, 0x0100, &[]), (0x1B, 0x1000, &[])]),
    );
    for _ in 0..3 {
        ts.null();
    }
    // Partial trailing packet inside the initial lock window (< 1024 bytes total).
    ts.out.extend_from_slice(&[0x47, 0x01, 0x00, 0x10, 0xAA, 0xBB, 0xCC]);

    let run_chunked = |chunk_size: usize| {
        let mut demux = Demux::new(Config { select_all: false, ..Config::default() }).unwrap();
        let mut events = Vec::new();
        for chunk in ts.out.chunks(chunk_size) {
            let mut slice = chunk;
            while let Some(event) = demux.poll(&mut slice) {
                let is_pmt = matches!(event, Event::Pmt { .. });
                events.push(own(event));
                if is_pmt {
                    demux.select(0x0100, true);
                }
            }
        }
        demux.finish();
        let mut empty = &[][..];
        while let Some(event) = demux.poll(&mut empty) {
            events.push(own(event));
        }
        // Feed a follow-up burst to verify table_debt did not diverge across chunking.
        let mut follow = Ts::new();
        for version in 1..40u8 {
            follow.section(0, &pat_section(u16::from(version), version & 0x1F, &[(1, 0x1000)]));
            follow.section(
                0x1000,
                &pmt_section(1, version & 0x1F, 0x0100, &[], &[(0x1B, 0x0100, &[])]),
            );
        }
        let mut slice = follow.out.as_slice();
        while let Some(event) = demux.poll(&mut slice) {
            events.push(own(event));
        }
        demux.finish();
        while let Some(event) = demux.poll(&mut empty) {
            events.push(own(event));
        }
        (events, *demux.stats())
    };

    let whole = run_chunked(ts.out.len());
    for chunk_size in [1, 7, 188] {
        assert_eq!(run_chunked(chunk_size), whole, "chunk size {chunk_size}");
    }
}

#[test]
fn select_on_sync_skipped_while_unlocked_is_chunk_invariant() {
    let mut ts = Ts::new();
    ts.section(0, &pat_section(1, 0, &[(1, 0x1000)]));
    ts.section(
        0x1000,
        &pmt_section(1, 0, 0x0100, &[], &[(0x1B, 0x0100, &[]), (0x1B, 0x1000, &[])]),
    );
    for _ in 0..3 {
        ts.null();
    }
    // Corrupt sync and append > 16 KiB of junk so SyncSkipped fires while unlocked.
    ts.out.extend(std::iter::repeat_n(0x55u8, 16_384 + 50));

    let run_chunked = |chunk_size: usize, call_discontinuity: bool| {
        let mut demux = Demux::new(Config { select_all: false, ..Config::default() }).unwrap();
        let mut events = Vec::new();
        for chunk in ts.out.chunks(chunk_size) {
            let mut slice = chunk;
            while let Some(event) = demux.poll(&mut slice) {
                let is_sync_skipped = matches!(
                    event,
                    Event::Anomaly(anomaly) if anomaly.kind == K::SyncSkipped
                );
                events.push(own(event));
                if is_sync_skipped {
                    demux.select(0x0100, true);
                }
            }
        }
        if call_discontinuity {
            demux.discontinuity();
        }
        demux.finish();
        let mut empty = &[][..];
        while let Some(event) = demux.poll(&mut empty) {
            events.push(own(event));
        }
        // Follow-up burst ensures table_debt matches identically across chunking.
        let mut follow = Ts::new();
        for version in 1..40u8 {
            follow.section(0, &pat_section(u16::from(version), version & 0x1F, &[(1, 0x1000)]));
            follow.section(
                0x1000,
                &pmt_section(1, version & 0x1F, 0x0100, &[], &[(0x1B, 0x0100, &[])]),
            );
        }
        let mut slice = follow.out.as_slice();
        while let Some(event) = demux.poll(&mut slice) {
            events.push(own(event));
        }
        demux.finish();
        while let Some(event) = demux.poll(&mut empty) {
            events.push(own(event));
        }
        (events, *demux.stats())
    };

    for call_discontinuity in [false, true] {
        let whole = run_chunked(ts.out.len(), call_discontinuity);
        for chunk_size in [1, 7, 188] {
            assert_eq!(
                run_chunked(chunk_size, call_discontinuity),
                whole,
                "chunk {chunk_size}, discontinuity {call_discontinuity}"
            );
        }
    }
}
