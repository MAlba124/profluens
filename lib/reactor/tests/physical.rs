// Test fixtures write files directly.
#![allow(clippy::disallowed_methods, clippy::disallowed_types, clippy::unwrap_used)]

use std::io::Write;
use std::os::fd::AsFd;

/// A file written and synced under the target directory, a block file system on most hosts.
fn synced(name: &str, len: usize) -> (std::fs::File, std::path::PathBuf) {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    let path = dir.join(name);
    let mut file = std::fs::File::create(&path).unwrap();
    let body: Vec<u8> = (0..len).map(|index| (index % 251) as u8).collect();
    file.write_all(&body).unwrap();
    file.sync_all().unwrap();
    (std::fs::File::open(&path).unwrap(), path)
}

#[test]
fn bytes_of_one_extent_lie_as_far_apart_on_the_device() {
    let (file, path) = synced("physical_extent.bin", 64 << 10);
    let first = match profluens_reactor::physical(file.as_fd(), 0) {
        Ok(Some(at)) => at,
        Ok(None) => panic!("a synced byte has a place"),
        Err(error) => {
            eprintln!("no extent map here, {error}, skipped");
            return;
        }
    };
    // Offsets inside the same 512-byte sector always share one extent on any block file system.
    for offset in [1, 127, 511] {
        let at = profluens_reactor::physical(file.as_fd(), offset).unwrap();
        assert_eq!(at, Some(first + offset), "byte {offset}");
    }
    // Later blocks may live in separate extents, each linear within its own sector.
    for block_offset in [4096, 40_000, (64 << 10) - 512] {
        let base = profluens_reactor::physical(file.as_fd(), block_offset)
            .unwrap()
            .expect("mapped block offset");
        assert_eq!(
            profluens_reactor::physical(file.as_fd(), block_offset + 1).unwrap(),
            Some(base + 1),
            "byte {}",
            block_offset + 1
        );
        assert_eq!(
            profluens_reactor::physical(file.as_fd(), block_offset + 511).unwrap(),
            Some(base + 511),
            "byte {}",
            block_offset + 511
        );
    }
    assert_eq!(profluens_reactor::physical(file.as_fd(), 64 << 10).unwrap(), None, "past the end");
    assert_eq!(profluens_reactor::physical(file.as_fd(), u64::MAX >> 1).unwrap(), None, "far past");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn an_empty_file_has_no_place() {
    let (file, path) = synced("physical_empty.bin", 0);
    match profluens_reactor::physical(file.as_fd(), 0) {
        Ok(at) => assert_eq!(at, None),
        Err(error) => eprintln!("no extent map here, {error}, skipped"),
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn unaligned_eof_has_no_place_past_logical_end() {
    let (file, path) = synced("physical_one_byte.bin", 1);
    match profluens_reactor::physical(file.as_fd(), 0) {
        Ok(Some(_)) => {}
        Ok(None) => {
            // Inline extents (e.g. small files on btrfs) have no linear physical mapping.
            assert_eq!(profluens_reactor::physical(file.as_fd(), 1).unwrap(), None);
            std::fs::remove_file(path).unwrap();
            return;
        }
        Err(error) => {
            eprintln!("no extent map here, {error}, skipped");
            std::fs::remove_file(path).unwrap();
            return;
        }
    }
    assert_eq!(
        profluens_reactor::physical(file.as_fd(), 1).unwrap(),
        None,
        "byte 1 is past logical EOF"
    );
    assert_eq!(
        profluens_reactor::physical(file.as_fd(), 4095).unwrap(),
        None,
        "allocated block tail is past logical EOF"
    );
    std::fs::remove_file(path).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn a_file_system_of_no_extents_is_an_error_not_a_place() {
    let file = std::fs::File::open("/proc/self/stat").unwrap();
    assert!(!matches!(profluens_reactor::physical(file.as_fd(), 0), Ok(Some(_))));
}
