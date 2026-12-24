pub mod lottie;

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use ab_glyph::{Font, FontArc, FontVec, ScaleFont};
use voidedit_core::TextStyle;
use rayon::prelude::*;
use voidedit_core::{Blend, Clip, Effect, MaskShape, Project, Shape, TrackKind, Transition};


#[derive(Default)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

pub use voidedit_core::RgbaImage as Image;

const LARGEST_SHRINK: f32 = 32.0;
const MIX_BYTES: usize = 65_536;

fn pick(image: &Image, u: f32, v: f32, sharp: bool) -> Option<([f32; 3], f32)> {
    let texel = |column: usize, row: usize| image.pixels.get((row * image.width + column) * 4..(row * image.width + column) * 4 + 4);
    let straight = |pixel: &[u8]| ([pixel[0] as f32, pixel[1] as f32, pixel[2] as f32], pixel[3] as f32 / 255.0);
    let (last_x, last_y) = (image.width.checked_sub(1)?, image.height.checked_sub(1)?);
    if sharp {
        let column = (u * image.width as f32).max(0.0) as usize;
        let row = (v * image.height as f32).max(0.0) as usize;
        return texel(column.min(last_x), row.min(last_y)).map(straight);
    }
    let x = (u * image.width as f32 - 0.5).clamp(0.0, last_x as f32);
    let y = (v * image.height as f32 - 0.5).clamp(0.0, last_y as f32);
    let (left, top) = (x as usize, y as usize);
    let (across, down) = (x - left as f32, y - top as f32);
    if across < 0.004 && down < 0.004 {
        return texel(left, top).map(straight);
    }
    let (right, bottom) = ((left + 1).min(last_x), (top + 1).min(last_y));
    let corners = [(texel(left, top)?, (1.0 - across) * (1.0 - down)), (texel(right, top)?, across * (1.0 - down)), (texel(left, bottom)?, (1.0 - across) * down), (texel(right, bottom)?, across * down)];
    let mut color = [0.0f32; 3];
    let mut alpha = 0.0;
    for (pixel, weight) in corners {
        let weight = weight * pixel[3] as f32;
        alpha += weight;
        for (out, value) in color.iter_mut().zip(pixel) {
            *out += *value as f32 * weight;
        }
    }
    if alpha <= 0.0 {
        return Some(([0.0; 3], 0.0));
    }
    Some((color.map(|channel| channel / alpha), alpha / 255.0))
}

#[derive(Clone, Copy)]
pub enum Op {
    Gain(f32),
    Mix([f32; 3], f32),
    Invert,
    Gray,
    Sepia,
    Contrast(f32),
    Saturation(f32),
    Warm(f32),
    Posterize(f32),
    Hue(f32),
    Gamma(f32),
    Levels(f32, f32),
    Balance([f32; 3]),
    Threshold(f32),
    Wheels([f32; 3], [f32; 3], [f32; 3]),
    Curve(f32, f32, f32),
    Solarize(f32),
    Vibrance(f32),
    Duotone([f32; 3], [f32; 3]),
    Swap,
}

pub struct Lut {
    size: usize,
    table: Vec<[f32; 3]>,
}

impl Lut {
    pub fn parse(text: &str) -> Option<Lut> {
        let mut size = 0;
        let mut table = Vec::new();
        for line in text.lines().map(str::trim) {
            if let Some(value) = line.strip_prefix("LUT_3D_SIZE") {
                size = value.trim().parse().ok()?;
            } else if line.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '.') {
                let mut parts = line.split_whitespace().map(str::parse::<f32>);
                table.push([parts.next()?.ok()?, parts.next()?.ok()?, parts.next()?.ok()?]);
            }
        }
        (size >= 2 && size <= 129 && table.len() == size * size * size).then_some(Lut { size, table })
    }

    fn apply(&self, color: [f32; 3]) -> [f32; 3] {
        let last = self.size - 1;
        let split = color.map(|channel| {
            let position = (channel / 255.0).clamp(0.0, 1.0) * last as f32;
            let base = (position as usize).min(last - 1);
            (base, position - base as f32)
        });
        let mut result = [0.0f32; 3];
        for corner in 0..8usize {
            let mut weight = 255.0;
            let mut index = 0;
            for channel in (0..3).rev() {
                let (base, fraction) = split[channel];
                let upper = corner >> channel & 1;
                weight *= if upper == 1 { fraction } else { 1.0 - fraction };
                index = index * self.size + base + upper;
            }
            for (out, value) in result.iter_mut().zip(self.table[index]) {
                *out += value * weight;
            }
        }
        result
    }
}

fn load_lut(path: &str) -> Option<Arc<Lut>> {
    static LUTS: voidedit_fx::FileCache<Lut> = voidedit_fx::FileCache::new();
    LUTS.get(path, |path| std::fs::read_to_string(path).ok().and_then(|text| Lut::parse(&text)).ok_or_else(|| "This LUT could not be read".to_string())).ok()
}

fn convolve(image: &Image, kernel: [f32; 9], keep_alpha: bool) -> Image {
    let (width, height) = (image.width, image.height);
    let mut pixels = image.pixels.clone();
    pixels.par_chunks_mut(width.max(1) * 4).enumerate().for_each(|(row, line)| {
        for column in 0..width {
            for channel in 0..3 {
                let mut sum = 0.0;
                for dy in 0..3usize {
                    for dx in 0..3usize {
                        let y = (row + dy).saturating_sub(1).min(height - 1);
                        let x = (column + dx).saturating_sub(1).min(width - 1);
                        sum += image.pixels[(y * width + x) * 4 + channel] as f32 * kernel[dy * 3 + dx];
                    }
                }
                line[column * 4 + channel] = sum.clamp(0.0, 255.0) as u8;
            }
            if !keep_alpha {
                line[column * 4 + 3] = 255;
            }
        }
    });
    Image { width, height, pixels }
}

fn glow(image: &Image, amount: f32, density: f32) -> Image {
    let soft = blur(image, ((6.0 * density).round() as usize).max(1));
    let mut pixels = image.pixels.clone();
    for (pixel, halo) in pixels.chunks_exact_mut(4).zip(soft.pixels.chunks_exact(4)) {
        for channel in 0..3 {
            pixel[channel] = (pixel[channel] as f32 + halo[channel] as f32 * amount).min(255.0) as u8;
        }
    }
    Image { width: image.width, height: image.height, pixels }
}

