//! Half-duplex microphone: while the speaker plays talk, and until its sound has died away, every
//! listener receives silence instead of the talker's echo. Muted samples are dropped, never replayed.
//!
//! The speaker thread records when the last audible talk frame will have been played
//! ([`sending_end`], then [`playback_end`]); the microphone thread asks [`muted`] and ramps its
//! gain with [`EchoMute`]. A deadline is a wrapping millisecond count, 0 for none.

/// Buffers in the audio output queue, as the device configures it.
const QUEUE_FRAMES: u32 = 6;
/// Playing time of one buffer.
const FRAME_MS: u32 = 40;
/// The longest a send to a full queue blocks.
const SEND_TIMEOUT_MS: u32 = 1000;

/// A talk frame is loud above this peak (-54 dBFS). The panel sends exact zeros between the house's words, and a
/// silent backchannel must not mute the visitor for the whole call.
pub const LOUD_PEAK: i32 = 64;

/// Whether a frame sent to the speaker is sound rather than the silence between words.
pub fn loud(frame: &[i16]) -> bool {
    frame.iter().any(|&s| (s as i32).abs() > LOUD_PEAK)
}

/// When the frame just sent will have been played: the queued buffers plus one, because the buffer
/// being played may already have left the count. A driver that cannot report its queue is taken to
/// have it full.
pub fn playback_end(now_ms: u64, queued_frames: Option<u32>) -> u32 {
    let frames = queued_frames
        .filter(|&n| n <= QUEUE_FRAMES)
        .unwrap_or(QUEUE_FRAMES);
    (now_ms as u32).wrapping_add((frames + 1) * FRAME_MS).max(1)
}

/// The deadline to hold while a send is in progress: it may block for its whole timeout behind a
/// full queue. [`playback_end`] replaces it as soon as the send returns.
pub fn sending_end(now_ms: u64) -> u32 {
    (now_ms as u32)
        .wrapping_add(SEND_TIMEOUT_MS + (QUEUE_FRAMES + 1) * FRAME_MS)
        .max(1)
}

/// Whether the microphone is silent at `now_ms`: until `hold_ms` after `playback_end`, the time the
/// sound takes to die away. A `hold_ms` of 0 turns muting off. A deadline is never more than half
/// the wrapping range ahead of the caller.
pub fn muted(now_ms: u64, playback_end: u32, hold_ms: u32) -> bool {
    hold_ms > 0
        && playback_end != 0
        && (playback_end
            .wrapping_add(hold_ms)
            .wrapping_sub(now_ms as u32) as i32)
            > 0
}

/// The microphone's gain, ramped over 5 ms between open and silent.
pub struct EchoMute {
    ramp: i32,
    gain: i32,
}

impl EchoMute {
    pub fn new(rate: u32) -> Self {
        let ramp = (rate / 200).max(1) as i32;
        Self { ramp, gain: ramp }
    }

    /// Applies the gain in place, moving it one step per sample toward silent (`muted`) or open.
    pub fn process(&mut self, samples: &mut [i16], muted: bool) {
        let target = if muted { 0 } else { self.ramp };
        if self.gain == target {
            if muted {
                samples.fill(0);
            }
            return;
        }
        for s in samples.iter_mut() {
            if self.gain < target {
                self.gain += 1;
            } else if self.gain > target {
                self.gain -= 1;
            }
            *s = (*s as i32 * self.gain / self.ramp) as i16;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_silence_between_words_is_not_loud() {
        assert!(!loud(&[0; 320]));
        assert!(!loud(&[64, -64, 10]));
        assert!(loud(&[0, 65, 0]));
        assert!(loud(&[-3000]));
    }

    #[test]
    fn turnaround_follows_the_observed_output_backlog() {
        let short = playback_end(10_000, Some(0));
        let full = playback_end(10_000, Some(6));
        assert!(muted(10_159, short, 120));
        assert!(!muted(10_160, short, 120));
        assert!(muted(10_399, full, 120));
        assert!(!muted(10_400, full, 120));
    }

    #[test]
    fn missing_or_invalid_driver_status_uses_the_bounded_capacity() {
        assert_eq!(playback_end(100, None), playback_end(100, Some(6)));
        assert_eq!(playback_end(100, Some(99)), playback_end(100, Some(6)));
        assert!(!muted(500, playback_end(100, None), 120));
    }

    #[test]
    fn a_blocking_send_stays_muted_then_the_measured_queue_shortens_it() {
        let provisional = sending_end(1000);
        assert!(muted(2000, provisional, 120));
        let measured = playback_end(1100, Some(1));
        assert!(muted(1299, measured, 120));
        assert!(!muted(1300, measured, 120));
        assert!(!muted(2400, provisional, 120));
    }

    #[test]
    fn no_talk_or_disabled_hold_never_mutes() {
        assert!(!muted(10_000, 0, 120));
        assert!(!muted(10_000, playback_end(10_000, Some(6)), 0));
    }

    #[test]
    fn turnaround_survives_the_millisecond_counter_wrapping() {
        let before = u32::MAX as u64 - 100;
        let end = playback_end(before, Some(6));
        assert!(muted(before + 399, end, 120));
        assert!(!muted(before + 400, end, 120));
    }

    #[test]
    fn muting_ramps_down_then_stays_silent_and_opens_with_a_ramp() {
        let mut m = EchoMute::new(8000); // 40-sample ramp
        let mut a = vec![1000i16; 320];
        m.process(&mut a, true);
        assert!(
            a[0] > 950 && a[0] < 1000,
            "first sample just under full: {}",
            a[0]
        );
        assert_eq!(a[39], 0);
        assert!(a[40..].iter().all(|&s| s == 0));
        let mut b = vec![1000i16; 320];
        m.process(&mut b, true);
        assert!(b.iter().all(|&s| s == 0));
        let mut c = vec![1000i16; 320];
        m.process(&mut c, false);
        assert!(c[0] > 0 && c[0] < 50);
        assert_eq!(c[39], 1000);
        assert!(c[40..].iter().all(|&s| s == 1000));
    }

    #[test]
    fn an_open_microphone_is_untouched() {
        let mut m = EchoMute::new(16000);
        let mut a: Vec<i16> = (0..640).map(|i| (i * 37 % 2000) as i16 - 1000).collect();
        let before = a.clone();
        m.process(&mut a, false);
        assert_eq!(a, before);
    }
}
