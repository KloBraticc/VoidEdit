use std::path::Path;

use serde_json::Value;

pub struct Words {
    pieces: Vec<Vec<u8>>,
    special: Vec<(String, u32)>,
}

fn byte_of(letter: char) -> Option<u8> {
    let plain = |byte: u32| matches!(byte, 33..=126 | 161..=172 | 174..=255);
    let code = letter as u32;
    if code < 256 {
        return plain(code).then_some(code as u8);
    }
    (0..256).filter(|byte| !plain(*byte)).nth((code - 256) as usize).map(|byte| byte as u8)
}

impl Words {
    pub fn read(path: &Path) -> Result<Self, String> {
        let value: Value = serde_json::from_slice(&std::fs::read(path).map_err(|error| error.to_string())?).map_err(|error| error.to_string())?;
        let known = value["model"]["vocab"].as_object().ok_or("the speech model has no words")?;
        let mut pieces = vec![Vec::new(); known.len()];
        for (text, id) in known {
            if let Some(slot) = id.as_u64().and_then(|id| pieces.get_mut(id as usize)) {
                *slot = text.chars().filter_map(byte_of).collect();
            }
        }
        let special = value["added_tokens"].as_array().into_iter().flatten().filter_map(|token| Some((token["content"].as_str()?.to_string(), u32::try_from(token["id"].as_u64()?).ok()?))).collect();
        Ok(Self { pieces, special })
    }

    pub fn special(&self, name: &str) -> Option<u32> {
        self.special.iter().find(|token| token.0 == name).map(|token| token.1)
    }

    pub fn text(&self, tokens: &[u32]) -> String {
        let bytes: Vec<u8> = tokens.iter().filter_map(|id| self.pieces.get(*id as usize)).flatten().copied().collect();
        String::from_utf8_lossy(&bytes).trim().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_turn_back_into_bytes() {
        assert_eq!(byte_of('A'), Some(b'A'));
        assert_eq!(byte_of('Ġ'), Some(b' '));
        assert_eq!(byte_of('Ċ'), Some(b'\n'));
        assert_eq!(byte_of('Ń'), Some(173));
        let bytes: std::collections::HashSet<u8> = (0..400).filter_map(char::from_u32).filter_map(byte_of).collect();
        assert_eq!(bytes.len(), 256);
    }
}
