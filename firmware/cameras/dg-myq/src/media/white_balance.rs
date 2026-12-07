//! JXH42 white balance using the owner's sensor calibration.
use crate::controls::WhiteBalance;
use std::io;

const TUNING_RECORD: usize = 0xbe84;
const TUNING_BYTES: usize = 0x2c4;
const UNITY: u32 = 1024;
const CALIBRATED_PRESETS: usize = 12;
const REGION_START: usize = 146;
const REGION_BYTES: usize = 26;
const INDOOR_RANGE: usize = 666;
const INDOOR_REGIONS: usize = 6;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ColorGains([u32; 3]);

impl ColorGains {
    pub fn request(self) -> [u32; 5] {
        let [red, green, blue] = self.0.map(|gain| gain << 6);
        // The driver copies four Bayer gains in R, Gr, Gb, B order.
        [red, green, green, blue, 0]
    }

    pub fn approach(self, desired: Self) -> Self {
        Self(std::array::from_fn(|channel| {
            let current = self.0[channel];
            let target = desired.0[channel];
            if current.abs_diff(target) <= 8 {
                current
            } else {
                (3 * current + target + 2) / 4
            }
        }))
    }
}

#[derive(Clone, Copy)]
struct Illuminant {
    limits: [i16; 12],
    priority: i16,
}

impl Illuminant {
    fn contains(self, red: u32, blue: u32) -> bool {
        let [
            r_min,
            r_max,
            b_min,
            b_max,
            slope1,
            offset1,
            slope2,
            offset2,
            slope3,
            offset3,
            slope4,
            offset4,
        ] = self.limits.map(i32::from);
        let (red, blue) = (red as i32, blue as i32);
        let bound = |slope, offset| slope * red / UNITY as i32 + offset;
        self.priority > 0
            && (r_min..=r_max).contains(&red)
            && (b_min..=b_max).contains(&blue)
            && (bound(slope1, offset1)..=bound(slope2, offset2)).contains(&blue)
            && (bound(slope3, offset3)..=bound(slope4, offset4)).contains(&blue)
    }
}

pub(super) struct Calibration {
    gains: [ColorGains; CALIBRATED_PRESETS],
    indoor: [Illuminant; INDOOR_REGIONS],
}

impl Calibration {
    pub fn from_stock(sensor: &[u8]) -> io::Result<Self> {
        let invalid = || io::Error::other("unexpected JXH42 white balance calibration");
        let body = sensor
            .get(TUNING_RECORD + 8..TUNING_RECORD + 8 + TUNING_BYTES)
            .ok_or_else(invalid)?;
        if !sensor.starts_with(b"GKTU")
            || sensor[TUNING_RECORD..TUNING_RECORD + 8] != [0x53, 0xba, 0, 0, 0xc4, 2, 0, 0]
            || body[INDOOR_RANGE..INDOOR_RANGE + 2] != [0, INDOOR_REGIONS as u8]
        {
            return Err(invalid());
        }

        let gains = std::array::from_fn(|preset| {
            ColorGains(std::array::from_fn(|channel| {
                let offset = preset * 12 + channel * 4;
                u32::from_le_bytes(body[offset..offset + 4].try_into().unwrap())
            }))
        });
        if gains
            .iter()
            .flat_map(|preset| preset.0)
            .any(|gain| !(1..=4095).contains(&gain))
        {
            return Err(invalid());
        }

        let indoor = std::array::from_fn(|index| {
            let start = REGION_START + REGION_BYTES * index;
            let word = |word| {
                let offset = start + 2 * word;
                i16::from_le_bytes(body[offset..offset + 2].try_into().unwrap())
            };
            Illuminant {
                limits: std::array::from_fn(word),
                priority: word(12),
            }
        });
        Ok(Self { gains, indoor })
    }

    pub fn preset(&self, mode: WhiteBalance) -> ColorGains {
        // The mode IDs here index the stock JXH42 calibration record.
        let index = match mode {
            WhiteBalance::Auto => 0,
            WhiteBalance::Incandescent => 1,
            WhiteBalance::Daylight4000 => 2,
            WhiteBalance::Daylight5000 => 3,
            WhiteBalance::Daylight => 4,
            WhiteBalance::Cloudy => 5,
            WhiteBalance::Fluorescent => 7,
            WhiteBalance::FluorescentHigh => 8,
        };
        self.gains[index]
    }

