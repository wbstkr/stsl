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

fn resolve_interface_path_with(opts: &Options, setuid: bool) -> io::Result<PathBuf> {
    if opts.relative_interface {
        if setuid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "--relative-interface is disabled when stsl is running setuid root",
            ));
        }
        return opts.interface_path.canonicalize();
    }

    let raw = opts.interface_path.to_string_lossy();
    if raw != "stsl-interface" {
        if setuid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "--interface-path is disabled when stsl is running setuid root",
            ));
        }
        return Ok(opts.interface_path.clone());
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("stsl-interface");
        if sibling.is_file() {
            return Ok(sibling);
        }
        if let Some(prefix) = dir.parent() {
            let libexec = prefix.join("lib").join("stsl").join("stsl-interface");
            if libexec.is_file() {
                return Ok(libexec);
            }
        }
    }
    for candidate in [
        "/usr/local/lib/stsl/stsl-interface",
        "/usr/lib/stsl/stsl-interface",
    ] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Ok(path);
        }
    }
    if !setuid && kitty::binary_exists(&raw) {
        return Ok(opts.interface_path.clone());
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        if setuid {
            "Could not find `stsl-interface` next to `stsl` or in `<prefix>/lib/stsl/`."
        } else {
            "Could not find `stsl-interface` next to `stsl`, in `<prefix>/lib/stsl/`, or on $PATH."
        },
    ))
}

fn resolve_interface_path(opts: &Options) -> io::Result<PathBuf> {
    resolve_interface_path_with(opts, user::is_setuid())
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

const DEFAULT_SYSTEM_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/bin";

fn find_systemd_run() -> Option<PathBuf> {
    if !Path::new("/run/systemd/system").is_dir() {
        return None;
    }
    ["/usr/bin/systemd-run", "/bin/systemd-run"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

fn resolve_system_binary(name: &str) -> Option<PathBuf> {
    if user::is_setuid() {
        for dir in ["/usr/local/bin", "/usr/bin", "/bin"] {
            let candidate = Path::new(dir).join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        return None;
    }
    kitty::resolve_binary(name)
}

struct SystemdSessionOptions<'a> {
    unit_name: &'a str,
    target_user: &'a TargetUser,
    vt_num: i32,
    cage_log_path: &'a Path,
    path_env: &'a str,
    cage_program: &'a Path,
    cage_args: &'a [String],
}

fn build_systemd_run_args(opts: &SystemdSessionOptions<'_>) -> Vec<String> {
    let mut args = vec![
        "--wait".to_string(),
        "--collect".to_string(),
        "--quiet".to_string(),
        format!("--unit={}", opts.unit_name),
        format!("--uid={}", opts.target_user.uid),
        format!("--gid={}", opts.target_user.gid),
        "-p".to_string(),
        "PAMName=login".to_string(),
        "-p".to_string(),
        format!("TTYPath=/dev/tty{}", opts.vt_num),
        "-p".to_string(),
        "TTYReset=yes".to_string(),
        "-p".to_string(),
        "StandardInput=tty-fail".to_string(),
        "-p".to_string(),
        "StandardOutput=null".to_string(),
        "-p".to_string(),
        format!("StandardError=file:{}", opts.cage_log_path.display()),
        "-E".to_string(),
        "XDG_SESSION_TYPE=wayland".to_string(),
        "-E".to_string(),
        format!("HOME={}", opts.target_user.home.display()),
        "-E".to_string(),
        format!("USER={}", opts.target_user.name),
        "-E".to_string(),
        format!("LOGNAME={}", opts.target_user.name),
        "-E".to_string(),
        format!("PATH={}", opts.path_env),
    ];

    if let Some(rt) = &opts.target_user.runtime_dir {
        args.push("-E".to_string());
        args.push(format!("XDG_RUNTIME_DIR={}", rt.display()));
    }

    args.push("--".to_string());
    args.push(opts.cage_program.to_string_lossy().into_owned());
    args.extend(opts.cage_args.iter().cloned());
    args
}

fn format_cage_failure(status: std::process::ExitStatus, launcher_stderr: &str, cage_log: &str) -> String {
    let mut lines = vec![format!(
        "cage exited without unlocking ({status}); fell back to raw TTY."
    )];

    let launcher_trim = launcher_stderr.trim();
    if !launcher_trim.is_empty() {
        lines.push(format!("systemd-run: {launcher_trim}"));
    }

    let mut tail: Vec<&str> = cage_log.lines().rev().take(10).collect();
    tail.reverse();
    if !tail.is_empty() {
        lines.extend(tail.into_iter().map(str::to_string));
    }

    lines.join("\n")
}

fn run_cage_in_systemd_session(
    systemd_run: &Path,
    target_user: &TargetUser,
    vt_num: i32,
    cage_log_path: &Path,
    plan: &kitty::LaunchPlan,
) -> io::Result<(std::process::ExitStatus, String)> {
    // Pre-create the log file owned by the target user so both systemd and cage can write/read it.
    if let Ok(file) = File::create(cage_log_path) {
        let _ = fs::set_permissions(cage_log_path, std::os::unix::fs::PermissionsExt::from_mode(0o600));
        let _ = user::chown_path(cage_log_path, target_user.uid, target_user.gid);
        drop(file);
    }

    let cage_program = resolve_system_binary(&plan.program)
        .unwrap_or_else(|| PathBuf::from(&plan.program));
    let path_env = if user::is_setuid() {
        DEFAULT_SYSTEM_PATH.to_string()
    } else {
        std::env::var("PATH")
            .ok()
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_SYSTEM_PATH.to_string())
    };
    let unit_name = format!("stsl-cage-{}", std::process::id());
    let args = build_systemd_run_args(&SystemdSessionOptions {
        unit_name: &unit_name,
        target_user,
        vt_num,
        cage_log_path,
        path_env: &path_env,
        cage_program: &cage_program,
        cage_args: &plan.args,
    });

    let mut cmd = Command::new(systemd_run);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("XDG_SESSION_ID");

    let output = unsafe {
        cmd.pre_exec(user::promote_to_root)
            .spawn()
            .and_then(|child| child.wait_with_output())?
    };
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok((output.status, stderr))
}

fn update_logind_autovt_bounds(contents: &str, n_auto_vts: &mut i32, reserve_vt: &mut i32) {
    let mut in_login = false;
    for raw in contents.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_login = line == "[Login]";
            continue;
        }
        if !in_login {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            let key = key.trim();
            if let Ok(num) = val.trim().parse::<i32>() {
                match key {
                    "NAutoVTs" => *n_auto_vts = num.max(0),
                    "ReserveVT" => *reserve_vt = num.max(0),
                    _ => {}
                }
            }
        }
    }
}

