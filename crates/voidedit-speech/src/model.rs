use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use rayon::prelude::*;
use serde_json::Value;

use crate::math::{add, gelu, multiply, softmax, Linear, Norm};

const QUERIES_AT_ONCE: usize = 96;
const LARGEST_HEADER: u64 = 16 * 1024 * 1024;

pub struct Config {
    pub bands: usize,
    pub positions: usize,
    pub width: usize,
    pub vocabulary: usize,
    pub text_positions: usize,
    pub suppressed: Vec<u32>,
    encoder: (usize, usize),
    decoder: (usize, usize),
}

impl Config {
    pub fn read(path: &Path) -> Result<Self, String> {
        let value: Value = serde_json::from_slice(&std::fs::read(path).map_err(|error| error.to_string())?).map_err(|error| error.to_string())?;
        let number = |name: &str| value[name].as_u64().filter(|number| *number > 0).map(|number| number as usize).ok_or_else(|| format!("the speech model settings have no {name}"));
        Ok(Self {
            bands: number("num_mel_bins")?,
            positions: number("max_source_positions")?,
            width: number("d_model")?,
            vocabulary: number("vocab_size")?,
            text_positions: number("max_target_positions")?,
            suppressed: value["suppress_tokens"].as_array().into_iter().flatten().filter_map(|id| u32::try_from(id.as_u64()?).ok()).collect(),
            encoder: (number("encoder_layers")?, number("encoder_attention_heads")?),
            decoder: (number("decoder_layers")?, number("decoder_attention_heads")?),
        })
    }
}

struct Weights {
    file: File,
    start: u64,
    entries: HashMap<String, (Vec<usize>, u64)>,
}

impl Weights {
    fn open(path: &Path) -> Result<Self, String> {
        let mut file = File::open(path).map_err(|error| error.to_string())?;
        let mut length = [0u8; 8];
        file.read_exact(&mut length).map_err(|error| error.to_string())?;
        let length = u64::from_le_bytes(length);
        if length > LARGEST_HEADER {
            return Err("the speech model file is damaged".into());
        }
        let mut header = vec![0u8; length as usize];
        file.read_exact(&mut header).map_err(|error| error.to_string())?;
        let header: HashMap<String, Value> = serde_json::from_slice(&header).map_err(|error| error.to_string())?;
        let entries = header
            .into_iter()
            .filter(|(_, entry)| entry["dtype"] == "F32")
            .filter_map(|(name, entry)| {
                let shape = entry["shape"].as_array()?.iter().map(|side| Some(side.as_u64()? as usize)).collect::<Option<Vec<usize>>>()?;
                let from = entry["data_offsets"][0].as_u64()?;
                Some((name, (shape, from)))
            })
            .collect();
        Ok(Self { file, start: 8 + length, entries })
    }

    fn take(&mut self, name: &str, shape: &[usize]) -> Result<Vec<f32>, String> {
        let from = self.entries.get(name).filter(|entry| entry.0 == shape).map(|entry| entry.1).ok_or_else(|| format!("the speech model has no usable {name}"))?;
        let mut bytes = vec![0u8; shape.iter().product::<usize>() * 4];
        self.file.seek(SeekFrom::Start(self.start + from)).and_then(|_| self.file.read_exact(&mut bytes)).map_err(|error| error.to_string())?;
        Ok(bytes.chunks_exact(4).map(|bytes| f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])).collect())
    }

    fn linear(&mut self, name: &str, outputs: usize, inputs: usize, biased: bool) -> Result<Linear, String> {
        let bias = if biased { self.take(&format!("{name}.bias"), &[outputs])? } else { Vec::new() };
        Ok(Linear { weight: self.take(&format!("{name}.weight"), &[outputs, inputs])?, bias, inputs })
    }

    fn norm(&mut self, name: &str, width: usize) -> Result<Norm, String> {
        Ok(Norm { weight: self.take(&format!("{name}.weight"), &[width])?, bias: self.take(&format!("{name}.bias"), &[width])? })
    }

    fn attention(&mut self, name: &str, width: usize, heads: usize) -> Result<Attention, String> {
        Ok(Attention {
            query: self.linear(&format!("{name}.q_proj"), width, width, true)?,
            key: self.linear(&format!("{name}.k_proj"), width, width, false)?,
            value: self.linear(&format!("{name}.v_proj"), width, width, true)?,
            out: self.linear(&format!("{name}.out_proj"), width, width, true)?,
            heads,
        })
    }

    fn convolution(&mut self, name: &str, inputs: usize, outputs: usize, stride: usize) -> Result<Convolution, String> {
        let weight = self.take(&format!("{name}.weight"), &[outputs, inputs, KERNEL])?;
        let mut turned = vec![0f32; weight.len()];
        for output in 0..outputs {
            for input in 0..inputs {
                for step in 0..KERNEL {
                    turned[(output * KERNEL + step) * inputs + input] = weight[(output * inputs + input) * KERNEL + step];
                }
            }
        }
        Ok(Convolution { layer: Linear { weight: turned, bias: self.take(&format!("{name}.bias"), &[outputs])?, inputs: inputs * KERNEL }, stride })
    }
}

