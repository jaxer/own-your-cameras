//! Color requests for the stock r8850 ISP and JXH42 tuning.
use crate::controls::PictureSettings;
use std::io;

const CURVE_BYTES: usize = 256;
const RECORD_HEADER: usize = 52;
const CURVE_START: usize = RECORD_HEADER + 8 + 2;
const MATRIX_HEADER: usize = (CURVE_START + CURVE_BYTES).next_multiple_of(4);
const MATRIX_START: usize = MATRIX_HEADER + 8;

// Rounded 2048 × (cos θ, sin θ) for 0° through 30° in 2° steps.
const HUE_ROTATIONS: [(i32, i32); 16] = [
    (2048, 0),
    (2047, 71),
    (2043, 143),
    (2037, 214),
    (2028, 285),
    (2017, 356),
    (2003, 426),
    (1987, 495),
    (1969, 565),
    (1948, 633),
    (1924, 700),
    (1899, 767),
    (1871, 833),
    (1841, 898),
    (1808, 961),
    (1774, 1024),
];

pub(super) struct Tuning {
    curve: [u8; CURVE_BYTES],
    matrix: [i16; 12],
}

// The ioctl number encodes four bytes. r8850 copies this full structure.
#[repr(C)]
pub(super) struct ChromaRequest {
    enabled: u32,
    table_enabled: u32,
    coefficients: [i16; 6],
    _padding: u32,
    _reserved: u32,
    curve: [u8; CURVE_BYTES],
}

const _: () =
    assert!(size_of::<ChromaRequest>() == 284 && std::mem::offset_of!(ChromaRequest, curve) == 28);

#[repr(C)]
pub(super) struct MatrixRequest {
    coefficients: [i16; 12],
    _reserved: u32,
}

const _: () = assert!(size_of::<MatrixRequest>() == 28);

impl Tuning {
    pub(super) fn from_tuning(bytes: &[u8]) -> io::Result<Self> {
        // The supported GKTU file begins with the JXH42 curve record, tag 0xba52.
        if !bytes.starts_with(b"GKTU")
            || bytes.get(RECORD_HEADER..CURVE_START)
                != Some(&[0x52, 0xba, 0, 0, 0x04, 0x01, 0, 0, 1, 0])
        {
            return Err(io::Error::other("unexpected JXH42 chroma tuning record"));
        }
        let curve = bytes
            .get(CURVE_START..CURVE_START + CURVE_BYTES)
            .ok_or_else(|| io::Error::other("truncated JXH42 chroma table"))?;
        if bytes.get(MATRIX_HEADER..MATRIX_START) != Some(&[0x5a, 0xba, 0, 0, 96, 0, 0, 0]) {
            return Err(io::Error::other("unexpected JXH42 color matrix record"));
        }
        let matrix = bytes
            .get(MATRIX_START..MATRIX_START + 24)
            .ok_or_else(|| io::Error::other("truncated JXH42 color matrix"))?;
        let mut matrix: [i16; 12] =
            std::array::from_fn(|i| i16::from_le_bytes([matrix[2 * i], matrix[2 * i + 1]]));
        // The T821-B0 ISP feeds blue and red into the opposite input columns.
        for row in matrix[..9].chunks_exact_mut(3) {
            row.swap(0, 2);
        }
        Ok(Self {
            curve: curve.try_into().expect("fixed curve slice"),
            matrix,
        })
    }

    pub(super) fn chroma(&self, night: bool) -> ChromaRequest {
        ChromaRequest {
            enabled: 1,
            table_enabled: 1,
            coefficients: [0, -44, 228, 180, -92, 0],
            _padding: 0,
            _reserved: 0,
            // Day uses the original table at unity gain. Night zeroes it.
            curve: if night { [0; CURVE_BYTES] } else { self.curve },
        }
    }