    pub fn estimate(&self, awb_tiles: &[[u8; 10]]) -> Option<ColorGains> {
        let mut votes = [(0u32, 0u32, 0u32); INDOOR_REGIONS];
        for tile in awb_tiles {
            let channel = |offset| u32::from(u16::from_le_bytes([tile[offset], tile[offset + 1]]));
            let (red, green, blue) = (channel(0), channel(2), channel(4));
            // The common tile area and shift cancel in a ratio. Ignore very
            // dark or saturated sums before selecting a calibrated region.
            if ![red, green, blue]
                .into_iter()
                .all(|v| (64..65_535).contains(&v))
            {
                continue;
            }
            let (red_gain, blue_gain) = (green * UNITY / red, green * UNITY / blue);
            let region = self
                .indoor
                .iter()
                .enumerate()
                .filter(|(_, region)| region.contains(red_gain, blue_gain))
                .max_by_key(|&(_, region)| region.priority);
            if let Some((index, _)) = region {
                let (count, red, blue) = &mut votes[index];
                *count += 1;
                *red += red_gain;
                *blue += blue_gain;
            }
        }
        // Use the strongest coherent group in mixed light, and hold the
        // previous correction when a scene has too few plausible neutral tiles.
        let (count, red, blue) = votes.into_iter().max_by_key(|&(count, _, _)| count)?;
        (count >= 3).then(|| ColorGains([red / count, UNITY, blue / count]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_only_from_plausible_neutral_tiles() {
        let calibration = Calibration {
            gains: [ColorGains([1800, 1024, 1500]); CALIBRATED_PRESETS],
            indoor: [Illuminant {
                limits: [1700, 1900, 1400, 1600, 0, 1400, 0, 1600, 0, 1400, 0, 1600],
                priority: 1,
            }; INDOOR_REGIONS],
        };
        let tile = |channels: [u16; 3]| {
            let mut tile = [0; 10];
            for (field, value) in tile.chunks_exact_mut(2).zip(channels) {
                field.copy_from_slice(&value.to_le_bytes());
            }
            tile
        };
        let neutral = tile([3200, 5600, 3800]);
        let colored = tile([6000, 3200, 3000]);
        let saturated = tile([4000, 65_535, 2000]);
        assert_eq!(
            calibration.estimate(&[colored, neutral, neutral, saturated]),
            None
        );
        let estimate = calibration
            .estimate(&[colored, neutral, neutral, neutral])
            .unwrap();
        assert_eq!(estimate, ColorGains([1792, 1024, 1509]));
        assert_eq!(estimate.request(), [114688, 65536, 65536, 96576, 0]);
        assert_eq!(
            calibration
                .preset(WhiteBalance::Daylight)
                .approach(estimate),
            ColorGains([1800, 1024, 1502]),
        );
    }

    #[test]
    fn rejects_missing_or_invalid_calibration_records() {
        let mut sensor = vec![0; TUNING_RECORD + 8 + TUNING_BYTES];
        sensor[..4].copy_from_slice(b"GKTU");
        assert!(Calibration::from_stock(&sensor).is_err());
        sensor[TUNING_RECORD..TUNING_RECORD + 8]
            .copy_from_slice(&[0x53, 0xba, 0, 0, 0xc4, 2, 0, 0]);
        sensor[TUNING_RECORD + 8 + INDOOR_RANGE + 1] = INDOOR_REGIONS as u8;
        assert!(Calibration::from_stock(&sensor).is_err());
        for (index, gain) in sensor[TUNING_RECORD + 8..][..CALIBRATED_PRESETS * 12]
            .chunks_exact_mut(4)
            .enumerate()
        {
            gain.copy_from_slice(&(1024 + index as u32).to_le_bytes());
        }
        let tuning = Calibration::from_stock(&sensor).unwrap();
        assert_eq!(
            tuning.preset(WhiteBalance::Fluorescent),
            ColorGains([1045, 1046, 1047])
        );
    }
}
