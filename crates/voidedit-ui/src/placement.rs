use voidedit_core::Clip;

pub(crate) struct Placement {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    sin: f32,
    cos: f32,
}

impl Placement {
    pub fn of(clip: &Clip, frame: u32, fps: u32) -> Self {
        let time = frame as f32;
        let clip = clip.at_time(time, fps);
        let scale = clip.scale.at(time).max(0.0) / 100.0;
        let (sin, cos) = clip.rotation.at(time).to_radians().sin_cos();
        Self { x: clip.x.at(time), y: clip.y.at(time), width: clip.width * scale, height: clip.height * scale, sin, cos }
    }

    pub fn to_frame(&self, u: f32, v: f32) -> (f32, f32) {
        let (dx, dy) = ((u - 0.5) * self.width, (v - 0.5) * self.height);
        (self.x + dx * self.cos - dy * self.sin, self.y + dx * self.sin + dy * self.cos)
    }

    pub fn to_unit(&self, x: f32, y: f32) -> (f32, f32) {
        let (dx, dy) = (x - self.x, y - self.y);
        let (across, down) = (dx * self.cos + dy * self.sin, dy * self.cos - dx * self.sin);
        (across / self.width.max(1.0) + 0.5, down / self.height.max(1.0) + 0.5)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use voidedit_core::{Param, Project, Shape};

    #[test]
    fn a_point_on_a_turned_clip_comes_back_to_the_same_place() {
        let project = Project::default();
        let mut clip = project.new_clip(Shape::Rectangle, 0);
        clip.x = Param::new(300.0);
        clip.scale = Param::new(150.0);
        clip.rotation = Param::new(30.0);
        let placement = Placement::of(&clip, 0, project.fps);
        let (x, y) = placement.to_frame(0.2, 0.9);
        let (u, v) = placement.to_unit(x, y);
        assert!((u - 0.2).abs() < 0.001 && (v - 0.9).abs() < 0.001);
    }

    #[test]
    fn expressions_move_the_handles_with_the_picture() {
        let project = Project { fps: 60, ..Project::default() };
        let mut clip = project.new_clip(Shape::Rectangle, 0);
        clip.x = Param { expression: Some("value + time * 60".into()), ..Param::new(100.0) };
        assert!((Placement::of(&clip, 30, 60).x - 130.0).abs() < 0.01);
    }
}
