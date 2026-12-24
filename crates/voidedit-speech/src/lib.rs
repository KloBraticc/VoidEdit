mod math;
mod mel;
mod model;
mod words;

use std::path::{Path, PathBuf};

use model::{Listening, Model};
use words::Words;

const MODEL_BASE: &str = "https://huggingface.co/openai/whisper-tiny/resolve/169d4a4341b33bc18d8881c4b69c2e104e1cc0af/";
const MODEL_FILES: [(&str, &str); 3] = [("config.json", "ffdccec4f3211f4c63310f2b7098f309fe70f3952cedc5e4d11e43f5b2379b98"), ("tokenizer.json", "27fc476bfe7f17299480be2273fc0608e4d5a99aba2ab5dec5374b4482d1a566"), ("model.safetensors", "7ebd0e69e78190ffe1438491fa05cc1f5c1aa3a4c4db3bc1723adbb551ea2395")];
const WINDOW_FRAMES: usize = 3000;
const TIME_STEP: f64 = 0.02;
const FRAMES_PER_STEP: usize = 2;
const MAX_TOKENS_PER_WINDOW: usize = 224;
const LATEST_FIRST_WORD: u32 = 50;
const SILENCE_CHANCE: f32 = 0.6;
const UNSURE: f32 = -1.0;
const REPEATS: usize = 4;
const LONGEST_REPEAT: usize = 16;
const SHORTEST_LOOP: usize = 12;

pub const SAMPLE_RATE: usize = 16_000;
pub const AUTO_DETECT: &str = "auto";

pub const LANGUAGES: [(&str, &str); 99] = [("English", "en"), ("Chinese", "zh"), ("German", "de"), ("Spanish", "es"), ("Russian", "ru"), ("Korean", "ko"), ("French", "fr"), ("Japanese", "ja"), ("Portuguese", "pt"), ("Turkish", "tr"), ("Polish", "pl"), ("Catalan", "ca"), ("Dutch", "nl"), ("Arabic", "ar"), ("Swedish", "sv"), ("Italian", "it"), ("Indonesian", "id"), ("Hindi", "hi"), ("Finnish", "fi"), ("Vietnamese", "vi"), ("Hebrew", "he"), ("Ukrainian", "uk"), ("Greek", "el"), ("Malay", "ms"), ("Czech", "cs"), ("Romanian", "ro"), ("Danish", "da"), ("Hungarian", "hu"), ("Tamil", "ta"), ("Norwegian", "no"), ("Thai", "th"), ("Urdu", "ur"), ("Croatian", "hr"), ("Bulgarian", "bg"), ("Lithuanian", "lt"), ("Latin", "la"), ("Maori", "mi"), ("Malayalam", "ml"), ("Welsh", "cy"), ("Slovak", "sk"), ("Telugu", "te"), ("Persian", "fa"), ("Latvian", "lv"), ("Bengali", "bn"), ("Serbian", "sr"), ("Azerbaijani", "az"), ("Slovenian", "sl"), ("Kannada", "kn"), ("Estonian", "et"), ("Macedonian", "mk"), ("Breton", "br"), ("Basque", "eu"), ("Icelandic", "is"), ("Armenian", "hy"), ("Nepali", "ne"), ("Mongolian", "mn"), ("Bosnian", "bs"), ("Kazakh", "kk"), ("Albanian", "sq"), ("Swahili", "sw"), ("Galician", "gl"), ("Marathi", "mr"), ("Punjabi", "pa"), ("Sinhala", "si"), ("Khmer", "km"), ("Shona", "sn"), ("Yoruba", "yo"), ("Somali", "so"), ("Afrikaans", "af"), ("Occitan", "oc"), ("Georgian", "ka"), ("Belarusian", "be"), ("Tajik", "tg"), ("Sindhi", "sd"), ("Gujarati", "gu"), ("Amharic", "am"), ("Yiddish", "yi"), ("Lao", "lo"), ("Uzbek", "uz"), ("Faroese", "fo"), ("Haitian Creole", "ht"), ("Pashto", "ps"), ("Turkmen", "tk"), ("Nynorsk", "nn"), ("Maltese", "mt"), ("Sanskrit", "sa"), ("Luxembourgish", "lb"), ("Myanmar", "my"), ("Tibetan", "bo"), ("Tagalog", "tl"), ("Malagasy", "mg"), ("Assamese", "as"), ("Tatar", "tt"), ("Hawaiian", "haw"), ("Lingala", "ln"), ("Hausa", "ha"), ("Bashkir", "ba"), ("Javanese", "jw"), ("Sundanese", "su")];

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

