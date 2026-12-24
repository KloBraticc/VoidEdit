use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use filmcraft_media::{FrameRequest, SharedSource};
use filmcraft_time::Tick;
use voidedit_core::{Param, TimeLine};
use voidedit_render::Image;

const AUDIO_CHUNK_SECONDS: f64 = 0.05;
const AUDIO_BUFFER_SECONDS: f64 = 0.2;
const AUDIO_REFILL: Duration = Duration::from_millis(15);
const AUDIO_IDLE: Duration = Duration::from_secs(3);
const GAIN_STEP: usize = 64;

pub struct MediaDetails {
    pub width: u32,
    pub height: u32,
    pub seconds: f64,
    pub has_video: bool,
    pub fps: u32,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct Opened {
    stamp: Option<SystemTime>,
    source: OnceLock<Option<SharedSource>>,
}

#[derive(Default, Clone)]
pub struct Library {
    sources: Arc<Mutex<HashMap<String, Arc<Opened>>>>,
}

impl Library {
    pub fn source(&self, path: &str) -> Option<SharedSource> {
        let known = lock(&self.sources).get(path).cloned();
        if let Some(source) = known.as_ref().and_then(|entry| entry.source.get()).and_then(Option::as_ref) {
            return Some(source.clone());
        }
        let stamp = std::fs::metadata(path).and_then(|data| data.modified()).ok();
        let entry = {
            let mut sources = lock(&self.sources);
            let entry = sources.entry(path.to_string()).or_insert_with(|| Arc::new(Opened { stamp, source: OnceLock::new() }));
            if entry.stamp != stamp && matches!(entry.source.get(), Some(None)) {
                *entry = Arc::new(Opened { stamp, source: OnceLock::new() });
            }
            entry.clone()
        };
        entry.source.get_or_init(|| open(path)).clone()
    }

    pub fn keep(&self, wanted: impl Fn(&str) -> bool) {
        lock(&self.sources).retain(|path, _| wanted(path));
    }

    pub fn details(&self, path: &str) -> Option<MediaDetails> {
        let source = self.source(path)?;
        let info = source.info();
        let video = info.video.as_ref();
        Some(MediaDetails {
            width: video.map_or(0, |stream| stream.width),
            height: video.map_or(0, |stream| stream.height),
            seconds: info.duration.0 as f64 / filmcraft_time::TICKS_PER_SECOND as f64,
            has_video: video.is_some(),
            fps: video.filter(|_| info.kind == filmcraft_media::MediaKind::Movie).map_or(0, |stream| stream.frame_rate.as_f64().round() as u32),
        })
    }
}

fn open(path: &str) -> Option<SharedSource> {
    let result = std::panic::catch_unwind(|| {
        let file = Path::new(path);
        filmcraft_media::open_path(file, &filmcraft_codecs::openers())
    });
    match result {
        Ok(Ok(source)) => Some(source),
        _ => None,
    }
}

#[derive(Clone, PartialEq)]
pub struct FrameWant {
    pub path: String,
    pub seconds: f64,
    pub scale: f32,
}

#[derive(Default)]
struct FrameState {
    wants: Vec<FrameWant>,
    ready: HashMap<String, (f64, Arc<Image>)>,
}

#[derive(Clone)]
pub struct Frames {
    state: Arc<(Mutex<FrameState>, Condvar)>,
    generation: Arc<AtomicU64>,
}

impl Frames {
    pub fn new(library: Library, on_ready: Box<dyn Fn() + Send>) -> Self {
        let frames = Self { state: Arc::default(), generation: Arc::default() };
        let worker = frames.clone();
        let _ = std::thread::Builder::new().name("decode".into()).spawn(move || worker.run(library, on_ready));
        frames
    }

    pub fn want(&self, wants: Vec<FrameWant>) {
        let (state, signal) = &*self.state;
        let mut state = lock(state);
        if state.wants != wants {
            state.ready.retain(|key, _| wants.iter().any(|want| key.split('\u{0}').next() == Some(want.path.as_str())));
            state.wants = wants;
            signal.notify_one();
        }
    }

