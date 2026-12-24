use super::*;

fn any_upstream() -> Upstream {
    let qos = Qos { lateness: kani::any(), earliest: Timestamp(kani::any()) };
    let kind = if kani::any() { RateKind::Local } else { RateKind::Average };
    let bitrate = Bitrate { bits_per_second: kani::any(), kind };
    Upstream {
        qos: kani::any::<bool>().then_some(qos),
        bitrate: kani::any::<bool>().then_some(bitrate),
    }
}

#[kani::proof]
#[kani::unwind(7)]
fn a_slot_tells_the_last_write_whole_to_its_own_seek_and_nothing_to_another() {
    let slot = Slot::default();
    let (first, last) = (any_upstream(), any_upstream());
    let (first_gen, last_gen, reader_gen): (u64, u64, u64) =
        (kani::any(), kani::any(), kani::any());
    slot.write(&first, first_gen);
    let before = slot.version();
    slot.write(&last, last_gen);
    let (version, told) = slot.read(reader_gen);

    assert!(version == slot.version() && version != before && version != UNSEEN);
    if reader_gen == last_gen {
        assert!(told == last);
    } else {
        assert!(told == Upstream::default());
    }

    kani::cover!(told.qos.is_some_and(|qos| qos.lateness < 0), "early frame told");
    kani::cover!(told.qos.is_some_and(|qos| qos.earliest.is_none()), "unset earliest told");
    kani::cover!(told.bitrate.is_some_and(|rate| rate.kind == RateKind::Local), "local rate told");
    kani::cover!(told.qos.is_none() && first.qos.is_some() && first_gen == reader_gen, "cleared");
    kani::cover!(reader_gen == first_gen && reader_gen != last_gen, "producer behind a seek");
}
