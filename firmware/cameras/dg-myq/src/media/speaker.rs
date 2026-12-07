//! Feed the Goke speaker's 20 ms DMA slots and drain its tail on silence.
use std::io;
use std::time::{Duration, Instant};

pub(super) const SAMPLES: usize = 160;
pub(super) const PERIOD: Duration = Duration::from_millis(20);
const SILENCE: [i16; SAMPLES] = [0; SAMPLES];
// Inactive r8850 DMA starts on the fifth queue request. It stops while
// one frame remains, so the queue must end with silence.
pub(super) const TAIL_FRAMES: u8 = 4;

pub(super) struct SpeakerQueue {
    samples: [i16; SAMPLES],
    tail: u8,
    next_tail: Instant,
    retry_until: Option<Instant>,
}

pub(super) struct SpeakerFrame<'a> {
    pub samples: &'a [i16; SAMPLES],
    pub silence: bool,
}

impl SpeakerQueue {
    pub fn new(now: Instant) -> Self {
        Self {
            samples: SILENCE,
            tail: 0,
            next_tail: now,
            retry_until: None,
        }
    }

    pub fn waiting_for_slot(&self, now: Instant) -> bool {
        self.retry_until.is_some_and(|deadline| now < deadline)
    }

    pub fn is_idle(&self) -> bool {
        self.retry_until.is_none() && self.tail == 0
    }

    pub fn next(
        &mut self,
        now: Instant,
        block: Option<&[i16]>,
    ) -> io::Result<Option<SpeakerFrame<'_>>> {
        if self.waiting_for_slot(now) {
            return Ok(Some(SpeakerFrame {
                samples: &self.samples,
                silence: false,
            }));
        }
        self.retry_until = None;
        if let Some(block) = block {
            if block.len() != SAMPLES {
                return Err(io::Error::other("unexpected Goke speaker block length"));
            }
            self.samples.copy_from_slice(block);
        } else {
            return Ok(
                (self.tail > 0 && now >= self.next_tail).then_some(SpeakerFrame {
                    samples: &SILENCE,
                    silence: true,
                }),
            );
        }
        Ok(Some(SpeakerFrame {
            samples: &self.samples,
            silence: false,
        }))
    }

    pub fn record_write(&mut self, now: Instant, silence: bool, accepted: bool) {
        self.next_tail = now + PERIOD;
        if accepted {
            self.tail = if silence { self.tail - 1 } else { TAIL_FRAMES };
            self.retry_until = None;
        } else if !silence && self.retry_until.is_none() {
            self.retry_until = Some(now + PERIOD);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_utterance_is_followed_by_enough_silence_to_start_and_drain_dma() {
        let start = Instant::now();
        let mut speaker = SpeakerQueue::new(start);
        let frame = speaker.next(start, Some(&[42; SAMPLES])).unwrap().unwrap();
        assert_eq!(frame.samples, &[42; SAMPLES]);
        speaker.record_write(start, false, true);
        let mut at = start + PERIOD;
        for accepted in [false, true, true, true, true] {
            assert!(
                speaker
                    .next(at - Duration::from_millis(1), None)
                    .unwrap()
                    .is_none()
            );
            let frame = speaker.next(at, None).unwrap().unwrap();
            assert!(frame.silence);
            assert_eq!(frame.samples, &SILENCE);
            speaker.record_write(at, true, accepted);
            at += PERIOD;
        }
        assert!(speaker.next(at, None).unwrap().is_none());
    }

    #[test]
    fn a_busy_slot_retries_the_same_speech_for_one_period() {
        let start = Instant::now();
        let mut speaker = SpeakerQueue::new(start);
        let filled_at = start;
        speaker.next(filled_at, Some(&[42; SAMPLES])).unwrap();
        speaker.record_write(filled_at, false, false);

        let retry = filled_at + Duration::from_millis(5);
        assert!(speaker.waiting_for_slot(retry));
        let frame = speaker.next(retry, None).unwrap().unwrap();
        assert_eq!(frame.samples, &[42; SAMPLES]);
        speaker.record_write(retry, false, false);

        let expired = filled_at + PERIOD;
        assert!(!speaker.waiting_for_slot(expired));
        assert!(speaker.next(expired, None).unwrap().is_none());
        assert!(speaker.is_idle());
    }
}