pub struct Resolved {
    pub image: Option<Arc<Image>>,
    pub cos: f32,
    pub sin: f32,
    pub x: f32,
    pub y: f32,
    pub half_w: f32,
    pub half_h: f32,
    pub shape: Shape,
    pub color: [f32; 3],
    pub opacity: f32,
    pub ops: Vec<Op>,
    pub vignette: f32,
    pub pixelate: f32,
    pub flip_x: bool,
    pub flip_y: bool,
    pub blend: Blend,
    pub noise: f32,
    pub seed: u32,
    pub key: Option<([f32; 3], f32, f32)>,
    pub mask: voidedit_core::Mask,
    pub wipe_x: f32,
    pub wipe_y: f32,
    pub lut: Option<Arc<Lut>>,
    pub wave: (f32, f32),
    pub space: Option<Space>,
    pub mirror: bool,
    pub warp: Warp,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub struct Warp {
    pub aberration: f32,
    pub scanlines: (f32, f32),
    pub swirl: f32,
    pub segments: f32,
    pub fisheye: f32,
    pub letterbox: f32,
    pub ripple: (f32, f32),
    pub tile: f32,
    pub gradient: Option<([f32; 3], [f32; 3], f32)>,
    pub border: Option<(f32, [f32; 3])>,
}

fn shape_image(clip: &Clip) -> Image {
    const MAX_SIDE: f32 = 2048.0;
    let ratio = (MAX_SIDE / clip.width.max(clip.height).max(1.0)).min(1.0);
    let width = ((clip.width * ratio) as usize).max(1);
    let height = ((clip.height * ratio) as usize).max(1);
    let mut pixels = vec![0u8; width * height * 4];
    for (index, pixel) in pixels.chunks_exact_mut(4).enumerate() {
        let (x, y) = (index % width, index / width);
        let (nx, ny) = (x as f32 / width as f32 * 2.0 - 1.0, y as f32 / height as f32 * 2.0 - 1.0);
        let inside = clip.shape != Shape::Ellipse || nx * nx + ny * ny <= 1.0;
        pixel[..3].copy_from_slice(&clip.color);
        pixel[3] = if inside { 255 } else { 0 };
    }
    Image { width, height, pixels }
}

fn zoom_blur(image: &Image, amount: f32) -> Image {
    const STEPS: usize = 8;
    let (width, height) = (image.width, image.height);
    let mut pixels = image.pixels.clone();
    if width == 0 || height == 0 || amount <= 0.0 {
        return Image { width, height, pixels };
    }
    pixels.par_chunks_mut(width * 4).enumerate().for_each(|(row, line)| {
        for column in 0..width {
            let mut total = [0u32; 4];
            for step in 0..STEPS {
                let zoom = 1.0 - amount * step as f32 / STEPS as f32;
                let x = (width as f32 / 2.0 + (column as f32 - width as f32 / 2.0) * zoom) as usize;
                let y = (height as f32 / 2.0 + (row as f32 - height as f32 / 2.0) * zoom) as usize;
                let start = (y.min(height - 1) * width + x.min(width - 1)) * 4;
                for channel in 0..4 {
                    total[channel] += image.pixels[start + channel] as u32;
                }
            }
            for channel in 0..4 {
                line[column * 4 + channel] = (total[channel] / STEPS as u32) as u8;
            }
        }
    });
    Image { width, height, pixels }
}

fn warp_uv(warp: &Warp, u: f32, v: f32) -> (f32, f32) {
    let (mut u, mut v) = (u, v);
    if warp.tile >= 2.0 {
        u = (u * warp.tile).fract();
        v = (v * warp.tile).fract();
    }
    let (mut x, mut y) = (u - 0.5, v - 0.5);
    if warp.ripple.0 != 0.0 {
        let radius = (x * x + y * y).sqrt();
        let shift = warp.ripple.0 * (radius * warp.ripple.1).sin();
        x += x * shift;
        y += y * shift;
    }
    if warp.segments >= 2.0 {
        let radius = (x * x + y * y).sqrt();
        let wedge = std::f32::consts::TAU / warp.segments;
        let angle = (y.atan2(x).rem_euclid(wedge) - wedge / 2.0).abs();
        (x, y) = (radius * angle.cos(), radius * angle.sin());
    }
    if warp.swirl != 0.0 {
        let radius = (x * x + y * y).sqrt();
        let (sin, cos) = (warp.swirl * (1.0 - (radius * 2.0).min(1.0))).sin_cos();
        (x, y) = (x * cos - y * sin, x * sin + y * cos);
    }
    if warp.fisheye != 0.0 {
        let radius = (x * x + y * y).sqrt() * 2.0;
        let bend = 1.0 + warp.fisheye * radius * radius;
        (x, y) = (x * bend, y * bend);
    }
    ((x + 0.5).clamp(0.0, 1.0), (y + 0.5).clamp(0.0, 1.0))
}

fn smooth_points(points: &[[f32; 2]]) -> Vec<[f32; 2]> {
    let mut current = points.to_vec();
    for _ in 0..3 {
        let mut next = Vec::with_capacity(current.len() * 2);
        for index in 0..current.len() {
            let (a, b) = (current[index], current[(index + 1) % current.len()]);
            next.push([a[0] * 0.75 + b[0] * 0.25, a[1] * 0.75 + b[1] * 0.25]);
            next.push([a[0] * 0.25 + b[0] * 0.75, a[1] * 0.25 + b[1] * 0.75]);
        }
        current = next;
    }
    current
}

#[derive(Clone, Copy)]
pub struct Space {
    pub across: [f32; 3],
    pub down: [f32; 3],
    pub normal: [f32; 3],
    pub depth: f32,
    pub camera: f32,
}

const CAMERA_DISTANCE: f32 = 2000.0;

fn space_of(clip: &Clip, frame: f32, scale: f32) -> Option<Space> {
    let (rx, ry, depth) = (clip.rotation_x.at(frame), clip.rotation_y.at(frame), clip.depth.at(frame));
    if rx == 0.0 && ry == 0.0 && depth == 0.0 {
        return None;
    }
    let (sx, cx) = rx.to_radians().sin_cos();
    let (sy, cy) = ry.to_radians().sin_cos();
    Some(Space { across: [cy, 0.0, -sy], down: [sy * sx, cx, cy * sx], normal: [sy * cx, -sx, cy * cx], depth: depth * scale, camera: CAMERA_DISTANCE * scale })
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn project_local(space: &Space, dx: f32, dy: f32) -> Option<(f32, f32)> {
    let direction = [dx, dy, space.camera];
    let offset = [0.0, 0.0, space.depth + space.camera];
    let denominator = dot3(space.normal, direction);
    if denominator.abs() < 1e-5 {
        return None;
    }
    let t = dot3(space.normal, offset) / denominator;
    if t <= 0.0 {
        return None;
    }
    let hit = [direction[0] * t, direction[1] * t, direction[2] * t - offset[2]];
    Some((dot3(space.across, hit), dot3(space.down, hit)))
}

fn blend(mode: Blend, base: f32, top: f32) -> f32 {
    let (b, t) = (base / 255.0, top / 255.0);
    let result = match mode {
        Blend::Normal => t,
        Blend::Multiply => b * t,
        Blend::Screen => 1.0 - (1.0 - b) * (1.0 - t),
        Blend::Overlay => {
            if b < 0.5 {
                2.0 * b * t
            } else {
                1.0 - 2.0 * (1.0 - b) * (1.0 - t)
            }
        }
        Blend::Add => b + t,
        Blend::Darken => b.min(t),
        Blend::Lighten => b.max(t),
        Blend::Difference => (b - t).abs(),
        Blend::SoftLight => (1.0 - 2.0 * t) * b * b + 2.0 * t * b,
    };
    result * 255.0
}

fn mask_alpha(mask: &voidedit_core::Mask, u: f32, v: f32) -> f32 {
    if mask.shape == MaskShape::None {
        return 1.0;
    }
    if mask.shape == MaskShape::Polygon {
        if mask.points.len() < 3 {
            return 1.0;
        }
        let mut inside = false;
        let mut nearest = f32::MAX;
        let mut previous = mask.points[mask.points.len() - 1];
        for point in &mask.points {
            let (along_x, along_y) = (previous[0] - point[0], previous[1] - point[1]);
            if (point[1] > v) != (previous[1] > v) && u < along_x * (v - point[1]) / along_y + point[0] {
                inside = !inside;
            }
            if mask.feather > 0.0 {
                let (from_x, from_y) = (u - point[0], v - point[1]);
                let t = ((from_x * along_x + from_y * along_y) / (along_x * along_x + along_y * along_y).max(1e-12)).clamp(0.0, 1.0);
                nearest = nearest.min((from_x - along_x * t).powi(2) + (from_y - along_y * t).powi(2));
            }
            previous = *point;
        }
        let signed = if inside { nearest.sqrt() } else { -nearest.sqrt() };
        let alpha = if mask.feather > 0.0 { (signed / mask.feather + 0.5).clamp(0.0, 1.0) } else { inside as u8 as f32 };
        return if mask.invert { 1.0 - alpha } else { alpha };
    }
    let (dx, dy) = ((u - mask.x) / (mask.width / 2.0).max(0.001), (v - mask.y) / (mask.height / 2.0).max(0.001));
    let distance = match mask.shape {
        MaskShape::Ellipse => (dx * dx + dy * dy).sqrt(),
        _ => dx.abs().max(dy.abs()),
    };
    let feather = mask.feather.max(0.001) / (mask.width.min(mask.height) / 2.0).max(0.001);
    let alpha = ((1.0 - distance) / feather + 0.5).clamp(0.0, 1.0);
    if mask.invert {
        1.0 - alpha
    } else {
        alpha
    }
}

fn apply(ops: &[Op], mut color: [f32; 3]) -> [f32; 3] {
    for op in ops {
        match *op {
            Op::Gain(gain) => color = color.map(|channel| channel * gain),
            Op::Mix(tint, mix) => {
                for index in 0..3 {
                    color[index] += (tint[index] - color[index]) * mix;
                }
            }
            Op::Invert => color = color.map(|channel| 255.0 - channel),
            Op::Gray => color = [luma(color); 3],
            Op::Sepia => {
                let [r, g, b] = color;
                color = [r * 0.393 + g * 0.769 + b * 0.189, r * 0.349 + g * 0.686 + b * 0.168, r * 0.272 + g * 0.534 + b * 0.131];
            }
            Op::Contrast(amount) => color = color.map(|channel| (channel - 127.5) * amount + 127.5),
            Op::Saturation(amount) => {
                let gray = luma(color);
                color = color.map(|channel| gray + (channel - gray) * amount);
            }
            Op::Warm(amount) => {
                color[0] += amount;
                color[2] -= amount;
            }
            Op::Posterize(levels) => color = color.map(|channel| (channel / 255.0 * levels).round() / levels * 255.0),
            Op::Hue(radians) => {
                let (sin, cos) = radians.sin_cos();
                let [r, g, b] = color;
                color = [
                    r * (0.213 + cos * 0.787 - sin * 0.213) + g * (0.715 - cos * 0.715 - sin * 0.715) + b * (0.072 - cos * 0.072 + sin * 0.928),
                    r * (0.213 - cos * 0.213 + sin * 0.143) + g * (0.715 + cos * 0.285 + sin * 0.14) + b * (0.072 - cos * 0.072 - sin * 0.283),
                    r * (0.213 - cos * 0.213 - sin * 0.787) + g * (0.715 - cos * 0.715 + sin * 0.715) + b * (0.072 + cos * 0.928 + sin * 0.072),
                ];
            }
            Op::Gamma(power) => color = color.map(|channel| (channel.max(0.0) / 255.0).powf(power) * 255.0),
            Op::Levels(black, white) => color = color.map(|channel| (channel - black) / (white - black).max(1.0) * 255.0),
            Op::Balance(shift) => {
                for index in 0..3 {
                    color[index] += shift[index];
                }
            }
            Op::Threshold(level) => color = [if luma(color) >= level { 255.0 } else { 0.0 }; 3],
            Op::Wheels(lift, gamma, gain) => {
                for index in 0..3 {
                    let value = (color[index] / 255.0 * gain[index] + lift[index]).max(0.0);
                    color[index] = value.powf(1.0 / gamma[index].max(0.05)) * 255.0;
                }
            }
            Op::Swap => color = [color[2], color[0], color[1]],
            Op::Solarize(level) => color = color.map(|channel| if channel > level { 255.0 - channel } else { channel }),
            Op::Vibrance(amount) => {
                let gray = luma(color);
                let peak = color[0].max(color[1]).max(color[2]);
                let low = color[0].min(color[1]).min(color[2]);
                let boost = 1.0 + amount * (1.0 - (peak - low) / 255.0);
                color = color.map(|channel| gray + (channel - gray) * boost);
            }
            Op::Duotone(dark, light) => {
                let t = (luma(color) / 255.0).clamp(0.0, 1.0);
                color = [dark[0] + (light[0] - dark[0]) * t, dark[1] + (light[1] - dark[1]) * t, dark[2] + (light[2] - dark[2]) * t];
            }
            Op::Curve(shadows, midtones, highlights) => {
                color = color.map(|channel| {
                    let t = (channel / 255.0).clamp(0.0, 1.0);
                    let low = (1.0 - t) * (1.0 - t);
                    let mid = 2.0 * t * (1.0 - t);
                    let high = t * t;
                    channel + (low * shadows + mid * midtones + high * highlights) * 1.27
                });
            }
        }
    }
    color
}

fn luma(color: [f32; 3]) -> f32 {
    color[0] * 0.2126 + color[1] * 0.7152 + color[2] * 0.0722
}

fn blur(image: &Image, radius: usize) -> Image {
    let (width, height) = (image.width, image.height);
    let mut pixels = image.pixels.clone();
    if radius == 0 || width == 0 || height == 0 {
        return Image { width, height, pixels };
    }
    for _ in 0..2 {
        let source = pixels.clone();
        pixels.par_chunks_mut(width * 4).enumerate().for_each(|(row, line)| {
            let input = &source[row * width * 4..(row + 1) * width * 4];
            box_line(input, line, width, 4, radius);
        });
        let source = pixels.clone();
        let mut rotated = vec![0u8; pixels.len()];
        rotated.par_chunks_mut(height * 4).enumerate().for_each(|(column, line)| {
            for row in 0..height {
                line[row * 4..row * 4 + 4].copy_from_slice(&source[(row * width + column) * 4..(row * width + column) * 4 + 4]);
            }
        });
        let mut done = vec![0u8; pixels.len()];
        done.par_chunks_mut(height * 4).zip(rotated.par_chunks(height * 4)).for_each(|(out, input)| box_line(input, out, height, 4, radius));
        for column in 0..width {
            for row in 0..height {
                pixels[(row * width + column) * 4..(row * width + column) * 4 + 4].copy_from_slice(&done[(column * height + row) * 4..(column * height + row) * 4 + 4]);
            }
        }
    }
    Image { width, height, pixels }
}

fn box_line(input: &[u8], output: &mut [u8], count: usize, channels: usize, radius: usize) {
    let window = (radius * 2 + 1) as u32;
    for channel in 0..channels {
        let at = |index: i64| input[index.clamp(0, count as i64 - 1) as usize * channels + channel] as u32;
        let mut sum: u32 = (-(radius as i64)..=radius as i64).map(at).sum();
        for index in 0..count {
            output[index * channels + channel] = (sum / window) as u8;
            sum += at(index as i64 + radius as i64 + 1);
            sum -= at(index as i64 - radius as i64);
        }
    }
}

const FALLBACK_FONTS: [&str; 16] = [
    "C:/Windows/Fonts/segoeui.ttf",
    "C:/Windows/Fonts/msyh.ttc",
    "C:/Windows/Fonts/YuGothM.ttc",
    "C:/Windows/Fonts/malgun.ttf",
    "C:/Windows/Fonts/Nirmala.ttc",
    "C:/Windows/Fonts/arial.ttf",
    "C:/Windows/Fonts/LeelawUI.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansDevanagari-Regular.ttf",
    "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
    "/System/Library/Fonts/PingFang.ttc",
    "/System/Library/Fonts/AppleSDGothicNeo.ttc",
];

fn fallback_font(c: char) -> Option<&'static FontVec> {
    static LOADED: [OnceLock<Option<FontVec>>; FALLBACK_FONTS.len()] = [const { OnceLock::new() }; FALLBACK_FONTS.len()];
    let mut fonts = FALLBACK_FONTS.iter().zip(&LOADED).filter_map(|(path, slot)| slot.get_or_init(|| FontVec::try_from_vec_and_index(std::fs::read(path).ok()?, 0).ok()).as_ref());
    fonts.find(|font| font.glyph_id(c).0 != 0)
}

fn draw_glyph(font: &impl Font, c: char, size: f32, pen: f32, baseline: f32, width: usize, height: usize, pixels: &mut [u8]) -> f32 {
    let scaled = font.as_scaled(size);
    let id = font.glyph_id(c);
    let glyph = id.with_scale_and_position(size, ab_glyph::point(pen, baseline));
    if let Some(outlined) = font.outline_glyph(glyph) {
        let bounds = outlined.px_bounds();
        outlined.draw(|gx, gy, coverage| {
            let px = gx as i64 + bounds.min.x as i64;
            let py = gy as i64 + bounds.min.y as i64;
            if px >= 0 && py >= 0 && (px as usize) < width && (py as usize) < height {
                let alpha = &mut pixels[(py as usize * width + px as usize) * 4 + 3];
                *alpha = (*alpha).max((coverage * 255.0) as u8);
            }
        });
    }
    scaled.h_advance(id)
}

fn default_font() -> Option<&'static FontArc> {
    static LOADED: OnceLock<Option<FontArc>> = OnceLock::new();
    LOADED.get_or_init(|| FontArc::try_from_slice(include_bytes!("../../../assets/Inter-Medium.ttf")).ok()).as_ref()
}

