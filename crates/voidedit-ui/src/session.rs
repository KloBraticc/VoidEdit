use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use voidedit_core::{Clip, History, Project, Shape, TimeLine, TrackKind};
use voidedit_export::audio_clips;
use voidedit_media::{decode_now, mono_samples, track_point, waveform, FrameWant, Library};
use voidedit_render::Frame;

use crate::placement::Placement;
use crate::settings::{self, Settings};
use crate::{home, App, AUTOSAVE_SECONDS, WAVEFORM_POINTS};

const PROJECT_EXTENSION: &str = "voidedit";
const LARGEST_AUTOMATIC_FPS: u32 = 60;
const THUMB_HEIGHT: usize = 42;
const EXPORT_STOP_LIMIT: Duration = Duration::from_secs(10);

pub(crate) struct Wave {
    pub peaks: Vec<f32>,
    pub seconds: f64,
}

pub(crate) type Waves = Arc<Mutex<HashMap<String, Option<Wave>>>>;
pub(crate) type Thumbs = Arc<Mutex<HashMap<String, egui::ColorImage>>>;

pub(crate) struct Loader {
    jobs: mpsc::Sender<(u64, String)>,
    session: Arc<AtomicU64>,
}

impl Loader {
    pub fn new(library: Library, waves: Waves, thumbs: Thumbs, repaint: egui::Context) -> Self {
        let (jobs, queue) = mpsc::channel::<(u64, String)>();
        let session = Arc::new(AtomicU64::new(0));
        let current = session.clone();
        let _ = std::thread::Builder::new().name("media".into()).spawn(move || {
            for (wanted, file) in queue {
                if wanted != current.load(Ordering::Relaxed) {
                    continue;
                }
                let thumb = thumbnail(&library, &file);
                if let (Some(thumb), Ok(mut thumbs)) = (thumb, thumbs.lock()) {
                    thumbs.insert(file.clone(), thumb);
                }
                repaint.request_repaint();
                let seconds = library.details(&file).map_or(0.0, |details| details.seconds);
                let wave = waveform(&library, &file, WAVEFORM_POINTS).map(|peaks| Wave { peaks, seconds });
                if let Ok(mut waves) = waves.lock() {
                    waves.insert(file, wave);
                }
                repaint.request_repaint();
            }
        });
        Self { jobs, session }
    }

    fn restart(&self) {
        self.session.fetch_add(1, Ordering::Relaxed);
    }

    fn load(&self, file: String) {
        let _ = self.jobs.send((self.session.load(Ordering::Relaxed), file));
    }
}

fn thumbnail(library: &Library, file: &str) -> Option<egui::ColorImage> {
    let image = decode_now(library, &FrameWant { path: file.to_string(), seconds: 0.5, scale: 0.1 }).filter(|image| image.width > 1 && image.height > 0)?;
    let width = (image.width * THUMB_HEIGHT / image.height).max(1);
    let mut pixels = Vec::with_capacity(width * THUMB_HEIGHT * 4);
    for y in 0..THUMB_HEIGHT {
        for x in 0..width {
            let start = (y * image.height / THUMB_HEIGHT * image.width + x * image.width / width) * 4;
            pixels.extend_from_slice(&image.pixels[start..start + 4]);
        }
    }
    Some(egui::ColorImage::from_rgba_unmultiplied([width, THUMB_HEIGHT], &pixels))
}

#[derive(Default)]
struct CaptionState {
    message: String,
    segments: Option<Result<Vec<voidedit_speech::Segment>, String>>,
}

pub(crate) struct CaptionJob {
    state: Arc<Mutex<CaptionState>>,
    line: TimeLine,
    start: f64,
    end: f64,
    from: f64,
}

type TrackedPoints = Arc<Mutex<Vec<(u32, (i64, i64))>>>;

pub(crate) struct TrackJob {
    points: TrackedPoints,
    done: Arc<AtomicBool>,
    source: (usize, Clip),
    target: (usize, Clip),
    frame: u32,
    start: (i64, i64),
}

impl App {
    pub(crate) fn deselect(&mut self) {
        self.selected = None;
        self.also_selected.clear();
        self.menu_clip = None;
        self.drag = None;
        self.gizmo = None;
    }

