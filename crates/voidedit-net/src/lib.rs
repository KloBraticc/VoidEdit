use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};

const CONNECT_LIMIT: Duration = Duration::from_secs(20);
const SILENCE_LIMIT: Duration = Duration::from_secs(30);
const LARGEST_DOWNLOAD: u64 = 512 * 1024 * 1024;
const CHUNK: usize = 256 * 1024;

pub const STOPPED: &str = "stopped";

fn agent() -> Result<ureq::Agent, String> {
    let builder = ureq::AgentBuilder::new().timeout_connect(CONNECT_LIMIT).timeout_read(SILENCE_LIMIT).user_agent("VoidEdit");
    #[cfg(any(windows, target_os = "macos"))]
    let builder = builder.tls_connector(std::sync::Arc::new(native_tls::TlsConnector::new().map_err(|error| error.to_string())?));
    Ok(builder.build())
}

pub fn fetch_text(url: &str) -> Result<String, String> {
    agent()?.get(url).call().map_err(|error| error.to_string())?.into_string().map_err(|error| error.to_string())
}

pub fn download(url: &str, digest: &str, target: &Path, progress: impl FnMut(f32) -> bool) -> Result<(), String> {
    let response = agent()?.get(url).call().map_err(|error| error.to_string())?;
    let length = response.header("content-length").and_then(|text| text.parse().ok()).unwrap_or(0);
    store(response.into_reader().take(LARGEST_DOWNLOAD), length, digest, target, progress)
}

fn store(mut reader: impl Read, length: u64, digest: &str, target: &Path, mut progress: impl FnMut(f32) -> bool) -> Result<(), String> {
    let mut part = target.as_os_str().to_owned();
    part.push(".part");
    let part = std::path::PathBuf::from(part);
    let mut copy = || -> Result<(), String> {
        let mut file = std::fs::File::create(&part).map_err(|error| error.to_string())?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; CHUNK];
        let mut done = 0u64;
        loop {
            let count = reader.read(&mut buffer).map_err(|error| error.to_string())?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
            file.write_all(&buffer[..count]).map_err(|error| error.to_string())?;
            done += count as u64;
            if !progress(if length > 0 { (done as f32 / length as f32).min(1.0) } else { 0.0 }) {
                return Err(STOPPED.into());
            }
        }
        file.sync_all().map_err(|error| error.to_string())?;
        drop(file);
        if hex(&hasher.finalize()) != digest {
            return Err("the download failed its integrity check".into());
        }
        std::fs::rename(&part, target).map_err(|error| error.to_string())
    };
    let result = copy();
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn matches_digest(path: &Path, digest: &str) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher).is_ok() && hex(&hasher.finalize()) == digest
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    fn target(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("voidedit-net-{name}-{}", std::process::id()))
    }

    #[test]
    fn a_matching_download_is_kept() {
        let target = target("good");
        store(&b"hello"[..], 5, HELLO, &target, |_| true).unwrap();
        assert!(matches_digest(&target, HELLO));
        std::fs::remove_file(&target).unwrap();
    }

    #[test]
    fn damaged_and_stopped_downloads_leave_nothing_behind() {
        for (name, body, wanted) in [("bad", &b"other"[..], true), ("stopped", &b"hello"[..], false)] {
            let target = target(name);
            std::fs::write(&target, b"earlier").unwrap();
            assert!(store(body, 5, HELLO, &target, |_| wanted).is_err());
            assert_eq!(std::fs::read(&target).unwrap(), b"earlier");
            assert!(!target.with_file_name(format!("{}.part", target.file_name().unwrap().to_string_lossy())).exists());
            std::fs::remove_file(&target).unwrap();
        }
    }
}
