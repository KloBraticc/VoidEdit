#[cfg(windows)]
mod hardware;

use rayon::prelude::*;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use filmcraft_h264enc::{Encoder, EncoderConfig, PacketFormat, Preset, RateControl};
use filmcraft_isobmff::{AvcConfig, Brand, Mp4Writer, SampleEntry, TrackConfig, WriteSample, WriterOptions};
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::ImageEncoder;
use voidedit_core::{Blend, MaskShape, Project, TimeLine, TrackKind};
use voidedit_media::{decode_now, AudioClip, FrameWant, Gain, Library, Mixer};
use voidedit_render::{render_final, upscale, Frame, Image};

const AUDIO_RATE: u32 = 48_000;
const SOURCE_STEPS: f64 = 240.0;
const RENDER_AHEAD: usize = 8;
pub const CANCELLED: &str = "cancelled";

#[derive(Default)]
pub struct Progress {
    pub done: AtomicU32,
    pub total: AtomicU32,
    pub cancel: AtomicBool,
}

impl Progress {
    fn check(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::Relaxed) { Err(CANCELLED.into()) } else { Ok(()) }
    }
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

pub fn audio_clips(project: &Project) -> Vec<AudioClip> {
    let fps = project.fps.max(1) as f64;
    let mut clips = Vec::new();
    for clip in &project.clips {
        let track = project.tracks.get(clip.track);
        if clip.muted || track.is_some_and(|track| track.muted) {
            continue;
        }
        let (start, end) = (clip.start as f64 / fps, clip.end as f64 / fps);
        let line = clip.source_line(project.fps);
        let pan = clip.pan + track.map_or(0.0, |track| track.pan);
        let gain = Gain {
            level: track.map_or(1.0, |track| track.volume.max(0.0) / 100.0) * project.master_volume.max(0.0) / 100.0,
            volume: clip.volume.clone(),
            fps: project.fps,
            clock: TimeLine { rate: 1.0, shift: 0.0 },
            start,
            end,
            fade_in: clip.fade_in as f64 / fps,
            fade_out: clip.fade_out as f64 / fps,
        };
        if let Some(inner) = &clip.nested {
            for mut child in audio_clips(inner) {
                let (one, other) = (line.inverse(child.start), line.inverse(child.end));
                child.start = one.min(other).max(start);
                child.end = one.max(other).min(end);
                if child.end <= child.start {
                    continue;
                }
                child.media = child.media.after(&line);
                for gain in &mut child.gains {
                    gain.clock = gain.clock.after(&line);
                }
                child.gains.push(gain.clone());
                child.pan = (child.pan + pan).clamp(-1.0, 1.0);
                child.bass += clip.bass;
                child.treble += clip.treble;
                child.fx.extend(clip.audio_fx.iter().cloned());
                if !child.spatial.enabled {
                    child.spatial = clip.spatial.clone();
                }
                clips.push(child);
            }
        } else if let Some(path) = &clip.media {
            clips.push(AudioClip {
                path: path.clone(),
                start,
                end,
                media: line,
                gains: vec![gain],
                pan: pan.clamp(-1.0, 1.0),
                bass: clip.bass,
                treble: clip.treble,
                fx: clip.audio_fx.clone(),
                spatial: clip.spatial.clone(),
            });
        }
    }
    clips
}

