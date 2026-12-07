//! Contrast curves for the stock JXH42 application and r8850 ISP.
use std::io;

const POINTS: usize = 256;
const MAX_SAMPLE: u32 = 1023;
const CURVE_OFFSETS: [usize; 3] = [0x27fe88, 0x27fa2c, 0x280088];
pub(super) type GammaTable = [u32; POINTS];

pub(super) struct ContrastCurves([[u16; POINTS]; 3]);

impl ContrastCurves {
    pub(super) fn from_application(bytes: &[u8]) -> io::Result<Self> {
        let mut curves = [[0; POINTS]; 3];
        for (curve, offset) in curves.iter_mut().zip(CURVE_OFFSETS) {
            let samples = bytes
                .get(offset..offset + 2 * POINTS)
                .ok_or_else(|| io::Error::other("missing stock contrast curve"))?;
            for (output, sample) in curve.iter_mut().zip(samples.chunks_exact(2)) {
                *output = u16::from_le_bytes([sample[0], sample[1]]);
                if u32::from(*output) > MAX_SAMPLE {
                    return Err(io::Error::other("stock contrast curve exceeds 10 bits"));
                }
            }
        }
        Ok(Self(curves))
    }

    pub(super) fn table(&self, contrast: u8) -> GammaTable {
        // The stock UI halves the setting. The midpoint selects the neutral curve.
        let step = u32::from(contrast) / 2;
        let segment = (step / 64) as usize;
        let upper_weight = step % 64;
        std::array::from_fn(|i| {
            let lower = u32::from(self.0[segment][i]);
            let upper = u32::from(self.0[segment + 1][i]);
            let value = (lower * (64 - upper_weight) + upper * upper_weight) / 64;
            // The ISP packs one 10-bit sample for each color channel in a word.
            value | (value << 10) | (value << 20)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contrast_interpolates_in_two_segments_and_packs_equal_rgb_samples() {
        let mut file = vec![0; CURVE_OFFSETS[2] + 2 * POINTS];
        for (offset, sample) in CURVE_OFFSETS.into_iter().zip([900u16, 500, 1019]) {
            file[offset..offset + 2].copy_from_slice(&sample.to_le_bytes());
        }
        let curves = ContrastCurves::from_application(&file).unwrap();
        let packed = |sample: u32| sample | (sample << 10) | (sample << 20);
        assert_eq!(curves.table(0)[0], packed(900));
        assert_eq!(curves.table(1)[0], packed(900));
        assert_eq!(curves.table(64)[0], packed(700));
        assert_eq!(curves.table(128)[0], packed(500));
        assert_eq!(curves.table(192)[0], packed(759));
        assert_eq!(curves.table(255)[0], packed(1010));
        assert_eq!(curves.table(192)[1], 0);
        file[CURVE_OFFSETS[0] + 1] = 4;
        assert!(ContrastCurves::from_application(&file).is_err());
    }
}