fn custom_font(path: &str) -> Option<Arc<FontArc>> {
    static FONTS: voidedit_fx::FileCache<FontArc> = voidedit_fx::FileCache::new();
    let load = |path: &str| std::fs::read(path).ok().and_then(|bytes| FontVec::try_from_vec_and_index(bytes, 0).ok()).map(FontArc::new);
    FONTS.get(path, |path| load(path).ok_or_else(|| "This font could not be read".to_string())).ok()
}

fn advance_of(font: &FontArc, c: char, size: f32) -> f32 {
    let id = font.glyph_id(c);
    if id.0 != 0 || c.is_whitespace() {
        return font.as_scaled(size).h_advance(id);
    }
    fallback_font(c).map_or(size / 2.0, |other| other.as_scaled(size).h_advance(other.glyph_id(c)))
}

fn widest(input: &[u8], reach: usize, output: &mut [u8]) {
    let mut queue: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    for index in 0..input.len() + reach {
        if let Some(value) = input.get(index) {
            while queue.back().is_some_and(|last| input[*last] <= *value) {
                queue.pop_back();
            }
            queue.push_back(index);
        }
        if index >= reach {
            let center = index - reach;
            while queue.front().is_some_and(|first| first + reach < center) {
                queue.pop_front();
            }
            if let Some(best) = queue.front() {
                output[center] = output[center].max(input[*best]);
            }
        }
    }
}

fn dilate(alpha: &[u8], width: usize, height: usize, radius: i64) -> Vec<u8> {
    let mut wide = vec![0u8; alpha.len()];
    wide.par_chunks_mut(width.max(1)).enumerate().for_each(|(row, line)| {
        for dy in -radius..=radius {
            let source = row as i64 + dy;
            if source < 0 || source >= height as i64 {
                continue;
            }
            let input = &alpha[source as usize * width..(source as usize + 1) * width];
            if input.iter().any(|value| *value > 0) {
                widest(input, ((radius * radius - dy * dy) as f64).sqrt() as usize, line);
            }
        }
    });
    wide
}

fn blur_alpha(alpha: &[u8], width: usize, height: usize, radius: usize) -> Vec<u8> {
    let run = |source: &[u8], step: usize, lines: usize, length: usize, stride: usize| {
        let mut out = vec![0u8; source.len()];
        for line in 0..lines {
            let at = |index: usize| source[line * stride + index * step] as u32;
            let mut sum = 0u32;
            for index in 0..length {
                sum += at(index);
                if index > 2 * radius {
                    sum -= at(index - 2 * radius - 1);
                }
                if index >= radius {
                    out[line * stride + (index - radius) * step] = (sum / (2 * radius as u32 + 1)) as u8;
                }
            }
        }
        out
    };
    let first = run(alpha, 1, height, width, width);
    run(&first, width, width, height, 1)
}

pub fn text_image(text: &str, size: f32, color: [u8; 3], stroke: f32, background: bool) -> Option<Image> {
    styled_text_image(text, size, color, stroke, background, &TextStyle::default(), 0.0)
}

pub fn styled_text_image(text: &str, size: f32, color: [u8; 3], stroke: f32, background: bool, style: &TextStyle, seconds: f32) -> Option<Image> {
    let chosen = (!style.font.is_empty()).then(|| custom_font(&style.font)).flatten();
    let font = chosen.as_deref().or_else(|| default_font())?;
    let size = size.clamp(4.0, 800.0);
    let scaled = font.as_scaled(size);
    let upper;
    let text = if style.uppercase {
        upper = text.to_uppercase();
        upper.as_str()
    } else {
        text
    };
    let lines: Vec<&str> = text.split('\n').collect();
    let line_height = (scaled.height() + scaled.line_gap()) * style.line_height.clamp(0.3, 4.0);
    let measure = |line: &str| line.chars().map(|c| advance_of(font, c, size) + style.spacing).sum::<f32>();
    let stroke = stroke.min(32.0);
    let pad = (stroke + style.bold.min(16.0) + style.glow.min(64.0) * 1.5 + style.wave.abs().min(200.0)).ceil() + (style.slant.abs().min(1.0) * size).ceil();
    let content = lines.iter().map(|line| measure(line)).fold(1.0f32, f32::max).max(1.0);
    let width = ((content + pad * 2.0).ceil() as usize + 2).min(8192);
    let height = ((line_height * lines.len() as f32 + pad * 2.0).ceil() as usize + 2).min(8192);
    let mut pixels = vec![0u8; width * height * 4];
    let mut index = 0usize;
    for (row, line) in lines.iter().enumerate() {
        let free = content - measure(line);
        let mut pen = pad + match style.align {
            0 => 0.0,
            2 => free,
            _ => free / 2.0,
        };
        let baseline = pad + scaled.ascent() + row as f32 * line_height;
        for c in line.chars() {
            let lift = style.wave * ((index as f32 * 0.6) + seconds * style.wave_speed).sin();
            let line_y = baseline + lift;
            if font.glyph_id(c).0 != 0 || c.is_whitespace() {
                pen += draw_glyph(font, c, size, pen, line_y, width, height, &mut pixels);
            } else if let Some(other) = fallback_font(c) {
                pen += draw_glyph(other, c, size, pen, line_y, width, height, &mut pixels);
            } else {
                pen += size / 2.0;
            }
            pen += style.spacing;
            index += 1;
        }
    }
    let mut alpha: Vec<u8> = pixels.chunks_exact(4).map(|pixel| pixel[3]).collect();
    if style.slant != 0.0 {
        let mut slanted = vec![0u8; alpha.len()];
        for y in 0..height {
            let offset = (style.slant * (height as f32 / 2.0 - y as f32)) as i64;
            for x in 0..width {
                let target = x as i64 + offset;
                if target >= 0 && (target as usize) < width {
                    slanted[y * width + target as usize] = alpha[y * width + x];
                }
            }
        }
        alpha = slanted;
    }
    if style.bold >= 1.0 {
        alpha = dilate(&alpha, width, height, style.bold.min(16.0) as i64);
    }
    let outline = if stroke >= 1.0 { dilate(&alpha, width, height, stroke as i64) } else { Vec::new() };
    let halo = if style.glow >= 1.0 { blur_alpha(&if outline.is_empty() { alpha.clone() } else { outline.clone() }, width, height, style.glow.min(64.0) as usize) } else { Vec::new() };
    for y in 0..height {
        let fill = match style.gradient {
            Some(bottom) => {
                let t = y as f32 / height.max(1) as f32;
                [0, 1, 2].map(|channel| (color[channel] as f32 + (bottom[channel] as f32 - color[channel] as f32) * t) as u8)
            }
            None => color,
        };
        for x in 0..width {
            let at = y * width + x;
            let pixel = &mut pixels[at * 4..at * 4 + 4];
            let (mut rgb, mut out) = ([0.0f32; 3], if background { 170.0 / 255.0 } else { 0.0 });
            if background {
                rgb = style.background_color.map(|channel| channel as f32);
            }
            let mut over = |source: [u8; 3], amount: f32| {
                let result = amount + out * (1.0 - amount);
                if result > 0.0 {
                    for channel in 0..3 {
                        rgb[channel] = (source[channel] as f32 * amount + rgb[channel] * out * (1.0 - amount)) / result;
                    }
                }
                out = result;
            };
            if let Some(amount) = halo.get(at) {
                over(style.glow_color, (*amount as f32 / 255.0 * 1.6).min(1.0));
            }
            if let Some(amount) = outline.get(at) {
                over(style.outline_color, *amount as f32 / 255.0);
            }
            over(fill, alpha[at] as f32 / 255.0);
            pixel[0] = rgb[0] as u8;
            pixel[1] = rgb[1] as u8;
            pixel[2] = rgb[2] as u8;
            pixel[3] = (out * 255.0) as u8;
        }
    }
    Some(Image { width, height, pixels })
}