    pub fn latest(&self, key: &str) -> Option<Arc<Image>> {
        let state = lock(&self.state.0);
        if let Some((_, image)) = state.ready.get(key) {
            return Some(image.clone());
        }
        let path = key.split('\u{0}').next()?;
        let target = key.rsplit('\u{0}').next()?.parse::<f64>().ok()? / 1000.0;
        state
            .ready
            .iter()
            .filter(|(other, _)| other.split('\u{0}').next() == Some(path))
            .min_by(|a, b| (a.1 .0 - target).abs().total_cmp(&(b.1 .0 - target).abs()))
            .map(|(_, (_, image))| image.clone())
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    fn run(self, library: Library, on_ready: Box<dyn Fn() + Send>) {
        let (state, signal) = &*self.state;
        loop {
            let next = {
                let mut guard = lock(state);
                loop {
                    let pending = guard.wants.iter().find(|want| !guard.ready.contains_key(&voidedit_core::media_key(&want.path, want.seconds))).cloned();
                    match pending {
                        Some(want) => break want,
                        None => guard = signal.wait(guard).unwrap_or_else(|poisoned| poisoned.into_inner()),
                    }
                }
            };
            let image = library.source(&next.path).and_then(|source| decode(&source, &next));
            let image = image.unwrap_or_else(|| Arc::new(Image { width: 1, height: 1, pixels: vec![0, 0, 0, 0] }));
            {
                let mut guard = lock(state);
                guard.ready.insert(voidedit_core::media_key(&next.path, next.seconds), (next.seconds, image));
                let limit = guard.wants.len() + 1;
                while guard.ready.len() > limit {
                    let wants = guard.wants.clone();
                    let stale = guard.ready.keys().find(|key| !wants.iter().any(|want| &voidedit_core::media_key(&want.path, want.seconds) == *key)).cloned();
                    match stale {
                        Some(key) => {
                            guard.ready.remove(&key);
                        }
                        None => break,
                    }
                }
            }
            self.generation.fetch_add(1, Ordering::Relaxed);
            on_ready();
        }
    }
}

pub fn decode_now(library: &Library, want: &FrameWant) -> Option<Arc<Image>> {
    decode(&library.source(&want.path)?, want)
}

pub fn mono_samples(library: &Library, path: &str, rate: u32, range: std::ops::Range<f64>) -> Option<Vec<f32>> {
    let source = library.source(path)?;
    let info = source.info();
    info.audio()?;
    let duration = info.duration.0 as f64 / filmcraft_time::TICKS_PER_SECOND as f64;
    let first = (range.start.clamp(0.0, duration) * rate as f64) as usize;
    let total = ((range.end.clamp(0.0, duration) * rate as f64) as usize).saturating_sub(first);
    let mut samples = Vec::with_capacity(total);
    while samples.len() < total {
        let frames = (total - samples.len()).min(rate as usize * 10);
        let buffer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| source.audio((first + samples.len()) as i64, frames, rate))).ok()?.ok()?;
        let channels = buffer.channels.len().max(1) as f32;
        for index in 0..frames {
            samples.push(buffer.channels.iter().filter_map(|channel| channel.get(index)).sum::<f32>() / channels);
        }
    }
    Some(samples)
}

pub fn waveform(library: &Library, path: &str, points: usize) -> Option<Vec<f32>> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = lock(&ONE_AT_A_TIME);
    let source = library.source(path)?;
    let info = source.info();
    info.audio()?;
    let rate = 8_000u32;
    let total = (info.duration.0 as f64 / filmcraft_time::TICKS_PER_SECOND as f64 * rate as f64) as usize;
    let step = (total / points.max(1)).max(1);
    let mut peaks = Vec::with_capacity(points);
    let mut start = 0usize;
    while start < total && peaks.len() < points {
        let frames = step.min(400);
        let buffer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| source.audio(start as i64, frames, rate))).ok()?.ok()?;
        peaks.push(buffer.channels.iter().flat_map(|channel| channel.iter()).fold(0.0f32, |peak, sample| peak.max(sample.abs())));
        start += step;
    }
    Some(peaks)
}

