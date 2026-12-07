//! Light filtering and hysteresis for the T821-B0 board.
use std::time::{Duration, Instant};

const SAMPLES: usize = 128;
const DAY: u32 = 600;
const NIGHT: u32 = 800;
const DARK_LUMA: u32 = 960;
const BRIGHT_LUMA: u32 = 7680;
const DARK_HOLD: Duration = Duration::from_secs(5);
const PROBE_INTERVAL: Duration = Duration::from_secs(20);
const PROBE_SETTLE: Duration = Duration::from_millis(500);
const PROBE_TIMEOUT: Duration = Duration::from_millis(1400);

struct LightWindow {
    samples: [u16; SAMPLES],
    next: usize,
    count: usize,
    total: u32,
}

impl LightWindow {
    fn new() -> Self {
        Self {
            samples: [0; SAMPLES],
            next: 0,
            count: 0,
            total: 0,
        }
    }

    fn is_ready(&self) -> bool {
        self.count == SAMPLES
    }

    fn sample(&mut self, value: u16, night: bool) -> bool {
        self.total -= u32::from(self.samples[self.next]);
        self.total += u32::from(value);
        self.samples[self.next] = value;
        self.next = (self.next + 1) % SAMPLES;
        self.count = (self.count + 1).min(SAMPLES);
        if !self.is_ready() {
            return night;
        }
        let average = self.total / SAMPLES as u32;
        if night {
            average > DAY
        } else {
            average >= NIGHT
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct LightSample {
    pub at: Instant,
    pub luma_at_max_exposure: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LightAction {
    Position(bool),
    Lamp(bool),
}

pub(super) struct AutomaticLight {
    window: LightWindow,
    image: ImageLight,
}

impl AutomaticLight {
    pub(super) fn new() -> Self {
        Self {
            window: LightWindow::new(),
            image: ImageLight::new(),
        }
    }

    pub(super) fn sample_photocell(
        &mut self,
        value: Option<u16>,
        night: bool,
    ) -> Option<LightAction> {
        let Some(value) = value else {
            self.window = LightWindow::new();
            return None;
        };
        let next = self.window.sample(value, night);
        if !self.window.is_ready() {
            return None;
        }
        let restore_lamp = self.image.reset();
        if next != night {
            return Some(LightAction::Position(next));
        }
        restore_lamp.then_some(LightAction::Lamp(night))
    }

    pub(super) fn poll_image(
        &mut self,
        now: Instant,
        night: bool,
        sample: Option<LightSample>,
    ) -> Option<LightAction> {
        if self.window.is_ready() {
            return None;
        }
        self.image.poll(now, night, sample)
    }
}

enum NightProbe {
    Idle,
    Waiting(Instant),
    Measuring(Instant),
}

struct ImageLight {
    dark_since: Option<Instant>,
    probe: NightProbe,
}

impl ImageLight {
    fn new() -> Self {
        Self {
            dark_since: None,
            probe: NightProbe::Idle,
        }
    }

    fn reset(&mut self) -> bool {
        let restore_lamp = matches!(self.probe, NightProbe::Measuring(_));
        *self = Self::new();
        restore_lamp
    }

    fn poll(
        &mut self,
        now: Instant,
        night: bool,
        sample: Option<LightSample>,
    ) -> Option<LightAction> {
        if !night {
            self.probe = NightProbe::Idle;
            let Some(sample) = sample.filter(|sample| sample.luma_at_max_exposure <= DARK_LUMA)
            else {
                self.dark_since = None;
                return None;
            };
            let since = *self.dark_since.get_or_insert(sample.at);
            if sample.at.saturating_duration_since(since) >= DARK_HOLD {
                self.dark_since = None;
                return Some(LightAction::Position(true));
            }
            return None;
        }

        self.dark_since = None;
        match self.probe {
            NightProbe::Idle => self.probe = NightProbe::Waiting(now + PROBE_INTERVAL),
            NightProbe::Waiting(at) if now >= at && sample.is_some() => {
                self.probe = NightProbe::Measuring(now);
                return Some(LightAction::Lamp(false));
            }
            NightProbe::Measuring(off_at) => {
                // The camera's own illuminator must be off for the daylight reading.
                if let Some(sample) = sample.filter(|sample| sample.at >= off_at + PROBE_SETTLE) {
                    self.probe = NightProbe::Waiting(now + PROBE_INTERVAL);
                    return Some(if sample.luma_at_max_exposure >= BRIGHT_LUMA {
                        LightAction::Position(false)
                    } else {
                        LightAction::Lamp(true)
                    });
                }
                if now >= off_at + PROBE_TIMEOUT {
                    self.probe = NightProbe::Waiting(now + PROBE_INTERVAL);
                    return Some(LightAction::Lamp(true));
                }
            }
            NightProbe::Waiting(_) => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_for_the_full_window_and_uses_both_thresholds() {
        let mut light = LightWindow::new();
        let mut night = false;
        for _ in 1..SAMPLES {
            assert!(!light.sample(800, night));
        }
        night = light.sample(800, night);
        assert!(night);
        for (value, expected) in [(700, true), (600, false), (700, false), (800, true)] {
            for _ in 0..SAMPLES {
                night = light.sample(value, night);
            }
            assert_eq!(night, expected, "stable sample of {value}");
        }
    }

    #[test]
    fn intermittent_photocell_does_not_interrupt_image_fallback() {
        let mut light = AutomaticLight::new();
        let start = Instant::now();
        for elapsed in 0..=DARK_HOLD.as_secs() {
            let at = start + Duration::from_secs(elapsed);
            assert_eq!(light.sample_photocell(Some(1022), false), None);
            let image = Some(LightSample {
                at,
                luma_at_max_exposure: DARK_LUMA,
            });
            let expected = (at == start + DARK_HOLD).then_some(LightAction::Position(true));
            assert_eq!(light.poll_image(at, false, image), expected);
            assert_eq!(light.sample_photocell(None, false), None);
        }

        for _ in 1..SAMPLES {
            assert_eq!(light.sample_photocell(Some(600), true), None);
        }
        assert_eq!(
            light.sample_photocell(Some(600), true),
            Some(LightAction::Position(false))
        );
    }

    #[test]
    fn image_fallback_requires_sustained_darkness_and_an_unlit_daylight_sample() {
        let mut light = ImageLight::new();
        let start = Instant::now();
        let sample = |at, luma_at_max_exposure| {
            Some(LightSample {
                at,
                luma_at_max_exposure,
            })
        };
        assert_eq!(light.poll(start, false, sample(start, DARK_LUMA)), None);
        let later = start + DARK_HOLD;
        assert_eq!(light.poll(later, false, sample(start, DARK_LUMA)), None);
        assert_eq!(
            light.poll(later, false, sample(later, DARK_LUMA)),
            Some(LightAction::Position(true))
        );
        assert_eq!(light.poll(later, true, sample(later, BRIGHT_LUMA)), None);
        let off = later + PROBE_INTERVAL;
        assert_eq!(
            light.poll(off, true, sample(off, BRIGHT_LUMA)),
            Some(LightAction::Lamp(false))
        );
        assert_eq!(
            light.poll(off + PROBE_SETTLE, true, sample(off, BRIGHT_LUMA)),
            None
        );
        let ready = off + PROBE_SETTLE;
        assert_eq!(
            light.poll(ready, true, sample(ready, BRIGHT_LUMA)),
            Some(LightAction::Position(false))
        );
    }

    #[test]
    fn a_dark_or_unavailable_probe_restores_the_lamp() {
        let mut light = ImageLight::new();
        let start = Instant::now();
        let sample = |at| {
            Some(LightSample {
                at,
                luma_at_max_exposure: 10,
            })
        };
        assert_eq!(light.poll(start, true, sample(start)), None);
        let mut off = start + PROBE_INTERVAL;
        assert_eq!(
            light.poll(off, true, sample(off)),
            Some(LightAction::Lamp(false))
        );
        let ready = off + PROBE_SETTLE;
        assert_eq!(
            light.poll(ready, true, sample(ready)),
            Some(LightAction::Lamp(true))
        );
        off = ready + PROBE_INTERVAL;
        assert_eq!(light.poll(off, true, None), None);
        assert_eq!(
            light.poll(off, true, sample(off)),
            Some(LightAction::Lamp(false))
        );
        let timeout = off + PROBE_TIMEOUT;
        assert_eq!(
            light.poll(timeout, true, None),
            Some(LightAction::Lamp(true))
        );
        assert!(!light.reset());
        assert_eq!(light.poll(timeout, true, sample(timeout)), None);
        off = timeout + PROBE_INTERVAL;
        assert_eq!(
            light.poll(off, true, sample(off)),
            Some(LightAction::Lamp(false))
        );
        assert!(light.reset());
        assert!(!light.reset());
    }
}
