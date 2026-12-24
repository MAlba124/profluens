use super::*;

/// The longest file and buffer here. A read is one byte or all at once as well as in between.
const BYTES: usize = 3;

fn any_len() -> usize {
    let len: usize = kani::any();
    kani::assume(len <= BYTES);
    len
}

#[kani::proof]
#[kani::unwind(5)]
fn a_window_is_the_bytes_the_file_holds_at_its_offset() {
    let bytes: [u8; BYTES] = kani::any();
    let file = &bytes[..any_len()];
    let (at, len): (u64, usize) = (kani::any(), any_len());
    let mut window = Window::with_buf(at, len, Vec::with_capacity(BYTES));

    let Ok(got) = drive_slice(&mut window, file);

    let from = at.min(file.len() as u64) as usize;
    assert!(got.len() == len.min(file.len() - from));
    for (index, byte) in got.iter().enumerate() {
        assert!(*byte == file[from + index]);
    }

    kani::cover!(got.len() == BYTES, "the whole file");
    kani::cover!(!got.is_empty() && got.len() < len, "short at the end of the file");
    kani::cover!(at == u64::MAX && len > 0, "past any file");
    kani::cover!(len == 0 && from < file.len(), "nothing asked");
}

#[kani::proof]
#[kani::unwind(5)]
fn a_window_asks_once_however_much_was_read() {
    let (at, len): (u64, usize) = (kani::any(), any_len());
    let mut window = Window::with_buf(at, len, Vec::with_capacity(BYTES));
    let read: usize = kani::any();

    // It starts over once done, so a second read runs from the state the first left.
    for _ in 0..2 {
        if len > 0 {
            let Ok(Step::Need(need)) = window.poll() else { panic!("done with nothing read") };
            assert!(need == Need { at, len });
            assert!(window.buf().len() == len);
            window.filled(read);
        }
        let Ok(Step::Done(got)) = window.poll() else { panic!("a second read is asked") };
        assert!(got.len() == len.min(read));
    }

    kani::cover!(len == 0, "done with nothing asked");
    kani::cover!(len > 0 && read == 0, "nothing read");
    kani::cover!(len > 0 && read > len, "told more than was asked");
}

#[cfg(unix)]
#[kani::proof]
#[kani::unwind(7)]
fn a_read_in_pieces_is_in_place_and_ends_at_the_end_of_the_file() {
    const INTERRUPTS: usize = 2;
    let (at, len): (u64, usize) = (kani::any(), any_len());
    let mut bytes = [0u8; BYTES];
    let (mut got, mut interrupts, mut over, mut failed) = (0usize, 0usize, false, false);

    // Each byte of this file is the low byte of its offset.
    let read = fill_from(at, &mut bytes[..len], |rest, off| {
        assert!(!over && !failed, "read again past the end or an error");
        assert!(off <= i64::MAX as u64 && off == at + got as u64);
        assert!(rest.len() == len - got && !rest.is_empty());
        if interrupts < INTERRUPTS && kani::any() {
            interrupts += 1;
            return Err(io::ErrorKind::Interrupted);
        }
        if kani::any() {
            failed = true;
            return Err(io::ErrorKind::Other);
        }
        // A reader that tells more than it was asked is held to the buffer.
        let told: usize = kani::any();
        let count = told.min(rest.len());
        for (index, byte) in rest[..count].iter_mut().enumerate() {
            *byte = (off + index as u64) as u8;
        }
        (got, over) = (got + count, count == 0);
        Ok(told)
    });

    match read {
        Ok(count) => {
            assert!(!failed && count == got);
            let past = at.checked_add(count as u64).is_none_or(|next| next > i64::MAX as u64);
            assert!(count == len || over || past, "short before the end");
            for (index, byte) in bytes[..count].iter().enumerate() {
                assert!(*byte == (at + index as u64) as u8, "a byte misplaced");
            }
        }
        Err(kind) => assert!(failed && kind == io::ErrorKind::Other),
    }

    kani::cover!(read == Ok(BYTES) && interrupts == INTERRUPTS, "filled across interrupts");
    kani::cover!(matches!(read, Ok(count) if count > 0 && count < len) && over, "short at the end");
    kani::cover!(read == Ok(1) && len > 1 && !over, "stopped at the last offset a file has");
    kani::cover!(read == Ok(0) && len > 0 && !over, "past any file");
    kani::cover!(failed && got > 0, "an error behind bytes read");
}