fn decode(source: &SharedSource, want: &FrameWant) -> Option<Arc<Image>> {
    let request = FrameRequest { time: Tick::from_seconds_f64(want.seconds), scale: want.scale };
    let frame = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| source.video_frame(request))).ok()?.ok()?;
    let pixels = frame.to_rgba8();
    Some(Arc::new(Image { width: frame.width as usize, height: frame.height as usize, pixels }))
}

#[derive(Clone)]
pub struct AudioClip {
    pub path: String,
    pub start: f64,
    pub end: f64,
    pub media: TimeLine,
    pub gains: Vec<Gain>,
    pub pan: f32,
    pub bass: f32,
    pub treble: f32,
    pub fx: Vec<voidedit_audio::Effect>,
    pub spatial: voidedit_audio::Spatial,
}

#[derive(Clone)]
pub struct Gain {
    pub level: f32,
    pub volume: Param,
    pub fps: u32,
    pub clock: TimeLine,
    pub start: f64,
    pub end: f64,
    pub fade_in: f64,
    pub fade_out: f64,
}

impl Gain {
    pub fn at(&self, time: f64) -> f32 {
        let time = self.clock.at(time);
        let mut fade = 1.0f64;
        if self.fade_in > 0.0 {
            fade = fade.min((time - self.start) / self.fade_in);
        }
        if self.fade_out > 0.0 {
            fade = fade.min((self.end - time) / self.fade_out);
        }
        self.level * self.volume.at_rate((time * self.fps as f64) as f32, self.fps).max(0.0) / 100.0 * fade.clamp(0.0, 1.0) as f32
    }
}

#[derive(Default)]
struct Playback {
    clips: Arc<Vec<AudioClip>>,
    master: Arc<Vec<voidedit_audio::Effect>>,
    ring: VecDeque<f32>,
    playing: bool,
    from: f64,
    mixed: i64,
    session: u64,
}

#[derive(Clone)]
pub struct Audio {
    state: Arc<(Mutex<Playback>, Condvar)>,
    failed: Arc<AtomicBool>,
    rate: Arc<AtomicU32>,
    peak: Arc<AtomicU32>,
}

impl Audio {
    pub fn new(library: Library) -> Self {
        let audio = Self { state: Arc::default(), failed: Arc::default(), rate: Arc::new(AtomicU32::new(48_000)), peak: Arc::default() };
        let worker = audio.clone();
        let _ = std::thread::Builder::new().name("audio".into()).spawn(move || worker.run(library));
        audio
    }

    pub fn set_clips(&self, clips: Vec<AudioClip>, master: Vec<voidedit_audio::Effect>) {
        let mut state = lock(&self.state.0);
        state.clips = Arc::new(clips);
        state.master = Arc::new(master);
    }

    pub fn rate(&self) -> u32 {
        self.rate.load(Ordering::Relaxed)
    }

    pub fn preview(&self, mono: &[f32]) {
        let mut state = lock(&self.state.0);
        state.ring.clear();
        state.ring.extend(mono.iter().flat_map(|sample| [*sample * 0.8; 2]));
        self.state.1.notify_all();
    }

    pub fn play(&self, seconds: f64) {
        let mut state = lock(&self.state.0);
        state.ring.clear();
        state.from = seconds;
        state.mixed = 0;
        state.session += 1;
        state.playing = true;
        self.state.1.notify_all();
    }

    pub fn stop(&self) {
        let mut state = lock(&self.state.0);
        state.playing = false;
        state.session += 1;
        state.ring.clear();
    }

    pub fn peak(&self) -> f32 {
        f32::from_bits(self.peak.swap(0, Ordering::Relaxed))
    }

