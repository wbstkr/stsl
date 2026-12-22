use crate::config::DEFAULT_THEME_NAME;
use serde::Deserialize;
use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use zip::ZipArchive;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThemeSource {
    /// Restores kitty's own configured default colors.
    Default,
    /// Provided by `kitten themes` (kovidgoyal/kitty-themes).
    KittenCache,
    /// User-supplied `.conf` file in `~/.config/kitty/themes`.
    UserFile(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KittyThemeEntry {
    pub name: String,
    pub is_dark: Option<bool>,
    pub source: ThemeSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeFilter {
    All,
    Dark,
    Light,
}

impl ThemeFilter {
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Dark,
            Self::Dark => Self::Light,
            Self::Light => Self::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Dark => "Dark",
            Self::Light => "Light",
        }
    }
}

#[derive(Debug, Deserialize)]
struct ThemesJsonEntry {
    name: String,
    #[serde(default)]
    is_dark: Option<bool>,
}

/// Discover all available kitty themes: `"Default"`, cached `kitten themes` metadata,
/// and user `.conf` files in `$XDG_CONFIG_HOME/kitty/themes` (or `~/.config/kitty/themes`).
/// Offline-only: never hits the network.
pub fn discover_themes() -> Vec<KittyThemeEntry> {
    let mut by_key: HashMap<String, KittyThemeEntry> = HashMap::new();

    for entry in load_cached_themes_json() {
        let key = entry.name.to_lowercase();
        if key == DEFAULT_THEME_NAME.to_lowercase() {
            continue;
        }
        by_key.entry(key).or_insert(entry);
    }

    // User `.conf` files override built-in themes with the same name, matching `kitten themes`.
    for entry in load_user_kitty_themes() {
        let key = entry.name.to_lowercase();
        if key == DEFAULT_THEME_NAME.to_lowercase() {
            continue;
        }
        by_key.insert(key, entry);
    }

    let mut items: Vec<KittyThemeEntry> = by_key.into_values().collect();
    items.sort_by_key(|a| a.name.to_lowercase());

    let mut result = Vec::with_capacity(items.len() + 1);
    result.push(KittyThemeEntry {
        name: DEFAULT_THEME_NAME.to_string(),
        is_dark: None,
        source: ThemeSource::Default,
    });
    result.extend(items);
    result
}

/// Parse kitty-themes `themes.json` content into theme entries.
pub fn parse_themes_json(raw: &str) -> io::Result<Vec<KittyThemeEntry>> {
    let parsed: Vec<ThemesJsonEntry> = serde_json::from_str(raw).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid kitty themes.json: {err}"),
        )
    })?;

    Ok(parsed
        .into_iter()
        .filter(|e| !e.name.trim().is_empty())
        .map(|e| KittyThemeEntry {
            name: e.name.trim().to_string(),
            is_dark: e.is_dark,
            source: ThemeSource::KittenCache,
        })
        .collect())
}

fn kitty_cache_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(xdg) = env::var("XDG_CACHE_HOME")
        && !xdg.trim().is_empty()
    {
        dirs.push(PathBuf::from(xdg).join("kitty"));
    }
    if let Ok(home) = env::var("HOME")
        && !home.trim().is_empty()
    {
        let fallback = PathBuf::from(home).join(".cache").join("kitty");
        if !dirs.contains(&fallback) {
            dirs.push(fallback);
        }
    }
    dirs
}

fn kitty_user_themes_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        dirs.push(PathBuf::from(xdg).join("kitty").join("themes"));
    }
    if let Ok(home) = env::var("HOME")
        && !home.trim().is_empty()
    {
        let fallback = PathBuf::from(home)
            .join(".config")
            .join("kitty")
            .join("themes");
        if !dirs.contains(&fallback) {
            dirs.push(fallback);
        }
    }
    dirs
}

fn load_cached_themes_json() -> Vec<KittyThemeEntry> {
    for cache_dir in kitty_cache_dirs() {
        for json_path in [
            cache_dir.join("themes.json"),
            cache_dir.join("kitty-themes").join("themes.json"),
        ] {
            if let Ok(raw) = fs::read_to_string(&json_path)
                && let Ok(entries) = parse_themes_json(&raw)
                && !entries.is_empty()
            {
                return entries;
            }
        }

        for zip_name in ["kitty-themes.zip", "themes.zip"] {
            let zip_path = cache_dir.join(zip_name);
            if let Ok(entries) = read_themes_json_from_zip(&zip_path)
                && !entries.is_empty()
            {
                return entries;
            }
        }
    }

    Vec::new()
}

