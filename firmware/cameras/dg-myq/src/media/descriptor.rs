//! Decode data bounds from the stock r8850 bitstream descriptor.
use std::io;

pub(super) const DESCRIPTOR_WORDS: usize = 14;
pub(super) const MAX_ACCESS_UNIT: usize = 768 * 1024;
const MAIN_STREAM: u8 = 0;
const DSP_CLOCK_WRAP: u32 = 1 << 30;
const MAX_CLOCK_OFFSET_US: u64 = 500_000;
const RTP_TICK_US: u64 = 12; // 1/90,000 s, rounded up.

/// Return an offset in the first view of the ring and a byte count that can wrap.
pub(super) fn frame_bounds(
    descriptor: &[u32; DESCRIPTOR_WORDS],
    base: u32,
    ring_bytes: usize,
    stream: u8,
) -> io::Result<Option<(usize, usize)>> {
    let flags = descriptor[4].to_le_bytes();
    let size = ((descriptor[3] >> 8) & 0x7f_ffff) as usize;
    // Stock userspace also drops the low status bit on H.264 records.
    let status_mask = if stream == MAIN_STREAM { 3 } else { 2 };
    if flags[1] != stream || flags[2] & status_mask != 0 || size == 0 {
        return Ok(None);
    }

    let offset = descriptor[2]
        .checked_sub(base)
        .map(|offset| offset as usize)
        .filter(|offset| *offset < ring_bytes)
        .ok_or_else(|| io::Error::other("encoded frame address is outside the bitstream ring"))?;
    if size > ring_bytes || size > MAX_ACCESS_UNIT {
        return Err(io::Error::other("encoded frame exceeds the capture limit"));
    }
    Ok(Some((offset, size)))
}

pub(super) fn stream_id(descriptor: &[u32; DESCRIPTOR_WORDS]) -> u8 {
    descriptor[4].to_le_bytes()[1]
}

#[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
pub(super) fn clock_ticks(descriptor: &[u32; DESCRIPTOR_WORDS]) -> u32 {
    descriptor[1]
}

/// Align the 90 kHz DSP picture clock with the host's monotonic media epoch.
#[derive(Default)]
pub(super) struct CaptureClock {
    previous_ticks: Option<u32>,
    elapsed_ticks: u64,
    origin_us: u64,
    last_us: u64,
}

impl CaptureClock {
    pub fn stamp(&mut self, ticks: u32, arrival_us: u64) -> u64 {
        let valid = ticks < DSP_CLOCK_WRAP;
        if valid && let Some(previous) = self.previous_ticks {
            let step = ticks.wrapping_sub(previous) & (DSP_CLOCK_WRAP - 1);
            if (1..DSP_CLOCK_WRAP / 2).contains(&step) {
                let elapsed = self.elapsed_ticks + u64::from(step);
                let pts = self.origin_us + elapsed * 100 / 9;
                if pts.abs_diff(arrival_us) <= MAX_CLOCK_OFFSET_US {
                    self.elapsed_ticks = elapsed;
                    self.previous_ticks = Some(ticks);
                    self.last_us = pts;
                    return pts;
                }
            }
        }
        // Anchor or recover from a repeated, missing, or reset DSP timestamp.
        // Give each picture its own RTP tick if the encoder was ahead of the host.
        let pts = arrival_us.max(self.last_us.saturating_add(RTP_TICK_US));
        self.previous_ticks = valid.then_some(ticks);
        self.elapsed_ticks = 0;
        self.origin_us = pts;
        self.last_us = pts;
        pts
    }

    pub fn last(&self) -> u64 {
        self.last_us
    }
}