    fn open_output(&self) -> Option<cpal::Stream> {
        let device = cpal::default_host().default_output_device()?;
        let config = device.default_output_config().ok()?;
        self.rate.store(config.sample_rate(), Ordering::Relaxed);
        match config.sample_format() {
            SampleFormat::F32 => self.stream::<f32>(&device, &config.into()),
            SampleFormat::F64 => self.stream::<f64>(&device, &config.into()),
            SampleFormat::I16 => self.stream::<i16>(&device, &config.into()),
            SampleFormat::U16 => self.stream::<u16>(&device, &config.into()),
            SampleFormat::I32 => self.stream::<i32>(&device, &config.into()),
            SampleFormat::U8 => self.stream::<u8>(&device, &config.into()),
            _ => None,
        }
    }

    fn stream<T: SizedSample + FromSample<f32>>(&self, device: &cpal::Device, config: &cpal::StreamConfig) -> Option<cpal::Stream> {
        let channels = config.channels.max(1) as usize;
        let state = self.state.clone();
        let peak = self.peak.clone();
        let failed = self.failed.clone();
        device
            .build_output_stream(
                config,
                move |output: &mut [T], _| {
                    let mut state = lock(&state.0);
                    let mut loudest = f32::from_bits(peak.load(Ordering::Relaxed));
                    for frame in output.chunks_mut(channels) {
                        let left = state.ring.pop_front().unwrap_or(0.0);
                        let right = state.ring.pop_front().unwrap_or(left);
                        loudest = loudest.max(left.abs()).max(right.abs());
                        if let [only] = frame {
                            *only = T::from_sample((left + right) / 2.0);
                            continue;
                        }
                        for (index, sample) in frame.iter_mut().enumerate() {
                            *sample = T::from_sample(match index {
                                0 => left,
                                1 => right,
                                _ => 0.0,
                            });
                        }
                    }
                    peak.store(loudest.to_bits(), Ordering::Relaxed);
                },
                move |_| failed.store(true, Ordering::Relaxed),
                None,
            )
            .ok()
    }

    fn run(self, library: Library) {
        let mut stream = self.open_output();
        let mut running = false;
        let mut mixer = Mixer::default();
        let (state, signal) = &*self.state;
        loop {
            let mut guard = lock(state);
            if !guard.playing && guard.ring.is_empty() {
                if !running {
                    drop(signal.wait(guard));
                    continue;
                }
                let (idle, waited) = signal.wait_timeout(guard, AUDIO_IDLE).unwrap_or_else(|poisoned| poisoned.into_inner());
                if waited.timed_out() && !idle.playing && idle.ring.is_empty() {
                    drop(idle);
                    running = !stream.as_ref().is_some_and(|stream| stream.pause().is_ok());
                }
                continue;
            }
            let failed = self.failed.swap(false, Ordering::Relaxed);
            if failed || !running {
                let before = self.rate() as f64;
                drop(guard);
                if failed || stream.is_none() {
                    drop(stream.take());
                    stream = self.open_output();
                }
                running = stream.as_ref().is_some_and(|stream| stream.play().is_ok());
                guard = lock(state);
                if self.rate() as f64 != before {
                    guard.from += guard.mixed as f64 / before;
                    guard.mixed = 0;
                }
                if !running {
                    guard.ring.clear();
                    drop(signal.wait_timeout(guard, AUDIO_IDLE));
                    continue;
                }
            }
            let rate = self.rate();
            if !guard.playing || guard.ring.len() >= (rate as f64 * AUDIO_BUFFER_SECONDS) as usize * 2 {
                drop(signal.wait_timeout(guard, AUDIO_REFILL));
                continue;
            }
            let frames = (rate as f64 * AUDIO_CHUNK_SECONDS) as usize;
            let start = (guard.from * rate as f64).round() as i64 + guard.mixed;
            guard.mixed += frames as i64;
            let (session, clips, master) = (guard.session, guard.clips.clone(), guard.master.clone());
            drop(guard);
            let mixed = mixer.mix(&library, &clips, &master, start, frames, rate);
            let mut guard = lock(state);
            if guard.session == session {
                guard.ring.extend(mixed);
            }
        }
    }
}

