use clap::Parser;
use std::fs::{self, File};
use std::io;
use std::os::unix::{
    io::{AsRawFd, FromRawFd},
    process::CommandExt,
};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use stsl::config::{Config, DEFAULT_THEME_NAME, load_config_at};
use stsl::kitten_themes::{self, discover_themes, fetch_theme_conf, refresh_kitten_cache};
use stsl::kitty::{self, LaunchOptions, RuntimeDir};
use stsl::user::{self, TargetUser};
use stsl_sys::vt;

#[derive(Parser)]
#[command(version, author, about = "A simple screen locker hosted in kitty inside cage on a locked VT")]
struct Options {
    /// Path to configuration file (defaults to $XDG_CONFIG_HOME/stsl/config.toml).
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Override the starting kitten theme name (or "Default").
    #[arg(long)]
    theme: Option<String>,

    /// Preview mode: launch kitty directly in the current session without VT locking or cage.
    #[arg(long)]
    no_cage: bool,

    /// Force locked-VT mode (default when running elevated via setuid/sudo).
    #[arg(long)]
    vt: bool,

    /// Inside locked-VT mode, skip cage/kitty and run stsl-interface directly on the raw TTY.
    #[arg(long)]
    tty: bool,

    /// Refresh kitty's cached themes list before launching.
    #[arg(long)]
    refresh_themes: bool,

    /// Resolve `--interface-path` relative to the current working directory.
    #[arg(short, long)]
    relative_interface: bool,

    /// Interface binary name on $PATH or path to invoke.
    #[arg(short, long, default_value = "stsl-interface")]
    interface_path: PathBuf,
}

fn clone_stdio(stream: &vt::VtStream<'_>) -> io::Result<(Stdio, Stdio, Stdio)> {
    // Duplicate the raw fd three times so dropping each Stdio never double-closes the VT fd.
    let dup_one = || -> io::Result<Stdio> {
        let dup_fd = unsafe { libc::dup(stream.as_raw_fd()) };
        if dup_fd == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { Stdio::from_raw_fd(dup_fd) })
    };
    Ok((dup_one()?, dup_one()?, dup_one()?))
}

fn clone_fd_pair(stream: &vt::VtStream<'_>) -> io::Result<(Stdio, Stdio)> {
    let dup_one = || -> io::Result<Stdio> {
        let dup_fd = unsafe { libc::dup(stream.as_raw_fd()) };
        if dup_fd == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { Stdio::from_raw_fd(dup_fd) })
    };
    Ok((dup_one()?, dup_one()?))
}

fn resolve_interface_path(opts: &Options) -> io::Result<PathBuf> {
    if opts.relative_interface {
        if user::is_setuid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "--relative-interface is disabled when stsl is running setuid root",
            ));
        }
        return opts.interface_path.canonicalize();
    }

    let raw = opts.interface_path.to_string_lossy();
    if raw == "stsl-interface" {
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let sibling = dir.join("stsl-interface");
            if sibling.is_file() {
                return Ok(sibling);
            }
        }
        if kitty::binary_exists(&raw) {
            return Ok(opts.interface_path.clone());
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Could not find `stsl-interface` next to `stsl` or on $PATH.",
        ));
    }

    Ok(opts.interface_path.clone())
}

fn build_interface_args(
    user: &str,
    config_path: Option<&Path>,
    theme: Option<&str>,
    unlock_file: Option<&Path>,
) -> Vec<String> {
    let mut args = vec!["--user".to_string(), user.to_string()];
    if let Some(cfg) = config_path {
        args.push("--config".to_string());
        args.push(cfg.to_string_lossy().into_owned());
    }
    if let Some(t) = theme {
        args.push("--theme".to_string());
        args.push(t.to_string());
    }
    if let Some(unlock) = unlock_file {
        args.push("--unlock-file".to_string());
        args.push(unlock.to_string_lossy().into_owned());
    }
    args
}

fn prepare_initial_theme(
    runtime_dir: &RuntimeDir,
    cfg: &Config,
    target_user: &TargetUser,
    initial_theme: &str,
) -> io::Result<Option<PathBuf>> {
    if initial_theme.eq_ignore_ascii_case(DEFAULT_THEME_NAME) {
        return Ok(None);
    }

    let conf = if user::is_elevated() {
        let mut cmd = Command::new("kitten");
        cmd.arg("themes")
            .arg("--dump-theme")
            .arg(format!("--cache-age={}", cfg.kitty.cache_age))
            .arg(initial_theme)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        configure_user_env(&mut cmd, target_user);
        let drop_target = target_user.clone();
        unsafe {
            cmd.pre_exec(move || user::drop_privileges(&drop_target))
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
        }
    } else {
        let themes = discover_themes();
        let found = themes
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(initial_theme))
            .cloned();

        match found {
            Some(entry) => fetch_theme_conf(&entry, cfg.kitty.cache_age).ok(),
            None => kitten_themes::dump_kitten_theme(initial_theme, cfg.kitty.cache_age).ok(),
        }
    };

    if let Some(conf_text) = conf.filter(|c| !c.trim().is_empty()) {
        Ok(Some(runtime_dir.write_private_file("initial-theme.conf", &conf_text)?))
    } else {
        Ok(None)
    }
}