pub struct KeySettings {
    pub color: [u8; 3],
    pub similarity: f32,
    pub smoothness: f32,
    pub spill: f32,
    pub choke: i64,
    pub feather: usize,
    pub matte: bool,
}

pub fn greenscreen(source: &Image, settings: &KeySettings) -> Image {
    let chroma = |r: f32, g: f32, b: f32| (-0.169 * r - 0.331 * g + 0.5 * b, 0.5 * r - 0.419 * g - 0.081 * b);
    let [key_r, key_g, key_b] = settings.color.map(|channel| channel as f32 / 255.0);
    let (key_u, key_v) = chroma(key_r, key_g, key_b);
    let dominant = if key_g >= key_r && key_g >= key_b { 1 } else if key_b >= key_r { 2 } else { 0 };
    let softness = settings.smoothness.max(0.001);
    let mut pixels = source.pixels.clone();
    pixels.par_chunks_exact_mut(4).for_each(|pixel| {
        let (r, g, b) = (pixel[0] as f32 / 255.0, pixel[1] as f32 / 255.0, pixel[2] as f32 / 255.0);
        let (u, v) = chroma(r, g, b);
        let distance = ((u - key_u).powi(2) + (v - key_v).powi(2)).sqrt();
        let keep = ((distance - settings.similarity * 0.5) / (softness * 0.5)).clamp(0.0, 1.0);
        pixel[3] = (pixel[3] as f32 * keep) as u8;
        let channels = [r, g, b];
        let others = (0..3).filter(|index| *index != dominant).map(|index| channels[index]).sum::<f32>() / 2.0;
        if channels[dominant] > others {
            let reduced = channels[dominant] + (others - channels[dominant]) * settings.spill.clamp(0.0, 1.0);
            pixel[dominant] = (reduced * 255.0) as u8;
        }
    });
    let (width, height) = (source.width, source.height);
    if settings.choke != 0 || settings.feather > 0 {
        let mut alpha: Vec<u8> = pixels.chunks_exact(4).map(|pixel| pixel[3]).collect();
        if settings.choke > 0 {
            let inverted: Vec<u8> = alpha.iter().map(|value| 255 - value).collect();
            alpha = dilate(&inverted, width, height, settings.choke.min(32)).iter().map(|value| 255 - value).collect();
        } else if settings.choke < 0 {
            alpha = dilate(&alpha, width, height, (-settings.choke).min(32));
        }
        if settings.feather > 0 {
            alpha = blur_alpha(&alpha, width, height, settings.feather.min(64));
        }
        for (pixel, value) in pixels.chunks_exact_mut(4).zip(alpha) {
            pixel[3] = value;
        }
    }
    if settings.matte {
        for pixel in pixels.chunks_exact_mut(4) {
            let value = pixel[3];
            pixel.copy_from_slice(&[value, value, value, 255]);
        }
    }
    Image { width, height, pixels }
}

#[derive(PartialEq)]
struct TextKey {
    text: String,
    size: f32,
    color: [u8; 3],
    stroke: f32,
    background: bool,
    style: TextStyle,
    seconds: f32,
}

fn clip_text(clip: &Clip, text: &str, seconds: f32) -> Option<Arc<Image>> {
    const LIMIT: usize = 24;
    static DRAWN: Mutex<Vec<(TextKey, Arc<Image>)>> = Mutex::new(Vec::new());
    let seconds = if clip.text_style.wave == 0.0 { 0.0 } else { seconds };
    let key = TextKey { text: text.to_string(), size: clip.text_size, color: clip.color, stroke: clip.text_stroke, background: clip.text_background, style: clip.text_style.clone(), seconds };
    if let Some((_, image)) = DRAWN.lock().unwrap_or_else(PoisonError::into_inner).iter().find(|(other, _)| *other == key) {
        return Some(image.clone());
    }
    let image = Arc::new(styled_text_image(text, clip.text_size, clip.color, clip.text_stroke, clip.text_background, &clip.text_style, seconds)?);
    let mut drawn = DRAWN.lock().unwrap_or_else(PoisonError::into_inner);
    if drawn.len() >= LIMIT {
        drawn.remove(0);
    }
    drawn.push((key, image.clone()));
    Some(image)
}

