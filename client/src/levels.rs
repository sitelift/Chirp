//! Input level for the shell's visualizer, computed the way Chirp's
//! microphone meter (`src-tauri/src/levels.rs`) does: RMS of the samples
//! scaled by 6 and capped at 1, and a peak that holds the highest level and
//! falls by 0.55 per 1/15 s. Emitted about 30 times a second.

pub const SAMPLE_RATE: usize = 16_000;
/// Samples per level event: 1/30 s at 16 kHz.
pub const TICK_SAMPLES: usize = SAMPLE_RATE / 30;
/// Chirp's meter scales RMS by 6 so speech fills the bar.
const SCALE: f32 = 6.0;
/// Chirp's meter decays by 0.55 per 66 ms tick; at 30 ticks a second that is
/// the square root of 0.55 per tick, so the fall looks the same.
const PEAK_DECAY: f32 = 0.741_62;

/// Scaled RMS of 16-bit samples, 0 to 1.
pub fn level(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f32 = samples
        .iter()
        .map(|&s| {
            let v = s as f32 / i16::MAX as f32;
            v * v
        })
        .sum();
    ((sum / samples.len() as f32).sqrt() * SCALE).min(1.0)
}

#[derive(Default)]
pub struct Meter {
    sum: f64,
    count: usize,
    peak: f32,
    odd: Option<u8>,
}

impl Meter {
    /// Feed raw s16le bytes; returns the `(rms, peak)` pairs due, one per 1/30 s.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<(f32, f32)> {
        let mut out = Vec::new();
        let mut bytes = bytes;
        let mut first = None;
        if let Some(lo) = self.odd.take() {
            if let Some((&hi, rest)) = bytes.split_first() {
                first = Some(i16::from_le_bytes([lo, hi]));
                bytes = rest;
            } else {
                self.odd = Some(lo);
                return out;
            }
        }
        let (pairs, rest) = bytes.as_chunks::<2>();
        if let [b] = rest {
            self.odd = Some(*b);
        }
        for s in first.into_iter().chain(pairs.iter().map(|&p| i16::from_le_bytes(p))) {
            let v = s as f64 / i16::MAX as f64;
            self.sum += v * v;
            self.count += 1;
            if self.count == TICK_SAMPLES {
                let rms = (((self.sum / self.count as f64).sqrt() as f32) * SCALE).min(1.0);
                self.peak = rms.max(self.peak * PEAK_DECAY);
                out.push((round(rms), round(self.peak)));
                self.sum = 0.0;
                self.count = 0;
            }
        }
        out
    }
}

fn round(v: f32) -> f32 {
    (v * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn silence_is_zero_and_loud_is_capped() {
        assert_eq!(level(&[0; 100]), 0.0);
        assert_eq!(level(&[]), 0.0);
        assert_eq!(level(&[i16::MAX; 100]), 1.0);
    }

    #[test]
    fn scales_rms_like_chirps_meter() {
        // A constant 0.1 has RMS 0.1, shown as 0.6.
        let s = (0.1 * i16::MAX as f32) as i16;
        assert!((level(&[s; 160]) - 0.6).abs() < 1e-3);
        // A square wave of +-0.05 has RMS 0.05, shown as 0.3.
        let w: Vec<i16> = (0..160).map(|i| if i % 2 == 0 { s / 2 } else { -s / 2 }).collect();
        assert!((level(&w) - 0.3).abs() < 2e-3);
    }

    #[test]
    fn emits_thirty_a_second_and_holds_the_peak() {
        let mut m = Meter::default();
        let loud = (0.1 * i16::MAX as f32) as i16;
        let out = m.push(&bytes(&vec![loud; TICK_SAMPLES * 15]));
        assert_eq!(out.len(), 15);
        assert!(out.iter().all(|&(rms, peak)| (rms - 0.6).abs() < 1e-3 && (peak - 0.6).abs() < 1e-3));
        // Silence: rms drops at once, the peak falls gradually.
        let out = m.push(&bytes(&vec![0; TICK_SAMPLES * 2]));
        assert_eq!(out[0].0, 0.0);
        assert!((out[0].1 - 0.445).abs() < 2e-3, "{:?}", out);
        assert!((out[1].1 - 0.33).abs() < 2e-3, "{:?}", out);
    }

    #[test]
    fn handles_odd_byte_splits() {
        let mut whole = Meter::default();
        let mut split = Meter::default();
        let data = bytes(&(0..TICK_SAMPLES as i16 * 3).map(|i| i * 7).collect::<Vec<_>>());
        let a = whole.push(&data);
        let mut b = Vec::new();
        for piece in data.chunks(333) {
            b.extend(split.push(piece));
        }
        assert_eq!(a, b);
        assert_eq!(a.len(), 3);
    }
}