fn configure_user_env(cmd: &mut Command, target_user: &TargetUser) {
    cmd.env("HOME", &target_user.home);
    cmd.env("USER", &target_user.name);
    cmd.env("LOGNAME", &target_user.name);
    if let Some(rt) = &target_user.runtime_dir {
        cmd.env("XDG_RUNTIME_DIR", rt);
    }
}

fn configure_bare_vt_env(cmd: &mut Command, target_user: &TargetUser, vt_num: i32) {
    configure_user_env(cmd, target_user);
    // Ensure cage launches on its native DRM/KMS backend instead of nesting inside a compositor.
    for var in [
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "SWAYSOCK",
        "NIRI_SOCKET",
        "MIR_SOCKET",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("XDG_SESSION_TYPE", "wayland");
    cmd.env("XDG_VTNR", vt_num.to_string());
    if std::env::var_os("XDG_SEAT").is_none() {
        cmd.env("XDG_SEAT", "seat0");
    }
}

fn run_raw_tty_on_vt(
    stream: &vt::VtStream<'_>,
    target_user: &TargetUser,
    interface_path: &Path,
    interface_args: &[String],
    unlock_file: &Path,
) -> io::Result<()> {
    let fd = stream.as_raw_fd();
    let drop_target = target_user.clone();

    loop {
        let _ = fs::remove_file(unlock_file);
        let (stdin, stdout, stderr) = clone_stdio(stream)?;
        let mut cmd = Command::new(interface_path);
        cmd.args(interface_args)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr);
        configure_user_env(&mut cmd, target_user);

        let drop_for_child = drop_target.clone();
        let status = unsafe {
            cmd.pre_exec(move || {
                vt::set_controlling_tty(fd)?;
                user::drop_privileges(&drop_for_child)?;
                Ok(())
            })
            .spawn()?
            .wait()?
        };

        if status.success() && unlock_file.exists() {
            return Ok(());
        }
    }
}

fn with_ctx<T>(step: &str, res: io::Result<T>) -> io::Result<T> {
    res.map_err(|err| io::Error::new(err.kind(), format!("{step}: {err}")))
}

fn run_vt_mode(
    opts: &Options,
    cfg: &Config,
    target_user: &TargetUser,
    interface_path: &Path,
    resolved_cfg_path: Option<&Path>,
    initial_theme: &str,
) -> io::Result<()> {
    let console = with_ctx("acquire VT console", vt::Console::acquire())?;
    let target = with_ctx("allocate free VT (VT_OPENQRY)", console.try_new_vt())?;
    let vt_num = target.number();

    let runtime_dir = with_ctx(
        "create runtime dir",
        RuntimeDir::create_for_user(
            target_user.runtime_dir.as_deref(),
            target_user.uid,
            target_user.gid,
        ),
    )?;
    let unlock_file = runtime_dir.unlock_file_path();
    let interface_args = build_interface_args(
        &target_user.name,
        resolved_cfg_path,
        opts.theme.as_deref(),
        Some(&unlock_file),
    );

    let want_cage = !opts.tty && cfg.kitty.use_cage;
    let initial_theme_conf = if want_cage {
        with_ctx(
            "prepare initial theme",
            prepare_initial_theme(&runtime_dir, cfg, target_user, initial_theme),
        )?
    } else {
        None
    };

    let cage_log_path = runtime_dir.path().join("cage.log");

    let cage_fallback_note: Option<String> =
        console.on_vt_locked(&target, || -> io::Result<Option<String>> {
            let mut note: Option<String> = None;

            if want_cage && kitty::binary_exists("cage") && kitty::binary_exists("kitty") {
                let stream = with_ctx("open target VT for cage", target.stream())?;
                if user::is_elevated() {
                    let _ = stream.chown(target_user.uid, target_user.gid);
                }

                let socket_url = runtime_dir.socket_url();
                let plan = kitty::build_launch_plan(&LaunchOptions {
                    cfg: &cfg.kitty,
                    use_cage: true,
                    fullscreen: false,
                    socket_url: &socket_url,
                    initial_theme_conf: initial_theme_conf.as_deref(),
                    interface_path,
                    interface_args: &interface_args,
                });

                let fd = stream.as_raw_fd();
                let (stdin, stdout) = with_ctx("dup VT fds for cage", clone_fd_pair(&stream))?;
                let stderr = match File::create(&cage_log_path) {
                    Ok(f) => {
                        let _ = user::chown_path(&cage_log_path, target_user.uid, target_user.gid);
                        Stdio::from(f)
                    }
                    Err(_) => Stdio::null(),
                };

                let mut cmd = plan.to_command();
                cmd.stdin(stdin).stdout(stdout).stderr(stderr);
                configure_bare_vt_env(&mut cmd, target_user, vt_num);

                let drop_target = target_user.clone();
                let cage_status = unsafe {
                    cmd.pre_exec(move || {
                        vt::set_controlling_tty(fd)?;
                        user::drop_privileges(&drop_target)?;
                        Ok(())
                    })
                    .spawn()
                    .and_then(|mut child| child.wait())
                };

                drop(stream);

                match cage_status {
                    Ok(status) if status.success() && unlock_file.exists() => return Ok(None),
                    Ok(status) => {
                        let log = fs::read_to_string(&cage_log_path).unwrap_or_default();
                        let detail = log.lines().rev().take(8).collect::<Vec<_>>();
                        let mut reversed = detail;
                        reversed.reverse();
                        note = Some(format!(
                            "cage exited without unlocking ({status}); fell back to raw TTY.\n{}",
                            reversed.join("\n")
                        ));
                    }
                    Err(err) => {
                        note = Some(format!(
                            "Failed to start cage ({err}); fell back to raw TTY."
                        ));
                    }
                }
            } else if want_cage {
                note = Some("cage or kitty not found on $PATH; fell back to raw TTY.".to_string());
            }

            // Reopen the target VT cleanly in case cage/libseat revoked or altered the previous fd.
            let tty_stream = with_ctx("open target VT for raw TTY fallback", target.stream())?;
            if user::is_elevated() {
                let _ = tty_stream.chown(target_user.uid, target_user.gid);
            }
            with_ctx(
                "run raw TTY interface",
                run_raw_tty_on_vt(
                    &tty_stream,
                    target_user,
                    interface_path,
                    &interface_args,
                    &unlock_file,
                ),
            )?;
            Ok(note)
        })?;

    if let Some(note) = cage_fallback_note {
        eprintln!("{note}");
    }

    Ok(())
}

