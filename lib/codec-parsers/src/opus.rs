//! The Opus packet header (RFC 6716).

/// The most samples a packet holds, 120 ms at 48 kHz (RFC 6716 section 3.2.5).
const PACKET_SAMPLES_MAX: u32 = 5760;

/// The samples one packet decodes to at 48 kHz, from its TOC byte and frame count (RFC 6716
/// section 3.1). None for a packet without frames or with more than 120 ms of them.
pub fn packet_samples(packet: &[u8]) -> Option<u32> {
    let toc = *packet.first()?;
    let config = toc >> 3;
    // Table 2 of RFC 6716, frame sizes in 48 kHz samples.
    let frame = match config {
        0..=11 => [480, 960, 1920, 2880][usize::from(config & 3)],
        12..=15 => [480, 960][usize::from(config & 1)],
        _ => [120, 240, 480, 960][usize::from(config & 3)],
    };
    let frames = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u32::from(*packet.get(1)? & 0x3F),
    };
    let samples = frame * frames;
    (frames > 0 && samples <= PACKET_SAMPLES_MAX).then_some(samples)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_durations() {
        assert_eq!(packet_samples(&[31 << 3]), Some(960));
        assert_eq!(packet_samples(&[(31 << 3) | 1]), Some(1920));
        assert_eq!(packet_samples(&[(31 << 3) | 3, 3]), Some(2880));
        assert_eq!(packet_samples(&[0]), Some(480));
        assert_eq!(packet_samples(&[13 << 3]), Some(960));
        assert_eq!(packet_samples(&[16 << 3]), Some(120));
        assert_eq!(packet_samples(&[]), None);
        assert_eq!(packet_samples(&[(31 << 3) | 3]), None);
        assert_eq!(packet_samples(&[(31 << 3) | 3, 0]), None);
        assert_eq!(packet_samples(&[(31 << 3) | 3, 7]), None);
    }
}