#[derive(Clone, Copy, PartialEq)]
pub struct ExportOptions {
    pub scale: f32,
    pub quality: f32,
    pub format: ExportFormat,
    pub hardware: bool,
    pub fps: u32,
    pub upscale: u32,
    pub sharpen: f32,
    pub speed: ExportSpeed,
    pub rate: ExportRate,
    pub bitrate: u32,
    pub keyframes: u32,
    pub main_profile: bool,
    pub audio: bool,
    pub audio_kbps: u32,
    pub first_frame: u32,
    pub last_frame: u32,
    pub open_folder: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExportSpeed {
    Fastest,
    Balanced,
    Best,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExportRate {
    Quality,
    Constant,
    Variable,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ExportFormat {
    Mp4,
    PngSequence,
    Wav,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self { scale: 1.0, quality: 23.0, format: ExportFormat::Mp4, hardware: true, fps: 0, upscale: 1, sharpen: 0.4, speed: ExportSpeed::Balanced, rate: ExportRate::Quality, bitrate: 12_000, keyframes: 250, main_profile: false, audio: true, audio_kbps: 192, first_frame: 0, last_frame: 0, open_folder: true }
    }
}

pub struct Estimate {
    pub frames: u32,
    pub bytes: Option<u64>,
}

pub fn estimate(project: &Project, options: &ExportOptions) -> Estimate {
    let plan = Plan::new(project, options);
    let seconds = plan.total as f64 / plan.fps as f64;
    let bytes = match options.format {
        ExportFormat::PngSequence => None,
        ExportFormat::Wav => Some(seconds * AUDIO_RATE as f64 * 4.0),
        ExportFormat::Mp4 => {
            let picture = match options.rate {
                ExportRate::Quality => (plan.width * plan.height) as f64 * plan.fps as f64 * 0.03 * 2f64.powf((23.0 - options.quality as f64) / 7.0),
                ExportRate::Constant | ExportRate::Variable => options.bitrate as f64 * 1000.0,
            };
            let sound = if options.audio { options.audio_kbps as f64 * 1000.0 } else { 0.0 };
            Some((picture + sound) * seconds / 8.0)
        }
    };
    Estimate { frames: plan.total, bytes: bytes.map(|bytes| bytes as u64) }
}

struct Plan {
    first: u32,
    total: u32,
    project_fps: u32,
    fps: u32,
    width: usize,
    height: usize,
    scale: f32,
    enlarge: bool,
    sharpen: f32,
}

impl Plan {
    fn new(project: &Project, options: &ExportOptions) -> Self {
        let scale = options.scale.clamp(0.1, 1.0);
        let factor = options.upscale.clamp(1, 4) as usize;
        let side = |length: u32| (((length as f32 * scale) as usize * factor) & !1).max(2);
        let project_fps = project.fps.max(1);
        let fps = if options.fps == 0 { project_fps } else { options.fps.min(project_fps) };
        let end = project.end_frame().max(1);
        let last = if options.last_frame == 0 { end } else { options.last_frame.min(end) };
        let first = options.first_frame.min(last - 1);
        let total = ((last - first) as u64 * fps as u64).div_ceil(project_fps as u64).max(1) as u32;
        Self { first, total, project_fps, fps, width: side(project.width), height: side(project.height), scale, enlarge: factor > 1, sharpen: options.sharpen }
    }

    fn source(&self, position: u32) -> u32 {
        self.first + (position as u64 * self.project_fps as u64 / self.fps as u64) as u32
    }

    fn sound(&self, position: u32) -> i64 {
        self.first as i64 * AUDIO_RATE as i64 / self.project_fps as i64 + position as i64 * AUDIO_RATE as i64 / self.fps as i64
    }

    fn finish(&self, frame: Frame) -> Frame {
        if !self.enlarge {
            return frame;
        }
        let mut enlarged = Frame::default();
        upscale(&frame, self.width, self.height, self.sharpen, &mut enlarged);
        enlarged
    }
}

struct Sound<'a> {
    library: &'a Library,
    project: &'a Project,
    clips: Vec<AudioClip>,
    mixer: Mixer,
    position: i64,
}

impl<'a> Sound<'a> {
    fn new(project: &'a Project, library: &'a Library, plan: &Plan) -> Self {
        Self { library, project, clips: audio_clips(project), mixer: Mixer::default(), position: plan.sound(0) }
    }