    pub(super) fn matrix(&self, picture: PictureSettings) -> MatrixRequest {
        let mut coefficients = self.matrix;
        let hue = i32::from(picture.hue);
        let step = match hue {
            0..=119 => hue / 8 - 15,
            120..=135 => 0,
            _ => hue / 8 - 16,
        };
        let (cosine, sine) = HUE_ROTATIONS[step.unsigned_abs() as usize];
        let saturation = i32::from(picture.saturation);
        let same = (saturation * cosine) >> 11;
        let cross = saturation * sine * step.signum();
        let (forward, reverse) = (cross >> 11, (-cross) >> 11);
        // Stock userspace rounds each signed term before mixing the rows.
        let (u_row, v_row) = coefficients[3..9].split_at_mut(3);
        for (u, v) in u_row.iter_mut().zip(v_row) {
            let (before_u, before_v) = (i32::from(*u), i32::from(*v));
            *u = ((same * before_u + forward * before_v) >> 6) as i16;
            *v = ((same * before_v + reverse * before_u) >> 6) as i16;
        }
        let brightness = i16::from(picture.brightness);
        if brightness != 128 {
            coefficients[9] += 2 * brightness - 255;
        }
        MatrixRequest {
            coefficients,
            _reserved: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_the_board_color_tuning() {
        let mut file = [0; MATRIX_START + 96];
        file[..4].copy_from_slice(b"GKTU");
        file[RECORD_HEADER..CURVE_START]
            .copy_from_slice(&[0x52, 0xba, 0, 0, 0x04, 0x01, 0, 0, 1, 0]);
        let curve = std::array::from_fn(|index| (index ^ 0x5a) as u8);
        file[CURVE_START..CURVE_START + CURVE_BYTES].copy_from_slice(&curve);
        file[MATRIX_HEADER..MATRIX_START].copy_from_slice(&[0x5a, 0xba, 0, 0, 96, 0, 0, 0]);
        let coefficients = [
            300i16, 600, 124, -35, -601, 636, 636, -511, -125, 16, 128, 128,
        ];
        for (target, coefficient) in file[MATRIX_START..MATRIX_START + 24]
            .chunks_exact_mut(2)
            .zip(coefficients)
        {
            target.copy_from_slice(&coefficient.to_le_bytes());
        }
        let tuning = Tuning::from_tuning(&file).unwrap();
        assert_eq!(
            tuning.matrix(PictureSettings::default()).coefficients,
            [124, 600, 300, 636, -601, -35, -125, -511, 636, 16, 128, 128],
        );
        let night = tuning.chroma(true);
        assert_eq!(night.curve, [0; CURVE_BYTES]);
        let day = tuning.chroma(false);
        assert_eq!(day.curve, curve);
        assert_eq!(day.coefficients, [0, -44, 228, 180, -92, 0]);
        assert!(Tuning::from_tuning(&file[..CURVE_START]).is_err());
        assert!(Tuning::from_tuning(&file[..MATRIX_START]).is_err());
    }

    #[test]
    fn picture_settings_preserve_luminance_and_apply_stock_rounding() {
        let tuning = Tuning {
            curve: [0; CURVE_BYTES],
            matrix: [300, 600, 124, -35, -601, 636, 636, -511, -125, 16, 128, 128],
        };
        assert_eq!(
            tuning.matrix(PictureSettings::default()).coefficients,
            tuning.matrix
        );
        let changed = tuning.matrix(PictureSettings {
            brightness: 127,
            saturation: 32,
            ..PictureSettings::default()
        });
        assert_eq!(
            changed.coefficients,
            [300, 600, 124, -18, -301, 318, 318, -256, -63, 15, 128, 128],
        );
        assert_eq!(changed._reserved, 0);
    }

    #[test]
    fn hue_rotates_only_chroma_and_keeps_the_neutral_range() {
        let tuning = Tuning {
            curve: [0; CURVE_BYTES],
            matrix: [300, 600, 124, -35, -601, 636, 636, -511, -125, 16, 128, 128],
        };
        for hue in [120, 128, 135] {
            let picture = PictureSettings {
                hue,
                ..PictureSettings::default()
            };
            assert_eq!(tuning.matrix(picture).coefficients, tuning.matrix);
        }
        for (hue, chroma) in [
            (0, [-349, -261, 609, 529, -740, 210]),
            (255, [287, -772, 484, 564, -139, -426]),
        ] {
            let picture = PictureSettings {
                hue,
                ..PictureSettings::default()
            };
            let mut expected = tuning.matrix;
            expected[3..9].copy_from_slice(&chroma);
            assert_eq!(tuning.matrix(picture).coefficients, expected);
        }
    }
}