fn resolve(clip: &Clip, frame: f32, fps: u32, scale: f32, image: Option<Arc<Image>>) -> Option<Resolved> {
    let opacity = clip.opacity.at(frame).clamp(0.0, 100.0) / 100.0 * clip.fade(frame);
    let size = clip.scale.at(frame).max(0.0) / 100.0 * scale;
    if opacity <= 0.0 || size <= 0.0 {
        return None;
    }
    let density = match &image {
        Some(image) if clip.text.is_none() => image.width as f32 / clip.width.max(1.0),
        _ => 1.0,
    };
    let mut ops = Vec::new();
    let mut vignette = 0.0;
    let mut pixelate = 0.0;
    let mut radius = 0.0f32;
    let (mut flip_x, mut flip_y) = (false, false);
    let mut mirror = false;
    for effect in &clip.effects {
        match effect {
            Effect::Brightness { amount } => ops.push(Op::Gain(1.0 + amount.at(frame) / 100.0)),
            Effect::Exposure { amount } => ops.push(Op::Gain(2f32.powf(amount.at(frame) / 25.0))),
            Effect::Tint { amount, color } => ops.push(Op::Mix(color.map(|channel| channel as f32), amount.at(frame).clamp(0.0, 100.0) / 100.0)),
            Effect::Invert => ops.push(Op::Invert),
            Effect::Grayscale => ops.push(Op::Gray),
            Effect::Sepia => ops.push(Op::Sepia),
            Effect::Contrast { amount } => ops.push(Op::Contrast((1.0 + amount.at(frame) / 100.0).max(0.0))),
            Effect::Saturation { amount } => ops.push(Op::Saturation((1.0 + amount.at(frame) / 100.0).max(0.0))),
            Effect::Temperature { amount } => ops.push(Op::Warm(amount.at(frame) * 0.5)),
            Effect::Posterize { levels } => ops.push(Op::Posterize(levels.at(frame).max(2.0))),
            Effect::Vignette { amount } => vignette = amount.at(frame).clamp(0.0, 100.0) / 100.0,
            Effect::Pixelate { size } => pixelate = size.at(frame).max(0.0) * density,
            Effect::Blur { radius: value } => radius = (value.at(frame).clamp(0.0, 64.0) * density).round(),
            Effect::FlipHorizontal => flip_x = !flip_x,
            Effect::FlipVertical => flip_y = !flip_y,
            Effect::ColorWheels { lift, gamma, gain } => ops.push(Op::Wheels(*lift, *gamma, *gain)),
            Effect::Curves { shadows, midtones, highlights } => ops.push(Op::Curve(shadows.at(frame), midtones.at(frame), highlights.at(frame))),
            Effect::Lut { .. } | Effect::Sharpen { .. } | Effect::Glow { .. } | Effect::EdgeDetect | Effect::DropShadow { .. } | Effect::Wave { .. } => {}
            Effect::Solarize { level } => ops.push(Op::Solarize(level.at(frame))),
            Effect::Vibrance { amount } => ops.push(Op::Vibrance(amount.at(frame) / 100.0)),
            Effect::Duotone { dark, light } => ops.push(Op::Duotone(dark.map(|channel| channel as f32), light.map(|channel| channel as f32))),
            Effect::Mirror => mirror = true,
            Effect::ChannelSwap => ops.push(Op::Swap),
            Effect::Library { .. } => {}
            Effect::MotionBlur { .. } | Effect::ZoomBlur { .. } | Effect::Ripple { .. } | Effect::Tile { .. } => {}
            Effect::Letterbox { .. } | Effect::GradientOverlay { .. } | Effect::Border { .. } | Effect::Sketch => {}
            Effect::Emboss | Effect::ChromaticAberration { .. } | Effect::Scanlines { .. } | Effect::Swirl { .. } | Effect::Kaleidoscope { .. } | Effect::Fisheye { .. } => {}
            Effect::HueShift { degrees } => ops.push(Op::Hue(degrees.at(frame).to_radians())),
            Effect::Gamma { amount } => ops.push(Op::Gamma(1.0 / amount.at(frame).max(0.05))),
            Effect::Levels { black, white } => ops.push(Op::Levels(black.at(frame), white.at(frame))),
            Effect::ColorBalance { red, green, blue } => ops.push(Op::Balance([red.at(frame), green.at(frame), blue.at(frame)])),
            Effect::Threshold { level } => ops.push(Op::Threshold(level.at(frame))),
            Effect::Noise { .. } | Effect::ChromaKey { .. } | Effect::Greenscreen { .. } => {}
        }
    }
    let mut image = match (image, radius as usize) {
        (Some(image), 0) => Some(image),
        (Some(image), radius) => Some(Arc::new(blur(&image, radius.min(image.width.max(image.height))))),
        (None, _) => None,
    };
    let mut lut = None;
    let mut wave = (0.0, 0.0);
    let mut warp = Warp::default();
    for effect in &clip.effects {
        match effect {
            Effect::Lut { path } if !path.is_empty() => lut = load_lut(path),
            Effect::Wave { amplitude, frequency } => wave = (amplitude.at(frame) * scale, frequency.at(frame)),
            Effect::Sharpen { amount } => {
                if let Some(current) = &image {
                    let a = amount.at(frame).clamp(0.0, 200.0) / 100.0;
                    image = Some(Arc::new(convolve(current, [0.0, -a, 0.0, -a, 1.0 + 4.0 * a, -a, 0.0, -a, 0.0], true)));
                }
            }
            Effect::Glow { amount } => {
                if let Some(current) = &image {
                    image = Some(Arc::new(glow(current, amount.at(frame).clamp(0.0, 200.0) / 100.0, density)));
                }
            }
            Effect::Emboss => {
                if let Some(current) = &image {
                    image = Some(Arc::new(convolve(current, [-2.0, -1.0, 0.0, -1.0, 1.0, 1.0, 0.0, 1.0, 2.0], true)));
                }
            }
            Effect::Sketch => {
                if let Some(current) = &image {
                    let edges = convolve(current, [-1.0, -1.0, -1.0, -1.0, 8.0, -1.0, -1.0, -1.0, -1.0], true);
                    let mut pixels = edges.pixels;
                    for pixel in pixels.chunks_exact_mut(4) {
                        let gray = 255 - ((pixel[0] as u32 + pixel[1] as u32 + pixel[2] as u32) / 3) as u8;
                        pixel[..3].fill(gray);
                    }
                    image = Some(Arc::new(Image { width: edges.width, height: edges.height, pixels }));
                }
            }
            Effect::Library { id, values, .. } => {
                let source = image.clone().unwrap_or_else(|| Arc::new(shape_image(clip)));
                let shown = if clip.text.is_some() { 1.0 } else { source.width as f64 / clip.width.max(1.0) as f64 };
                let moment = voidedit_fx::Moment { frame, fps: fps as f64, scale: shown };
                if let Some(result) = voidedit_fx::apply(id, values, &moment, 1, &source) {
                    image = Some(Arc::new(result));
                }
            }
            Effect::MotionBlur { length } => {
                if let Some(current) = &image {
                    let radius = ((length.at(frame).clamp(0.0, 64.0) * density).round() as usize).min(current.width);
                    if radius > 0 && current.width > 0 {
                        let mut pixels = current.pixels.clone();
                        pixels.par_chunks_mut(current.width * 4).zip(current.pixels.par_chunks(current.width * 4)).for_each(|(out, input)| box_line(input, out, current.width, 4, radius));
                        image = Some(Arc::new(Image { width: current.width, height: current.height, pixels }));
                    }
                }
            }
            Effect::ZoomBlur { amount } => {
                if let Some(current) = &image {
                    image = Some(Arc::new(zoom_blur(current, amount.at(frame).clamp(0.0, 100.0) / 100.0)));
                }
            }
            Effect::Ripple { amount, frequency } => warp.ripple = (amount.at(frame) / 100.0, frequency.at(frame)),
            Effect::Tile { count } => warp.tile = count.at(frame).clamp(0.0, 32.0),
            Effect::Letterbox { amount } => warp.letterbox = amount.at(frame).clamp(0.0, 50.0) / 100.0,
            Effect::GradientOverlay { top, bottom, amount } => warp.gradient = Some((top.map(|c| c as f32), bottom.map(|c| c as f32), amount.at(frame).clamp(0.0, 100.0) / 100.0)),
            Effect::Border { size, color } => warp.border = Some((size.at(frame).max(0.0) * scale, color.map(|c| c as f32))),
            Effect::ChromaticAberration { amount } => warp.aberration = amount.at(frame) * scale,
            Effect::Scanlines { strength, spacing } => warp.scanlines = (strength.at(frame).clamp(0.0, 100.0) / 100.0, (spacing.at(frame) * scale).max(1.0)),
            Effect::Swirl { angle } => warp.swirl = angle.at(frame).to_radians(),
            Effect::Kaleidoscope { segments } => warp.segments = segments.at(frame).clamp(0.0, 32.0),
            Effect::Fisheye { amount } => warp.fisheye = amount.at(frame) / 100.0,
            Effect::Greenscreen { color, similarity, smoothness, spill, choke, feather, matte } => {
                if let Some(current) = &image {
                    let settings = KeySettings { color: *color, similarity: similarity.at(frame) / 100.0, smoothness: smoothness.at(frame) / 100.0, spill: spill.at(frame) / 100.0, choke: (choke.at(frame) * density).round() as i64, feather: (feather.at(frame).max(0.0) * density).round() as usize, matte: *matte };
                    image = Some(Arc::new(greenscreen(current, &settings)));
                }
            }
            Effect::EdgeDetect => {
                if let Some(current) = &image {
                    image = Some(Arc::new(convolve(current, [-1.0, -1.0, -1.0, -1.0, 8.0, -1.0, -1.0, -1.0, -1.0], false)));
                }
            }
            _ => {}
        }
    }
    let mut noise = 0.0;
    let mut key = None;
    for effect in &clip.effects {
        match effect {
            Effect::Noise { amount } => noise = amount.at(frame).max(0.0),
            Effect::ChromaKey { color, tolerance, softness } => key = Some((color.map(|channel| channel as f32), tolerance.at(frame).max(0.0) * 2.55, softness.at(frame).max(0.1) * 2.55)),
            _ => {}
        }
    }
    let (entering, leaving) = clip.progress(frame);
    let (mut x, mut y, mut zoom) = (clip.x.at(frame) * scale, clip.y.at(frame) * scale, 1.0f32);
    let (mut wipe_x, mut wipe_y) = (1.0f32, 1.0f32);
    for (kind, amount) in [(clip.transition_in, entering), (clip.transition_out, leaving)] {
        let eased = amount * amount * (3.0 - 2.0 * amount);
        match kind {
            Transition::Fade => {}
            Transition::WipeRight => wipe_x = wipe_x.min(amount),
            Transition::WipeDown => wipe_y = wipe_y.min(amount),
            Transition::SlideLeft => x += (1.0 - eased) * clip.width.max(1.0) * size,
            Transition::SlideUp => y += (1.0 - eased) * clip.height.max(1.0) * size,
            Transition::Zoom => zoom *= eased.max(0.001),
        }
    }
    let size = size * zoom;
    let (width, height) = match (&clip.text, &image) {
        (Some(_), Some(image)) => (image.width as f32, image.height as f32),
        _ => (clip.width, clip.height),
    };
    let (sin, cos) = (-clip.rotation.at(frame).to_radians()).sin_cos();
    let mut mask = clip.mask.clone();
    if mask.shape == MaskShape::Polygon && mask.smooth && mask.points.len() >= 3 {
        mask.points = smooth_points(&mask.points);
    }
    Some(Resolved {
        color: apply(&ops, clip.color.map(|channel| channel as f32)),
        image,
        cos,
        sin,
        x,
        y,
        half_w: width * size / 2.0,
        half_h: height * size / 2.0,
        shape: clip.shape,
        opacity,
        ops,
        vignette,
        pixelate,
        flip_x,
        flip_y,
        blend: clip.blend,
        noise,
        seed: (frame * 16.0) as u32,
        key,
        mask,
        wipe_x,
        wipe_y,
        lut,
        wave,
        space: space_of(clip, frame, scale),
        mirror,
        warp,
    })
}

fn sample(layer: &Resolved, lx: f32, ly: f32) -> Option<([f32; 3], f32)> {
    let image = layer.image.as_ref()?;
    let mut u = (lx + layer.half_w) / (layer.half_w * 2.0);
    let mut v = (ly + layer.half_h) / (layer.half_h * 2.0);
    if layer.flip_x {
        u = 1.0 - u;
    }
    if layer.flip_y {
        v = 1.0 - v;
    }
    if layer.mirror {
        u = 1.0 - (u * 2.0 - 1.0).abs();
    }
    (u, v) = warp_uv(&layer.warp, u, v);
    if layer.pixelate > 1.0 {
        let (step_u, step_v) = (layer.pixelate / image.width.max(1) as f32, layer.pixelate / image.height.max(1) as f32);
        u = (u / step_u).floor() * step_u;
        v = (v / step_v).floor() * step_v;
    }
    let sharp = layer.pixelate > 1.0;
    let (mut source, mut alpha) = pick(image, u, v, sharp)?;
    if layer.warp.aberration != 0.0 {
        let shift = layer.warp.aberration / (layer.half_w * 2.0).max(1.0);
        source[0] = pick(image, u + shift, v, sharp)?.0[0];
        source[2] = pick(image, u - shift, v, sharp)?.0[2];
    }
    if let Some((key, tolerance, softness)) = layer.key {
        let distance = (0..3).map(|index| (source[index] - key[index]).powi(2)).sum::<f32>().sqrt();
        alpha *= ((distance - tolerance) / softness).clamp(0.0, 1.0);
    }
    Some((apply(&layer.ops, source), alpha))
}