pub fn model_folder(base: &Path) -> PathBuf {
    base.join("whisper-tiny")
}

pub fn ensure_model(folder: &Path, mut status: impl FnMut(&str) -> bool) -> Result<(), String> {
    std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    for (name, digest) in MODEL_FILES {
        let target = folder.join(name);
        if !voidedit_net::matches_digest(&target, digest) {
            voidedit_net::download(&format!("{MODEL_BASE}{name}"), digest, &target, |amount| status(&format!("Downloading the speech model: {:.0}%", amount * 100.0)))?;
        }
    }
    Ok(())
}

struct Marks {
    start: u32,
    transcribe: u32,
    end: u32,
    silence: Option<u32>,
    first_time: u32,
    blank: u32,
}

impl Marks {
    fn find(words: &Words) -> Result<Self, String> {
        let find = |name: &str| words.special(name).ok_or_else(|| format!("the speech model has no {name}"));
        Ok(Self {
            start: find("<|startoftranscript|>")?,
            transcribe: find("<|transcribe|>")?,
            end: find("<|endoftext|>")?,
            silence: words.special("<|nospeech|>").or_else(|| words.special("<|nocaptions|>")),
            first_time: find("<|notimestamps|>")? + 1,
            blank: 220,
        })
    }

    fn restrict(&self, scores: &mut [f32], suppressed: &[u32], tokens: &[u32]) {
        let (end, first_time) = (self.end as usize, self.first_time as usize);
        let mut block = |range: std::ops::Range<usize>| {
            let last = range.end.min(scores.len());
            scores[range.start.min(last)..last].fill(f32::NEG_INFINITY);
        };
        block(end + 1..first_time);
        for id in suppressed.iter().filter(|id| **id != self.end) {
            block(*id as usize..*id as usize + 1);
        }
        let is_time = |token: &u32| *token >= self.first_time;
        let last_is_time = tokens.last().is_some_and(is_time);
        let before_is_time = tokens.len() < 2 || is_time(&tokens[tokens.len() - 2]);
        if tokens.is_empty() {
            block(0..first_time);
            block(first_time + LATEST_FIRST_WORD as usize + 1..usize::MAX);
        } else if last_is_time && before_is_time {
            block(first_time..usize::MAX);
            if tokens.len() == 1 {
                block(self.blank as usize..self.blank as usize + 1);
            }
        } else if last_is_time {
            block(0..end);
        }
        if let Some(latest) = tokens.iter().rev().find(|token| is_time(token)) {
            let allowed = if last_is_time && !before_is_time { *latest } else { *latest + 1 };
            block(first_time..allowed as usize);
        }
        math::softmax(scores);
        let times: f32 = scores[first_time.min(scores.len())..].iter().sum();
        let likeliest_text = scores[..first_time.min(scores.len())].iter().copied().fold(0.0, f32::max);
        if times > likeliest_text {
            scores[..first_time].fill(0.0);
            for score in &mut scores[first_time..] {
                *score /= times;
            }
        }
    }
}

struct Heard {
    tokens: Vec<u32>,
    silence: f32,
    certainty: f32,
}

fn repeated(tokens: &[u32], marks: &Marks) -> Option<usize> {
    let text: Vec<(usize, u32)> = tokens.iter().copied().enumerate().filter(|(_, token)| *token < marks.end).collect();
    (1..=LONGEST_REPEAT).find_map(|length| {
        let copies = REPEATS.max(SHORTEST_LOOP.div_ceil(length));
        let start = text.len().checked_sub(length * copies)?;
        let part = &text[start..];
        part.iter().skip(length).zip(part).all(|(one, other)| one.1 == other.1).then(|| part[length].0)
    })
}

