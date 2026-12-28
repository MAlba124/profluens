//! A VP9 picture the driver lost to an engine reset, which iHD answers with busy. The hook wipes
//! the picture too, so only decoding it again brings it back. Needs a real device, skips without.

// Test code. The allocation ban is for element hot paths.
#![allow(clippy::disallowed_methods)]

use std::cell::Cell;
use std::ops::Range;
use std::sync::Arc;

use profluens_core::bus::BusMessage;
use profluens_core::harness::Harness;
use profluens_core::time::Timestamp;

use crate::VaapiVp9Dec;
use crate::ffi;
use crate::gpuframe::{GpuFrameChannel, GpuFrameHeader};
use crate::va::{self, Display, ExportedSurface, UploadImage, VaError, VaResult};

/// Key frames 12 apart.
const FEATURES: &[u8] = include_bytes!("../tests/fixtures/features_512x288.ivf");
/// Has frames that are never shown.
const HIDDEN: &[u8] = include_bytes!("../tests/fixtures/alloc_352x288.ivf");

const WIPED: u32 = 64;

thread_local! {
    static ASKED: Cell<u32> = const { Cell::new(0) };
    static LOST: Cell<(u32, u32)> = const { Cell::new((0, 0)) };
}

fn settled_losing(display: &Display, surface: ffi::VASurfaceID, wait: bool) -> VaResult<bool> {
    let nth = ASKED.replace(ASKED.get() + 1);
    let (from, to) = LOST.get();
    if !(from..to).contains(&nth) {
        return va::settled(display, surface, wait);
    }
    let mut image = UploadImage::acquire(display, surface, WIPED, WIPED)?;
    for row in 0..WIPED {
        image.row_mut(0, row, WIPED as usize).expect("a luma row").fill(0);
    }
    image.finish()?;
    Err(VaError { status: ffi::VA_STATUS_ERROR_HW_BUSY, ctx: "vaSyncSurface" })
}

fn packets(ivf: &[u8]) -> Vec<&[u8]> {
    let mut rest = &ivf[32..];
    let mut out = Vec::new();
    while let Some((head, body)) = rest.split_at_checked(12) {
        let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize;
        out.push(&body[..len]);
        rest = &body[len..];
    }
    out
}

fn device() -> bool {
    let found = crate::probe().is_some_and(|caps| caps.supports("vp9"));
    if !found {
        eprintln!("skip, no VA-API device decodes VP9");
    }
    found
}

fn warnings(h: &mut Harness) -> Vec<String> {
    let told = h.bus_messages().into_iter().filter_map(|m| match m {
        BusMessage::Warning { error, .. } => Some(error.to_string()),
        BusMessage::Error { error, .. } => panic!("error {error}"),
        _ => None,
    });
    told.filter(|w| !w.starts_with("format announcement 'video/gpu'")).collect()
}

type Shown = Vec<(Timestamp, Vec<u8>)>;

/// The pictures, the warnings and how often the driver was asked, with the answers `lost` busy.
fn decode(ivf: &[u8], lost: Range<u32>) -> (Shown, Vec<String>, u32) {
    ASKED.set(0);
    LOST.set((lost.start, lost.end));
    let mut h = Harness::with_slot_size(VaapiVp9Dec::new().with_settled(settled_losing), 1 << 20);
    h.start().expect("start");
    let mut shown = Shown::new();
    for (at, packet) in packets(ivf).into_iter().enumerate() {
        let mut buf = h.alloc(packet);
        buf.pts = Timestamp::from_nanos(at as u64);
        h.push(buf).expect("push");
        shown.extend(h.drain_outputs().iter().map(|b| (b.pts, b.memory.data().to_vec())));
    }
    shown.extend(h.eos().expect("eos").iter().map(|b| (b.pts, b.memory.data().to_vec())));
    (shown, warnings(&mut h), ASKED.get())
}

#[test]
fn a_lost_picture_is_decoded_again_and_every_frame_comes_out_exact() {
    if !device() {
        return;
    }
    for (name, ivf) in [("features", FEATURES), ("hidden", HIDDEN)] {
        let (want, told, asked) = decode(ivf, 0..0);
        assert!(told.is_empty(), "{name}, {told:?}");
        assert!(asked as usize >= want.len(), "{name}, every picture is asked about");
        for at in 0..asked {
            let (got, told, _) = decode(ivf, at..at + 1);
            assert!(told.is_empty(), "{name}, answer {at} lost, {told:?}");
            assert!(got == want, "{name}, answer {at} lost, the frames differ");
        }
    }
}

#[test]
fn a_picture_lost_each_time_is_dropped_and_the_rest_still_come() {
    if !device() {
        return;
    }
    let (want, ..) = decode(FEATURES, 0..0);
    let (got, told, _) = decode(FEATURES, 0..4);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("vaSyncSurface"), "{told:?}");
    let pts = |shown: &Shown| shown.iter().map(|s| s.0).collect::<Vec<_>>();
    assert_eq!(pts(&got), pts(&want)[1..]);
    assert!(got[11..] == want[12..], "exact again from the next key frame");
}

#[test]
fn a_lost_picture_is_shown_without_a_copy_too() {
    if !device() {
        return;
    }
    let exports = crate::probe()
        .and_then(|caps| Display::open(&caps.device).ok())
        .is_some_and(|display| ExportedSurface::probe(&display).is_ok());
    if !exports {
        return eprintln!("skip, no export");
    }
    ASKED.set(0);
    LOST.set((3, 4));
    let channel = GpuFrameChannel::new();
    let dec = VaapiVp9Dec::new_zerocopy(Arc::clone(&channel)).with_settled(settled_losing);
    let mut h = Harness::with_pool(dec, 4096, 64);
    let mut frames = channel.take_rx().expect("the sink's end");
    h.start().expect("start");
    let mut shown = Vec::new();
    for (at, packet) in packets(FEATURES).into_iter().enumerate() {
        let mut buf = h.alloc(packet);
        buf.pts = Timestamp::from_nanos(at as u64);
        h.push(buf).expect("push");
        let mut out = h.drain_outputs();
        if at == 23 {
            out.extend(h.eos().expect("eos"));
        }
        for buf in out {
            let header = GpuFrameHeader::from_bytes(buf.memory.data()).expect("a header");
            drop(frames.take(header.token).expect("the frame of a token"));
            shown.push(buf.pts.0);
        }
    }
    let told = warnings(&mut h);
    assert!(told.is_empty(), "{told:?}");
    assert!(ASKED.get() > 24, "asked again after the loss");
    assert_eq!(shown, (0..24).collect::<Vec<u64>>());
}
