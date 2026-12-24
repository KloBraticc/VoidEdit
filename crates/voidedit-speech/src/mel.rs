use rayon::prelude::*;

use crate::math::multiply;
use crate::SAMPLE_RATE;

const WINDOW: usize = 400;
const BINS: usize = WINDOW / 2 + 1;
const FRAMES_AT_ONCE: usize = 512;

pub const HOP: usize = 160;

fn hz_to_mel(hz: f64) -> f64 {
    if hz < 1000.0 { 3.0 * hz / 200.0 } else { 15.0 + 27.0 * (hz / 1000.0).ln() / 6.4f64.ln() }
}

fn mel_to_hz(mel: f64) -> f64 {
    if mel < 15.0 { 200.0 * mel / 3.0 } else { 1000.0 * 6.4f64.powf((mel - 15.0) / 27.0) }
}

fn filters(bands: usize) -> Vec<f32> {
    let rate = SAMPLE_RATE as f64;
    let top = hz_to_mel(rate / 2.0);
    let points: Vec<f64> = (0..bands + 2).map(|index| mel_to_hz(top * index as f64 / (bands + 1) as f64)).collect();
    let mut filters = vec![0f32; BINS * bands];
    for band in 0..bands {
        let (low, middle, high) = (points[band], points[band + 1], points[band + 2]);
        let norm = 2.0 / (high - low);
        for bin in 0..BINS {
            let hz = bin as f64 * rate / WINDOW as f64;
            let weight = ((hz - low) / (middle - low)).min((high - hz) / (high - middle)).max(0.0);
            filters[bin * bands + band] = (weight * norm) as f32;
        }
    }
    filters
}

fn waves() -> Vec<f32> {
    let turn = std::f64::consts::TAU / WINDOW as f64;
    let mut waves = vec![0f32; WINDOW * BINS * 2];
    for sample in 0..WINDOW {
        let shape = 0.5 - 0.5 * (turn * sample as f64).cos();
        for bin in 0..BINS {
            let angle = turn * ((sample * bin) % WINDOW) as f64;
            waves[sample * BINS * 2 + bin * 2] = (shape * angle.cos()) as f32;
            waves[sample * BINS * 2 + bin * 2 + 1] = (shape * angle.sin()) as f32;
        }
    }
    waves
}

pub fn spectrogram(samples: &[f32], bands: usize) -> Vec<f32> {
    let frames = samples.len() / HOP;
    let (filters, waves) = (filters(bands), waves());
    let sample = |position: i64| {
        let last = samples.len() as i64 - 1;
        let inside = if position < 0 { -position } else if position > last { 2 * last - position } else { position };
        samples.get(inside.max(0) as usize).copied().unwrap_or(0.0)
    };
    let mut mel = vec![0f32; frames * bands];
    mel.par_chunks_mut(FRAMES_AT_ONCE * bands).enumerate().for_each(|(chunk, out)| {
        let count = out.len() / bands;
        let first = chunk * FRAMES_AT_ONCE;
        let input: Vec<f32> = (first..first + count).flat_map(|frame| (0..WINDOW).map(move |index| (frame * HOP + index) as i64 - WINDOW as i64 / 2)).map(sample).collect();
        let mut turned = vec![0f32; count * BINS * 2];
        multiply(&input, &waves, WINDOW, &mut turned);
        let power: Vec<f32> = turned.chunks_exact(2).map(|pair| pair[0] * pair[0] + pair[1] * pair[1]).collect();
        multiply(&power, &filters, BINS, out);
        for value in out {
            *value = value.max(1e-10).log10();
        }
    });
    let floor = mel.par_iter().copied().reduce(|| f32::NEG_INFINITY, f32::max) - 8.0;
    mel.par_iter_mut().for_each(|value| *value = (value.max(floor) + 4.0) / 4.0);
    mel
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tone_lands_in_its_own_band() {
        let tone: Vec<f32> = (0..SAMPLE_RATE).map(|index| (index as f32 / SAMPLE_RATE as f32 * 1000.0 * std::f32::consts::TAU).sin()).collect();
        let mel = spectrogram(&tone, 80);
        assert_eq!(mel.len(), 100 * 80);
        let frame = &mel[50 * 80..51 * 80];
        let loudest = (0..80).max_by(|a, b| frame[*a].total_cmp(&frame[*b])).unwrap();
        let center = mel_to_hz(hz_to_mel(8000.0) * (loudest + 1) as f64 / 81.0);
        assert!((center - 1000.0).abs() < 60.0, "{center}");
    }

    #[test]
    fn no_sound_gives_no_frames() {
        assert!(spectrogram(&[], 80).is_empty());
    }
}
