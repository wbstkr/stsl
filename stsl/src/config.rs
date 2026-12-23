use serde::Deserialize;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, value};

pub const DEFAULT_THEME_NAME: &str = "Default";

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Name of a `kitten themes` preset, a user theme in ~/.config/kitty/themes, or "Default".
    pub theme: String,
    pub kitty: KittyConfig,
    pub ui: UiConfig,
    pub auth: AuthConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: DEFAULT_THEME_NAME.to_string(),
            kitty: KittyConfig::default(),
            ui: UiConfig::default(),
            auth: AuthConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct KittyConfig {
    /// Run kitty inside cage for kiosk-style isolation.
    pub use_cage: bool,
    /// Arguments passed to cage before `-- kitty ...`.
    pub cage_args: Vec<String>,
    /// Extra arguments passed to kitty before `-e ...`.
    pub kitty_args: Vec<String>,
    /// Value passed to `kitten themes --cache-age` (-1 = offline only).
    pub cache_age: i32,
}

impl Default for KittyConfig {
    fn default() -> Self {
        Self {
            use_cage: true,
            cage_args: vec!["-s".to_string()],
            kitty_args: Vec::new(),
            cache_age: -1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BorderStyleConfig {
    #[default]
    Simple,
    Outset,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TitleAlignConfig {
    #[default]
    Center,
    Left,
    Right,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub title: String,
    pub title_align: TitleAlignConfig,
    pub username_prompt: String,
    pub prompt: String,
    pub show_username: bool,
    pub input_width: usize,
    pub borders: bool,
    pub border_style: BorderStyleConfig,
    /// Empty string hides input completely; otherwise the first char masks each typed char.
    pub password_mask: String,
    pub show_theme_hint: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            title: "Locked".to_string(),
            title_align: TitleAlignConfig::Center,
            username_prompt: "Username ".to_string(),
            prompt: "Password ".to_string(),
            show_username: false,
            input_width: 32,
            borders: true,
            border_style: BorderStyleConfig::Simple,
            password_mask: "*".to_string(),
            show_theme_hint: false,
        }
    }
}

impl UiConfig {
    pub fn mask_char(&self) -> Option<char> {
        self.password_mask.chars().next()
    }

    pub fn effective_border_style(&self) -> BorderStyleConfig {
        if !self.borders {
            BorderStyleConfig::None
        } else {
            self.border_style
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AuthConfig {
    pub pam_service: String,
    pub error_message: String,
    pub show_attempts: bool,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            pam_service: "system-auth".to_string(),
            error_message: "Authentication failed".to_string(),
            show_attempts: false,
        }
    }
}

/// Resolve the config path from an explicit CLI flag or XDG defaults.
pub fn resolve_config_path(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("stsl").join("config.toml"));
    }
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join("stsl")
                .join("config.toml")
        })
}

/// Load configuration from `explicit` or the default XDG location.
/// Returns `Config::default()` when no default config file exists.
pub fn load_config(explicit: Option<&Path>) -> io::Result<(Config, Option<PathBuf>)> {
    let path = resolve_config_path(explicit);
    load_config_at(path.as_deref(), explicit.is_some())
}

/// Load configuration from a pre-resolved path, treating missing files as defaults unless `required`.
pub fn load_config_at(path: Option<&Path>, required: bool) -> io::Result<(Config, Option<PathBuf>)> {
    let Some(config_path) = path.map(Path::to_path_buf) else {
        return Ok((Config::default(), None));
    };

    if !config_path.exists() {
        if required {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("Config file not found: {}", config_path.display()),
            ));
        }
        return Ok((Config::default(), Some(config_path)));
    }

    let raw = fs::read_to_string(&config_path)?;
    let mut cfg: Config = toml::from_str(&raw).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Failed to parse {}: {}", config_path.display(), err),
        )
    })?;

    if cfg.theme.trim().is_empty() {
        cfg.theme = DEFAULT_THEME_NAME.to_string();
    }
    if cfg.ui.input_width == 0 {
        cfg.ui.input_width = 32;
    }

    Ok((cfg, Some(config_path)))
}

