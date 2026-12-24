use super::*;

const VERSIONS: usize = 3;

/// One publish from any rest state of up to three versions, whichever is current and whichever
/// are being read. Those states are all a longer life of the publisher passes through.
#[kani::proof]
#[kani::unwind(5)]
fn a_publish_never_writes_a_version_that_is_read_or_current() {
    let made: usize = kani::any();
    kani::assume(made >= 1 && made <= VERSIONS);
    let mut versions = [std::ptr::null_mut::<Version<u32>>(); VERSIONS];
    let mut readers = [0usize; VERSIONS];
    let mut older = std::ptr::null_mut();
    for at in 0..made {
        readers[at] = kani::any();
        let (count, value) = (AtomicUsize::new(readers[at]), UnsafeCell::new(at as u32));
        older = Box::into_raw(Box::new(Version { readers: count, value, older }));
        versions[at] = older;
    }
    let current: usize = kani::any();
    kani::assume(current < made);
    let shared = Shared { current: AtomicPtr::new(versions[current]), made: AtomicPtr::new(older) };
    let mut publisher = Publisher(Arc::new(shared));
    let value: u32 = kani::any();
    kani::assume(value as usize >= VERSIONS);
    publisher.publish(value);

    let now = publisher.0.current.load(Acquire);
    // SAFETY: every version lives as long as the publisher.
    assert!(unsafe { *(*now).value.get() } == value && now != versions[current]);
    let mut reused = false;
    for at in 0..made {
        // SAFETY: as above.
        let kept = unsafe { *(*versions[at]).value.get() } == at as u32;
        assert!(kept || (at != current && readers[at] == 0 && now == versions[at]));
        reused |= !kept;
    }
    let free = (0..made).any(|at| at != current && readers[at] == 0);
    assert!(reused == free, "a version is made only while every other is read");
    let newest = publisher.0.made.load(Acquire);
    assert!(newest == if reused { older } else { now }, "a version was lost from the list");
    // SAFETY: as above.
    assert!(reused || unsafe { (*newest).older } == older);
    assert!(publisher.reader().read(|seen| *seen) == value);

    kani::cover!(reused && made == VERSIONS && now == versions[0], "the oldest used again");
    kani::cover!(!reused && made == VERSIONS, "every other version is read");
}
