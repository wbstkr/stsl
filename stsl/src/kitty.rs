use crate::config::KittyConfig;
use crate::user;
use std::env;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// RAII private runtime directory (`0700`) for kitty's remote-control socket and temporary theme conf.
pub struct RuntimeDir {
    path: PathBuf,
    owner: Option<(u32, u32)>,
}

impl RuntimeDir {
    pub fn create() -> io::Result<Self> {
        let base = env::var("XDG_RUNTIME_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(env::temp_dir);
        Self::create_in(&base, None)
    }

    pub fn create_for_user(base: Option<&Path>, uid: u32, gid: u32) -> io::Result<Self> {
        let dir_base = base
            .filter(|p| p.is_dir())
            .map(Path::to_path_buf)
            .unwrap_or_else(env::temp_dir);
        Self::create_in(&dir_base, Some((uid, gid)))
    }

    fn create_in(base: &Path, owner: Option<(u32, u32)>) -> io::Result<Self> {
        let owner_uid = owner.map(|(u, _)| u).unwrap_or_else(|| unsafe { libc::geteuid() });
        let pid = std::process::id();
        let path = base.join(format!("stsl-{owner_uid}-{pid}"));

        if path.exists() {
            let _ = fs::remove_dir_all(&path);
        }
        fs::create_dir_all(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        if let Some((uid, gid)) = owner {
            user::chown_path(&path, uid, gid)?;
        }

        Ok(Self { path, owner })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn socket_path(&self) -> PathBuf {
        self.path.join("kitty.sock")
    }

    pub fn socket_url(&self) -> String {
        format!("unix:{}", self.socket_path().display())
    }

    pub fn unlock_file_path(&self) -> PathBuf {
        self.path.join("unlocked")
    }

    pub fn write_private_file(&self, filename: &str, contents: &str) -> io::Result<PathBuf> {
        let file_path = self.path.join(filename);
        fs::write(&file_path, contents)?;
        fs::set_permissions(&file_path, fs::Permissions::from_mode(0o600))?;
        if let Some((uid, gid)) = self.owner {
            user::chown_path(&file_path, uid, gid)?;
        }
        Ok(file_path)
    }
}

impl Drop for RuntimeDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub program: String,
    pub args: Vec<String>,
}

impl LaunchPlan {
    pub fn to_command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args);
        cmd
    }
}

pub struct LaunchOptions<'a> {
    pub cfg: &'a KittyConfig,
    pub use_cage: bool,
    /// Pass `--start-as=fullscreen` to kitty (omit inside bare `cage`, which fills the output).
    pub fullscreen: bool,
    pub socket_url: &'a str,
    pub initial_theme_conf: Option<&'a Path>,
    pub interface_path: &'a Path,
    pub interface_args: &'a [String],
}

/// Build the argv plan to launch `stsl-interface` inside `kitty` (optionally wrapped in `cage`).
pub fn build_launch_plan(opts: &LaunchOptions<'_>) -> LaunchPlan {
    let mut kitty_args = vec!["--title".to_string(), "stsl".to_string()];

    if opts.fullscreen {
        kitty_args.push("--start-as=fullscreen".to_string());
    }

    kitty_args.extend([
        "--listen-on".to_string(),
        opts.socket_url.to_string(),
        "--override".to_string(),
        "allow_remote_control=socket-only".to_string(),
        "--override".to_string(),
        "remote_control_password=\"\" set-colors".to_string(),
        // Lock down kitty so tabs/windows/shells/links cannot be opened from the lockscreen.
        "--override".to_string(),
        "clear_all_shortcuts=yes".to_string(),
        "--override".to_string(),
        "clear_all_mouse_actions=yes".to_string(),
        "--override".to_string(),
        "tab_bar_style=hidden".to_string(),
        "--override".to_string(),
        "shell_integration=disabled".to_string(),
        "--override".to_string(),
        "allow_hyperlinks=no".to_string(),
        "--override".to_string(),
        "confirm_os_window_close=0".to_string(),
        "--override".to_string(),
        "enable_audio_bell=no".to_string(),
    ]);

    if let Some(theme_conf) = opts.initial_theme_conf {
        kitty_args.push("--override".to_string());
        kitty_args.push(format!("include {}", theme_conf.display()));
    }

    kitty_args.extend(opts.cfg.kitty_args.iter().cloned());
    kitty_args.push("-e".to_string());
    kitty_args.push(opts.interface_path.to_string_lossy().into_owned());
    kitty_args.extend(opts.interface_args.iter().cloned());

    if opts.use_cage {
        let mut args = opts.cfg.cage_args.clone();
        args.push("--".to_string());
        args.push("kitty".to_string());
        args.extend(kitty_args);
        LaunchPlan {
            program: "cage".to_string(),
            args,
        }
    } else {
        LaunchPlan {
            program: "kitty".to_string(),
            args: kitty_args,
        }
    }
}

