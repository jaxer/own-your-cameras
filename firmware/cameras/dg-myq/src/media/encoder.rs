//! Main H.264 stream settings for the stock r8850 encoder.

use crate::controls::SENSOR_FPS;

pub(super) const MAIN: u32 = 1;

pub(super) fn main_interval(fps: u8) -> [u32; 2] {
    let ratio = if fps == SENSOR_FPS {
        [60, 60, 0, 0] // Stock ratio for the full sensor rate.
    } else {
        [fps, SENSOR_FPS, 0, 0]
    };
    [MAIN, u32::from_le_bytes(ratio)]
}

pub(super) fn interval_fps(interval: u32) -> Option<u32> {
    let [numerator, denominator, ..] = interval.to_le_bytes();
    let scaled = u32::from(SENSOR_FPS) * u32::from(numerator);
    let denominator = u32::from(denominator);
    if numerator == 0 || denominator == 0 || u32::from(numerator) > denominator {
        return None;
    }
    scaled
        .is_multiple_of(denominator)
        .then(|| scaled / denominator)
}

pub(super) fn rate_control(bitrate_kbps: u32) -> [u32; 5] {
    let bps = bitrate_kbps * 1000;
    // Keep the stock 2:3 ratio between the VBR minimum and maximum.
    [MAIN, 1, bps, bps * 2 / 3, bps]
}

#[repr(C, align(4))]
pub(super) struct H264([u8; 108]);

#[repr(C, align(4))]
pub(super) struct Quantizers([u8; 16]);

impl H264 {
    pub(super) fn query() -> Self {
        let mut settings = Self([0; 108]);
        settings.0[..4].copy_from_slice(&MAIN.to_le_bytes());
        settings
    }

    pub(super) fn configure(&mut self, bitrate_kbps: u32, gop: u16) {
        let bytes = &mut self.0;
        bytes[..4].copy_from_slice(&MAIN.to_le_bytes());
        bytes[4..8].copy_from_slice(&(bitrate_kbps * 1000).to_le_bytes());
        // Stock GOP M, GOP N, IDR interval, GOP mode, and profile.
        bytes[44..46].copy_from_slice(&1u16.to_le_bytes());
        bytes[46..48].copy_from_slice(&gop.to_le_bytes());
        bytes[48..50].copy_from_slice(&[1, 0]);
        bytes[50] = 4; // Stock VBR method.
        bytes[54] = 0;
        stock_quantizers(&mut bytes[60..69]);
    }
}

impl Quantizers {
    pub(super) fn query() -> Self {
        let mut settings = Self([0; 16]);
        settings.0[..4].copy_from_slice(&MAIN.to_le_bytes());
        settings
    }

    pub(super) fn use_stock_defaults(&mut self) {
        self.0[..4].copy_from_slice(&MAIN.to_le_bytes());
        stock_quantizers(&mut self.0[4..13]);
    }
}

fn stock_quantizers(bytes: &mut [u8]) {
    // Keep the driver's maxima and use the stock I, P and B frame minima
    // wherever they fit inside those bounds.
    bytes[0] = 14.min(bytes[1]);
    bytes[2] = 17.min(bytes[3]);
    bytes[4] = 21.min(bytes[5]);
    bytes[6..9].copy_from_slice(&[3, 5, 2]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_frame_rates_round_trip_through_driver_ratios() {
        for fps in 1..=SENSOR_FPS {
            let [mask, interval] = main_interval(fps);
            assert_eq!(mask, MAIN);
            assert_eq!(interval_fps(interval), Some(u32::from(fps)));
        }
        assert_eq!(main_interval(25)[1].to_le_bytes(), [60, 60, 0, 0]);
        assert_eq!(interval_fps(0), None);
        assert_eq!(interval_fps(u32::from_le_bytes([7, 60, 0, 0])), None);
        assert_eq!(interval_fps(u32::from_le_bytes([26, 25, 0, 0])), None);
    }

    #[test]
    fn stock_settings_preserve_driver_owned_fields() {
        assert_eq!(rate_control(1200), [1, 1, 1_200_000, 800_000, 1_200_000]);
        assert_eq!(size_of::<H264>(), 108);
        assert_eq!(size_of::<Quantizers>(), 16);

        let mut h264 = H264::query();
        let mut quantizers = Quantizers::query();
        h264.0[60..69].copy_from_slice(&[1, 51, 1, 49, 1, 48, 1, 1, 1]);
        quantizers.0[4..13].copy_from_slice(&h264.0[60..69]);
        h264.0[90] = 7;
        quantizers.0[13] = 8;
        h264.configure(1200, 50);
        quantizers.use_stock_defaults();

        assert_eq!(&h264.0[44..51], &[1, 0, 50, 0, 1, 0, 4]);
        assert_eq!(&h264.0[60..69], &[14, 51, 17, 49, 21, 48, 3, 5, 2]);
        assert_eq!(&quantizers.0[4..13], &h264.0[60..69]);
        assert_eq!(h264.0[90], 7);
        assert_eq!(quantizers.0[13], 8);
    }

    #[test]
    fn stock_minima_respect_existing_lower_maxima() {
        let mut quantizers = Quantizers::query();
        quantizers.0[4..10].copy_from_slice(&[0, 10, 0, 12, 0, 18]);
        quantizers.use_stock_defaults();
        assert_eq!(&quantizers.0[4..10], &[10, 10, 12, 12, 18, 18]);
    }
}