    fn until(&mut self, end: i64) -> Vec<f32> {
        let frames = (end - self.position).max(0) as usize;
        let mixed = self.mixer.mix(self.library, &self.clips, &self.project.master_fx, self.position, frames, AUDIO_RATE);
        self.position += frames as i64;
        mixed
    }
}

struct Planes {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

fn to_yuv(frame: &Frame, width: usize, height: usize) -> Planes {
    let mut planes = Planes { y: vec![0; width * height], u: vec![0; width * height / 4], v: vec![0; width * height / 4] };
    let at = |column: usize, row: usize| {
        let start = (row.min(frame.height - 1) * frame.width + column.min(frame.width - 1)) * 4;
        (frame.pixels[start] as i32, frame.pixels[start + 1] as i32, frame.pixels[start + 2] as i32)
    };
    planes.y.par_chunks_mut(width).enumerate().for_each(|(row, line)| {
        for (column, out) in line.iter_mut().enumerate() {
            let (r, g, b) = at(column, row);
            *out = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8;
        }
    });
    let half = width / 2;
    planes.u.par_chunks_mut(half).zip(planes.v.par_chunks_mut(half)).enumerate().for_each(|(row, (line_u, line_v))| {
        for column in 0..half {
            let (mut r, mut g, mut b) = (2, 2, 2);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let pixel = at(column * 2 + dx, row * 2 + dy);
                r += pixel.0;
                g += pixel.1;
                b += pixel.2;
            }
            let (r, g, b) = (r / 4, g / 4, b / 4);
            line_u[column] = (((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128) as u8;
            line_v[column] = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128) as u8;
        }
    });
    planes
}

fn gather(project: &Project, library: &Library, index: u32) -> HashMap<String, Arc<Image>> {
    let mut found = Vec::new();
    project.wanted_media(index, 0, &mut found);
    for time in project.shutter_times(index, false) {
        project.wanted_media_at(index, time, 0, &mut found);
    }
    found.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    found.dedup();
    let mut images = HashMap::new();
    for (path, seconds) in found {
        let key = voidedit_core::media_key(&path, seconds);
        if let Some(image) = decode_now(library, &FrameWant { path, seconds, scale: 1.0 }) {
            images.insert(key, image);
        }
    }
    images
}

fn plain_picture<'a>(project: &Project, plan: &Plan, index: u32, images: &'a HashMap<String, Arc<Image>>) -> Option<&'a Arc<Image>> {
    let mut active = project.clips.iter().filter(|clip| clip.visible && index >= clip.start && index < clip.end && project.tracks.get(clip.track).is_some_and(|track| track.kind == TrackKind::Video));
    let (Some(clip), None) = (active.next(), active.next()) else { return None };
    let (width, height) = (project.width as f32, project.height as f32);
    let near = |value: f32, target: f32, slack: f32| (value - target).abs() < slack;
    let fills = near(clip.width * clip.scale.base / 100.0, width, 0.5) && near(clip.height * clip.scale.base / 100.0, height, 0.5);
    let centered = near(clip.x.base, width / 2.0, 0.01) && near(clip.y.base, height / 2.0, 0.01);
    let flat = [&clip.rotation, &clip.rotation_x, &clip.rotation_y, &clip.depth].iter().all(|param| param.base == 0.0) && clip.opacity.base >= 100.0;
    let untouched = clip.media.is_some() && clip.effects.is_empty() && clip.mask.shape == MaskShape::None && clip.blend == Blend::Normal;
    if !(plan.scale >= 1.0 && images.len() == 1 && fills && centered && flat && untouched) || project.has_movement() || project.shutter_times(index, false).len() != 1 {
        return None;
    }
    let image = images.values().next()?;
    (image.width == project.width as usize && image.height == project.height as usize && image.pixels.chunks_exact(4).all(|pixel| pixel[3] == 255)).then_some(image)
}

fn each_frame<T: Send + Sync>(project: &Project, library: &Library, plan: &Plan, progress: &Progress, convert: impl Fn(Frame) -> T + Sync + Send, mut consume: impl FnMut(u32, &T) -> Result<(), String>) -> Result<(), String> {
    progress.done.store(0, Ordering::Relaxed);
    progress.total.store(plan.total, Ordering::Relaxed);
    let mut written = 0;
    std::thread::scope(|scope| -> Result<(), String> {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<Arc<T>>(RENDER_AHEAD);
        scope.spawn(move || produce_frames(project, library, plan, progress, sender, convert));
        for ready in receiver {
            progress.check()?;
            consume(written, &ready)?;
            written += 1;
            progress.done.store(written, Ordering::Relaxed);
        }
        Ok(())
    })?;
    progress.check()?;
    if written < plan.total { Err(format!("Only {written} of {} frames could be rendered", plan.total)) } else { Ok(()) }
}

