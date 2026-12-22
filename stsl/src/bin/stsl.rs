use clap::Parser;
use std::io;
use std::os::unix::{
    io::AsRawFd,
    process::CommandExt,
};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use stsl::config::{DEFAULT_THEME_NAME, load_config};
use stsl::kitten_themes::{self, discover_themes, fetch_theme_conf, refresh_kitten_cache};
use stsl::kitty::{self, LaunchOptions, RuntimeDir};
use stsl_sys::vt;

#[derive(Parser)]
#[command(version, author, about = "A simple screen locker hosted in kitty inside cage")]
struct Options {
    /// Path to configuration file (defaults to $XDG_CONFIG_HOME/stsl/config.toml).
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Override the starting kitten theme name (or "Default").
    #[arg(long)]
    theme: Option<String>,

    /// Launch kitty directly without wrapping it in cage.
    #[arg(long)]
    no_cage: bool,

    /// Use legacy /dev/console VT switching and VT_LOCKSWITCH mode.
    #[arg(long)]
    vt: bool,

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
        Ok(unsafe { std::os::unix::io::FromRawFd::from_raw_fd(dup_fd) })
    };
    Ok((dup_one()?, dup_one()?, dup_one()?))
}

fn resolve_interface_path(opts: &Options) -> PathBuf {
    if opts.relative_interface {
        return opts
            .interface_path
            .canonicalize()
            .expect("Failed to find interface binary");
    }

    let raw = opts.interface_path.to_string_lossy();
    if raw == "stsl-interface" && !kitty::binary_exists(&raw)
        && let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("stsl-interface");
        if sibling.is_file() {
            return sibling;
        }
    }

    opts.interface_path.clone()
}

fn build_interface_args(user: &str, config_path: Option<&Path>, theme: Option<&str>) -> Vec<String> {
    let mut args = vec!["--user".to_string(), user.to_string()];
    if let Some(cfg) = config_path {
        args.push("--config".to_string());
        args.push(cfg.to_string_lossy().into_owned());
    }
    if let Some(t) = theme {
        args.push("--theme".to_string());
        args.push(t.to_string());
    }
    args
}

fn run_vt_mode(
    interface_path: &Path,
    interface_args: &[String],
) -> io::Result<()> {
    let console = vt::Console::acquire()?;
    let target = console.new_vt();

    console.on_vt_locked(&target, || {
        let stream = target.stream()?;
        let fd = stream.as_raw_fd();

        loop {
            let (stdin, stdout, stderr) = clone_stdio(&stream)?;

            let status = unsafe {
                Command::new(interface_path)
                    .args(interface_args)
                    .stdin(stdin)
                    .stdout(stdout)
                    .stderr(stderr)
                    .pre_exec(move || vt::set_controlling_tty(fd))
                    .spawn()?
                    .wait()?
            };

            if status.success() {
                break;
            }
        }

        Ok(())
    })
}

fn run_kitty_mode(
    opts: &Options,
    cfg: &stsl::config::Config,
    interface_path: &Path,
    interface_args: &[String],
    initial_theme: &str,
) -> io::Result<i32> {
    let use_cage = cfg.kitty.use_cage && !opts.no_cage;
    kitty::check_runtime_deps(use_cage)?;

    let runtime_dir = RuntimeDir::create()?;

    let initial_theme_conf = if !initial_theme.eq_ignore_ascii_case(DEFAULT_THEME_NAME) {
        let themes = discover_themes();
        let found = themes
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(initial_theme))
            .cloned();

        let conf = match found {
            Some(entry) => fetch_theme_conf(&entry, cfg.kitty.cache_age).ok(),
            None => kitten_themes::dump_kitten_theme(initial_theme, cfg.kitty.cache_age).ok(),
        };

        if let Some(conf_text) = conf.filter(|c| !c.trim().is_empty()) {
            Some(runtime_dir.write_private_file("initial-theme.conf", &conf_text)?)
        } else {
            None
        }
    } else {
        None
    };

    let socket_url = runtime_dir.socket_url();
    let plan = kitty::build_launch_plan(&LaunchOptions {
        cfg: &cfg.kitty,
        use_cage,
        socket_url: &socket_url,
        initial_theme_conf: initial_theme_conf.as_deref(),
        interface_path,
        interface_args,
    });

    let status = plan.to_command().spawn()?.wait()?;
    Ok(status.code().unwrap_or(1))
}

fn main() -> io::Result<()> {
    let opts = Options::parse();

    let (cfg, _resolved_cfg_path) = load_config(opts.config.as_deref())?;

    if opts.refresh_themes {
        refresh_kitten_cache()?;
    }

    let interface_path = resolve_interface_path(&opts);
    let user = std::env::var("USER").expect("Failed to get current user");
    let effective_theme = opts.theme.as_deref().unwrap_or(&cfg.theme);
    let interface_args = build_interface_args(&user, opts.config.as_deref(), opts.theme.as_deref());

    if opts.vt {
        run_vt_mode(&interface_path, &interface_args)?;
        Ok(())
    } else {
        let code = run_kitty_mode(&opts, &cfg, &interface_path, &interface_args, effective_theme)?;
        if code != 0 {
            std::process::exit(code);
        }
        Ok(())
    }
}