pub fn read_themes_json_from_zip(zip_path: &Path) -> io::Result<Vec<KittyThemeEntry>> {
    let file = File::open(zip_path)?;
    let mut archive = ZipArchive::new(file)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;

    for idx in 0..archive.len() {
        let mut entry = archive
            .by_index(idx)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
        let Ok(name) = entry.name() else {
            continue;
        };
        if name == "themes.json" || name.ends_with("/themes.json") {
            let mut raw = String::new();
            entry.read_to_string(&mut raw)?;
            return parse_themes_json(&raw);
        }
    }

    Ok(Vec::new())
}

fn load_user_kitty_themes() -> Vec<KittyThemeEntry> {
    let mut entries = Vec::new();
    for dir in kitty_user_themes_dirs() {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        for item in read_dir.flatten() {
            let path = item.path();
            if path.extension().and_then(|e| e.to_str()) != Some("conf") {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let name = parse_user_theme_name(&path, &raw);
            if !name.is_empty() {
                entries.push(KittyThemeEntry {
                    name,
                    is_dark: None,
                    source: ThemeSource::UserFile(path),
                });
            }
        }
    }
    entries
}

/// Extract `## name: ...` metadata from a kitty theme `.conf` file, falling back to filename stem.
pub fn parse_user_theme_name(path: &Path, raw: &str) -> String {
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("##") {
            let rest = rest.trim();
            if let Some(name) = rest.strip_prefix("name:") {
                let name = name.trim();
                if !name.is_empty() {
                    return name.to_string();
                }
            }
        }
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Filter themes by Dark/Light toggle and space-separated case-insensitive query tokens.
pub fn filter_themes<'a>(
    themes: &'a [KittyThemeEntry],
    query: &str,
    filter: ThemeFilter,
) -> Vec<&'a KittyThemeEntry> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|t| t.to_lowercase())
        .collect();

    themes
        .iter()
        .filter(|entry| {
            let matches_mode = match filter {
                ThemeFilter::All => true,
                ThemeFilter::Dark => {
                    entry.source == ThemeSource::Default || entry.is_dark == Some(true)
                }
                ThemeFilter::Light => {
                    entry.source == ThemeSource::Default || entry.is_dark == Some(false)
                }
            };
            if !matches_mode {
                return false;
            }
            if tokens.is_empty() {
                return true;
            }
            let lower = entry.name.to_lowercase();
            tokens.iter().all(|tok| lower.contains(tok))
        })
        .collect()
}

/// Fetch the raw kitty `.conf` contents for a theme entry.
pub fn fetch_theme_conf(entry: &KittyThemeEntry, cache_age: i32) -> io::Result<String> {
    match &entry.source {
        ThemeSource::Default => Ok(String::new()),
        ThemeSource::UserFile(path) => fs::read_to_string(path),
        ThemeSource::KittenCache => dump_kitten_theme(&entry.name, cache_age),
    }
}

/// Run `kitten themes --dump-theme --cache-age=<cache_age> <name>` and return its stdout.
pub fn dump_kitten_theme(name: &str, cache_age: i32) -> io::Result<String> {
    let output = Command::new("kitten")
        .arg("themes")
        .arg("--dump-theme")
        .arg(format!("--cache-age={cache_age}"))
        .arg(name)
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "kitten themes failed for `{name}`: {}",
            stderr.trim()
        )));
    }

    String::from_utf8(output.stdout).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Explicitly refresh kitty's local themes cache (`kitten themes --cache-age=0 --dump-theme Default`).
pub fn refresh_kitten_cache() -> io::Result<()> {
    let status = Command::new("kitten")
        .args(["themes", "--cache-age=0", "--dump-theme", DEFAULT_THEME_NAME])
        .stdout(std::process::Stdio::null())
        .status()?;

    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "kitten themes refresh exited with status {status}"
        )))
    }
}