/// Return the valid JPEG length, excluding any encoder padding after EOI.
pub(super) fn jpeg_length(bytes: &[u8]) -> Option<usize> {
    if !bytes.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut offset = 2;
    let mut in_scan = false;
    let mut saw_scan = false;
    loop {
        if in_scan {
            offset += bytes.get(offset..)?.iter().position(|byte| *byte == 0xff)?;
        }
        if *bytes.get(offset)? != 0xff {
            return None;
        }
        while bytes.get(offset) == Some(&0xff) {
            offset += 1;
        }
        let marker = *bytes.get(offset)?;
        offset += 1;
        match marker {
            0x00 | 0xd0..=0xd7 if in_scan => continue,
            0xd9 => return saw_scan.then_some(offset),
            0x00 | 0xd0..=0xd8 => return None,
            0x01 => in_scan = false,
            _ => {
                let length = usize::from(u16::from_be_bytes([
                    *bytes.get(offset)?,
                    *bytes.get(offset + 1)?,
                ]));
                if length < 2 || length > bytes.len() - offset {
                    return None;
                }
                offset += length;
                in_scan = marker == 0xda;
                saw_scan |= in_scan;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_accepts_wrapped_frames_and_ignores_the_high_length_flag() {
        let mut frame = [0; DESCRIPTOR_WORDS];
        let ring_bytes = 16_384;
        let base = 0x10000;
        frame[2] = base + ring_bytes as u32 - 40;
        frame[3] = 0x8000_0000 | (48 << 8) | 5;
        assert_eq!(
            frame_bounds(&frame, base, ring_bytes, 0).unwrap(),
            Some((ring_bytes - 40, 48))
        );
        frame[2] += 40;
        assert!(frame_bounds(&frame, base, ring_bytes, 0).is_err());
    }

    #[test]
    fn control_records_and_other_streams_do_not_expose_a_pointer() {
        let mut frame = [0; DESCRIPTOR_WORDS];
        frame[3] = 48 << 8;
        assert!(frame_bounds(&frame, 0x10000, 16_384, 0).is_err());
        frame[4] = u32::from_le_bytes([0, 0, 2, 0]);
        assert_eq!(frame_bounds(&frame, 0x10000, 16_384, 0).unwrap(), None);
        frame[4] = u32::from_le_bytes([0, 0, 1, 0]);
        assert_eq!(frame_bounds(&frame, 0x10000, 16_384, 0).unwrap(), None);
        frame[4] = u32::from_le_bytes([0, 1, 0, 0]);
        assert_eq!(frame_bounds(&frame, 0x10000, 16_384, 0).unwrap(), None);
    }

    #[test]
    fn snapshot_stream_has_independent_bounds() {
        let mut frame = [0; DESCRIPTOR_WORDS];
        frame[2] = 0x10020;
        frame[3] = 48 << 8;
        frame[4] = u32::from_le_bytes([0, 3, 1, 0]);
        assert_eq!(stream_id(&frame), 3);
        assert_eq!(frame_bounds(&frame, 0x10000, 16_384, 0).unwrap(), None);
        assert_eq!(
            frame_bounds(&frame, 0x10000, 16_384, 3).unwrap(),
            Some((32, 48))
        );
    }

    #[test]
    fn timestamps_keep_the_encoder_cadence_across_wrap_and_recover_from_resets() {
        let mut clock = CaptureClock::default();
        let mut descriptor = [0; DESCRIPTOR_WORDS];
        descriptor[1] = DSP_CLOCK_WRAP - 3600;
        assert_eq!(clock.stamp(clock_ticks(&descriptor), 1_000_000), 1_000_000);
        assert_eq!(clock.stamp(0, 1_060_000), 1_040_000);
        assert_eq!(clock.stamp(3600, 1_061_000), 1_080_000);
        assert_eq!(clock.stamp(42, 1_070_000), 1_080_012);
        assert_eq!(clock.stamp(3642, 1_110_000), 1_120_012);
        assert_eq!(clock.stamp(3642, 1_140_000), 1_140_000);
        assert_eq!(clock.stamp(u32::MAX, 1_160_000), 1_160_000);
        assert_eq!(clock.stamp(97, 1_201_000), 1_201_000);
        assert_eq!(clock.stamp(3697, 2_000_000), 2_000_000);
        assert_eq!(clock.last(), 2_000_000);
    }

    #[test]
    fn jpeg_ends_at_the_marker_outside_segments_and_ignores_trailing_bytes() {
        let jpeg = [
            0xff, 0xd8, // SOI
            0xff, 0xe1, 0, 4, 0xff, 0xd9, // Embedded EOI bytes in APP1.
            0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0, // SOS header.
            0x04, 0xff, 0x00, 0xd9, 0xff, 0xd0, // Stuffed FF and restart.
            0xff, 0xd9, // EOI
            0, 0xff, 0xd9, // Ring padding.
        ];
        let end = jpeg.len() - 3;
        assert_eq!(jpeg_length(&jpeg), Some(end));
        assert_eq!(jpeg_length(&jpeg[..end - 1]), None);
        assert_eq!(jpeg_length(&[0xff, 0xd8, 0xff, 0xd9]), None);
        assert_eq!(jpeg_length(&[0xff, 0xd8, 0xff, 0xe1, 0, 6]), None);
    }
}