const EFFECT_TAIL_SECONDS: f64 = 4.0;

#[derive(Default)]
struct ClipState {
    owner: (String, u64),
    low: [f32; 2],
    chain: voidedit_audio::Chain,
    spatial: voidedit_audio::SpatialState,
}

#[derive(Default)]
pub struct Mixer {
    clips: std::collections::HashMap<usize, ClipState>,
    master: voidedit_audio::Chain,
    next: i64,
}

impl Mixer {
    pub fn mix(&mut self, library: &Library, clips: &[AudioClip], master: &[voidedit_audio::Effect], start: i64, frames: usize, rate: u32) -> Vec<f32> {
        if start != self.next {
            self.clips.clear();
            self.master = voidedit_audio::Chain::default();
        }
        self.next = start + frames as i64;
        let mut out_left = vec![0.0f32; frames];
        let mut out_right = vec![0.0f32; frames];
        let mut left = vec![0.0f32; frames];
        let mut right = vec![0.0f32; frames];
        let time = start as f64 / rate as f64;
        let length = frames as f64 / rate as f64;
        for (index, clip) in clips.iter().enumerate() {
            let inside = time + length > clip.start && time < clip.end;
            let processed = !clip.fx.is_empty() || clip.spatial.enabled;
            let in_tail = processed && !inside && time >= clip.end && time < clip.end + EFFECT_TAIL_SECONDS;
            if !inside && !in_tail {
                self.clips.remove(&index);
                continue;
            }
            let state = self.clips.entry(index).or_default();
            if state.owner.0 != clip.path || state.owner.1 != clip.start.to_bits() {
                *state = ClipState { owner: (clip.path.clone(), clip.start.to_bits()), ..ClipState::default() };
            }
            left.fill(0.0);
            right.fill(0.0);
            if inside {
                render_clip(library, clip, start, rate, &mut state.low, (&mut left, &mut right));
            }
            if processed {
                state.chain.process(&clip.fx, &mut left, &mut right, rate);
                if clip.spatial.enabled {
                    clip.spatial.process(&mut state.spatial, &mut left, &mut right, rate);
                }
            }
            for position in 0..frames {
                out_left[position] += left[position];
                out_right[position] += right[position];
            }
        }
        self.master.process(master, &mut out_left, &mut out_right, rate);
        let mut mixed = Vec::with_capacity(frames * 2);
        for (l, r) in out_left.iter().zip(&out_right) {
            mixed.push(l.clamp(-1.0, 1.0));
            mixed.push(r.clamp(-1.0, 1.0));
        }
        mixed
    }
}

fn render_clip(library: &Library, clip: &AudioClip, start: i64, rate: u32, low: &mut [f32; 2], out: (&mut [f32], &mut [f32])) {
    let Some(source) = library.source(&clip.path) else { return };
    if source.info().audio().is_none() {
        return;
    }
    let edge = |seconds: f64| ((seconds * rate as f64).round() as i64 - start).clamp(0, out.0.len() as i64) as usize;
    let (first, last) = (edge(clip.start), edge(clip.end));
    if first >= last {
        return;
    }
    let step = clip.media.rate;
    let mut base = clip.media.at(start as f64 / rate as f64) * rate as f64 - if step < 0.0 { 1.0 } else { 0.0 };
    if step.abs() == 1.0 {
        base = base.round();
    }
    let position = |index: usize| base + index as f64 * step;
    let (one, other) = (position(first), position(last - 1));
    let origin = one.min(other).floor().max(0.0) as i64;
    let count = one.max(other).floor() as i64 + 2 - origin;
    if count <= 0 {
        return;
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| source.audio(origin, count as usize, rate)));
    let Ok(Ok(buffer)) = result else { return };
    let Some(left) = buffer.channels.first() else { return };
    let right = buffer.channels.get(1).unwrap_or(left);
    let pan = [(1.0 - clip.pan).min(1.0), (1.0 + clip.pan).min(1.0)];
    let (bass, treble) = (10f32.powf(clip.bass / 20.0), 10f32.powf(clip.treble / 20.0));
    let gain_at = |index: usize| clip.gains.iter().map(|gain| gain.at((start + index as i64) as f64 / rate as f64)).product::<f32>();
    for block in (first..last).step_by(GAIN_STEP) {
        let end = (block + GAIN_STEP).min(last);
        let gain = gain_at(block);
        let slope = (gain_at(end) - gain) / (end - block) as f32;
        for index in block..end {
            let at = position(index) - origin as f64;
            if at < 0.0 {
                continue;
            }
            let (whole, part) = (at as usize, (at - at.floor()) as f32);
            let level = gain + slope * (index - block) as f32;
            for (channel, samples) in [left, right].into_iter().enumerate() {
                let Some(value) = samples.get(whole) else { continue };
                let value = value + (samples.get(whole + 1).unwrap_or(value) - value) * part;
                low[channel] += (value - low[channel]) * 0.05;
                let shaped = (low[channel] * bass + (value - low[channel]) * treble) * level * pan[channel];
                if channel == 0 { out.0[index] += shaped } else { out.1[index] += shaped }
            }
        }
    }
}