    pub(crate) fn selection(&self) -> Vec<usize> {
        let mut indices: Vec<usize> = self.also_selected.iter().copied().chain(self.selected).filter(|index| *index < self.project.clips.len()).collect();
        indices.sort_unstable();
        indices.dedup();
        indices
    }

    pub(crate) fn locked(&self, index: usize) -> bool {
        self.project.clips.get(index).and_then(|clip| self.project.tracks.get(clip.track)).is_some_and(|track| track.locked)
    }

    pub(crate) fn note_changes(&mut self) {
        self.project.duration = self.project.duration.max(self.project.end_frame() + self.project.fps);
        if self.project != self.seen {
            self.seen = self.project.clone();
            self.revision += 1;
        }
    }

    pub(crate) fn settle(&mut self) {
        self.note_changes();
        self.committed = self.project.clone();
        self.committed_revision = self.revision;
    }

    pub(crate) fn record_changes(&mut self) {
        self.note_changes();
        if self.committed_revision == self.revision {
            return;
        }
        self.committed_revision = self.revision;
        if self.project != self.committed {
            let before = std::mem::replace(&mut self.committed, self.project.clone());
            self.history.record(before);
        }
    }

    fn after_history(&mut self) {
        self.deselect();
        self.settle();
        self.frame = self.frame.min(self.project.duration - 1);
    }

    pub(crate) fn undo(&mut self) {
        if self.history.undo(&mut self.project) {
            self.after_history();
        }
    }

    pub(crate) fn redo(&mut self) {
        if self.history.redo(&mut self.project) {
            self.after_history();
        }
    }

    pub(crate) fn blank_project(&self) -> Project {
        Project { motion_blur: self.settings.motion_blur.clone(), ..Project::default() }
    }

    pub(crate) fn load_project(&mut self, project: Project, path: Option<PathBuf>) {
        self.audio.stop();
        self.audio_playing = false;
        self.playing = false;
        self.frame = 0;
        self.clock = 0;
        self.remainder = 0.0;
        self.deselect();
        self.dragging_media = None;
        self.captioning = None;
        self.tracking = None;
        self.drawing_mask = false;
        self.picking_track = false;
        self.picking_key = false;
        self.track_target = 0;
        self.show_export = false;
        self.options.first_frame = 0;
        self.options.last_frame = 0;
        self.auto_size = false;
        self.preview = Frame::default();
        self.texture = None;
        self.rendered = None;
        self.blur_index = None;
        self.history = History::default();
        self.project = project;
        self.settle();
        self.saved_revision = self.revision;
        self.path = path;
        self.loader.restart();
        self.requested.clear();
        self.thumb_textures.clear();
        if let Ok(mut waves) = self.waves.lock() {
            waves.clear();
        }
        if let Ok(mut thumbs) = self.thumbs.lock() {
            thumbs.clear();
        }
        let used = self.project.used_media();
        self.library.keep(|file| used.contains(file));
        for file in used {
            self.load_media(file);
        }
    }

    fn load_media(&mut self, file: String) {
        if self.requested.insert(file.clone()) {
            self.loader.load(file);
        }
    }

    pub(crate) fn add_media(&mut self, file: String) {
        if !self.project.media.contains(&file) {
            self.project.media.push(file.clone());
        }
        self.load_media(file);
    }

    pub(crate) fn leave_project(&mut self) -> bool {
        if !self.save_now() {
            return false;
        }
        self.save_thumbnail();
        true
    }

    pub(crate) fn new_project(&mut self) {
        if self.leave_project() {
            self.load_project(self.blank_project(), None);
            self.auto_size = true;
        }
    }

    pub(crate) fn go_home(&mut self) {
        if self.leave_project() {
            self.load_project(self.blank_project(), None);
            self.home.refresh();
            self.show_home = true;
        }
    }

    pub(crate) fn open(&mut self) {
        if let Some(path) = rfd::FileDialog::new().add_filter("Void Edit project", &[PROJECT_EXTENSION]).pick_file() {
            self.open_path(path);
        }
    }