/// Persist the active theme name to `config.toml` while preserving comments and formatting.
/// Refuses to write as root when authenticating a non-root target user.
pub fn persist_theme(path: &Path, theme_name: &str, target_user: Option<&str>) -> io::Result<()> {
    let is_root = unsafe { libc::geteuid() == 0 };
    if is_root && target_user.is_some_and(|u| u != "root") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Refusing to save config.toml while running as root",
        ));
    }

    let existing = if path.exists() {
        fs::read_to_string(path)?
    } else {
        String::new()
    };

    let mut doc = existing.parse::<DocumentMut>().map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Failed to edit {}: {}", path.display(), err),
        )
    })?;

    doc["theme"] = value(theme_name);

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let tmp_path = path.with_extension(format!("toml.tmp.{}", std::process::id()));
    fs::write(&tmp_path, doc.to_string())?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("stsl-cfg-test-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    #[test]
    fn defaults_match_expected() {
        let cfg = Config::default();
        assert_eq!(cfg.theme, "Default");
        assert!(cfg.kitty.use_cage);
        assert_eq!(cfg.kitty.cage_args, vec!["-s"]);
        assert_eq!(cfg.kitty.cache_age, -1);
        assert_eq!(cfg.ui.title, "Locked");
        assert_eq!(cfg.ui.title_align, TitleAlignConfig::Center);
        assert_eq!(cfg.ui.username_prompt, "Username ");
        assert_eq!(cfg.ui.prompt, "Password ");
        assert_eq!(cfg.ui.input_width, 32);
        assert!(cfg.ui.borders);
        assert_eq!(cfg.ui.border_style, BorderStyleConfig::Simple);
        assert_eq!(cfg.ui.effective_border_style(), BorderStyleConfig::Simple);
        assert_eq!(cfg.ui.mask_char(), Some('*'));
        assert_eq!(cfg.auth.pam_service, "system-auth");
    }

    #[test]
    fn parses_border_style_title_align_and_blank_prompts() {
        let path = temp_path("ui-style");
        fs::write(
            &path,
            r#"
[ui]
title_align = "left"
border_style = "outset"
username_prompt = ""
prompt = ""
"#,
        )
        .unwrap();

        let (cfg, _) = load_config(Some(&path)).unwrap();
        assert_eq!(cfg.ui.title_align, TitleAlignConfig::Left);
        assert_eq!(cfg.ui.effective_border_style(), BorderStyleConfig::Outset);
        assert_eq!(cfg.ui.username_prompt, "");
        assert_eq!(cfg.ui.prompt, "");

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn borders_false_overrides_border_style() {
        let path = temp_path("borders-false");
        fs::write(
            &path,
            r#"
[ui]
borders = false
border_style = "outset"
"#,
        )
        .unwrap();

        let (cfg, _) = load_config(Some(&path)).unwrap();
        assert_eq!(cfg.ui.effective_border_style(), BorderStyleConfig::None);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn parses_partial_toml() {
        let path = temp_path("partial");
        fs::write(
            &path,
            r#"
theme = "Tokyo Night"
[ui]
show_username = true
password_mask = "•"
"#,
        )
        .unwrap();

        let (cfg, _) = load_config(Some(&path)).unwrap();
        assert_eq!(cfg.theme, "Tokyo Night");
        assert!(cfg.ui.show_username);
        assert_eq!(cfg.ui.mask_char(), Some('•'));
        assert_eq!(cfg.ui.title, "Locked");
        assert!(cfg.kitty.use_cage);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn persist_theme_preserves_comments() {
        let path = temp_path("persist");
        let original = "# My stsl config\ntheme = \"Default\" # active\n\n[ui]\n# keep me\ntitle = \"Away\"\n";
        fs::write(&path, original).unwrap();

        persist_theme(&path, "Catppuccin-Mocha", Some("root")).unwrap();

        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# My stsl config"));
        assert!(updated.contains("# keep me"));
        assert!(updated.contains("title = \"Away\""));
        assert!(updated.contains("theme = \"Catppuccin-Mocha\""));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn persist_theme_creates_missing_file() {
        let path = temp_path("create");
        let _ = fs::remove_file(&path);

        persist_theme(&path, "Gruvbox Dark", None).unwrap();

        let (cfg, _) = load_config(Some(&path)).unwrap();
        assert_eq!(cfg.theme, "Gruvbox Dark");

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