const KERNEL: usize = 3;

struct Convolution {
    layer: Linear,
    stride: usize,
}

impl Convolution {
    fn apply(&self, input: &[f32]) -> Vec<f32> {
        let width = self.layer.inputs / KERNEL;
        let mut padded = vec![0f32; input.len() + width * 2];
        padded[width..width + input.len()].copy_from_slice(input);
        let windows: Vec<f32> = padded.windows(self.layer.inputs).step_by(width * self.stride).flatten().copied().collect();
        let mut out = self.layer.apply(&windows);
        out.par_iter_mut().for_each(|value| *value = gelu(*value));
        out
    }
}

#[derive(Default, Clone)]
struct Memory {
    keys: Vec<Vec<f32>>,
    values: Vec<Vec<f32>>,
}

struct Attention {
    query: Linear,
    key: Linear,
    value: Linear,
    out: Linear,
    heads: usize,
}

impl Attention {
    fn split(&self, input: &[f32]) -> Vec<Vec<f32>> {
        let width = self.query.inputs;
        let part = width / self.heads;
        (0..self.heads).map(|head| input.chunks_exact(width).flat_map(|row| row[head * part..(head + 1) * part].iter().copied()).collect()).collect()
    }

    fn remember(&self, memory: &mut Memory, input: &[f32]) {
        let (keys, values) = (self.split(&self.key.apply(input)), self.split(&self.value.apply(input)));
        if memory.keys.is_empty() {
            *memory = Memory { keys, values };
            return;
        }
        for (known, new) in memory.keys.iter_mut().zip(keys).chain(memory.values.iter_mut().zip(values)) {
            known.extend(new);
        }
    }

    fn apply(&self, input: &[f32], memory: &Memory) -> Vec<f32> {
        let width = self.query.inputs;
        let part = width / self.heads;
        let scale = 1.0 / (part as f32).sqrt();
        let queries = self.split(&self.query.apply(input));
        let found: Vec<Vec<f32>> = queries
            .par_iter()
            .zip(&memory.keys)
            .zip(&memory.values)
            .map(|((queries, keys), values)| {
                let known = keys.len() / part;
                let turned: Vec<f32> = (0..part).flat_map(|column| (0..known).map(move |row| keys[row * part + column] * scale)).collect();
                let mut found = vec![0f32; queries.len()];
                found.par_chunks_mut(QUERIES_AT_ONCE * part).zip(queries.par_chunks(QUERIES_AT_ONCE * part)).for_each(|(found, queries)| {
                    let mut scores = vec![0f32; queries.len() / part * known];
                    multiply(queries, &turned, part, &mut scores);
                    scores.chunks_exact_mut(known).for_each(softmax);
                    multiply(&scores, values, known, found);
                });
                found
            })
            .collect();
        let mut joined = Vec::with_capacity(input.len());
        for row in 0..input.len() / width {
            for head in &found {
                joined.extend_from_slice(&head[row * part..(row + 1) * part]);
            }
        }
        self.out.apply(&joined)
    }
}

struct Block {
    own_norm: Norm,
    own: Attention,
    sound: Option<(Norm, Attention)>,
    last_norm: Norm,
    widen: Linear,
    narrow: Linear,
}

impl Block {
    fn load(weights: &mut Weights, name: &str, width: usize, heads: usize, listens: bool) -> Result<Self, String> {
        let sound = if listens { Some((weights.norm(&format!("{name}.encoder_attn_layer_norm"), width)?, weights.attention(&format!("{name}.encoder_attn"), width, heads)?)) } else { None };
        Ok(Self {
            own_norm: weights.norm(&format!("{name}.self_attn_layer_norm"), width)?,
            own: weights.attention(&format!("{name}.self_attn"), width, heads)?,
            sound,
            last_norm: weights.norm(&format!("{name}.final_layer_norm"), width)?,
            widen: weights.linear(&format!("{name}.fc1"), width * 4, width, true)?,
            narrow: weights.linear(&format!("{name}.fc2"), width, width * 4, true)?,
        })
    }