    pub fn open_path(&mut self, path: PathBuf) {
        let path = std::path::absolute(&path).unwrap_or(path);
        if !is_project(&path) {
            self.open_media_as_project(path);
            return;
        }
        if !self.leave_project() {
            return;
        }
        match std::fs::read_to_string(&path).map_err(|error| error.to_string()).and_then(|text| Project::from_json(&text).map_err(|error| error.to_string())) {
            Ok(mut project) => {
                project.motion_blur = self.settings.motion_blur.clone();
                self.projects.record(&path, &project, true);
                self.load_project(project, Some(path));
                self.show_home = false;
                self.status = match self.project.used_media().iter().filter(|file| !Path::new(file).exists()).count() {
                    0 => String::new(),
                    1 => "One media file could not be found".to_string(),
                    missing => format!("{missing} media files could not be found"),
                };
            }
            Err(error) => self.status = format!("Could not open the project: {error}"),
        }
    }

    fn open_media_as_project(&mut self, media: PathBuf) {
        let project_path = media.with_extension(PROJECT_EXTENSION);
        if project_path.is_file() {
            self.open_path(project_path);
            return;
        }
        if !media.is_file() {
            self.status = "This file could not be opened".into();
            return;
        }
        if !self.leave_project() {
            return;
        }
        self.load_project(self.blank_project(), None);
        self.auto_size = true;
        if !self.insert_media(&media.to_string_lossy(), 0, None) {
            return;
        }
        self.deselect();
        self.settle();
        self.show_home = false;
        self.store_project(project_path);
    }

    pub(crate) fn import_lottie(&mut self) {
        let Some(path) = rfd::FileDialog::new().add_filter("Lottie animation", &["json", "lottie"]).pick_file() else { return };
        let text = path.to_string_lossy().into_owned();
        let animation = match voidedit_render::lottie::load(&text) {
            Ok(animation) => animation,
            Err(error) => {
                self.status = format!("Could not import: {error}");
                return;
            }
        };
        if !self.leave_project() {
            return;
        }
        let frames = ((animation.end - animation.start).ceil() as u32).max(1);
        let mut project = Project { width: (animation.width & !1).max(2), height: (animation.height & !1).max(2), fps: (animation.fps.round() as u32).clamp(1, 240), duration: frames, ..self.blank_project() };
        let mut clip = project.new_clip(Shape::Solid, 0);
        clip.name = path.file_stem().map_or_else(|| "Animation".to_string(), |stem| stem.to_string_lossy().into_owned());
        clip.width = project.width as f32;
        clip.height = project.height as f32;
        clip.end = frames;
        let notes = voidedit_render::lottie::warnings(&text);
        clip.lottie = Some(text);
        project.clips.push(clip);
        self.load_project(project, None);
        self.saved_revision = 0;
        self.show_home = false;
        self.status = if notes.is_empty() { "Animation imported".to_string() } else { format!("Imported with {} notes: {}", notes.len(), notes.join(", ")) };
    }

    pub(crate) fn write_project(path: &Path, project: &Project) -> Result<(), String> {
        let text = project.to_json().map_err(|error| error.to_string())?;
        settings::replace_file(path, text.as_bytes()).map_err(|error| error.to_string())
    }

    fn store_project(&mut self, path: PathBuf) -> bool {
        self.note_changes();
        match Self::write_project(&path, &self.project) {
            Ok(()) => {
                self.projects.record(&path, &self.project, false);
                self.saved_revision = self.revision;
                self.path = Some(path);
                true
            }
            Err(error) => {
                self.status = format!("Could not save the project: {error}");
                false
            }
        }
    }

    pub(crate) fn save(&mut self, choose: bool) {
        let path = match (&self.path, choose) {
            (Some(path), false) => Some(path.clone()),
            (current, _) => {
                let name = current.as_ref().and_then(|path| path.file_name()).map_or_else(|| format!("Untitled.{PROJECT_EXTENSION}"), |name| name.to_string_lossy().into_owned());
                rfd::FileDialog::new().add_filter("Void Edit project", &[PROJECT_EXTENSION]).set_file_name(name).save_file()
            }
        };
        let Some(mut path) = path else { return };
        if !is_project(&path) {
            path.as_mut_os_string().push(format!(".{PROJECT_EXTENSION}"));
        }
        if self.store_project(path) {
            self.save_thumbnail();
            self.status = "Saved".into();
        }
    }