fn produce_frames<T: Send + Sync>(project: &Project, library: &Library, plan: &Plan, progress: &Progress, sender: std::sync::mpsc::SyncSender<Arc<T>>, convert: impl Fn(Frame) -> T + Sync) {
    let reusable = !project.has_motion();
    let batch_size = std::thread::available_parallelism().map_or(4, |count| count.get()).clamp(2, RENDER_AHEAD);
    let mut previous: Option<(Vec<String>, Arc<T>)> = None;
    let mut next = 0u32;
    while next < plan.total {
        let mut batch: Vec<(Option<u32>, HashMap<String, Arc<Image>>, Vec<String>)> = Vec::with_capacity(batch_size);
        while next < plan.total && batch.len() < batch_size {
            if progress.check().is_err() {
                return;
            }
            let index = plan.source(next);
            next += 1;
            let mut wanted = Vec::new();
            project.wanted_media(index, 0, &mut wanted);
            let mut keys: Vec<String> = wanted.iter().map(|(path, seconds)| voidedit_core::media_key(path, (*seconds * SOURCE_STEPS).floor() / SOURCE_STEPS)).collect();
            keys.extend(project.clips.iter().enumerate().filter(|(_, clip)| index >= clip.start && index < clip.end).map(|(number, _)| number.to_string()));
            let last_keys = batch.last().map(|item| &item.2).or(previous.as_ref().map(|item| &item.0));
            if reusable && last_keys == Some(&keys) {
                batch.push((None, HashMap::new(), keys));
            } else {
                batch.push((Some(index), gather(project, library, index), keys));
            }
        }
        let finished: Vec<Option<Arc<T>>> = batch
            .par_iter()
            .map(|(index, images, _)| {
                let index = (*index)?;
                let mut frame = Frame::default();
                match plain_picture(project, plan, index, images) {
                    Some(image) => frame = Frame { width: image.width, height: image.height, pixels: image.pixels.clone() },
                    None => render_final(project, index, plan.scale, &mut frame, &|name| images.get(name).cloned()),
                }
                Some(Arc::new(convert(plan.finish(frame))))
            })
            .collect();
        for ((_, _, keys), ready) in batch.into_iter().zip(finished) {
            let Some(ready) = ready.or_else(|| previous.as_ref().map(|item| item.1.clone())) else { return };
            previous = Some((keys, ready.clone()));
            if sender.send(ready).is_err() {
                return;
            }
        }
    }
}

fn write_wav(project: &Project, library: &Library, plan: &Plan, path: &Path, progress: &Progress) -> Result<(), String> {
    progress.done.store(0, Ordering::Relaxed);
    progress.total.store(plan.total, Ordering::Relaxed);
    let start = plan.sound(0);
    let samples = plan.sound(plan.total) - start;
    let bytes = u32::try_from(samples * 4 + 36).map_err(|_| "This is too long for a WAV file".to_string())? - 36;
    let mut header = Vec::with_capacity(44);
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&(36 + bytes).to_le_bytes());
    header.extend_from_slice(b"WAVEfmt ");
    header.extend_from_slice(&16u32.to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&2u16.to_le_bytes());
    header.extend_from_slice(&AUDIO_RATE.to_le_bytes());
    header.extend_from_slice(&(AUDIO_RATE * 4).to_le_bytes());
    header.extend_from_slice(&4u16.to_le_bytes());
    header.extend_from_slice(&16u16.to_le_bytes());
    header.extend_from_slice(b"data");
    header.extend_from_slice(&bytes.to_le_bytes());
    let mut file = BufWriter::new(File::create(path).map_err(text)?);
    file.write_all(&header).map_err(text)?;
    let mut sound = Sound::new(project, library, plan);
    while sound.position < start + samples {
        progress.check()?;
        for sample in sound.until((sound.position + 4800).min(start + samples)) {
            file.write_all(&((sample * 32767.0).round() as i16).to_le_bytes()).map_err(text)?;
        }
        progress.done.store(((sound.position - start) * plan.total as i64 / samples.max(1)) as u32, Ordering::Relaxed);
    }
    file.flush().map_err(text)
}

fn png_bytes(frame: &Frame) -> Result<Vec<u8>, String> {
    let colors: Vec<u8> = frame.pixels.chunks_exact(4).flat_map(|pixel| [pixel[0], pixel[1], pixel[2]]).collect();
    let mut bytes = Vec::new();
    PngEncoder::new_with_quality(&mut bytes, CompressionType::Default, FilterType::Adaptive).write_image(&colors, frame.width as u32, frame.height as u32, image::ExtendedColorType::Rgb8).map_err(text)?;
    Ok(bytes)
}

fn write_png_sequence(project: &Project, library: &Library, plan: &Plan, folder: &Path, progress: &Progress) -> Result<(), String> {
    std::fs::create_dir_all(folder).map_err(text)?;
    each_frame(project, library, plan, progress, |frame| png_bytes(&frame), |position, bytes| {
        let bytes = bytes.as_ref().map_err(String::clone)?;
        std::fs::write(folder.join(format!("frame_{:06}.png", plan.source(position))), bytes).map_err(text)
    })
}

