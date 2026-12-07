//! Edge enhancement for the JXH42 analog gain used by the capture driver.
use std::io;

const SCENE_KNOTS: usize = 5;
const SCENE_PROFILE: usize = 0x1a8;
const EDGE_STRENGTH: usize = SCENE_PROFILE + 8 + 0x7b5e + 4;
const KERNEL_LIMITS: usize = 0x272fd0;
const COEFFICIENT_ORDER: usize = 0x2730dc;
const KERNEL_BANK: usize = 0x281704;
const KERNELS: usize = 9;
const COEFFICIENTS: usize = 24;
const TABLE_BYTES: usize = 256;
const BIN_BYTES: usize = 28;
const MAX_FILTER_SHIFT: u32 = 4;
const UNITY_Q5: u32 = 1 << 5;

pub(super) struct SharpnessTuning {
    strength: [[u16; 3]; SCENE_KNOTS],
    limits: [i32; COEFFICIENTS + 1],
    order: [u8; COEFFICIENTS],
    kernels: [[i32; COEFFICIENTS]; KERNELS],
}

pub(super) struct SharpnessRequests {
    pub(super) strength: [u32; 143],
    edge: [u8; TABLE_BYTES],
}

const FLAT_FILTER: [u32; TABLE_BYTES / 4] = [0; TABLE_BYTES / 4];
const EQUAL_WEIGHTS: [u32; TABLE_BYTES / 4] = [
    // Four equal Q5 weights packed into each interpolation word.
    (UNITY_Q5 / 4) * (1 | (1 << 5) | (1 << 10) | (1 << 15));
    TABLE_BYTES / 4
];

#[repr(C)]
pub(super) struct FilterRequest {
    fields: [i32; 8],
    tables: [*const u8; 3],
    reserved: u32,
}

#[cfg(all(target_os = "linux", target_arch = "arm"))]
const _: () =
    assert!(size_of::<FilterRequest>() == 48 && std::mem::offset_of!(FilterRequest, tables) == 32);

impl SharpnessRequests {
    pub(super) fn filter(&self) -> FilterRequest {
        // Enable the edge and regularization groups. Limit both signed outputs
        // to the ISP's 13-bit range.
        FilterRequest {
            fields: [3, 0, 0, -4096, 4095, -4096, 4095, 0],
            tables: [
                self.edge.as_ptr(),
                FLAT_FILTER.as_ptr().cast(),
                EQUAL_WEIGHTS.as_ptr().cast(),
            ],
            reserved: 0,
        }
    }
}

fn bytes<const N: usize>(data: &[u8], offset: usize) -> io::Result<[u8; N]> {
    data.get(offset..offset + N)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| io::Error::other("truncated stock sharpness calibration"))
}

impl SharpnessTuning {
    pub(super) fn from_stock(sensor: &[u8], app: &[u8]) -> io::Result<Self> {
        if !sensor.starts_with(b"GKTU")
            || u32::from_le_bytes(bytes(sensor, SCENE_PROFILE)?) != 0xba50
        {
            return Err(io::Error::other("unexpected JXH42 sharpness tuning record"));
        }
        let mut strength = [[0; 3]; SCENE_KNOTS];
        for (knot, coefficients) in strength.iter_mut().enumerate() {
            for (i, coefficient) in coefficients.iter_mut().enumerate() {
                *coefficient =
                    u16::from_le_bytes(bytes(sensor, EDGE_STRENGTH + 40 * knot + 2 * i)?);
            }
        }
        let mut limits = [0; COEFFICIENTS + 1];
        for (i, limit) in limits.iter_mut().enumerate() {
            *limit = i32::from_le_bytes(bytes(app, KERNEL_LIMITS + 4 * i)?);
        }
        let order = bytes(app, COEFFICIENT_ORDER)?;
        let mut seen = 0u32;
        for position in order {
            if usize::from(position) >= COEFFICIENTS || seen & (1 << position) != 0 {
                return Err(io::Error::other(
                    "unexpected JXH42 filter coefficient order",
                ));
            }
            seen |= 1 << position;
        }
        let mut kernels = [[0; COEFFICIENTS]; KERNELS];
        for (i, kernel) in kernels.iter_mut().enumerate() {
            for (j, coefficient) in kernel.iter_mut().enumerate() {
                let offset = KERNEL_BANK + 4 * ((COEFFICIENTS + 1) * i + j);
                *coefficient = i32::from_le_bytes(bytes(app, offset)?);
                if !(-256..=255).contains(coefficient) {
                    return Err(io::Error::other("JXH42 filter coefficient exceeds 9 bits"));
                }
            }
        }
        Ok(Self {
            strength,
            limits,
            order,
            kernels,
        })
    }

