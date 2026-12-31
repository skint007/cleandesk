use sonora::config::{EchoCanceller, MaxProcessingRate, NoiseSuppression, NoiseSuppressionLevel, Pipeline};
use sonora::{AudioProcessing, Config, StreamConfig};

use crate::{RATE, milliseconds};

/// How many samples it takes at once.
const STEP: usize = milliseconds(10);

/// Takes out of a recording what was played at the same time, which the microphone hears from the speakers. Otherwise
/// everybody in a call would hear themselves again. It finds out by itself how long the sound takes from one to the
/// other. Also makes steady noise quieter, such as that of a fan.
///
/// This is what WebRTC does in browsers, in Rust.
pub(crate) struct Echo {
    processing: AudioProcessing,
    /// Not enough for a step yet.
    played: Vec<f32>,
    recorded: Vec<f32>,
    /// Nobody needs what it makes of what was played.
    unused: Vec<f32>,
}

impl Echo {
    pub fn new() -> Self {
        let config = Config {
            pipeline: Pipeline {
                maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz,
                ..Pipeline::default()
            },
            echo_canceller: Some(EchoCanceller::default()),
            noise_suppression: Some(NoiseSuppression {
                level: NoiseSuppressionLevel::Low,
                ..NoiseSuppression::default()
            }),
            ..Config::default()
        };
        let mono = StreamConfig::new(RATE, 1);
        let processing =
            AudioProcessing::builder().config(config).capture_config(mono).render_config(mono).build();
        Self { processing, played: Vec::new(), recorded: Vec::new(), unused: vec![0.0; STEP] }
    }

    /// Has to get everything that is played, also silence.
    pub fn played(&mut self, samples: &[f32]) {
        self.played.extend(samples);
        let (steps, rest) = self.played.as_chunks::<STEP>();
        for step in steps {
            // Cannot fail, because the format is always the same.
            let _ = self.processing.process_render_f32(&[step], &mut [&mut self.unused]);
        }
        self.played = rest.to_vec();
    }

    /// Returns what is left of the recording. A little of it can stay here until next time.
    pub fn recorded(&mut self, samples: &[f32]) -> Vec<f32> {
        self.recorded.extend(samples);
        let (steps, rest) = self.recorded.as_chunks::<STEP>();
        let mut clean = vec![0.0; steps.len() * STEP];
        for (step, clean) in steps.iter().zip(clean.as_chunks_mut::<STEP>().0) {
            // If it did, there would be silence, and not an echo.
            let _ = self.processing.process_capture_f32(&[step], &mut [clean]);
        }
        self.recorded = rest.to_vec();
        clean
    }
}