fn run_preview_mode(
    opts: &Options,
    cfg: &Config,
    target_user: &TargetUser,
    interface_path: &Path,
    resolved_cfg_path: Option<&Path>,
    initial_theme: &str,
) -> io::Result<i32> {
    kitty::check_runtime_deps(false)?;

    let runtime_dir = RuntimeDir::create_for_user(
        target_user.runtime_dir.as_deref(),
        target_user.uid,
        target_user.gid,
    )?;
    let initial_theme_conf =
        prepare_initial_theme(&runtime_dir, cfg, target_user, initial_theme)?;
    let interface_args =
        build_interface_args(&target_user.name, resolved_cfg_path, opts.theme.as_deref(), None);

    let socket_url = runtime_dir.socket_url();
    let plan = kitty::build_launch_plan(&LaunchOptions {
        cfg: &cfg.kitty,
        use_cage: false,
        fullscreen: true,
        socket_url: &socket_url,
        initial_theme_conf: initial_theme_conf.as_deref(),
        interface_path,
        interface_args: &interface_args,
    });

    let status = plan.to_command().spawn()?.wait()?;
    Ok(status.code().unwrap_or(1))
}

fn main() -> io::Result<()> {
    let opts = Options::parse();
    let target_user = TargetUser::resolve()?;
    let cfg_path = target_user.config_path(opts.config.as_deref());
    let (cfg, resolved_cfg_path) = load_config_at(cfg_path.as_deref(), opts.config.is_some())?;

    if opts.refresh_themes {
        if user::is_elevated() {
            let mut cmd = Command::new("kitten");
            cmd.args(["themes", "--cache-age=0", "--dump-theme", DEFAULT_THEME_NAME])
                .stdout(Stdio::null());
            configure_user_env(&mut cmd, &target_user);
            let drop_target = target_user.clone();
            let status = unsafe {
                cmd.pre_exec(move || user::drop_privileges(&drop_target))
                    .spawn()?
                    .wait()?
            };
            if !status.success() {
                return Err(io::Error::other(format!(
                    "kitten themes refresh exited with status {status}"
                )));
            }
        } else {
            refresh_kitten_cache()?;
        }
    }

    let interface_path = resolve_interface_path(&opts)?;
    let effective_theme = opts.theme.as_deref().unwrap_or(&cfg.theme);

    if opts.no_cage {
        let code = run_preview_mode(
            &opts,
            &cfg,
            &target_user,
            &interface_path,
            resolved_cfg_path.as_deref(),
            effective_theme,
        )?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    if !user::is_elevated() {
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "stsl".to_string());
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "True screen locking requires VT switching via /dev/console.\n\
                 Enable it once (no sudo prompt needed afterwards, works with hypridle):\n  \
                   sudo chown root:root {exe} && sudo chmod 4755 {exe}\n\
                 Or add a NOPASSWD sudoers rule and run `sudo -n stsl`.\n\
                 For an unisolated preview window inside your current session, pass `--no-cage`."
            ),
        ));
    }

    run_vt_mode(
        &opts,
        &cfg,
        &target_user,
        &interface_path,
        resolved_cfg_path.as_deref(),
        effective_theme,
    )
}