fn draw(layer: &Resolved, px: f32, py: f32) -> Option<([f32; 3], f32)> {
    let (mut dx, mut dy) = (px - layer.x, py - layer.y);
    if let Some(space) = &layer.space {
        (dx, dy) = project_local(space, dx, dy)?;
    }
    let (mut lx, ly) = (dx * layer.cos - dy * layer.sin, dx * layer.sin + dy * layer.cos);
    if layer.wave.0 != 0.0 && layer.half_h > 0.0 {
        lx += layer.wave.0 * (ly / layer.half_h * layer.wave.1).sin();
    }
    if layer.half_w <= 0.0 || layer.half_h <= 0.0 {
        return None;
    }
    let (color, mut alpha) = if layer.image.is_some() {
        if lx.abs() >= layer.half_w || ly.abs() >= layer.half_h {
            return None;
        }
        sample(layer, lx, ly)?
    } else {
        let coverage = match layer.shape {
            Shape::Solid | Shape::Rectangle => ((layer.half_w - lx.abs()).min(layer.half_h - ly.abs()) + 0.5).clamp(0.0, 1.0),
            Shape::Ellipse => {
                let (nx, ny) = (lx / layer.half_w, ly / layer.half_h);
                ((1.0 - (nx * nx + ny * ny).sqrt()) * layer.half_w.min(layer.half_h) + 0.5).clamp(0.0, 1.0)
            }
        };
        (layer.color, coverage)
    };
    alpha *= layer.opacity;
    let (u, v) = ((lx + layer.half_w) / (layer.half_w * 2.0), (ly + layer.half_h) / (layer.half_h * 2.0));
    if u > layer.wipe_x || v > layer.wipe_y {
        return None;
    }
    alpha *= mask_alpha(&layer.mask, u, v);
    if alpha <= 0.0 {
        return None;
    }
    let mut color = color;
    if layer.vignette > 0.0 {
        let (nx, ny) = (lx / layer.half_w, ly / layer.half_h);
        let falloff = 1.0 - layer.vignette * ((nx * nx + ny * ny) / 2.0).min(1.0);
        color = color.map(|channel| channel * falloff);
    }
    if let Some((top, bottom, amount)) = layer.warp.gradient {
        for index in 0..3 {
            color[index] += (top[index] + (bottom[index] - top[index]) * v - color[index]) * amount;
        }
    }
    if let Some((size, border)) = layer.warp.border {
        if layer.half_w - lx.abs() < size || layer.half_h - ly.abs() < size {
            color = border;
        }
    }
    if v < layer.warp.letterbox || v > 1.0 - layer.warp.letterbox {
        color = [0.0; 3];
    }
    if layer.warp.scanlines.0 > 0.0 && (py / layer.warp.scanlines.1) as i64 % 2 == 0 {
        color = color.map(|channel| channel * (1.0 - layer.warp.scanlines.0));
    }
    if let Some(lut) = &layer.lut {
        color = lut.apply(color);
    }
    if layer.noise > 0.0 {
        let seed = (px as u32).wrapping_mul(73_856_093) ^ (py as u32).wrapping_mul(19_349_663) ^ layer.seed.wrapping_mul(83_492_791);
        let grain = (seed.wrapping_mul(seed | 1) >> 24) as f32 / 255.0 - 0.5;
        color = color.map(|channel| channel + grain * layer.noise * 2.55);
    }
    Some((color, alpha))
}

pub fn wanted_frame(project: &Project, clip: &Clip, frame: u32) -> bool {
    clip.visible && frame >= clip.start && frame < clip.end && project.tracks.get(clip.track).is_some_and(|track| track.kind == TrackKind::Video)
}

pub fn render(project: &Project, frame: u32, scale: f32, target: &mut Frame, images: &dyn Fn(&str) -> Option<Arc<Image>>) {
    render_blurred(project, frame, scale, scale < 1.0, target, images);
}

pub fn render_final(project: &Project, frame: u32, scale: f32, target: &mut Frame, images: &dyn Fn(&str) -> Option<Arc<Image>>) {
    render_blurred(project, frame, scale, false, target, images);
}

fn render_blurred(project: &Project, frame: u32, scale: f32, preview: bool, target: &mut Frame, images: &dyn Fn(&str) -> Option<Arc<Image>>) {
    let times = project.shutter_times(frame, preview);
    if times.len() < 2 {
        render_at(project, frame, frame as f32, scale, target, images);
        return;
    }
    let samples = times.len() as u32;
    let mut total: Vec<u32> = Vec::new();
    for time in times {
        render_at(project, frame, time, scale, target, images);
        total.resize(target.pixels.len(), 0);
        for (sum, value) in total.iter_mut().zip(&target.pixels) {
            *sum += *value as u32;
        }
    }
    for (value, sum) in target.pixels.iter_mut().zip(&total) {
        *value = (*sum / samples) as u8;
    }
}

pub fn upscale(source: &Frame, width: usize, height: usize, sharpen: f32, target: &mut Frame) {
    fn weight(x: f32) -> f32 {
        let x = x.abs();
        if x < 1.0 {
            1.5 * x * x * x - 2.5 * x * x + 1.0
        } else if x < 2.0 {
            -0.5 * x * x * x + 2.5 * x * x - 4.0 * x + 2.0
        } else {
            0.0
        }
    }
    target.width = width;
    target.height = height;
    target.pixels.resize(width * height * 4, 255);
    let (source_width, source_height) = (source.width.max(1) as i64, source.height.max(1) as i64);
    let at = |x: i64, y: i64, channel: usize| source.pixels[(y.clamp(0, source_height - 1) * source_width + x.clamp(0, source_width - 1)) as usize * 4 + channel] as f32;
    target.pixels.par_chunks_mut(width * 4).enumerate().for_each(|(row, line)| {
        let v = (row as f32 + 0.5) * source_height as f32 / height as f32 - 0.5;
        let (base_y, fraction_y) = (v.floor() as i64, v - v.floor());
        for (column, pixel) in line.chunks_exact_mut(4).enumerate() {
            let u = (column as f32 + 0.5) * source_width as f32 / width as f32 - 0.5;
            let (base_x, fraction_x) = (u.floor() as i64, u - u.floor());
            for channel in 0..3 {
                let mut value = 0.0;
                for dy in -1..=2i64 {
                    for dx in -1..=2i64 {
                        value += at(base_x + dx, base_y + dy, channel) * weight(dx as f32 - fraction_x) * weight(dy as f32 - fraction_y);
                    }
                }
                let soft = at(base_x, base_y, channel) * 0.25 + at(base_x + 1, base_y, channel) * 0.25 + at(base_x, base_y + 1, channel) * 0.25 + at(base_x + 1, base_y + 1, channel) * 0.25;
                pixel[channel] = (value + (value - soft) * sharpen).clamp(0.0, 255.0) as u8;
            }
            pixel[3] = 255;
        }
    });
}

pub fn render_at(project: &Project, frame: u32, time: f32, scale: f32, target: &mut Frame, images: &dyn Fn(&str) -> Option<Arc<Image>>) {
    compose(project, frame, time, scale, 1.0, target, images);
}

fn compose(project: &Project, frame: u32, time: f32, scale: f32, base: f32, target: &mut Frame, images: &dyn Fn(&str) -> Option<Arc<Image>>) {
    let scale = scale.clamp(0.05, 1.0);
    let width = ((project.width as f32 * scale) as usize).max(1);
    let height = ((project.height as f32 * scale) as usize).max(1);
    target.width = width;
    target.height = height;
    target.pixels.resize(width * height * 4, 255);
    let layers = layers_at(project, frame, time, scale, images);
    let background = project.background.map(|channel| channel as f32);
    target.pixels.par_chunks_mut(width * 4).enumerate().for_each(|(row, line)| {
        let py = row as f32 + 0.5;
        for (column, pixel) in line.chunks_exact_mut(4).enumerate() {
            let px = column as f32 + 0.5;
            let (mut color, mut covered) = (background, base);
            for layer in &layers {
                if let Some((source, alpha)) = draw(layer, px, py) {
                    let total = alpha + covered * (1.0 - alpha);
                    for index in 0..3 {
                        let mixed = if layer.blend == Blend::Normal { source[index] } else { source[index] + (blend(layer.blend, color[index], source[index]) - source[index]) * covered };
                        color[index] += (mixed - color[index]) * alpha / total;
                    }
                    covered = total;
                }
            }
            pixel[0] = color[0].clamp(0.0, 255.0) as u8;
            pixel[1] = color[1].clamp(0.0, 255.0) as u8;
            pixel[2] = color[2].clamp(0.0, 255.0) as u8;
            pixel[3] = (covered * 255.0 + 0.5) as u8;
        }
    });
}

pub fn mix_frames(out: &mut Frame, first: &Frame, second: &Frame, amount: f32) {
    out.width = first.width;
    out.height = first.height;
    out.pixels.resize(first.pixels.len(), 255);
    if second.pixels.len() != first.pixels.len() {
        out.pixels.copy_from_slice(&first.pixels);
        return;
    }
    let amount = (amount.clamp(0.0, 1.0) * 256.0) as u32;
    out.pixels.par_chunks_mut(MIX_BYTES).zip(first.pixels.par_chunks(MIX_BYTES)).zip(second.pixels.par_chunks(MIX_BYTES)).for_each(|((out, first), second)| {
        for ((pixel, from), to) in out.iter_mut().zip(first).zip(second) {
            *pixel = ((*from as u32 * (256 - amount) + *to as u32 * amount) >> 8) as u8;
        }
    });
}

