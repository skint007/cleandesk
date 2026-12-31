use std::collections::VecDeque;
use std::f64::consts::PI;
use std::sync::LazyLock;

use crate::Sample;

/// How many zero crossings of the filter count on each side. More would be sharper, and take longer.
const REACH: usize = 16;
/// How finely the filter is stored between two of them.
const STEPS: usize = 256;
/// Changes of speed up to this are too small to need a filter.
const SAME: f64 = 1.01;
/// The filter needs some room to get from everything to nothing. Notes above this part of what the new rate can carry
/// become quieter.
const KEPT: f64 = 0.92;
/// The largest step that is filtered in full. That is from 48000 to 8000 samples per second.
const MAX_STEP: f64 = 6.0;
/// How many samples from before the position have to stay.
const PAST: usize = (REACH as f64 * MAX_STEP / KEPT) as usize + 1;

/// One half of the filter: a sinc that fades out (Blackman).
static FILTER: LazyLock<Vec<f32>> = LazyLock::new(|| {
    let value = |index: usize| {
        let x = index as f64 / STEPS as f64;
        let fade = x / REACH as f64;
        let window = 0.42 + 0.5 * (PI * fade).cos() + 0.08 * (2.0 * PI * fade).cos();
        if index == 0 { 1.0 } else { ((PI * x).sin() / (PI * x) * window) as f32 }
    };
    // One more, for looking between two.
    (0..=REACH * STEPS).map(value).chain([0.0]).collect()
});

/// Reads samples at another speed than they came in. That is for devices that have another rate, and for catching up
/// so slowly that nobody hears it. Notes that are too high for a lower rate are filtered out, because they would come
/// back as other ones, which sounds rough.
#[derive(Default)]
pub struct Resampler {
    /// Starts with those that were read already but that the filter still needs.
    samples: VecDeque<Sample>,
    past: usize,
    /// Between the next sample and the one after it, from 0 to 1.
    position: f64,
}

impl Resampler {
    pub fn add(&mut self, samples: impl IntoIterator<Item = Sample>) {
        self.samples.extend(samples);
    }

    /// How many samples are waiting.
    pub fn len(&self) -> usize {
        self.samples.len() - self.past
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Moves on by `step` samples. With 1, they come out as they went in. `None` if there are not enough left. The
    /// filter always needs a few that come after.
    pub fn next(&mut self, step: f64) -> Option<Sample> {
        // Which part of the notes stays.
        let kept = if step <= SAME { 1.0 } else { KEPT / step.min(MAX_STEP) };
        let reach = (REACH as f64 / kept) as usize;
        if self.len() <= reach {
            return None;
        }
        let mut sum = [0.0f32; 2];
        let first = self.past.saturating_sub(reach);
        // How far the first one is from the position.
        let start = (first as f64 - self.past as f64 - self.position) * kept * STEPS as f64;
        for (index, sample) in self.samples.range(first..=self.past + reach).enumerate() {
            let place = (start + index as f64 * kept * STEPS as f64).abs();
            let (whole, part) = (place as usize, place.fract() as f32);
            let [Some(a), Some(b)] = [whole, whole + 1].map(|at| FILTER.get(at)) else { continue };
            let weight = a + (b - a) * part;
            sum = [sum[0] + sample[0] * weight, sum[1] + sample[1] * weight];
        }
        self.position += step;
        let moved = self.position as usize;
        self.position -= moved as f64;
        // Only ever more than there is with a step that no device has.
        self.past = (self.past + moved).min(self.samples.len());
        self.samples.drain(..self.past.saturating_sub(PAST));
        self.past = self.past.min(PAST);
        Some(sum.map(|value| value * kept as f32))
    }

    /// Leaves out this many of the oldest samples, and blends over `blend` more so that it does not click.
    pub(crate) fn skip(&mut self, count: usize, blend: usize) {
        let count = count.min(self.len());
        for index in 0..blend.min(self.len() - count) {
            let part = index as f32 / blend as f32;
            let (old, new) = (self.samples[self.past + index], self.samples[self.past + count + index]);
            self.samples[self.past + count + index] =
                [0, 1].map(|side| old[side] * (1.0 - part) + new[side] * part);
        }
        self.samples.drain(self.past..self.past + count);
    }
}