    pub(super) fn requests(&self, level: u8, gain_step: u8) -> io::Result<SharpnessRequests> {
        let coefficients = self
            .strength
            .get(usize::from(gain_step))
            .ok_or_else(|| io::Error::other("unexpected JXH42 gain step"))?;
        let scale = |base: u16| usize::from(base) * usize::from(level) / 128;
        let mut strength = [0; 143];
        // Restore the stock startup group's unity curve and existing enable bits.
        strength[..6].copy_from_slice(&[1, 0, 0, 1, 1, 2047]);
        strength[14] = u32::from_le_bytes([
            0,
            255,
            scale(coefficients[1]).min(255) as u8,
            scale(coefficients[0]).min(255) as u8,
        ]);
        strength[15..].fill(UNITY_Q5);

        let position = scale(coefficients[2]).min(512);
        let row = position / 64;
        let weight = (position % 64) as i32;
        let lower = &self.kernels[row];
        let upper = &self.kernels[(row + 1).min(KERNELS - 1)];
        let interpolated: [i32; COEFFICIENTS] = std::array::from_fn(|i| {
            let weighted = lower[i] * (64 - weight) + upper[i] * weight;
            weighted.signum() * ((weighted.abs() + 32) / 64)
        });
        let (shift, coefficients, center) = (0..=MAX_FILTER_SHIFT)
            .rev()
            .find_map(|shift| {
                let reduction = MAX_FILTER_SHIFT - shift;
                let coefficients = if reduction == 0 {
                    interpolated
                } else {
                    std::array::from_fn(|i| {
                        let value = interpolated[i];
                        // Stock rounds halfway values toward zero at odd tap indices.
                        let bias = (1 << (reduction - 1)) - (i as i32 & 1);
                        value.signum() * ((value.abs() + bias) >> reduction)
                    })
                };
                // The symmetric edge filter has zero response to a uniform image.
                let center = -2 * coefficients.iter().sum::<i32>();
                let fits = coefficients
                    .iter()
                    .copied()
                    .chain(std::iter::once(center))
                    .zip(self.limits)
                    .all(|(value, limit)| value <= limit && value >= !limit);
                fits.then_some((shift, coefficients, center))
            })
            .ok_or_else(|| io::Error::other("JXH42 filter exceeds the stock coefficient limits"))?;
        let mut edge = [0; TABLE_BYTES];
        let center = ((center & 0x1ff) as u16).to_le_bytes();
        let mut shifts = 0u32;
        // The pinned profile uses the same kernel and shift in every edge bin.
        for (i, bin) in edge[..KERNELS * BIN_BYTES]
            .chunks_exact_mut(BIN_BYTES)
            .enumerate()
        {
            bin[..2].copy_from_slice(&center);
            for (coefficient, position) in coefficients.iter().zip(self.order) {
                bin[4 + usize::from(position)] = *coefficient as u8;
            }
            shifts |= shift << (3 * i);
        }
        edge[KERNELS * BIN_BYTES..].copy_from_slice(&shifts.to_le_bytes());
        Ok(SharpnessRequests { strength, edge })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_both_edge_requests_and_checks_coefficient_limits() {
        let mut sensor = vec![0; EDGE_STRENGTH + 40 * (SCENE_KNOTS - 1) + 6];
        sensor[..4].copy_from_slice(b"GKTU");
        sensor[SCENE_PROFILE..SCENE_PROFILE + 4].copy_from_slice(&0xba50u32.to_le_bytes());
        for (i, coefficient) in [20u16, 40, 128].into_iter().enumerate() {
            sensor[EDGE_STRENGTH + 40 + 2 * i..EDGE_STRENGTH + 40 + 2 * i + 2]
                .copy_from_slice(&coefficient.to_le_bytes());
        }
        let mut app = vec![0; KERNEL_BANK + 4 * (COEFFICIENTS + 1) * KERNELS];
        app[COEFFICIENT_ORDER..COEFFICIENT_ORDER + COEFFICIENTS].copy_from_slice(
            &std::array::from_fn::<_, COEFFICIENTS, _>(|i| (COEFFICIENTS - 1 - i) as u8),
        );
        for i in 0..=COEFFICIENTS {
            app[KERNEL_LIMITS + 4 * i..KERNEL_LIMITS + 4 * i + 4]
                .copy_from_slice(&255i32.to_le_bytes());
        }
        let second_kernel = KERNEL_BANK + 4 * (COEFFICIENTS + 1);
        app[second_kernel..second_kernel + 4].copy_from_slice(&(-9i32).to_le_bytes());
        let mut tuning = SharpnessTuning::from_stock(&sensor, &app).unwrap();
        let request = tuning.requests(32, 1).unwrap();
        assert_eq!(request.strength[14].to_le_bytes(), [0, 255, 10, 5]);
        assert_eq!(request.strength[15], UNITY_Q5);
        assert_eq!(&request.edge[..2], &[10, 0]);
        assert_eq!(request.edge[27] as i8, -5);
        assert_eq!(request.edge[..28], request.edge[28..56]);
        assert_eq!(request.filter().tables[0], request.edge.as_ptr());
        tuning.limits[COEFFICIENTS] = 9;
        let reduced = tuning.requests(32, 1).unwrap();
        assert_eq!(&reduced.edge[..2], &[6, 0]);
        assert_eq!(reduced.edge[27] as i8, -3);
        assert_eq!(reduced.edge[252] & 7, 3);
    }
}