fn hear(model: &Model, marks: &Marks, mut listening: Listening, language: impl FnOnce(&[f32]) -> Result<u32, String>) -> Result<Heard, String> {
    let mut scores = model.next(&mut listening, marks.start);
    let language = language(&scores)?;
    math::softmax(&mut scores);
    let silence = marks.silence.and_then(|id| scores.get(id as usize)).copied().unwrap_or(0.0);
    model.next(&mut listening, language);
    let mut scores = model.next(&mut listening, marks.transcribe);
    let mut tokens = Vec::new();
    let mut certainty = 0.0;
    let room = MAX_TOKENS_PER_WINDOW.min(model.config.text_positions.saturating_sub(4));
    while tokens.len() < room {
        marks.restrict(&mut scores, &model.config.suppressed, &tokens);
        let (token, chance) = scores.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).map_or((marks.end, 1.0), |(id, chance)| (id as u32, *chance));
        certainty += chance.max(f32::MIN_POSITIVE).ln();
        if token == marks.end {
            break;
        }
        tokens.push(token);
        if let Some(second_copy) = repeated(&tokens, marks) {
            tokens.truncate(second_copy);
            break;
        }
        scores = model.next(&mut listening, token);
    }
    Ok(Heard { certainty: certainty / (tokens.len() + 1) as f32, tokens, silence })
}

fn pieces(tokens: &[u32], first_time: u32, length: f64) -> (Vec<(f64, f64, Vec<u32>)>, Option<usize>) {
    let is_time = |index: usize| tokens.get(index).is_some_and(|token| *token >= first_time);
    let seconds = |token: u32| (token - first_time) as f64 * TIME_STEP;
    let text = |part: &[u32]| part.iter().copied().filter(|token| *token < first_time).collect::<Vec<u32>>();
    let mut cuts: Vec<usize> = (1..tokens.len()).filter(|index| is_time(*index) && is_time(index - 1)).collect();
    if cuts.is_empty() {
        let end = tokens.iter().skip(1).rev().find(|token| **token > first_time).map_or(length, |token| seconds(*token));
        let start = tokens.first().filter(|token| **token >= first_time && seconds(**token) < end).map_or(0.0, |token| seconds(*token));
        return (vec![(start, end, text(tokens))], None);
    }
    let finished = is_time(tokens.len() - 1) && !is_time(tokens.len() - 2);
    if finished {
        cuts.push(tokens.len());
    }
    let mut from = 0;
    let mut parts = Vec::new();
    for cut in cuts {
        let part = &tokens[from..cut];
        parts.push((seconds(part[0].max(first_time)), seconds(part[part.len() - 1].max(first_time)), text(part)));
        from = cut;
    }
    let resume = (!finished).then(|| (tokens[from - 1] - first_time) as usize * FRAMES_PER_STEP).filter(|frames| *frames > 0);
    (parts, resume)
}

