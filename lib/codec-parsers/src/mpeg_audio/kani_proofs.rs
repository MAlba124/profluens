use super::*;

#[kani::proof]
#[kani::unwind(2)]
fn mpeg_audio_header_parse_invariants() {
    let raw_buf: [u8; 4] = kani::any();
    let slice_len: usize = kani::any();
    kani::assume(slice_len <= raw_buf.len());

    let parsed = Header::parse(&raw_buf[..slice_len]);
    if slice_len < 4 {
        assert!(parsed.is_none());
    }

    if let Some(header) = parsed {
        assert!(slice_len == 4);
        assert!((1..=3).contains(&header.layer));
        assert!(header.sample_rate_hz > 0);
        assert!(header.bitrate_kbps != Some(0));
        assert!(matches!(header.channel_count(), 1 | 2));
        assert!(matches!(header.samples_per_frame(), 384 | 576 | 1152));
        assert!(header.same_stream(&header));

        let frame_len = header.frame_len();
        assert!(frame_len.is_some() == header.bitrate_kbps.is_some());
        if let Some(len) = frame_len {
            assert!(len >= 4);
        }

        let frame_bytes = header.frame_bytes();
        assert!(frame_bytes.is_some() == (header.bitrate_kbps.is_some() && header.layer != 1));
        if let Some((numerator, denominator)) = frame_bytes {
            assert!(denominator == u64::from(header.sample_rate_hz));
            assert!(denominator > 0);
            assert!(numerator > 0);
            let expected_len = (numerator / denominator) as usize + usize::from(header.padding);
            assert!(frame_len == Some(expected_len));
        }
    }

    kani::cover!(slice_len < 4 && parsed.is_none(), "short slice rejected");
    kani::cover!(slice_len == 4 && parsed.is_none(), "invalid 4-byte header rejected");
    kani::cover!(parsed.is_some_and(|hdr| hdr.bitrate_kbps.is_none()), "free format header");
    kani::cover!(
        parsed.is_some_and(|hdr| hdr.layer == 1 && !hdr.lsf && hdr.bitrate_kbps.is_some()),
        "mpeg1 layer 1"
    );
    kani::cover!(parsed.is_some_and(|hdr| hdr.layer == 2 && hdr.bitrate_kbps.is_some()), "layer 2");
    kani::cover!(
        parsed.is_some_and(|hdr| hdr.layer == 3 && !hdr.lsf && hdr.bitrate_kbps.is_some()),
        "mpeg1 layer 3"
    );
    kani::cover!(
        parsed.is_some_and(|hdr| hdr.layer == 3 && hdr.lsf && hdr.bitrate_kbps.is_some()),
        "lsf layer 3"
    );
}

#[kani::proof]
#[kani::unwind(8)]
fn mpeg_audio_next_frame_short_arbitrary() {
    let input_buf: [u8; 8] = kani::any();
    let input_len: usize = kani::any();
    kani::assume(input_len <= input_buf.len());
    let slice = &input_buf[..input_len];

    let framed = next_frame(slice);
    match framed {
        Framed::Frame { offset, header } => {
            let len = header.frame_len().unwrap();
            assert!(len >= 4);
            assert!(offset + len <= input_len);
            assert!(Header::parse(&slice[offset..]) == Some(header));
        }
        Framed::NeedMore { offset } => {
            assert!(offset + 4 <= input_len);
            let header = Header::parse(&slice[offset..]).unwrap();
            let len = header.frame_len().unwrap();
            assert!(len >= 4);
            assert!(offset + len > input_len);
        }
        Framed::NoSync => {}
    }

    kani::cover!(input_len < 4 && matches!(framed, Framed::NoSync), "short buffer no sync");
    kani::cover!(input_len >= 4 && matches!(framed, Framed::NoSync), "four or more bytes no sync");
    kani::cover!(matches!(framed, Framed::NeedMore { offset: 0 }), "need more at offset zero");
    kani::cover!(
        matches!(framed, Framed::NeedMore { offset } if offset > 0),
        "need more after skipped bytes"
    );
}

#[kani::proof]
#[kani::unwind(28)]
fn mpeg_audio_next_frame_complete_and_sync_check() {
    let mut input_buf = [0u8; 29];
    let header_pos: usize = kani::any();
    kani::assume(header_pos <= 2);

    // Non-sync prefix bytes before the candidate header.
    let prefix_byte: u8 = kani::any();
    kani::assume(prefix_byte != 0xFF);
    let mut idx = 0usize;
    while idx < header_pos {
        input_buf[idx] = prefix_byte;
        idx += 1;
    }

    let candidate_header: [u8; 4] = kani::any();
    input_buf[header_pos] = candidate_header[0];
    input_buf[header_pos + 1] = candidate_header[1];
    input_buf[header_pos + 2] = candidate_header[2];
    input_buf[header_pos + 3] = candidate_header[3];

    // Symbolic tail bytes at the end of a minimum-length (24 or 25 byte) frame.
    let tail_bytes: [u8; 3] = kani::any();
    input_buf[header_pos + 24] = tail_bytes[0];
    input_buf[header_pos + 25] = tail_bytes[1];
    input_buf[header_pos + 26] = tail_bytes[2];

    let input_len: usize = kani::any();
    kani::assume(input_len <= input_buf.len());
    let slice = &input_buf[..input_len];

    let framed = next_frame(slice);
    let mut frame_at_zero = false;
    let mut frame_after_junk = false;
    let mut frame_with_next_sync = false;
    let mut lone_frame_at_end = false;

    match framed {
        Framed::Frame { offset, header } => {
            let len = header.frame_len().unwrap();
            assert!(len >= 4);
            assert!(offset + len <= input_len);
            assert!(Header::parse(&slice[offset..]) == Some(header));
            let next_pos = offset + len;
            let confirmed_next = next_pos + 2 <= input_len
                && slice[next_pos] == 0xFF
                && slice[next_pos + 1] & 0xE0 == 0xE0;
            assert!(next_pos + 2 > input_len || confirmed_next);
            frame_at_zero = offset == 0;
            frame_after_junk = offset > 0;
            frame_with_next_sync = confirmed_next;
            lone_frame_at_end = next_pos == input_len;
        }
        Framed::NeedMore { offset } => {
            assert!(offset + 4 <= input_len);
            let header = Header::parse(&slice[offset..]).unwrap();
            let len = header.frame_len().unwrap();
            assert!(len >= 4);
            assert!(offset + len > input_len);
        }
        Framed::NoSync => {}
    }

    let leading_len = if header_pos + 4 <= input_len {
        Header::parse(&slice[header_pos..]).and_then(|hdr| hdr.frame_len())
    } else {
        None
    };
    let false_sync_rejected = matches!(framed, Framed::NoSync)
        && leading_len.is_some_and(|len| header_pos + len + 2 <= input_len);

    kani::cover!(frame_at_zero && lone_frame_at_end, "single complete frame at end");
    kani::cover!(frame_after_junk, "complete frame after junk prefix");
    kani::cover!(frame_with_next_sync, "frame confirmed by next sync");
    kani::cover!(matches!(framed, Framed::NeedMore { .. }), "partial frame needs more data");
    kani::cover!(false_sync_rejected, "false sync rejected when next sync missing");
}