    fn apply(&self, state: &mut [f32], own: &mut Memory, sound: &Memory) {
        let input = self.own_norm.apply(state);
        self.own.remember(own, &input);
        add(state, &self.own.apply(&input, own));
        if let Some((norm, attention)) = &self.sound {
            add(state, &attention.apply(&norm.apply(state), sound));
        }
        let mut wide = self.widen.apply(&self.last_norm.apply(state));
        wide.par_iter_mut().for_each(|value| *value = gelu(*value));
        add(state, &self.narrow.apply(&wide));
    }
}

pub struct Model {
    pub config: Config,
    first: Convolution,
    second: Convolution,
    places: Vec<f32>,
    encoder: Vec<Block>,
    encoder_norm: Norm,
    words: Linear,
    text_places: Vec<f32>,
    decoder: Vec<Block>,
    decoder_norm: Norm,
}

pub struct Listening {
    sound: Vec<Memory>,
    own: Vec<Memory>,
    position: usize,
}

impl Model {
    pub fn load(folder: &Path) -> Result<Self, String> {
        let config = Config::read(&folder.join("config.json"))?;
        let mut weights = Weights::open(&folder.join("model.safetensors"))?;
        let width = config.width;
        let mut blocks = |name: &str, (count, heads): (usize, usize), listens: bool| -> Result<Vec<Block>, String> {
            if width % heads != 0 {
                return Err("the speech model settings are damaged".into());
            }
            (0..count).map(|layer| Block::load(&mut weights, &format!("model.{name}.layers.{layer}"), width, heads, listens)).collect()
        };
        let (encoder, decoder) = (blocks("encoder", config.encoder, false)?, blocks("decoder", config.decoder, true)?);
        Ok(Self {
            first: weights.convolution("model.encoder.conv1", config.bands, width, 1)?,
            second: weights.convolution("model.encoder.conv2", width, width, 2)?,
            places: places(config.positions, width),
            encoder,
            encoder_norm: weights.norm("model.encoder.layer_norm", width)?,
            words: weights.linear("model.decoder.embed_tokens", config.vocabulary, width, false)?,
            text_places: weights.take("model.decoder.embed_positions.weight", &[config.text_positions, width])?,
            decoder,
            decoder_norm: weights.norm("model.decoder.layer_norm", width)?,
            config,
        })
    }

    pub fn listen(&self, mel: &[f32]) -> Listening {
        let mut state = self.second.apply(&self.first.apply(mel));
        add(&mut state, &self.places);
        for block in &self.encoder {
            block.apply(&mut state, &mut Memory::default(), &Memory::default());
        }
        let heard = self.encoder_norm.apply(&state);
        let sound = self
            .decoder
            .iter()
            .map(|block| {
                let mut memory = Memory::default();
                if let Some((_, attention)) = &block.sound {
                    attention.remember(&mut memory, &heard);
                }
                memory
            })
            .collect();
        Listening { sound, own: vec![Memory::default(); self.decoder.len()], position: 0 }
    }

    pub fn next(&self, listening: &mut Listening, token: u32) -> Vec<f32> {
        let width = self.config.width;
        let (word, place) = (token as usize * width, listening.position * width);
        let mut state = self.words.weight[word..word + width].to_vec();
        add(&mut state, &self.text_places[place..place + width]);
        for ((block, own), sound) in self.decoder.iter().zip(&mut listening.own).zip(&listening.sound) {
            block.apply(&mut state, own, sound);
        }
        listening.position += 1;
        let state = self.decoder_norm.apply(&state);
        self.words.weight.par_chunks(width).with_min_len(4096).map(|word| word.iter().zip(&state).map(|(a, b)| a * b).sum()).collect()
    }
}

fn places(count: usize, width: usize) -> Vec<f32> {
    let half = width / 2;
    let step = 10_000f32.ln() / (half - 1) as f32;
    let mut places = vec![0f32; count * width];
    for (position, row) in places.chunks_exact_mut(width).enumerate() {
        for channel in 0..half {
            let angle = position as f32 * (-step * channel as f32).exp();
            row[channel] = angle.sin();
            row[half + channel] = angle.cos();
        }
    }
    places
}
