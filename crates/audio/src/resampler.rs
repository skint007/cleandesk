use std::collections::VecDeque;

use crate::Sample;

/// Reads samples at another speed than they came in. That is for devices that have another rate, and for catching up
/// so slowly that nobody hears it.
#[derive(Default)]
pub struct Resampler {
    samples: VecDeque<Sample>,
    /// Between the second and the third sample, from 0 to 1.
    position: f64,
}

impl Resampler {
    pub fn add(&mut self, samples: impl IntoIterator<Item = Sample>) {
        self.samples.extend(samples);
    }

    /// How many samples are waiting.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Moves on by `step` samples. With 1, they come out as they went in. `None` if there are not enough left.
    pub fn next(&mut self, step: f64) -> Option<Sample> {
        let points = [0, 1, 2, 3].map(|index| self.samples.get(index).copied());
        let [Some(a), Some(b), Some(c), Some(d)] = points else { return None };
        let t = self.position as f32;
        // A curve through all four (Catmull-Rom). A straight line would make high notes quieter.
        let sample = [0, 1].map(|side| {
            let (a, b, c, d) = (a[side], b[side], c[side], d[side]);
            b + 0.5 * t * (c - a + t * (2.0 * a - 5.0 * b + 4.0 * c - d + t * (3.0 * (b - c) + d - a)))
        });
        self.position += step;
        while self.position >= 1.0 {
            self.position -= 1.0;
            self.samples.pop_front();
        }
        Some(sample)
    }

    /// Leaves out this many of the oldest samples, and blends over `blend` more so that it does not click.
    pub(crate) fn skip(&mut self, count: usize, blend: usize) {
        for index in 0..blend.min(self.len().saturating_sub(count)) {
            let part = index as f32 / blend as f32;
            let (old, new) = (self.samples[index], self.samples[count + index]);
            self.samples[count + index] = [0, 1].map(|side| old[side] * (1.0 - part) + new[side] * part);
        }
        self.samples.drain(..count.min(self.len()));
    }
}