pub fn match_patch(previous: &Image, next: &Image, center: (i64, i64), patch: i64, search: i64) -> Option<(i64, i64)> {
    let luma = |image: &Image, x: i64, y: i64| -> Option<i64> {
        if x < 0 || y < 0 || x >= image.width as i64 || y >= image.height as i64 {
            return None;
        }
        let start = (y as usize * image.width + x as usize) * 4;
        let pixel = image.pixels.get(start..start + 3)?;
        Some(pixel[0] as i64 * 2 + pixel[1] as i64 * 5 + pixel[2] as i64)
    };
    let mut best: Option<(i64, (i64, i64))> = None;
    for dy in -search..=search {
        for dx in -search..=search {
            let mut score = 0i64;
            let mut valid = true;
            'patch: for py in -patch..=patch {
                for px in -patch..=patch {
                    let (Some(a), Some(b)) = (luma(previous, center.0 + px, center.1 + py), luma(next, center.0 + dx + px, center.1 + dy + py)) else {
                        valid = false;
                        break 'patch;
                    };
                    score += (a - b).abs();
                }
            }
            let penalty = (dx.abs() + dy.abs()) * 2;
            if valid && best.is_none_or(|(top, _)| score + penalty < top) {
                best = Some((score + penalty, (center.0 + dx, center.1 + dy)));
            }
        }
    }
    best.map(|(_, point)| point)
}