/// Apply a theme live to the running kitty window via its scoped Unix socket,
/// or fall back to OSC 10/11/12/4 escape sequences when not running under a kitty socket.
pub fn apply_theme(name: &str, conf: &str, kitty_listen_on: Option<&str>) -> io::Result<()> {
    let is_default = name.eq_ignore_ascii_case(DEFAULT_THEME_NAME) || conf.trim().is_empty();

    if let Some(socket) = kitty_listen_on.filter(|s| !s.trim().is_empty()) {
        if is_default {
            let status = Command::new("kitten")
                .args(["@", "--to", socket, "set-colors", "--reset"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()?;
            if status.success() {
                return Ok(());
            }
            return Err(io::Error::other(format!(
                "kitten @ set-colors --reset failed: {status}"
            )));
        }

        let tmp_dir = env::var("XDG_RUNTIME_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(env::temp_dir);
        let tmp_path = tmp_dir.join(format!("stsl-apply-{}.conf", std::process::id()));
        fs::write(&tmp_path, conf)?;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));

        let result = Command::new("kitten")
            .args(["@", "--to", socket, "set-colors"])
            .arg(&tmp_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        let _ = fs::remove_file(&tmp_path);

        let status = result?;
        if status.success() {
            return Ok(());
        }
        return Err(io::Error::other(format!(
            "kitten @ set-colors failed: {status}"
        )));
    }

    // Fallback: emit OSC color escape sequences directly to stdout.
    let seq = if is_default {
        build_osc_reset_sequence()
    } else {
        build_osc_sequence_from_conf(conf)
    };
    if !seq.is_empty() {
        let mut stdout = io::stdout().lock();
        stdout.write_all(seq.as_bytes())?;
        stdout.flush()?;
    }
    Ok(())
}

/// Build OSC 10/11/12/4 sequences from kitty `.conf` color directives.
pub fn build_osc_sequence_from_conf(conf: &str) -> String {
    let mut out = String::new();
    for line in conf.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(key), Some(val)) = (parts.next(), parts.next()) else {
            continue;
        };
        if !val.starts_with('#') {
            continue;
        }
        match key {
            "foreground" => out.push_str(&format!("\x1b]10;{val}\x07")),
            "background" => out.push_str(&format!("\x1b]11;{val}\x07")),
            "cursor" => out.push_str(&format!("\x1b]12;{val}\x07")),
            k if k.starts_with("color") => {
                if let Ok(idx) = k["color".len()..].parse::<u8>() {
                    out.push_str(&format!("\x1b]4;{idx};{val}\x07"));
                }
            }
            _ => {}
        }
    }
    out
}

pub fn build_osc_reset_sequence() -> String {
    "\x1b]110\x07\x1b]111\x07\x1b]112\x07\x1b]104\x07".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[test]
    fn parses_themes_json() {
        let raw = r#"[
            {"file": "themes/1984_light.conf", "name": "1984 Light", "is_dark": false, "num_settings": 23},
            {"file": "themes/Misterioso.conf", "name": "Misterioso", "is_dark": true, "num_settings": 20}
        ]"#;
        let entries = parse_themes_json(raw).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "1984 Light");
        assert_eq!(entries[0].is_dark, Some(false));
        assert_eq!(entries[1].name, "Misterioso");
        assert_eq!(entries[1].is_dark, Some(true));
    }

    #[test]
    fn reads_themes_json_from_zip() {
        let path = std::env::temp_dir().join(format!("stsl-zip-test-{}.zip", std::process::id()));
        {
            let file = File::create(&path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            zip.start_file("kitty-themes-master/themes.json", SimpleFileOptions::default())
                .unwrap();
            zip.write_all(br#"[{"name":"Nord","is_dark":true}]"#)
                .unwrap();
            zip.finish().unwrap();
        }
        let entries = read_themes_json_from_zip(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "Nord");
        assert_eq!(entries[0].is_dark, Some(true));
    }

    #[test]
    fn extracts_user_theme_name_with_metadata_and_fallback() {
        let path = Path::new("/tmp/my_theme.conf");
        assert_eq!(
            parse_user_theme_name(path, "## name: My Custom Theme\nforeground #ffffff\n"),
            "My Custom Theme"
        );
        assert_eq!(
            parse_user_theme_name(path, "foreground #ffffff\nbackground #000000\n"),
            "my_theme"
        );
    }

    #[test]
    fn filters_by_mode_and_tokens() {
        let themes = vec![
            KittyThemeEntry {
                name: "Default".into(),
                is_dark: None,
                source: ThemeSource::Default,
            },
            KittyThemeEntry {
                name: "Catppuccin-Mocha".into(),
                is_dark: Some(true),
                source: ThemeSource::KittenCache,
            },
            KittyThemeEntry {
                name: "Catppuccin-Latte".into(),
                is_dark: Some(false),
                source: ThemeSource::KittenCache,
            },
        ];

        let dark = filter_themes(&themes, "cat", ThemeFilter::Dark);
        assert_eq!(dark.len(), 1);
        assert_eq!(dark[0].name, "Catppuccin-Mocha");

        let all_match = filter_themes(&themes, "cat latte", ThemeFilter::All);
        assert_eq!(all_match.len(), 1);
        assert_eq!(all_match[0].name, "Catppuccin-Latte");
    }

    #[test]
    fn builds_osc_sequences_from_conf() {
        let conf = "# comment\nforeground #cdd6f4\nbackground #1e1e2e\ncursor #f5e0dc\ncolor0 #45475a\ncolor15 #a6adc8\n";
        let seq = build_osc_sequence_from_conf(conf);
        assert!(seq.contains("\x1b]10;#cdd6f4\x07"));
        assert!(seq.contains("\x1b]11;#1e1e2e\x07"));
        assert!(seq.contains("\x1b]12;#f5e0dc\x07"));
        assert!(seq.contains("\x1b]4;0;#45475a\x07"));
        assert!(seq.contains("\x1b]4;15;#a6adc8\x07"));
    }
}