fn shrink(image: &Image, factor: usize) -> Image {
    let (width, height) = (image.width.div_ceil(factor), image.height.div_ceil(factor));
    let mut pixels = vec![0u8; width * height * 4];
    pixels.par_chunks_exact_mut(width * 4).zip(image.pixels.par_chunks(image.width * 4 * factor)).for_each(|(out, rows)| {
        for (column, pixel) in out.chunks_exact_mut(4).enumerate() {
            let (mut color, mut alpha, mut count) = ([0u32; 3], 0u32, 0u32);
            for row in rows.chunks_exact(image.width * 4) {
                for source in row[column * factor * 4..((column + 1) * factor).min(image.width) * 4].chunks_exact(4) {
                    let weight = source[3] as u32;
                    for (total, value) in color.iter_mut().zip(source) {
                        *total += *value as u32 * weight;
                    }
                    alpha += weight;
                    count += 1;
                }
            }
            if alpha > 0 {
                for (value, total) in pixel.iter_mut().zip(color) {
                    *value = ((total + alpha / 2) / alpha) as u8;
                }
                pixel[3] = ((alpha + count / 2) / count) as u8;
            }
        }
    });
    Image { width, height, pixels }
}

fn smooth(mut layer: Resolved) -> Resolved {
    if let Some(image) = layer.image.as_ref().filter(|image| layer.pixelate <= 1.0 && image.pixels.len() == image.width * image.height * 4) {
        let across = image.width as f32 / (layer.half_w * 2.0).max(1.0);
        let down = image.height as f32 / (layer.half_h * 2.0).max(1.0);
        let factor = (across.min(down) + 0.01).clamp(1.0, LARGEST_SHRINK) as usize;
        if factor > 1 {
            layer.image = Some(Arc::new(shrink(image, factor)));
        }
    }
    layer
}