pub fn track_point(library: &Library, path: &str, times: &[f64], start: (i64, i64), mut report: impl FnMut(usize, (i64, i64)) -> bool) -> Option<()> {
    let source = library.source(path)?;
    let want = |seconds: f64| FrameWant { path: path.to_string(), seconds, scale: 1.0 };
    let (first, rest) = times.split_first()?;
    let mut previous = decode(&source, &want(*first))?;
    let mut point = start;
    for (index, seconds) in rest.iter().enumerate() {
        let next = decode(&source, &want(*seconds))?;
        point = match_patch(&previous, &next, point, 12, 24)?;
        if !report(index + 1, point) {
            break;
        }
        previous = next;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracking_follows_a_moving_square() {
        let image = |x0: usize| {
            let mut pixels = vec![0u8; 128 * 128 * 4];
            for y in 50..70 {
                for x in x0..x0 + 20 {
                    pixels[(y * 128 + x) * 4] = 255;
                    pixels[(y * 128 + x) * 4 + 1] = 255;
                }
            }
            Image { width: 128, height: 128, pixels }
        };
        assert_eq!(match_patch(&image(40), &image(47), (50, 60), 12, 24), Some((57, 60)));
    }

    #[test]
    fn missing_files_do_not_crash() {
        let library = Library::default();
        assert!(library.source("does-not-exist.mp4").is_none());
        assert!(library.details("does-not-exist.mp4").is_none());
    }

    fn ramp_file(name: &str) -> String {
        let samples: Vec<f32> = (0..48_000).map(|index| index as f32 / 60_000.0).collect();
        let path = std::env::temp_dir().join(format!("voidedit-{name}-{}.wav", std::process::id()));
        std::fs::write(&path, voidedit_audio::wav_bytes(&samples, 48_000)).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn clip_of(path: &str, start: f64, end: f64, media: TimeLine) -> AudioClip {
        AudioClip { path: path.into(), start, end, media, gains: Vec::new(), pan: 0.0, bass: 0.0, treble: 0.0, fx: Vec::new(), spatial: Default::default() }
    }

    fn left(clips: &[AudioClip], chunk: usize, total: usize) -> Vec<f32> {
        let (library, mut mixer, mut out) = (Library::default(), Mixer::default(), Vec::new());
        while out.len() < total {
            let frames = chunk.min(total - out.len());
            out.extend(mixer.mix(&library, clips, &[], out.len() as i64, frames, 48_000).into_iter().step_by(2));
        }
        out
    }

    #[test]
    fn audio_lands_on_the_exact_sample_at_any_block_size() {
        let path = ramp_file("ramp");
        let value = |index: f64| (index / 60_000.0) as f32;
        let forward = [clip_of(&path, 0.1, 0.3, TimeLine { rate: 1.0, shift: 0.05 })];
        let reverse = [clip_of(&path, 0.1, 0.3, TimeLine { rate: -1.0, shift: 0.35 })];
        let double = [clip_of(&path, 0.1, 0.3, TimeLine { rate: 2.0, shift: -0.2 })];
        for chunk in [480, 1000, 4800] {
            let sound = left(&forward, chunk, 19_200);
            assert_eq!((sound[4799], sound[14_400]), (0.0, 0.0));
            assert!((sound[4800] - value(7200.0)).abs() < 1e-3 && (sound[14_399] - value(16_799.0)).abs() < 1e-3);
            let sound = left(&reverse, chunk, 19_200);
            assert!((sound[4800] - value(11_999.0)).abs() < 1e-3 && (sound[14_399] - value(2400.0)).abs() < 1e-3);
            let sound = left(&double, chunk, 19_200);
            assert!(sound[4800].abs() < 1e-3 && (sound[10_000] - value(10_400.0)).abs() < 1e-3);
        }
        let mut toned = forward.clone();
        toned[0].bass = 9.0;
        toned[0].treble = -6.0;
        let (small, large) = (left(&toned, 480, 19_200), left(&toned, 4800, 19_200));
        assert!(small.iter().zip(&large).all(|(a, b)| (a - b).abs() < 1e-4));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn volume_keys_and_fades_shape_the_sound() {
        let mut volume = Param::new(100.0);
        volume.set_key(0, 0.0);
        volume.set_key(30, 100.0);
        let gain = Gain { level: 0.5, volume, fps: 30, clock: TimeLine { rate: 1.0, shift: 0.0 }, start: 0.0, end: 2.0, fade_in: 0.0, fade_out: 1.0 };
        assert!((gain.at(0.5) - 0.25).abs() < 0.01);
        assert!((gain.at(1.5) - 0.25).abs() < 0.01);
    }

    #[test]
    fn a_file_that_appears_later_is_opened() {
        let path = ramp_file("later");
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let library = Library::default();
        assert!(library.details(&path).is_none());
        std::fs::write(&path, bytes).unwrap();
        assert!(library.details(&path).is_some());
        library.keep(|_| false);
        std::fs::remove_file(&path).unwrap();
        assert!(library.details(&path).is_none());
    }

    #[test]
    fn mix_with_no_clips_is_silent() {
        let mixed = Mixer::default().mix(&Library::default(), &[], &[], 0, 8, 48_000);
        assert_eq!(mixed, vec![0.0; 16]);
    }
}