pub fn transcribe(folder: &Path, samples: &[f32], language: &str, mut progress: impl FnMut(f32) -> bool) -> Result<Vec<Segment>, String> {
    let words = Words::read(&folder.join("tokenizer.json"))?;
    let marks = Marks::find(&words)?;
    let model = Model::load(folder)?;
    let bands = model.config.bands;
    let largest = [marks.start, marks.transcribe, marks.end, marks.first_time].into_iter().max().unwrap_or(0) as usize;
    if largest >= model.config.vocabulary || model.config.positions * FRAMES_PER_STEP != WINDOW_FRAMES {
        return Err("the speech model files do not belong together".into());
    }
    let known: Vec<u32> = LANGUAGES.iter().filter_map(|(_, code)| words.special(&format!("<|{code}|>"))).filter(|id| (*id as usize) < model.config.vocabulary).collect();
    let mut chosen = if language == AUTO_DETECT { None } else { Some(words.special(&format!("<|{language}|>")).ok_or("the speech model does not know this language")?) };
    let mel = mel::spectrogram(samples, bands);
    let frames = mel.len() / bands;
    let quiet = mel.iter().copied().fold(f32::INFINITY, f32::min).min(0.0);
    let mut segments = Vec::new();
    let mut seek = 0;
    while seek < frames {
        if !progress(seek as f32 / frames as f32) {
            return Err(voidedit_net::STOPPED.into());
        }
        let size = (frames - seek).min(WINDOW_FRAMES);
        let mut window = mel[seek * bands..(seek + size) * bands].to_vec();
        window.resize(WINDOW_FRAMES * bands, quiet);
        let heard = hear(&model, &marks, model.listen(&window), |scores| {
            let best = chosen.or_else(|| known.iter().copied().max_by(|a, b| scores[*a as usize].total_cmp(&scores[*b as usize]))).ok_or("the language could not be detected")?;
            chosen = Some(best);
            Ok(best)
        })?;
        let offset = (seek * mel::HOP) as f64 / SAMPLE_RATE as f64;
        let length = (size * mel::HOP) as f64 / SAMPLE_RATE as f64;
        if heard.tokens.is_empty() || (heard.silence > SILENCE_CHANCE && heard.certainty < UNSURE) {
            seek += size;
            continue;
        }
        let (parts, resume) = pieces(&heard.tokens, marks.first_time, length);
        for (start, end, tokens) in parts {
            let text = words.text(&tokens);
            let end = end.min(length);
            if end > start && !text.is_empty() {
                segments.push(Segment { start: offset + start, end: offset + end, text });
            }
        }
        seek += resume.filter(|frames| *frames < size).unwrap_or(size);
    }
    progress(1.0);
    Ok(segments)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MARKS: Marks = Marks { start: 101, transcribe: 103, end: 100, silence: None, first_time: 110, blank: 5 };

    fn choice(scores: &[f32]) -> usize {
        (0..scores.len()).max_by(|a, b| scores[*a].total_cmp(&scores[*b])).unwrap()
    }

    #[test]
    fn times_come_in_pairs_and_never_go_back() {
        let mut scores = vec![0.0; 300];
        scores[20] = 9.0;
        MARKS.restrict(&mut scores, &[], &[]);
        assert!((110..=160).contains(&choice(&scores)));
        let mut scores = vec![0.0; 300];
        scores[200] = 99.0;
        scores[7] = 50.0;
        scores[20] = 20.0;
        MARKS.restrict(&mut scores, &[7], &[115]);
        assert_eq!(choice(&scores), 20);
        let mut scores = vec![0.0; 300];
        scores[20] = 9.0;
        scores[120] = 8.0;
        scores[140] = 7.0;
        MARKS.restrict(&mut scores, &[], &[115, 20, 130]);
        assert_eq!(choice(&scores), 140);
    }

    #[test]
    fn a_window_resumes_after_its_last_finished_sentence() {
        let (parts, resume) = pieces(&[110, 1, 2, 160, 160, 3, 210, 210, 4], 110, 30.0);
        assert_eq!(parts, vec![(0.0, 1.0, vec![1, 2]), (1.0, 2.0, vec![3])]);
        assert_eq!(resume, Some(200));
        let (parts, resume) = pieces(&[110, 1, 160, 160, 3, 210], 110, 30.0);
        assert_eq!((parts.len(), resume), (2, None));
        let (parts, resume) = pieces(&[120, 1, 2], 110, 12.0);
        assert_eq!(parts, vec![(0.2, 12.0, vec![1, 2])]);
        assert_eq!(resume, None);
    }

    #[test]
    fn loops_are_cut_after_the_first_copy() {
        let mut tokens = vec![110, 9];
        for _ in 0..4 {
            tokens.extend([1, 2, 3]);
        }
        assert_eq!(repeated(&tokens, &MARKS), Some(5));
        assert_eq!(repeated(&[1, 1, 1, 1], &MARKS), None);
        assert_eq!(repeated(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13], &MARKS), None);
    }

    #[test]
    fn transcribes_a_given_file_when_one_is_given() {
        let (Ok(folder), Ok(raw)) = (std::env::var("VOIDEDIT_MODEL"), std::env::var("VOIDEDIT_PCM")) else { return };
        let bytes = std::fs::read(raw).unwrap();
        let samples: Vec<f32> = bytes.chunks_exact(2).map(|pair| i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32768.0).collect();
        let started = std::time::Instant::now();
        let result = transcribe(folder.as_ref(), &samples, AUTO_DETECT, |_| true).unwrap();
        println!("{result:?} in {:?}", started.elapsed());
        assert!(!result.is_empty());
    }
}
