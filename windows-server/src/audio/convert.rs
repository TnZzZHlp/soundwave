/// Converts interleaved little-endian f32 data supplied by the WASAPI shared
/// converter to i16 PCM without allocating after the output buffer is warmed up.
pub fn f32_le_to_i16(samples: &[[u8; 4]], output: &mut [i16]) {
    assert_eq!(samples.len(), output.len());
    for (dst, &bytes) in output.iter_mut().zip(samples) {
        let sample = f32::from_le_bytes(bytes).clamp(-1.0, 1.0);
        let scale = if sample >= 0.0 {
            f32::from(i16::MAX)
        } else {
            -f32::from(i16::MIN)
        };
        *dst = round_pcm(sample * scale);
    }
}

fn round_pcm(scaled: f32) -> i16 {
    const UNIT_SPACED_BIAS: f32 = 1.5 * (1 << 23) as f32;
    let biased = scaled + UNIT_SPACED_BIAS;
    let residual = scaled - (biased - UNIT_SPACED_BIAS);
    #[allow(clippy::cast_possible_truncation)]
    let nearest_even = biased.to_bits() as i16;
    if scaled.is_nan() {
        0
    } else if scaled >= 0.0 {
        nearest_even + i16::from(residual == 0.5)
    } else {
        nearest_even - i16::from(residual == -0.5)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_matches_pcm_at_every_half_step() {
        for n in i16::MIN..i16::MAX {
            let half = f32::from(n) + 0.5;
            for scaled in [half.next_down(), half, half.next_up()] {
                assert_eq!(round_pcm(scaled), scaled.round() as i16);
            }
        }
        assert_eq!(round_pcm(f32::NAN), 0);
    }

    #[test]
    fn converts_little_endian_float_pcm() {
        let input = [0.0_f32, -1.0, 1.0, 0.5, -0.5, 0.75, -0.75].map(f32::to_le_bytes);
        let mut output = [0; 7];
        f32_le_to_i16(&input, &mut output);
        assert_eq!(
            output,
            [0, i16::MIN, i16::MAX, 16384, -16384, 24575, -24576]
        );
    }
}
