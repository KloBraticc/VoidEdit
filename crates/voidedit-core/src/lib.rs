pub mod animation;
pub mod expression;

pub use animation::{AnimKind, Animation, Curve, Trigger};

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TextStyle {
    pub font: String,
    pub outline_color: [u8; 3],
    pub background_color: [u8; 3],
    pub gradient: Option<[u8; 3]>,
    pub spacing: f32,
    pub line_height: f32,
    pub align: u8,
    pub bold: f32,
    pub slant: f32,
    pub glow: f32,
    pub glow_color: [u8; 3],
    pub wave: f32,
    pub wave_speed: f32,
    pub uppercase: bool,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self { font: String::new(), outline_color: [0, 0, 0], background_color: [0, 0, 0], gradient: None, spacing: 0.0, line_height: 1.0, align: 1, bold: 0.0, slant: 0.0, glow: 0.0, glow_color: [150, 100, 235], wave: 0.0, wave_speed: 6.0, uppercase: false }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MotionBlur {
    pub enabled: bool,
    pub samples: u32,
    pub shutter: f32,
}

impl Default for MotionBlur {
    fn default() -> Self {
        Self { enabled: false, samples: 8, shutter: 1.0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Ease {
    Linear,
    Smooth,
    Hold,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Key {
    pub frame: u32,
    pub value: f32,
    pub ease: Ease,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Param {
    pub base: f32,
    pub keys: Vec<Key>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
}

impl Param {
    pub fn new(base: f32) -> Self {
        Self { base, keys: Vec::new(), expression: None }
    }

    pub fn at(&self, frame: f32) -> f32 {
        self.at_rate(frame, DEFAULT_FPS)
    }

    pub fn at_rate(&self, frame: f32, fps: u32) -> f32 {
        let value = self.keyed(frame);
        match &self.expression {
            Some(text) => expression::evaluate(text, value, frame, fps).unwrap_or(value),
            None => value,
        }
    }

    pub fn moves(&self) -> bool {
        !self.keys.is_empty() || self.expression.is_some()
    }

    fn remap(&mut self, frame: impl Fn(u32) -> u32) {
        for key in &mut self.keys {
            key.frame = frame(key.frame);
        }
        self.tidy();
    }

    fn rescale(&mut self, value: impl Fn(f32) -> f32) {
        self.base = value(self.base);
        for key in &mut self.keys {
            key.value = value(key.value);
        }
    }

    fn tidy(&mut self) {
        self.keys.sort_by_key(|key| key.frame);
        self.keys.reverse();
        self.keys.dedup_by_key(|key| key.frame);
        self.keys.reverse();
    }

    pub fn keyed(&self, frame: f32) -> f32 {
        let (Some(first), Some(last)) = (self.keys.first(), self.keys.last()) else {
            return self.base;
        };
        if frame <= first.frame as f32 {
            return first.value;
        }
        if frame >= last.frame as f32 {
            return last.value;
        }
        let next = self.keys.partition_point(|key| key.frame as f32 <= frame);
        let (a, b) = (self.keys[next - 1], self.keys[next]);
        let t = (frame - a.frame as f32) / (b.frame - a.frame) as f32;
        let t = match a.ease {
            Ease::Linear => t,
            Ease::Smooth => t * t * (3.0 - 2.0 * t),
            Ease::Hold => 0.0,
        };
        a.value + (b.value - a.value) * t
    }

    pub fn has_key(&self, frame: u32) -> bool {
        self.keys.binary_search_by_key(&frame, |key| key.frame).is_ok()
    }

    pub fn set(&mut self, frame: u32, value: f32) {
        if self.keys.is_empty() {
            self.base = value;
            return;
        }
        self.set_key(frame, value);
    }

    pub fn set_key(&mut self, frame: u32, value: f32) {
        match self.keys.binary_search_by_key(&frame, |key| key.frame) {
            Ok(index) => self.keys[index].value = value,
            Err(index) => self.keys.insert(index, Key { frame, value, ease: Ease::Smooth }),
        }
    }

    pub fn toggle_key(&mut self, frame: u32) {
        match self.keys.binary_search_by_key(&frame, |key| key.frame) {
            Ok(index) => {
                self.base = self.keys[index].value;
                self.keys.remove(index);
            }
            Err(_) => self.set_key(frame, self.keyed(frame as f32)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Shape {
    Solid,
    Rectangle,
    Ellipse,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Effect {
    Brightness { amount: Param },
    Tint { amount: Param, color: [u8; 3] },
    Invert,
    Grayscale,
    Sepia,
    Contrast { amount: Param },
    Saturation { amount: Param },
    Exposure { amount: Param },
    Temperature { amount: Param },
    Posterize { levels: Param },
    Vignette { amount: Param },
    Pixelate { size: Param },
    Blur { radius: Param },
    FlipHorizontal,
    FlipVertical,
    Solarize { level: Param },
    Vibrance { amount: Param },
    Duotone { dark: [u8; 3], light: [u8; 3] },
    Library { id: String, name: String, values: std::collections::BTreeMap<String, LibValue> },
    Mirror,
    MotionBlur { length: Param },
    ZoomBlur { amount: Param },
    Ripple { amount: Param, frequency: Param },
    Tile { count: Param },
    Letterbox { amount: Param },
    GradientOverlay { top: [u8; 3], bottom: [u8; 3], amount: Param },
    Border { size: Param, color: [u8; 3] },
    Sketch,
    Emboss,
    ChromaticAberration { amount: Param },
    Scanlines { strength: Param, spacing: Param },
    Swirl { angle: Param },
    Kaleidoscope { segments: Param },
    Fisheye { amount: Param },
    ChannelSwap,
    HueShift { degrees: Param },
    Gamma { amount: Param },
    Levels { black: Param, white: Param },
    ColorBalance { red: Param, green: Param, blue: Param },
    Threshold { level: Param },
    Noise { amount: Param },
    ChromaKey { color: [u8; 3], tolerance: Param, softness: Param },
    Greenscreen { color: [u8; 3], similarity: Param, smoothness: Param, spill: Param, choke: Param, feather: Param, matte: bool },
    ColorWheels { lift: [f32; 3], gamma: [f32; 3], gain: [f32; 3] },
    Curves { shadows: Param, midtones: Param, highlights: Param },
    Lut { path: String },
    Sharpen { amount: Param },
    Glow { amount: Param },
    EdgeDetect,
    DropShadow { x: Param, y: Param, opacity: Param },
    Wave { amplitude: Param, frequency: Param },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum LibValue {
    Number(Param),
    Point(Param, Param),
    Color([f32; 4]),
    Check(bool),
    Choice(u32),
}

pub struct RgbaImage {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Blend {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Add,
    Darken,
    Lighten,
    Difference,
    SoftLight,
}

pub const LOOKS: [&str; 13] = ["Cinematic", "Vintage", "Black and White", "Warm", "Cool", "Vivid", "Faded", "Noir", "Night Vision", "Bleach Bypass", "Cross Process", "Retro TV", "Sunset"];

pub fn look(name: &str) -> Vec<Effect> {
    let p = Param::new;
    match name {
        "Cinematic" => vec![Effect::Contrast { amount: p(15.0) }, Effect::Saturation { amount: p(-10.0) }, Effect::Temperature { amount: p(-8.0) }, Effect::Vignette { amount: p(35.0) }],
        "Vintage" => vec![Effect::Sepia, Effect::Contrast { amount: p(-10.0) }, Effect::Noise { amount: p(6.0) }, Effect::Vignette { amount: p(40.0) }],
        "Black and White" => vec![Effect::Grayscale, Effect::Contrast { amount: p(15.0) }],
        "Warm" => vec![Effect::Temperature { amount: p(25.0) }, Effect::Saturation { amount: p(10.0) }],
        "Cool" => vec![Effect::Temperature { amount: p(-25.0) }, Effect::Saturation { amount: p(5.0) }],
        "Vivid" => vec![Effect::Vibrance { amount: p(50.0) }, Effect::Contrast { amount: p(10.0) }],
        "Faded" => vec![Effect::Levels { black: p(-30.0), white: p(255.0) }, Effect::Saturation { amount: p(-25.0) }],
        "Night Vision" => vec![Effect::Grayscale, Effect::Tint { amount: p(70.0), color: [40, 255, 90] }, Effect::Noise { amount: p(12.0) }, Effect::Vignette { amount: p(70.0) }],
        "Bleach Bypass" => vec![Effect::Saturation { amount: p(-55.0) }, Effect::Contrast { amount: p(35.0) }],
        "Cross Process" => vec![Effect::ColorBalance { red: p(10.0), green: p(5.0), blue: p(-15.0) }, Effect::Contrast { amount: p(20.0) }, Effect::Saturation { amount: p(15.0) }],
        "Retro TV" => vec![Effect::Scanlines { strength: p(30.0), spacing: p(3.0) }, Effect::ChromaticAberration { amount: p(3.0) }, Effect::Noise { amount: p(8.0) }, Effect::Vignette { amount: p(45.0) }],
        "Sunset" => vec![Effect::GradientOverlay { top: [255, 110, 60], bottom: [120, 40, 150], amount: p(25.0) }, Effect::Saturation { amount: p(15.0) }],
        "Noir" => vec![Effect::Grayscale, Effect::Contrast { amount: p(45.0) }, Effect::Vignette { amount: p(60.0) }, Effect::Noise { amount: p(5.0) }],
        _ => Vec::new(),
    }
}

pub const BLENDS: [Blend; 9] = [Blend::Normal, Blend::Multiply, Blend::Screen, Blend::Overlay, Blend::Add, Blend::Darken, Blend::Lighten, Blend::Difference, Blend::SoftLight];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Transition {
    #[default]
    Fade,
    WipeRight,
    WipeDown,
    SlideLeft,
    SlideUp,
    Zoom,
}

pub const TRANSITIONS: [Transition; 6] = [Transition::Fade, Transition::WipeRight, Transition::WipeDown, Transition::SlideLeft, Transition::SlideUp, Transition::Zoom];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MaskShape {
    #[default]
    None,
    Rectangle,
    Ellipse,
    Polygon,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Mask {
    pub shape: MaskShape,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub feather: f32,
    pub invert: bool,
    pub points: Vec<[f32; 2]>,
    pub smooth: bool,
}

impl Default for Mask {
    fn default() -> Self {
        Self { shape: MaskShape::None, x: 0.5, y: 0.5, width: 0.6, height: 0.6, feather: 0.05, invert: false, points: Vec::new(), smooth: true }
    }
}

pub const EFFECT_NAMES: [&str; 50] = [
    "Greenscreen",
    "Motion Blur", "Zoom Blur", "Ripple", "Tile",
    "Letterbox", "Gradient Overlay", "Border", "Sketch",
    "Emboss", "Chromatic Aberration", "Scanlines", "Swirl", "Kaleidoscope", "Fisheye", "Channel Swap",
    "Solarize", "Vibrance", "Duotone", "Mirror",
    "Color Wheels", "Curves", "LUT", "Sharpen", "Glow", "Edge Detect", "Drop Shadow", "Wave",
    "Hue Shift", "Gamma", "Levels", "Color Balance", "Threshold", "Noise", "Chroma Key",
    "Brightness", "Tint", "Invert", "Grayscale", "Sepia", "Contrast", "Saturation", "Exposure", "Temperature", "Posterize", "Vignette", "Pixelate", "Blur", "Flip Horizontal", "Flip Vertical",
];

macro_rules! effect_params {
    ($effect:expr, $values:ident) => {
        match $effect {
            Effect::Brightness { amount } | Effect::Tint { amount, .. } | Effect::Contrast { amount } | Effect::Saturation { amount } | Effect::Exposure { amount } | Effect::Temperature { amount } => vec![amount],
            Effect::Vignette { amount } | Effect::Vibrance { amount } | Effect::ZoomBlur { amount } | Effect::Letterbox { amount } | Effect::GradientOverlay { amount, .. } | Effect::ChromaticAberration { amount } => vec![amount],
            Effect::Fisheye { amount } | Effect::Gamma { amount } | Effect::Noise { amount } | Effect::Sharpen { amount } | Effect::Glow { amount } => vec![amount],
            Effect::Posterize { levels } => vec![levels],
            Effect::Pixelate { size } | Effect::Border { size, .. } => vec![size],
            Effect::Blur { radius } => vec![radius],
            Effect::Solarize { level } | Effect::Threshold { level } => vec![level],
            Effect::MotionBlur { length } => vec![length],
            Effect::Ripple { amount, frequency } => vec![amount, frequency],
            Effect::Tile { count } => vec![count],
            Effect::Scanlines { strength, spacing } => vec![strength, spacing],
            Effect::Swirl { angle } => vec![angle],
            Effect::Kaleidoscope { segments } => vec![segments],
            Effect::HueShift { degrees } => vec![degrees],
            Effect::Levels { black, white } => vec![black, white],
            Effect::ColorBalance { red, green, blue } => vec![red, green, blue],
            Effect::ChromaKey { tolerance, softness, .. } => vec![tolerance, softness],
            Effect::Greenscreen { similarity, smoothness, spill, choke, feather, .. } => vec![similarity, smoothness, spill, choke, feather],
            Effect::Curves { shadows, midtones, highlights } => vec![shadows, midtones, highlights],
            Effect::DropShadow { x, y, opacity } => vec![x, y, opacity],
            Effect::Wave { amplitude, frequency } => vec![amplitude, frequency],
            Effect::Library { values, .. } => values
                .$values()
                .flat_map(|value| match value {
                    LibValue::Number(number) => vec![number],
                    LibValue::Point(x, y) => vec![x, y],
                    LibValue::Color(_) | LibValue::Check(_) | LibValue::Choice(_) => Vec::new(),
                })
                .collect(),
            Effect::Invert | Effect::Grayscale | Effect::Sepia | Effect::FlipHorizontal | Effect::FlipVertical | Effect::Duotone { .. } | Effect::Mirror | Effect::Sketch | Effect::Emboss | Effect::ChannelSwap | Effect::ColorWheels { .. } | Effect::Lut { .. } | Effect::EdgeDetect => Vec::new(),
        }
    };
}

impl Effect {
    pub fn params(&self) -> Vec<&Param> {
        effect_params!(self, values)
    }

    pub fn params_mut(&mut self) -> Vec<&mut Param> {
        effect_params!(self, values_mut)
    }

    pub fn create(name: &str) -> Option<Effect> {
        Some(match name {
            "Brightness" => Effect::Brightness { amount: Param::new(0.0) },
            "Tint" => Effect::Tint { amount: Param::new(50.0), color: [255, 180, 90] },
            "Invert" => Effect::Invert,
            "Grayscale" => Effect::Grayscale,
            "Sepia" => Effect::Sepia,
            "Contrast" => Effect::Contrast { amount: Param::new(0.0) },
            "Saturation" => Effect::Saturation { amount: Param::new(0.0) },
            "Exposure" => Effect::Exposure { amount: Param::new(0.0) },
            "Temperature" => Effect::Temperature { amount: Param::new(0.0) },
            "Posterize" => Effect::Posterize { levels: Param::new(6.0) },
            "Vignette" => Effect::Vignette { amount: Param::new(50.0) },
            "Pixelate" => Effect::Pixelate { size: Param::new(16.0) },
            "Blur" => Effect::Blur { radius: Param::new(8.0) },
            "Flip Horizontal" => Effect::FlipHorizontal,
            "Flip Vertical" => Effect::FlipVertical,
            "Color Wheels" => Effect::ColorWheels { lift: [0.0; 3], gamma: [1.0; 3], gain: [1.0; 3] },
            "Curves" => Effect::Curves { shadows: Param::new(0.0), midtones: Param::new(0.0), highlights: Param::new(0.0) },
            "LUT" => Effect::Lut { path: String::new() },
            "Sharpen" => Effect::Sharpen { amount: Param::new(50.0) },
            "Glow" => Effect::Glow { amount: Param::new(40.0) },
            "Edge Detect" => Effect::EdgeDetect,
            "Drop Shadow" => Effect::DropShadow { x: Param::new(12.0), y: Param::new(12.0), opacity: Param::new(60.0) },
            "Wave" => Effect::Wave { amplitude: Param::new(10.0), frequency: Param::new(8.0) },
            "Solarize" => Effect::Solarize { level: Param::new(128.0) },
            "Vibrance" => Effect::Vibrance { amount: Param::new(30.0) },
            "Duotone" => Effect::Duotone { dark: [30, 10, 80], light: [255, 220, 120] },
            "Mirror" => Effect::Mirror,
            "Emboss" => Effect::Emboss,
            "Motion Blur" => Effect::MotionBlur { length: Param::new(16.0) },
            "Zoom Blur" => Effect::ZoomBlur { amount: Param::new(15.0) },
            "Ripple" => Effect::Ripple { amount: Param::new(3.0), frequency: Param::new(30.0) },
            "Tile" => Effect::Tile { count: Param::new(3.0) },
            "Letterbox" => Effect::Letterbox { amount: Param::new(12.0) },
            "Gradient Overlay" => Effect::GradientOverlay { top: [255, 80, 120], bottom: [40, 80, 255], amount: Param::new(40.0) },
            "Border" => Effect::Border { size: Param::new(20.0), color: [255, 255, 255] },
            "Sketch" => Effect::Sketch,
            "Chromatic Aberration" => Effect::ChromaticAberration { amount: Param::new(6.0) },
            "Scanlines" => Effect::Scanlines { strength: Param::new(40.0), spacing: Param::new(4.0) },
            "Swirl" => Effect::Swirl { angle: Param::new(90.0) },
            "Kaleidoscope" => Effect::Kaleidoscope { segments: Param::new(6.0) },
            "Fisheye" => Effect::Fisheye { amount: Param::new(50.0) },
            "Channel Swap" => Effect::ChannelSwap,
            "Hue Shift" => Effect::HueShift { degrees: Param::new(0.0) },
            "Gamma" => Effect::Gamma { amount: Param::new(1.0) },
            "Levels" => Effect::Levels { black: Param::new(0.0), white: Param::new(255.0) },
            "Color Balance" => Effect::ColorBalance { red: Param::new(0.0), green: Param::new(0.0), blue: Param::new(0.0) },
            "Threshold" => Effect::Threshold { level: Param::new(128.0) },
            "Noise" => Effect::Noise { amount: Param::new(10.0) },
            "Greenscreen" => Effect::Greenscreen { color: [0, 255, 0], similarity: Param::new(28.0), smoothness: Param::new(10.0), spill: Param::new(70.0), choke: Param::new(0.0), feather: Param::new(0.0), matte: false },
            "Chroma Key" => Effect::ChromaKey { color: [0, 255, 0], tolerance: Param::new(30.0), softness: Param::new(10.0) },
            _ => return None,
        })
    }

    pub fn name(&self) -> &str {
        match self {
            Effect::Library { name, .. } => name,
            Effect::Brightness { .. } => "Brightness",
            Effect::Tint { .. } => "Tint",
            Effect::Invert => "Invert",
            Effect::Grayscale => "Grayscale",
            Effect::Sepia => "Sepia",
            Effect::Contrast { .. } => "Contrast",
            Effect::Saturation { .. } => "Saturation",
            Effect::Exposure { .. } => "Exposure",
            Effect::Temperature { .. } => "Temperature",
            Effect::Posterize { .. } => "Posterize",
            Effect::Vignette { .. } => "Vignette",
            Effect::Pixelate { .. } => "Pixelate",
            Effect::Blur { .. } => "Blur",
            Effect::FlipHorizontal => "Flip Horizontal",
            Effect::FlipVertical => "Flip Vertical",
            Effect::ColorWheels { .. } => "Color Wheels",
            Effect::Curves { .. } => "Curves",
            Effect::Lut { .. } => "LUT",
            Effect::Sharpen { .. } => "Sharpen",
            Effect::Glow { .. } => "Glow",
            Effect::EdgeDetect => "Edge Detect",
            Effect::DropShadow { .. } => "Drop Shadow",
            Effect::Wave { .. } => "Wave",
            Effect::Solarize { .. } => "Solarize",
            Effect::Vibrance { .. } => "Vibrance",
            Effect::Duotone { .. } => "Duotone",
            Effect::Mirror => "Mirror",
            Effect::Emboss => "Emboss",
            Effect::MotionBlur { .. } => "Motion Blur",
            Effect::ZoomBlur { .. } => "Zoom Blur",
            Effect::Ripple { .. } => "Ripple",
            Effect::Tile { .. } => "Tile",
            Effect::Letterbox { .. } => "Letterbox",
            Effect::GradientOverlay { .. } => "Gradient Overlay",
            Effect::Border { .. } => "Border",
            Effect::Sketch => "Sketch",
            Effect::ChromaticAberration { .. } => "Chromatic Aberration",
            Effect::Scanlines { .. } => "Scanlines",
            Effect::Swirl { .. } => "Swirl",
            Effect::Kaleidoscope { .. } => "Kaleidoscope",
            Effect::Fisheye { .. } => "Fisheye",
            Effect::ChannelSwap => "Channel Swap",
            Effect::HueShift { .. } => "Hue Shift",
            Effect::Gamma { .. } => "Gamma",
            Effect::Levels { .. } => "Levels",
            Effect::ColorBalance { .. } => "Color Balance",
            Effect::Threshold { .. } => "Threshold",
            Effect::Noise { .. } => "Noise",
            Effect::ChromaKey { .. } => "Chroma Key",
            Effect::Greenscreen { .. } => "Greenscreen",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimeLine {
    pub rate: f64,
    pub shift: f64,
}

impl TimeLine {
    pub fn at(&self, seconds: f64) -> f64 {
        seconds * self.rate + self.shift
    }

    pub fn inverse(&self, seconds: f64) -> f64 {
        (seconds - self.shift) / self.rate
    }

    pub fn after(&self, outer: &TimeLine) -> TimeLine {
        TimeLine { rate: self.rate * outer.rate, shift: self.at(outer.shift) }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Clip {
    pub name: String,
    pub track: usize,
    pub media: Option<String>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub offset: u32,
    pub shape: Shape,
    pub color: [u8; 3],
    pub start: u32,
    pub end: u32,
    pub width: f32,
    pub height: f32,
    pub x: Param,
    pub y: Param,
    pub scale: Param,
    pub rotation: Param,
    pub opacity: Param,
    pub effects: Vec<Effect>,
    pub visible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default = "default_text_size")]
    pub text_size: f32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub fade_in: u32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub fade_out: u32,
    #[serde(default = "default_volume")]
    pub volume: Param,
    #[serde(default = "default_speed")]
    pub speed: f32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub reverse: bool,
    #[serde(default, skip_serializing_if = "is_default")]
    pub blend: Blend,
    #[serde(default, skip_serializing_if = "is_default")]
    pub transition_in: Transition,
    #[serde(default, skip_serializing_if = "is_default")]
    pub transition_out: Transition,
    #[serde(default, skip_serializing_if = "is_default")]
    pub mask: Mask,
    #[serde(default, skip_serializing_if = "is_default")]
    pub text_stroke: f32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub text_background: bool,
    #[serde(default, skip_serializing_if = "is_default")]
    pub typewriter: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nested: Option<Arc<Project>>,
    #[serde(default = "default_zero")]
    pub rotation_x: Param,
    #[serde(default = "default_zero")]
    pub rotation_y: Param,
    #[serde(default = "default_zero")]
    pub depth: Param,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lottie: Option<String>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub animations: Vec<Animation>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub text_style: TextStyle,
    #[serde(default, skip_serializing_if = "is_default")]
    pub audio_fx: Vec<voidedit_audio::Effect>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub spatial: voidedit_audio::Spatial,
    #[serde(default, skip_serializing_if = "is_default")]
    pub muted: bool,
    #[serde(default, skip_serializing_if = "is_default")]
    pub pan: f32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub bass: f32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub treble: f32,
}

fn default_zero() -> Param {
    Param::new(0.0)
}

fn default_text_size() -> f32 {
    96.0
}

fn default_volume() -> Param {
    Param::new(100.0)
}

fn default_speed() -> f32 {
    1.0
}

impl Clip {
    pub fn fade(&self, frame: f32) -> f32 {
        let (entering, leaving) = self.progress(frame);
        let mut value = 1.0f32;
        if self.transition_in == Transition::Fade {
            value = value.min(entering);
        }
        if self.transition_out == Transition::Fade {
            value = value.min(leaving);
        }
        value
    }

    pub fn progress(&self, frame: f32) -> (f32, f32) {
        let entering = if self.fade_in > 0 { (frame - self.start as f32) / self.fade_in as f32 } else { 1.0 };
        let leaving = if self.fade_out > 0 { (self.end as f32 - frame) / self.fade_out as f32 } else { 1.0 };
        (entering.clamp(0.0, 1.0), leaving.clamp(0.0, 1.0))
    }

    pub fn length(&self) -> u32 {
        self.end.saturating_sub(self.start)
    }

    pub fn source_frame(&self, time: f64) -> f64 {
        let elapsed = (time - self.start as f64).max(0.0);
        let position = if self.reverse { (self.length() as f64 - 1.0 - elapsed).max(0.0) } else { elapsed };
        position * self.speed.max(MIN_SPEED) as f64 + self.offset as f64
    }

    pub fn source_line(&self, fps: u32) -> TimeLine {
        let fps = fps.max(1) as f64;
        let speed = self.speed.max(MIN_SPEED) as f64;
        let offset = self.offset as f64 / fps;
        if self.reverse { TimeLine { rate: -speed, shift: offset + self.end as f64 / fps * speed } } else { TimeLine { rate: speed, shift: offset - self.start as f64 / fps * speed } }
    }

    pub fn media_seconds(&self, frame: u32, fps: u32) -> f64 {
        self.source_frame(frame as f64) / fps.max(1) as f64
    }

    pub fn media_seconds_at(&self, time: f32, fps: u32) -> f64 {
        self.source_frame(time as f64) / fps.max(1) as f64
    }

    pub fn placement(&self) -> [&Param; 8] {
        [&self.x, &self.y, &self.scale, &self.rotation, &self.rotation_x, &self.rotation_y, &self.depth, &self.opacity]
    }

    pub fn params(&self) -> Vec<&Param> {
        let mut params = self.placement().to_vec();
        params.push(&self.volume);
        params.extend(self.effects.iter().flat_map(Effect::params));
        params
    }

    pub fn params_mut(&mut self) -> Vec<&mut Param> {
        let mut params = vec![&mut self.x, &mut self.y, &mut self.scale, &mut self.rotation, &mut self.rotation_x, &mut self.rotation_y, &mut self.depth, &mut self.opacity, &mut self.volume];
        params.extend(self.effects.iter_mut().flat_map(Effect::params_mut));
        params
    }

    pub fn move_to(&mut self, start: u32) {
        let shift = start as i64 - self.start as i64;
        if shift == 0 {
            return;
        }
        let moved = |frame: u32| (frame as i64 + shift).clamp(0, u32::MAX as i64 - 1) as u32;
        self.end = moved(self.end).max(start + 1);
        self.start = start;
        for param in self.params_mut() {
            param.remap(moved);
        }
    }

    pub fn trim_start(&mut self, start: u32) {
        let start = start.min(self.end.saturating_sub(1));
        let speed = self.speed.max(MIN_SPEED) as f64;
        if self.reverse {
            self.start = start;
            return;
        }
        let earliest = self.start as f64 - self.offset as f64 / speed;
        let start = if self.media.is_some() || self.nested.is_some() || self.lottie.is_some() { start.max(earliest.ceil().max(0.0) as u32) } else { start };
        self.offset = (self.offset as f64 + (start as f64 - self.start as f64) * speed).round().max(0.0) as u32;
        self.start = start;
    }

    pub fn trim_end(&mut self, end: u32) {
        let mut end = end.max(self.start + 1);
        if self.reverse {
            let speed = self.speed.max(MIN_SPEED) as f64;
            end = end.min((self.end as f64 + self.offset as f64 / speed).floor() as u32).max(self.start + 1);
            self.offset = (self.offset as f64 + (self.end as f64 - end as f64) * speed).round().max(0.0) as u32;
        }
        self.end = end;
    }

    fn cut(&mut self, frame: u32) -> Clip {
        let mut right = self.clone();
        self.trim_end(frame);
        self.fade_out = 0;
        self.transition_out = Transition::Fade;
        self.animations.retain(|animation| animation.trigger != Trigger::Out);
        right.trim_start(frame);
        right.fade_in = 0;
        right.transition_in = Transition::Fade;
        right.animations.retain(|animation| animation.trigger != Trigger::In);
        right
    }

    pub fn at_time(&self, time: f32, fps: u32) -> Cow<'_, Clip> {
        let expressive = self.params().iter().any(|param| param.expression.is_some());
        if !expressive && self.animations.is_empty() {
            return Cow::Borrowed(self);
        }
        let mut clip = self.clone();
        if expressive {
            for param in clip.params_mut().into_iter().filter(|param| param.expression.is_some()) {
                *param = Param::new(param.at_rate(time, fps));
            }
        }
        if clip.animations.is_empty() { Cow::Owned(clip) } else { Cow::Owned(clip.animated(time)) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum TrackKind {
    Video,
    Audio,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub name: String,
    pub kind: TrackKind,
    #[serde(default)]
    pub muted: bool,
    #[serde(default)]
    pub locked: bool,
    #[serde(default = "default_track_volume")]
    pub volume: f32,
    #[serde(default)]
    pub pan: f32,
}

fn default_track_volume() -> f32 {
    100.0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub duration: u32,
    pub background: [u8; 3],
    pub tracks: Vec<Track>,
    pub clips: Vec<Clip>,
    pub media: Vec<String>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub markers: Vec<u32>,
    #[serde(default = "default_track_volume")]
    pub master_volume: f32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub motion_blur: MotionBlur,
    #[serde(default, skip_serializing_if = "is_default")]
    pub master_fx: Vec<voidedit_audio::Effect>,
}

impl Default for Project {
    fn default() -> Self {
        Self {
            master_volume: 100.0,
            motion_blur: MotionBlur::default(),
            master_fx: Vec::new(),
            width: 1920,
            height: 1080,
            fps: 30,
            duration: 1800,
            background: [0, 0, 0],
            tracks: vec![
                Track::new("Audio 1", TrackKind::Audio),
                Track::new("Video 1", TrackKind::Video),
                Track::new("Video 2", TrackKind::Video),
                Track::new("Video 3", TrackKind::Video),
            ],
            clips: Vec::new(),
            media: Vec::new(),
            markers: Vec::new(),
        }
    }
}

impl Track {
    pub fn new(name: &str, kind: TrackKind) -> Self {
        Self { name: name.into(), kind, muted: false, locked: false, volume: 100.0, pan: 0.0 }
    }
}

impl Project {
    pub fn new_text(&self, start: u32) -> Clip {
        let mut clip = self.new_clip(Shape::Rectangle, start);
        clip.name = "Text".into();
        clip.text = Some("Your text".into());
        clip.color = [255, 255, 255];
        clip
    }

    fn nesting(&self) -> u32 {
        self.clips.iter().filter_map(|clip| clip.nested.as_ref()).map(|inner| inner.nesting() + 1).max().unwrap_or(0)
    }

    pub fn nest(&mut self, index: usize) -> bool {
        let Some(clip) = self.clips.get(index) else { return false };
        if clip.nested.as_ref().is_some_and(|inner| inner.nesting() + 2 > MAX_NESTING) {
            return false;
        }
        let mut inner_clip = self.clips.remove(index);
        let (start, end) = (inner_clip.start, inner_clip.end);
        let track = inner_clip.track;
        inner_clip.move_to(0);
        let mut inner = Project { width: self.width, height: self.height, fps: self.fps, duration: end - start + 1, background: [0, 0, 0], media: Vec::new(), markers: Vec::new(), ..Project::default() };
        inner_clip.track = inner.track_of(self.tracks.get(track).map_or(TrackKind::Video, |track| track.kind));
        inner.clips.push(inner_clip);
        let mut outer = self.new_clip(Shape::Solid, start);
        outer.name = "Nested".into();
        outer.end = end;
        outer.track = track;
        outer.nested = Some(Arc::new(inner));
        self.clips.push(outer);
        true
    }

    pub fn used_media(&self) -> BTreeSet<String> {
        let mut used: BTreeSet<String> = self.media.iter().cloned().collect();
        for clip in &self.clips {
            used.extend(clip.media.clone());
            if let Some(inner) = &clip.nested {
                used.extend(inner.used_media());
            }
        }
        used
    }

    pub fn has_movement(&self) -> bool {
        self.clips.iter().any(|clip| {
            let keyed = clip.placement().iter().any(|param| param.moves()) || clip.effects.iter().flat_map(Effect::params).any(Param::moves);
            keyed || clip.fade_in > 0 || clip.fade_out > 0 || !clip.animations.is_empty() || clip.nested.is_some() || clip.lottie.is_some() || clip.typewriter || clip.text_style.wave != 0.0
        })
    }

    pub fn has_motion(&self) -> bool {
        self.has_movement() || self.clips.iter().any(|clip| !clip.effects.is_empty())
    }

    pub fn set_fps(&mut self, fps: u32) {
        let fps = fps.clamp(1, 240);
        if fps == self.fps || self.fps == 0 {
            self.fps = fps;
            return;
        }
        let ratio = fps as f64 / self.fps as f64;
        let scaled = |frame: u32| (frame as f64 * ratio).round() as u32;
        self.duration = scaled(self.duration).max(1);
        for marker in &mut self.markers {
            *marker = scaled(*marker);
        }
        for clip in &mut self.clips {
            clip.start = scaled(clip.start);
            clip.end = scaled(clip.end).max(clip.start + 1);
            clip.offset = scaled(clip.offset);
            clip.fade_in = scaled(clip.fade_in);
            clip.fade_out = scaled(clip.fade_out);
            for animation in &mut clip.animations {
                animation.delay = scaled(animation.delay);
                animation.duration = scaled(animation.duration).max(1);
            }
            for param in clip.params_mut() {
                param.remap(scaled);
            }
            if let Some(inner) = &mut clip.nested {
                Arc::make_mut(inner).set_fps(fps);
            }
        }
        self.fps = fps;
    }

    pub fn shutter_times(&self, frame: u32, preview: bool) -> Vec<f32> {
        let blur = &self.motion_blur;
        if !blur.enabled || blur.shutter <= 0.0 {
            return vec![frame as f32];
        }
        let wanted = if preview { blur.samples.clamp(2, 4) } else { blur.samples.clamp(2, 64) };
        let useful = (blur.shutter.min(2.0) / self.fps.max(1) as f32 * MAX_SOURCE_FPS).ceil() as u32;
        let samples = if self.has_movement() { wanted } else { wanted.min(useful.max(1)) };
        if samples < 2 {
            return vec![frame as f32];
        }
        (0..samples).map(|sample| frame as f32 + sample as f32 / samples as f32 * blur.shutter.min(2.0)).collect()
    }

    pub fn wanted_media_at(&self, frame: u32, time: f32, depth: u32, found: &mut Vec<(String, f64)>) {
        if depth > MAX_NESTING {
            return;
        }
        for clip in &self.clips {
            if !clip.visible || frame < clip.start || frame >= clip.end || self.tracks.get(clip.track).is_none_or(|track| track.kind != TrackKind::Video) {
                continue;
            }
            if let Some(inner) = &clip.nested {
                inner.wanted_media_at(clip.source_frame(frame as f64) as u32, clip.source_frame(time as f64) as f32, depth + 1, found);
            } else if let Some(path) = &clip.media {
                found.push((path.clone(), clip.media_seconds_at(time, self.fps)));
            }
        }
    }

    pub fn wanted_media(&self, frame: u32, depth: u32, found: &mut Vec<(String, f64)>) {
        if depth > MAX_NESTING {
            return;
        }
        for clip in &self.clips {
            if !clip.visible || frame < clip.start || frame >= clip.end || self.tracks.get(clip.track).is_none_or(|track| track.kind != TrackKind::Video) {
                continue;
            }
            if let Some(inner) = &clip.nested {
                inner.wanted_media(clip.source_frame(frame as f64) as u32, depth + 1, found);
            } else if let Some(path) = &clip.media {
                found.push((path.clone(), clip.media_seconds(frame, self.fps)));
            }
        }
    }

    pub fn set_aspect(&mut self, width: u32, height: u32) {
        let (old_w, old_h) = (self.width as f32, self.height as f32);
        self.width = width;
        self.height = height;
        let fit = (width as f32 / old_w.max(1.0)).min(height as f32 / old_h.max(1.0));
        for clip in &mut self.clips {
            clip.x.rescale(|x| (x - old_w / 2.0) * fit + width as f32 / 2.0);
            clip.y.rescale(|y| (y - old_h / 2.0) * fit + height as f32 / 2.0);
            clip.scale.rescale(|scale| scale * fit);
        }
    }

    pub fn add_track(&mut self, kind: TrackKind) {
        let count = self.tracks.iter().filter(|track| track.kind == kind).count() + 1;
        let label = if kind == TrackKind::Video { "Video" } else { "Audio" };
        let track = Track::new(&format!("{label} {count}"), kind);
        match kind {
            TrackKind::Video => self.tracks.push(track),
            TrackKind::Audio => {
                self.tracks.insert(0, track);
                for clip in &mut self.clips {
                    clip.track += 1;
                }
            }
        }
    }

    pub fn ripple_delete(&mut self, index: usize) {
        if index >= self.clips.len() {
            return;
        }
        let removed = self.clips.remove(index);
        let gap = removed.end - removed.start;
        for clip in &mut self.clips {
            if clip.track == removed.track && clip.start >= removed.end {
                clip.move_to(clip.start - gap);
            }
        }
    }

    pub fn snap(&self, frame: u32, skip: &[usize], playhead: u32, reach: u32) -> u32 {
        let mut best = frame;
        let mut distance = reach + 1;
        let mut consider = |point: u32| {
            let gap = point.abs_diff(frame);
            if gap < distance {
                distance = gap;
                best = point;
            }
        };
        consider(playhead);
        for (index, clip) in self.clips.iter().enumerate() {
            if !skip.contains(&index) {
                consider(clip.start);
                consider(clip.end);
            }
        }
        for marker in &self.markers {
            consider(*marker);
        }
        best
    }

    pub fn add_caption(&mut self, from: f64, to: f64, text: &str) {
        let fps = self.fps as f64;
        let mut clip = self.new_text((from * fps).round() as u32);
        clip.end = ((to * fps).round() as u32).max(clip.start + 1);
        clip.name = "Caption".into();
        clip.text = Some(text.to_string());
        clip.text_size = 54.0;
        clip.text_stroke = 3.0;
        clip.y = Param::new(self.height as f32 * 0.88);
        clip.track = self.tracks.iter().rposition(|track| track.kind == TrackKind::Video && !track.locked).unwrap_or(clip.track);
        self.duration = self.duration.max(clip.end + self.fps);
        self.clips.push(clip);
    }

    pub fn add_spoken_caption(&mut self, from: f64, to: f64, text: &str) {
        const WORDS_PER_CAPTION: usize = 7;
        let words: Vec<&str> = text.split_whitespace().collect();
        if words.is_empty() {
            return;
        }
        let pieces: Vec<String> = words.chunks(WORDS_PER_CAPTION).map(|chunk| chunk.join(" ")).collect();
        let total: usize = pieces.iter().map(String::len).sum::<usize>().max(1);
        let mut start = from;
        for piece in pieces {
            let end = start + (to - from) * piece.len() as f64 / total as f64;
            self.add_caption(start, end, &piece);
            start = end;
        }
    }

    pub fn import_srt(&mut self, text: &str) -> usize {
        let mut added = 0;
        let normalized = text.trim_start_matches('\u{feff}').replace("\r\n", "\n").replace('\r', "\n");
        for block in normalized.split("\n\n") {
            let mut lines = block.lines().filter(|line| !line.trim().is_empty());
            let first = lines.next();
            let timing = if first.is_some_and(|line| line.contains("-->")) { first } else { lines.next() };
            let Some((from, to)) = timing.and_then(|line| line.split_once("-->")) else { continue };
            let (Some(from), Some(to)) = (srt_seconds(from), srt_seconds(to)) else { continue };
            let caption: Vec<&str> = lines.collect();
            if caption.is_empty() || to <= from {
                continue;
            }
            self.add_caption(from, to, &caption.join("\n"));
            added += 1;
        }
        added
    }

    pub fn end_frame(&self) -> u32 {
        self.clips.iter().map(|clip| clip.end).max().unwrap_or(0)
    }

    pub fn track_of(&self, kind: TrackKind) -> usize {
        self.tracks.iter().position(|track| track.kind == kind).unwrap_or(0)
    }

    pub fn new_clip(&self, shape: Shape, start: u32) -> Clip {
        let index = self.clips.len() + 1;
        let (name, color, width, height) = match shape {
            Shape::Solid => ("Solid", [38, 92, 150], self.width as f32, self.height as f32),
            Shape::Rectangle => ("Rectangle", [230, 120, 60], 600.0, 340.0),
            Shape::Ellipse => ("Ellipse", [150, 90, 220], 400.0, 400.0),
        };
        Clip {
            lottie: None,
            animations: Vec::new(),
            text_style: TextStyle::default(),
            audio_fx: Vec::new(),
            spatial: voidedit_audio::Spatial::default(),
            name: format!("{name} {index}"),
            track: self.track_of(TrackKind::Video),
            media: None,
            offset: 0,
            shape,
            color,
            start,
            end: start + self.fps * 5,
            width,
            height,
            x: Param::new(self.width as f32 / 2.0),
            y: Param::new(self.height as f32 / 2.0),
            scale: Param::new(100.0),
            rotation: Param::new(0.0),
            opacity: Param::new(100.0),
            effects: Vec::new(),
            visible: true,
            text: None,
            text_size: default_text_size(),
            fade_in: 0,
            fade_out: 0,
            volume: default_volume(),
            speed: 1.0,
            reverse: false,
            blend: Blend::Normal,
            transition_in: Transition::Fade,
            transition_out: Transition::Fade,
            mask: Mask::default(),
            text_stroke: 0.0,
            text_background: false,
            typewriter: false,
            nested: None,
            rotation_x: default_zero(),
            rotation_y: default_zero(),
            depth: default_zero(),
            muted: false,
            pan: 0.0,
            bass: 0.0,
            treble: 0.0,
        }
    }

    pub fn new_media_clip(&self, path: &str, start: u32, size: Option<(u32, u32)>, seconds: f64) -> Clip {
        let mut clip = self.new_clip(Shape::Solid, start);
        match size {
            Some((width, height)) => {
                clip.width = width as f32;
                clip.height = height as f32;
                let fit = (self.width as f32 / clip.width.max(1.0)).max(self.height as f32 / clip.height.max(1.0));
                clip.scale = Param::new(fit * 100.0);
            }
            None => clip.track = self.track_of(TrackKind::Audio),
        }
        clip.end = start + ((seconds * self.fps as f64).ceil() as u32).max(1);
        clip.name = std::path::Path::new(path).file_name().map_or(path.to_string(), |name| name.to_string_lossy().into_owned());
        clip.media = Some(path.to_string());
        clip
    }

    pub fn split(&mut self, index: usize, frame: u32) {
        let Some(clip) = self.clips.get_mut(index) else { return };
        if frame <= clip.start || frame >= clip.end {
            return;
        }
        let right = clip.cut(frame);
        self.clips.push(right);
    }

    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }

    pub fn from_json(text: &str) -> serde_json::Result<Self> {
        let mut project: Self = serde_json::from_str(text)?;
        project.sanitize();
        Ok(project)
    }

    pub fn sanitize(&mut self) {
        self.width = self.width.clamp(16, 7680);
        self.height = self.height.clamp(16, 4320);
        self.fps = self.fps.clamp(1, 240);
        self.duration = self.duration.max(1);
        if self.tracks.is_empty() {
            self.tracks = Self::default().tracks;
        }
        let last = self.tracks.len() - 1;
        for clip in &mut self.clips {
            clip.track = clip.track.min(last);
            clip.start = clip.start.min(MAX_FRAME - 1);
            clip.end = clip.end.clamp(clip.start + 1, MAX_FRAME);
            clip.speed = clip.speed.clamp(0.1, 16.0);
            for param in clip.params_mut() {
                param.tidy();
            }
            if let Some(inner) = &mut clip.nested {
                Arc::make_mut(inner).sanitize();
            }
        }
    }
}

pub const MAX_NESTING: u32 = 8;

const MAX_SOURCE_FPS: f32 = 120.0;

const DEFAULT_FPS: u32 = 30;

const MIN_SPEED: f32 = 0.01;

const MAX_FRAME: u32 = i32::MAX as u32;

pub fn media_key(path: &str, seconds: f64) -> String {
    format!("{path}\u{0}{}", (seconds * 1000.0).round() as i64)
}

struct Snapshot {
    settings: Project,
    clips: Vec<Arc<Clip>>,
}

impl Snapshot {
    fn new(mut project: Project, neighbour: Option<&Snapshot>) -> Self {
        let clips = std::mem::take(&mut project.clips);
        let known = |index: usize, clip: &Clip| neighbour.and_then(|other| other.clips.get(index)).filter(|other| ***other == *clip).cloned();
        let clips = clips.into_iter().enumerate().map(|(index, clip)| known(index, &clip).unwrap_or_else(|| Arc::new(clip))).collect();
        Self { settings: project, clips }
    }

    fn restore(self) -> Project {
        Project { clips: self.clips.into_iter().map(|clip| Arc::try_unwrap(clip).unwrap_or_else(|shared| (*shared).clone())).collect(), ..self.settings }
    }
}

#[derive(Default)]
pub struct History {
    undo: std::collections::VecDeque<Snapshot>,
    redo: Vec<Snapshot>,
}

impl History {
    const LIMIT: usize = 100;

    pub fn record(&mut self, before: Project) {
        if self.undo.len() == Self::LIMIT {
            self.undo.pop_front();
        }
        let snapshot = Snapshot::new(before, self.undo.back());
        self.undo.push_back(snapshot);
        self.redo.clear();
    }

    pub fn undo(&mut self, current: &mut Project) -> bool {
        let Some(previous) = self.undo.pop_back() else { return false };
        let replaced = std::mem::take(current);
        self.redo.push(Snapshot::new(replaced, Some(&previous)));
        *current = previous.restore();
        true
    }

    pub fn redo(&mut self, current: &mut Project) -> bool {
        let Some(next) = self.redo.pop() else { return false };
        let replaced = std::mem::take(current);
        self.undo.push_back(Snapshot::new(replaced, Some(&next)));
        *current = next.restore();
        true
    }
}

fn srt_seconds(text: &str) -> Option<f64> {
    let cleaned = text.split_whitespace().next()?.replace(',', ".");
    let parts: Vec<f64> = cleaned.split(':').map(|part| part.parse().ok()).collect::<Option<_>>()?;
    let total = match parts[..] {
        [hours, minutes, seconds] => hours * 3600.0 + minutes * 60.0 + seconds,
        [minutes, seconds] => minutes * 60.0 + seconds,
        _ => return None,
    };
    (total.is_finite() && total >= 0.0).then_some(total)
}

pub fn timecode(frame: u32, fps: u32) -> String {
    let fps = fps.max(1);
    let seconds = frame / fps;
    format!("{:02}:{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60, frame % fps)
}

#[cfg(test)]
mod tests {
    #[test]
    fn static_effects_do_not_multiply_blur_samples() {
        let mut project = Project { fps: 240, ..Project::default() };
        let mut clip = project.new_clip(Shape::Solid, 0);
        clip.effects.push(Effect::create("Glow").unwrap());
        project.clips.push(clip);
        project.motion_blur = MotionBlur { enabled: true, samples: 32, shutter: 1.0 };
        assert_eq!(project.shutter_times(0, false).len(), 1);
        project.clips[0].x.set_key(10, 5.0);
        assert_eq!(project.shutter_times(0, false).len(), 32);
    }

    #[test]
    fn changing_frame_rate_keeps_real_time_positions() {
        let mut project = Project::default();
        let mut clip = project.new_clip(Shape::Solid, 30);
        clip.end = 90;
        clip.fade_in = 15;
        clip.x.set_key(60, 500.0);
        project.clips.push(clip);
        project.markers.push(30);
        project.set_fps(60);
        let clip = &project.clips[0];
        assert_eq!((project.fps, clip.start, clip.end, clip.fade_in, project.markers[0]), (60, 60, 180, 30, 60));
        assert_eq!(clip.x.keys[0].frame, 120);
    }

    use super::*;

    #[test]
    fn keys_interpolate_and_clamp() {
        let mut param = Param::new(5.0);
        assert_eq!(param.at(3.0), 5.0);
        param.keys.push(Key { frame: 0, value: 0.0, ease: Ease::Linear });
        param.keys.push(Key { frame: 10, value: 10.0, ease: Ease::Linear });
        assert_eq!(param.at(5.0), 5.0);
        assert_eq!(param.at(20.0), 10.0);
    }

    #[test]
    fn hold_keeps_the_first_value() {
        let mut param = Param::new(0.0);
        param.keys.push(Key { frame: 0, value: 1.0, ease: Ease::Hold });
        param.keys.push(Key { frame: 10, value: 9.0, ease: Ease::Hold });
        assert_eq!(param.at(9.0), 1.0);
    }

    #[test]
    fn undo_and_redo_restore_projects() {
        let mut project = Project::default();
        let mut history = History::default();
        history.record(project.clone());
        project.fps = 60;
        assert!(history.undo(&mut project));
        assert_eq!(project.fps, 30);
        assert!(history.redo(&mut project));
        assert_eq!(project.fps, 60);
    }

    #[test]
    fn broken_files_are_repaired_or_refused() {
        assert!(Project::from_json("{").is_err());
        let mut project = Project { fps: 0, ..Project::default() };
        project.sanitize();
        assert_eq!(project.fps, 1);
    }

    #[test]
    fn fades_ramp_and_ripple_closes_gaps() {
        let mut project = Project::default();
        let mut first = project.new_clip(Shape::Solid, 0);
        first.end = 10;
        first.fade_in = 10;
        assert_eq!(first.fade(5.0), 0.5);
        let mut second = project.new_clip(Shape::Solid, 10);
        second.end = 20;
        project.clips = vec![first, second];
        project.ripple_delete(0);
        assert_eq!((project.clips[0].start, project.clips[0].end), (0, 10));
    }

    #[test]
    fn snapping_finds_close_points() {
        let mut project = Project::default();
        project.clips.push(project.new_clip(Shape::Solid, 100));
        assert_eq!(project.snap(103, &[], 0, 5), 100);
        assert_eq!(project.snap(120, &[], 0, 5), 120);
    }

    #[test]
    fn old_project_files_still_load() {
        let mut project = Project::default();
        project.clips.push(project.new_clip(Shape::Solid, 0));
        let mut value: serde_json::Value = serde_json::from_str(&project.to_json().unwrap()).unwrap();
        value["clips"][0].as_object_mut().unwrap().remove("volume");
        value.as_object_mut().unwrap().remove("markers");
        let loaded = Project::from_json(&value.to_string()).unwrap();
        assert_eq!(loaded.clips[0].volume.base, 100.0);
    }

    #[test]
    fn srt_captions_become_text_clips() {
        let mut project = Project::default();
        let added = project.import_srt("1\n00:00:01,000 --> 00:00:02,500\nHello there\n\nbroken block\n\n2\n00:00:03,000 --> 00:00:04,000\nSecond\nline\n");
        assert_eq!(added, 2);
        assert_eq!(project.clips[0].start, 30);
        assert_eq!(project.clips[1].text.as_deref(), Some("Second\nline"));
    }

    #[test]
    fn nesting_wraps_a_clip_and_finds_its_media() {
        let mut project = Project::default();
        project.clips.push(project.new_media_clip("a.mp4", 10, Some((16, 16)), 1.0));
        project.nest(0);
        assert_eq!(project.clips.len(), 1);
        assert_eq!(project.clips[0].start, 10);
        let mut found = Vec::new();
        project.wanted_media(15, 0, &mut found);
        assert_eq!(found[0].0, "a.mp4");
        assert!(found[0].1 > 0.1);
    }

    #[test]
    fn looks_exist_and_aspect_recenters() {
        for name in LOOKS {
            assert!(!look(name).is_empty());
        }
        let mut project = Project::default();
        project.clips.push(project.new_clip(Shape::Solid, 0));
        project.set_aspect(1080, 1920);
        assert_eq!(project.clips[0].x.base, 540.0);
        assert_eq!(project.clips[0].y.base, 960.0);
    }

    #[test]
    fn spoken_captions_split_into_short_lines() {
        let mut project = Project::default();
        project.add_spoken_caption(0.0, 10.0, "one two three four five six seven eight nine");
        assert_eq!(project.clips.len(), 2);
        assert_eq!(project.clips[1].text.as_deref(), Some("eight nine"));
    }

    #[test]
    fn split_makes_two_clips() {
        let mut project = Project::default();
        project.clips.push(project.new_clip(Shape::Solid, 0));
        project.split(0, 10);
        assert_eq!(project.clips.len(), 2);
        assert_eq!((project.clips[0].end, project.clips[1].start), (10, 10));
        project.split(0, 500);
        assert_eq!(project.clips.len(), 2);
    }

    fn keyed_media(project: &Project) -> Clip {
        let mut clip = project.new_media_clip("a.mp4", 30, Some((16, 16)), 4.0);
        clip.x.set_key(40, 5.0);
        clip.effects.push(Effect::create("Glow").unwrap());
        clip.effects[0].params_mut()[0].set_key(50, 9.0);
        clip
    }

    #[test]
    fn moving_a_clip_carries_every_key_with_it() {
        let project = Project::default();
        let mut clip = keyed_media(&project);
        clip.move_to(10);
        assert_eq!((clip.start, clip.length()), (10, 120));
        assert_eq!((clip.x.keys[0].frame, clip.effects[0].params()[0].keys[0].frame), (20, 30));
        let mut project = Project { clips: vec![project.new_clip(Shape::Solid, 0), keyed_media(&Project::default())], ..Project::default() };
        project.clips[0].end = 30;
        project.ripple_delete(0);
        assert_eq!((project.clips[0].start, project.clips[0].x.keys[0].frame), (0, 10));
    }

    #[test]
    fn splitting_keeps_the_picture_at_every_frame() {
        for (speed, reverse) in [(1.0, false), (2.0, false), (0.5, false), (1.0, true), (2.0, true)] {
            let mut project = Project::default();
            let mut clip = project.new_media_clip("a.mp4", 10, Some((16, 16)), 4.0);
            (clip.speed, clip.reverse, clip.offset) = (speed, reverse, 6);
            clip.fade_in = 5;
            clip.fade_out = 5;
            let before: Vec<f64> = (10..130).map(|frame| clip.media_seconds(frame, 30)).collect();
            project.clips.push(clip);
            project.split(0, 50);
            let after: Vec<f64> = (10..130).map(|frame| project.clips.iter().find(|clip| frame >= clip.start && frame < clip.end).unwrap().media_seconds(frame, 30)).collect();
            assert_eq!(before, after, "speed {speed} reverse {reverse}");
            assert_eq!((project.clips[0].fade_out, project.clips[1].fade_in), (0, 0));
            assert_eq!((project.clips[0].fade_in, project.clips[1].fade_out), (5, 5));
        }
    }

    #[test]
    fn trimming_never_shifts_the_picture() {
        for reverse in [false, true] {
            let project = Project::default();
            let mut clip = project.new_media_clip("a.mp4", 60, Some((16, 16)), 2.0);
            (clip.speed, clip.reverse, clip.offset) = (2.0, reverse, 20);
            let at = |clip: &Clip| clip.media_seconds(90, 30);
            let expected = at(&clip);
            clip.trim_start(70);
            assert_eq!(at(&clip), expected);
            clip.trim_start(0);
            assert_eq!(at(&clip), expected);
            clip.trim_end(100);
            assert_eq!(at(&clip), expected);
            clip.trim_end(5000);
            assert_eq!(at(&clip), expected);
        }
    }

    #[test]
    fn aspect_changes_move_keyframes_too() {
        let mut project = Project::default();
        let mut clip = project.new_clip(Shape::Solid, 0);
        clip.x.set_key(0, 960.0);
        clip.scale.set_key(0, 100.0);
        project.clips.push(clip);
        project.set_aspect(960, 540);
        assert_eq!((project.clips[0].x.keys[0].value, project.clips[0].scale.keys[0].value), (480.0, 50.0));
    }

    #[test]
    fn nested_projects_are_repaired_and_follow_speed() {
        let mut project = Project::default();
        project.clips.push(project.new_media_clip("a.mp4", 10, Some((16, 16)), 4.0));
        project.nest(0);
        project.clips[0].speed = 2.0;
        let mut found = Vec::new();
        project.wanted_media(20, 0, &mut found);
        assert_eq!(found[0].1, 20.0 / 30.0);
        Arc::make_mut(project.clips[0].nested.as_mut().unwrap()).clips[0].track = 99;
        let loaded = Project::from_json(&project.to_json().unwrap()).unwrap();
        assert_eq!(loaded.clips[0].nested.as_ref().unwrap().clips[0].track, 3);
    }

    #[test]
    fn deep_nesting_stops_where_files_still_load() {
        let mut project = Project::default();
        project.clips.push(project.new_clip(Shape::Solid, 0));
        for _ in 0..40 {
            project.nest(0);
        }
        assert_eq!(project.nesting(), MAX_NESTING);
        assert_eq!(Project::from_json(&project.to_json().unwrap()).unwrap(), project);
    }

    #[test]
    fn extreme_clip_positions_do_not_overflow() {
        let mut project = Project::default();
        let mut clip = project.new_clip(Shape::Solid, 0);
        (clip.start, clip.end) = (u32::MAX, u32::MAX);
        project.clips.push(clip);
        project.sanitize();
        assert!(project.clips[0].start < project.clips[0].end);
    }

    #[test]
    fn saved_projects_are_small_and_complete() {
        let mut project = Project::default();
        project.clips.push(keyed_media(&project));
        let text = project.to_json().unwrap();
        assert!(!text.contains('\n') && !text.contains("text_style"));
        assert_eq!(Project::from_json(&text).unwrap(), project);
        let mut full = serde_json::to_value(&project).unwrap();
        full["clips"][0]["text_style"] = serde_json::to_value(TextStyle::default()).unwrap();
        assert_eq!(Project::from_json(&serde_json::to_string_pretty(&full).unwrap()).unwrap(), project);
    }

    #[test]
    fn history_shares_unchanged_clips() {
        let mut project = Project::default();
        project.clips = vec![project.new_clip(Shape::Solid, 0), project.new_clip(Shape::Ellipse, 0)];
        let original = project.clone();
        let mut history = History::default();
        for step in 0..150 {
            history.record(project.clone());
            project.clips[0].width = step as f32;
        }
        assert_eq!(history.undo.len(), History::LIMIT);
        assert!(Arc::ptr_eq(&history.undo[0].clips[1], &history.undo[99].clips[1]));
        let last = project.clone();
        while history.undo(&mut project) {}
        assert_eq!(project.clips[1], original.clips[1]);
        while history.redo(&mut project) {}
        assert_eq!(project, last);
    }

    #[test]
    fn short_srt_times_and_position_tags_are_read() {
        let mut project = Project::default();
        assert_eq!(project.import_srt("\u{feff}1\n00:01,000 --> 00:02,000 X1:40 Y1:20\nHi\n"), 1);
        assert_eq!((project.clips[0].start, project.clips[0].end), (30, 60));
    }

    #[test]
    fn expressions_follow_the_project_frame_rate() {
        let mut clip = Project::default().new_clip(Shape::Solid, 0);
        clip.x.expression = Some("time * 10".into());
        assert_eq!(clip.at_time(60.0, 60).x.base, 10.0);
        assert_eq!(clip.at_time(60.0, 30).x.base, 20.0);
    }

    #[test]
    fn timecode_formats() {
        assert_eq!(timecode(95, 30), "00:00:03:05");
    }
}