fn layers_at(project: &Project, frame: u32, time: f32, scale: f32, images: &dyn Fn(&str) -> Option<Arc<Image>>) -> Vec<Resolved> {
    let scale = scale.clamp(0.05, 1.0);
    let mut order: Vec<&Clip> = project.clips.iter().filter(|clip| wanted_frame(project, clip, frame)).collect();
    order.sort_by_key(|clip| clip.track);
    let moved: Vec<std::borrow::Cow<Clip>> = order.into_iter().map(|clip| clip.at_time(time, project.fps)).collect();
    let seconds = time / project.fps.max(1) as f32;
    moved
        .iter()
        .map(|clip| clip.as_ref())
        .filter_map(|clip| {
            if let Some(inner) = &clip.nested {
                let mut nested = Frame::default();
                compose(inner, clip.source_frame(frame as f64) as u32, clip.source_frame(time as f64) as f32, scale, 0.0, &mut nested, images);
                let image = Arc::new(Image { width: nested.width, height: nested.height, pixels: nested.pixels });
                return Some((clip, resolve(clip, time, project.fps, scale, Some(image))?));
            }
            if let Some(path) = &clip.lottie {
                let image = lottie::frame_image(path, clip.source_frame(time as f64) as f32, scale)?;
                return Some((clip, resolve(clip, time, project.fps, scale, Some(image))?));
            }
            let image = match (&clip.text, &clip.media) {
                (Some(text), _) if clip.typewriter => {
                    let length = text.chars().count();
                    let span = (clip.end - clip.start).max(1) as f32 * 0.7;
                    let shown = (((time - clip.start as f32) / span).clamp(0.0, 1.0) * length as f32).ceil() as usize;
                    let visible: String = text.chars().take(shown.max(1)).collect();
                    Some(clip_text(clip, &visible, seconds)?)
                }
                (Some(text), _) => Some(clip_text(clip, text, seconds)?),
                (None, Some(path)) => Some(images(&voidedit_core::media_key(path, clip.media_seconds_at(time, project.fps)))?),
                (None, None) => None,
            };
            let main = resolve(clip, time, project.fps, scale, image)?;
            Some((clip, main))
        })
        .map(|(clip, main)| (clip, smooth(main)))
        .flat_map(|(clip, main)| {
            let shadow = clip.effects.iter().find_map(|effect| match effect {
                Effect::DropShadow { x, y, opacity } => Some(Resolved {
                    image: main.image.clone(),
                    cos: main.cos,
                    sin: main.sin,
                    x: main.x + x.at(time) * scale,
                    y: main.y + y.at(time) * scale,
                    half_w: main.half_w,
                    half_h: main.half_h,
                    shape: main.shape,
                    color: [0.0; 3],
                    opacity: main.opacity * opacity.at(time).clamp(0.0, 100.0) / 100.0,
                    ops: vec![Op::Gain(0.0)],
                    vignette: 0.0,
                    pixelate: 0.0,
                    flip_x: main.flip_x,
                    flip_y: main.flip_y,
                    blend: Blend::Normal,
                    noise: 0.0,
                    seed: 0,
                    key: main.key,
                    mask: main.mask.clone(),
                    wipe_x: main.wipe_x,
                    wipe_y: main.wipe_y,
                    lut: None,
                    wave: main.wave,
                    space: main.space,
                    mirror: main.mirror,
                    warp: main.warp,
                }),
                _ => None,
            });
            shadow.into_iter().chain(std::iter::once(main))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn small() -> Project {
        Project { width: 16, height: 16, ..Project::default() }
    }

    fn first(project: &Project) -> [u8; 3] {
        let mut frame = Frame::default();
        render(project, 0, 1.0, &mut frame, &|_| None);
        [frame.pixels[0], frame.pixels[1], frame.pixels[2]]
    }

    #[test]
    fn final_render_blurs_every_sample_of_a_moving_clip() {
        let mut project = Project { width: 64, height: 16, ..Project::default() };
        let mut clip = project.new_clip(Shape::Solid, 0);
        clip.color = [255, 255, 255];
        clip.width = 8.0;
        clip.height = 16.0;
        clip.x = voidedit_core::Param::new(32.0);
        clip.animations = vec![voidedit_core::Animation::new(voidedit_core::AnimKind::SlideRight, voidedit_core::Trigger::Whole, voidedit_core::Curve::Linear, 0, 1, 8000.0)];
        clip.end = 400;
        project.clips.push(clip);
        project.motion_blur = voidedit_core::MotionBlur { enabled: true, samples: 16, shutter: 1.0 };
        let mut frame = Frame::default();
        render_final(&project, 0, 1.0, &mut frame, &|_| None);
        let partial = frame.pixels.chunks_exact(4).filter(|pixel| pixel[0] > 10 && pixel[0] < 245).count();
        assert!(partial > 16, "{partial}");
    }

    #[test]
    fn greenscreen_removes_the_key_and_keeps_the_subject_without_spill() {
        let pixels = vec![0, 255, 0, 255, 200, 40, 40, 255, 120, 180, 110, 255, 130, 240, 40, 255];
        let image = Image { width: 4, height: 1, pixels };
        let settings = KeySettings { color: [0, 255, 0], similarity: 0.28, smoothness: 0.1, spill: 1.0, choke: 0, feather: 0, matte: false };
        let result = greenscreen(&image, &settings);
        assert_eq!(result.pixels[3], 0);
        assert_eq!(&result.pixels[4..8], &[200, 40, 40, 255]);
        assert!(result.pixels[9] <= 116, "{:?}", &result.pixels[8..12]);
        let matte = greenscreen(&image, &KeySettings { matte: true, ..settings });
        assert_eq!((matte.pixels[0], matte.pixels[4]), (0, 255));
    }

    #[test]
    fn shrunk_pictures_show_the_average_and_not_single_pixels() {
        let mut project = small();
        let mut clip = project.new_media_clip("a", 0, Some((64, 64)), 1.0);
        clip.scale = voidedit_core::Param::new(25.0);
        project.clips.push(clip);
        let pixels = (0..64 * 64).flat_map(|index| if (index + index / 64) % 2 == 0 { [255, 255, 255, 255] } else { [0, 0, 0, 255] }).collect();
        let image = Arc::new(Image { width: 64, height: 64, pixels });
        let mut frame = Frame::default();
        render(&project, 0, 1.0, &mut frame, &|_| Some(image.clone()));
        assert!(frame.pixels.chunks_exact(4).all(|pixel| (126..=129).contains(&pixel[0])), "{:?}", &frame.pixels[..16]);
    }

    #[test]
    fn mixing_frames_blends_by_amount_and_survives_a_size_change() {
        let filled = |value: u8, width: usize| Frame { width, height: 1, pixels: vec![value; width * 4] };
        let mut out = Frame::default();
        mix_frames(&mut out, &filled(0, 4), &filled(200, 4), 0.5);
        assert_eq!((out.width, out.pixels[0]), (4, 100));
        mix_frames(&mut out, &filled(10, 2), &filled(200, 4), 0.5);
        assert_eq!((out.width, out.pixels.len(), out.pixels[0]), (2, 8, 10));
    }

    #[test]
    fn higher_track_wins() {
        let mut project = small();
        let mut bottom = project.new_clip(Shape::Solid, 0);
        bottom.track = 1;
        bottom.color = [10, 20, 30];
        let mut top = project.new_clip(Shape::Solid, 0);
        top.track = 2;
        top.color = [200, 100, 50];
        project.clips = vec![top, bottom];
        assert_eq!(first(&project), [200, 100, 50]);
    }

    #[test]
    fn out_of_range_clips_do_not_draw() {
        let mut project = small();
        let clip = project.new_clip(Shape::Solid, 5);
        project.clips.push(clip);
        assert_eq!(first(&project), [0, 0, 0]);
    }

    #[test]
    fn every_effect_runs_without_crashing() {
        for name in voidedit_core::EFFECT_NAMES {
            let mut project = small();
            let mut clip = project.new_media_clip("a", 0, Some((8, 8)), 1.0);
            clip.effects.push(Effect::create(name).unwrap());
            project.clips.push(clip);
            let image = Arc::new(Image { width: 8, height: 8, pixels: vec![120; 256] });
            render(&project, 0, 1.0, &mut Frame::default(), &|_| Some(image.clone()));
        }
    }

    #[test]
    fn cube_luts_parse_and_apply() {
        let text = "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
        let lut = Lut::parse(text).unwrap();
        assert_eq!(lut.apply([255.0, 0.0, 0.0]), [255.0, 0.0, 0.0]);
        assert_eq!(lut.apply([127.5, 63.75, 255.0]).map(|value| (value * 4.0).round() / 4.0), [127.5, 63.75, 255.0]);
        assert!(Lut::parse("LUT_3D_SIZE 2\n0 0 0").is_none());
    }

    #[test]
    fn flat_space_matches_no_space() {
        let space = Space { across: [1.0, 0.0, 0.0], down: [0.0, 1.0, 0.0], normal: [0.0, 0.0, 1.0], depth: 0.0, camera: 2000.0 };
        let (x, y) = project_local(&space, 30.0, -20.0).unwrap();
        assert!((x - 30.0).abs() < 0.01 && (y + 20.0).abs() < 0.01);
    }

    #[test]
    fn nested_clips_render() {
        let mut project = small();
        let mut clip = project.new_clip(Shape::Solid, 0);
        clip.color = [50, 60, 70];
        project.clips.push(clip);
        project.nest(0);
        assert_eq!(first(&project), [50, 60, 70]);
    }

    #[test]
    fn nested_clips_show_what_is_behind_them() {
        let mut project = small();
        let mut behind = project.new_clip(Shape::Solid, 0);
        (behind.track, behind.color) = (1, [10, 200, 30]);
        let mut half = project.new_clip(Shape::Solid, 0);
        (half.track, half.color) = (2, [210, 0, 30]);
        half.opacity = voidedit_core::Param::new(50.0);
        project.clips = vec![behind, half];
        let flat = first(&project);
        project.nest(1);
        let nested = first(&project);
        assert!(flat.iter().zip(nested).all(|(a, b)| a.abs_diff(b) <= 1), "{flat:?} {nested:?}");
        Arc::make_mut(project.clips[1].nested.as_mut().unwrap()).clips.clear();
        assert_eq!(first(&project), [10, 200, 30]);
    }

    #[test]
    fn nested_clips_play_at_their_own_speed() {
        let mut project = small();
        let mut clip = project.new_clip(Shape::Solid, 0);
        clip.x = voidedit_core::Param::new(8.0);
        clip.opacity.set_key(0, 0.0);
        clip.opacity.set_key(20, 100.0);
        clip.color = [200, 200, 200];
        project.clips.push(clip);
        project.nest(0);
        let shade = |project: &Project, at: u32| {
            let mut frame = Frame::default();
            render(project, at, 1.0, &mut frame, &|_| None);
            frame.pixels[0]
        };
        let normal = shade(&project, 10);
        project.clips[0].speed = 2.0;
        assert_eq!(shade(&project, 5), normal);
    }

    #[test]
    fn smaller_previews_blur_as_much_as_the_export() {
        let edge = |size: usize| {
            let mut project = Project { width: 64, height: 64, ..Project::default() };
            let mut clip = project.new_media_clip("a", 0, Some((64, 64)), 1.0);
            clip.effects.push(Effect::Blur { radius: voidedit_core::Param::new(8.0) });
            project.clips.push(clip);
            let pixels = (0..size * size).flat_map(|index| if index % size < size / 2 { [255, 255, 255, 255] } else { [0, 0, 0, 255] }).collect();
            let image = Arc::new(Image { width: size, height: size, pixels });
            let mut frame = Frame::default();
            render_final(&project, 0, 1.0, &mut frame, &|_| Some(image.clone()));
            frame.pixels[(32 * 64 + 26) * 4]
        };
        assert!(edge(64).abs_diff(edge(32)) < 16, "{} {}", edge(64), edge(32));
    }

    #[test]
    fn polygon_masks_feather_their_edge() {
        let square = voidedit_core::Mask { shape: MaskShape::Polygon, points: vec![[0.2, 0.2], [0.8, 0.2], [0.8, 0.8], [0.2, 0.8]], smooth: false, feather: 0.2, ..Default::default() };
        assert_eq!((mask_alpha(&square, 0.5, 0.5), mask_alpha(&square, 0.05, 0.5)), (1.0, 0.0));
        assert!((mask_alpha(&square, 0.2, 0.5) - 0.5).abs() < 0.01);
        let hard = voidedit_core::Mask { feather: 0.0, invert: true, ..square };
        assert_eq!((mask_alpha(&hard, 0.21, 0.5), mask_alpha(&hard, 0.19, 0.5)), (0.0, 1.0));
    }

    #[test]
    fn dilating_matches_a_full_search() {
        let (width, height, radius) = (23usize, 17usize, 5i64);
        let alpha: Vec<u8> = (0..width * height).map(|index| if (index * 7919) % 31 == 0 { (index % 255) as u8 + 1 } else { 0 }).collect();
        let result = dilate(&alpha, width, height, radius);
        for (index, value) in result.iter().enumerate() {
            let (px, py) = ((index % width) as i64, (index / width) as i64);
            let mut best = 0;
            for (other, amount) in alpha.iter().enumerate() {
                let (dx, dy) = ((other % width) as i64 - px, (other / width) as i64 - py);
                if dx * dx + dy * dy <= radius * radius {
                    best = best.max(*amount);
                }
            }
            assert_eq!(*value, best, "{px} {py}");
        }
    }

    #[test]
    fn enlarged_pictures_blend_between_pixels() {
        let image = Image { width: 2, height: 1, pixels: vec![0, 0, 0, 255, 200, 200, 200, 255] };
        assert_eq!(pick(&image, 0.5, 0.5, false).unwrap().0[0], 100.0);
        assert_eq!(pick(&image, 0.25, 0.5, false).unwrap().0[0], 0.0);
        assert_eq!(pick(&image, 0.5, 0.5, true).unwrap().0[0], 200.0);
        let faded = Image { width: 2, height: 1, pixels: vec![255, 0, 0, 255, 0, 255, 0, 0] };
        let (color, alpha) = pick(&faded, 0.5, 0.5, false).unwrap();
        assert_eq!((color, alpha), ([255.0, 0.0, 0.0], 0.5));
    }

    #[test]
    fn two_clips_of_one_file_ask_for_their_own_times() {
        let mut project = small();
        let mut left = project.new_media_clip("a", 0, Some((16, 16)), 1.0);
        left.track = 1;
        left.offset = 30;
        let mut right = project.new_media_clip("a", 0, Some((16, 16)), 1.0);
        right.track = 2;
        right.offset = 60;
        project.clips = vec![left, right];
        let asked = Mutex::new(Vec::new());
        render(&project, 0, 1.0, &mut Frame::default(), &|key| {
            if let Ok(mut list) = asked.lock() {
                list.push(key.to_string());
            }
            None
        });
        let list = asked.into_inner().unwrap();
        assert_eq!(list.len(), 2);
        assert_ne!(list[0], list[1]);
    }

    #[test]
    fn multiply_blend_darkens() {
        let mut project = small();
        let mut bottom = project.new_clip(Shape::Solid, 0);
        bottom.track = 1;
        bottom.color = [200, 200, 200];
        let mut top = project.new_clip(Shape::Solid, 0);
        top.track = 2;
        top.color = [100, 100, 100];
        top.blend = Blend::Multiply;
        project.clips = vec![bottom, top];
        assert!(first(&project)[0] < 100);
    }

    #[test]
    fn mask_hides_outside() {
        let mut project = small();
        let mut clip = project.new_clip(Shape::Solid, 0);
        clip.color = [255, 255, 255];
        clip.mask.shape = MaskShape::Ellipse;
        clip.mask.width = 0.2;
        clip.mask.height = 0.2;
        project.clips.push(clip);
        assert_eq!(first(&project), [0, 0, 0]);
    }

    #[test]
    fn chroma_key_removes_green() {
        let mut project = small();
        let mut clip = project.new_media_clip("a", 0, Some((16, 16)), 1.0);
        clip.effects.push(Effect::create("Chroma Key").unwrap());
        project.clips.push(clip);
        let image = Arc::new(Image { width: 1, height: 1, pixels: vec![0, 255, 0, 255] });
        let mut frame = Frame::default();
        render(&project, 0, 1.0, &mut frame, &|_| Some(image.clone()));
        assert_eq!(&frame.pixels[..3], &[0, 0, 0]);
    }

    #[test]
    fn invert_changes_shapes() {
        let mut project = small();
        let mut clip = project.new_clip(Shape::Solid, 0);
        clip.color = [255, 255, 255];
        clip.effects.push(Effect::Invert);
        project.clips.push(clip);
        assert_eq!(first(&project), [0, 0, 0]);
    }

    #[test]
    fn other_scripts_use_system_fonts_when_present() {
        if std::fs::metadata("C:/Windows/Fonts/msyh.ttc").is_err() {
            return;
        }
        for text in ["\u{4f60}\u{597d}", "\u{d55c}\u{ae00}", "\u{0645}\u{0631}\u{062d}\u{0628}\u{0627}", "\u{0928}\u{092e}\u{0938}\u{094d}\u{0924}\u{0947}"] {
            let image = text_image(text, 40.0, [255, 255, 255], 0.0, false).unwrap();
            assert!(image.pixels.chunks_exact(4).filter(|pixel| pixel[3] > 200).count() > 20, "{text}");
        }
    }

    #[test]
    fn text_draws_pixels() {
        let image = text_image("Hi", 40.0, [255, 255, 255], 2.0, true).unwrap();
        assert!(image.pixels.chunks_exact(4).any(|pixel| pixel[3] > 200));
    }

    #[test]
    fn zero_size_shapes_do_not_crash() {
        let mut project = small();
        let mut clip = project.new_clip(Shape::Ellipse, 0);
        clip.width = 0.0;
        project.clips.push(clip);
        first(&project);
    }
}
