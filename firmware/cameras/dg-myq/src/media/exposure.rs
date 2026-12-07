//! Luma statistics for the stock r8850 ISP in single-exposure mode.
use std::io;

mod automatic;

#[cfg(all(target_os = "linux", target_arch = "arm"))]
pub(super) use automatic::Exposure;

#[cfg(all(target_os = "linux", target_arch = "arm"))]
mod driver;

#[cfg(all(target_os = "linux", target_arch = "arm"))]
pub(super) use driver::{Statistics, monitor};

const GEOMETRY_TAG: usize = 0xbcfc;
const FILTER_DEFAULTS: usize = 0x2733cc;
const RGB_HEADER_BYTES: usize = 128;
const AWB_TILE_BYTES: usize = 10;
const LUMA_TILE_BYTES: usize = 6;

const RGB_BYTES: usize = 12416;

fn awb_tiles(frame: &[u8]) -> Option<&[[u8; AWB_TILE_BYTES]]> {
    let columns = usize::from(*frame.get(0x2e)?);
    let rows = usize::from(*frame.get(0x2f)?);
    let end = RGB_HEADER_BYTES + columns * rows * AWB_TILE_BYTES;
    Some(
        frame
            .get(RGB_HEADER_BYTES..end)?
            .as_chunks::<AWB_TILE_BYTES>()
            .0,
    )
}

pub(super) struct StatisticsSetup {
    pub clip_limits: [u32; 5],
    pub geometry: [u8; 54],
    pub filters: [u8; 80],
}

impl StatisticsSetup {
    /// The caller verifies the exact stock files before using these offsets.
    pub fn from_stock(sensor: &[u8], application: &[u8]) -> io::Result<Self> {
        let invalid = || io::Error::other("unexpected stock ISP statistics calibration");
        let geometry_body = GEOMETRY_TAG + 8;
        if !sensor.starts_with(b"GKTU")
            || sensor.get(GEOMETRY_TAG..geometry_body) != Some(&[0x56, 0xba, 0, 0, 56, 0, 0, 0])
        {
            return Err(invalid());
        }
        let geometry = sensor
            .get(geometry_body..geometry_body + 54)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(invalid)?;
        let defaults = application
            .get(FILTER_DEFAULTS..FILTER_DEFAULTS + 76)
            .ok_or_else(invalid)?;
        let mut filters = [0; 80];
        // The ioctl places the first focus window ahead of the filter coefficients.
        // Reserved fields remain zero and the second window is at the end.
        filters[..28].copy_from_slice(&defaults[..28]);
        filters[32..40].copy_from_slice(&defaults[60..68]);
        filters[40..64].copy_from_slice(&defaults[30..54]);
        filters[72..].copy_from_slice(&defaults[68..76]);
        Ok(Self {
            clip_limits: [0x3fff, 0x3fff, 0x3fff, 0x3fff, 0],
            geometry,
            filters,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Luma {
    pub tiles: usize,
    pub mean: u32,
    pub min: u32,
    pub max: u32,
}

impl Luma {
    pub fn from_rgb(frame: &[u8]) -> io::Result<Self> {
        let invalid = || io::Error::other("invalid single-exposure ISP statistics");
        if frame.len() != RGB_BYTES || frame[0x34] != 1 {
            return Err(invalid());
        }
        let word = |offset: usize| u16::from_le_bytes([frame[offset], frame[offset + 1]]);
        let area = u32::from(word(22)) * u32::from(word(24));
        let shift = word(28);
        let awb_tiles = awb_tiles(frame).ok_or_else(invalid)?;
        let tiles = usize::from(frame[0x30]) * usize::from(frame[0x31]);
        let start = RGB_HEADER_BYTES + std::mem::size_of_val(awb_tiles);
        if area == 0 || shift > 15 || tiles == 0 {
            return Err(invalid());
        }
        let tile_data = frame
            .get(start..start + tiles * LUMA_TILE_BYTES)
            .ok_or_else(invalid)?;
        let mut sum = 0u64;
        let mut min = u32::MAX;
        let mut max = 0;
        for tile in tile_data.chunks_exact(LUMA_TILE_BYTES) {
            let raw = u32::from(u16::from_le_bytes([tile[0], tile[1]]));
            let luma = (raw << shift) / area;
            sum += u64::from(luma);
            min = min.min(luma);
            max = max.max(luma);
        }
        Ok(Self {
            tiles,
            mean: (sum / tiles as u64) as u32,
            min,
            max,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_luma_after_the_white_balance_tiles() {
        let mut frame = vec![0; RGB_BYTES];
        frame[22] = 8;
        frame[24] = 8;
        frame[28] = 2;
        frame[0x2e..0x32].copy_from_slice(&[2, 2, 1, 2]);
        frame[0x34] = 1;
        let start = RGB_HEADER_BYTES + 4 * AWB_TILE_BYTES;
        for (index, value) in [1120u16, 1760].into_iter().enumerate() {
            let offset = start + index * LUMA_TILE_BYTES;
            frame[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
        }
        assert_eq!(
            Luma::from_rgb(&frame).unwrap(),
            Luma {
                tiles: 2,
                mean: 90,
                min: 70,
                max: 110,
            }
        );

        frame[0x30..0x32].copy_from_slice(&[255, 255]);
        assert!(Luma::from_rgb(&frame).is_err());
    }

    #[test]
    fn maps_the_focus_windows_and_preserves_reserved_bytes() {
        let mut sensor = vec![0; GEOMETRY_TAG + 64];
        sensor[..4].copy_from_slice(b"GKTU");
        sensor[GEOMETRY_TAG..GEOMETRY_TAG + 8].copy_from_slice(&[0x56, 0xba, 0, 0, 56, 0, 0, 0]);
        sensor[GEOMETRY_TAG + 8..GEOMETRY_TAG + 62].fill(42);
        let mut application = vec![0; FILTER_DEFAULTS + 76];
        for (index, byte) in application[FILTER_DEFAULTS..].iter_mut().enumerate() {
            *byte = index as u8;
        }
        let setup = StatisticsSetup::from_stock(&sensor, &application).unwrap();
        assert_eq!(setup.clip_limits, [16383, 16383, 16383, 16383, 0]);
        assert_eq!(setup.geometry, [42; 54]);
        assert_eq!(
            &setup.filters[28..40],
            &[0, 0, 0, 0, 60, 61, 62, 63, 64, 65, 66, 67]
        );
        assert_eq!(&setup.filters[40..44], &[30, 31, 32, 33]);
        assert_eq!(
            &setup.filters[64..76],
            &[0, 0, 0, 0, 0, 0, 0, 0, 68, 69, 70, 71]
        );
    }
}
