use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

use eframe::egui::{Event, Key, Modifiers, PointerButton, RawInput};
use tempfile::TempDir;

use super::*;

const SCREEN: Vec2 = Vec2::new(1500.0, 950.0);

fn home() -> &'static std::path::Path {
    static HOME: OnceLock<TempDir> = OnceLock::new();
    HOME.get_or_init(|| {
        let folder = tempfile::tempdir().unwrap();
        for name in ["APPDATA", "XDG_CONFIG_HOME", "USERPROFILE", "HOME"] {
            std::env::set_var(name, folder.path());
        }
        folder
    })
    .path()
}

struct Stage {
    app: App,
    ctx: egui::Context,
    time: f64,
    modifiers: Modifiers,
    picture: Rect,
}

impl Stage {
    fn new(clips: &[(usize, u32, u32)]) -> Self {
        home();
        let ctx = egui::Context::default();
        let mut app = App::new(&ctx, Arc::default());
        let mut project = Project::default();
        for (track, start, end) in clips {
            let clip = Clip { track: *track, start: *start, end: *end, ..project.new_clip(Shape::Rectangle, *start) };
            project.clips.push(clip);
        }
        app.load_project(project, None);
        app.show_home = false;
        app.settings.snapping = false;
        app.zoom = 3.0;
        let mut stage = Self { app, ctx, time: 0.0, modifiers: Modifiers::NONE, picture: Rect::NOTHING };
        for _ in 0..4 {
            stage.frame(Vec::new());
        }
        stage
    }

    fn frame(&mut self, events: Vec<Event>) {
        self.time += 0.05;
        let input = RawInput { screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SCREEN)), time: Some(self.time), modifiers: self.modifiers, events, ..Default::default() };
        let output = self.ctx.run_ui(input, |ui| self.app.show(ui));
        let picture = self.app.texture.as_ref().map(egui::TextureHandle::id);
        for shape in &output.shapes {
            if let egui::Shape::Mesh(mesh) = &shape.shape {
                if Some(mesh.texture_id) == picture {
                    self.picture = mesh.calc_bounds();
                }
            }
        }
    }

    fn button(&mut self, position: Pos2, pressed: bool) {
        let modifiers = self.modifiers;
        self.frame(vec![Event::PointerButton { pos: position, button: PointerButton::Primary, pressed, modifiers }]);
    }

    fn drag(&mut self, from: Pos2, to: Pos2) {
        self.frame(vec![Event::PointerMoved(from)]);
        self.button(from, true);
        for step in 1..=8 {
            self.frame(vec![Event::PointerMoved(from + (to - from) * (step as f32 / 8.0))]);
        }
        self.button(to, false);
        self.frame(Vec::new());
    }

    fn click(&mut self, position: Pos2) {
        self.time += 1.0;
        self.frame(vec![Event::PointerMoved(position)]);
        self.button(position, true);
        self.button(position, false);
        self.frame(Vec::new());
    }

    fn press(&mut self, key: Key, modifiers: Modifiers) {
        self.modifiers = modifiers;
        for pressed in [true, false] {
            self.frame(vec![Event::Key { key, physical_key: None, pressed, repeat: false, modifiers }]);
        }
        self.modifiers = Modifiers::NONE;
        self.frame(Vec::new());
    }

    fn at(&self, track: usize, frame: f32) -> Pos2 {
        let (rect, order) = self.app.timeline_rect.clone().unwrap();
        let row = order.iter().position(|other| *other == track).unwrap();
        Pos2::new(rect.left() + HEADER_WIDTH + (frame - self.app.scroll) * self.app.zoom, rect.top() + RULER_HEIGHT - self.app.scroll_y + (row as f32 + 0.5) * TRACK_HEIGHT)
    }

    fn on_picture(&self, x: f32, y: f32) -> Pos2 {
        self.picture.min + Vec2::new(x, y) * (self.picture.width() / self.app.project.width as f32)
    }

    fn times(&self) -> Vec<(usize, u32, u32)> {
        self.app.project.clips.iter().map(|clip| (clip.track, clip.start, clip.end)).collect()
    }
}