    pub(crate) fn autosave(&mut self) {
        if self.saved_revision == self.revision {
            self.last_autosave = Instant::now();
            return;
        }
        if self.last_autosave.elapsed().as_secs_f32() < AUTOSAVE_SECONDS {
            self.context.request_repaint_after(Duration::from_secs_f32(AUTOSAVE_SECONDS));
            return;
        }
        if !self.context.input(|input| input.pointer.any_down()) {
            self.save_now();
        }
    }

    pub(crate) fn save_now(&mut self) -> bool {
        self.last_autosave = Instant::now();
        self.note_changes();
        if self.saved_revision == self.revision || (self.path.is_none() && self.project.clips.is_empty()) {
            return true;
        }
        let Some(path) = self.path.clone().or_else(|| home::new_project_path("Untitled")) else {
            self.status = "Could not create the projects folder".into();
            return false;
        };
        self.store_project(path)
    }

    pub(crate) fn rename_project(&mut self, old: &Path, name: &str) {
        let Some(name) = home::clean_name(name) else {
            self.status = "That name cannot be used".to_string();
            return;
        };
        if old.file_stem().is_some_and(|stem| stem.to_string_lossy() == name) {
            return;
        }
        let Some(folder) = old.parent() else { return };
        let target = home::unique_path(folder, &name, PROJECT_EXTENSION);
        match std::fs::rename(old, &target) {
            Ok(()) => {
                self.projects.moved(old, &target);
                self.home.refresh();
                if self.path.as_deref() == Some(old) {
                    self.path = Some(target);
                }
            }
            Err(error) => self.status = format!("Could not rename the project: {error}"),
        }
    }

