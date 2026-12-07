use crate::controls::AntiFlicker;

const TICKS_PER_SECOND: u32 = 512_000_000;
// Mode 39 starts at 2 rows and leaves 4 of the frame's 900 rows as margin.
const SHORTEST: u32 = 45_511;
const LONGEST: u32 = 20_388_978;
const MAX_GAIN_STEP: u8 = 4;
const NEUTRAL_LUMA: u32 = 120 * 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::media) struct Exposure {
    pub shutter: u32,
    pub gain_step: u8,
}

impl Exposure {
    pub fn fixed(flicker: AntiFlicker) -> Self {
        Self {
            shutter: flicker.shutter_ticks(),
            gain_step: 1,
        }
    }

    pub fn gain_request(self) -> u32 {
        // The stock driver expresses each 6 dB step in Q24.
        u32::from(self.gain_step) * (6 << 24)
    }

    pub fn with_flicker(self, flicker: AntiFlicker) -> Self {
        Self {
            shutter: shutter_for(self.shutter, flicker, TICKS_PER_SECOND / 2),
            ..self
        }
    }

    pub fn adjust(self, luma: u32, compensation: u8, flicker: AntiFlicker) -> Self {
        let target = luma_target(compensation);
        if target.abs_diff(luma) <= target / 12 {
            return self;
        }
        // Estimate exposure using a doubling for each 6 dB step. Bound the
        // correction from one frame and leave a band between gain changes.
        let total = self.effective_exposure();
        let needed = (total * u64::from(target) / u64::from(luma.max(1)))
            .clamp(total * 3 / 4, total * 5 / 4);
        let limit = u64::from(shutter_for(LONGEST, flicker, 0)) << self.gain_step;
        let gain_step = if needed > limit && self.gain_step < MAX_GAIN_STEP {
            self.gain_step + 1
        } else if needed * 16 <= limit * 7 && self.gain_step > 0 {
            self.gain_step - 1
        } else {
            self.gain_step
        };
        let rounding = if target > luma {
            TICKS_PER_SECOND - 1
        } else {
            0
        };
        let proposed = Self {
            shutter: shutter_for((needed >> gain_step) as u32, flicker, rounding),
            gain_step,
        };
        let next_total = proposed.effective_exposure();
        // Skip a whole light-cycle change when its estimated error would
        // exceed the current error. A black reading still needs recovery.
        let expected = u64::from(luma) * next_total / total;
        if luma == 0 || expected.abs_diff(u64::from(target)) < u64::from(target.abs_diff(luma)) {
            proposed
        } else {
            self
        }
    }

    #[cfg(any(test, all(target_os = "linux", target_arch = "arm")))]
    pub fn luma_at_max_exposure(self, luma: u32) -> u32 {
        let maximum = u64::from(LONGEST) << MAX_GAIN_STEP;
        u32::try_from(u64::from(luma) * maximum / self.effective_exposure()).unwrap_or(u32::MAX)
    }

    fn effective_exposure(self) -> u64 {
        u64::from(self.shutter) << self.gain_step
    }
}

fn luma_target(compensation: u8) -> u32 {
    let value = u32::from(compensation);
    if value <= 128 {
        NEUTRAL_LUMA * (128 + value) / 256
    } else {
        NEUTRAL_LUMA * (value - 1) / 127
    }
}

fn shutter_for(request: u32, flicker: AntiFlicker, rounding: u32) -> u32 {
    let ticks = request.clamp(SHORTEST, LONGEST);
    let cycles_per_second = match flicker {
        AntiFlicker::Off => return ticks,
        AntiFlicker::Hz50 => 100,
        AntiFlicker::Hz60 => 120,
    };
    let position = ticks * cycles_per_second;
    let nearest = (position + TICKS_PER_SECOND / 2) / TICKS_PER_SECOND;
    let cycles = if position.abs_diff(nearest * TICKS_PER_SECOND) <= cycles_per_second / 2 {
        nearest
    } else if position < TICKS_PER_SECOND {
        return ticks;
    } else {
        (position + rounding) / TICKS_PER_SECOND
    };
    let maximum = LONGEST * cycles_per_second / TICKS_PER_SECOND;
    (cycles.min(maximum) * TICKS_PER_SECOND + cycles_per_second / 2) / cycles_per_second
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_luma_across_shutter_and_gain_changes() {
        let maximum = Exposure {
            shutter: LONGEST,
            gain_step: MAX_GAIN_STEP,
        };
        let shorter = Exposure {
            shutter: LONGEST / 2,
            ..maximum
        };
        let lower_gain = Exposure {
            gain_step: MAX_GAIN_STEP - 1,
            ..maximum
        };
        assert_eq!(maximum.luma_at_max_exposure(1920), 1920);
        assert_eq!(shorter.luma_at_max_exposure(960), 1920);
        assert_eq!(lower_gain.luma_at_max_exposure(960), 1920);
    }

    #[test]
    fn compensates_around_a_neutral_target() {
        assert_eq!(
            (luma_target(0), luma_target(128), luma_target(255)),
            (960, 1920, 3840)
        );
        let fixed = Exposure::fixed(AntiFlicker::Off);
        let shorter = fixed.adjust(1920, 0, AntiFlicker::Off);
        assert!(shorter.effective_exposure() < fixed.effective_exposure());
        let neutral = fixed.adjust(1920, 128, AntiFlicker::Off);
        assert_eq!(neutral, fixed);
        let longer = fixed.adjust(1920, 255, AntiFlicker::Off);
        assert!(longer.effective_exposure() > fixed.effective_exposure());
    }

    #[test]
    fn bounds_dark_and_bright_exposure_without_changing_frame_length() {
        let fixed = Exposure::fixed(AntiFlicker::Off);
        let mut dark = fixed;
        for _ in 0..64 {
            dark = dark.adjust(0, 128, AntiFlicker::Off);
        }
        assert_eq!(
            dark,
            Exposure {
                shutter: LONGEST,
                gain_step: 4
            }
        );
        assert_eq!(dark.gain_request(), 24 << 24);
        for _ in 0..64 {
            dark = dark.adjust(16_383, 128, AntiFlicker::Off);
        }
        assert_eq!(
            dark,
            Exposure {
                shutter: SHORTEST,
                gain_step: 0
            }
        );
    }

    #[test]
    fn quantizes_long_exposures_to_whole_light_cycles() {
        let exposure = Exposure {
            shutter: 19_000_000,
            gain_step: 1,
        };
        assert_eq!(exposure.with_flicker(AntiFlicker::Hz50).shutter, 15_360_000);
        assert_eq!(exposure.with_flicker(AntiFlicker::Hz60).shutter, 17_066_667);
        assert_eq!(shutter_for(2_000_000, AntiFlicker::Hz50, 0), 2_000_000);
        assert_eq!(shutter_for(4_266_666, AntiFlicker::Hz60, 0), 4_266_666);
        assert_eq!(shutter_for(8_533_333, AntiFlicker::Hz60, 0), 8_533_333);
        assert_eq!(
            shutter_for(4_266_667, AntiFlicker::Hz60, TICKS_PER_SECOND - 1),
            4_266_667,
        );
        let start = Exposure::fixed(AntiFlicker::Hz50);
        assert_eq!(
            start.adjust(3_840, 128, AntiFlicker::Hz50).shutter,
            5_120_000
        );
        assert_eq!(
            start.adjust(1_000, 128, AntiFlicker::Hz50).shutter,
            15_360_000
        );
        assert_eq!(start.adjust(1_600, 128, AntiFlicker::Hz50), start);
    }
}