fn project_file(name: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let folder = home().join(format!("files{}", NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&folder).unwrap();
    folder.join(format!("{name}.voidedit"))
}

#[test]
fn a_clip_follows_the_pointer_and_one_undo_puts_it_back() {
    let mut stage = Stage::new(&[(1, 30, 130)]);
    let (from, to) = (stage.at(1, 60.0), stage.at(2, 100.0));
    stage.drag(from, to);
    assert_eq!(stage.times(), [(2, 70, 170)]);
    stage.press(Key::Z, Modifiers::COMMAND);
    assert_eq!(stage.times(), [(1, 30, 130)]);
    stage.press(Key::Z, Modifiers::COMMAND | Modifiers::SHIFT);
    assert_eq!(stage.times(), [(2, 70, 170)]);
}

#[test]
fn clip_ends_can_be_trimmed() {
    let mut stage = Stage::new(&[(1, 30, 130)]);
    let nudge = Vec2::new(3.0, 0.0);
    let (from, to) = (stage.at(1, 130.0) - nudge, stage.at(1, 100.0));
    stage.drag(from, to);
    assert_eq!(stage.times(), [(1, 30, 100)]);
    let (from, to) = (stage.at(1, 30.0) + nudge, stage.at(1, 50.0));
    stage.drag(from, to);
    assert_eq!(stage.times(), [(1, 50, 100)]);
}

#[test]
fn a_group_keeps_its_shape_against_the_start() {
    let mut stage = Stage::new(&[(1, 20, 80), (2, 60, 120), (1, 200, 260)]);
    stage.app.selected = Some(1);
    stage.app.also_selected = vec![0];
    let (from, to) = (stage.at(2, 90.0), stage.at(2, 10.0));
    stage.drag(from, to);
    assert_eq!(stage.times(), [(1, 0, 60), (2, 40, 100), (1, 200, 260)]);
    let (from, to) = (stage.at(2, 60.0), stage.at(3, 60.0));
    stage.drag(from, to);
    assert_eq!(stage.times(), [(2, 0, 60), (3, 40, 100), (1, 200, 260)]);
    let (from, to) = (stage.at(3, 60.0), stage.at(0, 60.0));
    stage.drag(from, to);
    assert_eq!(stage.times(), [(1, 0, 60), (2, 40, 100), (1, 200, 260)]);
}

#[test]
fn locked_tracks_do_not_change() {
    let mut stage = Stage::new(&[(1, 30, 130), (2, 30, 130)]);
    stage.app.project.tracks[1].locked = true;
    stage.frame(Vec::new());
    let (from, to) = (stage.at(1, 60.0), stage.at(1, 160.0));
    stage.drag(from, to);
    stage.press(Key::Delete, Modifiers::NONE);
    let (from, to) = (stage.at(2, 60.0), stage.at(1, 60.0));
    stage.drag(from, to);
    assert_eq!(stage.times(), [(1, 30, 130), (2, 30, 130)]);
}

#[test]
fn clicking_selects_one_and_control_adds_more() {
    let mut stage = Stage::new(&[(1, 0, 100), (2, 0, 100), (3, 0, 100)]);
    let spots = [stage.at(1, 50.0), stage.at(2, 50.0), stage.at(3, 50.0)];
    stage.click(spots[0]);
    assert_eq!(stage.app.selection(), [0]);
    stage.modifiers = Modifiers::COMMAND;
    stage.click(spots[1]);
    stage.click(spots[2]);
    assert_eq!(stage.app.selection(), [0, 1, 2]);
    stage.click(spots[1]);
    assert_eq!(stage.app.selection(), [0, 2]);
    stage.modifiers = Modifiers::NONE;
    stage.click(spots[1]);
    assert_eq!(stage.app.selection(), [1]);
    stage.click(stage.at(1, 300.0));
    assert!(stage.app.selection().is_empty());
}

#[test]
fn snapping_joins_clips_edge_to_edge() {
    let mut stage = Stage::new(&[(1, 0, 100), (1, 200, 260)]);
    stage.app.settings.snapping = true;
    let reach = 5.0 / stage.app.zoom;
    let (from, to) = (stage.at(1, 230.0), stage.at(1, 130.0 + reach));
    stage.drag(from, to);
    assert_eq!(stage.times()[1], (1, 100, 160));
}

#[test]
fn clipboard_shortcuts_work_as_the_system_sends_them() {
    let mut stage = Stage::new(&[(1, 0, 60), (1, 100, 160), (1, 200, 260)]);
    stage.app.selected = Some(0);
    stage.frame(vec![Event::Copy]);
    stage.app.frame = 300;
    stage.frame(vec![Event::Paste("anything".into())]);
    assert_eq!(stage.times()[3], (1, 300, 360));
    stage.modifiers = Modifiers::COMMAND;
    stage.frame(vec![Event::Cut]);
    stage.modifiers = Modifiers::NONE;
    assert_eq!(stage.times().len(), 3);
    stage.app.selected = Some(1);
    stage.modifiers = Modifiers::SHIFT;
    stage.frame(vec![Event::Cut]);
    assert_eq!(stage.times(), [(1, 0, 60), (1, 140, 200)]);
}

#[test]
fn the_preview_moves_and_scales_a_clip() {
    let mut stage = Stage::new(&[(1, 0, 100)]);
    stage.app.selected = Some(0);
    stage.frame(Vec::new());
    let (x, y) = (stage.app.project.clips[0].x.at(0.0), stage.app.project.clips[0].y.at(0.0));
    let (from, to) = (stage.on_picture(x, y), stage.on_picture(x + 200.0, y - 100.0));
    stage.drag(from, to);
    let clip = &stage.app.project.clips[0];
    assert!((clip.x.at(0.0) - x - 200.0).abs() < 1.0 && (clip.y.at(0.0) - y + 100.0).abs() < 1.0, "{} {}", clip.x.at(0.0), clip.y.at(0.0));
    let (x, y, width, height) = (clip.x.at(0.0), clip.y.at(0.0), clip.width, clip.height);
    let (from, to) = (stage.on_picture(x + width / 2.0, y + height / 2.0), stage.on_picture(x + width * 0.75, y + height * 0.75));
    stage.drag(from, to);
    let scale = stage.app.project.clips[0].scale.at(0.0);
    assert!((scale - 150.0).abs() < 1.5, "{scale}");
}

#[test]
fn projects_are_saved_renamed_and_never_come_back_after_deleting() {
    let mut stage = Stage::new(&[(1, 0, 60)]);
    let path = project_file("First");
    stage.app.path = Some(path.clone());
    stage.app.project.clips[0].name = "Kept".into();
    assert!(stage.app.save_now() && path.is_file());
    stage.app.rename_project(&path, "First");
    assert_eq!(stage.app.path.as_deref(), Some(path.as_path()));
    stage.app.rename_project(&path, "Second");
    let renamed = path.with_file_name("Second.voidedit");
    assert!(renamed.is_file() && !path.exists());
    stage.app.go_home();
    std::fs::remove_file(&renamed).unwrap();
    for _ in 0..3 {
        stage.frame(Vec::new());
    }
    stage.app.close();
    assert!(!renamed.exists() && !path.exists());
}

#[test]
fn a_project_that_cannot_be_saved_stays_open() {
    let mut stage = Stage::new(&[(1, 0, 60)]);
    stage.app.path = Some(home().join("missing").join("Lost.voidedit"));
    stage.app.project.clips[0].end = 90;
    stage.app.go_home();
    assert!(!stage.app.show_home && stage.times() == [(1, 0, 90)]);
    let other = project_file("Other");
    App::write_project(&other, &Project::default()).unwrap();
    stage.app.open_path(other);
    assert_eq!(stage.times(), [(1, 0, 90)]);
}

#[test]
fn reopening_gives_the_same_project() {
    let mut stage = Stage::new(&[(1, 0, 60), (2, 30, 90)]);
    let path = project_file("Same");
    stage.app.path = Some(path.clone());
    stage.app.change_fps(60);
    let wanted = stage.times();
    stage.app.go_home();
    assert!(stage.app.show_home && stage.times().is_empty());
    stage.app.open_path(path);
    assert_eq!(stage.times(), wanted);
    assert_eq!(wanted, [(1, 0, 120), (2, 60, 180)]);
    stage.press(Key::Z, Modifiers::COMMAND);
    assert_eq!(stage.times(), wanted);
}