/// Prefer a free VT above systemd-logind's `NAutoVTs`/`ReserveVT` range (at least 7) so
/// activating the VT does not trigger `autovt@ttyN` / `getty@ttyN.service`.
fn preferred_min_vt() -> i32 {
    let mut n_auto_vts = 6;
    let mut reserve_vt = 6;

    if let Ok(contents) = fs::read_to_string("/etc/systemd/logind.conf") {
        update_logind_autovt_bounds(&contents, &mut n_auto_vts, &mut reserve_vt);
    }
    if let Ok(entries) = fs::read_dir("/etc/systemd/logind.conf.d") {
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("conf"))
            .collect();
        paths.sort();
        for path in paths {
            if let Ok(contents) = fs::read_to_string(path) {
                update_logind_autovt_bounds(&contents, &mut n_auto_vts, &mut reserve_vt);
            }
        }
    }

    n_auto_vts.max(reserve_vt).saturating_add(1).clamp(7, 15)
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
    let min_vt = preferred_min_vt();
    let target = with_ctx("allocate free VT", console.try_new_vt_above(min_vt))?;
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
        console.try_on_vt_locked(&target, || -> io::Result<Option<String>> {
            let mut note: Option<String> = None;

            if want_cage && kitty::binary_exists("cage") && kitty::binary_exists("kitty") {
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

                let cage_result = if let Some(systemd_run) = find_systemd_run() {
                    // Launch cage in a fresh systemd-logind session on /dev/tty<N> so libseat
                    // does not collide with Hyprland/caller's active logind session.
                    run_cage_in_systemd_session(
                        &systemd_run,
                        target_user,
                        vt_num,
                        &cage_log_path,
                        &plan,
                    )
                } else {
                    let stream = with_ctx("open target VT for cage", target.stream())?;
                    if user::is_elevated() {
                        let _ = stream.chown(target_user.uid, target_user.gid);
                    }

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
                    let status = unsafe {
                        cmd.pre_exec(move || {
                            vt::set_controlling_tty(fd)?;
                            user::drop_privileges(&drop_target)?;
                            Ok(())
                        })
                        .spawn()
                        .and_then(|mut child| child.wait())
                    };
                    drop(stream);
                    status.map(|s| (s, String::new()))
                };

                match cage_result {
                    Ok((status, _)) if status.success() && unlock_file.exists() => return Ok(None),
                    Ok((status, launcher_stderr)) => {
                        let log = fs::read_to_string(&cage_log_path).unwrap_or_default();
                        note = Some(format_cage_failure(status, &launcher_stderr, &log));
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

            // Reopen the target VT cleanly and keep retrying on transient VT errors (EIO/EPERM/EBUSY)
            // so repeated hang-ups/flickers (e.g. pressing Ctrl+Alt+F* in raw TTY mode) can never
            // exhaust a retry budget and bypass the lock.
            let mut backoff = std::time::Duration::from_millis(50);
            let max_backoff = std::time::Duration::from_millis(200);
            loop {
                let started = std::time::Instant::now();
                let raw_res: Result<(), (&'static str, io::Error)> = (|| {
                    let tty_stream = target
                        .stream()
                        .map_err(|e| ("open target VT for raw TTY fallback", e))?;
                    if user::is_elevated() {
                        let _ = tty_stream.chown(target_user.uid, target_user.gid);
                    }
                    run_raw_tty_on_vt(
                        &tty_stream,
                        target_user,
                        interface_path,
                        &interface_args,
                        &unlock_file,
                    )
                    .map_err(|e| ("run raw TTY interface", e))
                })();

                match raw_res {
                    Ok(()) => return Ok(note),
                    Err((step, err)) => {
                        let transient = matches!(
                            err.raw_os_error(),
                            Some(libc::EIO | libc::EPERM | libc::EBUSY)
                        );
                        let wrapped = io::Error::new(err.kind(), format!("{step}: {err}"));
                        if transient {
                            if started.elapsed() >= std::time::Duration::from_millis(250) {
                                backoff = std::time::Duration::from_millis(50);
                            }
                            std::thread::sleep(backoff);
                            backoff = (backoff * 2).min(max_backoff);
                            continue;
                        }
                        if let Some(note) = &note {
                            return Err(io::Error::new(
                                wrapped.kind(),
                                format!("{note}\n{wrapped}"),
                            ));
                        }
                        return Err(wrapped);
                    }
                }
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn builds_systemd_run_session_args() {
        let target_user = TargetUser {
            name: "omar".to_string(),
            uid: 1000,
            gid: 1000,
            home: PathBuf::from("/home/omar"),
            runtime_dir: Some(PathBuf::from("/run/user/1000")),
        };
        let cage_args = vec!["--".to_string(), "kitty".to_string(), "-e".to_string(), "stsl-interface".to_string()];
        let args = build_systemd_run_args(&SystemdSessionOptions {
            unit_name: "stsl-cage-42",
            target_user: &target_user,
            vt_num: 3,
            cage_log_path: Path::new("/run/user/1000/stsl-1000-42/cage.log"),
            path_env: "/usr/local/bin:/usr/bin:/bin",
            cage_program: Path::new("/usr/bin/cage"),
            cage_args: &cage_args,
        });

        assert!(args.contains(&"--wait".to_string()));
        assert!(args.contains(&"--collect".to_string()));
        assert!(args.contains(&"--unit=stsl-cage-42".to_string()));
        assert!(args.contains(&"--uid=1000".to_string()));
        assert!(args.contains(&"--gid=1000".to_string()));
        assert!(args.contains(&"PAMName=login".to_string()));
        assert!(args.contains(&"TTYPath=/dev/tty3".to_string()));
        assert!(args.contains(&"TTYReset=yes".to_string()));
        assert!(!args.contains(&"TTYVHangup=yes".to_string()));
        assert!(args.contains(&"StandardInput=tty-fail".to_string()));
        assert!(args.contains(&"StandardOutput=null".to_string()));
        assert!(args.contains(&"StandardError=file:/run/user/1000/stsl-1000-42/cage.log".to_string()));
        assert!(args.contains(&"XDG_SESSION_TYPE=wayland".to_string()));
        assert!(args.contains(&"XDG_RUNTIME_DIR=/run/user/1000".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("XDG_SESSION_ID=") || a.starts_with("WAYLAND_DISPLAY=")));
        assert_eq!(
            &args[args.len() - 6..],
            &["--", "/usr/bin/cage", "--", "kitty", "-e", "stsl-interface"]
        );
    }

    #[test]
    fn formats_cage_failure_with_systemd_and_cage_logs() {
        let status = std::process::ExitStatus::from_raw(1 << 8);
        let msg = format_cage_failure(status, "Failed to start transient service unit\n", "line1\nline2\n");
        assert!(msg.contains("systemd-run: Failed to start transient service unit"));
        assert!(msg.contains("line1\nline2"));
    }

    #[test]
    fn parses_logind_autovt_bounds_in_login_section() {
        let mut n_auto_vts = 6;
        let mut reserve_vt = 6;
        let sample = "\
[Other]
NAutoVTs=12
[Login]
# comment
NAutoVTs=8
ReserveVT=9
";
        update_logind_autovt_bounds(sample, &mut n_auto_vts, &mut reserve_vt);
        assert_eq!(n_auto_vts, 8);
        assert_eq!(reserve_vt, 9);
    }

    #[test]
    fn rejects_custom_interface_path_when_setuid() {
        let opts = Options::parse_from(["stsl", "--interface-path", "/tmp/evil"]);
        let err = resolve_interface_path_with(&opts, true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let allowed = resolve_interface_path_with(&opts, false).unwrap();
        assert_eq!(allowed, PathBuf::from("/tmp/evil"));
    }
}
