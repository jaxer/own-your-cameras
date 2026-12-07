//! Light filtering and hysteresis for the T821-B0 board.
const SAMPLES: usize = 128;
const DAY: u32 = 600;
const NIGHT: u32 = 800;

pub(super) struct LightWindow {
    samples: [u16; SAMPLES],
    next: usize,
    count: usize,
    total: u32,
}

impl LightWindow {
    pub fn new() -> Self {
        Self {
            samples: [0; SAMPLES],
            next: 0,
            count: 0,
            total: 0,
        }
    }

    pub fn sample(&mut self, value: u16, night: bool) -> bool {
        self.total -= u32::from(self.samples[self.next]);
        self.total += u32::from(value);
        self.samples[self.next] = value;
        self.next = (self.next + 1) % SAMPLES;
        self.count = (self.count + 1).min(SAMPLES);
        if self.count < SAMPLES {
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
}