/// Resolve a binary name on `$PATH` (or a direct path) to a concrete file path.
pub fn resolve_binary(bin: &str) -> Option<PathBuf> {
    let candidate = Path::new(bin);
    if candidate.components().count() > 1 {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    let paths = env::var_os("PATH")?;
    env::split_paths(&paths)
        .map(|dir| dir.join(bin))
        .find(|p| p.is_file())
}

/// Check whether a binary exists on `$PATH` (or as a direct executable path).
pub fn binary_exists(bin: &str) -> bool {
    resolve_binary(bin).is_some()
}

/// Verify required runtime dependencies are installed before launching.
pub fn check_runtime_deps(use_cage: bool) -> io::Result<()> {
    if !binary_exists("kitty") {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "`kitty` was not found on $PATH. Install kitty to run stsl.",
        ));
    }
    if use_cage && !binary_exists("cage") {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "`cage` was not found on $PATH. Install cage or pass `--no-cage` (or set `use_cage = false`).",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_cage_and_kitty_plan() {
        let cfg = KittyConfig {
            use_cage: true,
            cage_args: vec!["-s".to_string()],
            kitty_args: vec!["--override".to_string(), "font_size=14".to_string()],
            cache_age: -1,
        };
        let iface = Path::new("/usr/bin/stsl-interface");
        let iface_args = vec!["--user".to_string(), "alice".to_string()];
        let theme_path = Path::new("/run/user/1000/stsl/initial.conf");

        let plan = build_launch_plan(&LaunchOptions {
            cfg: &cfg,
            use_cage: true,
            fullscreen: false,
            socket_url: "unix:/run/user/1000/stsl/kitty.sock",
            initial_theme_conf: Some(theme_path),
            interface_path: iface,
            interface_args: &iface_args,
        });

        assert_eq!(plan.program, "cage");
        assert_eq!(plan.args[0], "-s");
        assert_eq!(plan.args[1], "--");
        assert_eq!(plan.args[2], "kitty");
        assert!(!plan.args.contains(&"--start-as=fullscreen".to_string()));
        assert!(plan.args.contains(&"unix:/run/user/1000/stsl/kitty.sock".to_string()));
        assert!(plan.args.contains(&"include /run/user/1000/stsl/initial.conf".to_string()));
        assert!(plan.args.contains(&"clear_all_shortcuts=yes".to_string()));
        assert!(plan.args.contains(&"clear_all_mouse_actions=yes".to_string()));
        assert!(plan.args.contains(&"tab_bar_style=hidden".to_string()));
        assert!(plan.args.contains(&"shell_integration=disabled".to_string()));
        assert!(plan.args.contains(&"font_size=14".to_string()));
        assert_eq!(
            &plan.args[plan.args.len() - 4..],
            &["-e", "/usr/bin/stsl-interface", "--user", "alice"]
        );
    }

    #[test]
    fn builds_direct_kitty_plan_without_cage() {
        let cfg = KittyConfig::default();
        let iface = Path::new("stsl-interface");
        let iface_args = vec!["--user".to_string(), "bob".to_string()];

        let plan = build_launch_plan(&LaunchOptions {
            cfg: &cfg,
            use_cage: false,
            fullscreen: true,
            socket_url: "unix:/tmp/test.sock",
            initial_theme_conf: None,
            interface_path: iface,
            interface_args: &iface_args,
        });

        assert_eq!(plan.program, "kitty");
        assert!(plan.args.contains(&"--start-as=fullscreen".to_string()));
        assert!(!plan.args.iter().any(|a| a.starts_with("include ")));
        assert!(plan.args.contains(&"allow_remote_control=socket-only".to_string()));
    }
}