fn part_of(path: &Path) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let mark = std::process::id();
    path.with_file_name(match path.extension() {
        Some(extension) => format!("{stem}.{mark}.part.{}", extension.to_string_lossy()),
        None => format!("{stem}.{mark}.part"),
    })
}

fn discard(part: &Path) {
    let _ = if part.is_dir() { std::fs::remove_dir_all(part) } else { std::fs::remove_file(part) };
}

fn publish(part: &Path, path: &Path) -> std::io::Result<()> {
    if !part.is_dir() {
        return std::fs::rename(part, path);
    }
    std::fs::create_dir_all(path)?;
    for entry in std::fs::read_dir(part)? {
        let entry = entry?;
        std::fs::rename(entry.path(), path.join(entry.file_name()))?;
    }
    std::fs::remove_dir(part)
}

pub fn export_with(project: &Project, library: &Library, path: &Path, options: ExportOptions, progress: &Arc<Progress>) -> Result<(), String> {
    let plan = Plan::new(project, &options);
    let part = part_of(path);
    let result = match options.format {
        ExportFormat::Wav => write_wav(project, library, &plan, &part, progress),
        ExportFormat::PngSequence => write_png_sequence(project, library, &plan, &part, progress),
        ExportFormat::Mp4 => write_video(project, library, &plan, &part, &options, progress),
    };
    if let Err(error) = result {
        discard(&part);
        return Err(error);
    }
    publish(&part, path).map_err(|error| format!("The finished export was kept as {} because {} could not be replaced: {error}", part.display(), path.display()))
}

pub fn export(project: &Project, library: &Library, path: &Path, progress: &Arc<Progress>) -> Result<(), String> {
    export_with(project, library, path, ExportOptions { hardware: false, ..ExportOptions::default() }, progress)
}

fn write_video(project: &Project, library: &Library, plan: &Plan, path: &Path, options: &ExportOptions, progress: &Progress) -> Result<(), String> {
    #[cfg(windows)]
    if options.hardware && hardware_available() {
        match write_hardware(project, library, plan, path, options, progress) {
            Err(error) if error != CANCELLED => {}
            result => return result,
        }
    }
    write_software(project, library, plan, path, options, progress)
}

#[cfg(windows)]
fn write_hardware(project: &Project, library: &Library, plan: &Plan, path: &Path, options: &ExportOptions, progress: &Progress) -> Result<(), String> {
    let rate = match options.rate {
        ExportRate::Quality => {
            let bits_per_pixel = 0.06 * 2f64.powf((23.0 - options.quality.clamp(10.0, 40.0) as f64) / 6.0);
            let kbps = ((plan.width * plan.height) as f64 * plan.fps as f64 * bits_per_pixel / 1000.0).clamp(500.0, 200_000.0) as u32;
            hardware::Rate::Quality { qp: options.quality.clamp(10.0, 40.0).round() as u32, kbps }
        }
        ExportRate::Constant => hardware::Rate::Constant { kbps: options.bitrate.max(100) },
        ExportRate::Variable => hardware::Rate::Variable { kbps: options.bitrate.max(100) },
    };
    let mut sound = Sound::new(project, library, plan);
    let audio = (!sound.clips.is_empty() && options.audio).then_some((AUDIO_RATE, options.audio_kbps));
    let settings = hardware::VideoSettings { width: plan.width as u32, height: plan.height as u32, fps: plan.fps, rate, keyframes: options.keyframes.max(1), main_profile: options.main_profile };
    let mut writer = hardware::HardwareWriter::new(path, &settings, audio).map_err(text)?;
    each_frame(project, library, plan, progress, |frame| to_yuv(&frame, plan.width, plan.height), |position, planes| {
        writer.video(&planes.y, &planes.u, &planes.v).map_err(text)?;
        if audio.is_some() {
            writer.audio(&sound.until(plan.sound(position + 1))).map_err(text)?;
        }
        Ok(())
    })?;
    writer.finish().map_err(text)
}

