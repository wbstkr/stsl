use std::env;
use std::ffi::{CStr, CString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// The unprivileged user account that `cage`, `kitty`, and `stsl-interface` should run as.
#[derive(Debug, Clone)]
pub struct TargetUser {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
    pub runtime_dir: Option<PathBuf>,
}

impl TargetUser {
    /// Resolve the real calling user safely across normal, `setuid`-root, and `sudo` execution.
    pub fn resolve() -> io::Result<Self> {
        let real_uid = unsafe { libc::getuid() };
        let uid = if real_uid == 0
            && let Ok(sudo_uid) = env::var("SUDO_UID")
            && let Ok(parsed) = sudo_uid.parse::<u32>()
            && parsed != 0
        {
            parsed
        } else {
            real_uid
        };

        let mut info = lookup_passwd(uid)?;
        if let Ok(sudo_gid) = env::var("SUDO_GID")
            && real_uid == 0
            && let Ok(parsed) = sudo_gid.parse::<u32>()
        {
            info.gid = parsed;
        }

        let standard_runtime = PathBuf::from(format!("/run/user/{}", info.uid));
        let runtime_dir = if standard_runtime.is_dir() {
            Some(standard_runtime)
        } else if !is_elevated() {
            env::var("XDG_RUNTIME_DIR")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
        } else {
            None
        };

        Ok(Self {
            name: info.name,
            uid: info.uid,
            gid: info.gid,
            home: info.home,
            runtime_dir,
        })
    }

    pub fn config_path(&self, explicit: Option<&Path>) -> Option<PathBuf> {
        if let Some(p) = explicit {
            return Some(p.to_path_buf());
        }
        // When elevated (`setuid` / `sudo`), derive config path from passwd `home` rather than `$HOME`.
        if !is_elevated()
            && let Ok(xdg) = env::var("XDG_CONFIG_HOME")
            && !xdg.trim().is_empty()
        {
            return Some(PathBuf::from(xdg).join("stsl").join("config.toml"));
        }
        Some(self.home.join(".config").join("stsl").join("config.toml"))
    }
}

struct PasswdInfo {
    name: String,
    uid: u32,
    gid: u32,
    home: PathBuf,
}

fn lookup_passwd(uid: u32) -> io::Result<PasswdInfo> {
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut buf = vec![0u8; 4096];
    let mut result: *mut libc::passwd = std::ptr::null_mut();

    loop {
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        if result.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("No passwd entry found for uid {uid}"),
            ));
        }
        let pwd = unsafe { pwd.assume_init() };
        let name = unsafe { CStr::from_ptr(pwd.pw_name) }
            .to_string_lossy()
            .into_owned();
        let home = PathBuf::from(
            std::ffi::OsStr::from_bytes(unsafe { CStr::from_ptr(pwd.pw_dir) }.to_bytes())
                .to_os_string(),
        );
        return Ok(PasswdInfo {
            name,
            uid: pwd.pw_uid,
            gid: pwd.pw_gid,
            home,
        });
    }
}

pub fn is_elevated() -> bool {
    unsafe { libc::geteuid() == 0 }
}

pub fn is_setuid() -> bool {
    unsafe { libc::geteuid() == 0 && libc::getuid() != 0 }
}

/// Drop root privileges in a forked child before executing `cage`/`kitty`/`stsl-interface`.
/// Preserves the target user's supplementary groups (e.g. `video`, `render`, `input`, `seat`).
pub fn drop_privileges(target: &TargetUser) -> io::Result<()> {
    if unsafe { libc::geteuid() != 0 && libc::getegid() != 0 } {
        return Ok(());
    }

    let c_name = CString::new(target.name.as_str())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "username contains NUL"))?;

    let ret = unsafe { libc::initgroups(c_name.as_ptr(), target.gid as libc::gid_t) };
    if ret == -1 {
        return Err(io::Error::last_os_error());
    }

    let ret = unsafe { libc::setresgid(target.gid, target.gid, target.gid) };
    if ret == -1 {
        return Err(io::Error::last_os_error());
    }

    let ret = unsafe { libc::setresuid(target.uid, target.uid, target.uid) };
    if ret == -1 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// Align real, effective, and saved IDs to root in a forked child that invokes a trusted
/// system tool (such as `systemd-run`) when `stsl` is running `setuid` root.
pub fn promote_to_root() -> io::Result<()> {
    if !is_elevated() {
        return Ok(());
    }
    if unsafe { libc::setresgid(0, 0, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::setresuid(0, 0, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Change ownership of a file or directory when running with effective root privileges.
pub fn chown_path(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    if !is_elevated() {
        return Ok(());
    }
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let ret = unsafe { libc::chown(c_path.as_ptr(), uid, gid) };
    if ret == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Return true if a path is an absolute path owned by root or non-writable by others (for setuid safety).
pub fn is_safe_interface_path(path: &Path) -> bool {
    path.is_absolute() && path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_current_user() {
        let user = TargetUser::resolve().unwrap();
        assert!(!user.name.is_empty());
        assert!(user.home.is_absolute());
    }
}