    pub fn close(&mut self) {
        if self.settings_changed {
            self.settings.save();
        }
        self.save_now();
        if let Some(job) = &self.job {
            job.progress.cancel.store(true, Ordering::Relaxed);
            let started = Instant::now();
            while job.result.lock().is_ok_and(|result| result.is_none()) && started.elapsed() < EXPORT_STOP_LIMIT {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    pub(crate) fn restart(&mut self, ctx: &egui::Context) {
        self.settings.save();
        if !self.save_now() {
            return;
        }
        if let Ok(executable) = std::env::current_exe() {
            let mut command = std::process::Command::new(executable);
            if let Some(path) = &self.path {
                command.arg(path);
            }
            if command.spawn().is_ok() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    pub(crate) fn change_fps(&mut self, fps: u32) {
        let ratio = fps as f64 / self.project.fps.max(1) as f64;
        let scaled = |frame: u32| (frame as f64 * ratio).round() as u32;
        self.project.set_fps(fps);
        self.frame = scaled(self.frame);
        self.options.first_frame = scaled(self.options.first_frame);
        self.options.last_frame = scaled(self.options.last_frame);
    }

    pub(crate) fn drop_file(&mut self, path: PathBuf) {
        let extension = path.extension().map_or_else(String::new, |extension| extension.to_string_lossy().to_lowercase());
        match extension.as_str() {
            _ if self.show_home || extension == PROJECT_EXTENSION => self.open_path(path),
            "srt" => self.import_caption_file(&path),
            "json" | "lottie" | "cube" | "voideffect" => self.apply_custom_effect(&path),
            _ => self.add_media(path.to_string_lossy().into_owned()),
        }
    }

    pub(crate) fn insert_media(&mut self, file: &str, start: u32, track: Option<usize>) -> bool {
        let Some(details) = self.library.details(file) else {
            self.status = "This file could not be opened".into();
            return false;
        };
        let size = details.has_video.then_some((details.width, details.height)).filter(|size| size.0 > 0 && size.1 > 0);
        let mut start = start;
        if let Some((width, height)) = size.filter(|_| self.auto_size && !self.project.clips.iter().any(|clip| clip.media.is_some())) {
            self.project.set_aspect((width & !1).max(2), (height & !1).max(2));
            if details.fps > 0 {
                let seconds = start as f64 / self.project.fps.max(1) as f64;
                self.change_fps(details.fps.min(LARGEST_AUTOMATIC_FPS));
                start = (seconds * self.project.fps as f64).round() as u32;
            }
        }
        self.add_media(file.to_string());
        let clip = self.project.new_media_clip(file, start, size, details.seconds);
        self.push_clip(clip, track);
        true
    }

    fn room_for(&self, clip: &Clip, wanted: Option<usize>) -> usize {
        let tracks = &self.project.tracks;
        let kind = tracks.get(clip.track).map(|track| track.kind);
        let usable = |index: usize| tracks.get(index).is_some_and(|track| Some(track.kind) == kind && !track.locked);
        let free = |index: usize| !self.project.clips.iter().any(|other| other.track == index && other.start < clip.end && clip.start < other.end);
        if let Some(index) = wanted.filter(|index| usable(*index)) {
            return index;
        }
        let fallback = || (0..tracks.len()).find(|index| usable(*index)).unwrap_or(clip.track);
        (clip.track..tracks.len()).find(|index| usable(*index) && free(*index)).unwrap_or_else(|| if usable(clip.track) { clip.track } else { fallback() })
    }

    pub(crate) fn push_clip(&mut self, mut clip: Clip, track: Option<usize>) {
        clip.track = self.room_for(&clip, track);
        self.project.clips.push(clip);
        self.deselect();
        self.selected = Some(self.project.clips.len() - 1);
    }

    pub(crate) fn nest_clip(&mut self, index: usize) {
        if self.locked(index) {
            return;
        }
        if self.project.nest(index) {
            self.deselect();
            self.selected = Some(self.project.clips.len() - 1);
        } else {
            self.status = "This clip cannot be nested any deeper".into();
        }
    }

    pub(crate) fn delete_selected(&mut self, ripple: bool) {
        for index in self.selection().into_iter().rev().filter(|index| !self.locked(*index)).collect::<Vec<_>>() {
            if ripple {
                self.project.ripple_delete(index);
            } else {
                self.project.clips.remove(index);
            }
        }
        self.deselect();
    }

    fn gathered(&self) -> Option<Project> {
        let clips: Vec<Clip> = self.selection().into_iter().map(|index| self.project.clips[index].clone()).collect();
        (!clips.is_empty()).then(|| Project { fps: self.project.fps, tracks: self.project.tracks.clone(), clips, ..Project::default() })
    }

    pub(crate) fn copy(&mut self) {
        if let Some(clips) = self.gathered() {
            let names: Vec<&str> = clips.clips.iter().map(|clip| clip.name.as_str()).collect();
            self.context.copy_text(names.join("\n"));
            self.clipboard = Some(clips);
        }
    }

    pub(crate) fn cut(&mut self) {
        self.copy();
        self.delete_selected(false);
    }

    pub(crate) fn paste(&mut self) {
        if let Some(clips) = self.clipboard.clone() {
            self.place(clips);
        }
    }

    pub(crate) fn duplicate(&mut self) {
        if let Some(clips) = self.gathered() {
            self.place(clips);
        }
    }

    fn place(&mut self, mut board: Project) {
        board.set_fps(self.project.fps);
        let first = board.clips.iter().map(|clip| clip.start).min().unwrap_or(0);
        let mut placed = Vec::new();
        for mut clip in std::mem::take(&mut board.clips) {
            let kind = board.tracks.get(clip.track).map_or(TrackKind::Video, |track| track.kind);
            if self.project.tracks.get(clip.track).is_none_or(|track| track.kind != kind) {
                clip.track = self.project.track_of(kind);
            }
            clip.move_to(self.frame + (clip.start - first));
            if let Some(file) = &clip.media {
                self.add_media(file.clone());
            }
            self.push_clip(clip, None);
            placed.push(self.project.clips.len() - 1);
        }
        self.selected = placed.pop();
        self.also_selected = placed;
    }

    pub(crate) fn split_at_playhead(&mut self) {
        for index in 0..self.project.clips.len() {
            if !self.locked(index) {
                self.project.split(index, self.frame);
            }
        }
    }

    fn locate(&self, (index, original): &(usize, Clip)) -> Option<usize> {
        let same = |clip: &Clip| clip.name == original.name && clip.media == original.media && clip.start == original.start && clip.offset == original.offset;
        if self.project.clips.get(*index).is_some_and(same) { Some(*index) } else { self.project.clips.iter().position(same) }
    }

    pub(crate) fn start_tracking(&mut self, index: usize, point: (i64, i64)) {
        let target = self.track_target;
        let (Some(source), Some(follower)) = (self.project.clips.get(index).cloned(), self.project.clips.get(target).cloned()) else { return };
        let Some(path) = source.media.clone() else { return };
        if target == index {
            self.status = "Choose another clip to follow the tracked point".into();
            return;
        }
        let first = self.frame.clamp(source.start, source.end.saturating_sub(1));
        let times: Vec<f64> = (first..source.end).map(|frame| source.media_seconds(frame, self.project.fps)).collect();
        let points = TrackedPoints::default();
        let done = Arc::new(AtomicBool::new(false));
        let (library, shared, finished, repaint) = (self.library.clone(), points.clone(), done.clone(), self.context.clone());
        let _ = std::thread::Builder::new().name("tracking".into()).spawn(move || {
            let _ = track_point(&library, &path, &times, point, |position, found| {
                if let Ok(mut list) = shared.lock() {
                    list.push((first + position as u32, found));
                }
                repaint.request_repaint();
                Arc::strong_count(&shared) > 1
            });
            finished.store(true, Ordering::Relaxed);
            repaint.request_repaint();
        });
        self.tracking = Some(TrackJob { points, done, source: (index, source), target: (target, follower), frame: first, start: point });
        self.status = "Tracking".into();
    }

    pub(crate) fn finish_tracking(&mut self) {
        let Some(job) = self.tracking.take_if(|job| job.done.load(Ordering::Relaxed)) else { return };
        let points = job.points.lock().map(|list| list.clone()).unwrap_or_default();
        let (Some(source), Some(target)) = (self.locate(&job.source), self.locate(&job.target)) else {
            self.status = "The clips changed while tracking, so nothing was moved".into();
            return;
        };
        let fps = self.project.fps;
        let source = self.project.clips[source].clone();
        let seen = |frame: u32, point: (i64, i64)| Placement::of(&source, frame, fps).to_frame(point.0 as f32 / source.width.max(1.0), point.1 as f32 / source.height.max(1.0));
        let (start_x, start_y) = seen(job.frame, job.start);
        let follower = &mut self.project.clips[target];
        let (x, y) = (follower.x.keyed(job.frame as f32), follower.y.keyed(job.frame as f32));
        follower.x.set_key(job.frame, x);
        follower.y.set_key(job.frame, y);
        for (frame, point) in &points {
            let (point_x, point_y) = seen(*frame, *point);
            follower.x.set_key(*frame, x + point_x - start_x);
            follower.y.set_key(*frame, y + point_y - start_y);
        }
        self.status = format!("Tracked {} frames", points.len());
    }

    pub(crate) fn generate_captions(&mut self) {
        if self.captioning.is_some() {
            return;
        }
        let Some((clip, path)) = self.selected.and_then(|index| self.project.clips.get(index)).and_then(|clip| Some((clip, clip.media.clone()?))) else {
            self.status = "Select a video or audio clip first".into();
            return;
        };
        let Some(base) = Settings::folder() else { return };
        let fps = self.project.fps.max(1) as f64;
        let line = clip.source_line(self.project.fps);
        let (start, end) = (clip.start as f64 / fps, clip.end as f64 / fps);
        let (one, other) = (line.at(start), line.at(end));
        let range = one.min(other).max(0.0)..one.max(other);
        let state = Arc::new(Mutex::new(CaptionState::default()));
        let job = CaptionJob { state: state.clone(), line, start, end, from: range.start };
        let (library, repaint) = (self.library.clone(), self.context.clone());
        let language = self.settings.caption_language.clone();
        let spawned = std::thread::Builder::new().name("captions".into()).spawn(move || {
            let say = |text: &str| {
                if let Ok(mut state) = state.lock() {
                    state.message = text.to_string();
                }
                repaint.request_repaint();
                Arc::strong_count(&state) > 1
            };
            let folder = voidedit_speech::model_folder(&base);
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                voidedit_speech::ensure_model(&folder, say)?;
                say("Reading the audio");
                let samples = mono_samples(&library, &path, voidedit_speech::SAMPLE_RATE as u32, range).ok_or("This clip has no audio")?;
                voidedit_speech::transcribe(&folder, &samples, &language, |amount| say(&format!("Listening for speech: {:.0}%", amount * 100.0)))
            }))
            .unwrap_or_else(|_| Err("Caption generation stopped unexpectedly".into()));
            if let Ok(mut state) = state.lock() {
                state.segments = Some(outcome);
            }
            repaint.request_repaint();
        });
        if spawned.is_ok() {
            self.captioning = Some(job);
        }
    }

    pub(crate) fn finish_captions(&mut self) {
        let Some(job) = &self.captioning else { return };
        let Ok(mut state) = job.state.lock() else { return };
        self.status = state.message.clone();
        let Some(result) = state.segments.take() else { return };
        drop(state);
        match result {
            Ok(segments) => {
                let mut count = 0;
                for segment in &segments {
                    let (one, other) = (job.line.inverse(job.from + segment.start), job.line.inverse(job.from + segment.end));
                    let (from, to) = (one.min(other).max(job.start), one.max(other).min(job.end));
                    if to > from {
                        self.project.add_spoken_caption(from, to, &segment.text);
                        count += 1;
                    }
                }
                self.status = if count == 0 { "No speech was found in this clip".into() } else { format!("Added captions from {count} spoken parts") };
            }
            Err(error) => self.status = format!("Could not make captions: {error}"),
        }
        self.captioning = None;
    }

    pub(crate) fn import_captions(&mut self) {
        if let Some(file) = rfd::FileDialog::new().add_filter("Captions", &["srt"]).pick_file() {
            self.import_caption_file(&file);
        }
    }

    fn import_caption_file(&mut self, file: &Path) {
        match std::fs::read(file) {
            Ok(bytes) => {
                let added = self.project.import_srt(&String::from_utf8_lossy(&bytes));
                self.status = format!("Added {added} captions");
            }
            Err(error) => self.status = format!("Could not read the captions: {error}"),
        }
    }

    pub(crate) fn set_playing(&mut self, playing: bool) {
        if playing && !self.playing {
            if self.frame + 1 >= self.project.end_frame().max(1) {
                self.frame = 0;
            }
            self.last_tick = Instant::now();
            self.remainder = 0.0;
        }
        self.playing = playing;
    }

    pub(crate) fn tick(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        let elapsed = (now - self.last_tick).as_secs_f32();
        self.last_tick = now;
        let moved = self.frame != self.clock;
        if self.playing {
            self.remainder += elapsed * self.project.fps as f32;
            let whole = self.remainder as u32;
            self.remainder -= whole as f32;
            self.frame += whole;
            if self.frame >= self.project.end_frame().max(1) {
                self.frame = 0;
                self.playing = false;
            }
            ctx.request_repaint();
        } else {
            self.remainder = 0.0;
        }
        self.clock = self.frame;
        self.sync_audio(ctx, moved);
    }

    fn sync_audio(&mut self, ctx: &egui::Context, moved: bool) {
        if self.audio_revision != self.revision {
            self.audio.set_clips(audio_clips(&self.project), self.project.master_fx.clone());
            self.audio_revision = self.revision;
        }
        if self.playing && (!self.audio_playing || moved) {
            self.audio.play((self.frame as f64 + self.remainder as f64) / self.project.fps.max(1) as f64);
        } else if !self.playing && self.audio_playing {
            self.audio.stop();
        }
        self.audio_playing = self.playing;
        self.meter = self.audio.peak().max(self.meter * 0.9).clamp(0.0, 1.0);
        if self.meter > 0.005 {
            ctx.request_repaint();
        }
    }
}

fn is_project(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case(PROJECT_EXTENSION))
}