pub fn hardware_available() -> bool {
    #[cfg(windows)]
    {
        static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *AVAILABLE.get_or_init(hardware::available)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn write_software(project: &Project, library: &Library, plan: &Plan, path: &Path, options: &ExportOptions, progress: &Progress) -> Result<(), String> {
    let mut config = EncoderConfig::new(plan.width as u32, plan.height as u32, plan.fps, 1);
    config.format = PacketFormat::LengthPrefixed;
    config.rate = match options.rate {
        ExportRate::Quality => RateControl::Crf(options.quality.clamp(10.0, 40.0)),
        ExportRate::Constant => RateControl::Cbr { kbps: options.bitrate.max(100) },
        ExportRate::Variable => RateControl::Vbr { target_kbps: options.bitrate.max(100), max_kbps: options.bitrate.max(100) * 2 },
    };
    config.preset = match options.speed {
        ExportSpeed::Fastest => Preset::Speed,
        ExportSpeed::Balanced => Preset::Balanced,
        ExportSpeed::Best => Preset::Quality,
    };
    if options.speed == ExportSpeed::Fastest {
        config.bframes = 0;
        config.slices = std::thread::available_parallelism().map_or(4, |count| count.get()).min(16);
    }
    config.keyint = options.keyframes.max(1);
    if options.main_profile {
        config.profile = filmcraft_h264enc::Profile::Main;
    }
    let mut encoder = Encoder::new(config).map_err(|error| format!("{error:?}"))?;
    let file = BufWriter::new(File::create(path).map_err(text)?);
    let mut writer = Mp4Writer::new(file, WriterOptions::new(Brand::Mp4)).map_err(text)?;
    let avc = AvcConfig::parse(&encoder.avcc()).map_err(|error| format!("{error:?}"))?;
    let mut track = TrackConfig::new(SampleEntry::avc(avc, plan.width as u16, plan.height as u16), plan.fps);
    track.media_start = (encoder.delay() > 0).then_some(1);
    let video = writer.add_track(track).map_err(text)?;
    let mut sound = Sound::new(project, library, plan);
    let mut audio = if sound.clips.is_empty() || !options.audio {
        None
    } else {
        let aac = filmcraft_aac::Encoder::new(filmcraft_aac::EncoderConfig::cbr(AUDIO_RATE, 2, options.audio_kbps.clamp(64, 320) * 1000)).map_err(|error| format!("{error:?}"))?;
        let mut track = TrackConfig::new(SampleEntry::aac(aac.audio_specific_config(), 2, AUDIO_RATE), AUDIO_RATE);
        track.media_start = Some(aac.priming_samples() as i64);
        Some((aac, writer.add_track(track).map_err(text)?))
    };
    each_frame(project, library, plan, progress, |frame| to_yuv(&frame, plan.width, plan.height), |position, planes| {
        let input = filmcraft_h264enc::YuvFrame { y: &planes.y, u: &planes.u, v: &planes.v, y_stride: plan.width, uv_stride: plan.width / 2 };
        for packet in encoder.encode(&input, position as i64).map_err(|error| format!("{error:?}"))? {
            write_picture(&mut writer, video, &packet)?;
        }
        if let Some((aac, track)) = &mut audio {
            let mixed = sound.until(plan.sound(position + 1));
            let left: Vec<f32> = mixed.iter().step_by(2).copied().collect();
            let right: Vec<f32> = mixed.iter().skip(1).step_by(2).copied().collect();
            for unit in aac.encode(&[&left, &right]) {
                write_sound(&mut writer, *track, &unit)?;
            }
        }
        Ok(())
    })?;
    for packet in encoder.flush() {
        write_picture(&mut writer, video, &packet)?;
    }
    if let Some((aac, track)) = &mut audio {
        for unit in aac.flush() {
            write_sound(&mut writer, *track, &unit)?;
        }
    }
    writer.finish().map(|_| ()).map_err(text)
}

fn write_picture(writer: &mut Mp4Writer<BufWriter<File>>, track: usize, packet: &filmcraft_h264enc::Packet) -> Result<(), String> {
    writer.write_sample(track, WriteSample { data: &packet.data, duration: 1, composition_offset: (packet.pts - packet.dts) as i32, is_sync: packet.keyframe }).map_err(text)
}

fn write_sound(writer: &mut Mp4Writer<BufWriter<File>>, track: usize, unit: &[u8]) -> Result<(), String> {
    writer.write_sample(track, WriteSample { data: unit, duration: 1024, composition_offset: 0, is_sync: true }).map_err(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use voidedit_core::Shape;

    fn folder(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("voidedit-export-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn sample() -> Project {
        let mut project = Project { width: 64, height: 36, ..Project::default() };
        let mut clip = project.new_clip(Shape::Solid, 0);
        clip.color = [200, 40, 90];
        clip.end = 60;
        project.clips.push(clip);
        project
    }

    #[test]
    fn a_trimmed_range_applies_to_every_format() {
        let folder = folder("range");
        let options = ExportOptions { first_frame: 10, last_frame: 40, fps: 15, upscale: 2, hardware: false, ..ExportOptions::default() };
        let run = |name: &str, format: ExportFormat| {
            let path = folder.join(name);
            export_with(&sample(), &Library::default(), &path, ExportOptions { format, ..options }, &Arc::default()).unwrap();
            path
        };
        let frames = run("frames", ExportFormat::PngSequence);
        let mut names: Vec<String> = std::fs::read_dir(&frames).unwrap().map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!((names.len(), names[0].as_str(), names[14].as_str()), (15, "frame_000010.png", "frame_000038.png"));
        let picture = image::open(frames.join(&names[0])).unwrap().into_rgb8();
        assert_eq!((picture.width(), picture.height(), picture.get_pixel(60, 30).0), (128, 72, [200, 40, 90]));
        assert_eq!(std::fs::metadata(run("sound.wav", ExportFormat::Wav)).unwrap().len(), 44 + 48_000 * 4);
        let details = Library::default().details(&run("video.mp4", ExportFormat::Mp4).to_string_lossy()).unwrap();
        assert_eq!((details.width, details.height), (128, 72));
        assert!((details.seconds - 1.0).abs() < 0.05, "{}", details.seconds);
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 3);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn cancelling_keeps_the_file_that_was_there() {
        let folder = folder("cancel");
        for (name, format) in [("old.mp4", ExportFormat::Mp4), ("old.wav", ExportFormat::Wav)] {
            let path = folder.join(name);
            std::fs::write(&path, "earlier").unwrap();
            let progress = Arc::new(Progress::default());
            progress.cancel.store(true, Ordering::Relaxed);
            assert!(export_with(&sample(), &Library::default(), &path, ExportOptions { format, hardware: false, ..ExportOptions::default() }, &progress).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "earlier");
        }
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn masked_or_see_through_pictures_are_composited() {
        let mut project = Project { width: 8, height: 8, ..Project::default() };
        project.clips.push(project.new_media_clip("a", 0, Some((8, 8)), 1.0));
        let plan = Plan::new(&project, &ExportOptions::default());
        let picture = |alpha: u8| HashMap::from([("a".to_string(), Arc::new(Image { width: 8, height: 8, pixels: [9, 9, 9, alpha].repeat(64) }))]);
        assert!(plain_picture(&project, &plan, 0, &picture(255)).is_some());
        assert!(plain_picture(&project, &plan, 0, &picture(100)).is_none());
        project.clips[0].mask.shape = MaskShape::Ellipse;
        assert!(plain_picture(&project, &plan, 0, &picture(255)).is_none());
    }

    #[test]
    fn nested_sound_follows_the_outer_clip() {
        let mut project = Project::default();
        let mut clip = project.new_media_clip("a.wav", 0, None, 4.0);
        clip.offset = 30;
        project.clips.push(clip);
        project.nest(0);
        let outer = &mut project.clips[0];
        (outer.start, outer.end, outer.speed, outer.fade_in) = (30, 90, 2.0, 30);
        outer.volume.base = 50.0;
        let clips = audio_clips(&project);
        assert_eq!((clips.len(), clips[0].start, clips[0].end), (1, 1.0, 3.0));
        assert_eq!((clips[0].media.at(1.0), clips[0].media.at(2.0)), (1.0, 3.0));
        let level = |time: f64| clips[0].gains.iter().map(|gain| gain.at(time)).product::<f32>();
        assert!((level(1.5) - 0.25).abs() < 1e-3 && (level(2.5) - 0.5).abs() < 1e-3);
        project.clips[0].reverse = true;
        let clips = audio_clips(&project);
        assert_eq!((clips[0].media.at(1.0), clips[0].media.at(3.0)), (5.0, 1.0));
        project.tracks[project.clips[0].track].muted = true;
        assert!(audio_clips(&project).is_empty());
    }

    #[test]
    fn tiny_videos_convert_without_reading_outside_the_picture() {
        let planes = to_yuv(&Frame { width: 1, height: 1, pixels: vec![255, 255, 255, 255] }, 2, 2);
        assert_eq!((planes.y, planes.u, planes.v), (vec![235; 4], vec![128], vec![128]));
    }
}
