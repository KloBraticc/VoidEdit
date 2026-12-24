const RELEASES: &str = "https://api.github.com/repos/KloBraticc/VoidEdit/releases?per_page=10";
const DOWNLOAD_PREFIX: &str = "https://github.com/KloBraticc/VoidEdit/releases/download/";
const VERSION_NOTE: &str = "version.txt";

pub const ASSET: &str = if cfg!(target_os = "windows") {
    "voidedit-windows-x64.exe"
} else if cfg!(target_os = "macos") {
    "voidedit-macos-arm64"
} else {
    "voidedit-linux-x64"
};

pub fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let number = text.trim().trim_start_matches('v');
    let mut parts = number.split_once('-').map_or(number, |(number, _)| number).split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some((major, minor, patch))
}

pub fn newest_release<'a>(releases: &'a serde_json::Value, current: &str) -> Option<(&'a str, String, String)> {
    let current = parse_version(current)?;
    releases
        .as_array()?
        .iter()
        .filter(|release| release["draft"] != true)
        .filter_map(|release| {
            let tag = release["tag_name"].as_str()?;
            let version = parse_version(tag).filter(|version| *version > current)?;
            let (url, digest) = select_asset(release, ASSET)?;
            Some((version, (tag, url, digest)))
        })
        .reduce(|best, other| if other.0 > best.0 { other } else { best })
        .map(|found| found.1)
}

pub fn select_asset(release: &serde_json::Value, name: &str) -> Option<(String, String)> {
    release["assets"].as_array()?.iter().find(|asset| asset["name"] == name).and_then(|asset| {
        let url = asset["browser_download_url"].as_str()?;
        let digest = asset["digest"].as_str()?.strip_prefix("sha256:")?;
        (url.starts_with(DOWNLOAD_PREFIX) && digest.len() == 64).then(|| (url.to_string(), digest.to_ascii_lowercase()))
    })
}

pub fn check_and_install(current: &str) -> Result<Option<String>, String> {
    if cfg!(debug_assertions) {
        return Ok(None);
    }
    let releases: serde_json::Value = serde_json::from_str(&voidedit_net::fetch_text(RELEASES)?).map_err(|e| e.to_string())?;
    let Some((tag, url, digest)) = newest_release(&releases, current) else { return Ok(None) };
    let note = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name(VERSION_NOTE);
    let temporary = std::env::temp_dir().join(format!("voidedit-update-{}", std::process::id()));
    voidedit_net::download(&url, &digest, &temporary, |_| true)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    let result = self_replace::self_replace(&temporary).map_err(|e| e.to_string());
    let _ = std::fs::remove_file(&temporary);
    result?;
    if note.is_file() {
        let _ = std::fs::write(note, tag);
    }
    Ok(Some(tag.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_release_with_a_file_for_this_system_wins() {
        let release = |tag: &str, asset: &str| serde_json::json!({"tag_name": tag, "assets": [{"name": asset, "browser_download_url": format!("{DOWNLOAD_PREFIX}{tag}/{asset}"), "digest": format!("sha256:{}", "a".repeat(64))}]});
        let releases = serde_json::json!([release("v1.3.0", "other"), release("v1.0.9", ASSET), release("v1.0.10-alpha.1", ASSET), release("nonsense", ASSET)]);
        let found = |current: &str| newest_release(&releases, current).map(|found| found.0);
        assert_eq!(found("1.0.2"), Some("v1.0.10-alpha.1"));
        assert_eq!(found("1.0.10"), None);
        assert_eq!(found("2.0.0"), None);
    }

    #[test]
    fn only_trusted_assets_are_selected() {
        let digest = "a".repeat(64);
        let good = serde_json::json!({"assets":[{"name":"x","browser_download_url":format!("{DOWNLOAD_PREFIX}v1/x"),"digest":format!("sha256:{digest}")}]});
        assert!(select_asset(&good, "x").is_some());
        let bad = serde_json::json!({"assets":[{"name":"x","browser_download_url":"https://evil.example/x","digest":format!("sha256:{digest}")}]});
        assert!(select_asset(&bad, "x").is_none());
        let unsigned = serde_json::json!({"assets":[{"name":"x","browser_download_url":format!("{DOWNLOAD_PREFIX}v1/x")}]});
        assert!(select_asset(&unsigned, "x").is_none());
    }
}
